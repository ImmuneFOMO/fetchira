use anyhow::{ensure, Context};
use chrono::Utc;
use serde::Serialize;
use sqlx::Row;
use tokio_util::sync::CancellationToken;

use super::identity::{random, Identity};
use crate::auth;

pub(super) struct ActiveWork {
    cancellation: CancellationToken,
    generation: i64,
    removed: CancellationToken,
}

#[derive(Clone, Serialize)]
pub struct Member {
    pub subject: String,
    pub tenant: String,
    pub role: String,
    pub generation: i64,
    pub label: String,
    pub daily_limit: i64,
    pub used: i64,
    pub pending_until: Option<i64>,
}

fn effective_entitlement(row: &sqlx::sqlite::SqliteRow) -> (i64, i64, i64, i64, i64) {
    let trial: bool = row.get("trial");
    let cap = |value: i64, ceiling: i64| {
        if ceiling > 0 && (value == 0 || value > ceiling) {
            ceiling
        } else {
            value
        }
    };
    (
        cap(
            row.get("rpm"),
            if trial {
                10
            } else if row.get::<String, _>("plan") == "team" {
                60
            } else {
                30
            },
        ),
        cap(row.get("daily_limit"), if trial { 200 } else { 0 }),
        row.get("monthly_limit"),
        cap(row.get("concurrency_limit"), if trial { 1 } else { 2 }),
        if trial { 1 } else { 2 },
    )
}

impl Identity {
    pub async fn set_entitlement(
        &self,
        tenant: &str,
        plan: &str,
        trial: bool,
    ) -> anyhow::Result<()> {
        ensure!(matches!(plan, "personal" | "team"), "invalid plan");
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT OR IGNORE INTO entitlement(tenant) VALUES (?)")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM subject WHERE tenant=? AND removed=0 AND pending_until IS NULL",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(
            plan == "team" || count <= 1,
            "remove members before downgrading"
        );
        sqlx::query("UPDATE entitlement SET plan=?,seats=?,rpm=?,trial=? WHERE tenant=?")
            .bind(plan)
            .bind(if plan == "team" { 5 } else { 1 })
            .bind(if plan == "team" { 60 } else { 30 })
            .bind(trial)
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn admit_tenant(&self, tenant: &str) -> anyhow::Result<Result<i64, u64>> {
        self.admit_tenant_at(tenant, Utc::now().timestamp_millis())
            .await
    }

    async fn admit_tenant_at(&self, tenant: &str, now: i64) -> anyhow::Result<Result<i64, u64>> {
        self.admit_bucket_at(tenant, now, false).await
    }

    pub(crate) async fn admit_settings(&self, tenant: &str) -> anyhow::Result<Result<i64, u64>> {
        self.admit_bucket_at(tenant, Utc::now().timestamp_millis(), true)
            .await
    }

    async fn admit_bucket_at(
        &self,
        tenant: &str,
        now: i64,
        settings: bool,
    ) -> anyhow::Result<Result<i64, u64>> {
        let _guard = self.admissions.lock().await;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT * FROM entitlement WHERE tenant=?")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
        let (rpm, daily, _, concurrency, burst) = effective_entitlement(&row);
        let (rpm, daily, burst) = if settings {
            (60.0, 0, 10.0)
        } else {
            (rpm as f64, daily, burst as f64)
        };
        let bucket = if settings {
            format!("settings/{tenant}")
        } else {
            tenant.to_string()
        };
        let day = now.div_euclid(86_400_000);
        let row = sqlx::query("SELECT * FROM tenant_admission WHERE tenant=?")
            .bind(&bucket)
            .fetch_optional(&mut *tx)
            .await?;
        let (tokens, used) = if let Some(row) = row {
            let tokens: f64 = row.get("tokens");
            let elapsed = (now - row.get::<i64, _>("updated")).max(0) as f64;
            (
                (tokens + elapsed * rpm / 60_000.0).min(burst),
                if row.get::<i64, _>("day") == day {
                    row.get::<i64, _>("used")
                } else {
                    0
                },
            )
        } else {
            (burst, 0)
        };
        if daily > 0 && used >= daily {
            return Ok(Err((((day + 1) * 86_400_000 - now + 999) / 1000) as u64));
        }
        if tokens < 1.0 {
            return Ok(Err(((1.0 - tokens) * 60.0 / rpm).ceil().max(1.0) as u64));
        }
        sqlx::query("INSERT INTO tenant_admission(tenant,tokens,updated,day,used) VALUES (?,?,?,?,?) ON CONFLICT(tenant) DO UPDATE SET tokens=excluded.tokens,updated=excluded.updated,day=excluded.day,used=excluded.used")
            .bind(&bucket).bind(tokens - 1.0).bind(now).bind(day).bind(used + 1)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Ok(concurrency))
    }

    pub async fn member(&self, subject: &str) -> anyhow::Result<Member> {
        let row = sqlx::query("SELECT s.*,COALESCE(u.used,0) AS used FROM subject s LEFT JOIN member_usage u ON u.subject=s.id AND u.day=date('now') WHERE s.id=? AND s.tenant IS NOT NULL AND s.removed=0 AND s.pending_until IS NULL")
            .bind(subject).fetch_optional(&self.pool).await?.context("membership required")?;
        Ok(Member {
            subject: row.get("id"),
            tenant: row.get("tenant"),
            role: row.get("role"),
            generation: row.get("generation"),
            label: row.get("label"),
            daily_limit: row.get("daily_limit"),
            used: row.get("used"),
            pending_until: row.get("pending_until"),
        })
    }

    pub async fn owner(&self, token: &str, fresh: bool) -> anyhow::Result<Member> {
        let subject = self.subject(token).await?.context("sign in first")?;
        let member = self.member(&subject).await?;
        ensure!(member.role == "owner", "owner required");
        if fresh {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM session WHERE hash=? AND uv>? AND kind='passkey')",
            )
            .bind(auth::hash_key(token))
            .bind(Utc::now().timestamp() - 300)
            .fetch_one(&self.pool)
            .await?;
            ensure!(valid, "fresh verification required");
        }
        Ok(member)
    }

    pub async fn members(&self, token: &str) -> anyhow::Result<Vec<Member>> {
        let subject = self.subject(token).await?.context("sign in first")?;
        let caller = self.member(&subject).await?;
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM subject WHERE tenant=? AND removed=0 AND (?='owner' OR id=?) ORDER BY id").bind(caller.tenant).bind(caller.role).bind(subject).fetch_all(&self.pool).await?;
        let mut members = Vec::new();
        for id in ids {
            let row = sqlx::query("SELECT * FROM subject WHERE id=?")
                .bind(&id)
                .fetch_one(&self.pool)
                .await?;
            if row.get::<Option<i64>, _>("pending_until").is_some() {
                members.push(Member {
                    subject: id,
                    tenant: row.get("tenant"),
                    role: row.get("role"),
                    generation: row.get("generation"),
                    label: row.get("label"),
                    daily_limit: row.get("daily_limit"),
                    used: 0,
                    pending_until: row.get("pending_until"),
                });
            } else {
                members.push(self.member(&id).await?);
            }
        }
        Ok(members)
    }

    pub async fn invite(&self, token: &str, label: &str) -> anyhow::Result<String> {
        let caller = self.owner(token, false).await?;
        ensure!(
            !label.trim().is_empty()
                && label.len() <= 80
                && !label.contains('@')
                && !label.chars().any(char::is_control),
            "use a display label, not an email"
        );
        let hash = random();
        let inserted = sqlx::query("INSERT INTO invitation(hash,tenant,label,expires) SELECT ?,?,?,? WHERE EXISTS(SELECT 1 FROM entitlement WHERE tenant=? AND plan='team' AND NOT EXISTS(SELECT 1 FROM reviewer_tenant WHERE tenant=entitlement.tenant)) AND (SELECT COUNT(*) FROM invitation WHERE tenant=? AND expires>unixepoch())<100")
            .bind(auth::hash_key(&hash)).bind(&caller.tenant).bind(label).bind(Utc::now().timestamp()+86400).bind(&caller.tenant).bind(&caller.tenant).execute(&self.pool).await?;
        ensure!(
            inserted.rows_affected() == 1,
            "team entitlement required or too many invitations"
        );
        Ok(format!("{}/invite#{hash}", self.origin))
    }

    pub async fn invitations(&self, token: &str) -> anyhow::Result<serde_json::Value> {
        let caller = self.owner(token, false).await?;
        let rows = sqlx::query("SELECT hash,label,expires FROM invitation WHERE tenant=? AND expires>? ORDER BY expires").bind(caller.tenant).bind(Utc::now().timestamp()).fetch_all(&self.pool).await?;
        Ok(serde_json::Value::Array(rows.into_iter().map(|r| serde_json::json!({"id":r.get::<String,_>("hash"),"label":r.get::<String,_>("label"),"expires":r.get::<i64,_>("expires")})).collect()))
    }

    pub async fn revoke_invitation(&self, token: &str, id: &str) -> anyhow::Result<()> {
        let caller = self.owner(token, false).await?;
        sqlx::query("DELETE FROM invitation WHERE hash=? AND tenant=?")
            .bind(id)
            .bind(caller.tenant)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn accept_invitation(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        hash: &str,
        subject: &str,
    ) -> anyhow::Result<()> {
        let row = sqlx::query(
            "DELETE FROM invitation WHERE hash=? AND expires>? AND NOT EXISTS(SELECT 1 FROM reviewer_tenant WHERE tenant=invitation.tenant) RETURNING tenant,label,expires",
        )
        .bind(hash)
        .bind(Utc::now().timestamp())
        .fetch_optional(&mut **tx)
        .await?
        .context("invitation expired or used")?;
        let tenant: String = row.get("tenant");
        let bound: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM subject WHERE id=? AND tenant IS NOT NULL)",
        )
        .bind(subject)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(!bound, "subject already bound");
        sqlx::query("INSERT INTO subject(id,tenant,role,label,pending_until) VALUES (?,?,'member',?,?) ON CONFLICT(id) DO UPDATE SET tenant=excluded.tenant,role='member',label=excluded.label,pending_until=excluded.pending_until WHERE subject.tenant IS NULL")
            .bind(subject).bind(tenant).bind(row.get::<String,_>("label")).bind(row.get::<i64,_>("expires")).execute(&mut **tx).await?;
        Ok(())
    }

    pub async fn accept(&self, token: &str, invitation: &str) -> anyhow::Result<()> {
        let subject = self.subject(token).await?.context("sign in first")?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE invitation SET hash=hash WHERE hash=?")
            .bind(auth::hash_key(invitation))
            .execute(&mut *tx)
            .await?;
        Self::accept_invitation(&mut tx, &auth::hash_key(invitation), &subject).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn approve(&self, token: &str, subject: &str) -> anyhow::Result<()> {
        let caller = self.owner(token, false).await?;
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE subject SET pending_until=NULL WHERE id=? AND tenant=? AND removed=0 AND pending_until>unixepoch() AND EXISTS(SELECT 1 FROM entitlement e WHERE e.tenant=subject.tenant AND e.plan='team' AND NOT EXISTS(SELECT 1 FROM reviewer_tenant WHERE tenant=e.tenant) AND e.seats>(SELECT COUNT(*) FROM subject s WHERE s.tenant=e.tenant AND s.removed=0 AND s.pending_until IS NULL))")
            .bind(subject).bind(caller.tenant).execute(&mut *tx).await?;
        ensure!(
            changed.rows_affected() == 1,
            "pending member expired or no seats available"
        );
        tx.commit().await?;
        Ok(())
    }

    pub async fn reject(&self, token: &str, subject: &str) -> anyhow::Result<()> {
        let caller = self.owner(token, false).await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM session WHERE subject IN (SELECT id FROM subject WHERE id=? AND tenant=? AND pending_until IS NOT NULL)")
            .bind(subject).bind(&caller.tenant).execute(&mut *tx).await?;
        for statement in ["DELETE FROM credential WHERE subject IN (SELECT id FROM subject WHERE id=? AND tenant=? AND pending_until IS NOT NULL)", "DELETE FROM recovery WHERE subject IN (SELECT id FROM subject WHERE id=? AND tenant=? AND pending_until IS NOT NULL)"] {
            sqlx::query(statement).bind(subject).bind(&caller.tenant).execute(&mut *tx).await?;
        }
        let changed = sqlx::query(
            "DELETE FROM subject WHERE id=? AND tenant=? AND pending_until IS NOT NULL",
        )
        .bind(subject)
        .bind(caller.tenant)
        .execute(&mut *tx)
        .await?;
        ensure!(changed.rows_affected() == 1, "pending member not found");
        tx.commit().await?;
        Ok(())
    }

    pub async fn key_limits(&self, subject: &str) -> anyhow::Result<(i64, i64, i64, i64)> {
        let member = self.member(subject).await?;
        let row = sqlx::query("SELECT * FROM entitlement WHERE tenant=?")
            .bind(member.tenant)
            .fetch_one(&self.pool)
            .await?;
        let (rpm, daily, monthly, concurrency, _) = effective_entitlement(&row);
        Ok((
            rpm,
            if daily == 0 || (member.daily_limit > 0 && member.daily_limit < daily) {
                member.daily_limit
            } else {
                daily
            },
            monthly,
            concurrency,
        ))
    }

    pub async fn set_member_limit(
        &self,
        token: &str,
        subject: &str,
        limit: i64,
    ) -> anyhow::Result<()> {
        let _guard = self.admissions.lock().await;
        let caller = self.owner(token, false).await?;
        let cap = self.key_limits(&caller.subject).await?.1;
        ensure!(limit >= 0 && (cap == 0 || limit <= cap), "invalid limit");
        let changed = sqlx::query("UPDATE subject SET daily_limit=? WHERE id=? AND tenant=? AND role='member' AND removed=0").bind(limit).bind(subject).bind(caller.tenant).execute(&self.pool).await?;
        ensure!(changed.rows_affected() == 1, "member not found");
        Ok(())
    }

    pub async fn bind_grant(
        &self,
        id: &str,
        subject: &str,
        resource: &str,
        scopes: &[String],
    ) -> anyhow::Result<()> {
        self.bind_session_grant(id, subject, resource, scopes, None)
            .await
    }

    pub(crate) async fn bind_session_grant(
        &self,
        id: &str,
        subject: &str,
        resource: &str,
        scopes: &[String],
        session: Option<&str>,
    ) -> anyhow::Result<()> {
        let _guard = self.admissions.lock().await;
        let member = self.member(subject).await?;
        ensure!(
            scopes
                .iter()
                .all(|scope| matches!(scope.as_str(), "mcp" | "usage:read")
                    || (member.role == "owner" && scope == "accounts:manage")),
            "scope forbidden"
        );
        let session = session.map(auth::hash_key);
        let inserted = sqlx::query(
            "INSERT INTO identity_grant(id,subject,tenant,resource,generation) SELECT ?,?,?,?,? WHERE ? IS NULL OR EXISTS(SELECT 1 FROM session WHERE hash=? AND subject=? AND expires>unixepoch() AND kind IN ('passkey','password'))",
        )
        .bind(id)
        .bind(subject)
        .bind(member.tenant)
        .bind(resource)
        .bind(member.generation)
        .bind(&session)
        .bind(&session)
        .bind(subject)
        .execute(&self.pool)
        .await?;
        ensure!(inserted.rows_affected() == 1, "session revoked");
        Ok(())
    }

    pub async fn grant(
        &self,
        id: &str,
        resource: Option<&str>,
        owner: bool,
    ) -> anyhow::Result<Member> {
        let row = sqlx::query("SELECT * FROM identity_grant WHERE id=? AND revoked=0")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .context("invalid grant")?;
        let member = self.member(&row.get::<String, _>("subject")).await?;
        ensure!(
            member.tenant == row.get::<String, _>("tenant")
                && member.generation == row.get::<i64, _>("generation")
                && resource.is_none_or(|r| r == row.get::<String, _>("resource"))
                && (!owner || member.role == "owner"),
            "invalid grant"
        );
        Ok(member)
    }

    pub async fn admit(
        self: &std::sync::Arc<Self>,
        id: &str,
        cancellation: CancellationToken,
    ) -> anyhow::Result<SubjectLease> {
        let _guard = self.admissions.lock().await;
        let member = self.grant(id, None, false).await?;
        let changed = sqlx::query("INSERT INTO member_usage(subject,day,used) SELECT ?,date('now'),1 WHERE ?=0 OR ?< ? ON CONFLICT(subject,day) DO UPDATE SET used=used+1 WHERE ?=0 OR used<?")
            .bind(&member.subject).bind(member.daily_limit).bind(member.used).bind(member.daily_limit).bind(member.daily_limit).bind(member.daily_limit).execute(&self.pool).await?;
        ensure!(changed.rows_affected() == 1, "member quota exceeded");
        self.active.register(&member.subject, cancellation)
    }

    pub async fn remove_member(&self, token: &str, subject: &str) -> anyhow::Result<()> {
        let _guard = self.admissions.lock().await;
        let caller = self.owner(token, false).await?;
        let mut tx = self.pool.begin().await?;
        let changed =
            sqlx::query("UPDATE subject SET removed=1 WHERE id=? AND tenant=? AND role='member'")
                .bind(subject)
                .bind(&caller.tenant)
                .execute(&mut *tx)
                .await?;
        ensure!(changed.rows_affected() == 1, "member not found");
        Self::revoke_subject_access(&mut tx, subject).await?;
        for statement in [
            "DELETE FROM session WHERE subject=?",
            "DELETE FROM recovery WHERE subject=?",
        ] {
            sqlx::query(statement)
                .bind(subject)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.active.cancel(subject);
        drop(_guard);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            self.active.wait(subject).await;
            self.revoke_worker(&caller.tenant, subject).await
        })
        .await
        .context("member work has not stopped; retry removal")?
        .context("member work has not stopped; retry removal")?;
        Ok(())
    }

    pub(super) async fn revoke_subject_access(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        subject: &str,
    ) -> anyhow::Result<()> {
        for statement in [
            "UPDATE subject SET generation=generation+1 WHERE id=?",
            "UPDATE identity_grant SET revoked=1 WHERE subject=?",
            "INSERT OR IGNORE INTO pending_worker_revocation(tenant,subject) SELECT tenant,id FROM subject WHERE id=?",
        ] {
            sqlx::query(statement).bind(subject).execute(&mut **tx).await?;
        }
        Ok(())
    }

    pub(super) async fn finish_subject_revocation(&self, subject: &str) -> anyhow::Result<()> {
        self.active.cancel_current(subject);
        let tenant: String = sqlx::query_scalar("SELECT tenant FROM subject WHERE id=?")
            .bind(subject)
            .fetch_one(&self.pool)
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            self.active.wait(subject).await;
            self.revoke_worker(&tenant, subject).await
        })
        .await
        .context("subject work has not stopped")??;
        Ok(())
    }

    async fn revoke_worker(&self, tenant: &str, subject: &str) -> anyhow::Result<()> {
        let root = self.socket_root.read().unwrap().clone();
        if let Some(root) = root {
            let generation: i64 = sqlx::query_scalar("SELECT generation FROM subject WHERE id=?")
                .bind(subject)
                .fetch_one(&self.pool)
                .await?;
            super::proxy::revoke(&root, tenant, subject, generation).await?;
            sqlx::query("DELETE FROM pending_worker_revocation WHERE tenant=? AND subject=?")
                .bind(tenant)
                .bind(subject)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn retry_worker_revocations(&self) -> anyhow::Result<()> {
        let pending = sqlx::query("SELECT tenant,subject FROM pending_worker_revocation")
            .fetch_all(&self.pool)
            .await?;
        for row in pending {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.revoke_worker(row.get("tenant"), row.get("subject")),
            )
            .await;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct SubjectRegistry(std::sync::Mutex<Registry>);

#[derive(Default)]
struct Registry {
    active: std::collections::HashMap<String, std::collections::HashMap<String, ActiveWork>>,
    removed: std::collections::HashSet<String>,
    generations: std::collections::HashMap<String, i64>,
}

impl SubjectRegistry {
    pub(crate) fn register(
        self: &std::sync::Arc<Self>,
        subject: &str,
        cancellation: CancellationToken,
    ) -> anyhow::Result<SubjectLease> {
        self.register_at(subject, 0, cancellation)
    }

    pub(crate) fn register_at(
        self: &std::sync::Arc<Self>,
        subject: &str,
        generation: i64,
        cancellation: CancellationToken,
    ) -> anyhow::Result<SubjectLease> {
        let mut state = self.0.lock().unwrap();
        ensure!(!state.removed.contains(subject), "membership revoked");
        ensure!(
            generation >= *state.generations.get(subject).unwrap_or(&0),
            "generation revoked"
        );
        let request = random();
        let removed = CancellationToken::new();
        state.active.entry(subject.into()).or_default().insert(
            request.clone(),
            ActiveWork {
                generation,
                cancellation,
                removed: removed.clone(),
            },
        );
        Ok(SubjectLease {
            registry: std::sync::Arc::downgrade(self),
            subject: subject.into(),
            request,
            removed,
        })
    }

    pub(crate) fn cancel_before(&self, subject: &str, generation: i64) {
        let mut state = self.0.lock().unwrap();
        let minimum = state.generations.entry(subject.into()).or_default();
        *minimum = (*minimum).max(generation);
        if let Some(requests) = state.active.get(subject) {
            for request in requests
                .values()
                .filter(|request| request.generation < generation)
            {
                request.removed.cancel();
                request.cancellation.cancel();
            }
        }
    }

    pub(crate) fn cancel_current(&self, subject: &str) {
        let state = self.0.lock().unwrap();
        if let Some(requests) = state.active.get(subject) {
            for request in requests.values() {
                request.removed.cancel();
                request.cancellation.cancel();
            }
        }
    }

    pub(crate) fn cancel(&self, subject: &str) {
        let mut state = self.0.lock().unwrap();
        state.removed.insert(subject.into());
        if let Some(requests) = state.active.get(subject) {
            for request in requests.values() {
                request.removed.cancel();
                request.cancellation.cancel();
            }
        }
    }

    pub(crate) async fn wait(&self, subject: &str) {
        while self.0.lock().unwrap().active.contains_key(subject) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().unwrap().active.is_empty()
    }
}

pub struct SubjectLease {
    registry: std::sync::Weak<SubjectRegistry>,
    subject: String,
    request: String,
    removed: CancellationToken,
}

impl SubjectLease {
    pub(crate) fn removed(&self) -> bool {
        self.removed.is_cancelled()
    }
}

impl Drop for SubjectLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut state = registry.0.lock().unwrap();
            let active = &mut state.active;
            if let Some(requests) = active.get_mut(&self.subject) {
                requests.remove(&self.request);
                if requests.is_empty() {
                    active.remove(&self.subject);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_revocation_allows_new_generation() {
        let registry = std::sync::Arc::new(SubjectRegistry::default());
        let old = CancellationToken::new();
        let lease = registry.register_at("subject", 1, old.clone()).unwrap();
        registry.cancel_before("subject", 2);
        assert!(old.is_cancelled());
        assert!(lease.removed());
        assert!(registry
            .register_at("subject", 1, CancellationToken::new())
            .is_err());
        let new = CancellationToken::new();
        let current = registry.register_at("subject", 2, new.clone()).unwrap();
        registry.cancel_before("subject", 2);
        assert!(!new.is_cancelled());
        assert!(!current.removed());
    }

    #[tokio::test]
    async fn tenant_buckets_and_trial_daily_usage_survive_restart() {
        let path = std::env::temp_dir().join(format!("tenant-admission-{}.db", random()));
        let public = "https://gateway.example".parse().unwrap();
        let identity = Identity::open(&path, &public).await.unwrap();
        let now = 86_400_000;
        for (plan, interval) in [("personal", 2000), ("team", 1000)] {
            identity.set_entitlement(plan, plan, false).await.unwrap();
            assert_eq!(identity.admit_tenant_at(plan, now).await.unwrap(), Ok(2));
            assert_eq!(identity.admit_tenant_at(plan, now).await.unwrap(), Ok(2));
            assert_eq!(
                identity.admit_tenant_at(plan, now).await.unwrap(),
                Err(interval / 1000)
            );
            assert_eq!(
                identity
                    .admit_tenant_at(plan, now + interval as i64)
                    .await
                    .unwrap(),
                Ok(2)
            );
        }
        for plan in ["personal", "team"] {
            let tenant = format!("trial-{plan}");
            identity.set_entitlement(&tenant, plan, true).await.unwrap();
            assert_eq!(identity.admit_tenant_at(&tenant, now).await.unwrap(), Ok(1));
            assert_eq!(
                identity.admit_tenant_at(&tenant, now).await.unwrap(),
                Err(6)
            );
            assert_eq!(
                identity.admit_tenant_at(&tenant, now + 5999).await.unwrap(),
                Err(1)
            );
            for call in 1..200 {
                assert_eq!(
                    identity
                        .admit_tenant_at(&tenant, now + call * 6000)
                        .await
                        .unwrap(),
                    Ok(1)
                );
            }
            assert!(identity
                .admit_tenant_at(&tenant, now + 200 * 6000)
                .await
                .unwrap()
                .is_err());
            for _ in 0..10 {
                assert_eq!(
                    identity.admit_bucket_at(&tenant, now, true).await.unwrap(),
                    Ok(1)
                );
            }
            assert_eq!(
                identity.admit_bucket_at(&tenant, now, true).await.unwrap(),
                Err(1)
            );
        }
        drop(identity);
        let identity = Identity::open(&path, &public).await.unwrap();
        assert_eq!(
            identity
                .admit_tenant_at("trial-team", now + 200 * 6000)
                .await
                .unwrap(),
            Err(85_200)
        );
        assert_eq!(
            identity
                .admit_tenant_at("trial-team", now * 2)
                .await
                .unwrap(),
            Ok(1)
        );
        drop(identity);
        std::fs::remove_file(path).unwrap();
    }
}

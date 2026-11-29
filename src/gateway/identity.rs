use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context};
use base64::Engine;
use chrono::Utc;
use rand::{rngs::OsRng, RngCore};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use tokio::sync::Mutex;
use webauthn_rs::prelude::*;

use crate::auth;

pub struct Identity {
    pub(crate) origin: String,
    webauthn: Webauthn,
    pub(crate) pool: SqlitePool,
    pub(crate) node_control: std::sync::atomic::AtomicBool,
    node_lifecycle: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pending: Mutex<Challenges>,
    pub(super) password_login: crate::hosted::PasswordLogin,
    pub(super) dummy_password: String,
    pub(super) admissions: Mutex<()>,
    pub(crate) active: Arc<super::team::SubjectRegistry>,
    pub(crate) socket_root: std::sync::RwLock<Option<std::path::PathBuf>>,
}

#[derive(Default)]
struct Challenges {
    enrollment: HashMap<String, Pending>,
    login: HashMap<String, Pending>,
    starts: HashMap<String, (Instant, u8)>,
}

struct Pending {
    browser: String,
    expires: Instant,
    owner: String,
    ceremony: Ceremony,
}

enum Ceremony {
    Register {
        subject: String,
        voucher: Option<String>,
        session: Option<String>,
        state: PasskeyRegistration,
    },
    Authenticate {
        subject: String,
        state: PasskeyAuthentication,
    },
}

pub(crate) fn random() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

impl Identity {
    pub async fn open(path: &Path, public: &Url) -> anyhow::Result<Arc<Self>> {
        ensure!(
            public.scheme() == "https"
                || (public.scheme() == "http"
                    && matches!(public.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
            "gateway requires HTTPS or loopback HTTP"
        );
        let origin = public.origin().ascii_serialization();
        let webauthn =
            WebauthnBuilder::new(public.host_str().context("missing RP ID")?, public)?.build()?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .busy_timeout(Duration::from_secs(10)),
            )
            .await?;
        for statement in [
            "CREATE TABLE IF NOT EXISTS subject (id TEXT PRIMARY KEY, tenant TEXT, role TEXT NOT NULL DEFAULT 'owner' CHECK(role IN ('owner','member')), generation INTEGER NOT NULL DEFAULT 0, removed INTEGER NOT NULL DEFAULT 0, label TEXT NOT NULL DEFAULT '', daily_limit INTEGER NOT NULL DEFAULT 0, pending_until INTEGER)",
            "CREATE UNIQUE INDEX IF NOT EXISTS tenant_owner ON subject(tenant) WHERE role='owner'",
            "CREATE TABLE IF NOT EXISTS entitlement (tenant TEXT PRIMARY KEY, plan TEXT NOT NULL DEFAULT 'personal' CHECK(plan IN ('personal','team')), seats INTEGER NOT NULL DEFAULT 1 CHECK(seats BETWEEN 1 AND 5), rpm INTEGER NOT NULL DEFAULT 30 CHECK(rpm>0), daily_limit INTEGER NOT NULL DEFAULT 0 CHECK(daily_limit>=0), monthly_limit INTEGER NOT NULL DEFAULT 0 CHECK(monthly_limit>=0), concurrency_limit INTEGER NOT NULL DEFAULT 2 CHECK(concurrency_limit>0))",
            "CREATE TABLE IF NOT EXISTS tenant_admission (tenant TEXT PRIMARY KEY, tokens REAL NOT NULL, updated INTEGER NOT NULL, day INTEGER NOT NULL, used INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS invitation (hash TEXT PRIMARY KEY, tenant TEXT NOT NULL, label TEXT NOT NULL, expires INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS identity_grant (id TEXT PRIMARY KEY, subject TEXT NOT NULL, tenant TEXT NOT NULL, resource TEXT NOT NULL, generation INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0)",
            "CREATE TABLE IF NOT EXISTS pending_worker_revocation (tenant TEXT NOT NULL, subject TEXT NOT NULL, PRIMARY KEY(tenant,subject))",
            "CREATE TABLE IF NOT EXISTS member_usage (subject TEXT NOT NULL, day TEXT NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(subject,day))",
            "CREATE TRIGGER IF NOT EXISTS immutable_binding BEFORE UPDATE OF tenant ON subject WHEN OLD.tenant IS NOT NULL AND NEW.tenant IS NOT OLD.tenant BEGIN SELECT RAISE(ABORT,'immutable binding'); END",
            "CREATE TABLE IF NOT EXISTS voucher (hash TEXT PRIMARY KEY, tenant TEXT NOT NULL UNIQUE, expires INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS credential (id TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id), passkey TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS session (hash TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id), expires INTEGER NOT NULL, uv INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'passkey')",
            "CREATE TABLE IF NOT EXISTS recovery (hash TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id))",
        ] { sqlx::query(statement).execute(&pool).await?; }
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('entitlement')")
                .fetch_all(&pool)
                .await?;
        if !columns.iter().any(|name| name == "trial") {
            sqlx::query("ALTER TABLE entitlement ADD COLUMN trial INTEGER NOT NULL DEFAULT 0 CHECK(trial IN (0,1))").execute(&pool).await?;
        }
        let session_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('session')")
                .fetch_all(&pool)
                .await?;
        if !session_columns.iter().any(|name| name == "credential") {
            sqlx::query("ALTER TABLE session ADD COLUMN credential TEXT")
                .execute(&pool)
                .await?;
        }
        let credential_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('credential')")
                .fetch_all(&pool)
                .await?;
        if !credential_columns.iter().any(|name| name == "recovered_at") {
            sqlx::query("ALTER TABLE credential ADD COLUMN recovered_at INTEGER")
                .execute(&pool)
                .await?;
        }
        super::reviewer::schema(&pool).await?;
        let dummy_password =
            tokio::task::spawn_blocking(|| auth::hash_password(&random())).await??;
        Ok(Arc::new(Self {
            origin,
            node_control: Default::default(),
            node_lifecycle: Default::default(),
            webauthn,
            pool,
            pending: Default::default(),
            password_login: Default::default(),
            dummy_password,
            admissions: Default::default(),
            active: Default::default(),
            socket_root: Default::default(),
        }))
    }

    pub async fn mint_voucher(&self, tenant: &str) -> anyhow::Result<String> {
        ensure!(super::proxy::valid_tenant(tenant), "invalid tenant");
        sqlx::query("INSERT OR IGNORE INTO entitlement(tenant) VALUES (?)")
            .bind(tenant)
            .execute(&self.pool)
            .await?;
        let voucher = random();
        let inserted = sqlx::query("INSERT INTO voucher(hash,tenant,expires) SELECT ?,?,? WHERE NOT EXISTS(SELECT 1 FROM subject WHERE tenant=?) ON CONFLICT(tenant) DO UPDATE SET hash=excluded.hash,expires=excluded.expires")
            .bind(auth::hash_key(&voucher)).bind(tenant).bind(Utc::now().timestamp()+900).bind(tenant).execute(&self.pool).await?;
        ensure!(inserted.rows_affected() == 1, "tenant already claimed");
        Ok(format!("{}/claim#{voucher}", self.origin))
    }

    async fn limit_start(&self, browser: &str) -> anyhow::Result<()> {
        let mut pending = self.pending.lock().await;
        let now = Instant::now();
        pending
            .starts
            .retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
        let browser = auth::hash_key(browser);
        ensure!(
            pending.starts.len() < 1000 || pending.starts.contains_key(&browser),
            "too many starts"
        );
        let (_, count) = pending.starts.entry(browser).or_insert((now, 0));
        ensure!(*count < 10, "too many starts");
        *count += 1;
        Ok(())
    }

    async fn remember(&self, browser: &str, ceremony: Ceremony) -> anyhow::Result<String> {
        let mut pending = self.pending.lock().await;
        let browser = auth::hash_key(browser);
        let now = Instant::now();
        pending
            .enrollment
            .retain(|_, p| p.expires > now && p.browser != browser);
        pending
            .login
            .retain(|_, p| p.expires > now && p.browser != browser);
        let login = matches!(&ceremony, Ceremony::Authenticate { .. });
        let pool = match &ceremony {
            Ceremony::Register { .. } => &mut pending.enrollment,
            Ceremony::Authenticate { .. } => &mut pending.login,
        };
        let owner = match &ceremony {
            Ceremony::Register {
                subject, voucher, ..
            } => voucher.as_ref().unwrap_or(subject),
            Ceremony::Authenticate { subject, .. } => subject,
        }
        .clone();
        if login {
            ensure!(
                pool.values().filter(|p| p.owner == owner).count() < 5,
                "too many ceremonies for subject"
            );
        } else {
            pool.retain(|_, p| p.owner != owner);
        }
        ensure!(pool.len() < 1000, "too many ceremonies");
        let id = random();
        pool.insert(
            auth::hash_key(&id),
            Pending {
                browser,
                owner,
                expires: now + Duration::from_secs(300),
                ceremony,
            },
        );
        Ok(id)
    }

    async fn take(&self, browser: &str, id: &str) -> anyhow::Result<Ceremony> {
        let mut pending = self.pending.lock().await;
        let key = auth::hash_key(id);
        let pool = if pending.enrollment.contains_key(&key) {
            &mut pending.enrollment
        } else {
            &mut pending.login
        };
        let p = pool.get(&key).context("ceremony expired")?;
        ensure!(
            p.expires > Instant::now()
                && auth::constant_time_eq(&p.browser, &auth::hash_key(browser)),
            "invalid ceremony"
        );
        Ok(pool.remove(&key).context("ceremony expired")?.ceremony)
    }

    pub(crate) async fn cleanup(&self) -> anyhow::Result<()> {
        self.retry_worker_revocations().await?;
        let mut pending = self.pending.lock().await;
        let now = Instant::now();
        pending.enrollment.retain(|_, p| p.expires > now);
        pending.login.retain(|_, p| p.expires > now);
        pending
            .starts
            .retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
        drop(pending);
        sqlx::query("DELETE FROM session WHERE expires<=?")
            .bind(Utc::now().timestamp())
            .execute(&self.pool)
            .await?;
        let mut tx = self.pool.begin().await?;
        for statement in [
            "DELETE FROM credential WHERE subject IN (SELECT id FROM subject WHERE pending_until<=unixepoch())",
            "DELETE FROM session WHERE subject IN (SELECT id FROM subject WHERE pending_until<=unixepoch())",
            "DELETE FROM recovery WHERE subject IN (SELECT id FROM subject WHERE pending_until<=unixepoch())",
            "DELETE FROM subject WHERE pending_until<=unixepoch()",
        ] {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        sqlx::query("DELETE FROM invitation WHERE expires<=?")
            .bind(Utc::now().timestamp())
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM voucher WHERE expires<=?")
            .bind(Utc::now().timestamp())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn logout(&self, token: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM session WHERE hash=?")
            .bind(auth::hash_key(token))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn keys(&self, subject: &str) -> anyhow::Result<Vec<Passkey>> {
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT passkey FROM credential WHERE subject=?")
                .bind(subject)
                .fetch_all(&self.pool)
                .await?;
        keys.into_iter()
            .map(|k| Ok(serde_json::from_str(&k)?))
            .collect()
    }

    pub(crate) async fn register_start(
        &self,
        browser: &str,
        voucher: Option<&str>,
        session: Option<&str>,
    ) -> anyhow::Result<(String, CreationChallengeResponse)> {
        let (subject, voucher, session) = if let Some(voucher) = voucher {
            let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM (SELECT hash,expires FROM voucher v WHERE NOT EXISTS(SELECT 1 FROM subject s WHERE s.tenant=v.tenant) UNION ALL SELECT hash,expires FROM invitation) WHERE hash=? AND expires>?)")
                .bind(auth::hash_key(voucher)).bind(Utc::now().timestamp()).fetch_one(&self.pool).await?;
            ensure!(valid, "invalid voucher");
            (
                Uuid::new_v4().to_string(),
                Some(auth::hash_key(voucher)),
                None,
            )
        } else {
            let session = session.context("sign in first")?;
            let subject = sqlx::query_scalar(
                "SELECT subject FROM session WHERE hash=? AND expires>? AND (kind='recovery' OR (kind='passkey' AND uv>?))",
            )
            .bind(auth::hash_key(session))
            .bind(Utc::now().timestamp())
            .bind(Utc::now().timestamp() - 300)
            .fetch_optional(&self.pool)
            .await?
            .context("fresh verification required")?;
            (subject, None, Some(auth::hash_key(session)))
        };
        self.limit_start(voucher.as_deref().unwrap_or(&subject))
            .await?;
        let keys = self.keys(&subject).await?;
        let (options, state) = self.webauthn.start_passkey_registration(
            Uuid::parse_str(&subject)?,
            &subject,
            "Fetchira account",
            Some(keys.iter().map(|k| k.cred_id().clone()).collect()),
        )?;
        let id = self
            .remember(
                browser,
                Ceremony::Register {
                    subject,
                    voucher,
                    session,
                    state,
                },
            )
            .await?;
        Ok((id, options))
    }

    pub(crate) async fn register_finish(
        &self,
        browser: &str,
        id: &str,
        voucher: Option<&str>,
        credential: &RegisterPublicKeyCredential,
    ) -> anyhow::Result<(String, String)> {
        let Ceremony::Register {
            subject,
            voucher: expected,
            session,
            state,
        } = self.take(browser, id).await?
        else {
            bail!("wrong ceremony")
        };
        ensure!(expected == voucher.map(auth::hash_key), "invalid voucher");
        let passkey = self
            .webauthn
            .finish_passkey_registration(credential, &state)?;
        let _guard = self.admissions.lock().await;
        let mut tx = self.pool.begin().await?;
        let mut recovered_at: Option<i64> = None;
        let mut revoke = false;
        if let Some(hash) = expected {
            sqlx::query("UPDATE invitation SET hash=hash WHERE hash=?")
                .bind(&hash)
                .execute(&mut *tx)
                .await?;
            let tenant: Option<String> = sqlx::query_scalar(
                "DELETE FROM voucher WHERE hash=? AND expires>? RETURNING tenant",
            )
            .bind(&hash)
            .bind(Utc::now().timestamp())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(tenant) = tenant {
                sqlx::query("INSERT INTO subject(id,tenant) SELECT ?,? WHERE NOT EXISTS(SELECT 1 FROM subject WHERE tenant=?)")
                    .bind(&subject).bind(&tenant).bind(&tenant).execute(&mut *tx).await?;
            } else {
                Self::accept_invitation(&mut tx, &hash, &subject).await?;
            }
        } else {
            let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session WHERE hash=? AND subject=? AND expires>? AND (kind='recovery' OR (kind='passkey' AND uv>?)))").bind(&session).bind(&subject).bind(Utc::now().timestamp()).bind(Utc::now().timestamp()-300).fetch_one(&mut *tx).await?;
            ensure!(valid, "fresh verification required");
            let recovery: bool =
                sqlx::query_scalar("SELECT kind='recovery' FROM session WHERE hash=?")
                    .bind(&session)
                    .fetch_one(&mut *tx)
                    .await?;
            recovered_at = sqlx::query_scalar("SELECT c.recovered_at FROM session s JOIN credential c ON c.id=s.credential WHERE s.hash=?").bind(&session).fetch_optional(&mut *tx).await?.flatten();
            if recovery {
                recovered_at = Some(Utc::now().timestamp());
                revoke = true;
                Self::revoke_subject_access(&mut tx, &subject).await?;
                sqlx::query("DELETE FROM session WHERE subject=?")
                    .bind(&subject)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query("INSERT INTO credential(id,subject,passkey,recovered_at) VALUES (?,?,?,?)")
            .bind(serde_json::to_string(passkey.cred_id())?)
            .bind(&subject)
            .bind(serde_json::to_string(&passkey)?)
            .bind(recovered_at)
            .execute(&mut *tx)
            .await?;
        let token = random();
        sqlx::query("INSERT INTO session(hash,subject,expires,uv,credential) VALUES (?,?,?,?,?)")
            .bind(auth::hash_key(&token))
            .bind(&subject)
            .bind(Utc::now().timestamp() + 3600)
            .bind(Utc::now().timestamp())
            .bind(serde_json::to_string(passkey.cred_id())?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if revoke {
            self.finish_subject_revocation(&subject).await?;
        }
        Ok((subject, token))
    }

    pub(crate) async fn login_start(
        &self,
        browser: &str,
        subject: &str,
    ) -> anyhow::Result<(String, RequestChallengeResponse)> {
        let keys = self.keys(subject).await?;
        ensure!(!keys.is_empty(), "identity verification failed");
        self.limit_start(subject).await?;
        let (options, state) = self.webauthn.start_passkey_authentication(&keys)?;
        let id = self
            .remember(
                browser,
                Ceremony::Authenticate {
                    subject: subject.to_string(),
                    state,
                },
            )
            .await?;
        Ok((id, options))
    }

    pub(crate) async fn login_finish(
        &self,
        browser: &str,
        id: &str,
        credential: &PublicKeyCredential,
    ) -> anyhow::Result<String> {
        let Ceremony::Authenticate { subject, state } = self.take(browser, id).await? else {
            bail!("wrong ceremony")
        };
        let verified = self
            .webauthn
            .finish_passkey_authentication(credential, &state)?;
        ensure!(verified.user_verified(), "user verification required");
        let mut tx = self.pool.begin().await?;
        let id = serde_json::to_string(verified.cred_id())?;
        sqlx::query("UPDATE credential SET id=id WHERE id=?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        let raw: String =
            sqlx::query_scalar("SELECT passkey FROM credential WHERE id=? AND subject=?")
                .bind(&id)
                .bind(&subject)
                .fetch_one(&mut *tx)
                .await?;
        let mut key: Passkey = serde_json::from_str(&raw)?;
        let stored: Credential = key.clone().into();
        ensure!(
            (verified.counter() == 0 && stored.counter == 0) || verified.counter() > stored.counter,
            "credential counter regression"
        );
        key.update_credential(&verified);
        sqlx::query("UPDATE credential SET passkey=? WHERE id=?")
            .bind(serde_json::to_string(&key)?)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        let token = random();
        sqlx::query("INSERT INTO session(hash,subject,expires,uv,credential) VALUES (?,?,?,?,?)")
            .bind(auth::hash_key(&token))
            .bind(&subject)
            .bind(Utc::now().timestamp() + 3600)
            .bind(Utc::now().timestamp())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        ensure!(
            self::active_subject(&mut tx, &subject).await?,
            "member removed"
        );
        tx.commit().await?;
        Ok(token)
    }

    pub async fn subject(&self, token: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT subject FROM session WHERE hash=? AND expires>? AND (kind='passkey' OR (kind='password' AND subject IN (SELECT p.subject FROM reviewer_password p JOIN subject s ON s.id=p.subject JOIN reviewer_tenant t ON t.tenant=s.tenant WHERE p.hash IS NOT NULL AND s.role='member'))) AND subject IN (SELECT id FROM subject WHERE removed=0 AND pending_until IS NULL)",
        )
        .bind(auth::hash_key(token))
        .bind(Utc::now().timestamp())
        .fetch_optional(&self.pool)
        .await?)
    }

    pub(crate) async fn recovery_codes(&self, token: &str) -> anyhow::Result<Vec<String>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE session SET hash=hash WHERE hash=?")
            .bind(auth::hash_key(token))
            .execute(&mut *tx)
            .await?;
        let subject: String = sqlx::query_scalar(
            "SELECT subject FROM session WHERE hash=? AND expires>? AND kind='passkey' AND subject IN (SELECT id FROM subject WHERE removed=0 AND pending_until IS NULL) AND uv>?",
        )
        .bind(auth::hash_key(token))
        .bind(Utc::now().timestamp())
        .bind(Utc::now().timestamp() - 300)
        .fetch_optional(&mut *tx)
        .await?
        .context("fresh verification required")?;
        Self::require_established_factor(&mut tx, token).await?;
        sqlx::query("DELETE FROM recovery WHERE subject=?")
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        let codes: Vec<String> = (0..10).map(|_| random()).collect();
        for code in &codes {
            sqlx::query("INSERT INTO recovery(hash,subject) VALUES (?,?)")
                .bind(auth::hash_key(code))
                .bind(&subject)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(codes)
    }

    pub(crate) async fn remove_other_factors(&self, token: &str) -> anyhow::Result<()> {
        let _guard = self.admissions.lock().await;
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE session SET hash=hash WHERE hash=?")
            .bind(auth::hash_key(token))
            .execute(&mut *tx)
            .await?;
        let (subject, credential): (String, String) = sqlx::query_as("SELECT subject,credential FROM session WHERE hash=? AND expires>unixepoch() AND uv>unixepoch()-300 AND kind='passkey' AND credential IS NOT NULL AND subject IN (SELECT id FROM subject WHERE removed=0 AND pending_until IS NULL)")
            .bind(auth::hash_key(token)).fetch_optional(&mut *tx).await?.context("fresh verification required")?;
        Self::require_established_factor(&mut tx, token).await?;
        Self::revoke_subject_access(&mut tx, &subject).await?;
        sqlx::query("DELETE FROM credential WHERE subject=? AND id!=?")
            .bind(&subject)
            .bind(credential)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM session WHERE subject=? AND hash!=?")
            .bind(&subject)
            .bind(auth::hash_key(token))
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM recovery WHERE subject=?")
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.finish_subject_revocation(&subject).await?;
        Ok(())
    }

    async fn require_established_factor(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        token: &str,
    ) -> anyhow::Result<()> {
        let allowed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session s JOIN credential c ON c.id=s.credential AND c.subject=s.subject WHERE s.hash=? AND (c.recovered_at IS NULL OR c.recovered_at<=unixepoch()-604800))").bind(auth::hash_key(token)).fetch_one(&mut **tx).await?;
        ensure!(allowed, "recovery passkey must wait seven days");
        Ok(())
    }

    pub(crate) async fn recovery_notice(&self, token: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT datetime(MAX(recovered_at), 'unixepoch') FROM credential WHERE subject=(SELECT subject FROM session WHERE hash=? AND expires>unixepoch() AND kind='passkey') AND recovered_at>unixepoch()-604800").bind(auth::hash_key(token)).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn recover(&self, code: &str) -> anyhow::Result<(String, String)> {
        let mut tx = self.pool.begin().await?;
        let subject: String =
            sqlx::query_scalar("DELETE FROM recovery WHERE hash=? RETURNING subject")
                .bind(auth::hash_key(code))
                .fetch_optional(&mut *tx)
                .await?
                .context("invalid recovery code")?;
        let token = random();
        sqlx::query(
            "INSERT INTO session(hash,subject,expires,uv,kind) VALUES (?,?,?,?,'recovery')",
        )
        .bind(auth::hash_key(&token))
        .bind(&subject)
        .bind(Utc::now().timestamp() + 300)
        .bind(0_i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((subject, token))
    }

    pub(crate) async fn has_subject(&self, subject: &str) -> bool {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject WHERE id=? AND removed=0 AND pending_until IS NULL)")
            .bind(subject)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(false)
    }
}

async fn active_subject(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    subject: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM subject WHERE id=? AND removed=0 AND pending_until IS NULL)",
    )
    .bind(subject)
    .fetch_one(&mut **tx)
    .await?)
}

impl Identity {
    pub(crate) fn node_lifecycle(&self, tenant: &str) -> Arc<Mutex<()>> {
        self.node_lifecycle
            .lock()
            .unwrap()
            .entry(tenant.to_string())
            .or_default()
            .clone()
    }
    pub(crate) async fn node_admits(&self, tenant: &str, export: bool) -> anyhow::Result<bool> {
        if !self.node_control.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(true);
        }
        let row = sqlx::query("SELECT readiness,pending,fresh,body FROM node.tenants WHERE id=? AND NOT EXISTS(SELECT 1 FROM node.tombstones WHERE id=?)")
            .bind(tenant).bind(tenant).fetch_optional(&self.pool).await?;
        use sqlx::Row;
        let Some(row) = row else {
            return Ok(false);
        };
        if row.get::<bool, _>("pending") || !row.get::<bool, _>("fresh") {
            return Ok(false);
        }
        let body: serde_json::Value = serde_json::from_str(&row.get::<String, _>("body"))?;
        let now = Utc::now().timestamp();
        if body["delete_at"].as_i64().is_some_and(|end| end <= now) {
            return Ok(false);
        }
        let readiness: String = row.get("readiness");
        if body["service_until"].as_i64().is_some_and(|end| end <= now)
            && readiness != "export_only"
        {
            return Ok(false);
        }
        Ok(if readiness == "export_only" {
            export
        } else {
            matches!(readiness.as_str(), "ready" | "unclaimed")
        })
    }
    pub(crate) async fn delete_tenant_identity(&self, tenant: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        for statement in [
            "DELETE FROM credential WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM session WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM recovery WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM reviewer_password WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM member_usage WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM identity_grant WHERE tenant=?",
            "DELETE FROM pending_worker_revocation WHERE tenant=?",
            "DELETE FROM subject WHERE tenant=?",
            "DELETE FROM invitation WHERE tenant=?",
            "DELETE FROM voucher WHERE tenant=?",
            "DELETE FROM entitlement WHERE tenant=?",
            "DELETE FROM tenant_admission WHERE tenant=?",
            "DELETE FROM reviewer_tenant WHERE tenant=?",
        ] { sqlx::query(statement).bind(tenant).execute(&mut *tx).await?; }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn revoke_tenant(&self, tenant: &str) -> anyhow::Result<()> {
        let _guard = self.admissions.lock().await;
        let mut tx = self.pool.begin().await?;
        let subjects: Vec<String> = sqlx::query_scalar("SELECT id FROM subject WHERE tenant=?")
            .bind(tenant)
            .fetch_all(&mut *tx)
            .await?;
        for statement in [
            "UPDATE subject SET removed=1,generation=generation+1 WHERE tenant=? AND removed=0",
            "UPDATE identity_grant SET revoked=1 WHERE tenant=?",
            "DELETE FROM session WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM recovery WHERE subject IN (SELECT id FROM subject WHERE tenant=?)",
            "DELETE FROM voucher WHERE tenant=?",
            "DELETE FROM invitation WHERE tenant=?",
            "INSERT OR IGNORE INTO pending_worker_revocation(tenant,subject) SELECT tenant,id FROM subject WHERE tenant=?",
        ] { sqlx::query(statement).bind(tenant).execute(&mut *tx).await?; }
        tx.commit().await?;
        for subject in &subjects {
            self.active.cancel(subject);
        }
        drop(_guard);
        for subject in subjects {
            self.active.wait(&subject).await;
        }
        self.retry_worker_revocations().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};

    const ORIGIN: &str = "https://gateway.example";

    #[tokio::test]
    async fn public_origin_allows_loopback_http_only() {
        assert!(Identity::open(
            Path::new(":memory:"),
            &Url::parse("http://localhost:7879").unwrap()
        )
        .await
        .is_ok());
        assert!(Identity::open(
            Path::new(":memory:"),
            &Url::parse("http://gateway.example").unwrap()
        )
        .await
        .is_err());
    }

    async fn identity() -> Arc<Identity> {
        Identity::open(Path::new(":memory:"), &Url::parse(ORIGIN).unwrap())
            .await
            .unwrap()
    }

    async fn claim(
        st: &Identity,
        device: &mut SoftPasskey,
        voucher: &str,
    ) -> anyhow::Result<(String, String)> {
        let (id, options) = st.register_start("browser", Some(voucher), None).await?;
        let credential = device
            .do_registration(Url::parse(ORIGIN)?, options)
            .unwrap();
        st.register_finish("browser", &id, Some(voucher), &credential)
            .await
    }

    async fn login(
        st: &Identity,
        device: &mut SoftPasskey,
        subject: &str,
    ) -> anyhow::Result<String> {
        let (id, options) = st.login_start("browser", subject).await?;
        let credential = device
            .do_authentication(Url::parse(ORIGIN)?, options)
            .map_err(|_| anyhow::anyhow!("authentication failed"))?;
        st.login_finish("browser", &id, &credential).await
    }

    #[tokio::test]
    async fn claim_login_recovery_and_fresh_factors() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let voucher = link.split_once('#').unwrap().1;
        let mut device = SoftPasskey::new(true);
        let (subject, _token) = claim(&st, &mut device, voucher).await.unwrap();
        assert!(claim(&st, &mut device, voucher).await.is_err());
        assert!(st.mint_voucher("tenant").await.is_err());
        let token = login(&st, &mut device, &subject).await.unwrap();
        assert_eq!(st.subject(&token).await.unwrap(), Some(subject.clone()));
        let codes = st.recovery_codes(&token).await.unwrap();
        st.bind_grant("before-recovery", &subject, "resource", &["mcp".into()])
            .await
            .unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let lease = st
            .admit("before-recovery", cancellation.clone())
            .await
            .unwrap();
        let stopped = tokio::spawn(async move {
            cancellation.cancelled().await;
            drop(lease);
        });
        let (recovered, recovery) = st.recover(&codes[0]).await.unwrap();
        assert_eq!(recovered, subject);
        assert!(st.recover(&codes[0]).await.is_err());
        assert!(st.subject(&recovery).await.unwrap().is_none());
        assert!(st.recovery_codes(&recovery).await.is_err());
        let (id, options) = st
            .register_start("browser", None, Some(&recovery))
            .await
            .unwrap();
        let mut second = SoftPasskey::new(true);
        let credential = second
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (_, replacement) = st
            .register_finish("browser", &id, None, &credential)
            .await
            .unwrap();
        assert_eq!(
            st.subject(&replacement).await.unwrap(),
            Some(subject.clone())
        );
        stopped.await.unwrap();
        assert!(st.grant("before-recovery", None, false).await.is_err());
        assert!(st.subject(&token).await.unwrap().is_none());
        assert!(st.recovery_codes(&replacement).await.is_err());
        assert!(st.remove_other_factors(&replacement).await.is_err());
        assert!(st.recovery_notice(&replacement).await.unwrap().is_some());
        let original = login(&st, &mut device, &subject).await.unwrap();
        let (extra_id, extra_options) = st
            .register_start("extra", None, Some(&replacement))
            .await
            .unwrap();
        let mut extra = SoftPasskey::new(true);
        let extra_credential = extra
            .do_registration(Url::parse(ORIGIN).unwrap(), extra_options)
            .unwrap();
        let (_, extra_session) = st
            .register_finish("extra", &extra_id, None, &extra_credential)
            .await
            .unwrap();
        assert!(st.remove_other_factors(&extra_session).await.is_err());
        assert!(st.recovery_codes(&extra_session).await.is_err());
        sqlx::query(
            "UPDATE credential SET recovered_at=unixepoch()-604800 WHERE recovered_at IS NOT NULL",
        )
        .execute(&st.pool)
        .await
        .unwrap();
        assert!(st.recovery_codes(&replacement).await.is_ok());
        assert!(st.recovery_notice(&replacement).await.unwrap().is_none());
        sqlx::query(
            "UPDATE credential SET recovered_at=unixepoch() WHERE recovered_at IS NOT NULL",
        )
        .execute(&st.pool)
        .await
        .unwrap();
        st.remove_other_factors(&original).await.unwrap();
        assert!(st.subject(&replacement).await.unwrap().is_none());
        assert!(login(&st, &mut second, &subject).await.is_err());
        assert!(login(&st, &mut extra, &subject).await.is_err());
        assert!(st
            .register_start("browser", None, Some(&recovery))
            .await
            .is_err());
        let token = login(&st, &mut device, &subject).await.unwrap();
        let (pending, options) = st
            .register_start("browser", None, Some(&token))
            .await
            .unwrap();
        let credential = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        sqlx::query("UPDATE session SET uv=0")
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st
            .register_finish("browser", &pending, None, &credential)
            .await
            .is_err());
        assert!(st
            .register_start("browser", None, Some(&token))
            .await
            .is_err());
        assert!(st.recovery_codes(&token).await.is_err());
    }

    #[tokio::test]
    async fn recovered_factor_can_remove_others_after_seven_days() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let mut device = SoftPasskey::new(true);
        let (_, token) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        sqlx::query("UPDATE credential SET recovered_at=unixepoch()-604700")
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st.remove_other_factors(&token).await.is_err());
        sqlx::query("UPDATE credential SET recovered_at=unixepoch()-604800")
            .execute(&st.pool)
            .await
            .unwrap();
        st.remove_other_factors(&token).await.unwrap();
        assert!(st.subject(&token).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn login_challenges_preserve_other_browsers() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let mut device = SoftPasskey::new(true);
        let (subject, _) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        let (first, options) = st.login_start("first", &subject).await.unwrap();
        let credential = device
            .do_authentication(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        for browser in ["second", "third", "fourth", "fifth"] {
            st.login_start(browser, &subject).await.unwrap();
        }
        assert!(st.login_start("sixth", &subject).await.is_err());
        let (old, _) = st.login_start("second", &subject).await.unwrap();
        st.login_start("second", &subject).await.unwrap();
        assert!(st.take("second", &old).await.is_err());
        assert!(st.login_finish("first", &first, &credential).await.is_ok());
    }

    #[tokio::test]
    async fn remove_other_passkeys_and_sessions_requires_fresh_verification() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let mut first = SoftPasskey::new(true);
        let (subject, old) = claim(&st, &mut first, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        let codes = st.recovery_codes(&old).await.unwrap();
        let (id, options) = st
            .register_start("browser", None, Some(&old))
            .await
            .unwrap();
        let mut second = SoftPasskey::new(true);
        let credential = second
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (_, token) = st
            .register_finish("browser", &id, None, &credential)
            .await
            .unwrap();
        sqlx::query("UPDATE session SET uv=0 WHERE hash=?")
            .bind(auth::hash_key(&token))
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st.remove_other_factors(&token).await.is_err());
        let token = login(&st, &mut second, &subject).await.unwrap();
        st.bind_grant("old-grant", &subject, "resource", &["mcp".into()])
            .await
            .unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let lease = st.admit("old-grant", cancellation.clone()).await.unwrap();
        let stopped = tokio::spawn(async move {
            cancellation.cancelled().await;
            drop(lease);
        });
        st.remove_other_factors(&token).await.unwrap();
        stopped.await.unwrap();
        assert!(st.grant("old-grant", None, false).await.is_err());
        st.bind_grant("new-grant", &subject, "resource", &["mcp".into()])
            .await
            .unwrap();
        assert!(st
            .admit("new-grant", tokio_util::sync::CancellationToken::new())
            .await
            .is_ok());
        assert_eq!(st.subject(&token).await.unwrap(), Some(subject.clone()));
        assert!(st.subject(&old).await.unwrap().is_none());
        assert!(st.recover(&codes[0]).await.is_err());
        assert!(login(&st, &mut first, &subject).await.is_err());
        assert!(login(&st, &mut second, &subject).await.is_ok());
    }

    #[tokio::test]
    async fn deletion_purges_identity_but_revocation_preserves_credentials() {
        let st = identity().await;
        let mut device = SoftPasskey::new(true);
        let link = st.mint_voucher("tenant").await.unwrap();
        let (subject, token) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        st.recovery_codes(&token).await.unwrap();
        sqlx::query("INSERT INTO member_usage VALUES (?,'2026-11-29',1)")
            .bind(&subject)
            .execute(&st.pool)
            .await
            .unwrap();
        st.revoke_tenant("tenant").await.unwrap();
        assert_eq!(st.keys(&subject).await.unwrap().len(), 1);
        st.delete_tenant_identity("tenant").await.unwrap();
        st.delete_tenant_identity("tenant").await.unwrap();
        for table in [
            "subject",
            "credential",
            "session",
            "recovery",
            "entitlement",
            "member_usage",
        ] {
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(&st.pool)
                    .await
                    .unwrap();
            assert_eq!(count, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn concurrent_claim_has_one_winner() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let voucher = link.split_once('#').unwrap().1;
        let (a, options) = st
            .register_start("browser", Some(voucher), None)
            .await
            .unwrap();
        let first = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (b, options) = st
            .register_start("browser2", Some(voucher), None)
            .await
            .unwrap();
        let second = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (a, b) = tokio::join!(
            st.register_finish("browser", &a, Some(voucher), &first),
            st.register_finish("browser2", &b, Some(voucher), &second)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subject")
            .fetch_one(&st.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn expiry_reissue_and_registration_uv() {
        let st = identity().await;
        let old = st.mint_voucher("tenant").await.unwrap();
        let new = st.mint_voucher("tenant").await.unwrap();
        assert!(st
            .register_start("browser", Some(old.split_once('#').unwrap().1), None)
            .await
            .is_err());
        let voucher = new.split_once('#').unwrap().1;
        let (id, options) = st
            .register_start("browser", Some(voucher), None)
            .await
            .unwrap();
        let mut device = SoftPasskey::new(false);
        assert!(device
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .is_err());
        let (id2, options) = st
            .register_start("browser", Some(voucher), None)
            .await
            .unwrap();
        let credential = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        sqlx::query("UPDATE voucher SET expires=0")
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st
            .register_finish("browser", &id2, Some(voucher), &credential)
            .await
            .is_err());
        assert!(st
            .register_start("browser", Some(voucher), None)
            .await
            .is_err());
        assert!(st.take("other-browser", &id).await.is_err());
    }

    #[tokio::test]
    async fn floods_replacement_and_start_limits() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let mut device = SoftPasskey::new(true);
        let (subject, _) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        let link = st.mint_voucher("second").await.unwrap();
        let voucher = link.split_once('#').unwrap().1;
        let (claim_id, _) = st
            .register_start("claimant", Some(voucher), None)
            .await
            .unwrap();
        for i in 0..1100 {
            assert!(st
                .login_start(&format!("unknown-{i}"), "unknown")
                .await
                .is_err());
        }
        assert!(st.pending.lock().await.login.is_empty());
        for i in 0..5 {
            st.login_start(&format!("attacker-{i}"), &subject)
                .await
                .unwrap();
        }
        assert!(st.login_start("another-browser", &subject).await.is_err());
        assert_eq!(st.pending.lock().await.login.len(), 5);
        assert!(st.take("claimant", &claim_id).await.is_ok());
        for i in 0..9 {
            st.register_start(&format!("enrollment-{i}"), Some(voucher), None)
                .await
                .unwrap();
        }
        assert!(st
            .register_start("another-browser", Some(voucher), None)
            .await
            .is_err());
        assert_eq!(st.pending.lock().await.enrollment.len(), 1);
    }

    #[tokio::test]
    async fn cleanup_removes_expired_state() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let (_, token) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        let link = st.mint_voucher("other").await.unwrap();
        st.register_start("other", Some(link.split_once('#').unwrap().1), None)
            .await
            .unwrap();
        for p in st.pending.lock().await.enrollment.values_mut() {
            p.expires = Instant::now();
        }
        sqlx::query("UPDATE session SET expires=0")
            .execute(&st.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE voucher SET expires=0")
            .execute(&st.pool)
            .await
            .unwrap();
        st.cleanup().await.unwrap();
        assert!(st.pending.lock().await.enrollment.is_empty());
        assert!(st.subject(&token).await.unwrap().is_none());
        let count: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM session)+(SELECT COUNT(*) FROM voucher)",
        )
        .fetch_one(&st.pool)
        .await
        .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn server_rejects_unverified_responses() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let voucher = link.split_once('#').unwrap().1;
        let (id, mut options) = st
            .register_start("browser", Some(voucher), None)
            .await
            .unwrap();
        options
            .public_key
            .authenticator_selection
            .as_mut()
            .unwrap()
            .user_verification = serde_json::from_str("\"preferred\"").unwrap();
        let credential = SoftPasskey::new(false)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        assert!(st
            .register_finish("browser", &id, Some(voucher), &credential)
            .await
            .is_err());
        let mut device = SoftPasskey::new(true);
        let (subject, _) = claim(&st, &mut device, voucher).await.unwrap();
        let (id, mut options) = st.login_start("browser", &subject).await.unwrap();
        options.public_key.user_verification = serde_json::from_str("\"preferred\"").unwrap();
        let credential = device
            .do_authentication(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        assert!(st.login_finish("browser", &id, &credential).await.is_err());
    }

    #[tokio::test]
    async fn wrong_origin_rp_and_regressed_counter() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let mut device = SoftPasskey::new(true);
        let (subject, _) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        for origin in ["https://other.example", "https://sub.gateway.example"] {
            let (id, options) = st.login_start("browser", &subject).await.unwrap();
            let mut credential = device
                .do_authentication(Url::parse(ORIGIN).unwrap(), options)
                .unwrap();
            let mut client: serde_json::Value =
                serde_json::from_slice(credential.response.client_data_json.as_ref()).unwrap();
            client["origin"] = json_value(origin);
            credential.response.client_data_json = serde_json::to_vec(&client).unwrap();
            assert!(st.login_finish("browser", &id, &credential).await.is_err());
        }
        let (id, mut options) = st.login_start("browser", &subject).await.unwrap();
        options.public_key.rp_id = "other.example".into();
        assert!(device
            .do_authentication(Url::parse(ORIGIN).unwrap(), options)
            .is_err());
        assert!(st.take("browser", &id).await.is_ok());
        let wrong_rp = WebauthnBuilder::new("example", &Url::parse(ORIGIN).unwrap())
            .unwrap()
            .build()
            .unwrap();
        let (options, state) = wrong_rp
            .start_passkey_authentication(&st.keys(&subject).await.unwrap())
            .unwrap();
        let id = st
            .remember(
                "browser",
                Ceremony::Authenticate {
                    subject: subject.clone(),
                    state,
                },
            )
            .await
            .unwrap();
        let credential = device
            .do_authentication(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        assert!(st.login_finish("browser", &id, &credential).await.is_err());
        login(&st, &mut device, &subject).await.unwrap();
        let raw: String = sqlx::query_scalar("SELECT passkey FROM credential")
            .fetch_one(&st.pool)
            .await
            .unwrap();
        let key: Passkey = serde_json::from_str(&raw).unwrap();
        let mut cred: Credential = key.into();
        cred.counter = 1_000_000;
        sqlx::query("UPDATE credential SET passkey=?")
            .bind(serde_json::to_string(&Passkey::from(cred)).unwrap())
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(login(&st, &mut device, &subject).await.is_err());
    }

    #[tokio::test]
    async fn invitations_capacity_expiry_and_immutable_binding() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let (_, owner) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        assert!(st.invite(&owner, "Member").await.is_err());
        st.set_entitlement("tenant", "team", false).await.unwrap();
        let revoked = st.invite(&owner, "Revoked").await.unwrap();
        let invitations = st.invitations(&owner).await.unwrap();
        st.revoke_invitation(&owner, invitations[0]["id"].as_str().unwrap())
            .await
            .unwrap();
        assert!(claim(
            &st,
            &mut SoftPasskey::new(true),
            revoked.split_once('#').unwrap().1
        )
        .await
        .is_err());
        let other_link = st.mint_voucher("other").await.unwrap();
        let (_, other_session) = claim(
            &st,
            &mut SoftPasskey::new(true),
            other_link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        let cross_tenant = st.invite(&owner, "Cross tenant").await.unwrap();
        assert!(st
            .accept(&other_session, cross_tenant.split_once('#').unwrap().1)
            .await
            .is_err());
        let mut subjects = Vec::new();
        for i in 0..4 {
            let link = st.invite(&owner, &format!("Member {i}")).await.unwrap();
            let (subject, token) = claim(
                &st,
                &mut SoftPasskey::new(true),
                link.split_once('#').unwrap().1,
            )
            .await
            .unwrap();
            assert!(st.member(&subject).await.is_err());
            assert!(st.subject(&token).await.unwrap().is_none());
            assert!(st
                .bind_grant("pending", &subject, "resource", &["mcp".into()])
                .await
                .is_err());
            st.approve(&owner, &subject).await.unwrap();
            assert!(st.invite(&token, "Other").await.is_err());
            assert_eq!(st.members(&token).await.unwrap().len(), 1);
            assert!(st.owner(&token, true).await.is_err());
            subjects.push(subject);
            assert!(claim(
                &st,
                &mut SoftPasskey::new(true),
                link.split_once('#').unwrap().1
            )
            .await
            .is_err());
        }
        assert_eq!(st.members(&owner).await.unwrap().len(), 5);
        st.pending.lock().await.starts.clear();
        let link = st.invite(&owner, "Full").await.unwrap();
        let (pending, _) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        assert!(st.approve(&owner, &pending).await.is_err());
        st.reject(&owner, &pending).await.unwrap();
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject WHERE id=?)")
            .bind(&pending)
            .fetch_one(&st.pool)
            .await
            .unwrap();
        assert!(!exists);
        let credentials: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM credential WHERE subject=?")
                .bind(&pending)
                .fetch_one(&st.pool)
                .await
                .unwrap();
        assert_eq!(credentials, 0);
        assert!(st
            .set_entitlement("tenant", "personal", false)
            .await
            .is_err());
        assert!(sqlx::query("UPDATE subject SET tenant='other' WHERE id=?")
            .bind(&subjects[0])
            .execute(&st.pool)
            .await
            .is_err());
        for subject in subjects {
            st.remove_member(&owner, &subject).await.unwrap();
        }
        st.set_entitlement("tenant", "personal", false)
            .await
            .unwrap();
        st.set_entitlement("tenant", "team", false).await.unwrap();
        let link = st.invite(&owner, "Expired").await.unwrap();
        let voucher = link.split_once('#').unwrap().1;
        let (pending, options) = st
            .register_start("expiry", Some(voucher), None)
            .await
            .unwrap();
        let credential = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        sqlx::query("UPDATE invitation SET expires=0")
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st
            .register_finish("expiry", &pending, Some(voucher), &credential)
            .await
            .is_err());
        assert!(claim(&st, &mut SoftPasskey::new(true), voucher)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn last_seat_acceptance_has_one_winner() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let (_, owner) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        st.set_entitlement("tenant", "team", false).await.unwrap();
        for i in 0..3 {
            let link = st.invite(&owner, &format!("Member {i}")).await.unwrap();
            let (subject, _) = claim(
                &st,
                &mut SoftPasskey::new(true),
                link.split_once('#').unwrap().1,
            )
            .await
            .unwrap();
            st.approve(&owner, &subject).await.unwrap();
        }
        let a = st.invite(&owner, "First").await.unwrap();
        let b = st.invite(&owner, "Second").await.unwrap();
        let a = a.split_once('#').unwrap().1;
        let b = b.split_once('#').unwrap().1;
        let (first, options) = st.register_start("first", Some(a), None).await.unwrap();
        let first_credential = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (second, options) = st.register_start("second", Some(b), None).await.unwrap();
        let second_credential = SoftPasskey::new(true)
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let (a, b) = tokio::join!(
            st.register_finish("first", &first, Some(a), &first_credential),
            st.register_finish("second", &second, Some(b), &second_credential)
        );
        let a = a.unwrap().0;
        let b = b.unwrap().0;
        let (first, second) = tokio::join!(st.approve(&owner, &a), st.approve(&owner, &b));
        assert_ne!(first.is_ok(), second.is_ok());
        assert!(st.member(&a).await.is_ok() != st.member(&b).await.is_ok());
    }

    #[tokio::test]
    async fn pending_members_expire_without_taking_a_seat() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let (_, owner) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        st.set_entitlement("tenant", "team", false).await.unwrap();
        let link = st.invite(&owner, "Pending").await.unwrap();
        let (subject, session) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        assert!(st.subject(&session).await.unwrap().is_none());
        st.set_entitlement("tenant", "personal", false)
            .await
            .unwrap();
        st.set_entitlement("tenant", "team", false).await.unwrap();
        sqlx::query("UPDATE subject SET pending_until=0 WHERE id=?")
            .bind(&subject)
            .execute(&st.pool)
            .await
            .unwrap();
        assert!(st.approve(&owner, &subject).await.is_err());
        st.cleanup().await.unwrap();
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject WHERE id=?)")
            .bind(&subject)
            .fetch_one(&st.pool)
            .await
            .unwrap();
        assert!(!exists);
    }

    #[tokio::test]
    async fn member_removal_revokes_identity_and_cancels_requests() {
        let st = identity().await;
        let link = st.mint_voucher("tenant").await.unwrap();
        let (_, owner) = claim(
            &st,
            &mut SoftPasskey::new(true),
            link.split_once('#').unwrap().1,
        )
        .await
        .unwrap();
        st.set_entitlement("tenant", "team", false).await.unwrap();
        let link = st.invite(&owner, "Member").await.unwrap();
        let mut device = SoftPasskey::new(true);
        let (subject, session) = claim(&st, &mut device, link.split_once('#').unwrap().1)
            .await
            .unwrap();
        assert!(st
            .accept(&session, link.split_once('#').unwrap().1)
            .await
            .is_err());
        st.approve(&owner, &subject).await.unwrap();
        for id in ["oauth", "key"] {
            st.bind_grant(id, &subject, "resource", &["mcp".into()])
                .await
                .unwrap();
        }
        assert!(st
            .bind_grant(
                "elevated",
                &subject,
                "resource",
                &["accounts:manage".into()]
            )
            .await
            .is_err());
        st.set_member_limit(&owner, &subject, 1).await.unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let lease = st.admit("oauth", token.clone()).await.unwrap();
        assert!(st
            .admit("key", tokio_util::sync::CancellationToken::new())
            .await
            .is_err());
        assert!(st.grant("key", Some("other"), false).await.is_err());
        let task = tokio::spawn(async move {
            token.cancelled().await;
            drop(lease);
        });
        st.remove_member(&owner, &subject).await.unwrap();
        task.await.unwrap();
        assert!(st.subject(&session).await.unwrap().is_none());
        assert!(login(&st, &mut device, &subject).await.is_err());
        for id in ["oauth", "key"] {
            assert!(st.grant(id, Some("resource"), false).await.is_err());
        }
        assert!(st.active.is_empty());
    }

    fn json_value(text: &str) -> serde_json::Value {
        serde_json::Value::String(text.into())
    }
}

use anyhow::{ensure, Context};
use axum::response::Response;
use sqlx::{sqlite::SqliteConnectOptions, SqlitePool};

use super::identity::{random, Identity};
use crate::auth;

pub(super) async fn schema(pool: &SqlitePool) -> anyhow::Result<()> {
    for statement in [
        "CREATE TABLE IF NOT EXISTS reviewer_tenant (tenant TEXT PRIMARY KEY)",
        "CREATE TABLE IF NOT EXISTS reviewer_password (subject TEXT PRIMARY KEY REFERENCES subject(id), hash TEXT)",
    ] {
        sqlx::query(statement).execute(pool).await?;
    }
    Ok(())
}

pub async fn command(args: Vec<String>) -> anyhow::Result<()> {
    let [action, path, tenant] = args.as_slice() else {
        anyhow::bail!("usage: fetchira reviewer create|rotate|disable IDENTITY_DB TENANT");
    };
    ensure!(
        matches!(action.as_str(), "create" | "rotate" | "disable"),
        "invalid action"
    );
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .busy_timeout(std::time::Duration::from_secs(10)),
        )
        .await?;
    schema(&pool).await?;
    let credentials = update(&pool, action, tenant).await?;
    if let Some((subject, password)) = credentials {
        println!("Login: {subject}\nPassword: {password}");
    }
    pool.close().await;
    Ok(())
}

async fn update(
    pool: &SqlitePool,
    action: &str,
    tenant: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let password = random();
    let hash = if action == "disable" {
        None
    } else {
        let password = password.clone();
        Some(tokio::task::spawn_blocking(move || auth::hash_password(&password)).await??)
    };
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE subject SET generation=generation WHERE tenant=?")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let subject = if action == "create" {
        let claimed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject s JOIN credential c ON c.subject=s.id WHERE s.tenant=? AND s.role='owner' AND s.removed=0 AND s.pending_until IS NULL)")
            .bind(tenant).fetch_one(&mut *tx).await?;
        ensure!(
            claimed,
            "claim the synthetic tenant with an owner passkey first"
        );
        let isolated: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM subject WHERE tenant=? AND (role!='owner' OR pending_until IS NOT NULL)) AND NOT EXISTS(SELECT 1 FROM invitation WHERE tenant=? AND expires>unixepoch())")
            .bind(tenant).bind(tenant).fetch_one(&mut *tx).await?;
        ensure!(isolated, "reviewer requires an isolated tenant");
        let available: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entitlement e WHERE e.tenant=? AND e.seats>(SELECT COUNT(*) FROM subject WHERE tenant=e.tenant AND removed=0 AND pending_until IS NULL))")
            .bind(tenant).fetch_one(&mut *tx).await?;
        ensure!(available, "reviewer requires an available member seat");
        sqlx::query("INSERT INTO reviewer_tenant(tenant) VALUES (?)")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .context("tenant already flagged; use rotate")?;
        let subject = random();
        sqlx::query(
            "INSERT INTO subject(id,tenant,role,label) VALUES (?,?,'member','Directory reviewer')",
        )
        .bind(&subject)
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO reviewer_password(subject,hash) VALUES (?,?)")
            .bind(&subject)
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        subject
    } else {
        let subject: String = sqlx::query_scalar("SELECT s.id FROM subject s JOIN reviewer_tenant t ON t.tenant=s.tenant JOIN reviewer_password p ON p.subject=s.id WHERE s.tenant=? AND s.role='member' AND s.removed=0 AND s.pending_until IS NULL")
            .bind(tenant).fetch_optional(&mut *tx).await?.context("flagged reviewer member required")?;
        sqlx::query("UPDATE reviewer_password SET hash=? WHERE subject=?")
            .bind(&hash)
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE subject SET generation=generation+1 WHERE id=?")
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE identity_grant SET revoked=1 WHERE subject=?")
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        for statement in [
            "DELETE FROM session WHERE subject=?",
            "DELETE FROM recovery WHERE subject=?",
        ] {
            sqlx::query(statement)
                .bind(&subject)
                .execute(&mut *tx)
                .await?;
        }
        subject
    };
    if action == "disable" {
        sqlx::query("DELETE FROM reviewer_password WHERE subject=?")
            .bind(&subject)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM reviewer_tenant WHERE tenant=?")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(hash.map(|_| (subject, password)))
}

impl Identity {
    pub(crate) async fn passkey_session(&self, token: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session WHERE hash=? AND kind='passkey' AND expires>unixepoch())")
            .bind(auth::hash_key(token)).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn password_sign_in(
        &self,
        subject: &str,
        password: String,
    ) -> Result<String, Box<Response>> {
        let failure = || {
            Box::new(super::reply(Err(anyhow::anyhow!(
                "identity verification failed"
            ))))
        };
        let hash: Option<String> = sqlx::query_scalar("SELECT p.hash FROM reviewer_password p JOIN subject s ON s.id=p.subject JOIN reviewer_tenant t ON t.tenant=s.tenant WHERE s.id=? AND s.role='member' AND s.removed=0 AND s.pending_until IS NULL AND p.hash IS NOT NULL")
            .bind(subject).fetch_optional(&self.pool).await.map_err(|_| failure())?;
        let valid = self
            .password_login
            .verify(
                password,
                hash.clone().unwrap_or_else(|| self.dummy_password.clone()),
            )
            .await?;
        if !valid || hash.is_none() {
            return Err(failure());
        }
        let token = random();
        let inserted = sqlx::query("INSERT INTO session(hash,subject,expires,uv,kind) SELECT ?,s.id,unixepoch()+3600,0,'password' FROM subject s JOIN reviewer_password p ON p.subject=s.id JOIN reviewer_tenant t ON t.tenant=s.tenant WHERE s.id=? AND s.role='member' AND s.removed=0 AND s.pending_until IS NULL AND p.hash=?")
            .bind(auth::hash_key(&token)).bind(subject).bind(hash).execute(&self.pool).await.map_err(|_| failure())?;
        if inserted.rows_affected() != 1 {
            return Err(failure());
        }
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn reviewer_login_is_restricted_and_rotation_revokes_access() {
        let identity = Identity::open(
            std::path::Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        identity.mint_voucher("synthetic").await.unwrap();
        identity
            .set_entitlement("synthetic", "team", false)
            .await
            .unwrap();
        sqlx::query("INSERT INTO subject(id,tenant) VALUES ('owner','synthetic')")
            .execute(&identity.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO credential(id,subject,passkey) VALUES ('credential','owner','{}')",
        )
        .execute(&identity.pool)
        .await
        .unwrap();
        for statement in [
            "INSERT INTO subject(id,tenant,role) VALUES ('customer','synthetic','member')",
            "INSERT INTO subject(id,tenant,role,pending_until) VALUES ('customer','synthetic','member',unixepoch()+3600)",
            "INSERT INTO invitation VALUES ('pending','synthetic','Customer',unixepoch()+3600)",
        ] {
            sqlx::query(statement).execute(&identity.pool).await.unwrap();
            assert!(update(&identity.pool, "create", "synthetic").await.is_err());
            sqlx::query("DELETE FROM subject WHERE id='customer'").execute(&identity.pool).await.unwrap();
            sqlx::query("DELETE FROM invitation").execute(&identity.pool).await.unwrap();
        }
        let (subject, password) = update(&identity.pool, "create", "synthetic")
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "INSERT INTO session(hash,subject,expires,uv,kind) VALUES (?,'owner',unixepoch()+3600,unixepoch(),'passkey')",
        )
        .bind(auth::hash_key("owner-session"))
        .execute(&identity.pool)
        .await
        .unwrap();
        assert!(identity.invite("owner-session", "Customer").await.is_err());
        sqlx::query(
            "INSERT INTO invitation VALUES ('late','synthetic','Customer',unixepoch()+3600)",
        )
        .execute(&identity.pool)
        .await
        .unwrap();
        let mut tx = identity.pool.begin().await.unwrap();
        assert!(Identity::accept_invitation(&mut tx, "late", "customer")
            .await
            .is_err());
        tx.rollback().await.unwrap();
        sqlx::query("INSERT INTO subject(id,tenant,role,pending_until) VALUES ('customer','synthetic','member',unixepoch()+3600)").execute(&identity.pool).await.unwrap();
        assert!(identity.approve("owner-session", "customer").await.is_err());
        sqlx::query("DELETE FROM subject WHERE id='customer'")
            .execute(&identity.pool)
            .await
            .unwrap();
        assert!(update(&identity.pool, "create", "synthetic").await.is_err());
        assert!(update(&identity.pool, "rotate", "customer").await.is_err());
        let token = identity
            .password_sign_in(&subject, password.clone())
            .await
            .unwrap();
        assert_eq!(
            identity.subject(&token).await.unwrap().as_deref(),
            Some(subject.as_str())
        );
        assert!(!identity.passkey_session(&token).await.unwrap());
        assert!(identity.owner(&token, false).await.is_err());
        assert!(identity.recovery_codes(&token).await.is_err());
        assert!(identity
            .register_start("browser", None, Some(&token))
            .await
            .is_err());
        assert_eq!(identity.members(&token).await.unwrap().len(), 1);
        let scopes = vec!["mcp".into()];
        identity
            .bind_grant("key", &subject, "https://gateway.example/mcp", &scopes)
            .await
            .unwrap();
        assert!(identity
            .grant("key", Some("https://gateway.example/other"), false)
            .await
            .is_err());
        assert!(identity
            .bind_grant(
                "owner-key",
                &subject,
                "https://gateway.example/mcp",
                &["accounts:manage".into()]
            )
            .await
            .is_err());
        sqlx::query("INSERT INTO subject(id,tenant,role) VALUES ('customer','customer','member')")
            .execute(&identity.pool)
            .await
            .unwrap();
        let hash: String = sqlx::query_scalar("SELECT hash FROM reviewer_password WHERE subject=?")
            .bind(&subject)
            .fetch_one(&identity.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO reviewer_password(subject,hash) VALUES ('customer',?)")
            .bind(hash)
            .execute(&identity.pool)
            .await
            .unwrap();
        assert!(identity
            .password_sign_in("customer", password.clone())
            .await
            .is_err());
        let app = super::super::routes::<()>(Some(identity.clone()));
        let csrf = random();
        let mut failures = Vec::new();
        for id in [&subject, "unknown"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/identity/login/password")
                        .header("origin", "https://gateway.example")
                        .header("cookie", format!("__Host-fetchira_csrf={csrf}"))
                        .header("x-csrf-token", &csrf)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({"subject":id,"password":"wrong"}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            failures.push(to_bytes(response.into_body(), 65536).await.unwrap());
        }
        assert_eq!(failures[0], failures[1]);
        assert!(identity.password_login.failure_count().await >= 3);
        let (_, rotated) = update(&identity.pool, "rotate", "synthetic")
            .await
            .unwrap()
            .unwrap();
        assert!(identity.subject(&token).await.unwrap().is_none());
        assert!(identity.grant("key", None, false).await.is_err());
        assert!(identity
            .bind_session_grant(
                "stale-consent",
                &subject,
                "https://gateway.example/mcp",
                &scopes,
                Some(&token)
            )
            .await
            .is_err());
        assert!(identity.password_sign_in(&subject, password).await.is_err());
        let token = identity
            .password_sign_in(&subject, rotated.clone())
            .await
            .unwrap();
        identity
            .bind_grant("new-key", &subject, "https://gateway.example/mcp", &scopes)
            .await
            .unwrap();
        update(&identity.pool, "disable", "synthetic")
            .await
            .unwrap();
        let flagged: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM reviewer_tenant)")
            .fetch_one(&identity.pool)
            .await
            .unwrap();
        assert!(!flagged);
        assert!(identity.invite("owner-session", "Customer").await.is_ok());
        assert!(identity.subject(&token).await.unwrap().is_none());
        assert!(identity.grant("new-key", None, false).await.is_err());
        assert!(identity.password_sign_in(&subject, rotated).await.is_err());
        sqlx::query("UPDATE reviewer_password SET subject='owner' WHERE subject=?")
            .bind(&subject)
            .execute(&identity.pool)
            .await
            .unwrap();
        assert!(update(&identity.pool, "rotate", "synthetic").await.is_err());
    }
}

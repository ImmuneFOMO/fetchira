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
    pending: Mutex<Challenges>,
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
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .busy_timeout(Duration::from_secs(10)),
            )
            .await?;
        for statement in [
            "CREATE TABLE IF NOT EXISTS subject (id TEXT PRIMARY KEY, tenant TEXT NOT NULL UNIQUE)",
            "CREATE TRIGGER IF NOT EXISTS immutable_binding BEFORE UPDATE ON subject BEGIN SELECT RAISE(ABORT,'immutable binding'); END",
            "CREATE TABLE IF NOT EXISTS voucher (hash TEXT PRIMARY KEY, tenant TEXT NOT NULL UNIQUE, expires INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS credential (id TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id), passkey TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS session (hash TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id), expires INTEGER NOT NULL, uv INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'passkey')",
            "CREATE TABLE IF NOT EXISTS recovery (hash TEXT PRIMARY KEY, subject TEXT NOT NULL REFERENCES subject(id))",
        ] { sqlx::query(statement).execute(&pool).await?; }
        Ok(Arc::new(Self {
            origin,
            webauthn,
            pool,
            pending: Default::default(),
        }))
    }

    pub async fn mint_voucher(&self, tenant: &str) -> anyhow::Result<String> {
        ensure!(!tenant.is_empty() && tenant.len() <= 256, "invalid tenant");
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
            let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM voucher v WHERE hash=? AND expires>? AND NOT EXISTS(SELECT 1 FROM subject s WHERE s.tenant=v.tenant))")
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
        let mut tx = self.pool.begin().await?;
        if let Some(hash) = expected {
            let tenant: String = sqlx::query_scalar(
                "DELETE FROM voucher WHERE hash=? AND expires>? RETURNING tenant",
            )
            .bind(hash)
            .bind(Utc::now().timestamp())
            .fetch_optional(&mut *tx)
            .await?
            .context("voucher expired or used")?;
            sqlx::query("INSERT INTO subject(id,tenant) VALUES (?,?)")
                .bind(&subject)
                .bind(tenant)
                .execute(&mut *tx)
                .await?;
        } else {
            let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session WHERE hash=? AND subject=? AND expires>? AND (kind='recovery' OR (kind='passkey' AND uv>?)))").bind(&session).bind(&subject).bind(Utc::now().timestamp()).bind(Utc::now().timestamp()-300).fetch_one(&mut *tx).await?;
            ensure!(valid, "fresh verification required");
            sqlx::query("DELETE FROM session WHERE hash=? AND kind='recovery'")
                .bind(session)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("INSERT INTO credential(id,subject,passkey) VALUES (?,?,?)")
            .bind(serde_json::to_string(passkey.cred_id())?)
            .bind(&subject)
            .bind(serde_json::to_string(&passkey)?)
            .execute(&mut *tx)
            .await?;
        let token = random();
        sqlx::query("INSERT INTO session(hash,subject,expires,uv) VALUES (?,?,?,?)")
            .bind(auth::hash_key(&token))
            .bind(&subject)
            .bind(Utc::now().timestamp() + 3600)
            .bind(Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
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
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let token = random();
        sqlx::query("INSERT INTO session(hash,subject,expires,uv) VALUES (?,?,?,?)")
            .bind(auth::hash_key(&token))
            .bind(subject)
            .bind(Utc::now().timestamp() + 3600)
            .bind(Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(token)
    }

    pub async fn subject(&self, token: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT subject FROM session WHERE hash=? AND expires>? AND kind='passkey'",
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
            "SELECT subject FROM session WHERE hash=? AND expires>? AND kind='passkey' AND uv>?",
        )
        .bind(auth::hash_key(token))
        .bind(Utc::now().timestamp())
        .bind(Utc::now().timestamp() - 300)
        .fetch_optional(&mut *tx)
        .await?
        .context("fresh verification required")?;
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
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject WHERE id=?)")
            .bind(subject)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(false)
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
        assert!(st.recovery_codes(&replacement).await.is_ok());
        assert!(st
            .register_start("browser", None, Some(&recovery))
            .await
            .is_err());
        login(&st, &mut second, &subject).await.unwrap();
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

    fn json_value(text: &str) -> serde_json::Value {
        serde_json::Value::String(text.into())
    }
}

use chrono::{Datelike, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqliteSynchronous};
use sqlx::Row;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc,
};
use std::time::Duration;

use crate::auth;
use crate::config::Reset;
use crate::error::{Error, Result};
use crate::providers::{LiveBalance, ProviderKind};

tokio::task_local! { pub static HOSTED_REQUEST_ID: String; pub static HOSTED_CHARGE: Arc<AtomicBool>; }

/// Keep provider recovery hints useful in both the local dashboard and hosted MCP responses.
pub fn provider_login_hint(provider: &str) -> String {
    if HOSTED_REQUEST_ID.try_with(|_| ()).is_ok() {
        format!("re-authenticate {provider} in the hosted dashboard")
    } else {
        format!("run `fetchira login {provider}`")
    }
}

fn is_web_provider(provider: &str) -> bool {
    ProviderKind::all()
        .iter()
        .any(|k| k.is_web() && k.as_str() == provider)
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    debug_retention_hours: Arc<AtomicI64>,
}

pub struct ProviderReservation {
    store: Store,
    provider: String,
    label: String,
    period: String,
    probe_until: Option<i64>,
    pending: bool,
}

impl ProviderReservation {
    fn finish(&mut self, cost: i64, release_probe: bool) -> tokio::task::JoinHandle<()> {
        self.pending = false;
        let store = self.store.clone();
        let provider = self.provider.clone();
        let label = self.label.clone();
        let period = self.period.clone();
        let probe_until = if release_probe {
            self.probe_until
        } else {
            None
        };
        tokio::spawn(async move {
            if cost == 0 {
                let _ = store.refund(&label, &period, 1).await;
            } else if cost != 1 {
                let _ = store.record(&provider, &label, &period, cost - 1).await;
            }
            if let Some(until) = probe_until {
                let _ = store.release_cooldown(&label, until).await;
            }
        })
    }

    pub async fn settle(mut self, cost: Option<i64>) {
        let _ = self.finish(cost.unwrap_or(0), cost.is_some()).await;
    }

    /// Count the reserved unit without releasing a probe lease.
    pub async fn keep(mut self) {
        let _ = self.finish(1, false).await;
    }
}

impl Drop for ProviderReservation {
    fn drop(&mut self) {
        if self.pending {
            self.finish(0, true);
        }
    }
}

pub struct UsageRow {
    pub used: i64,
    pub exhausted: bool,
}

/// A provider-reported balance, anchored to the local `used` it was read against.
pub struct LiveRow {
    pub period: String,
    pub used_at_fetch: i64,
    pub used_now: i64,
    pub remaining: i64,
    pub total: i64,
    pub usd: Option<f64>,
    pub paid: i64,
    pub reset_at: Option<i64>,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
pub struct ApiKeyRow {
    pub id: String,
    pub name: String,
    pub secret_hash: String,
    pub scopes: Vec<String>,
    pub revoked: bool,
    pub expires_at: Option<String>,
    pub rpm: i64,
    pub daily_limit: i64,
    pub monthly_limit: i64,
    pub concurrency_limit: i64,
    pub last_used_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy)]
pub struct QuotaReservation {
    pub limit: i64,
    pub remaining: i64,
    pub reset_at: i64,
}

/// One recorded router decision (for the dashboard's live route log + history).
pub struct RouteRow {
    pub id: i64,
    pub ts: String,
    pub capability: String,
    pub provider: String,
    pub label: String,
    pub status: i64,
    pub latency_ms: i64,
    pub fail_from: Option<String>,
    pub fail_code: Option<i64>,
    pub niche: String,
    pub debug_id: Option<i64>,
    /// Counts towards the router's pace and latency.
    pub plain: bool,
}

/// What the router hands to `log_route` after each call (success, with optional failover origin).
pub struct RouteLog<'a> {
    pub capability: &'a str,
    pub provider: &'a str,
    pub label: &'a str,
    pub status: i64,
    pub latency_ms: i64,
    pub fail_from: Option<&'a str>,
    pub fail_code: Option<i64>,
    /// `native`/`rewrite`/`` — how the chosen provider served the request's niche knobs.
    pub niche: &'a str,
    /// The debug_log row for this route's winning attempt, for drill-down from the Activity tab.
    pub debug_id: Option<i64>,
}

/// One full request/response capture (the debug firehose — every attempt, success or failure).
pub struct DebugRow {
    pub id: i64,
    pub ts: String,
    pub capability: String,
    pub provider: String,
    pub label: String,
    pub status: i64,
    pub latency_ms: i64,
    pub request: String,
    pub response: Option<String>,
    pub error: Option<String>,
    /// Raw HTTP round-trip(s) for the attempt, as a JSON array string (api-key providers only).
    pub http_trace: Option<String>,
}

/// What the router hands to `log_debug` after every provider attempt.
pub struct DebugLog<'a> {
    pub capability: &'a str,
    pub provider: &'a str,
    pub label: &'a str,
    pub status: i64,
    pub latency_ms: i64,
    pub request: &'a str,
    pub response: Option<&'a str>,
    pub error: Option<&'a str>,
    pub http_trace: Option<&'a str>,
}

/// Debug log caps per field and in rows: ~0.5 GB at most, whatever `retention_hours` says.
const DEBUG_BODY_CAP: usize = 128 * 1024;
const DEBUG_MAX_ROWS: i64 = 4000;
/// Labels an account's rows live under: its own, feature budgets, the key bench, re-read markers.
const OWNED: [&str; 17] = [
    "",
    "#dr",
    "#image",
    "#search",
    "#read",
    "#rejected",
    "#live",
    "#unread",
    "#dr#live",
    "#dr#unread",
    "#search#live",
    "#search#unread",
    "#down",
    "#dr#down",
    "#image#down",
    "#search#down",
    "#read#down",
];

/// Bump only on a breaking schema change; must match the repo-root `schema-version` asset.
/// The updater reads it to refuse a breaking swap while old-version MCP servers still run.
pub const SCHEMA: i64 = 2;

/// Stamp `user_version` only on a new db or when no other fetchira process has it open.
fn should_bump_user_version(current: i64, peer_count: usize) -> bool {
    current < SCHEMA && (current == 0 || peer_count == 0)
}

async fn usage_has_exhausted_kind<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM pragma_table_info('usage') WHERE name = 'exhausted_kind'",
    )
    .fetch_one(pool)
    .await?
        != 0)
}

async fn research_has_profile<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM pragma_table_info('research_job') WHERE name = 'profile'",
    )
    .fetch_one(pool)
    .await?
        != 0)
}

impl Store {
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Close all clones of the hosted pool before update backup and process replacement.
    pub(crate) async fn close(&self) {
        self.pool.close().await;
    }

    pub async fn open(path: &str) -> Result<Self> {
        let fresh = if crate::config::hosted_worker() {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(_) => return Err(Error::Config("hosted worker failed".into())),
            }
        } else {
            false
        };

        // Journal mode changes and legacy upgrades can hit SQLITE_BUSY despite busy_timeout.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match Self::open_once(path, fresh).await {
                Err(Error::Db(sqlx::Error::Database(error)))
                    if error.code().is_some_and(|code| {
                        code.parse::<i32>()
                            .is_ok_and(|code| matches!(code & 0xff, 5 | 6))
                    }) && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                result => return result,
            }
        }
    }

    async fn open_once(path: &str, fresh: bool) -> Result<Self> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            // WAL so readers don't block the writer when several processes share this file.
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePool::connect_with(opts).await?;
        let mut tx = pool
            .begin_with(sqlx::AssertSqlSafe(String::from("BEGIN IMMEDIATE")))
            .await?;
        let marker =
            sqlx::query_scalar::<_, i64>("SELECT version FROM hosted_worker_storage WHERE id = 1")
                .fetch_optional(&mut *tx)
                .await;
        if crate::config::hosted_worker() && !fresh && !matches!(marker, Ok(Some(1))) {
            return Err(Error::Config("hosted worker failed".into()));
        }
        let v: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        if v > SCHEMA {
            return Err(Error::Schema(format!(
                "database schema v{v} is newer than this fetchira (schema v{SCHEMA}) — \
                 restart this MCP server (or update this tool's fetchira) to pick up the new binary"
            )));
        }
        let peers =
            if v < SCHEMA && v > 0 && !crate::instances::migration_child(&crate::cli::home()) {
                crate::instances::running_in_home(&crate::cli::home(), &[std::process::id()]).len()
            } else {
                0
            };
        let bump = should_bump_user_version(v, peers);
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS usage (
                provider  TEXT    NOT NULL,
                label     TEXT    NOT NULL,
                period    TEXT    NOT NULL,
                used      INTEGER NOT NULL DEFAULT 0,
                exhausted INTEGER NOT NULL DEFAULT 0,
                exhausted_kind TEXT,
                PRIMARY KEY (label, period)
            )",
        )
        .execute(&mut *tx)
        .await?;
        // A NULL kind is a legacy mark that mixed 429s with 402s.
        if !usage_has_exhausted_kind(&mut *tx).await? {
            if let Err(err) = sqlx::query("ALTER TABLE usage ADD COLUMN exhausted_kind TEXT")
                .execute(&mut *tx)
                .await
            {
                // Racing processes may both ALTER; the loser is fine once the column exists.
                if !usage_has_exhausted_kind(&mut *tx).await? {
                    return Err(err.into());
                }
            }
        }
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS provider_cooldown (
                label TEXT PRIMARY KEY,
                until_ms INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS admin_session (token_hash TEXT PRIMARY KEY, created_at TEXT NOT NULL, expires_at TEXT NOT NULL)")
            .execute(&mut *tx).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS proxy_assignment (
                label TEXT PRIMARY KEY,
                proxy TEXT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS web_session (
                label    TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                cookies  TEXT NOT NULL,
                updated  TEXT NOT NULL,
                identity TEXT,
                plan     TEXT,
                limits   TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;
        // Older DBs lack these columns; the ALTERs fail harmlessly once they exist.
        sqlx::query("ALTER TABLE web_session ADD COLUMN identity TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE web_session ADD COLUMN plan TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE web_session ADD COLUMN limits TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS route_log (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                ts         TEXT    NOT NULL,
                capability TEXT    NOT NULL,
                provider   TEXT    NOT NULL,
                label      TEXT    NOT NULL,
                status     INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                fail_from  TEXT,
                fail_code  INTEGER,
                niche      TEXT    NOT NULL DEFAULT '',
                debug_id   INTEGER,
                plain      INTEGER NOT NULL DEFAULT 1
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE route_log ADD COLUMN niche TEXT NOT NULL DEFAULT ''")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE route_log ADD COLUMN debug_id INTEGER")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE route_log ADD COLUMN plain INTEGER NOT NULL DEFAULT 1")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS debug_log (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                ts         TEXT    NOT NULL,
                capability TEXT    NOT NULL,
                provider   TEXT    NOT NULL,
                label      TEXT    NOT NULL,
                status     INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                request    TEXT    NOT NULL,
                response   TEXT,
                error      TEXT,
                http_trace TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE debug_log ADD COLUMN http_trace TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS api_key (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, secret_hash TEXT NOT NULL UNIQUE,
            scopes TEXT NOT NULL DEFAULT 'mcp', rpm INTEGER NOT NULL DEFAULT 60,
            daily_limit INTEGER NOT NULL DEFAULT 0, monthly_limit INTEGER NOT NULL DEFAULT 0,
            revoked INTEGER NOT NULL DEFAULT 0, expires_at TEXT, created_at TEXT NOT NULL,
            last_used_at TEXT
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE api_key ADD COLUMN daily_limit INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE api_key ADD COLUMN monthly_limit INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE api_key ADD COLUMN concurrency_limit INTEGER NOT NULL DEFAULT 4")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS request_log (
            id TEXT PRIMARY KEY, created_at TEXT NOT NULL, api_key_id TEXT,
            capability TEXT NOT NULL, status INTEGER NOT NULL, latency_ms INTEGER NOT NULL,
            provider TEXT, attempts INTEGER NOT NULL DEFAULT 0, error TEXT,
            query_hash TEXT, query_preview TEXT
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS request_log_key_time ON request_log(api_key_id, created_at)").execute(&mut *tx).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS request_attempt (
            id INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT NOT NULL,
            provider TEXT NOT NULL, account_label TEXT NOT NULL, status INTEGER NOT NULL,
            latency_ms INTEGER NOT NULL, failure TEXT, winner INTEGER NOT NULL DEFAULT 0
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS request_attempt_request ON request_attempt(request_id)",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS audit_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT, created_at TEXT NOT NULL,
            actor TEXT NOT NULL, action TEXT NOT NULL, target TEXT, detail TEXT
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS login_challenge (
            id TEXT PRIMARY KEY, provider TEXT NOT NULL, label TEXT NOT NULL,
            api_key_id TEXT NOT NULL, expires_at TEXT NOT NULL, consumed_at TEXT
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS live_quota (
            label TEXT PRIMARY KEY, period TEXT NOT NULL, used_at_fetch INTEGER NOT NULL,
            remaining INTEGER NOT NULL, total INTEGER NOT NULL, usd REAL, reset_at INTEGER,
            fetched_at INTEGER NOT NULL, paid INTEGER NOT NULL DEFAULT 0
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE live_quota ADD COLUMN paid INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *tx)
            .await
            .ok();
        for ddl in [
            "CREATE TABLE IF NOT EXISTS oauth_client (id TEXT PRIMARY KEY, metadata TEXT NOT NULL, created_at INTEGER NOT NULL, last_used_at INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS oauth_pending (id TEXT PRIMARY KEY, request TEXT NOT NULL, browser_hash TEXT NOT NULL, csrf_hash TEXT NOT NULL, session_hash TEXT, attempts INTEGER NOT NULL DEFAULT 0, expires_at INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS oauth_grant (id TEXT PRIMARY KEY, client_id TEXT NOT NULL, subject TEXT NOT NULL, resource TEXT NOT NULL, scope TEXT NOT NULL, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS oauth_token (hash TEXT PRIMARY KEY, kind TEXT NOT NULL, grant_id TEXT NOT NULL, expires_at INTEGER NOT NULL, used_at INTEGER, challenge TEXT, redirect_uri TEXT, scope TEXT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS oauth_token_grant ON oauth_token(grant_id)",
        ] {
            sqlx::query(ddl).execute(&mut *tx).await?;
        }
        sqlx::query("ALTER TABLE oauth_pending ADD COLUMN subject TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("ALTER TABLE oauth_pending ADD COLUMN client_snapshot TEXT")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("CREATE INDEX IF NOT EXISTS oauth_token_expiry ON oauth_token(expires_at)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS research_job (
            id TEXT PRIMARY KEY, api_key_id TEXT NOT NULL, provider TEXT NOT NULL,
            status TEXT NOT NULL, created_at INTEGER NOT NULL, finished_at INTEGER,
            result TEXT, error TEXT
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE request_attempt ADD COLUMN created_at TEXT NOT NULL DEFAULT ''")
            .execute(&mut *tx)
            .await
            .ok();
        sqlx::query("CREATE TABLE IF NOT EXISTS request_quota_month (api_key_id TEXT NOT NULL, month TEXT NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(api_key_id, month))")
            .execute(&mut *tx).await?;
        if !research_has_profile(&mut *tx).await? {
            if let Err(err) = sqlx::query(
                "ALTER TABLE research_job ADD COLUMN profile TEXT NOT NULL DEFAULT '/mcp'",
            )
            .execute(&mut *tx)
            .await
            {
                if !research_has_profile(&mut *tx).await? {
                    return Err(err.into());
                }
            }
        }
        if bump {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA user_version = {SCHEMA}"
            )))
            .execute(&mut *tx)
            .await?;
        }
        if crate::config::hosted_worker() && fresh {
            sqlx::query("CREATE TABLE hosted_worker_storage (id INTEGER PRIMARY KEY CHECK(id = 1), version INTEGER NOT NULL)")
                .execute(&mut *tx).await?;
            sqlx::query("INSERT INTO hosted_worker_storage VALUES (1, 1)")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Self {
            pool,
            debug_retention_hours: Arc::new(AtomicI64::new(
                crate::config::DebugLog::default().retention_hours,
            )),
        })
    }

    pub(crate) async fn recover_research_jobs(&self) -> Result<()> {
        sqlx::query("UPDATE research_job SET status = 'failed', error = 'Research interrupted by server restart; start a new deep_research call.', finished_at = ? WHERE status = 'running'")
            .bind(Utc::now().timestamp()).execute(&self.pool).await?;
        self.cleanup_research_jobs().await
    }

    pub(crate) async fn cleanup_research_jobs(&self) -> Result<()> {
        sqlx::query("DELETE FROM research_job WHERE finished_at <= ?")
            .bind(Utc::now().timestamp() - 86400)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn create_research_job(
        &self,
        id: &str,
        key: &str,
        provider: &str,
        profile: &str,
    ) -> Result<bool> {
        let inserted = sqlx::query("INSERT INTO research_job (id,api_key_id,provider,profile,status,created_at) SELECT ?,?,?,?,'running',? WHERE (SELECT COUNT(*) FROM research_job WHERE api_key_id = ? AND status = 'running') < 2")
            .bind(id).bind(key).bind(provider).bind(profile).bind(Utc::now().timestamp()).bind(key)
            .execute(&self.pool).await?;
        Ok(inserted.rows_affected() == 1)
    }

    pub(crate) async fn finish_research_job(
        &self,
        id: &str,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE research_job SET status = ?, result = ?, error = ?, finished_at = ? WHERE id = ? AND status = 'running'")
            .bind(if error.is_some() { "failed" } else { "done" }).bind(result).bind(error)
            .bind(Utc::now().timestamp()).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    pub(crate) async fn research_job(
        &self,
        id: &str,
        key: &str,
        profile: &str,
    ) -> Result<Option<(String, Option<String>, Option<String>)>> {
        Ok(sqlx::query_as("SELECT status,result,error FROM research_job WHERE id = ? AND api_key_id = ? AND profile = ? AND (finished_at IS NULL OR finished_at > ?)")
            .bind(id).bind(key).bind(profile).bind(Utc::now().timestamp() - 86400)
            .fetch_optional(&self.pool).await?)
    }

    pub async fn save_api_key(&self, key: &auth::ApiKey, name: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO api_key (id,name,secret_hash,scopes,created_at) VALUES (?,?,?,?,?)",
        )
        .bind(&key.id)
        .bind(name)
        .bind(&key.hash)
        .bind(key.scopes.join(","))
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn save_api_key_with_limits(
        &self,
        key: &auth::ApiKey,
        name: &str,
        rpm: i64,
        daily_limit: i64,
        monthly_limit: i64,
        concurrency_limit: i64,
        expires_at: Option<&str>,
    ) -> Result<()> {
        sqlx::query("INSERT INTO api_key (id,name,secret_hash,scopes,rpm,daily_limit,monthly_limit,concurrency_limit,expires_at,created_at) VALUES (?,?,?,?,?,?,?,?,?,?)")
            .bind(&key.id).bind(name).bind(&key.hash).bind(key.scopes.join(","))
            .bind(rpm).bind(daily_limit).bind(monthly_limit).bind(concurrency_limit)
            .bind(expires_at).bind(Utc::now().to_rfc3339()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn save_admin_session(&self, token_hash: &str, expires_at: &str) -> Result<()> {
        sqlx::query("INSERT INTO admin_session (token_hash,created_at,expires_at) VALUES (?,?,?)")
            .bind(token_hash)
            .bind(Utc::now().to_rfc3339())
            .bind(expires_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn valid_admin_session(&self, token_hash: &str) -> Result<bool> {
        let row = sqlx::query("SELECT expires_at FROM admin_session WHERE token_hash = ?")
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row
            .and_then(|r| {
                r.get::<String, _>("expires_at")
                    .parse::<chrono::DateTime<Utc>>()
                    .ok()
            })
            .is_some_and(|e| e > Utc::now()))
    }

    pub async fn api_key(&self, id: &str) -> Result<Option<ApiKeyRow>> {
        let row = sqlx::query(
            "SELECT id,name,secret_hash,scopes,revoked,expires_at,rpm,daily_limit,monthly_limit,concurrency_limit,last_used_at,created_at FROM api_key WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| ApiKeyRow {
            id: r.get("id"),
            name: r.get("name"),
            secret_hash: r.get("secret_hash"),
            scopes: r
                .get::<String, _>("scopes")
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            revoked: r.get::<i64, _>("revoked") != 0,
            expires_at: r.get("expires_at"),
            rpm: r.get("rpm"),
            daily_limit: r.get("daily_limit"),
            monthly_limit: r.get("monthly_limit"),
            concurrency_limit: r.get("concurrency_limit"),
            last_used_at: r.get("last_used_at"),
            created_at: r.get("created_at"),
        }))
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKeyRow>> {
        let rows = sqlx::query("SELECT id,name,secret_hash,scopes,revoked,expires_at,rpm,daily_limit,monthly_limit,concurrency_limit,last_used_at,created_at FROM api_key ORDER BY created_at")
            .fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| ApiKeyRow {
                id: r.get("id"),
                name: r.get("name"),
                secret_hash: r.get("secret_hash"),
                scopes: r
                    .get::<String, _>("scopes")
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
                revoked: r.get::<i64, _>("revoked") != 0,
                expires_at: r.get("expires_at"),
                rpm: r.get("rpm"),
                daily_limit: r.get("daily_limit"),
                monthly_limit: r.get("monthly_limit"),
                concurrency_limit: r.get("concurrency_limit"),
                last_used_at: r.get("last_used_at"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    pub async fn revoke_api_key(&self, id: &str) -> Result<bool> {
        let n = sqlx::query("UPDATE api_key SET revoked = 1 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(n != 0)
    }

    pub async fn touch_api_key(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE api_key SET last_used_at = ? WHERE id = ?")
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn count_key_since(&self, id: &str, cutoff: &str) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM request_log WHERE api_key_id = ? AND created_at >= ?",
        )
        .bind(id)
        .bind(cutoff)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn count_key_period(&self, id: &str, start: &str) -> Result<i64> {
        let archived: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(used), 0) FROM request_quota_month WHERE api_key_id = ? AND month >= substr(?, 1, 7)")
            .bind(id).bind(start).fetch_one(&self.pool).await?;
        Ok(archived
            + sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM request_log WHERE api_key_id = ? AND created_at >= ?",
            )
            .bind(id)
            .bind(start)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn log_request(
        &self,
        id: &str,
        key_id: &str,
        status: i64,
        latency_ms: i64,
    ) -> Result<()> {
        self.expire_worker_logs().await?;
        sqlx::query("UPDATE request_log SET status = ?, latency_ms = ?, attempts = 1 WHERE id = ? AND api_key_id = ?")
            .bind(status).bind(latency_ms).bind(id).bind(key_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn cancel_request(&self, id: &str, key_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM request_log WHERE id = ? AND api_key_id = ?")
            .bind(id)
            .bind(key_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Atomically reserve a user request before provider work, so concurrent ones can't all pass.
    pub async fn reserve_request(
        &self,
        id: &str,
        key_id: &str,
        rpm: i64,
        daily_limit: i64,
        monthly_limit: i64,
    ) -> Result<Option<QuotaReservation>> {
        let mut tx = self
            .pool
            .begin_with(sqlx::AssertSqlSafe(String::from("BEGIN IMMEDIATE")))
            .await?;
        let now = Utc::now();
        let minute = (now - chrono::Duration::minutes(1)).to_rfc3339();
        let day = (now - chrono::Duration::days(1)).to_rfc3339();
        let month = now
            .with_day(1)
            .unwrap_or(now)
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .to_rfc3339();
        let counts: (i64, i64, i64) = (
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM request_log WHERE api_key_id = ? AND created_at >= ?",
            )
            .bind(key_id)
            .bind(&minute)
            .fetch_one(&mut *tx)
            .await?,
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM request_log WHERE api_key_id = ? AND created_at >= ?",
            )
            .bind(key_id)
            .bind(&day)
            .fetch_one(&mut *tx)
            .await?,
            sqlx::query_scalar(
                "SELECT (SELECT COUNT(*) FROM request_log WHERE api_key_id = ? AND created_at >= ?) + (SELECT COALESCE(SUM(used), 0) FROM request_quota_month WHERE api_key_id = ? AND month = substr(?, 1, 7))",
            )
            .bind(key_id)
            .bind(&month)
            .bind(key_id)
            .bind(&month)
            .fetch_one(&mut *tx)
            .await?,
        );
        let allowed = (rpm <= 0 || counts.0 < rpm)
            && (daily_limit <= 0 || counts.1 < daily_limit)
            && (monthly_limit <= 0 || counts.2 < monthly_limit);
        if allowed {
            sqlx::query("INSERT INTO request_log (id,created_at,api_key_id,capability,status,latency_ms,attempts) VALUES (?,?,?,?,?,?,?)")
                .bind(id).bind(now.to_rfc3339()).bind(key_id).bind("mcp").bind(0_i64).bind(0_i64).bind(1_i64).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if !allowed {
            return Ok(None);
        }
        let constrained = [(rpm, counts.0, 60_i64), (daily_limit, counts.1, 86_400)]
            .into_iter()
            .chain(std::iter::once((
                monthly_limit,
                counts.2,
                (month.parse::<chrono::DateTime<Utc>>().unwrap_or(now) + chrono::Months::new(1)
                    - now)
                    .num_seconds()
                    .max(1),
            )))
            .filter(|(limit, _, _)| *limit > 0)
            .min_by_key(|(limit, used, _)| limit - used);
        let (limit, used, reset) = constrained.unwrap_or((0, 0, 60));
        Ok(Some(QuotaReservation {
            limit,
            remaining: if limit > 0 {
                (limit - used - 1).max(0)
            } else {
                -1
            },
            reset_at: now.timestamp() + reset,
        }))
    }

    pub async fn recent_requests(
        &self,
        key_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>> {
        let rows = if let Some(key) = key_id {
            sqlx::query("SELECT id,created_at,api_key_id,capability,status,latency_ms,attempts,error FROM request_log WHERE api_key_id = ? ORDER BY created_at DESC LIMIT ?").bind(key).bind(limit).fetch_all(&self.pool).await?
        } else {
            sqlx::query("SELECT id,created_at,api_key_id,capability,status,latency_ms,attempts,error FROM request_log ORDER BY created_at DESC LIMIT ?").bind(limit).fetch_all(&self.pool).await?
        };
        Ok(rows.into_iter().map(|r| serde_json::json!({"id":r.get::<String,_>("id"),"createdAt":r.get::<String,_>("created_at"),"apiKeyId":r.get::<Option<String>,_>("api_key_id"),"capability":r.get::<String,_>("capability"),"status":r.get::<i64,_>("status"),"latencyMs":r.get::<i64,_>("latency_ms"),"attempts":r.get::<i64,_>("attempts"),"error":r.get::<Option<String>,_>("error")})).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn log_attempt(
        &self,
        request_id: &str,
        provider: &str,
        account: &str,
        status: i64,
        latency_ms: i64,
        failure: Option<&str>,
        winner: bool,
    ) -> Result<()> {
        let worker = crate::config::hosted_worker();
        let provider = if worker {
            fixed_provider(provider)
        } else {
            provider
        };
        let account = if worker { "" } else { account };
        let failure = if worker {
            failure.map(|_| "provider_error")
        } else {
            failure
        };
        sqlx::query("INSERT INTO request_attempt (request_id,provider,account_label,status,latency_ms,failure,winner,created_at) VALUES (?,?,?,?,?,?,?,?)")
            .bind(request_id).bind(provider).bind(account).bind(status).bind(latency_ms).bind(failure).bind(winner as i64).bind(Utc::now().to_rfc3339()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn log_audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        detail: Option<&str>,
    ) -> Result<()> {
        let worker = crate::config::hosted_worker();
        let actor = if worker { "worker" } else { actor };
        let action = if worker { fixed_action(action) } else { action };
        let target = if worker { None } else { target };
        let detail = if worker {
            detail.filter(|value| action == "instance.export" && value.parse::<u64>().is_ok())
        } else {
            detail
        };
        self.expire_worker_logs().await?;
        sqlx::query(
            "INSERT INTO audit_log (created_at,actor,action,target,detail) VALUES (?,?,?,?,?)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn attempts_for(&self, request_id: &str) -> Result<Vec<serde_json::Value>> {
        let rows = sqlx::query("SELECT provider,account_label,status,latency_ms,failure,winner FROM request_attempt WHERE request_id = ? ORDER BY id")
            .bind(request_id).fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|r| serde_json::json!({"provider":r.get::<String,_>("provider"),"account":r.get::<String,_>("account_label"),"status":r.get::<i64,_>("status"),"latencyMs":r.get::<i64,_>("latency_ms"),"failure":r.get::<Option<String>,_>("failure"),"winner":r.get::<i64,_>("winner") != 0})).collect())
    }

    pub async fn recent_audit(&self, limit: i64) -> Result<Vec<serde_json::Value>> {
        let rows = sqlx::query("SELECT id,created_at,actor,action,target,detail FROM audit_log ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 1000)).fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|r| serde_json::json!({"id":r.get::<i64,_>("id"),"createdAt":r.get::<String,_>("created_at"),"actor":r.get::<String,_>("actor"),"action":r.get::<String,_>("action"),"target":r.get::<Option<String>,_>("target"),"detail":r.get::<Option<String>,_>("detail")})).collect())
    }

    pub async fn last_audit_at(&self, actor: &str, action: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT created_at FROM audit_log WHERE actor = ? AND action = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(actor)
        .bind(action)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn key_was_checked(&self, id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_log WHERE actor = ? AND action = 'remote.check'",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?
            > 0)
    }

    pub async fn save_login_challenge(
        &self,
        id: &str,
        provider: &str,
        label: &str,
        key_id: &str,
        expires_at: &str,
    ) -> Result<()> {
        sqlx::query("INSERT INTO login_challenge(id,provider,label,api_key_id,expires_at) VALUES(?,?,?,?,?)")
            .bind(id).bind(provider).bind(label).bind(key_id).bind(expires_at)
            .execute(&self.pool).await?;
        Ok(())
    }

    pub async fn login_challenge(
        &self,
        id: &str,
        key_id: &str,
    ) -> Result<Option<(String, String, String, bool)>> {
        let row = sqlx::query("SELECT provider,label,expires_at,consumed_at FROM login_challenge WHERE id = ? AND (api_key_id = ? OR api_key_id = '*')")
            .bind(id).bind(key_id).fetch_optional(&self.pool).await?;
        Ok(row.map(|r| {
            (
                r.get("provider"),
                r.get("label"),
                r.get("expires_at"),
                r.get::<Option<String>, _>("consumed_at").is_some(),
            )
        }))
    }

    pub async fn login_challenge_any(
        &self,
        id: &str,
    ) -> Result<Option<(String, String, String, bool)>> {
        let row = sqlx::query(
            "SELECT provider,label,expires_at,consumed_at FROM login_challenge WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            (
                r.get("provider"),
                r.get("label"),
                r.get("expires_at"),
                r.get::<Option<String>, _>("consumed_at").is_some(),
            )
        }))
    }

    pub async fn consume_challenge_and_save_session(
        &self,
        id: &str,
        key_id: &str,
        provider: &str,
        label: &str,
        session: &str,
    ) -> Result<bool> {
        let encrypted =
            crate::secrets::encrypt(session).map_err(|e| Error::Config(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let now = Utc::now().to_rfc3339();
        let changed = sqlx::query("UPDATE login_challenge SET consumed_at = ? WHERE id = ? AND (api_key_id = ? OR api_key_id = '*') AND consumed_at IS NULL AND expires_at > ?")
            .bind(&now).bind(id).bind(key_id).bind(&now).execute(&mut *tx).await?.rows_affected() == 1;
        if !changed {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query("INSERT INTO web_session(label,provider,cookies,updated) VALUES(?,?,?,?) ON CONFLICT(label) DO UPDATE SET provider=excluded.provider,cookies=excluded.cookies,updated=excluded.updated")
            .bind(label).bind(provider).bind(encrypted).bind(&now).execute(&mut *tx).await?;
        if is_web_provider(provider) {
            lift_bench(&mut *tx, label).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn find_api_key_by_hash(&self, hash: &str) -> Result<Option<ApiKeyRow>> {
        let row = sqlx::query("SELECT id,name,secret_hash,scopes,revoked,expires_at,rpm,daily_limit,monthly_limit,concurrency_limit,last_used_at,created_at FROM api_key WHERE secret_hash = ?")
            .bind(hash).fetch_optional(&self.pool).await?;
        Ok(row.map(|r| ApiKeyRow {
            id: r.get("id"),
            name: r.get("name"),
            secret_hash: r.get("secret_hash"),
            scopes: r
                .get::<String, _>("scopes")
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            revoked: r.get::<i64, _>("revoked") != 0,
            expires_at: r.get("expires_at"),
            rpm: r.get("rpm"),
            daily_limit: r.get("daily_limit"),
            monthly_limit: r.get("monthly_limit"),
            concurrency_limit: r.get("concurrency_limit"),
            last_used_at: r.get("last_used_at"),
            created_at: r.get("created_at"),
        }))
    }

    pub async fn save_session(&self, label: &str, provider: &str, cookies: &str) -> Result<()> {
        self.update_session(label, provider, cookies).await?;
        // A fresh web session lifts the logged-out bench; a keyed provider's dashboard session must
        // not revive a rejected api key.
        if is_web_provider(provider) {
            lift_bench(&self.pool, label).await?;
        }
        Ok(())
    }

    /// Rotated cookies of a session in use; its failure marks stand.
    pub async fn update_session(&self, label: &str, provider: &str, cookies: &str) -> Result<()> {
        let stored = if crate::secrets::configured() {
            crate::secrets::encrypt(cookies).map_err(|e| Error::Config(e.to_string()))?
        } else {
            cookies.to_string()
        };
        sqlx::query(
            "INSERT INTO web_session (label, provider, cookies, updated) VALUES (?, ?, ?, ?)
             ON CONFLICT(label) DO UPDATE SET cookies = excluded.cookies, updated = excluded.updated",
        )
        .bind(label)
        .bind(provider)
        .bind(stored)
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn load_session(&self, label: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT cookies FROM web_session WHERE label = ?")
            .bind(label)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored: String = row.get("cookies");
        if stored.starts_with("enc:") {
            return crate::secrets::decrypt(&stored)
                .map(Some)
                .map_err(|e| Error::Config(e.to_string()));
        }
        if crate::secrets::configured() {
            let encrypted =
                crate::secrets::encrypt(&stored).map_err(|e| Error::Config(e.to_string()))?;
            sqlx::query("UPDATE web_session SET cookies = ? WHERE label = ? AND cookies = ?")
                .bind(encrypted)
                .bind(label)
                .bind(&stored)
                .execute(&self.pool)
                .await?;
        }
        Ok(Some(stored))
    }

    pub async fn delete_session(&self, label: &str) -> Result<()> {
        sqlx::query("DELETE FROM web_session WHERE label = ?")
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Label and save time of each web-provider session; balance logins re-save too often to watch.
    pub async fn web_session_stamps(&self) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query("SELECT label, provider, updated FROM web_session ORDER BY label")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                let provider: String = r.get("provider");
                is_web_provider(&provider)
            })
            .map(|r| (r.get("label"), r.get("updated")))
            .collect())
    }

    /// Record the account identity (email) captured at login — for the dashboard + dup detection.
    pub async fn set_identity(&self, label: &str, identity: &str) -> Result<()> {
        sqlx::query("UPDATE web_session SET identity = ? WHERE label = ?")
            .bind(identity)
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn load_identity(&self, label: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT identity FROM web_session WHERE label = ?")
            .bind(label)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("identity")))
    }

    /// The label of another same-provider account already logged into this identity.
    pub async fn identity_conflict(
        &self,
        provider: &str,
        identity: &str,
        exclude: &str,
    ) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT label FROM web_session WHERE provider = ? AND identity = ? AND label != ? LIMIT 1",
        )
        .bind(provider)
        .bind(identity)
        .bind(exclude)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get("label")))
    }

    pub async fn set_plan(&self, label: &str, plan: &str) -> Result<()> {
        sqlx::query("UPDATE web_session SET plan = ? WHERE label = ?")
            .bind(plan)
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn load_plan(&self, label: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT plan FROM web_session WHERE label = ?")
            .bind(label)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("plan")))
    }

    pub async fn set_limits(&self, label: &str, limits: &str) -> Result<()> {
        sqlx::query("UPDATE web_session SET limits = ? WHERE label = ?")
            .bind(limits)
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn load_limits(&self, label: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT limits FROM web_session WHERE label = ?")
            .bind(label)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("limits")))
    }

    /// All captured account identities (label -> email), for the dashboard rows.
    pub async fn all_identities(&self) -> Result<std::collections::HashMap<String, String>> {
        let rows =
            sqlx::query("SELECT label, identity FROM web_session WHERE identity IS NOT NULL")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("label"), r.get("identity")))
            .collect())
    }

    /// Remove all rows for an account (usage, cooldown, live limits, proxy assignment, web session).
    pub async fn delete_account(&self, label: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        delete_rows(&mut tx, label).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Drop an account's sticky pool assignment so a changed proxy setting takes effect.
    pub async fn clear_proxy(&self, label: &str) -> Result<()> {
        sqlx::query("DELETE FROM proxy_assignment WHERE label = ?")
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Move an account's rows to a new label, its identity key across tables.
    pub async fn rename_account(&self, old: &str, new: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        // Rows an older binary left under the new label would collide with the moved ones.
        delete_rows(&mut tx, new).await?;
        for suffix in OWNED {
            let (from, to) = (format!("{old}{suffix}"), format!("{new}{suffix}"));
            sqlx::query("UPDATE usage SET label = ? WHERE label = ?")
                .bind(&to)
                .bind(&from)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE provider_cooldown SET label = ? WHERE label = ?")
                .bind(&to)
                .bind(&from)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE live_quota SET label = ? WHERE label = ?")
                .bind(&to)
                .bind(&from)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("UPDATE proxy_assignment SET label = ? WHERE label = ?")
            .bind(new)
            .bind(old)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE web_session SET label = ? WHERE label = ?")
            .bind(new)
            .bind(old)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remaining(&self, label: &str, quota: i64, period: &str) -> Result<i64> {
        let u = self.usage_for(label, period).await?;
        Ok(if u.exhausted {
            0
        } else {
            (quota - u.used).max(0)
        })
    }

    pub async fn usage_for(&self, label: &str, period: &str) -> Result<UsageRow> {
        let row = sqlx::query("SELECT used, exhausted FROM usage WHERE label = ? AND period = ?")
            .bind(label)
            .bind(period)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(r) => UsageRow {
                used: r.get("used"),
                exhausted: r.get::<i64, _>("exhausted") != 0,
            },
            None => UsageRow {
                used: 0,
                exhausted: false,
            },
        })
    }

    pub async fn legacy_exhausted(&self, label: &str, period: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM usage
             WHERE label = ? AND period = ? AND exhausted = 1 AND exhausted_kind IS NULL)",
        )
        .bind(label)
        .bind(period)
        .fetch_one(&self.pool)
        .await?
            != 0)
    }

    pub async fn quota_exhausted(&self, label: &str, period: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM usage
             WHERE label = ? AND period = ? AND exhausted = 1 AND exhausted_kind = 'quota')",
        )
        .bind(label)
        .bind(period)
        .fetch_one(&self.pool)
        .await?
            != 0)
    }

    /// Clear only a pre-upgrade mark, so a concurrent real 402 isn't undone.
    pub async fn clear_legacy_exhausted(&self, label: &str, period: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE usage SET exhausted = 0
             WHERE label = ? AND period = ? AND exhausted = 1 AND exhausted_kind IS NULL",
        )
        .bind(label)
        .bind(period)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Clear a pre-upgrade mark and its probe lease in one commit, so no process sees half of it.
    pub async fn clear_legacy_exhausted_and_release_cooldown(
        &self,
        label: &str,
        period: &str,
        probe_until: i64,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let cleared = sqlx::query(
            "UPDATE usage SET exhausted = 0
             WHERE label = ? AND period = ? AND exhausted = 1 AND exhausted_kind IS NULL",
        )
        .bind(label)
        .bind(period)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if cleared {
            sqlx::query("DELETE FROM provider_cooldown WHERE label = ? AND until_ms = ?")
                .bind(label)
                .bind(probe_until)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(cleared)
    }

    pub async fn clear_quota_exhausted(&self, label: &str, period: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE usage SET exhausted = 0, exhausted_kind = NULL
             WHERE label = ? AND period = ? AND exhausted = 1 AND exhausted_kind = 'quota'",
        )
        .bind(label)
        .bind(period)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Persist a provider-request cooldown so CLI invocations and separate MCP processes honor it.
    pub async fn set_cooldown(&self, label: &str, delay: Duration) -> Result<()> {
        let millis = delay.as_millis().max(1).min(i64::MAX as u128) as i64;
        let until = Utc::now().timestamp_millis().saturating_add(millis);
        sqlx::query(
            "INSERT INTO provider_cooldown (label, until_ms) VALUES (?, ?)
             ON CONFLICT(label) DO UPDATE SET
                until_ms = max(provider_cooldown.until_ms, excluded.until_ms)",
        )
        .bind(label)
        .bind(until)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_credential_cooldowns(&self, label: &str) -> Result<()> {
        let mut q = sqlx::query(
            "DELETE FROM provider_cooldown WHERE label = ? OR label IN (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(label);
        for suffix in ["#rejected", "#search", "#read", "#dr", "#image"]
            .into_iter()
            .chain(OWNED.into_iter().filter(|s| s.ends_with("#down")))
        {
            q = q.bind(format!("{label}{suffix}"));
        }
        q.execute(&self.pool).await?;
        Ok(())
    }

    pub async fn cooldown_until(&self, label: &str) -> Result<Option<i64>> {
        let until =
            sqlx::query_scalar::<_, i64>("SELECT until_ms FROM provider_cooldown WHERE label = ?")
                .bind(label)
                .fetch_optional(&self.pool)
                .await?;
        Ok(until.filter(|&u| u > Utc::now().timestamp_millis()))
    }

    pub async fn cooldown_remaining(&self, label: &str) -> Result<Option<Duration>> {
        let now = Utc::now().timestamp_millis();
        let until =
            sqlx::query_scalar::<_, i64>("SELECT until_ms FROM provider_cooldown WHERE label = ?")
                .bind(label)
                .fetch_optional(&self.pool)
                .await?;
        let Some(until) = until else { return Ok(None) };
        if until > now {
            return Ok(Some(Duration::from_millis((until - now) as u64)));
        }
        Ok(None)
    }

    /// Claim the next probe window after a cooldown; expired rows stay so the claim is atomic.
    pub async fn claim_cooldown(&self, label: &str, delay: Duration) -> Result<Option<i64>> {
        let now = Utc::now().timestamp_millis();
        let millis = delay.as_millis().max(1).min(i64::MAX as u128) as i64;
        let until = now.saturating_add(millis);
        let result = sqlx::query(
            "INSERT INTO provider_cooldown (label, until_ms) VALUES (?, ?)
             ON CONFLICT(label) DO UPDATE SET until_ms = excluded.until_ms
             WHERE provider_cooldown.until_ms <= ?",
        )
        .bind(label)
        .bind(until)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok((result.rows_affected() == 1).then_some(until))
    }

    /// Release only the probe lease this caller acquired. A newer 429/402 cooldown wins the race.
    pub async fn release_cooldown(&self, label: &str, until: i64) -> Result<()> {
        sqlx::query("DELETE FROM provider_cooldown WHERE label = ? AND until_ms = ?")
            .bind(label)
            .bind(until)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Atomically claim `cost` units within `quota`, else `false`; `refund` if the attempt fails.
    pub async fn reserve(
        &self,
        provider: &str,
        label: &str,
        quota: i64,
        period: &str,
        cost: i64,
        probe_until: Option<i64>,
    ) -> Result<bool> {
        let now = Utc::now().timestamp_millis();
        let res = sqlx::query(
            "INSERT INTO usage (provider, label, period, used)
             SELECT ?, ?, ?, ?
             WHERE NOT EXISTS (
                SELECT 1 FROM provider_cooldown
                WHERE label = ? AND until_ms > ? AND (? IS NULL OR until_ms != ?)
             )
             ON CONFLICT(label, period) DO UPDATE SET used = used + excluded.used
                WHERE exhausted = 0 AND used + excluded.used <= ?
                  AND NOT EXISTS (
                    SELECT 1 FROM provider_cooldown
                    WHERE label = ? AND until_ms > ? AND (? IS NULL OR until_ms != ?)
                  )",
        )
        .bind(provider)
        .bind(label)
        .bind(period)
        .bind(cost)
        .bind(label)
        .bind(now)
        .bind(probe_until)
        .bind(probe_until)
        .bind(quota)
        .bind(label)
        .bind(now)
        .bind(probe_until)
        .bind(probe_until)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn reserve_provider(
        &self,
        provider: &str,
        label: &str,
        quota: i64,
        period: &str,
        probe_until: Option<i64>,
    ) -> Result<Option<ProviderReservation>> {
        let store = self.clone();
        let provider = provider.to_string();
        let label = label.to_string();
        let period = period.to_string();
        tokio::spawn(async move {
            if !store
                .reserve(&provider, &label, quota, &period, 1, probe_until)
                .await?
            {
                return Ok(None);
            }
            Ok(Some(ProviderReservation {
                store,
                provider,
                label,
                period,
                probe_until,
                pending: true,
            }))
        })
        .await
        .map_err(|error| Error::Config(error.to_string()))?
    }

    /// Hand back a reserved `cost` after the attempt it was claimed for failed.
    pub async fn refund(&self, label: &str, period: &str, cost: i64) -> Result<()> {
        sqlx::query("UPDATE usage SET used = max(used - ?, 0) WHERE label = ? AND period = ?")
            .bind(cost)
            .bind(label)
            .bind(period)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record(&self, provider: &str, label: &str, period: &str, cost: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO usage (provider, label, period, used) VALUES (?, ?, ?, ?)
             ON CONFLICT(label, period) DO UPDATE SET used = used + excluded.used",
        )
        .bind(provider)
        .bind(label)
        .bind(period)
        .bind(cost)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn mark_exhausted(&self, provider: &str, label: &str, period: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO usage (provider, label, period, used, exhausted, exhausted_kind)
             VALUES (?, ?, ?, 0, 1, 'quota')
             ON CONFLICT(label, period) DO UPDATE SET exhausted = 1, exhausted_kind = 'quota'",
        )
        .bind(provider)
        .bind(label)
        .bind(period)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Cache a provider-reported balance with the local count it was read against.
    pub async fn save_live(&self, label: &str, period: &str, bal: &LiveBalance) -> Result<()> {
        self.upsert_live(label, period, bal, false).await
    }

    /// Cache a reply's header reading; a reply landing late can't raise its window's ceiling.
    pub async fn save_reply_live(
        &self,
        label: &str,
        period: &str,
        bal: &LiveBalance,
    ) -> Result<()> {
        self.upsert_live(label, period, bal, true).await
    }

    async fn upsert_live(
        &self,
        label: &str,
        period: &str,
        bal: &LiveBalance,
        keep_lower: bool,
    ) -> Result<()> {
        // reset_at from a relative header drifts per reply; a minute apart is one window.
        sqlx::query(
            "INSERT INTO live_quota
             (label, period, used_at_fetch, remaining, total, usd, reset_at, fetched_at, paid)
             VALUES (?, ?, COALESCE((SELECT used FROM usage WHERE label = ? AND period = ?), 0),
                     ?, ?, ?, ?, ?, ?)
             ON CONFLICT(label) DO UPDATE SET period = excluded.period,
                used_at_fetch = excluded.used_at_fetch, remaining = excluded.remaining,
                total = excluded.total, usd = excluded.usd, reset_at = excluded.reset_at,
                fetched_at = excluded.fetched_at, paid = excluded.paid
             WHERE NOT ? OR live_quota.period != excluded.period
                OR ABS(COALESCE(live_quota.reset_at, 0) - COALESCE(excluded.reset_at, 0)) > 60000
                OR excluded.used_at_fetch + excluded.remaining
                   <= live_quota.used_at_fetch + live_quota.remaining",
        )
        .bind(label)
        .bind(period)
        .bind(label)
        .bind(period)
        .bind(bal.remaining)
        .bind(bal.total)
        .bind(bal.usd)
        .bind(bal.reset_at)
        .bind(Utc::now().timestamp_millis())
        .bind(bal.paid)
        .bind(keep_lower)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The cached live balance, until the provider's own renewal passes.
    pub async fn load_live(&self, label: &str) -> Result<Option<LiveRow>> {
        let now = Utc::now().timestamp_millis();
        Ok(self
            .last_live(label)
            .await?
            .filter(|r| r.reset_at.is_none_or(|t| t > now)))
    }

    /// The last live reading, even one whose renewal has passed.
    pub async fn last_live(&self, label: &str) -> Result<Option<LiveRow>> {
        let row = sqlx::query(
            "SELECT period, used_at_fetch, remaining, total, usd, paid, reset_at, fetched_at,
                COALESCE((SELECT used FROM usage
                          WHERE usage.label = live_quota.label
                            AND usage.period = live_quota.period), 0) AS used_now
             FROM live_quota WHERE label = ?",
        )
        .bind(label)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| LiveRow {
            period: r.get("period"),
            used_at_fetch: r.get("used_at_fetch"),
            used_now: r.get("used_now"),
            remaining: r.get("remaining"),
            total: r.get("total"),
            usd: r.get("usd"),
            paid: r.get("paid"),
            reset_at: r.get("reset_at"),
            fetched_at: r.get("fetched_at"),
        }))
    }

    /// A provider 402 spends the cached balance but keeps its ceiling and renewal date.
    pub async fn drain_live(&self, label: &str, period: &str) -> Result<()> {
        sqlx::query(
            "UPDATE live_quota SET remaining = 0, period = ?, fetched_at = ?,
                used_at_fetch = COALESCE((SELECT used FROM usage WHERE label = ? AND period = ?), 0)
             WHERE label = ?",
        )
        .bind(period)
        .bind(Utc::now().timestamp_millis())
        .bind(label)
        .bind(period)
        .bind(label)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_live(&self, label: &str) -> Result<()> {
        sqlx::query("DELETE FROM live_quota WHERE label = ?")
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn forget_live_usd(&self, label: &str) -> Result<()> {
        sqlx::query("UPDATE live_quota SET usd = NULL WHERE label = ?")
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn assign_proxy(&self, label: &str, proxy: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO proxy_assignment (label, proxy) VALUES (?, ?)
             ON CONFLICT(label) DO NOTHING",
        )
        .bind(label)
        .bind(proxy)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn replace_proxy(&self, label: &str, proxy: &str) -> Result<()> {
        sqlx::query("UPDATE proxy_assignment SET proxy = ? WHERE label = ?")
            .bind(proxy)
            .bind(label)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn assignment_count(&self) -> Result<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS n FROM proxy_assignment")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get("n"))
    }

    pub async fn proxy_for(&self, label: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT proxy FROM proxy_assignment WHERE label = ?")
            .bind(label)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get("proxy")))
    }

    pub async fn log_route(&self, e: &RouteLog<'_>) -> Result<()> {
        self.log_route_as(e, true).await
    }

    pub(crate) async fn log_route_as(&self, e: &RouteLog<'_>, plain: bool) -> Result<()> {
        let worker = crate::config::hosted_worker();
        self.expire_worker_logs().await?;
        let res = sqlx::query(
            "INSERT INTO route_log
                (ts, capability, provider, label, status, latency_ms, fail_from, fail_code, niche, debug_id, plain)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(if worker { fixed_capability(e.capability) } else { e.capability })
        .bind(if worker { fixed_provider(e.provider) } else { e.provider })
        .bind(if worker { "" } else { e.label })
        .bind(e.status)
        .bind(e.latency_ms)
        .bind(if worker { None } else { e.fail_from })
        .bind(e.fail_code)
        .bind(if worker { "" } else { e.niche })
        .bind(if worker { None } else { e.debug_id })
        .bind(plain)
        .execute(&self.pool)
        .await?;
        // Keep the table bounded (~last 1000 rows), amortized so it isn't run every call.
        if res.last_insert_rowid() % 200 == 0 {
            sqlx::query("DELETE FROM route_log WHERE id <= ?")
                .bind(res.last_insert_rowid() - 1000)
                .execute(&self.pool)
                .await
                .ok();
        }
        Ok(())
    }

    pub(crate) async fn expire_worker_logs(&self) -> Result<()> {
        if !crate::config::hosted_worker() {
            return Ok(());
        }
        let cutoff = (Utc::now() - chrono::Duration::days(14)).to_rfc3339();
        let mut tx = self
            .pool
            .begin_with(sqlx::AssertSqlSafe(String::from("BEGIN IMMEDIATE")))
            .await?;
        sqlx::query("INSERT INTO request_quota_month(api_key_id, month, used) SELECT api_key_id, substr(created_at, 1, 7), COUNT(*) FROM request_log WHERE created_at <= ? AND api_key_id IS NOT NULL GROUP BY api_key_id, substr(created_at, 1, 7) ON CONFLICT(api_key_id, month) DO UPDATE SET used = used + excluded.used")
            .bind(&cutoff).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM request_attempt WHERE created_at <= ?")
            .bind(&cutoff)
            .execute(&mut *tx)
            .await?;
        for query in [
            "DELETE FROM request_log WHERE created_at <= ?",
            "DELETE FROM route_log WHERE ts <= ?",
            "DELETE FROM audit_log WHERE created_at <= ?",
        ] {
            sqlx::query(query).bind(&cutoff).execute(&mut *tx).await?;
        }
        sqlx::query("DELETE FROM request_quota_month WHERE month < strftime('%Y-%m', 'now')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn recent_routes(&self, limit: i64) -> Result<Vec<RouteRow>> {
        let rows = sqlx::query(
            "SELECT id, ts, capability, provider, label, status, latency_ms, fail_from, fail_code, niche, debug_id, plain
             FROM route_log ORDER BY id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut out: Vec<RouteRow> = rows.iter().map(route_row).collect();
        out.reverse(); // chronological (oldest first)
        Ok(out)
    }

    pub async fn routes_since(&self, after_id: i64, limit: i64) -> Result<Vec<RouteRow>> {
        let rows = sqlx::query(
            "SELECT id, ts, capability, provider, label, status, latency_ms, fail_from, fail_code, niche, debug_id, plain
             FROM route_log WHERE id > ? ORDER BY id ASC LIMIT ?",
        )
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(route_row).collect())
    }

    pub async fn max_route_id(&self) -> Result<i64> {
        let row = sqlx::query("SELECT COALESCE(MAX(id), 0) AS m FROM route_log")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get("m"))
    }

    pub(crate) async fn set_debug_retention(&self, retention_hours: i64) -> Result<()> {
        self.debug_retention_hours
            .store(retention_hours.max(0), Ordering::Relaxed);
        self.expire_debug().await?;
        Ok(())
    }

    async fn expire_debug(&self) -> Result<String> {
        let cutoff = (Utc::now()
            - chrono::Duration::hours(self.debug_retention_hours.load(Ordering::Relaxed)))
        .to_rfc3339();
        sqlx::query("DELETE FROM debug_log WHERE ts <= ?")
            .bind(&cutoff)
            .execute(&self.pool)
            .await?;
        Ok(cutoff)
    }

    pub async fn log_debug(&self, e: &DebugLog<'_>, retention_hours: i64) -> Result<i64> {
        if crate::config::hosted_worker() {
            return Err(Error::Config("debug capture unavailable".into()));
        }
        self.debug_retention_hours
            .store(retention_hours.max(0), Ordering::Relaxed);
        let res = sqlx::query(
            "INSERT INTO debug_log
                (ts, capability, provider, label, status, latency_ms, request, response, error, http_trace)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(e.capability)
        .bind(e.provider)
        .bind(e.label)
        .bind(e.status)
        .bind(e.latency_ms)
        .bind(clip(e.request))
        .bind(e.response.map(clip))
        .bind(e.error.map(clip))
        .bind(e.http_trace.map(clip))
        .execute(&self.pool)
        .await?;
        // Amortized eviction keeps the row cap independent of the retention window.
        let id = res.last_insert_rowid();
        if id % 50 == 0 {
            let _ = self.expire_debug().await;
            sqlx::query("DELETE FROM debug_log WHERE id <= ?")
                .bind(id - DEBUG_MAX_ROWS)
                .execute(&self.pool)
                .await
                .ok();
        }
        Ok(id)
    }

    /// Newest-first page for the Debug tab's initial load, bodies in full.
    pub async fn recent_debug(&self, limit: i64) -> Result<Vec<DebugRow>> {
        let cutoff = self.expire_debug().await?;
        let rows = sqlx::query(
            "SELECT id, ts, capability, provider, label, status, latency_ms, request, response, error, http_trace
             FROM debug_log WHERE ts > ? ORDER BY id DESC LIMIT ?",
        )
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(debug_row).collect())
    }

    /// New rows since `after_id`, oldest-first, for incremental polling.
    pub async fn debug_since(&self, after_id: i64, limit: i64) -> Result<Vec<DebugRow>> {
        let cutoff = self.expire_debug().await?;
        let rows = sqlx::query(
            "SELECT id, ts, capability, provider, label, status, latency_ms, request, response, error, http_trace
             FROM debug_log WHERE id > ? AND ts > ? ORDER BY id ASC LIMIT ?",
        )
        .bind(after_id)
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(debug_row).collect())
    }

    pub async fn debug_get(&self, id: i64) -> Result<Option<DebugRow>> {
        let cutoff = self.expire_debug().await?;
        let row = sqlx::query(
            "SELECT id, ts, capability, provider, label, status, latency_ms, request, response, error, http_trace
             FROM debug_log WHERE id = ? AND ts > ?",
        )
        .bind(id)
        .bind(cutoff)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(debug_row))
    }

    pub async fn max_debug_id(&self) -> Result<i64> {
        let cutoff = self.expire_debug().await?;
        let row = sqlx::query("SELECT COALESCE(MAX(id), 0) AS m FROM debug_log WHERE ts > ?")
            .bind(cutoff)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get("m"))
    }
}

async fn lift_bench<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    label: &str,
) -> Result<()> {
    sqlx::query("DELETE FROM provider_cooldown WHERE label IN (?, ?, ?, ?)")
        .bind(format!("{label}#rejected"))
        .bind(format!("{label}#down"))
        .bind(format!("{label}#dr#down"))
        .bind(format!("{label}#image#down"))
        .execute(pool)
        .await?;
    Ok(())
}

async fn delete_rows(conn: &mut sqlx::SqliteConnection, label: &str) -> Result<()> {
    for suffix in OWNED {
        let owned = format!("{label}{suffix}");
        sqlx::query("DELETE FROM usage WHERE label = ?")
            .bind(&owned)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM provider_cooldown WHERE label = ?")
            .bind(&owned)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM live_quota WHERE label = ?")
            .bind(&owned)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query("DELETE FROM proxy_assignment WHERE label = ?")
        .bind(label)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM web_session WHERE label = ?")
        .bind(label)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Truncate at a char boundary so a giant scrape can't bloat one row, marking what was dropped.
fn clip(s: &str) -> String {
    if s.len() <= DEBUG_BODY_CAP {
        return s.to_string();
    }
    let mut end = DEBUG_BODY_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[+{} bytes truncated]", &s[..end], s.len() - end)
}

fn debug_row(r: &sqlx::sqlite::SqliteRow) -> DebugRow {
    DebugRow {
        id: r.get("id"),
        ts: r.get("ts"),
        capability: r.get("capability"),
        provider: r.get("provider"),
        label: r.get("label"),
        status: r.get("status"),
        latency_ms: r.get("latency_ms"),
        request: r.get("request"),
        response: r.get("response"),
        error: r.get("error"),
        http_trace: r.get("http_trace"),
    }
}

fn route_row(r: &sqlx::sqlite::SqliteRow) -> RouteRow {
    RouteRow {
        id: r.get("id"),
        ts: r.get("ts"),
        capability: r.get("capability"),
        provider: r.get("provider"),
        label: r.get("label"),
        status: r.get("status"),
        latency_ms: r.get("latency_ms"),
        fail_from: r.get("fail_from"),
        fail_code: r.get("fail_code"),
        niche: r.get("niche"),
        debug_id: r.get("debug_id"),
        plain: r.get("plain"),
    }
}

pub fn period_key(reset: Reset) -> String {
    match reset {
        Reset::Monthly => Utc::now().format("%Y-%m").to_string(),
        Reset::Daily => Utc::now().format("%Y-%m-%d").to_string(),
        Reset::Once => "lifetime".to_string(),
    }
}

fn fixed_provider(value: &str) -> &str {
    ProviderKind::all()
        .iter()
        .copied()
        .find(|kind| kind.as_str() == value)
        .map_or("unknown", ProviderKind::as_str)
}

fn fixed_capability(value: &str) -> &str {
    crate::providers::Capability::parse(value)
        .map_or("unknown", crate::providers::Capability::as_str)
}

fn fixed_action(value: &str) -> &str {
    match value {
        "setup" | "login" | "provider.replace" | "provider.add" | "provider.session"
        | "api_key.create" | "api_key.revoke" | "remote.check" | "instance.export" => value,
        _ => "admin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    #[tokio::test]
    async fn research_restart_persistence_and_ttl() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_research_restart_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        assert!(store
            .create_research_job("running", "owner", "exa", "/mcp")
            .await
            .unwrap());
        assert!(store
            .create_research_job("done", "owner", "exa", "/mcp")
            .await
            .unwrap());
        store
            .finish_research_job("done", Some("private report"), None)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE research_job DROP COLUMN profile")
            .execute(&store.pool)
            .await
            .unwrap();
        store.close().await;
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        store.recover_research_jobs().await.unwrap();
        let interrupted = store
            .research_job("running", "owner", "/mcp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(interrupted.0, "failed");
        assert!(interrupted.2.unwrap().contains("interrupted"));
        assert_eq!(
            store
                .research_job("done", "owner", "/mcp")
                .await
                .unwrap()
                .unwrap()
                .1
                .as_deref(),
            Some("private report")
        );
        assert!(store
            .research_job("done", "foreign", "/mcp")
            .await
            .unwrap()
            .is_none());
        sqlx::query("UPDATE research_job SET finished_at = ? WHERE id = 'done'")
            .bind(Utc::now().timestamp() - 86401)
            .execute(&store.pool)
            .await
            .unwrap();
        assert!(store
            .research_job("done", "owner", "/mcp")
            .await
            .unwrap()
            .is_none());
        store.cleanup_research_jobs().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM research_job WHERE id = 'done'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        store.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn schema_version_asset_matches_const() {
        let file: i64 = include_str!("../schema-version").trim().parse().unwrap();
        assert_eq!(file, SCHEMA);
    }

    #[test]
    fn old_schema_bumps_only_without_peers() {
        assert!(should_bump_user_version(0, 5));
        assert!(should_bump_user_version(1, 0));
        assert!(!should_bump_user_version(1, 3));
        assert!(!should_bump_user_version(SCHEMA, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_legacy_open_adds_exhaustion_kind_once() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_migration_race_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_file(&path);
        let legacy = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE usage (
                provider TEXT NOT NULL, label TEXT NOT NULL, period TEXT NOT NULL,
                used INTEGER NOT NULL DEFAULT 0, exhausted INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (label, period)
            )",
        )
        .execute(&legacy)
        .await
        .unwrap();
        legacy.close().await;

        let path = Arc::new(path.to_string_lossy().into_owned());
        let barrier = Arc::new(Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                Store::open(&path).await
            }));
        }
        let mut stores = Vec::new();
        for task in tasks {
            stores.push(task.await.unwrap().expect("concurrent Store::open"));
        }
        assert!(usage_has_exhausted_kind(&stores[0].pool).await.unwrap());
        for store in stores {
            store.pool.close().await;
        }
        let _ = std::fs::remove_file(path.as_str());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cooldown_probe_has_one_winner() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_probe_race_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO provider_cooldown(label, until_ms) VALUES ('account-1', 0)")
            .execute(&store.pool)
            .await
            .unwrap();

        let barrier = Arc::new(Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                store
                    .claim_cooldown("account-1", Duration::from_secs(60))
                    .await
                    .unwrap()
                    .is_some()
            }));
        }
        let mut winners = 0;
        for task in tasks {
            winners += usize::from(task.await.unwrap());
        }
        assert_eq!(winners, 1);
        store.pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn saved_session_lifts_logged_out_bench() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_session_bench_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        for label in ["gemini-2#rejected", "gemini-2#dr"] {
            store
                .set_cooldown(label, Duration::from_secs(300))
                .await
                .unwrap();
        }
        store
            .save_session("gemini-2", "gemini_web", "[]")
            .await
            .unwrap();
        assert!(store
            .cooldown_remaining("gemini-2#rejected")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .cooldown_remaining("gemini-2#dr")
            .await
            .unwrap()
            .is_some());
        store.pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn hosted_provider_hint_changes_only_inside_hosted_request() {
        assert!(provider_login_hint("grok_web").contains("fetchira login"));
        let hint = HOSTED_REQUEST_ID
            .scope("test".into(), async { provider_login_hint("grok_web") })
            .await;
        assert!(hint.contains("hosted dashboard"));
    }

    #[tokio::test]
    async fn too_new_schema_is_refused() {
        let path = std::env::temp_dir().join(format!("fetchira_schema_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA user_version = {}",
            SCHEMA + 1
        )))
        .execute(&store.pool)
        .await
        .unwrap();
        drop(store);
        let Err(err) = Store::open(path.to_str().unwrap()).await else {
            panic!("too-new schema must be refused");
        };
        assert!(err.to_string().contains("newer than this fetchira"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn route_log_roundtrips() {
        // A temp file, not ":memory:" — each pooled connection gets its own in-memory db.
        let path = std::env::temp_dir().join(format!("fetchira_route_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        assert_eq!(store.max_route_id().await.unwrap(), 0);

        store
            .log_route(&RouteLog {
                capability: "search",
                provider: "serper",
                label: "serper-1",
                status: 200,
                latency_ms: 198,
                fail_from: None,
                fail_code: None,
                niche: "",
                debug_id: None,
            })
            .await
            .unwrap();
        store
            .log_route(&RouteLog {
                capability: "search",
                provider: "tavily",
                label: "tavily-1",
                status: 200,
                latency_ms: 312,
                fail_from: Some("exa-1"),
                fail_code: Some(429),
                niche: "native",
                debug_id: Some(7),
            })
            .await
            .unwrap();

        let recent = store.recent_routes(10).await.unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].label, "serper-1"); // chronological: oldest first
        assert_eq!(recent[1].fail_from.as_deref(), Some("exa-1"));
        assert_eq!(recent[1].niche, "native");
        assert_eq!(recent[1].debug_id, Some(7));

        let since = store.routes_since(recent[0].id, 10).await.unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].label, "tavily-1");
        assert_eq!(store.max_route_id().await.unwrap(), recent[1].id);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn debug_log_roundtrips() {
        let path = std::env::temp_dir().join(format!("fetchira_debug_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();

        store
            .log_debug(
                &DebugLog {
                    capability: "search",
                    provider: "grok_web",
                    label: "grok-1",
                    status: 403,
                    latency_ms: 812,
                    request: r#"{"query":"hi"}"#,
                    response: None,
                    error: Some("grok anti-bot rejected this request"),
                    http_trace: Some(r#"[{"method":"POST","status":403}]"#),
                },
                24,
            )
            .await
            .unwrap();

        let recent = store.recent_debug(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].status, 403);
        assert_eq!(
            recent[0].error.as_deref(),
            Some("grok anti-bot rejected this request")
        );
        assert!(recent[0].response.is_none());
        assert_eq!(
            recent[0].http_trace.as_deref(),
            Some(r#"[{"method":"POST","status":403}]"#)
        );

        let id = recent[0].id;
        assert_eq!(store.max_debug_id().await.unwrap(), id);
        assert!(store.debug_since(id, 10).await.unwrap().is_empty());
        assert_eq!(store.debug_get(id).await.unwrap().unwrap().label, "grok-1");

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn debug_expiry_cleans_idle_captures_on_startup_and_reads() {
        let path =
            std::env::temp_dir().join(format!("fetchira_debug_expiry_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(path.to_str().unwrap()).await.unwrap();
        let entry = DebugLog {
            capability: "search",
            provider: "gdelt",
            label: "gdelt-1",
            status: 200,
            latency_ms: 1,
            request: "query",
            response: Some("results"),
            error: None,
            http_trace: None,
        };
        for reader in 0..5 {
            sqlx::query("DELETE FROM debug_log")
                .execute(&store.pool)
                .await
                .unwrap();
            let expired = store.log_debug(&entry, 1).await.unwrap();
            let fresh = store.log_debug(&entry, 1).await.unwrap();
            sqlx::query("UPDATE debug_log SET ts = ? WHERE id = ?")
                .bind((Utc::now() - chrono::Duration::hours(2)).to_rfc3339())
                .bind(expired)
                .execute(&store.pool)
                .await
                .unwrap();
            match reader {
                0 => {
                    store = Store::open(path.to_str().unwrap()).await.unwrap();
                    let cfg = crate::config::Config {
                        debug_log: crate::config::DebugLog {
                            retention_hours: 1,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    crate::router::Router::build(cfg, store.clone())
                        .await
                        .unwrap();
                }
                1 => assert_eq!(store.recent_debug(10).await.unwrap()[0].id, fresh),
                2 => assert_eq!(store.debug_since(0, 10).await.unwrap()[0].id, fresh),
                3 => assert!(store.debug_get(expired).await.unwrap().is_none()),
                _ => assert_eq!(store.max_debug_id().await.unwrap(), fresh),
            }
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM debug_log")
                    .fetch_one(&store.pool)
                    .await
                    .unwrap(),
                1
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clip_truncates_on_char_boundary() {
        let short = "é".repeat(10);
        assert_eq!(clip(&short), short);
        let big = "𝓍".repeat(DEBUG_BODY_CAP); // 4 bytes each
        let out = clip(&big);
        assert!(out.contains("truncated"));
        assert!(out.starts_with('𝓍'));
    }

    #[tokio::test]
    async fn dropped_provider_reservations_refund_but_settled_costs_remain() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_reservation_drop_{}.db",
            rand::random::<u64>()
        ));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let reservation = store
            .reserve_provider("tavily", "test", 3, "d", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.usage_for("test", "d").await.unwrap().used, 1);
        drop(reservation);
        tokio::time::timeout(Duration::from_secs(1), async {
            while store.usage_for("test", "d").await.unwrap().used != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let reservation = store
            .reserve_provider("tavily", "test", 3, "d", None)
            .await
            .unwrap()
            .unwrap();
        reservation.settle(Some(2)).await;
        assert_eq!(store.usage_for("test", "d").await.unwrap().used, 2);
        assert!(store
            .reserve_provider("tavily", "test", 2, "d", None)
            .await
            .unwrap()
            .is_none());
        assert_eq!(store.usage_for("test", "d").await.unwrap().used, 2);
    }

    #[tokio::test]
    async fn reserve_gates_quota() {
        let path = std::env::temp_dir().join(format!("fetchira_reserve_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();

        for _ in 0..3 {
            assert!(store
                .reserve("grok_web", "grok-1#dr", 3, "d", 1, None)
                .await
                .unwrap());
        }
        assert!(!store
            .reserve("grok_web", "grok-1#dr", 3, "d", 1, None)
            .await
            .unwrap());
        assert_eq!(store.remaining("grok-1#dr", 3, "d").await.unwrap(), 0);

        store.refund("grok-1#dr", "d", 1).await.unwrap();
        assert!(store
            .reserve("grok_web", "grok-1#dr", 3, "d", 1, None)
            .await
            .unwrap());

        store.refund("grok-1#dr", "d", 1).await.unwrap();
        store
            .mark_exhausted("grok_web", "grok-1#dr", "d")
            .await
            .unwrap();
        assert!(!store
            .reserve("grok_web", "grok-1#dr", 3, "d", 1, None)
            .await
            .unwrap());

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn live_snapshot_anchors_to_usage_and_expires_at_reset() {
        let path = std::env::temp_dir().join(format!("fetchira_live_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        store.record("serpapi", "serpapi-1", "m", 7).await.unwrap();
        let bal = LiveBalance {
            remaining: 40,
            total: 250,
            usd: None,
            paid: 0,
            reset_at: None,
        };
        store.save_live("serpapi-1", "m", &bal).await.unwrap();
        let snap = store.load_live("serpapi-1").await.unwrap().unwrap();
        assert_eq!(
            (snap.used_at_fetch, snap.remaining, snap.total),
            (7, 40, 250)
        );

        store.record("serpapi", "serpapi-1", "m", 3).await.unwrap();
        store.drain_live("serpapi-1", "m").await.unwrap();
        let snap = store.load_live("serpapi-1").await.unwrap().unwrap();
        assert_eq!(
            (snap.used_at_fetch, snap.remaining, snap.total),
            (10, 0, 250)
        );

        let expired = LiveBalance {
            reset_at: Some(Utc::now().timestamp_millis() - 1000),
            ..bal
        };
        store.save_live("serpapi-1", "m", &expired).await.unwrap();
        assert!(store.load_live("serpapi-1").await.unwrap().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn late_reply_with_a_drifted_reset_keeps_the_lower_reading() {
        let path = std::env::temp_dir().join(format!("fetchira_drift_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let at = Utc::now().timestamp_millis() + 3_600_000;
        let bal = LiveBalance {
            remaining: 0,
            total: 1000,
            usd: None,
            paid: 0,
            reset_at: Some(at),
        };
        store
            .save_reply_live("openalex-1", "d", &bal)
            .await
            .unwrap();
        let late = LiveBalance {
            remaining: 1,
            reset_at: Some(at + 300),
            ..bal
        };
        store
            .save_reply_live("openalex-1", "d", &late)
            .await
            .unwrap();
        let snap = store.load_live("openalex-1").await.unwrap().unwrap();
        assert_eq!(snap.remaining, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn rename_and_delete_carry_reread_markers_over_leftover_rows() {
        let path = std::env::temp_dir().join(format!("fetchira_rename_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let bal = LiveBalance {
            remaining: 40,
            total: 250,
            usd: None,
            paid: 0,
            reset_at: None,
        };
        store.save_live("old", "m", &bal).await.unwrap();
        store
            .save_live(
                "new",
                "m",
                &LiveBalance {
                    remaining: 1,
                    ..bal
                },
            )
            .await
            .unwrap();
        store
            .set_cooldown("old#dr#unread", Duration::from_secs(60))
            .await
            .unwrap();
        store.rename_account("old", "new").await.unwrap();
        assert_eq!(store.load_live("new").await.unwrap().unwrap().remaining, 40);
        assert!(store
            .cooldown_remaining("new#dr#unread")
            .await
            .unwrap()
            .is_some());
        store.delete_account("new").await.unwrap();
        assert!(store
            .cooldown_remaining("new#dr#unread")
            .await
            .unwrap()
            .is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn hosted_sessions_are_encrypted_and_legacy_rows_migrate() {
        let _guard = crate::secrets::env_lock();
        let path =
            std::env::temp_dir().join(format!("fetchira_session_crypto_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        std::env::set_var("FETCHIRA_MASTER_KEY", "session-test-master");
        store
            .save_session("encrypted", "grok_web", "super-secret-cookie")
            .await
            .unwrap();
        let raw: String = sqlx::query_scalar("SELECT cookies FROM web_session WHERE label = ?")
            .bind("encrypted")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert!(raw.starts_with("enc:"));
        assert!(!raw.contains("super-secret-cookie"));
        assert_eq!(
            store.load_session("encrypted").await.unwrap().as_deref(),
            Some("super-secret-cookie")
        );

        sqlx::query("INSERT INTO web_session(label,provider,cookies,updated) VALUES(?,?,?,?)")
            .bind("legacy")
            .bind("grok_web")
            .bind("legacy-cookie")
            .bind(Utc::now().to_rfc3339())
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            store.load_session("legacy").await.unwrap().as_deref(),
            Some("legacy-cookie")
        );
        let migrated: String =
            sqlx::query_scalar("SELECT cookies FROM web_session WHERE label = ?")
                .bind("legacy")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert!(migrated.starts_with("enc:"));
        std::env::remove_var("FETCHIRA_MASTER_KEY");
        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}

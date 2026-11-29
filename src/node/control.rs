use crate::gateway::identity::Identity;
use anyhow::{ensure, Context, Result};
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    tenant_id: String,
    plan_id: super::runtime::Plan,
    operation_id: String,
    entitlement_generation: i64,
    effective_at: i64,
    #[serde(deserialize_with = "required_date")]
    service_until: Option<i64>,
    #[serde(deserialize_with = "required_date")]
    delete_at: Option<i64>,
    #[serde(deserialize_with = "required_date")]
    backup_deadline: Option<i64>,
    #[serde(deserialize_with = "required_date")]
    trial_ends_at: Option<i64>,
}
fn required_date<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<i64>, D::Error> {
    Option::deserialize(d)
}
fn id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl Operation {
    fn validate(&self) -> bool {
        id(&self.tenant_id)
            && id(&self.operation_id)
            && self.entitlement_generation > 0
            && [self.service_until, self.delete_at, self.backup_deadline]
                .into_iter()
                .flatten()
                .try_fold(None, |previous, date| {
                    if previous.is_some_and(|p| p > date) {
                        None
                    } else {
                        Some(Some(date))
                    }
                })
                .is_some()
            && self.trial_ends_at.is_none_or(|end| {
                self.plan_id == super::runtime::Plan::Personal && self.service_until == Some(end)
            })
    }
    fn desired(&self, action: &str) -> String {
        let mut value = self.clone();
        value.operation_id.clear();
        value.entitlement_generation = 0;
        format!(
            "{}:{}",
            if matches!(action, "create" | "resume") {
                "active"
            } else {
                action
            },
            serde_json::to_string(&value).unwrap()
        )
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Error {
    InvalidRequest,
    Unauthorized,
    NotFound,
    Conflict,
    StaleGeneration,
    Tombstoned,
    AlreadyClaimed,
    CapacityUnavailable,
    Unavailable,
}
impl Error {
    fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::CapacityUnavailable | Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::CONFLICT,
        }
    }
}
#[derive(Clone, Deserialize, Serialize)]
struct Reply {
    operation_id: String,
    entitlement_generation: i64,
    readiness: String,
    error: Option<Error>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_link: Option<String>,
}
impl Reply {
    fn new(op: Option<&Operation>, readiness: &str, error: Option<Error>) -> Self {
        Self {
            operation_id: op.map(|o| o.operation_id.clone()).unwrap_or_default(),
            entitlement_generation: op.map(|o| o.entitlement_generation).unwrap_or(0),
            readiness: readiness.into(),
            error,
            claim_link: None,
        }
    }
    fn response(self) -> Response {
        let status = self.error.map(Error::status).unwrap_or(StatusCode::OK);
        let mut response = (status, Json(self)).into_response();
        response
            .headers_mut()
            .insert("cache-control", http::HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            "referrer-policy",
            http::HeaderValue::from_static("no-referrer"),
        );
        response
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    certificate: PathBuf,
    private_key: PathBuf,
    client_ca: PathBuf,
    client_fingerprints: Vec<String>,
}
pub(crate) struct Control {
    identity: Arc<Identity>,
    socket: PathBuf,
    links: tokio::sync::Mutex<HashMap<String, (i64, String)>>,
    clock: fn() -> i64,
}
impl Control {
    async fn open(
        identity: Arc<Identity>,
        path: &Path,
        socket: PathBuf,
        clock: fn() -> i64,
    ) -> Result<Arc<Self>> {
        sqlx::query("ATTACH DATABASE ? AS node")
            .bind(path.to_str().context("invalid node state path")?)
            .execute(&identity.pool)
            .await?;
        for statement in [
            "CREATE TABLE IF NOT EXISTS node.operations (id TEXT PRIMARY KEY, tenant TEXT NOT NULL, action TEXT NOT NULL, hash TEXT NOT NULL, body TEXT NOT NULL, result TEXT)",
            "CREATE TABLE IF NOT EXISTS node.tenants (id TEXT PRIMARY KEY, generation INTEGER NOT NULL, desired TEXT NOT NULL, readiness TEXT NOT NULL, operation TEXT NOT NULL, body TEXT NOT NULL, pending INTEGER NOT NULL DEFAULT 1, fresh INTEGER NOT NULL DEFAULT 1,local_action TEXT)",
            "CREATE TABLE IF NOT EXISTS node.tombstones (id TEXT PRIMARY KEY)",
            "CREATE TABLE IF NOT EXISTS node.auxiliary (tenant TEXT PRIMARY KEY, operation TEXT NOT NULL)",
        ] { sqlx::query(statement).execute(&identity.pool).await?; }
        identity
            .node_control
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(Arc::new(Self {
            identity,
            socket,
            links: Default::default(),
            clock,
        }))
    }
    async fn runtime(&self, action: &str, tenant: &str) -> Result<String> {
        tokio::time::timeout(Duration::from_secs(18), async {
            use tokio::io::AsyncReadExt;
            let mut stream = tokio::net::UnixStream::connect(&self.socket).await?;
            stream
                .write_all(format!("{action} {tenant}\n").as_bytes())
                .await?;
            let mut reply = String::new();
            tokio::io::BufReader::new(stream)
                .take(128)
                .read_line(&mut reply)
                .await?;
            ensure!(
                reply.ends_with('\n') && !matches!(reply.trim(), "error" | ""),
                "runtime unavailable"
            );
            Ok(reply.trim().to_string())
        })
        .await?
    }
    async fn claimed(&self, tenant: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subject WHERE tenant=?)")
                .bind(tenant)
                .fetch_one(&self.identity.pool)
                .await?,
        )
    }
    async fn reject(&self, action: &str, op: &Operation, error: Error) -> Result<Reply> {
        let reply = Reply::new(Some(op), "provisioning", Some(error));
        if matches!(error, Error::Unavailable | Error::CapacityUnavailable) {
            return Ok(reply);
        }
        let body = serde_json::to_string(op)?;
        let hash = format!("{:x}", Sha256::digest(format!("{action}:{body}")));
        sqlx::query("INSERT OR IGNORE INTO node.operations(id,tenant,action,hash,body,result) VALUES(?,?,?,?,?,?)")
            .bind(&op.operation_id).bind(&op.tenant_id).bind(action).bind(hash).bind(body).bind(serde_json::to_string(&reply)?).execute(&self.identity.pool).await?;
        Ok(reply)
    }
    async fn operation(&self, action: &str, op: &Operation) -> Result<Reply> {
        let gate = self.identity.node_lifecycle(&op.tenant_id);
        let _guard = gate.lock().await;
        let pool = &self.identity.pool;
        let body = serde_json::to_string(op)?;
        let hash = format!("{:x}", Sha256::digest(format!("{action}:{body}")));
        if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM node.tombstones WHERE id=?)")
            .bind(&op.tenant_id)
            .fetch_one(pool)
            .await?
        {
            if action == "delete" {
                if let Some(previous) =
                    sqlx::query_scalar::<_, String>("SELECT hash FROM node.operations WHERE id=?")
                        .bind(&op.operation_id)
                        .fetch_optional(pool)
                        .await?
                {
                    if previous != hash {
                        return self.reject(action, op, Error::Conflict).await;
                    }
                }
                if sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM node.tenants WHERE id=? AND fresh=0)",
                )
                .bind(&op.tenant_id)
                .fetch_one(pool)
                .await?
                {
                    let reply = self.finish("delete", op, false).await?;
                    if reply.error.is_some() {
                        return Ok(reply);
                    }
                }
                let mut tx = pool.begin().await?;
                sqlx::query("INSERT OR IGNORE INTO node.operations(id,tenant,action,hash,body) VALUES(?,?,?,?,?)")
                    .bind(&op.operation_id).bind(&op.tenant_id).bind(action).bind(&hash).bind(&body).execute(&mut *tx).await?;
                let previous = sqlx::query("SELECT hash,result FROM node.operations WHERE id=?")
                    .bind(&op.operation_id)
                    .fetch_one(&mut *tx)
                    .await?;
                if previous.get::<String, _>("hash") != hash {
                    tx.rollback().await?;
                    return Ok(Reply::new(Some(op), "provisioning", Some(Error::Conflict)));
                }
                if let Some(result) = previous.get::<Option<String>, _>("result") {
                    let reply: Reply = serde_json::from_str(&result)?;
                    if reply.readiness == "deleted" && reply.error.is_none() {
                        tx.commit().await?;
                        return Ok(reply);
                    }
                }
                let reply = Reply::new(Some(op), "deleted", None);
                sqlx::query("UPDATE node.operations SET result=? WHERE id=? AND hash=?")
                    .bind(serde_json::to_string(&reply)?)
                    .bind(&op.operation_id)
                    .bind(&hash)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("INSERT INTO node.tenants(id,generation,desired,readiness,operation,body,pending,fresh) VALUES(?,?,?,'deleted',?,?,0,1) ON CONFLICT(id) DO UPDATE SET generation=MAX(generation,excluded.generation),desired=excluded.desired,readiness='deleted',operation=excluded.operation,body=excluded.body,pending=0,fresh=1,local_action=NULL")
                    .bind(&op.tenant_id).bind(op.entitlement_generation).bind(op.desired(action)).bind(&op.operation_id).bind(&body).execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(reply);
            }
            return self.reject(action, op, Error::Tombstoned).await;
        }
        if let Some(row) = sqlx::query("SELECT hash,result FROM node.operations WHERE id=?")
            .bind(&op.operation_id)
            .fetch_optional(pool)
            .await?
        {
            if row.get::<String, _>("hash") != hash {
                return self.reject(action, op, Error::Conflict).await;
            }
            if let Some(result) = row.get::<Option<String>, _>("result") {
                let mut reply: Reply = serde_json::from_str(&result)?;
                if !self.claimed(&op.tenant_id).await? {
                    let mut links = self.links.lock().await;
                    links.retain(|_, (end, _)| *end > (self.clock)());
                    reply.claim_link = links.get(&op.operation_id).map(|(_, link)| link.clone());
                    if let Some(link) = &reply.claim_link {
                        let hash = crate::auth::hash_key(link.split_once('#').unwrap().1);
                        let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM voucher WHERE hash=? AND tenant=? AND expires>?)").bind(hash).bind(&op.tenant_id).bind((self.clock)()).fetch_one(pool).await?;
                        if !valid {
                            reply.claim_link = None;
                        }
                    }
                }
                return Ok(reply);
            }
        }
        let tenant = sqlx::query("SELECT * FROM node.tenants WHERE id=?")
            .bind(&op.tenant_id)
            .fetch_optional(pool)
            .await?;
        if let Some(row) = &tenant {
            let generation: i64 = row.get("generation");
            if op.entitlement_generation < generation {
                return self.reject(action, op, Error::StaleGeneration).await;
            }
            if op.entitlement_generation == generation
                && !matches!(action, "export-trigger" | "reissue-claim")
                && row.get::<String, _>("desired") != op.desired(action)
            {
                return self.reject(action, op, Error::Conflict).await;
            }
            if row.get::<bool, _>("pending")
                && row.get::<String, _>("operation") != op.operation_id
                && action != "delete"
                && row.get::<String, _>("desired").starts_with("delete:")
            {
                return self.reject(action, op, Error::Unavailable).await;
            }
            if row.get::<String, _>("readiness") == "deleted" {
                return self.reject(action, op, Error::Tombstoned).await;
            }
        } else if action != "create" {
            return self.reject(action, op, Error::NotFound).await;
        }
        if action == "reissue-claim" && self.claimed(&op.tenant_id).await? {
            return self.reject(action, op, Error::AlreadyClaimed).await;
        }
        if matches!(action, "create" | "resume") && op.plan_id == super::runtime::Plan::Personal {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subject WHERE tenant=? AND removed=0 AND pending_until IS NULL").bind(&op.tenant_id).fetch_one(pool).await?;
            if count > 1 {
                return self.reject(action, op, Error::Conflict).await;
            }
        }
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT OR IGNORE INTO node.operations(id,tenant,action,hash,body) VALUES(?,?,?,?,?)",
        )
        .bind(&op.operation_id)
        .bind(&op.tenant_id)
        .bind(action)
        .bind(hash)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
        let accepted: String = sqlx::query_scalar("SELECT hash FROM node.operations WHERE id=?")
            .bind(&op.operation_id)
            .fetch_one(&mut *tx)
            .await?;
        if accepted != format!("{:x}", Sha256::digest(format!("{action}:{body}"))) {
            tx.rollback().await?;
            return self.reject(action, op, Error::Conflict).await;
        }
        if matches!(action, "export-trigger" | "reissue-claim") {
            sqlx::query("INSERT INTO node.auxiliary(tenant,operation) VALUES(?,?) ON CONFLICT(tenant) DO UPDATE SET operation=excluded.operation")
                .bind(&op.tenant_id).bind(&op.operation_id).execute(&mut *tx).await?;
            sqlx::query("UPDATE node.tenants SET generation=? WHERE id=?")
                .bind(op.entitlement_generation)
                .bind(&op.tenant_id)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("DELETE FROM node.auxiliary WHERE tenant=?")
                .bind(&op.tenant_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO node.tenants(id,generation,desired,readiness,operation,body) VALUES(?,?,?,'provisioning',?,?) ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,desired=excluded.desired,operation=excluded.operation,body=excluded.body,pending=1,fresh=1,local_action=NULL,readiness='provisioning'")
                .bind(&op.tenant_id).bind(op.entitlement_generation).bind(op.desired(action)).bind(&op.operation_id).bind(&body).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.finish(action, op, true).await
    }
    async fn finish(&self, action: &str, op: &Operation, record: bool) -> Result<Reply> {
        let pool = &self.identity.pool;
        let tenant = &op.tenant_id;
        let mut reply = Reply::new(Some(op), "provisioning", None);
        let mut mint = false;
        let effect = async {
            match action {
                "create" | "resume" => {
                    let plan = if op.plan_id == super::runtime::Plan::Team {
                        "team"
                    } else {
                        "personal"
                    };
                    let result = self.runtime(&format!("{action}-{plan}"), tenant).await?;
                    if result == "capacity" {
                        return Ok(Some(Error::CapacityUnavailable));
                    }
                    self.identity
                        .set_entitlement(
                            tenant,
                            plan,
                            op.trial_ends_at.is_some_and(|end| end > (self.clock)()),
                        )
                        .await?;
                    if op.delete_at.is_some_and(|end| end <= (self.clock)()) {
                        return Ok(Some(Error::Conflict));
                    }
                    if op.service_until.is_some_and(|end| end <= (self.clock)()) {
                        return Ok(Some(Error::Conflict));
                    }
                    self.runtime("unfence", tenant).await?;
                    if self.runtime("start", tenant).await? == "capacity" {
                        return Ok(Some(Error::CapacityUnavailable));
                    }
                    reply.readiness = if self.claimed(tenant).await? {
                        "ready"
                    } else {
                        "unclaimed"
                    }
                    .into();
                    if action == "create" && reply.readiness == "unclaimed" {
                        mint = true;
                    }
                }
                "suspend" => {
                    ensure!(
                        self.runtime("stop", tenant).await? == "stopped",
                        "stop incomplete"
                    );
                    reply.readiness = "export_only".into();
                }
                "delete" => {
                    self.identity.revoke_tenant(tenant).await?;
                    ensure!(
                        self.runtime("delete", tenant).await? == "deleted",
                        "delete incomplete"
                    );
                    self.identity.delete_tenant_identity(tenant).await?;
                    reply.readiness = "deleted".into();
                }
                "reissue-claim" => {
                    if self.claimed(tenant).await? {
                        return Ok(Some(Error::AlreadyClaimed));
                    }
                    mint = true;
                    reply.readiness =
                        sqlx::query_scalar("SELECT readiness FROM node.tenants WHERE id=?")
                            .bind(tenant)
                            .fetch_one(pool)
                            .await?;
                }
                "export-trigger" => {
                    reply.readiness =
                        sqlx::query_scalar("SELECT readiness FROM node.tenants WHERE id=?")
                            .bind(tenant)
                            .fetch_one(pool)
                            .await?;
                }
                _ => unreachable!(),
            }
            Ok::<_, anyhow::Error>(None)
        }
        .await;
        reply.error = match effect {
            Ok(e) => e,
            Err(_) => Some(Error::Unavailable),
        };
        if reply
            .error
            .is_some_and(|e| matches!(e, Error::Unavailable | Error::CapacityUnavailable))
        {
            return Ok(reply);
        }
        let mut link = None;
        let mut tx = pool.begin().await?;
        if mint && reply.error.is_none() {
            let voucher = crate::gateway::identity::random();
            let inserted = sqlx::query("INSERT INTO voucher(hash,tenant,expires) SELECT ?,?,? WHERE NOT EXISTS(SELECT 1 FROM subject WHERE tenant=?) ON CONFLICT(tenant) DO UPDATE SET hash=excluded.hash,expires=excluded.expires")
                .bind(crate::auth::hash_key(&voucher)).bind(tenant).bind((self.clock)()+900).bind(tenant).execute(&mut *tx).await?;
            if inserted.rows_affected() == 1 {
                link = Some(format!("{}/claim#{voucher}", self.identity.origin));
            } else if action == "reissue-claim" {
                reply.error = Some(Error::AlreadyClaimed);
            } else {
                reply.readiness = "ready".into();
            }
        }
        if reply.readiness == "deleted" {
            sqlx::query("INSERT OR IGNORE INTO node.tombstones VALUES(?)")
                .bind(tenant)
                .execute(&mut *tx)
                .await?;
        }
        if record {
            sqlx::query("UPDATE node.operations SET result=? WHERE id=?")
                .bind(serde_json::to_string(&reply)?)
                .bind(&op.operation_id)
                .execute(&mut *tx)
                .await?;
        }
        if !matches!(action, "export-trigger" | "reissue-claim") {
            sqlx::query("UPDATE node.tenants SET readiness=?,pending=0,local_action=NULL,fresh=? WHERE id=?")
                .bind(&reply.readiness)
                .bind(reply.error.is_none())
                .bind(tenant)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(link) = link.filter(|_| reply.error.is_none()) {
            let mut links = self.links.lock().await;
            links.retain(|_, (end, _)| *end > (self.clock)());
            links.insert(
                op.operation_id.clone(),
                ((self.clock)() + 900, link.clone()),
            );
            reply.claim_link = Some(link);
        }
        Ok(reply)
    }
    async fn reconcile(&self) -> Result<()> {
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM node.tenants")
            .fetch_all(&self.identity.pool)
            .await?;
        for id in ids {
            let gate = self.identity.node_lifecycle(&id);
            let _guard = gate.lock().await;
            let row = sqlx::query("SELECT t.*,o.action,o.body AS operation_body FROM node.tenants t JOIN node.operations o ON o.id=t.operation WHERE t.id=?").bind(&id).fetch_one(&self.identity.pool).await?;
            let op: Operation =
                serde_json::from_str(&row.get::<String, _>(if row.get::<bool, _>("pending") {
                    "operation_body"
                } else {
                    "body"
                }))?;
            let action: String = row.get("action");
            if row.get::<String, _>("readiness") == "deleted" {
                if !row.get::<bool, _>("fresh") {
                    let _ = self.finish("delete", &op, false).await;
                }
                continue;
            }
            if !row.get::<bool, _>("fresh") {
                let local: Option<String> = row.get("local_action");
                if action == "delete"
                    || local.as_deref() == Some("delete")
                    || op.delete_at.is_some_and(|end| end <= (self.clock)())
                {
                    sqlx::query("UPDATE node.tenants SET pending=1,local_action='delete',readiness='provisioning' WHERE id=?").bind(&op.tenant_id).execute(&self.identity.pool).await?;
                    let _ = self.finish("delete", &op, false).await;
                }
                continue;
            }
            if row.get::<bool, _>("pending") {
                let local: Option<String> = row.get("local_action");
                let _ = self
                    .finish(local.as_deref().unwrap_or(&action), &op, local.is_none())
                    .await;
                continue;
            }
            let readiness: String = row.get("readiness");
            let now = (self.clock)();
            if op.delete_at.is_some_and(|end| end <= now)
                || op.service_until.is_some_and(|end| end <= now) && readiness != "export_only"
            {
                let action = if op.delete_at.is_some_and(|end| end <= now) {
                    "delete"
                } else {
                    "suspend"
                };
                sqlx::query("UPDATE node.tenants SET pending=1,readiness='provisioning',local_action=? WHERE id=?").bind(action).bind(&op.tenant_id).execute(&self.identity.pool).await?;
                let _ = self.finish(action, &op, false).await;
            } else if row.get::<bool, _>("fresh")
                && matches!(readiness.as_str(), "ready" | "unclaimed")
            {
                let _ = self.runtime("unfence", &op.tenant_id).await;
            }
        }
        Ok(())
    }
    async fn handle(&self, request: Request<Body>) -> Response {
        let path = request.uri().path().to_owned();
        let action = path.strip_prefix("/v1/operations/");
        let status = path
            .strip_prefix("/v1/tenants/")
            .and_then(|p| p.strip_suffix("/status"));
        if (action.is_some() && request.method() != Method::POST)
            || (status.is_some() && request.method() != Method::GET)
        {
            let mut response =
                Reply::new(None, "provisioning", Some(Error::InvalidRequest)).response();
            *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            return response;
        }
        let result = if let Some(action) = action {
            if !matches!(
                action,
                "create" | "resume" | "suspend" | "delete" | "export-trigger" | "reissue-claim"
            ) {
                return Reply::new(None, "provisioning", Some(Error::InvalidRequest)).response();
            }
            if request
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_none_or(|v| v.split(';').next() != Some("application/json"))
            {
                return Reply::new(None, "provisioning", Some(Error::InvalidRequest)).response();
            }
            let bytes = match to_bytes(request.into_body(), 16384).await {
                Ok(b) => b,
                Err(_) => {
                    return Reply::new(None, "provisioning", Some(Error::InvalidRequest)).response()
                }
            };
            let op: Operation = match serde_json::from_slice(&bytes) {
                Ok(op) => op,
                Err(_) => {
                    return Reply::new(None, "provisioning", Some(Error::InvalidRequest)).response()
                }
            };
            if !op.validate() {
                return Reply::new(Some(&op), "provisioning", Some(Error::InvalidRequest))
                    .response();
            }
            match self.operation(action, &op).await {
                Ok(r) => r,
                Err(_) => Reply::new(Some(&op), "provisioning", Some(Error::Unavailable)),
            }
        } else if let Some(tenant) = status.filter(|t| id(t)) {
            match sqlx::query("SELECT COALESCE(a.operation,t.operation) AS operation,t.generation,t.readiness FROM node.tenants t LEFT JOIN node.auxiliary a ON a.tenant=t.id WHERE t.id=?")
                .bind(tenant)
                .fetch_optional(&self.identity.pool)
                .await
            {
                Ok(Some(row)) => Reply {
                    operation_id: row.get("operation"),
                    entitlement_generation: row.get("generation"),
                    readiness: if row.get::<String, _>("readiness") == "unclaimed"
                        && self.claimed(tenant).await.unwrap_or(false)
                    {
                        "ready".into()
                    } else {
                        row.get("readiness")
                    },
                    error: None,
                    claim_link: None,
                },
                Ok(None) => Reply::new(None, "provisioning", Some(Error::NotFound)),
                Err(_) => Reply::new(None, "provisioning", Some(Error::Unavailable)),
            }
        } else {
            Reply::new(None, "provisioning", Some(Error::InvalidRequest))
        };
        result.response()
    }
}

pub(crate) async fn start(identity: Arc<Identity>, home: &Path) -> Result<()> {
    let Some(path) = std::env::var_os("FETCHIRA_NODE_CONTROL_CONFIG") else {
        return Ok(());
    };
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    ensure!(
        match config.listen.ip() {
            std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
            std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
        },
        "control listener requires private address"
    );
    let control = Control::open(
        identity,
        &home.join("node.db"),
        std::env::var("FETCHIRA_SUPERVISOR_SOCKET")?.into(),
        || chrono::Utc::now().timestamp(),
    )
    .await?;
    control.reconcile().await?;
    let acceptor = tls(&config)?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let maintenance = control.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _ = maintenance.reconcile().await;
        }
    });
    tokio::spawn(async move {
        let clients = Arc::new(tokio::sync::Semaphore::new(32));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (acceptor, control, clients) = (acceptor.clone(), control.clone(), clients.clone());
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(20), async move {
                    let stream = acceptor.accept(stream).await?;
                    let _permit = clients.try_acquire_owned()?;
                    hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .max_buf_size(32768)
                        .serve_connection(
                            hyper_util::rt::TokioIo::new(stream),
                            hyper::service::service_fn(move |request| {
                                let control = control.clone();
                                async move {
                                    Ok::<_, std::convert::Infallible>(
                                        control.handle(request.map(Body::new)).await,
                                    )
                                }
                            }),
                        )
                        .await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            });
        }
    });
    Ok(())
}

#[derive(Debug)]
struct PinnedClients {
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
    fingerprints: Vec<String>,
}
impl rustls::server::danger::ClientCertVerifier for PinnedClients {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.verifier.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        end: &rustls::pki_types::CertificateDer<'_>,
        chain: &[rustls::pki_types::CertificateDer<'_>],
        now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        if !self
            .fingerprints
            .contains(&format!("{:x}", Sha256::digest(end.as_ref())))
        {
            return Err(rustls::Error::General("client certificate rejected".into()));
        }
        self.verifier.verify_client_cert(end, chain, now)
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls12_signature(m, c, d)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls13_signature(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}
fn tls(config: &Config) -> Result<tokio_rustls::TlsAcceptor> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    ensure!(
        !config.client_fingerprints.is_empty()
            && config.client_fingerprints.iter().all(|f| f.len() == 64
                && f.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))),
        "invalid client fingerprints"
    );
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(std::fs::read(&config.client_ca)?))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(PinnedClients {
            verifier,
            fingerprints: config.client_fingerprints.clone(),
        }))
        .with_single_cert(
            vec![CertificateDer::from(std::fs::read(&config.certificate)?)],
            PrivateKeyDer::try_from(std::fs::read(&config.private_key)?)
                .map_err(|_| anyhow::anyhow!("invalid private key"))?,
        )?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

pub(super) async fn archive_recovery(
    builder: &mut tar::Builder<std::fs::File>,
    stage: &Path,
    identity: &Path,
) -> Result<()> {
    let path = identity.with_file_name("node.db");
    if path.try_exists()? {
        let snapshot = crate::hosted_update::backup_db(
            stage,
            path.to_str().context("invalid node database path")?,
        )
        .await?;
        builder.append_path_with_name(snapshot, "node.db")?;
    }
    Ok(())
}
pub(super) async fn restore_recovery(bytes: Option<&Vec<u8>>, identity: &Path) -> Result<()> {
    let Some(bytes) = bytes else {
        return Ok(());
    };
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let path = identity.with_file_name("node.db");
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path))
        .await?;
    sqlx::query("UPDATE tenants SET fresh=0")
        .execute(&pool)
        .await?;
    pool.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const TENANT: &str = "0123456789abcdef0123456789abcdef";
    const FIXTURE: &str = r#"{"tenant_id":"0123456789abcdef0123456789abcdef","plan_id":"personal","operation_id":"fedcba9876543210fedcba9876543210","entitlement_generation":1,"effective_at":1800000000,"service_until":1801209600,"delete_at":1801814400,"backup_deadline":1804406400,"trial_ends_at":1801209600}"#;
    fn now() -> i64 {
        1800000000
    }
    struct Fixture {
        control: Arc<Control>,
        root: PathBuf,
        server: tokio::task::JoinHandle<()>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    async fn fixture() -> Fixture {
        let root = PathBuf::from(format!("/tmp/nc-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let socket = root.join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let faults = root.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                if line.starts_with("start ") {
                    std::fs::write(faults.join("started"), "started").unwrap();
                }
                if line.starts_with("delete ") {
                    let path = faults.join("deletes");
                    let previous = std::fs::read_to_string(&path).unwrap_or_default();
                    std::fs::write(path, format!("{previous}x")).unwrap();
                }
                let reply = match line.split(' ').next().unwrap() {
                    "stop" if faults.join("stop-error").exists() => "error",
                    "unfence" if faults.join("restore-fenced").exists() => "error",
                    "stop" => "stopped",
                    "delete" => "deleted",
                    "start" => "running",
                    _ => "provisioned",
                };
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let identity = Identity::open(
            &root.join("identity.db"),
            &"https://mcp.fetchira.dev".parse().unwrap(),
        )
        .await
        .unwrap();
        let control = Control::open(identity, &root.join("node.db"), socket, now)
            .await
            .unwrap();
        Fixture {
            control,
            root,
            server,
        }
    }
    fn operation() -> Operation {
        serde_json::from_str(FIXTURE).unwrap()
    }
    fn request(method: &str, path: &str, body: String) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }
    #[tokio::test]
    async fn create_and_resume_start_unclaimed_tenant() {
        let f = fixture().await;
        let mut op = operation();
        assert_eq!(
            f.control.operation("create", &op).await.unwrap().readiness,
            "unclaimed"
        );
        assert!(f.root.join("started").exists());
        std::fs::remove_file(f.root.join("started")).unwrap();
        op.operation_id = "a".repeat(32);
        op.entitlement_generation += 1;
        assert_eq!(
            f.control.operation("resume", &op).await.unwrap().readiness,
            "unclaimed"
        );
        assert!(f.root.join("started").exists());
    }
    #[tokio::test]
    async fn strict_http_and_contract_fixtures() {
        let f = fixture().await;
        for (method, path, body, status) in [
            ("PUT", "/v1/operations/create", FIXTURE.to_string(), 405),
            ("POST", "/v1/operations/unknown", FIXTURE.to_string(), 400),
            (
                "POST",
                "/v1/operations/create",
                FIXTURE.replace("\"plan_id\"", "\"unknown\":true,\"plan_id\""),
                400,
            ),
            ("POST", "/v1/operations/create", "x".repeat(16385), 400),
            (
                "GET",
                "/v1/tenants/0123456789abcdef0123456789abcdef/status",
                String::new(),
                404,
            ),
        ] {
            let response = f.control.handle(request(method, path, body)).await;
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        }
        let op = operation();
        assert!(op.validate());
        let mut value: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        value.as_object_mut().unwrap().remove("delete_at");
        assert!(serde_json::from_value::<Operation>(value).is_err());
        let response = f
            .control
            .handle(request("POST", "/v1/operations/create", FIXTURE.into()))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let reply: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(reply["operation_id"], op.operation_id);
        assert_eq!(reply["readiness"], "unclaimed");
        assert!(reply["error"].is_null());
        assert!(reply["claim_link"]
            .as_str()
            .unwrap()
            .starts_with("https://mcp.fetchira.dev/claim#"));
        let status = f
            .control
            .handle(request(
                "GET",
                &format!("/v1/tenants/{TENANT}/status"),
                String::new(),
            ))
            .await;
        let status: serde_json::Value =
            serde_json::from_slice(&to_bytes(status.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(status.as_object().unwrap().len(), 4);
        assert!(status.get("claim_link").is_none());
    }
    #[tokio::test]
    async fn replay_generations_and_tombstone_dominance() {
        let f = fixture().await;
        let mut op = operation();
        let first = f.control.operation("create", &op).await.unwrap();
        let replay = f.control.operation("create", &op).await.unwrap();
        assert_eq!(first.claim_link, replay.claim_link);
        let voucher = first.claim_link.unwrap();
        let durable = std::fs::read(f.root.join("node.db")).unwrap();
        assert!(!durable
            .windows(voucher.len())
            .any(|w| w == voucher.as_bytes()));
        op.plan_id = super::super::runtime::Plan::Team;
        assert_eq!(
            f.control.operation("create", &op).await.unwrap().error,
            Some(Error::Conflict)
        );
        op = operation();
        op.operation_id = "1".repeat(32);
        op.entitlement_generation = 2;
        assert!(f
            .control
            .operation("resume", &op)
            .await
            .unwrap()
            .error
            .is_none());
        op.operation_id = "2".repeat(32);
        op.entitlement_generation = 1;
        assert_eq!(
            f.control.operation("resume", &op).await.unwrap().error,
            Some(Error::StaleGeneration)
        );
        op.operation_id = "3".repeat(32);
        op.entitlement_generation = 3;
        let deleted = f.control.operation("delete", &op).await.unwrap();
        assert_eq!(deleted.readiness, "deleted");
        let replay = f.control.operation("delete", &op).await.unwrap();
        assert_eq!(replay.readiness, "deleted");
        assert!(replay.error.is_none());
        for action in ["create", "resume"] {
            op.entitlement_generation += 1;
            op.operation_id = format!("{:032x}", op.entitlement_generation);
            assert_eq!(
                f.control.operation(action, &op).await.unwrap().error,
                Some(Error::Tombstoned)
            );
        }
        assert_eq!(
            f.control
                .operation("create", &operation())
                .await
                .unwrap()
                .error,
            Some(Error::Tombstoned)
        );
    }
    #[tokio::test]
    async fn tombstone_deletes_record_operations_and_reject_changed_replays() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        op.operation_id = "1".repeat(32);
        op.entitlement_generation = 2;
        f.control.operation("delete", &op).await.unwrap();
        op.operation_id = "2".repeat(32);
        op.entitlement_generation = 3;
        let reply = f.control.operation("delete", &op).await.unwrap();
        assert_eq!(reply.readiness, "deleted");
        assert!(reply.error.is_none());
        let row = sqlx::query("SELECT operation,generation FROM node.tenants WHERE id=?")
            .bind(&op.tenant_id)
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("operation"), op.operation_id);
        assert_eq!(row.get::<i64, _>("generation"), 3);
        let replay = f.control.operation("delete", &op).await.unwrap();
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            serde_json::to_string(&replay).unwrap()
        );
        op.entitlement_generation = 4;
        assert_eq!(
            f.control.operation("delete", &op).await.unwrap().error,
            Some(Error::Conflict)
        );
        op.entitlement_generation = 3;
        assert!(f
            .control
            .operation("delete", &op)
            .await
            .unwrap()
            .error
            .is_none());
    }

    #[tokio::test]
    async fn rotation_claiming_and_expired_replay() {
        let f = fixture().await;
        let first = f.control.operation("create", &operation()).await.unwrap();
        let mut op = operation();
        op.operation_id = "1".repeat(32);
        let second = f.control.operation("reissue-claim", &op).await.unwrap();
        assert_ne!(first.claim_link, second.claim_link);
        assert!(f
            .control
            .operation("create", &operation())
            .await
            .unwrap()
            .claim_link
            .is_none());
        f.control
            .links
            .lock()
            .await
            .get_mut(&op.operation_id)
            .unwrap()
            .0 = now() - 1;
        assert!(f
            .control
            .operation("reissue-claim", &op)
            .await
            .unwrap()
            .claim_link
            .is_none());
        sqlx::query("INSERT INTO subject(id,tenant) VALUES('owner',?)")
            .bind(TENANT)
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        op.operation_id = "2".repeat(32);
        assert_eq!(
            f.control
                .operation("reissue-claim", &op)
                .await
                .unwrap()
                .error,
            Some(Error::AlreadyClaimed)
        );
    }
    #[tokio::test]
    async fn offline_deadlines_and_gateway_gate() {
        let f = fixture().await;
        let op = operation();
        f.control.operation("create", &op).await.unwrap();
        assert!(f.control.identity.node_admits(TENANT, false).await.unwrap());
        let mut body = op.clone();
        body.service_until = Some(now() - 1);
        body.trial_ends_at = None;
        sqlx::query("UPDATE node.tenants SET body=?")
            .bind(serde_json::to_string(&body).unwrap())
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        f.control.reconcile().await.unwrap();
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
        assert!(f.control.identity.node_admits(TENANT, true).await.unwrap());
        body.delete_at = Some(now() - 1);
        sqlx::query("UPDATE node.tenants SET body=?")
            .bind(serde_json::to_string(&body).unwrap())
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        f.control.reconcile().await.unwrap();
        assert!(!f.control.identity.node_admits(TENANT, true).await.unwrap());
        let mut deletion = op.clone();
        deletion.operation_id = "9".repeat(32);
        let reply = f.control.operation("delete", &deletion).await.unwrap();
        assert_eq!(reply.readiness, "deleted");
        assert!(reply.error.is_none());
        let recorded: String = sqlx::query_scalar("SELECT result FROM node.operations WHERE id=?")
            .bind(&deletion.operation_id)
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Reply>(&recorded).unwrap().readiness,
            "deleted"
        );
        f.control.reconcile().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(f.root.join("deletes")).unwrap(),
            "x"
        );
        sqlx::query("UPDATE node.tenants SET fresh=0")
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        f.control.reconcile().await.unwrap();
        f.control.reconcile().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(f.root.join("deletes")).unwrap(),
            "xx"
        );
        deletion.plan_id = super::super::runtime::Plan::Team;
        assert_eq!(
            f.control
                .operation("delete", &deletion)
                .await
                .unwrap()
                .error,
            Some(Error::Conflict)
        );
        assert_eq!(
            f.control.operation("resume", &op).await.unwrap().error,
            Some(Error::Tombstoned)
        );
    }
    #[tokio::test]
    async fn auxiliary_operations_preserve_restore_gate_and_lifecycle_intent() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        for action in ["export-trigger", "reissue-claim"] {
            sqlx::query("UPDATE node.tenants SET fresh=0,pending=1,local_action='suspend'")
                .execute(&f.control.identity.pool)
                .await
                .unwrap();
            op.operation_id = if action == "export-trigger" { "5" } else { "6" }.repeat(32);
            f.control.operation(action, &op).await.unwrap();
            let row = sqlx::query("SELECT fresh,pending,local_action,operation FROM node.tenants")
                .fetch_one(&f.control.identity.pool)
                .await
                .unwrap();
            assert!(!row.get::<bool, _>("fresh"));
            assert!(row.get::<bool, _>("pending"));
            assert_eq!(row.get::<String, _>("local_action"), "suspend");
            assert_eq!(row.get::<String, _>("operation"), operation().operation_id);
            assert!(!f.control.identity.node_admits(TENANT, true).await.unwrap());
            let response = f
                .control
                .handle(request(
                    "GET",
                    &format!("/v1/tenants/{TENANT}/status"),
                    String::new(),
                ))
                .await;
            let body = to_bytes(response.into_body(), 16384).await.unwrap();
            let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status["operation_id"], op.operation_id);
        }
    }

    #[tokio::test]
    async fn export_notification_preserves_failed_suspension_recovery() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        std::fs::write(f.root.join("stop-error"), "").unwrap();
        op.entitlement_generation += 1;
        op.operation_id = "1".repeat(32);
        assert_eq!(
            f.control.operation("suspend", &op).await.unwrap().error,
            Some(Error::Unavailable)
        );
        let suspension = op.operation_id.clone();
        op.operation_id = "2".repeat(32);
        f.control.operation("export-trigger", &op).await.unwrap();
        let row = sqlx::query("SELECT operation,pending FROM node.tenants")
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("operation"), suspension);
        assert!(row.get::<bool, _>("pending"));
        std::fs::remove_file(f.root.join("stop-error")).unwrap();
        f.control.reconcile().await.unwrap();
        assert!(f.control.identity.node_admits(TENANT, true).await.unwrap());
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
    }

    #[tokio::test]
    async fn restore_fenced_resume_remains_retryable() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        let fence = f.root.join("restore-fenced");
        std::fs::write(&fence, "").unwrap();
        op.operation_id = "1".repeat(32);
        let reply = f.control.operation("resume", &op).await.unwrap();
        assert_eq!(reply.error, Some(Error::Unavailable));
        assert!(fence.exists());
        f.control.reconcile().await.unwrap();
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
        std::fs::remove_file(fence).unwrap();
        assert!(f
            .control
            .operation("resume", &op)
            .await
            .unwrap()
            .error
            .is_none());
        assert!(f.control.identity.node_admits(TENANT, false).await.unwrap());
    }

    #[tokio::test]
    async fn claim_rotation_preserves_suspension() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        op.entitlement_generation += 1;
        op.operation_id = "1".repeat(32);
        assert_eq!(
            f.control.operation("suspend", &op).await.unwrap().readiness,
            "export_only"
        );
        op.operation_id = "2".repeat(32);
        let reply = f.control.operation("reissue-claim", &op).await.unwrap();
        assert_eq!(reply.readiness, "export_only");
        assert!(reply.claim_link.is_some());
        let replay = f.control.operation("reissue-claim", &op).await.unwrap();
        assert_eq!(replay.readiness, "export_only");
        assert_eq!(replay.claim_link, reply.claim_link);
        sqlx::query("INSERT INTO subject(id,tenant) VALUES('owner',?)")
            .bind(TENANT)
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
        assert!(f.control.identity.node_admits(TENANT, true).await.unwrap());
        f.control.reconcile().await.unwrap();
        let readiness: String = sqlx::query_scalar("SELECT readiness FROM node.tenants")
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(readiness, "export_only");
    }

    #[tokio::test]
    async fn operation_ids_remain_unique_across_tenant_locks() {
        let f = fixture().await;
        let first = operation();
        let mut second = operation();
        second.tenant_id = "a".repeat(32);
        let (first, second) = tokio::join!(
            f.control.operation("create", &first),
            f.control.operation("create", &second)
        );
        let errors = [first.unwrap().error, second.unwrap().error];
        assert_eq!(
            errors
                .iter()
                .filter(|e| **e == Some(Error::Conflict))
                .count(),
            1
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM node.tenants")
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn tenant_lifecycle_locks_do_not_block_other_tenants() {
        let f = fixture().await;
        let gate = f.control.identity.node_lifecycle(TENANT);
        let _guard = gate.lock().await;
        let mut op = operation();
        op.tenant_id = "a".repeat(32);
        let reply =
            tokio::time::timeout(Duration::from_secs(2), f.control.operation("create", &op))
                .await
                .unwrap()
                .unwrap();
        assert!(reply.error.is_none());
        assert!(f
            .control
            .identity
            .node_lifecycle(TENANT)
            .try_lock()
            .is_err());
    }

    #[tokio::test]
    async fn recovery_requires_a_new_accepted_operation() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        let snapshot =
            crate::hosted_update::backup_db(&f.root, f.root.join("node.db").to_str().unwrap())
                .await
                .unwrap();
        let restored = f.root.join("restored");
        std::fs::create_dir(&restored).unwrap();
        restore_recovery(
            Some(&std::fs::read(snapshot).unwrap()),
            &restored.join("identity.db"),
        )
        .await
        .unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(restored.join("node.db")),
            )
            .await
            .unwrap();
        let fresh: bool = sqlx::query_scalar("SELECT fresh FROM tenants")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!fresh);
        pool.close().await;
        sqlx::query("UPDATE node.tenants SET fresh=0")
            .execute(&f.control.identity.pool)
            .await
            .unwrap();
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
        f.control.operation("create", &op).await.unwrap();
        assert!(!f.control.identity.node_admits(TENANT, false).await.unwrap());
        op.operation_id = "4".repeat(32);
        f.control.operation("resume", &op).await.unwrap();
        assert!(f.control.identity.node_admits(TENANT, false).await.unwrap());
    }
    #[tokio::test]
    async fn deletion_journal_replays_after_removal_before_commit() {
        let f = fixture().await;
        let mut op = operation();
        f.control.operation("create", &op).await.unwrap();
        op.operation_id = "1".repeat(32);
        op.entitlement_generation = 2;
        let body = serde_json::to_string(&op).unwrap();
        sqlx::query(
            "INSERT INTO node.operations(id,tenant,action,hash,body) VALUES(?,?,'delete','hash',?)",
        )
        .bind(&op.operation_id)
        .bind(TENANT)
        .bind(&body)
        .execute(&f.control.identity.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE node.tenants SET operation=?,body=?,generation=2,pending=1,readiness='provisioning'").bind(&op.operation_id).bind(body).execute(&f.control.identity.pool).await.unwrap();
        f.control.runtime("delete", TENANT).await.unwrap();
        f.control.reconcile().await.unwrap();
        let readiness: String = sqlx::query_scalar("SELECT readiness FROM node.tenants")
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert_eq!(readiness, "deleted");
        let pending: bool = sqlx::query_scalar("SELECT pending FROM node.tenants")
            .fetch_one(&f.control.identity.pool)
            .await
            .unwrap();
        assert!(!pending);
    }
}

#[cfg(test)]
mod tls_tests {
    use super::*;
    use std::process::Command;
    struct Certificates(PathBuf);

    impl Drop for Certificates {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    impl Certificates {
        fn openssl(&self, args: &[&str]) {
            let output = Command::new("openssl")
                .args(args)
                .current_dir(&self.0)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn new() -> Self {
            let fixture = Self(
                std::env::temp_dir().join(format!("fetchira-unlock-{}", rand::random::<u64>())),
            );
            std::fs::create_dir(&fixture.0).unwrap();
            fixture.openssl(&[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "1",
                "-subj",
                "/CN=Test CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
            ]);
            fixture.openssl(&["x509", "-in", "ca.pem", "-outform", "DER", "-out", "ca.der"]);
            for (name, usage) in [
                ("server", "serverAuth"),
                ("client", "clientAuth"),
                ("wrong", "clientAuth"),
            ] {
                fixture.openssl(&[
                    "req",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    &format!("{name}.key"),
                    "-out",
                    &format!("{name}.csr"),
                    "-subj",
                    "/CN=localhost",
                ]);
                std::fs::write(fixture.path("extensions"), format!("basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:localhost\nextendedKeyUsage={usage}\nkeyUsage=critical,digitalSignature,keyEncipherment\n")).unwrap();
                fixture.openssl(&[
                    "x509",
                    "-req",
                    "-in",
                    &format!("{name}.csr"),
                    "-CA",
                    "ca.pem",
                    "-CAkey",
                    "ca.key",
                    "-CAcreateserial",
                    "-days",
                    "1",
                    "-extfile",
                    "extensions",
                    "-out",
                    &format!("{name}.pem"),
                ]);
                fixture.openssl(&[
                    "x509",
                    "-in",
                    &format!("{name}.pem"),
                    "-outform",
                    "DER",
                    "-out",
                    &format!("{name}.der"),
                ]);
                fixture.openssl(&[
                    "pkcs8",
                    "-topk8",
                    "-nocrypt",
                    "-in",
                    &format!("{name}.key"),
                    "-outform",
                    "DER",
                    "-out",
                    &format!("{name}.pk8"),
                ]);
            }
            fixture
        }
    }

    #[tokio::test]
    async fn client_certificate_required_and_pinned() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let certificates = Certificates::new();
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            certificate: certificates.path("server.der"),
            private_key: certificates.path("server.pk8"),
            client_ca: certificates.path("ca.der"),
            client_fingerprints: vec![format!(
                "{:x}",
                Sha256::digest(std::fs::read(certificates.path("client.der")).unwrap())
            )],
        };
        for name in [None, Some("wrong"), Some("client")] {
            let acceptor = tls(&config).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                match acceptor.accept(stream).await {
                    Ok(mut stream) => {
                        stream.write_all(b"accepted").await.unwrap();
                        true
                    }
                    Err(_) => false,
                }
            });
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(CertificateDer::from(
                    std::fs::read(certificates.path("ca.der")).unwrap(),
                ))
                .unwrap();
            let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
            let client = if let Some(name) = name {
                builder
                    .with_client_auth_cert(
                        vec![CertificateDer::from(
                            std::fs::read(certificates.path(&format!("{name}.der"))).unwrap(),
                        )],
                        PrivateKeyDer::try_from(
                            std::fs::read(certificates.path(&format!("{name}.pk8"))).unwrap(),
                        )
                        .unwrap(),
                    )
                    .unwrap()
            } else {
                builder.with_no_client_auth()
            };
            let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
            if let Ok(mut stream) = connector
                .connect(
                    ServerName::try_from("localhost").unwrap(),
                    tokio::net::TcpStream::connect(address).await.unwrap(),
                )
                .await
            {
                let mut bytes = [0; 8];
                let _ = stream.read_exact(&mut bytes).await;
            }
            assert_eq!(server.await.unwrap(), name == Some("client"));
        }
    }
}

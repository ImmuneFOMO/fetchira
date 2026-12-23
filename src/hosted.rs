//! Hosted HTTP runtime. The same Fetchira service is exposed over MCP Streamable HTTP;
//! Embedded hosted assets are rebuilt with the server whenever the UI bundle changes.
//! authentication and quota middleware are layered here as the hosted control plane grows.
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::State,
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router as AxumRouter,
};
use base64::Engine;
use chrono::{DateTime, Utc};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rust_embed::RustEmbed;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::{auth, cli, config, mcp::Fetchira, router::Router, usage::Store};

mod export;
mod identity;
mod oauth;
pub(crate) mod research;
pub(crate) mod settings;
mod transport;

pub const PROTOCOL_VERSION: &str = "1";

#[derive(RustEmbed)]
#[folder = "webui/"]
#[exclude = "*.jsx"]
struct HostedAssets;

#[derive(Clone)]
struct HostedState {
    socket_root: Option<PathBuf>,
    scheduler: Option<Arc<crate::node::scheduler::Scheduler>>,
    activity: Arc<crate::node::scheduler::Activity>,
    worker: Option<crate::gateway::proxy::Worker>,
    subjects: Arc<crate::gateway::team::SubjectRegistry>,
    identity: Option<Arc<crate::gateway::identity::Identity>>,
    oauth: Option<Arc<oauth::OAuthState>>,
    settings: Arc<tokio::sync::Mutex<settings::Records>>,
    setup_token: Arc<tokio::sync::Mutex<Option<String>>>,
    login: Arc<PasswordLogin>,
    router: Arc<tokio::sync::RwLock<Arc<Router>>>,
    store: Store,
    active: Arc<tokio::sync::Semaphore>,
    tenant_active: Arc<std::sync::atomic::AtomicUsize>,
    key_active: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    public_url: Option<reqwest::Url>,
    updates: crate::hosted_update::UpdateState,
    last_warm: Arc<tokio::sync::Mutex<Option<Instant>>>,
    home: PathBuf,
    db_path: String,
}

pub(crate) struct PasswordLogin {
    permits: Arc<tokio::sync::Semaphore>,
    failures: tokio::sync::Mutex<u32>,
}

impl Default for PasswordLogin {
    fn default() -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(2)),
            failures: Default::default(),
        }
    }
}

impl PasswordLogin {
    #[cfg(test)]
    pub(crate) async fn failure_count(&self) -> u32 {
        *self.failures.lock().await
    }

    pub(crate) async fn verify(
        &self,
        password: String,
        hash: String,
    ) -> Result<bool, Box<Response>> {
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                "password verification busy; retry shortly",
            )
                .into_response();
            response
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("1"));
            response
        })?;
        let (valid, permit) = tokio::task::spawn_blocking(move || {
            (
                password.len() <= 1024 && auth::verify_password(&password, &hash),
                permit,
            )
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "password verification failed",
            )
                .into_response()
        })?;
        let delay = {
            let mut failures = self.failures.lock().await;
            if valid {
                *failures = 0;
                Duration::ZERO
            } else {
                *failures = failures.saturating_add(1);
                Duration::from_millis((25u64 << (*failures).min(6)).min(1000))
            }
        };
        tokio::time::sleep(delay).await;
        drop(permit);
        Ok(valid)
    }
}

/// Kept in the HTTP request extensions. RMCP moves those extensions into the JSON-RPC request,
/// so permits live until the tool handler finishes even when its SSE response is disconnected.
struct HostedRequestLease {
    store: Store,
    request_id: String,
    key_id: String,
    started: Instant,
    status: Option<tokio::sync::oneshot::Receiver<u16>>,
    _global: Option<tokio::sync::OwnedSemaphorePermit>,
    _key: Option<tokio::sync::OwnedSemaphorePermit>,
    _tenant: Option<TenantLease>,
    cancellation: CancellationToken,
    charged: Arc<std::sync::atomic::AtomicBool>,
    _subject: Option<crate::gateway::team::SubjectLease>,
    _activity: crate::node::scheduler::Lease,
}

struct TenantLease(Arc<std::sync::atomic::AtomicUsize>);

impl TenantLease {
    fn acquire(active: &Arc<std::sync::atomic::AtomicUsize>, limit: i64) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let mut count = active.load(Ordering::Acquire);
        while count < limit.max(0) as usize {
            match active.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(active.clone())),
                Err(current) => count = current,
            }
        }
        None
    }
}

impl Drop for TenantLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl Drop for HostedRequestLease {
    fn drop(&mut self) {
        let Some(status) = self.status.take() else {
            return;
        };
        let permit = self._global.take();
        let store = self.store.clone();
        let request_id = self.request_id.clone();
        let key_id = self.key_id.clone();
        let cancelled = self.cancellation.is_cancelled();
        let charged = self.charged.load(std::sync::atomic::Ordering::Acquire);
        let latency_ms = self.started.elapsed().as_millis() as i64;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _permit = permit;
                let status = status.await;
                if (cancelled || status.is_err()) && !charged {
                    let _ = store.cancel_request(&request_id, &key_id).await;
                } else {
                    let _ = store
                        .log_request(
                            &request_id,
                            &key_id,
                            if cancelled {
                                499
                            } else {
                                status.unwrap_or(500) as i64
                            },
                            latency_ms,
                        )
                        .await;
                }
            });
        }
    }
}

struct HostedResponse {
    stream: Option<axum::body::BodyDataStream>,
    cancellation: CancellationToken,
    cancel_stream: bool,
    deadline: Option<tokio::time::Instant>,
    _lease: Option<Arc<HostedRequestLease>>,
}

impl Drop for HostedResponse {
    fn drop(&mut self) {
        // Only an unfinished body is a disconnect; research jobs read this token after a normal reply.
        if let Some(mut stream) = self.stream.take() {
            self.cancellation.cancel();
            // Keep RMCP's receiver alive until its terminal send signals service termination.
            tokio::spawn(async move {
                use futures_util::StreamExt;
                while stream.next().await.is_some() {}
            });
        }
    }
}

pub async fn run(home: &std::path::Path, bind: &str) -> anyhow::Result<()> {
    let updates = crate::hosted_update::UpdateState::load(home)?;
    let result = run_inner(home, bind, updates.clone()).await;
    if let Err(error) = &result {
        if updates.rejecting_requests().await {
            let message = if config::hosted_worker() {
                "hosted worker failed".to_string()
            } else {
                error.to_string()
            };
            let _ = updates.set("startup_failed", Some(message)).await;
        }
    }
    result
}

async fn run_inner(
    home: &std::path::Path,
    bind: &str,
    updates: crate::hosted_update::UpdateState,
) -> anyhow::Result<()> {
    updates.validate_startup().await?;
    let public_url = config::public_url()?;
    let identity = if config::gateway_mode() {
        anyhow::ensure!(
            !config::hosted_worker(),
            "gateway cannot be a hosted worker"
        );
        Some(
            crate::gateway::identity::Identity::open(
                &home.join("identity.db"),
                public_url
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("gateway requires FETCHIRA_PUBLIC_URL"))?,
            )
            .await?,
        )
    } else {
        None
    };
    if let Some(identity) = &identity {
        crate::node::control::start(identity.clone(), home).await?;
    }
    let worker = config::hosted_worker()
        .then(crate::gateway::proxy::Worker::load)
        .transpose()?;
    if worker.is_some() {
        let work = std::env::var_os("FETCHIRA_WORK_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("export working directory unavailable"))?;
        export::cleanup(&work)?;
    }
    let socket_root = if identity.is_some() {
        let root = PathBuf::from(std::env::var("FETCHIRA_TENANT_SOCKET_ROOT")?);
        anyhow::ensure!(root.is_absolute(), "tenant socket root must be absolute");
        Some(root)
    } else {
        None
    };
    if let Some(identity) = &identity {
        *identity.socket_root.write().unwrap() = socket_root.clone();
    }
    let oauth = public_url
        .as_ref()
        .map(|url| Arc::new(oauth::OAuthState::new(url.origin().ascii_serialization())));
    crate::web::require_browser()?;
    let config_path = home.join("fetchira.toml");
    let cfg = if identity.is_some() || config::export_worker() {
        config::Config::default()
    } else {
        config::load_hosted(&config_path)?
    };
    let db_path = config::resolve_db(home, &cfg.db_path);
    crate::hosted_update::check_database(&db_path).await?;
    let store = Store::open(&db_path).await?;
    store.expire_worker_logs().await?;
    if !config::export_worker() {
        store.recover_research_jobs().await?;
    }
    let router = Arc::new(if identity.is_some() {
        Router::from_parts(vec![], store.clone())
    } else {
        Router::build(cfg, store.clone()).await?
    });

    updates.startup_complete().await?;
    let shared_router = Arc::new(tokio::sync::RwLock::new(router.clone()));
    let setup_token = if identity.is_none()
        && oauth.is_some()
        && admin_hash(home).is_none()
        && !config::hosted_worker()
    {
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        eprintln!("Fetchira one-time setup token: {token}");
        Some(auth::hash_key(&token))
    } else {
        None
    };
    let scheduler = socket_root
        .clone()
        .map(crate::node::scheduler::Scheduler::load)
        .transpose()?;
    let state = HostedState {
        scheduler,
        activity: Default::default(),
        socket_root,
        worker: worker.clone(),
        subjects: Default::default(),
        identity,
        settings: Default::default(),
        setup_token: Arc::new(tokio::sync::Mutex::new(setup_token)),
        login: Default::default(),
        oauth,
        router: shared_router.clone(),
        store: store.clone(),
        active: Arc::new(tokio::sync::Semaphore::new(64)),
        tenant_active: Default::default(),
        key_active: Default::default(),
        public_url,
        updates,
        last_warm: Default::default(),
        home: home.to_path_buf(),
        db_path,
    };

    if state.identity.is_none() && !config::export_worker() {
        let home = home.to_path_buf();
        let store = store.clone();
        spawn_background(&state, async move {
            cli::backfill_identities(&home, &store).await;
        });
        tokio::spawn(refresh_balances(state.clone()));
        tokio::spawn(retry_skipped(state.clone()));
    }

    if !config::export_worker() {
        let state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                if state.store.expire_worker_logs().await.is_err() {
                    std::eprintln!("hosted worker retention failed");
                }
                background_work(&state, async {
                    let _ = state.store.cleanup_research_jobs().await;
                    if let Some(identity) = &state.identity {
                        let _ = identity.cleanup().await;
                    }
                    if state.oauth.is_some() {
                        let _ = oauth::cleanup(&state.store).await;
                    }
                })
                .await;
            }
        });
    }

    let cancellation = CancellationToken::new();
    let mut http_config = mcp_http_config(cancellation.clone(), state.public_url.as_ref());
    if worker.is_some() {
        http_config.allowed_hosts.clear();
    }
    let mcp = StreamableHttpService::new(
        {
            let shared_router = shared_router.clone();
            move || Ok(Fetchira::new_shared(shared_router.clone()))
        },
        Arc::new(LocalSessionManager::default()),
        http_config,
    );
    let version = env!("CARGO_PKG_VERSION");
    let app = AxumRouter::new()
        .merge(oauth::routes(state.oauth.is_some() && worker.is_none()))
        .merge(crate::gateway::routes(state.identity.clone()))
        .merge(settings::routes())
        .merge(transport::identity_routes(state.identity.is_some()))
        .route("/", get(|| async {
            axum::response::Redirect::temporary("/admin")
        }))
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .route("/readyz", get(|State(st): State<HostedState>| async move { if st.updates.rejecting_requests().await { maintenance_response() } else { Json(json!({"ready": true})).into_response() } }))
        .route("/version", get(move || async move {
            Json(json!({"server_version": version, "protocol_version": PROTOCOL_VERSION, "schema_version": crate::usage::SCHEMA, "min_client_schema_version": 1, "max_client_schema_version": crate::usage::SCHEMA}))
        }))
        .route("/admin/login", axum::routing::post(admin_login))
        .route("/admin/setup", get(admin_setup_status).post(admin_setup))
        .route("/auth/check", get(auth_check))
        .route("/remote/check", get(remote_check))
        .route("/admin/keys", get(admin_keys).post(admin_create_key))
        .route("/admin/keys/{id}/revoke", axum::routing::post(admin_revoke_key))
        .route("/admin/usage", get(admin_usage))
        .route("/admin/debug", get(admin_debug))
        .route("/admin/debug/{id}", get(admin_debug_one))
        .route("/admin/state", get(admin_state))
        .route("/admin/usage/{id}/attempts", get(admin_attempts))
        .route("/admin/audit", get(admin_audit))
        .route("/admin/providers", get(admin_providers))
        .route("/admin/providers/key", axum::routing::post(admin_provider_key))
        .route(
            "/admin/providers/session",
            axum::routing::post(admin_provider_session),
        )
        .route("/admin/account/remove", axum::routing::post(admin_account_remove))
        .route("/admin/account/rename", axum::routing::post(admin_account_rename))
        .route("/admin/account/proxy", axum::routing::post(admin_account_proxy))
        .route("/admin/account/test", axum::routing::post(admin_account_test))
        .route("/admin/priority", axum::routing::post(admin_priority))
        .route("/admin/try", axum::routing::post(admin_try))
        .route(
            "/admin/login-challenges",
            axum::routing::post(admin_create_challenge),
        )
        .route(
            "/login-challenges/{id}",
            get(challenge_get).post(challenge_upload),
        )
        .route("/admin/login-challenges/{id}", get(admin_challenge_get))
        .route(
            "/admin/update",
            get(admin_update_status).post(admin_start_update),
        )
        .route("/usage", get(key_usage))
        .route_service("/mcp/directory/anthropic", mcp.clone())
        .route_service("/mcp/directory/openai", mcp.clone())
        .route_service("/mcp", mcp)
        .fallback(hosted_static)
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .with_state(state);
    if let Some(worker) = worker {
        return crate::gateway::proxy::serve(worker, app, cancellation).await;
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!(
        "fetchira hosted server listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { cancellation.cancelled().await })
        .await?;
    Ok(())
}

async fn background_work(st: &HostedState, work: impl std::future::Future<Output = ()>) {
    if st.updates.rejecting_requests().await {
        return;
    }
    let Ok(_permit) = st.active.clone().try_acquire_owned() else {
        return;
    };
    if st.updates.rejecting_requests().await {
        return;
    }
    let cancellation = st.updates.token().await;
    tokio::select! { _ = work => (), _ = cancellation.cancelled() => () }
}

fn spawn_background(
    st: &HostedState,
    work: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let st = st.clone();
    tokio::spawn(async move {
        background_work(&st, work).await;
    });
}

async fn refresh_balances(st: HostedState) {
    loop {
        background_work(&st, async {
            current_router(&st).await.refresh_balances().await;
        })
        .await;
        tokio::time::sleep(crate::router::BALANCE_REFRESH).await;
    }
}

async fn retry_skipped(st: HostedState) {
    loop {
        tokio::time::sleep(crate::mcp::RETRY_SKIPPED).await;
        let skipped = current_router(&st).await.skipped();
        if skipped == 0 {
            continue;
        }
        background_work(&st, async {
            let Ok(cfg) = config::load_hosted(&st.home.join("fetchira.toml")) else {
                return;
            };
            let next = Router::build(cfg, st.store.clone()).await;
            if next.is_ok_and(|r| r.skipped() < skipped) {
                rebuild_router(&st).await;
            }
        })
        .await;
    }
}

async fn current_router(st: &HostedState) -> Arc<Router> {
    st.router.read().await.clone()
}

async fn rebuild_router(st: &HostedState) {
    // Overlapping builds could put an older config back.
    static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _gate = GATE.lock().await;
    let Ok(cfg) = config::load_hosted(&st.home.join("fetchira.toml")) else {
        return;
    };
    if let Ok(router) = Router::build(cfg, st.store.clone()).await {
        let router = Arc::new(router);
        let mut current = st.router.write().await;
        router.carry_over(&current);
        *current = router.clone();
        drop(current);
        crate::mcp::router_swapped();
        spawn_background(st, async move {
            router.warm().await;
        });
    }
}

async fn warm_dashboard(st: &HostedState) {
    if let Ok(mut last) = st.last_warm.clone().try_lock_owned() {
        if last.is_none_or(|last| last.elapsed() >= Duration::from_secs(15)) {
            let router = current_router(st).await;
            spawn_background(st, async move {
                router.warm().await;
                *last = Some(Instant::now());
            });
        }
    }
}

async fn admin_state(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    warm_dashboard(&st).await;
    let router = current_router(&st).await;
    let views = match router.usage_snapshot_cached().await {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let cfg = config::load_hosted(&st.home.join("fetchira.toml")).ok();
    let mut logged = std::collections::HashSet::new();
    if let Some(cfg) = &cfg {
        for a in &cfg.accounts {
            if !a.provider.holds_session(a.api_key.is_some())
                || st
                    .store
                    .load_session(&a.label)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
            {
                logged.insert(a.label.clone());
            }
        }
    }
    let idents = st.store.all_identities().await.unwrap_or_default();
    let mains: Vec<_> = views.iter().filter(|v| !v.label.ends_with("#dr")).collect();
    let account_json = |v: &&crate::router::UsageView| {
        let kind = provider_kind(v.provider);
        let web = kind.is_some_and(|p| p.is_web());
        let ready = logged.contains(&v.label);
        let account = cfg
            .as_ref()
            .and_then(|c| c.accounts.iter().find(|a| a.label == v.label));
        let proxy = account.and_then(|a| a.proxy.as_deref()).unwrap_or("direct");
        let key = account.map_or(!web, |a| a.api_key.is_some());
        json!({
            "provider": v.provider, "label": v.label, "used": v.used, "quota": v.quota,
            "remaining": v.remaining, "resetWindow": window_or_period(v.window_secs, &v.period),
            "proxy": mask_proxy(proxy),
            "status": if v.exhausted { "exhausted" } else if web && !ready { "needs-login" } else { "healthy" },
            "key": key, "web": web, "loggedIn": ready, "balanceSession": kind.is_some_and(|p| p.balance_session(key)), "pending": v.pending, "unmetered": v.unmetered,
            "email": idents.get(v.label.as_str()),
            "limits": v.limits.as_ref().map(limits_json), "usd": v.usd
        })
    };
    let seen_labels: std::collections::HashSet<&str> =
        mains.iter().map(|v| v.label.as_str()).collect();
    let mut accounts: Vec<_> = mains.iter().map(account_json).collect();
    // Router buckets intentionally omit web accounts without cookies. Keep those configured
    // accounts visible so hosted users can reconnect them instead of seeing them disappear.
    if let Some(cfg) = &cfg {
        for account in &cfg.accounts {
            if account.provider.is_web() && !seen_labels.contains(account.label.as_str()) {
                accounts.push(json!({
                    "provider": account.provider.as_str(), "label": account.label,
                    "used": 0, "quota": 0, "remaining": 0, "resetWindow": "monthly",
                    "proxy": mask_proxy(account.proxy.as_deref().unwrap_or("direct")),
                    "status": "needs-login", "key": false, "web": true,
                    "loggedIn": false, "pending": false, "email": null, "limits": null, "usd": null
                }));
            }
        }
    }
    let mut groups = crate::ui::overview_groups(&mains, |label| logged.contains(label));
    if let Some(cfg) = &cfg {
        for account in &cfg.accounts {
            if !account.provider.is_web() || seen_labels.contains(account.label.as_str()) {
                continue;
            }
            let name = account.provider.as_str();
            let (gid, glabel) = crate::ui::group_of(name);
            let empty = json!({"name":name,"desc":crate::ui::desc_of(name),"used":0,"quota":0,"accounts":1,"resetWindow":null,"pending":false,"key":false,"webSession":true,"loggedIn":false,"limits":[],"catalog":[]});
            if let Some(group) = groups.iter_mut().find(|g| g["id"] == gid) {
                if let Some(providers) = group["providers"].as_array_mut() {
                    if let Some(existing) = providers.iter_mut().find(|p| p["name"] == name) {
                        existing["accounts"] =
                            json!(existing["accounts"].as_i64().unwrap_or(0) + 1);
                    } else {
                        providers.push(empty);
                    }
                }
            } else {
                groups.push(json!({"id":gid,"label":glabel,"providers":[empty]}));
            }
        }
    }
    let catalog: Vec<_> = crate::providers::ProviderKind::all().iter().map(|p| json!({"id":p.as_str(),"web":p.is_web(),"keyless":!p.is_web() && !p.needs_key(),"blurb":p.blurb(),"signup":p.signup(),"caps":[],"free":p.free_tier(),"group":crate::ui::group_of(p.as_str()).0})).collect();
    let routes = st.store.recent_routes(1000).await.unwrap_or_default();
    let log: Vec<_> = routes
        .iter()
        .rev()
        .take(50)
        .map(hosted_route_entry)
        .collect();
    let health: Vec<_> = accounts.iter().map(|a| {
        let label = a["label"].as_str().unwrap_or("");
        let last_success = routes.iter().rev().find(|r| r.label == label && r.status == 200).map(|r| hosted_ago(&r.ts)).unwrap_or_else(|| "—".into());
        let last_error = routes.iter().rev().find(|r| r.label == label && r.status >= 400).map(|r| format!("{} returned {}", r.provider, r.status));
        json!({"provider":a["label"],"state":a["status"],"lastSuccess":last_success,"lastError":last_error})
    }).collect();
    let today = Utc::now().date_naive();
    let mut usage_by_label: HashMap<String, [i64; 14]> = HashMap::new();
    for route in &routes {
        let Ok(ts) = DateTime::parse_from_rfc3339(&route.ts) else {
            continue;
        };
        let age = (today - ts.with_timezone(&Utc).date_naive()).num_days();
        if (0..14).contains(&age) {
            usage_by_label.entry(route.label.clone()).or_default()[13 - age as usize] += 1;
        }
    }
    let usage = usage_by_label
        .into_iter()
        .map(|(label, series)| {
            let provider = accounts
                .iter()
                .find(|a| a["label"].as_str() == Some(label.as_str()))
                .and_then(|a| a["provider"].as_str())
                .unwrap_or("router");
            json!({"provider":label,"color":hosted_group_color(provider),"series":series})
        })
        .collect::<Vec<_>>();
    let mut burn = accounts.iter().filter_map(|a| {
        let quota = a["quota"].as_i64().unwrap_or(0);
        (quota > 0 && a["unmetered"] != true).then(|| json!({"provider":a["provider"],"label":a["label"],"remaining":a["remaining"],"resetWindow":a["resetWindow"],"ratePerHour":0}))
    }).collect::<Vec<_>>();
    burn.sort_by_key(|a| a["remaining"].as_i64().unwrap_or(0));
    burn.truncate(5);
    let healthy = accounts.iter().filter(|a| a["status"] == "healthy").count();
    let priority = cli::PRIORITY_CAPS.iter().map(|cap| {
        let custom = cfg.as_ref().map(|c| c.priority.for_cap(*cap)).unwrap_or(&[]);
        let order = crate::providers::order_for(*cap, None, custom);
        let available = crate::providers::ProviderKind::all().iter().filter(|p| p.supports(*cap) && !order.contains(p)).map(|p| p.as_str()).collect::<Vec<_>>();
        json!({"capability":cap.as_str(),"order":order.iter().map(|p|p.as_str()).collect::<Vec<_>>(),"custom":!custom.is_empty(),"available":available})
    }).collect::<Vec<_>>();
    let capabilities = mains.iter().filter_map(|v| provider_kind(v.provider)).map(|p| { let x = crate::providers::extras(p); json!({"provider":p.as_str(),"niches":x.niches,"modes":x.modes.iter().map(|(m,d)|json!([m,d])).collect::<Vec<_>>()}) }).collect::<Vec<_>>();
    let total_remaining: i64 = mains
        .iter()
        .filter(|v| !v.unmetered)
        .map(|v| v.remaining)
        .sum();
    Json(json!({"accounts":accounts,"groups":groups,"catalog":catalog,"log":log,"stream":[],"health":health,"usage":usage,"burn":burn,"capabilities":capabilities,"priority":priority,"totalRemaining":total_remaining,"summary":{"accounts":accounts.len(),"healthy":healthy,"needsLogin":accounts.iter().filter(|a|a["status"]=="needs-login").count(),"exhausted":accounts.iter().filter(|a|a["status"]=="exhausted").count()}})).into_response()
}

fn provider_kind(name: &str) -> Option<crate::providers::ProviderKind> {
    crate::providers::ProviderKind::all()
        .iter()
        .copied()
        .find(|p| p.as_str() == name)
}
fn hosted_route_entry(r: &crate::usage::RouteRow) -> serde_json::Value {
    let mut entry = if let Some(from) = &r.fail_from {
        json!({"time":r.ts.get(11..19).unwrap_or(""),"capability":r.capability,"failover":{"from":from,"code":r.fail_code,"to":r.label},"status":r.status,"latencyMs":r.latency_ms})
    } else {
        json!({"time":r.ts.get(11..19).unwrap_or(""),"capability":r.capability,"provider":r.provider,"account":r.label.rsplit('-').next().and_then(|n| n.parse::<i64>().ok()).unwrap_or(1),"status":r.status,"latencyMs":r.latency_ms})
    };
    if !r.niche.is_empty() {
        entry["niche"] = json!(r.niche);
    }
    if let Some(id) = r.debug_id {
        entry["debugId"] = json!(id);
    }
    entry
}
fn hosted_ago(ts: &str) -> String {
    let Ok(then) = DateTime::parse_from_rfc3339(ts) else {
        return "—".into();
    };
    let secs = (Utc::now() - then.with_timezone(&Utc)).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}
fn hosted_group_color(provider: &str) -> &'static str {
    match crate::ui::group_of(provider).0 {
        "search" => "var(--lime-500)",
        "read" => "var(--cyan-500)",
        "browser" => "var(--amber-500)",
        _ => "#C792EA",
    }
}
fn limits_json(l: &crate::providers::LiveLimits) -> serde_json::Value {
    json!({
        "tier": l.tier,
        "features": l.features.iter().map(|f| json!({
            "feature": f.feature,
            "remaining": f.remaining,
            "total": f.total,
            "windowSecs": f.window_secs,
            "resetAfter": f.reset_after,
        })).collect::<Vec<_>>(),
        "models": l.models.iter().map(|m| json!({
            "id": m.id,
            "name": m.name,
            "levels": m.levels,
            "remaining": m.remaining,
            "total": m.total,
            "windowSecs": m.window_secs,
            "resetAfter": m.reset_after,
            "locked": m.locked,
        })).collect::<Vec<_>>(),
    })
}

fn reset_window(period: &str) -> &'static str {
    if period == "lifetime" {
        "lifetime"
    } else if period.len() == 10 {
        "daily"
    } else {
        "monthly"
    }
}

fn window_or_period(window_secs: Option<i64>, period: &str) -> String {
    match window_secs {
        Some(s) => window_label(s),
        None => reset_window(period).to_string(),
    }
}

fn window_label(secs: i64) -> String {
    if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn mask_proxy(proxy: &str) -> String {
    if proxy == "direct" || proxy == "pool" {
        return proxy.to_string();
    }
    let proxy = &crate::proxy::normalize(proxy);
    let after_scheme = proxy.split_once("://").map(|(_, r)| r).unwrap_or(proxy);
    let host_port = after_scheme.rsplit('@').next().unwrap_or(after_scheme);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };
    let octets: Vec<&str> = host.split('.').collect();
    let host = if octets.len() == 4 {
        format!("{}.{}.{}.x", octets[0], octets[1], octets[2])
    } else {
        host.to_string()
    };
    match port {
        Some(p) => format!("{host}:{p}"),
        None => host,
    }
}
#[cfg(test)]
fn provider_limit_rows(v: &crate::router::UsageView) -> Vec<serde_json::Value> {
    let web = provider_kind(v.provider).is_some_and(|p| p.is_web());
    let mut out = Vec::new();
    // Web account counters are a soft failover placeholder, not a live ceiling.
    if v.quota > 0 && !web {
        out.push(json!({"label":"router quota","used":v.used,"quota":v.quota,"window":v.period,"locked":false,"usd":v.usd}));
    }
    if let Some(ll) = &v.limits {
        for m in &ll.models {
            if let (Some(remaining), Some(total)) = (m.remaining, m.total) {
                out.push(json!({
                    "label": m.name,
                    "used": (total - remaining).max(0),
                    "quota": total,
                    "window": window_or_period(m.window_secs, &v.period),
                    "resetAt": m.reset_after,
                    "locked": m.locked || total == 0,
                }));
            }
        }
        out.extend(ll.features.iter().filter_map(|f| {
            f.total.map(|total| {
                json!({
                    "label": f.feature,
                    "used": (total - f.remaining).max(0),
                    "quota": total,
                    "resetAt": f.reset_after,
                    "locked": total == 0,
                })
            })
        }));
    }
    if out.is_empty() && !web {
        out.push(json!({"label":"quota","used":v.used,"quota":v.quota,"window":v.period,"locked":false,"usd":v.usd}));
    }
    out
}

async fn hosted_static(uri: axum::http::Uri) -> Response {
    let path = match uri.path() {
        "/admin" | "/admin/" => "hosted/index.html".to_string(),
        "/404" => "hosted/not-found.html".to_string(),
        p if p.starts_with("/admin/assets/") => p.trim_start_matches("/admin/assets/").to_string(),
        _ => return render_hosted_not_found(),
    };
    match HostedAssets::get(&path) {
        Some(file) => (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    match path.rsplit('.').next() {
                        Some("html") => "text/html; charset=utf-8",
                        Some("css") => "text/css; charset=utf-8",
                        Some("js") | Some("jsx") => "application/javascript; charset=utf-8",
                        Some("svg") => "image/svg+xml",
                        Some("png") => "image/png",
                        _ => "application/octet-stream",
                    },
                ),
                (axum::http::header::CACHE_CONTROL, "no-cache"),
            ],
            file.data.into_owned(),
        )
            .into_response(),
        None => render_hosted_not_found(),
    }
}

fn render_hosted_not_found() -> Response {
    match HostedAssets::get("hosted/not-found.html") {
        Some(file) => (
            StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            file.data.into_owned(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn admin_usage(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.recent_requests(None, 500).await {
        Ok(rows) => Json(json!({"ok":true,"rows":rows})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn hosted_debug_entry(r: &crate::usage::DebugRow) -> serde_json::Value {
    let body = r.response.as_deref().or(r.error.as_deref()).unwrap_or("");
    json!({"id":r.id,"time":r.ts.get(11..19).unwrap_or(""),"capability":r.capability,"provider":r.provider,"account":1,"status":r.status,"latencyMs":r.latency_ms,"ok":r.status == 200,"request":r.request,"preview":body.chars().take(180).collect::<String>().replace(['\n','\r']," ")})
}

async fn admin_debug(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    let after = q.get("after").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let rows = if after > 0 {
        st.store.debug_since(after, limit).await
    } else {
        st.store.recent_debug(limit).await
    };
    match rows {
        Ok(rows) => {
            let max_id = rows.iter().map(|r| r.id).max().unwrap_or(after);
            Json(json!({"rows":rows.iter().map(hosted_debug_entry).collect::<Vec<_>>(),"maxId":max_id})).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_debug_one(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.debug_get(id).await {
        Ok(Some(r)) => {
            let trace = r
                .http_trace
                .as_deref()
                .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok());
            Json(json!({"id":r.id,"ts":r.ts,"capability":r.capability,"provider":r.provider,"label":r.label,"status":r.status,"latencyMs":r.latency_ms,"request":r.request,"response":r.response,"error":r.error,"httpTrace":trace})).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "not found").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_attempts(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.attempts_for(&id).await {
        Ok(rows) => Json(json!({"ok":true,"requestId":id,"rows":rows})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_audit(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.recent_audit(500).await {
        Ok(rows) => Json(json!({"ok":true,"rows":rows})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_providers(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    let cfg = match config::load_hosted(&st.home.join("fetchira.toml")) {
        Ok(cfg) => cfg,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let identities = st.store.all_identities().await.unwrap_or_default();
    let mut rows = Vec::with_capacity(cfg.accounts.len());
    for account in cfg.accounts {
        let logged_in = st
            .store
            .load_session(&account.label)
            .await
            .ok()
            .flatten()
            .is_some()
            || account.api_key.is_some()
            || (!account.provider.is_web() && !account.provider.needs_key());
        rows.push(json!({"provider":account.provider.as_str(),"label":account.label,"identity":identities.get(&account.label),"loggedIn":logged_in,"ready":logged_in}));
    }
    Json(json!({"ok":true,"providers":rows})).into_response()
}

#[derive(serde::Deserialize)]
struct ProviderKeyRequest {
    provider: crate::providers::ProviderKind,
    label: Option<String>,
    key: Option<String>,
    proxy: Option<String>,
}

async fn admin_provider_key(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ProviderKeyRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    save_provider_key(&st, req, false).await
}

async fn save_provider_key(st: &HostedState, req: ProviderKeyRequest, replace: bool) -> Response {
    if req.provider.is_web() {
        return (
            StatusCode::BAD_REQUEST,
            "browser providers require a session login",
        )
            .into_response();
    }
    // Encrypted before add_account's save, so a literal key never lands on disk.
    let key = match req
        .key
        .filter(|k| !k.trim().is_empty())
        .map(config::protect_hosted_key)
        .transpose()
    {
        Ok(key) => key,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if replace {
        let lock = match cli::lock_config(&st.home) {
            Ok(lock) => lock,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
        let mut cfg = match config::load_hosted(&st.home.join("fetchira.toml")) {
            Ok(cfg) => cfg,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    "Provider configuration unavailable.",
                )
                    .into_response()
            }
        };
        if let Err(e) = cli::check_duplicate_key(
            &cfg,
            req.provider,
            key.as_deref(),
            req.label.as_deref().unwrap_or(""),
        ) {
            return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
        }
        if let Some(account) = cfg
            .accounts
            .iter_mut()
            .find(|account| req.label.as_deref() == Some(account.label.as_str()))
        {
            if account.provider != req.provider {
                return (StatusCode::BAD_REQUEST, "Provider does not match account.")
                    .into_response();
            }
            account.api_key = key;
            let label = account.label.clone();
            if config::save(&cfg, &st.home.join("fetchira.toml")).is_err() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Unable to save credentials.",
                )
                    .into_response();
            }
            drop(lock);
            if st.store.clear_credential_cooldowns(&label).await.is_err() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Unable to reset credentials.",
                )
                    .into_response();
            }
            rebuild_router(st).await;
            let _ = st
                .store
                .log_audit("admin", "provider.replace", req.label.as_deref(), None)
                .await;
            return Json(json!({"ok":true})).into_response();
        }
    }
    match cli::add_account(&st.home, req.provider, req.label.as_deref(), key, req.proxy) {
        Ok(label) => {
            if let Err(e) = config::load_hosted(&st.home.join("fetchira.toml")) {
                let _ = cli::remove_account(&st.home, &label).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
            }
            rebuild_router(st).await;
            let _ = st
                .store
                .log_audit("admin", "provider.add", Some(&label), None)
                .await;
            Json(json!({"ok": true, "label": label})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ProviderSessionRequest {
    provider: Option<crate::providers::ProviderKind>,
    label: String,
    session: String,
    proxy: Option<String>,
}

async fn admin_provider_session(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ProviderSessionRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    let cfg = config::load_hosted(&st.home.join("fetchira.toml"));
    let existing = cfg.as_ref().ok().and_then(|c| {
        c.accounts
            .iter()
            .find(|a| !req.label.trim().is_empty() && a.label == req.label)
    });
    let provider = req.provider.or_else(|| existing.map(|a| a.provider));
    let Some(provider) = provider else {
        return (StatusCode::BAD_REQUEST, "provider is required").into_response();
    };
    if !provider.holds_session(true) {
        return (
            StatusCode::BAD_REQUEST,
            "provider account must support browser sessions",
        )
            .into_response();
    }
    if !provider.is_web() && existing.is_none_or(|a| a.api_key.is_none()) {
        return (
            StatusCode::BAD_REQUEST,
            "add the account with its api key first",
        )
            .into_response();
    }
    if req.label.len() > 80 || req.session.len() > 1024 * 1024 {
        return (StatusCode::BAD_REQUEST, "invalid label or session size").into_response();
    }
    if !crate::web::has_login(provider, &crate::web::parse_session(&req.session)) {
        return (
            StatusCode::BAD_REQUEST,
            "session is missing this provider's login",
        )
            .into_response();
    }
    let label = if let Some(account) = existing {
        if account.provider != provider {
            return (StatusCode::BAD_REQUEST, "provider does not match account").into_response();
        }
        req.label.clone()
    } else {
        // Empty labels are allowed for new accounts; the CLI resolves the provider-based name.
        match cli::add_account(&st.home, provider, Some(&req.label), None, req.proxy) {
            Ok(label) => label,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };
    if label.is_empty() {
        return (StatusCode::BAD_REQUEST, "invalid label").into_response();
    }
    match st
        .store
        .save_session(&label, provider.as_str(), &req.session)
        .await
    {
        Ok(()) => {
            rebuild_router(&st).await;
            let store = st.store.clone();
            let raw = req.session.clone();
            let lab = label.clone();
            spawn_background(&st, async move {
                cli::record_identity(&store, provider, &lab, &raw, None).await;
            });
            let _ = st
                .store
                .log_audit("admin", "provider.session", Some(&label), None)
                .await;
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HostedLabelRequest {
    label: String,
}

async fn admin_account_remove(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedLabelRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    match cli::remove_account(&st.home, &req.label).await {
        Ok(()) => {
            rebuild_router(&st).await;
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HostedRenameRequest {
    label: String,
    new_label: String,
}

async fn admin_account_rename(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedRenameRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    match cli::rename_account(&st.home, &req.label, &req.new_label).await {
        Ok(()) => {
            rebuild_router(&st).await;
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HostedProxyRequest {
    label: String,
    proxy: String,
}

async fn admin_account_proxy(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedProxyRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    match cli::set_proxy(&st.home, &req.label, cli::parse_proxy_arg(&req.proxy)).await {
        Ok(()) => {
            rebuild_router(&st).await;
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn admin_account_test(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedLabelRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    let Some(kind) = config::load_hosted(&st.home.join("fetchira.toml"))
        .ok()
        .and_then(|c| {
            c.accounts
                .into_iter()
                .find(|a| a.label == req.label)
                .map(|a| a.provider)
        })
    else {
        return (StatusCode::BAD_REQUEST, "unknown account").into_response();
    };
    let (cap, input) = crate::ui::test_call(kind);
    let t0 = Instant::now();
    let router = current_router(&st).await;
    let result = crate::usage::HOSTED_REQUEST_ID
        .scope(
            "admin-ui".to_string(),
            router.call_account(cap, &input, kind, &req.label),
        )
        .await;
    match result {
        Ok(_) => {
            Json(json!({"ok":true,"latencyMs":t0.elapsed().as_millis() as i64})).into_response()
        }
        Err(e) => Json(
            json!({"ok":false,"latencyMs":t0.elapsed().as_millis() as i64,"error":e.to_string()}),
        )
        .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HostedPriorityRequest {
    capability: String,
    #[serde(default)]
    order: Vec<String>,
}

async fn admin_priority(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedPriorityRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    let Some(cap) = crate::providers::Capability::parse(&req.capability) else {
        return (StatusCode::BAD_REQUEST, "unknown capability").into_response();
    };
    let kinds = req
        .order
        .iter()
        .filter_map(|p| serde_json::from_value(serde_json::Value::String(p.clone())).ok())
        .collect();
    match cli::set_priority(&st.home, cap, kinds) {
        Ok(()) => {
            rebuild_router(&st).await;
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HostedTryRequest {
    q: String,
}

async fn admin_try(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<HostedTryRequest>,
) -> Response {
    if !require_admin_mut(&st, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            "admin login and CSRF token required",
        )
            .into_response();
    }
    let q = req.q.trim();
    if q.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty query").into_response();
    }
    let input = crate::providers::Input {
        query: Some(q.to_string()),
        ..Default::default()
    };
    let router = current_router(&st).await;
    let result = crate::usage::HOSTED_REQUEST_ID
        .scope(
            "admin-ui".to_string(),
            router.call(crate::providers::Capability::Search, &input, None),
        )
        .await;
    match result {
        Ok(reply) => Json(json!({"ok":true,"text":reply.text})).into_response(),
        Err(e) => Json(json!({"ok":false,"error":e.to_string()})).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ChallengeRequest {
    provider: Option<crate::providers::ProviderKind>,
    label: String,
}

async fn admin_create_challenge(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ChallengeRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage).await
    {
        return *response;
    }
    let cfg = match config::load_hosted(&st.home.join("fetchira.toml")) {
        Ok(cfg) => cfg,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let requested_label = req.label.trim();
    let existing = cfg
        .accounts
        .iter()
        .find(|account| !requested_label.is_empty() && account.label == requested_label);
    let provider = req
        .provider
        .or_else(|| existing.map(|account| account.provider));
    let Some(provider) = provider else {
        return (StatusCode::BAD_REQUEST, "provider is required").into_response();
    };
    if !provider.holds_session(true) {
        return (
            StatusCode::BAD_REQUEST,
            "provider account must support browser sessions",
        )
            .into_response();
    }
    if existing.is_some_and(|account| account.provider != provider) {
        return (StatusCode::BAD_REQUEST, "provider does not match account").into_response();
    }
    if !provider.is_web() && existing.is_none_or(|account| account.api_key.is_none()) {
        return (
            StatusCode::BAD_REQUEST,
            "add the account with its api key first",
        )
            .into_response();
    }
    let (label, created) = if let Some(account) = existing {
        (account.label.clone(), false)
    } else {
        match cli::add_account(
            &st.home,
            provider,
            (!requested_label.is_empty()).then_some(requested_label),
            None,
            None,
        ) {
            Ok(label) => (label, true),
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };
    if label.len() > 80 {
        if created {
            let _ = cli::remove_account(&st.home, &label).await;
        }
        return (StatusCode::BAD_REQUEST, "invalid label").into_response();
    }
    let mut raw = [0_u8; 24];
    OsRng.fill_bytes(&mut raw);
    let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let expires = (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
    match st
        .store
        .save_login_challenge(&id, provider.as_str(), &label, "*", &expires)
        .await
    {
        Ok(()) => Json(json!({"ok":true,"challenge":id,"label":label,"provider":provider.as_str(),"expiresAt":expires})).into_response(),
        Err(e) => {
            if created {
                let _ = cli::remove_account(&st.home, &label).await;
            }
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty()).then_some(token)
}

async fn challenge_key(st: &HostedState, headers: &axum::http::HeaderMap) -> Option<String> {
    if st.identity.is_some() {
        return None;
    }
    let token = bearer(headers)?;
    let key = st
        .store
        .find_api_key_by_hash(&auth::hash_key(token))
        .await
        .ok()??;
    (!key.revoked
        && key
            .expires_at
            .as_deref()
            .and_then(|v| v.parse::<chrono::DateTime<Utc>>().ok())
            .is_none_or(|expires| expires > Utc::now())
        && auth::has_scope(&key.scopes, auth::Scope::AccountsManage))
    .then_some(key.id)
}

async fn challenge_get(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let Some(key_id) = challenge_key(&st, &headers).await else {
        return (StatusCode::FORBIDDEN, "accounts:manage scope required").into_response();
    };
    challenge_response(&st, &id, &key_id).await
}

async fn admin_challenge_get(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.login_challenge_any(&id).await {
        Ok(Some((provider, label, expires, consumed))) => {
            if expires <= Utc::now().to_rfc3339() {
                return (StatusCode::GONE, "challenge expired").into_response();
            }
            Json(json!({"provider":provider,"label":label,"expires_at":expires,"expiresAt":expires,"status":if consumed {"complete"} else {"pending"},"consumed":consumed})).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "challenge not found").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn challenge_response(st: &HostedState, id: &str, key_id: &str) -> Response {
    match st.store.login_challenge(id, key_id).await {
        Ok(Some((provider, label, expires, consumed))) => {
            if expires <= Utc::now().to_rfc3339() {
                return (StatusCode::GONE, "challenge expired").into_response();
            }
            Json(json!({"provider":provider,"label":label,"expires_at":expires,"expiresAt":expires,"status":if consumed {"complete"} else {"pending"},"consumed":consumed})).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "challenge not found").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ChallengeUpload {
    session: String,
    identity: Option<String>,
    plan: Option<String>,
    limits: Option<serde_json::Value>,
}

async fn challenge_upload(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(req): Json<ChallengeUpload>,
) -> Response {
    let Some(key_id) = challenge_key(&st, &headers).await else {
        return (StatusCode::FORBIDDEN, "accounts:manage scope required").into_response();
    };
    if req.session.len() > 1024 * 1024 {
        return (StatusCode::PAYLOAD_TOO_LARGE, "session too large").into_response();
    }
    let Ok(Some((provider, label, expires, consumed))) =
        st.store.login_challenge(&id, &key_id).await
    else {
        return (StatusCode::NOT_FOUND, "challenge not found").into_response();
    };
    if consumed || expires <= Utc::now().to_rfc3339() {
        return (StatusCode::GONE, "challenge expired or already consumed").into_response();
    }
    let cfg = match config::load_hosted(&st.home.join("fetchira.toml")) {
        Ok(cfg) => cfg,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let account_matches = cfg.accounts.iter().any(|account| {
        account.label == label
            && account.provider.holds_session(account.api_key.is_some())
            && account.provider.as_str() == provider
    });
    if !account_matches {
        return (
            StatusCode::CONFLICT,
            "challenge account changed; create a new challenge",
        )
            .into_response();
    }
    if !provider_kind(&provider)
        .is_some_and(|kind| crate::web::has_login(kind, &crate::web::parse_session(&req.session)))
    {
        return (
            StatusCode::BAD_REQUEST,
            "session is missing this provider's login",
        )
            .into_response();
    }
    match st
        .store
        .consume_challenge_and_save_session(&id, &key_id, &provider, &label, &req.session)
        .await
    {
        Ok(true) => {
            rebuild_router(&st).await;
            if let Some(id) = req.identity.as_deref().filter(|s| !s.is_empty()) {
                let _ = st.store.set_identity(&label, id).await;
            }
            if let Some(plan) = req
                .plan
                .as_deref()
                .filter(|s| !s.is_empty() && *s != "free")
            {
                let _ = st.store.set_plan(&label, plan).await;
            }
            if let Some(limits) = req.limits.as_ref().filter(|v| !v.is_null()) {
                if let Ok(raw) = serde_json::to_string(limits) {
                    let _ = st.store.set_limits(&label, &raw).await;
                }
            }
            if req.identity.is_none() || req.plan.is_none() || req.limits.is_none() {
                if let Some(kind) = provider_kind(&provider) {
                    let store = st.store.clone();
                    let raw = req.session.clone();
                    let lab = label.clone();
                    spawn_background(&st, async move {
                        cli::record_identity(&store, kind, &lab, &raw, None).await;
                    });
                }
            }
            let _ = st
                .store
                .log_audit(&key_id, "provider.session", Some(&label), None)
                .await;
            Json(json!({"ok":true})).into_response()
        }
        Ok(false) => (StatusCode::CONFLICT, "challenge already consumed").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn key_usage(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if st.identity.is_some() {
        return match oauth::resolve_caller(&st, &headers, auth::Scope::UsageRead).await {
            Ok(key) => match st.store.recent_requests(Some(&key.id), 200).await {
                Ok(rows) => Json(json!({"ok":true,"keyId":key.id,"rows":rows})).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            },
            Err(response) => *response,
        };
    }
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    let Some(token) = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
    else {
        return (StatusCode::UNAUTHORIZED, "expected bearer token").into_response();
    };
    let Ok(Some(key)) = st.store.find_api_key_by_hash(&auth::hash_key(token)).await else {
        return (StatusCode::UNAUTHORIZED, "invalid API key").into_response();
    };
    if key.revoked
        || key
            .expires_at
            .as_deref()
            .and_then(|v| v.parse::<chrono::DateTime<Utc>>().ok())
            .is_some_and(|expires| expires <= Utc::now())
        || !auth::has_scope(&key.scopes, auth::Scope::UsageRead)
    {
        return (StatusCode::FORBIDDEN, "usage scope required").into_response();
    }
    match st.store.recent_requests(Some(&key.id), 200).await {
        Ok(rows) => Json(json!({"ok":true,"keyId":key.id,"rows":rows})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct LoginRequest {
    password: String,
    #[serde(default)]
    remember: bool,
}
#[derive(serde::Deserialize)]
struct CreateKeyRequest {
    id: String,
    name: String,
    #[serde(default = "default_scopes")]
    scopes: Vec<String>,
    #[serde(default = "default_rpm")]
    rpm: i64,
    #[serde(default)]
    daily_limit: i64,
    #[serde(default)]
    monthly_limit: i64,
    #[serde(default = "default_concurrency")]
    concurrency_limit: i64,
    expires_at: Option<String>,
}
fn default_scopes() -> Vec<String> {
    vec!["mcp".into(), "usage:read".into()]
}
fn default_rpm() -> i64 {
    60
}
fn default_concurrency() -> i64 {
    4
}
fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|p| p.trim().strip_prefix(&format!("{name}=")))
        .map(str::to_string)
}
fn admin_token(headers: &axum::http::HeaderMap) -> Option<String> {
    cookie_value(headers, "fetchira_admin")
}

fn nonempty_hash(raw: impl AsRef<str>) -> Option<String> {
    let trimmed = raw.as_ref().trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn env_admin_hash() -> Option<String> {
    if config::hosted_worker() {
        return None;
    }
    std::env::var("FETCHIRA_ADMIN_PASSWORD")
        .ok()
        .and_then(nonempty_hash)
        .or_else(|| {
            std::env::var("FETCHIRA_ADMIN_PASSWORD_FILE")
                .ok()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(nonempty_hash)
        })
}

fn stored_admin_hash(home: &Path) -> Option<String> {
    std::fs::read_to_string(home.join("admin-password"))
        .ok()
        .and_then(nonempty_hash)
}

fn admin_hash(home: &Path) -> Option<String> {
    if config::hosted_worker() {
        return None;
    }
    env_admin_hash().or_else(|| stored_admin_hash(home))
}

fn write_bootstrap_hash(home: &Path, hash: &str) -> std::io::Result<()> {
    let path = home.join("admin-password");
    // An empty file is an interrupted setup; one that can't be read may still hold a password.
    let taken = match std::fs::read_to_string(&path) {
        Ok(raw) => nonempty_hash(raw).is_some(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    if taken {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    config::write_atomic(&path, hash, true).map_err(std::io::Error::other)
}

async fn issue_admin_session(st: &HostedState, audit: &'static str, remember: bool) -> Response {
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    OsRng.fill_bytes(&mut raw);
    let csrf = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let hash =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
    let max_age = if remember { 30 * 24 * 3600 } else { 12 * 3600 };
    let expires = (Utc::now() + chrono::Duration::seconds(max_age)).to_rfc3339();
    let _ = st.store.save_admin_session(&hash, &expires).await;
    let mut out = Json(json!({"ok": true})).into_response();
    out.headers_mut().append(
        axum::http::header::SET_COOKIE,
        format!(
            "fetchira_admin={token}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={max_age}"
        )
        .parse()
        .unwrap(),
    );
    out.headers_mut().append(
        axum::http::header::SET_COOKIE,
        format!("fetchira_csrf={csrf}; Secure; SameSite=Lax; Path=/; Max-Age={max_age}")
            .parse()
            .unwrap(),
    );
    let _ = st.store.log_audit("admin", audit, None, None).await;
    out
}

async fn admin_setup_status(State(st): State<HostedState>) -> Response {
    Json(json!({"configured": admin_hash(&st.home).is_some()})).into_response()
}

async fn admin_setup(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    if st.identity.is_some() {
        return (StatusCode::UNAUTHORIZED, "invalid credentials").into_response();
    }
    if req.password.len() < 12 {
        return (
            StatusCode::BAD_REQUEST,
            "admin password must be at least 12 characters",
        )
            .into_response();
    }
    let mut token = st.setup_token.lock().await;
    if admin_hash(&st.home).is_some() {
        return (StatusCode::CONFLICT, "admin password already set").into_response();
    }
    if st.oauth.is_some() {
        let supplied = headers
            .get("x-fetchira-setup-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !token
            .as_ref()
            .is_some_and(|expected| auth::constant_time_eq(expected, &auth::hash_key(supplied)))
        {
            return (
                StatusCode::FORBIDDEN,
                "one-time setup token required; see the server startup log",
            )
                .into_response();
        }
    }
    let hash = match tokio::task::spawn_blocking(move || auth::hash_password(&req.password)).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "password hashing failed").into_response()
        }
    };
    match write_bootstrap_hash(&st.home, &hash) {
        Ok(()) => {
            *token = None;
            drop(token);
            issue_admin_session(&st, "setup", req.remember).await
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            (StatusCode::CONFLICT, "admin password already set").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_login(State(st): State<HostedState>, Json(req): Json<LoginRequest>) -> Response {
    if st.identity.is_some() {
        return (StatusCode::UNAUTHORIZED, "invalid credentials").into_response();
    }
    let Some(expected) = admin_hash(&st.home) else {
        return (StatusCode::UNAUTHORIZED, "invalid credentials").into_response();
    };
    match st.login.verify(req.password, expected).await {
        Ok(true) => {}
        Ok(false) => return (StatusCode::UNAUTHORIZED, "invalid credentials").into_response(),
        Err(response) => return *response,
    }
    issue_admin_session(&st, "login", req.remember).await
}
async fn require_admin(st: &HostedState, headers: &axum::http::HeaderMap) -> bool {
    if st.identity.is_some() {
        return false;
    }
    let Some(t) = admin_token(headers) else {
        return false;
    };
    let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(t.as_bytes()));
    st.store.valid_admin_session(&h).await.unwrap_or(false)
}
async fn require_admin_mut(st: &HostedState, headers: &axum::http::HeaderMap) -> bool {
    if st.identity.is_some() {
        return false;
    }
    if !require_admin(st, headers).await {
        return false;
    }
    let Some(expected) = cookie_value(headers, "fetchira_csrf") else {
        return false;
    };
    headers.get("x-csrf-token").and_then(|v| v.to_str().ok()) == Some(expected.as_str())
}

async fn require_admin_or_scope(
    st: &HostedState,
    headers: &axum::http::HeaderMap,
    scope: auth::Scope,
) -> Result<(), Box<Response>> {
    if require_admin_mut(st, headers).await {
        return Ok(());
    }
    if st.identity.is_some() {
        return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
    }
    if st.oauth.is_some() {
        return oauth::resolve_caller(st, headers, scope).await.map(|_| ());
    }
    let key = if let Some(token) = bearer(headers) {
        st.store
            .find_api_key_by_hash(&auth::hash_key(token))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    if key.is_some_and(|key| {
        !key.revoked
            && key
                .expires_at
                .as_deref()
                .and_then(|expiry| expiry.parse::<DateTime<Utc>>().ok())
                .is_none_or(|expiry| expiry > Utc::now())
            && auth::has_scope(&key.scopes, scope)
    }) {
        Ok(())
    } else {
        Err(Box::new(
            (
                StatusCode::UNAUTHORIZED,
                "admin login and CSRF token required",
            )
                .into_response(),
        ))
    }
}

async fn admin_keys(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if st.identity.is_some() {
        return identity::keys(&st, &headers).await;
    }
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    match st.store.list_api_keys().await {
        Ok(keys) => {
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                let checked = st.store.key_was_checked(&k.id).await.unwrap_or(false);
                let grant_expiry: Option<i64> =
                    sqlx::query_scalar("SELECT expires_at FROM oauth_grant WHERE id=?")
                        .bind(&k.id)
                        .fetch_optional(st.store.pool())
                        .await
                        .unwrap_or(None);
                let expires_at = k.expires_at.or_else(|| {
                    grant_expiry
                        .and_then(|expiry| DateTime::<Utc>::from_timestamp(expiry, 0))
                        .map(|expiry| expiry.to_rfc3339())
                });
                out.push(json!({"id":k.id,"name":k.name,"scopes":k.scopes,"revoked":k.revoked,"expiresAt":expires_at,"rpm":k.rpm,"dailyLimit":k.daily_limit,"monthlyLimit":k.monthly_limit,"concurrencyLimit":k.concurrency_limit,"lastUsedAt":k.last_used_at,"createdAt":k.created_at,"remoteChecked":checked}));
            }
            Json(json!({"ok":true,"keys":out})).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
async fn admin_create_key(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateKeyRequest>,
) -> Response {
    if st.identity.is_some() {
        return identity::create(&st, &headers, req).await;
    }
    if !require_admin_mut(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    };
    let allowed = ["mcp", "usage:read", "accounts:manage", "server:update"];
    if req.scopes.is_empty()
        || req.scopes.iter().any(|s| !allowed.contains(&s.as_str()))
        || req.rpm < 0
        || req.daily_limit < 0
        || req.monthly_limit < 0
        || req.concurrency_limit < 1
        || req.concurrency_limit > 64
        || req
            .expires_at
            .as_deref()
            .is_some_and(|v| v.parse::<chrono::DateTime<Utc>>().is_err())
    {
        return (StatusCode::BAD_REQUEST, "invalid scopes, limits, or expiry").into_response();
    }
    let scopes = req.scopes.iter().filter_map(|scope| match scope.as_str() {
        "mcp" => Some(auth::Scope::Mcp),
        "usage:read" => Some(auth::Scope::UsageRead),
        "accounts:manage" => Some(auth::Scope::AccountsManage),
        "server:update" => Some(auth::Scope::ServerUpdate),
        _ => None,
    });
    match auth::generate_key(req.id, scopes) {
        Ok(key) => match st
            .store
            .save_api_key_with_limits(
                &key,
                &req.name,
                req.rpm,
                req.daily_limit,
                req.monthly_limit,
                req.concurrency_limit,
                req.expires_at.as_deref(),
            )
            .await
        {
            Ok(()) => {
                let _ = st
                    .store
                    .log_audit("admin", "api_key.create", Some(&key.id), None)
                    .await;
                Json(json!({"ok":true,"key":key.plaintext,"id":key.id})).into_response()
            }
            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        },
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}
async fn admin_revoke_key(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if st.identity.is_some() {
        return identity::revoke(&st, &headers, &id).await;
    }
    if !require_admin_mut(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    };
    let ok = st.store.revoke_api_key(&id).await.unwrap_or(false);
    if ok {
        let _ = st
            .store
            .log_audit("admin", "api_key.revoke", Some(&id), None)
            .await;
    }
    Json(json!({"ok":ok})).into_response()
}

#[derive(serde::Deserialize)]
struct UpdateRequest {
    #[serde(default)]
    when_idle: bool,
    mode: Option<String>,
}

async fn admin_update_status(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !require_admin(&st, &headers).await {
        return (StatusCode::UNAUTHORIZED, "admin login required").into_response();
    }
    Json(json!({"ok":true,"job":st.updates.get().await})).into_response()
}

async fn admin_start_update(
    State(st): State<HostedState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<UpdateRequest>,
) -> Response {
    if let Err(response) = require_admin_or_scope(&st, &headers, auth::Scope::ServerUpdate).await {
        return *response;
    }
    if st.updates.get().await.status == "disabled" {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Self-update disabled; replace the container image to update"})),
        )
            .into_response();
    }
    if req
        .mode
        .as_deref()
        .is_some_and(|mode| !matches!(mode, "idle" | "now" | "force"))
    {
        return (StatusCode::BAD_REQUEST, "mode must be idle, now, or force").into_response();
    }
    let force = req.mode.as_deref() == Some("force");
    if !st
        .updates
        .start(if force { "force" } else { "drain" })
        .await
        .unwrap_or(false)
    {
        return (StatusCode::CONFLICT, "update already running").into_response();
    }
    let when_idle = req.when_idle || req.mode.as_deref() == Some("idle");
    let _ = st
        .store
        .log_audit(
            "admin",
            "server.update",
            None,
            Some(if force {
                "force"
            } else if when_idle {
                "when_idle"
            } else {
                "now"
            }),
        )
        .await;
    let state = st.clone();
    tokio::spawn(async move {
        let result = crate::hosted_update::perform(
            &state.home,
            &state.db_path,
            state.active.clone(),
            &state.updates,
            &state.store,
            force,
        )
        .await;
        if let Err(error) = result {
            if matches!(
                state.updates.get().await.status.as_str(),
                "queued" | "draining" | "forcing"
            ) {
                let _ = state.updates.set("failed", Some(error.to_string())).await;
            }
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({"ok":true,"status":"queued"})),
    )
        .into_response()
}

async fn auth_check(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if st.identity.is_some() {
        return match oauth::resolve_caller(&st, &headers, auth::Scope::Mcp).await {
            Ok(key) => Json(json!({"ok":true,"keyId":key.id,"scopes":key.scopes})).into_response(),
            Err(response) => *response,
        };
    }
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
    else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    let Ok(Some(key)) = st.store.find_api_key_by_hash(&auth::hash_key(value)).await else {
        return (StatusCode::UNAUTHORIZED, "invalid API key").into_response();
    };
    if key.revoked
        || key
            .expires_at
            .as_deref()
            .and_then(|v| v.parse::<chrono::DateTime<Utc>>().ok())
            .is_some_and(|v| v <= Utc::now())
        || !auth::has_scope(&key.scopes, auth::Scope::Mcp)
    {
        return (
            StatusCode::FORBIDDEN,
            "API key is revoked, expired, or lacks mcp scope",
        )
            .into_response();
    }
    Json(json!({"ok":true,"keyId":key.id,"scopes":key.scopes})).into_response()
}

async fn remote_check(State(st): State<HostedState>, headers: axum::http::HeaderMap) -> Response {
    if st.identity.is_some() {
        return match oauth::resolve_caller(&st, &headers, auth::Scope::Mcp).await {
            Ok(key) => Json(json!({"ok":true,"keyId":key.id})).into_response(),
            Err(response) => *response,
        };
    }
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
    else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    let Ok(Some(key)) = st.store.find_api_key_by_hash(&auth::hash_key(value)).await else {
        return (StatusCode::UNAUTHORIZED, "invalid API key").into_response();
    };
    if key.revoked
        || key
            .expires_at
            .as_deref()
            .and_then(|v| v.parse::<DateTime<Utc>>().ok())
            .is_some_and(|v| v <= Utc::now())
        || !auth::has_scope(&key.scopes, auth::Scope::Mcp)
    {
        return (
            StatusCode::FORBIDDEN,
            "API key is revoked, expired, or lacks mcp scope",
        )
            .into_response();
    }
    let now = Utc::now().to_rfc3339();
    let _ = st.store.touch_api_key(&key.id).await;
    let _ = st
        .store
        .log_audit(&key.id, "remote.check", None, None)
        .await;
    Json(json!({"ok":true,"keyId":key.id,"checkedAt":now,"serverVersion":env!("CARGO_PKG_VERSION"),"protocolVersion":PROTOCOL_VERSION,"schemaVersion":crate::usage::SCHEMA})).into_response()
}

pub async fn create_key(
    home: &std::path::Path,
    id: String,
    name: String,
    accounts_manage: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(!config::hosted_worker(), "key issuance unavailable");
    let cfg = cli::load_or_builtin(home)?;
    let store = Store::open(&config::resolve_db(home, &cfg.db_path)).await?;
    let mut scopes = vec![auth::Scope::Mcp, auth::Scope::UsageRead];
    if accounts_manage {
        scopes.push(auth::Scope::AccountsManage);
    }
    let key = auth::generate_key(id, scopes)?;
    store.save_api_key(&key, &name).await?;
    println!("{}", key.plaintext);
    eprintln!("Save this key now; it cannot be shown again.");
    Ok(())
}

fn maintenance_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", "5")],
        crate::hosted_update::UPDATE_MESSAGE,
    )
        .into_response()
}

fn mcp_http_config(
    cancellation: CancellationToken,
    public_url: Option<&reqwest::Url>,
) -> StreamableHttpServerConfig {
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = cancellation;
    config.stateful_mode = false;
    if let Some(url) = public_url {
        config
            .allowed_hosts
            .push(url.host_str().unwrap_or_default().into());
    } else {
        config.allowed_hosts.clear();
    }
    config
}

fn origin_allowed(origin: &str, public_url: Option<&reqwest::Url>) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    match public_url {
        Some(public) => url.origin() == public.origin(),
        None => url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }),
    }
}

#[derive(Clone)]
struct WorkerRequestId(String);

struct WorkerAudit {
    started: Instant,
    request_id: String,
    action: &'static str,
    status: u16,
    request_bytes: Arc<std::sync::atomic::AtomicU64>,
    response_bytes: u64,
    completion: &'static str,
}

impl Drop for WorkerAudit {
    fn drop(&mut self) {
        std::eprintln!(
            "{}",
            json!({
                "timestamp": Utc::now().to_rfc3339(), "request_id": self.request_id,
                "action": self.action, "status": self.status, "latency_ms": self.started.elapsed().as_millis(),
                "request_bytes": self.request_bytes.load(std::sync::atomic::Ordering::Relaxed),
                "response_bytes": self.response_bytes, "completion": self.completion,
                "capability": "unknown", "provider": "unknown"
            })
        );
    }
}

async fn authenticate(
    state: State<HostedState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let lease = (state.worker.is_some()
        && !matches!(
            req.uri().path(),
            "/internal/status" | "/healthz" | "/readyz" | "/internal/revoke-subject"
        ))
    .then(|| state.activity.enter());
    let response = authenticate_tracked(state, req, next).await;
    match lease {
        Some(lease) => crate::node::scheduler::hold(response, lease),
        None => response,
    }
}

async fn authenticate_tracked(
    state: State<HostedState>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if !config::hosted_worker() {
        return authenticate_inner(state, req, next).await;
    }
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    let started = Instant::now();
    let request_id = state
        .0
        .worker
        .as_ref()
        .and_then(|worker| crate::gateway::proxy::decode(req.headers(), &worker.tenant))
        .map(|context| context.request_id)
        .unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
    req.extensions_mut()
        .insert(WorkerRequestId(request_id.clone()));
    let action = match req.uri().path() {
        path if path == "/mcp" || path.starts_with("/mcp/") => "mcp",
        "/healthz" | "/readyz" | "/version" => "health",
        path if path.starts_with("/admin/") => "admin",
        path if path.starts_with("/oauth/") => "oauth",
        path if path.starts_with("/settings") => "settings",
        _ => "other",
    };
    let request_bytes = Arc::new(AtomicU64::new(0));
    let counter = request_bytes.clone();
    let (parts, body) = req.into_parts();
    let body = axum::body::Body::from_stream(body.into_data_stream().map(move |chunk| {
        if let Ok(bytes) = &chunk {
            counter.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        chunk
    }));
    let mut audit = WorkerAudit {
        started,
        request_id,
        action,
        status: 499,
        request_bytes,
        response_bytes: 0,
        completion: "disconnect",
    };
    let response = authenticate_inner(state, Request::from_parts(parts, body), next).await;
    audit.status = response.status().as_u16();
    worker_audit_response(response, audit)
}

fn worker_audit_response(response: Response, audit: WorkerAudit) -> Response {
    let (parts, body) = response.into_parts();
    use futures_util::StreamExt;
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), audit),
        |(mut stream, mut audit)| async move {
            match stream.next().await {
                Some(chunk) => {
                    match &chunk {
                        Ok(bytes) => audit.response_bytes += bytes.len() as u64,
                        Err(_) => audit.completion = "error",
                    }
                    Some((chunk, (stream, audit)))
                }
                None => {
                    if audit.completion != "error" {
                        audit.completion = "eof";
                    }
                    drop(audit);
                    None
                }
            }
        },
    );
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

fn export_worker_route(method: &axum::http::Method, path: &str) -> bool {
    matches!(
        (method, path),
        (
            &axum::http::Method::POST,
            "/settings/export" | "/internal/revoke-subject"
        ) | (
            &axum::http::Method::GET,
            "/healthz" | "/readyz" | "/internal/status"
        )
    )
}

async fn authenticate_inner(
    State(state): State<HostedState>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if config::export_worker() && !export_worker_route(req.method(), req.uri().path()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if state.socket_root.is_some() {
        if !transport::public(req.uri().path()) {
            return transport::gateway(&state, req).await;
        }
        return next.run(req).await;
    }
    if let Some(worker) = &state.worker {
        if let Err(response) = transport::worker(&mut req, worker) {
            return response.into_response();
        }
    }
    if state.worker.is_some() && req.uri().path() == crate::gateway::proxy::STATUS_PATH {
        return Json(state.activity.status()).into_response();
    }
    if state.worker.is_some() && req.uri().path() == crate::gateway::proxy::REVOKE_PATH {
        let context = req
            .extensions()
            .get::<crate::gateway::proxy::Context>()
            .unwrap();
        state
            .subjects
            .cancel_before(&context.subject, context.generation);
        return match tokio::time::timeout(
            Duration::from_secs(9),
            state.subjects.wait(&context.subject),
        )
        .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    let path = req.uri().path();
    if config::hosted_worker()
        && (matches!(path, "/admin/setup" | "/admin/update" | "/admin/debug")
            || path.starts_with("/admin/debug/")
            || (path == "/admin/keys" && req.method() == axum::http::Method::POST))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let profile = crate::mcp::Profile::from_path(path);
    if path.starts_with("/mcp") && profile.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(profile) = profile {
        req.extensions_mut().insert(profile);
    }
    let path = req.uri().path();
    if path.starts_with("/mcp")
        && req.headers().get_all("origin").iter().any(|origin| {
            !origin
                .to_str()
                .is_ok_and(|origin| origin_allowed(origin, state.public_url.as_ref()))
        })
    {
        return (StatusCode::FORBIDDEN, "Origin is not allowed").into_response();
    }
    let health = matches!(path, "/healthz" | "/readyz" | "/version" | "/admin/update");
    let api = path.starts_with("/mcp")
        || path.starts_with("/admin/")
        || path.starts_with("/login-challenges/")
        || path.starts_with("/settings")
        || path.starts_with("/oauth/")
        || path == "/usage"
        || path == "/auth/check"
        || path == "/remote/check";
    let mut tenant_permit = None;
    if !path.starts_with("/mcp") {
        if let Some(context) = req.extensions().get::<crate::gateway::proxy::Context>() {
            tenant_permit = match TenantLease::acquire(
                &state.tenant_active,
                context.tenant_concurrency_limit,
            ) {
                Some(permit) => Some(permit),
                None => return rate_limited("Tenant concurrency limit exceeded", 1, None),
            };
        }
    }
    // The same permit covers administrative mutations and reads that refresh cached state.
    // Acquire synchronously, then recheck the gate: no request slips behind the drain barrier.
    if api && !health && !path.starts_with("/mcp") {
        if state.updates.rejecting_requests().await {
            return maintenance_response();
        }
        let Ok(_permit) = state.active.clone().try_acquire_owned() else {
            return maintenance_response();
        };
        if state.updates.rejecting_requests().await {
            return maintenance_response();
        }
        let token = state.updates.token().await;
        let deadline = req
            .extensions()
            .get::<crate::gateway::proxy::Context>()
            .map(|context| {
                tokio::time::Instant::now()
                    + Duration::from_secs((context.expires - Utc::now().timestamp()).max(0) as u64)
            });
        let response = tokio::select! {
            biased;
            _ = token.cancelled() => return maintenance_response(),
            _ = context_expired(deadline) => return StatusCode::UNAUTHORIZED.into_response(),
            response = next.run(req) => response,
        };
        if deadline.is_none() {
            return response;
        }
        let (parts, body) = response.into_parts();
        let stream = futures_util::stream::unfold(
            (body.into_data_stream(), tenant_permit),
            move |(mut stream, permit)| async move {
                use futures_util::StreamExt;
                tokio::select! {
                    biased;
                    _ = context_expired(deadline) => None,
                    chunk = stream.next() => chunk.map(|chunk| (chunk, (stream, permit))),
                }
            },
        );
        return Response::from_parts(parts, axum::body::Body::from_stream(stream));
    }
    if !path.starts_with("/mcp") {
        return next.run(req).await;
    }
    if state.updates.rejecting_requests().await {
        return maintenance_response();
    }
    let profile = *req.extensions().get::<crate::mcp::Profile>().unwrap();
    let key = if let Some(context) = req.extensions().get::<crate::gateway::proxy::Context>() {
        transport::key(context)
    } else {
        match oauth::resolve_caller_for_resource(
            &state,
            req.headers(),
            auth::Scope::Mcp,
            profile.path(),
        )
        .await
        {
            Ok(key) => key,
            Err(response) => return *response,
        }
    };
    if let Some(context) = req.extensions().get::<crate::gateway::proxy::Context>() {
        tenant_permit =
            TenantLease::acquire(&state.tenant_active, context.tenant_concurrency_limit);
        if tenant_permit.is_none() {
            if req.method() != http::Method::POST {
                return rate_limited("Tenant concurrency limit exceeded", 1, None);
            }
            let (parts, body) = req.into_parts();
            let bytes = match tokio::time::timeout(
                Duration::from_secs(1),
                axum::body::to_bytes(body, 64 * 1024),
            )
            .await
            {
                Ok(Ok(bytes)) => bytes,
                _ => return rate_limited("Tenant concurrency limit exceeded", 1, None),
            };
            let poll = owned_research_poll(&state, &bytes, &key.id, profile).await;
            req = Request::from_parts(parts, axum::body::Body::from(bytes));
            if !poll {
                if let Some(response) = forward_cancellation(req, next).await {
                    return response;
                }
                return rate_limited("Tenant concurrency limit exceeded", 1, None);
            }
        }
    }
    let global_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(1),
        state.active.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            if let Some(response) = forward_cancellation(req, next).await {
                return response;
            }
            return rate_limited("server concurrency limit exceeded", 1, None);
        }
    };
    if state.updates.rejecting_requests().await {
        return maintenance_response();
    }
    let request_id = req
        .extensions()
        .get::<WorkerRequestId>()
        .map(|id| id.0.clone())
        .unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
    req.headers_mut().insert(
        "x-fetchira-request-id",
        axum::http::HeaderValue::from_str(&request_id).unwrap(),
    );
    let deadline = req
        .extensions()
        .get::<crate::gateway::proxy::Context>()
        .map(|context| {
            tokio::time::Instant::now()
                + Duration::from_secs((context.expires - Utc::now().timestamp()).max(0) as u64)
        });
    let cancellation = state.updates.token().await.child_token();
    let charged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (status_tx, status_rx) = tokio::sync::oneshot::channel();
    let mut lease = HostedRequestLease {
        store: state.store.clone(),
        request_id: request_id.clone(),
        key_id: key.id.clone(),
        started: Instant::now(),
        status: Some(status_rx),
        _global: Some(global_permit),
        _key: None,
        _tenant: tenant_permit,
        cancellation: cancellation.clone(),
        charged: charged.clone(),
        _subject: None,
        _activity: state.activity.enter(),
    };
    let guard = cancellation.clone().drop_guard();
    if let Some(identity) = &state.identity {
        match identity.admit(&key.id, cancellation.clone()).await {
            Ok(subject) => lease._subject = Some(subject),
            Err(_) => return rate_limited("member quota exceeded or membership revoked", 60, None),
        }
    }
    if state.worker.is_some() {
        let context = req
            .extensions()
            .get::<crate::gateway::proxy::Context>()
            .unwrap();
        match state
            .subjects
            .register_at(&context.subject, context.generation, cancellation.clone())
        {
            Ok(subject) => lease._subject = Some(subject),
            Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
        }
    }
    let quota = match state
        .store
        .reserve_request(
            &request_id,
            &key.id,
            key.rpm,
            key.daily_limit,
            key.monthly_limit,
        )
        .await
    {
        Ok(Some(q)) => q,
        Ok(None) => {
            if let Some(response) = forward_cancellation(req, next).await {
                return response;
            }
            return rate_limited("quota exceeded", 60, None);
        }
        Err(_) => {
            if let Some(response) = forward_cancellation(req, next).await {
                return response;
            }
            return (StatusCode::SERVICE_UNAVAILABLE, "quota store unavailable").into_response();
        }
    };
    req.extensions_mut().insert(cancellation.clone());
    req.extensions_mut().insert(charged);
    let worker_owner = req
        .extensions()
        .get::<crate::gateway::proxy::Context>()
        .is_none_or(|ctx| ctx.role == "owner");
    req.extensions_mut().insert(settings::Context::new(
        state.clone(),
        auth::has_scope(&key.scopes, auth::Scope::AccountsManage)
            && if let Some(identity) = &state.identity {
                identity.grant(&key.id, None, true).await.is_ok()
            } else {
                worker_owner
            },
    ));
    let key_sem = {
        let mut active = state.key_active.lock().await;
        active
            .entry(key.id.clone())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Semaphore::new(
                    key.concurrency_limit.max(1) as usize
                ))
            })
            .clone()
    };
    let key_permit = match key_sem.try_acquire_owned() {
        Ok(p) => Some(p),
        Err(_) => {
            let (parts, body) = req.into_parts();
            let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
                Ok(bytes) => bytes,
                Err(_) => {
                    let _ = state.store.cancel_request(&request_id, &key.id).await;
                    return rate_limited("API key concurrency limit exceeded", 1, Some(quota));
                }
            };
            let poll = owned_research_poll(&state, &bytes, &key.id, profile).await;
            req = Request::from_parts(parts, axum::body::Body::from(bytes));
            if !poll {
                let _ = state.store.cancel_request(&request_id, &key.id).await;
                if let Some(response) = forward_cancellation(req, next).await {
                    return response;
                }
                return rate_limited("API key concurrency limit exceeded", 1, Some(quota));
            }
            None
        }
    };
    let _ = state.store.touch_api_key(&key.id).await;
    lease._key = key_permit;
    let lease = Arc::new(lease);
    req.extensions_mut().insert(research::Context {
        deadline,
        lease: lease.clone(),
        cancellation: if state.identity.is_some() || state.worker.is_some() {
            cancellation.clone()
        } else {
            state.updates.token().await
        },
    });
    req.extensions_mut().insert(lease.clone());
    let response = crate::usage::HOSTED_REQUEST_ID
        .scope(request_id.clone(), async {
            if state.identity.is_some() || state.worker.is_some() {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => StatusCode::UNAUTHORIZED.into_response(),
                    _ = context_expired(deadline) => {
                        cancellation.cancel();
                        StatusCode::UNAUTHORIZED.into_response()
                    },
                    response = next.run(req) => response,
                }
            } else {
                next.run(req).await
            }
        })
        .await;
    let _ = status_tx.send(response.status().as_u16());
    let (parts, body) = response.into_parts();
    let stream = futures_util::stream::unfold(
        HostedResponse {
            stream: Some(body.into_data_stream()),
            cancellation: guard.disarm(),
            cancel_stream: state.identity.is_some() || state.worker.is_some(),
            deadline,
            _lease: (state.identity.is_some() || state.worker.is_some()).then_some(lease),
        },
        |mut response| async move {
            use futures_util::StreamExt;
            let chunk = if response.cancel_stream {
                tokio::select! {
                    biased;
                    _ = response.cancellation.cancelled() => None,
                    _ = context_expired(response.deadline) => { response.cancellation.cancel(); None },
                    chunk = response.stream.as_mut()?.next() => chunk,
                }
            } else {
                response.stream.as_mut()?.next().await
            };
            match chunk {
                Some(chunk) => Some((chunk, response)),
                None => {
                    response.stream.take();
                    None
                }
            }
        },
    );
    let body = if state.identity.is_some() || state.worker.is_some() {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let emission = cancellation.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            tokio::pin!(stream);
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => break,
                    _ = context_expired(deadline) => { cancellation.cancel(); break; },
                    _ = sender.closed() => break,
                    chunk = stream.next() => match chunk {
                        Some(chunk) => tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => break,
                            _ = context_expired(deadline) => { cancellation.cancel(); break; },
                            _ = sender.closed() => break,
                            sent = sender.send(chunk) => if sent.is_err() { break; },
                        },
                        None => break,
                    }
                }
            }
        });
        let stream = futures_util::stream::unfold(
            (receiver, emission),
            |(mut receiver, emission)| async move {
                tokio::select! {
                    biased;
                    _ = emission.cancelled() => None,
                    chunk = receiver.recv() => chunk.map(|chunk| (chunk, (receiver, emission))),
                }
            },
        );
        axum::body::Body::from_stream(stream)
    } else {
        axum::body::Body::from_stream(stream)
    };
    with_rate_limit_headers(Response::from_parts(parts, body), quota)
}

async fn owned_research_poll(
    state: &HostedState,
    bytes: &[u8],
    key: &str,
    profile: crate::mcp::Profile,
) -> bool {
    let Ok(call) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    if call["method"] != "tools/call" || call["params"]["name"] != "deep_research" {
        return false;
    }
    let Some(id) = call["params"]["arguments"]["session"]
        .as_str()
        .and_then(|s| s.strip_prefix("research:"))
    else {
        return false;
    };
    state
        .store
        .research_job(id, key, profile.path())
        .await
        .is_ok_and(|job| job.is_some())
}

async fn context_expired(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Cancellation must be able to reach RMCP even when the request it targets owns the last permit.
/// We only inspect the body on the already-rejected path, so normal calls are never buffered here.
async fn forward_cancellation(req: Request<axum::body::Body>, next: Next) -> Option<Response> {
    if req.method() != axum::http::Method::POST {
        return None;
    }
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.ok()?;
    let cancellation = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("method")
        .and_then(serde_json::Value::as_str)
        == Some("notifications/cancelled");
    if cancellation {
        Some(
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                .await,
        )
    } else {
        None
    }
}

fn rate_limited(
    message: &'static str,
    retry: u64,
    quota: Option<crate::usage::QuotaReservation>,
) -> Response {
    let mut response = (StatusCode::TOO_MANY_REQUESTS, message).into_response();
    response.headers_mut().insert(
        "retry-after",
        axum::http::HeaderValue::from_str(&retry.to_string()).unwrap(),
    );
    response.headers_mut().insert(
        "x-ratelimit-remaining",
        axum::http::HeaderValue::from_static("0"),
    );
    if let Some(q) = quota {
        response = with_rate_limit_headers(response, q);
    }
    response
}

fn with_rate_limit_headers(mut response: Response, q: crate::usage::QuotaReservation) -> Response {
    for (name, value) in [
        ("x-ratelimit-limit", q.limit),
        ("x-ratelimit-remaining", q.remaining),
        ("x-ratelimit-reset", q.reset_at),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(name),
            axum::http::HeaderValue::from_str(&value.to_string()).unwrap(),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth;
    use crate::router::Router;
    use crate::usage::Store;
    use axum::http::StatusCode;
    use axum::middleware;
    use axum::routing::get;
    use chrono::{Duration as ChronoDuration, FixedOffset};
    use rmcp::{
        model::{
            CallToolResult, ClientNotification, ClientRequest, Content, Implementation,
            ServerCapabilities, ServerInfo, ServerResult,
        },
        service::{NotificationContext, RequestContext},
        ErrorData, RoleServer, Service,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn export_worker_routes_exclude_execution() {
        use axum::http::Method;
        assert!(export_worker_route(&Method::POST, "/settings/export"));
        assert!(export_worker_route(&Method::GET, "/internal/status"));
        assert!(!export_worker_route(&Method::POST, "/mcp"));
        assert!(!export_worker_route(&Method::GET, "/settings/export"));
        assert!(!export_worker_route(&Method::POST, "/settings/key"));
    }

    #[tokio::test]
    async fn worker_audit_completions() {
        use futures_util::StreamExt;
        if std::env::var_os("FETCHIRA_AUDIT_FIXTURE").is_none() {
            let home = unique_home("audit");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hosted::tests::worker_audit_completions",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", &home)
                .env("FETCHIRA_HOME", &home)
                .env("FETCHIRA_AUDIT_FIXTURE", "1")
                .output()
                .unwrap();
            assert!(output.status.success());
            let events: Vec<serde_json::Value> = String::from_utf8(output.stderr)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(events.len(), 3);
            for (event, completion) in events.iter().zip(["eof", "error", "disconnect"]) {
                assert_eq!(event["completion"], completion);
                assert_eq!(event["response_bytes"], 7);
            }
            std::fs::remove_dir_all(home).unwrap();
            return;
        }
        for completion in ["eof", "error", "disconnect"] {
            let tail = match completion {
                "error" => {
                    futures_util::stream::once(async { Err(std::io::Error::other("upstream")) })
                        .boxed()
                }
                "disconnect" => futures_util::stream::pending().boxed(),
                _ => futures_util::stream::empty().boxed(),
            };
            let body = axum::body::Body::from_stream(
                futures_util::stream::once(async {
                    Ok(axum::body::Bytes::from_static(b"partial"))
                })
                .chain(tail),
            );
            let response = worker_audit_response(
                Response::new(body),
                WorkerAudit {
                    started: Instant::now(),
                    request_id: "request".into(),
                    action: "mcp",
                    status: 200,
                    request_bytes: Arc::new(std::sync::atomic::AtomicU64::new(4)),
                    response_bytes: 0,
                    completion: "disconnect",
                },
            );
            if completion == "disconnect" {
                let response = Arc::new(tokio::sync::Mutex::new(Some(response)));
                let app = AxumRouter::new().route(
                    "/stream",
                    get(move || {
                        let response = response.clone();
                        async move { response.lock().await.take().unwrap() }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut response = reqwest::Client::new()
                    .get(format!("http://{addr}/stream"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.chunk().await.unwrap().unwrap().len(), 7);
                drop(response);
                tokio::time::sleep(Duration::from_millis(100)).await;
                server.abort();
                continue;
            }
            let mut stream = response.into_body().into_data_stream();
            assert_eq!(stream.next().await.unwrap().unwrap().len(), 7);
            if completion != "disconnect" {
                while stream.next().await.is_some() {}
            }
            drop(stream);
        }
    }

    #[derive(Clone)]
    struct BlockingMcp {
        started: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Semaphore>,
        cancelled: Arc<tokio::sync::Semaphore>,
    }

    impl Service<RoleServer> for BlockingMcp {
        async fn handle_request(
            &self,
            request: ClientRequest,
            context: RequestContext<RoleServer>,
        ) -> Result<ServerResult, ErrorData> {
            match request {
                ClientRequest::InitializeRequest(_) => {
                    Ok(ServerResult::InitializeResult(self.get_info()))
                }
                ClientRequest::CallToolRequest(request) => {
                    let parts = context
                        .extensions
                        .get::<http::request::Parts>()
                        .expect("RMCP request parts");
                    assert!(parts.extensions.get::<Arc<HostedRequestLease>>().is_some());
                    if request.params.name == "charged" {
                        parts
                            .extensions
                            .get::<Arc<std::sync::atomic::AtomicBool>>()
                            .unwrap()
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    self.started.add_permits(1);
                    let result = crate::mcp::cancellable(
                        parts.extensions.get::<CancellationToken>().unwrap().clone(),
                        async {
                            let permit = self.release.acquire().await;
                            permit.expect("release semaphore").forget();
                            ServerResult::CallToolResult(CallToolResult::success(vec![
                                Content::text("done"),
                            ]))
                        },
                    )
                    .await;
                    if result.is_err() {
                        self.cancelled.add_permits(1);
                    }
                    result
                }
                _ => Err(ErrorData::internal_error("unexpected test request", None)),
            }
        }

        async fn handle_notification(
            &self,
            _notification: ClientNotification,
            _context: NotificationContext<RoleServer>,
        ) -> Result<(), ErrorData> {
            Ok(())
        }

        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("hosted-test", "1"))
        }
    }

    pub(super) async fn fresh_store(name: &str) -> Store {
        let path = std::env::temp_dir().join(format!(
            "fetchira_hosted_{name}_{}.db",
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_file(&path);
        Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store")
    }

    pub(super) fn test_state(store: Store) -> HostedState {
        HostedState {
            socket_root: None,
            scheduler: None,
            activity: Default::default(),
            worker: None,
            subjects: Default::default(),
            identity: None,
            oauth: None,
            settings: Default::default(),
            setup_token: Default::default(),
            login: Default::default(),
            router: Arc::new(tokio::sync::RwLock::new(Arc::new(Router::from_parts(
                vec![],
                store.clone(),
            )))),
            store,
            active: Arc::new(tokio::sync::Semaphore::new(64)),
            tenant_active: Default::default(),
            key_active: Default::default(),
            public_url: None,
            updates: Default::default(),
            last_warm: Default::default(),
            home: std::env::temp_dir(),
            db_path: String::new(),
        }
    }

    #[tokio::test]
    async fn dashboard_warming_is_throttled_and_stops_without_polls() {
        let st = test_state(fresh_store("dashboard_warm").await);
        assert!(st.last_warm.lock().await.is_none());
        warm_dashboard(&st).await;
        let first = tokio::time::timeout(Duration::from_secs(5), st.last_warm.lock())
            .await
            .unwrap()
            .unwrap();
        warm_dashboard(&st).await;
        assert_eq!(*st.last_warm.lock().await, Some(first));
        *st.last_warm.lock().await = Some(Instant::now() - Duration::from_secs(16));
        warm_dashboard(&st).await;
        let next = tokio::time::timeout(Duration::from_secs(5), st.last_warm.lock())
            .await
            .unwrap()
            .unwrap();
        assert!(next > first);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*st.last_warm.lock().await, Some(next));
    }

    #[tokio::test]
    async fn balances_refresh_without_a_call() {
        use crate::config::Reset;
        use crate::providers::{Provider, ProviderKind};
        use crate::router::{Bucket, Conn};
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let provider = MockServer::start().await;
        Mock::given(path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "account": {"plan_usage": 0, "plan_limit": 1000}
            })))
            .mount(&provider)
            .await;
        let store = fresh_store("balance_refresh").await;
        let st = test_state(store.clone());
        *st.router.write().await = Arc::new(Router::from_parts(
            vec![Bucket {
                provider: Provider::with_base(ProviderKind::Tavily, provider.uri()),
                conn: Conn::Api(reqwest::Client::new()),
                key: "test".into(),
                label: "tavily-1".into(),
                quota: 100,
                reset: Reset::Monthly,
                dr_quota: 100,
                dr_reset: Reset::Monthly,
                pinned: false,
                dr_pinned: false,
                proxy: None,
            }],
            store.clone(),
        ));
        let task = tokio::spawn(refresh_balances(st));
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.load_live("tavily-1").await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
    }

    fn test_app_with_state(store: Store) -> axum::Router {
        let state = test_state(store);
        axum::Router::new()
            .route(
                "/mcp",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    Json(json!({"ok": true}))
                }),
            )
            .route("/auth/check", get(auth_check))
            .route("/remote/check", get(remote_check))
            .route("/usage", get(key_usage))
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state)
    }

    fn test_mcp_app(store: Store, service: BlockingMcp) -> (axum::Router, HostedState) {
        let state = test_state(store);
        let mcp = StreamableHttpService::new(
            move || Ok(service.clone()),
            Arc::new(LocalSessionManager::default()),
            mcp_http_config(CancellationToken::new(), state.public_url.as_ref()),
        );
        let app = axum::Router::new()
            .route_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state.clone());
        (app, state)
    }

    async fn initialize_mcp(client: &reqwest::Client, url: &str, key: &str) {
        let response = client
            .post(url)
            .bearer_auth(key)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .json(&json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"initialize",
                "params":{
                    "protocolVersion":"2025-11-25",
                    "capabilities":{},
                    "clientInfo":{"name":"hosted-test","version":"1"}
                }
            }))
            .send()
            .await
            .expect("initialize response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());
        let _ = response.bytes().await.expect("initialize body");
    }

    fn mcp_post(
        client: &reqwest::Client,
        url: &str,
        key: &str,
        body: serde_json::Value,
    ) -> reqwest::RequestBuilder {
        client
            .post(url)
            .bearer_auth(key)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&body)
    }

    #[test]
    fn mcp_origins_match_exactly() {
        let public = reqwest::Url::parse("https://fetchira.example:8443").unwrap();
        assert!(origin_allowed(
            "https://fetchira.example:8443",
            Some(&public)
        ));
        for origin in [
            "https://fetchira.example",
            "http://fetchira.example:8443",
            "https://other.example:8443",
            "null",
            "https://fetchira.example:8443/path",
            "https://fetchira.example:8443?x",
            "https://user@fetchira.example:8443",
        ] {
            assert!(!origin_allowed(origin, Some(&public)), "{origin}");
        }
        for origin in [
            "http://localhost:1234",
            "https://127.0.0.1",
            "http://[::1]:3456",
        ] {
            assert!(origin_allowed(origin, None));
        }
        for origin in [
            "https://foreign.example",
            "null",
            "http://localhost.foreign.example",
            "file:///",
            "http://192.168.0.1",
        ] {
            assert!(!origin_allowed(origin, None));
        }
    }

    #[tokio::test]
    async fn mcp_rejects_foreign_host_and_origin() {
        let store = fresh_store("mcp_headers").await;
        let key = auth::generate_key("headers", [auth::Scope::Mcp]).unwrap();
        store
            .save_api_key_with_limits(&key, "test", 20, 0, 0, 1, None)
            .await
            .unwrap();
        let mut state = test_state(store);
        state.public_url = Some(reqwest::Url::parse("https://fetchira.example:8443").unwrap());
        let service = BlockingMcp {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            cancelled: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let mcp = StreamableHttpService::new(
            move || Ok(service.clone()),
            Arc::new(LocalSessionManager::default()),
            mcp_http_config(CancellationToken::new(), state.public_url.as_ref()),
        );
        let app = axum::Router::new()
            .route_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        for (host, origin, expected) in [
            ("foreign.example", None, StatusCode::FORBIDDEN),
            (
                "fetchira.example",
                Some("https://foreign.example"),
                StatusCode::FORBIDDEN,
            ),
            ("fetchira.example", Some("null"), StatusCode::FORBIDDEN),
            (
                "fetchira.example",
                Some("https://fetchira.example"),
                StatusCode::FORBIDDEN,
            ),
            (
                "fetchira.example",
                Some("https://fetchira.example:8443"),
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            ("fetchira.example", None, StatusCode::METHOD_NOT_ALLOWED),
            ("localhost:1234", None, StatusCode::METHOD_NOT_ALLOWED),
            ("[::1]:1234", None, StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let mut request = client
                .get(&url)
                .bearer_auth(&key.plaintext)
                .header("host", host);
            if let Some(origin) = origin {
                request = request.header("origin", origin);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                expected,
                "{host} {origin:?}"
            );
        }
        server.abort();
    }

    async fn research_server(
        delay: Duration,
        concurrency: i64,
    ) -> (
        String,
        auth::ApiKey,
        HostedState,
        tokio::task::JoinHandle<()>,
        wiremock::MockServer,
    ) {
        research_server_with_worker(delay, concurrency, false).await
    }

    async fn research_server_with_worker(
        delay: Duration,
        concurrency: i64,
        worker: bool,
    ) -> (
        String,
        auth::ApiKey,
        HostedState,
        tokio::task::JoinHandle<()>,
        wiremock::MockServer,
    ) {
        use crate::{
            config::Reset,
            providers::{Provider, ProviderKind},
            router::{Bucket, Conn},
        };
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let provider = MockServer::start().await;
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(delay)
                    .set_body_json(json!({"output":{"content":"durable report"}})),
            )
            .mount(&provider)
            .await;
        let store = fresh_store("research").await;
        let key = auth::generate_key("research", [auth::Scope::Mcp]).unwrap();
        store
            .save_api_key_with_limits(&key, "test", 1000, 0, 0, concurrency, None)
            .await
            .unwrap();
        let mut state = test_state(store.clone());
        if worker {
            state.worker = Some(crate::gateway::proxy::Worker {
                tenant: "tenant".into(),
                socket: PathBuf::from("/unused"),
                gateway_uid: 0,
            });
        }
        *state.router.write().await = Arc::new(Router::from_parts(
            vec![Bucket {
                provider: Provider::with_base(ProviderKind::Exa, provider.uri()),
                conn: Conn::Api(reqwest::Client::new()),
                key: "test".into(),
                label: "research-exa".into(),
                quota: 100,
                reset: Reset::Monthly,
                dr_quota: 100,
                dr_reset: Reset::Monthly,
                pinned: true,
                dr_pinned: true,
                proxy: None,
            }],
            store,
        ));
        let shared = state.router.clone();
        let mcp = StreamableHttpService::new(
            move || Ok(Fetchira::new_shared(shared.clone())),
            Arc::new(LocalSessionManager::default()),
            mcp_http_config(CancellationToken::new(), None),
        );
        let app = axum::Router::new()
            .route("/version", get(|| async { Json(json!({"server_version":env!("CARGO_PKG_VERSION"), "protocol_version":PROTOCOL_VERSION, "schema_version":crate::usage::SCHEMA})) }))
            .route("/auth/check", get(auth_check))
            .route("/remote/check", get(remote_check))
            .route_service("/mcp/directory/anthropic", mcp.clone())
            .route_service("/mcp/directory/openai", mcp.clone())
            .route_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (url, key, state, server, provider)
    }

    async fn research_call(url: &str, key: &str, args: serde_json::Value) -> serde_json::Value {
        let text = mcp_post(&reqwest::Client::new(), url, key,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"deep_research","arguments":args}}))
            .send().await.unwrap().text().await.unwrap();
        serde_json::from_str(
            text.lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap()
    }

    fn research_session(reply: &serde_json::Value) -> String {
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .split('"')
            .nth(1)
            .unwrap()
            .to_string()
    }

    async fn research_idle(state: &HostedState) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.active.available_permits() != 64 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn directory_usage_errors_exclude_web_providers() {
        let (url, key, state, server, _provider) = research_server(Duration::ZERO, 4).await;
        sqlx::query("DROP TABLE usage")
            .execute(state.store.pool())
            .await
            .unwrap();
        for route in ["anthropic", "openai"] {
            let response = mcp_post(
                &reqwest::Client::new(), &format!("{url}/directory/{route}"), &key.plaintext,
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"usage","arguments":{}}}),
            ).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let text = response.text().await.unwrap();
            assert!(text.contains("Supported providers"));
            for provider in ["gemini_web", "grok_web", "chatgpt_web"] {
                assert!(!text.contains(provider));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn directory_research_errors_exclude_web_providers() {
        let (url, key, state, server, _provider) = research_server(Duration::ZERO, 4).await;
        *state.router.write().await = Arc::new(Router::from_parts(Vec::new(), state.store.clone()));
        for route in ["anthropic", "openai"] {
            let reply = research_call(
                &format!("{url}/directory/{route}"),
                &key.plaintext,
                json!({"query":"question"}),
            )
            .await;
            assert_eq!(reply["result"]["isError"], true);
            let text = reply.to_string();
            assert!(text.contains("Supported providers"));
            for provider in ["gemini_web", "grok_web", "chatgpt_web"] {
                assert!(!text.contains(provider));
            }
        }
        research_idle(&state).await;
        server.abort();
    }

    #[tokio::test]
    async fn research_profiles_are_isolated() {
        let (url, key, state, server, _provider) =
            research_server(Duration::from_millis(400), 4).await;
        for origin in ["", "/directory/anthropic", "/directory/openai"] {
            let started = research_call(
                &format!("{url}{origin}"),
                &key.plaintext,
                json!({"query":"question", "provider":"exa"}),
            )
            .await;
            let session = research_session(&started);
            for target in ["", "/directory/anthropic", "/directory/openai"] {
                if origin == target {
                    continue;
                }
                let target = format!("{url}{target}");
                let denied =
                    research_call(&target, &key.plaintext, json!({"session":session})).await;
                let unknown = research_call(
                    &target,
                    &key.plaintext,
                    json!({"session":"research:unknown"}),
                )
                .await;
                assert_eq!(denied["error"], unknown["error"]);
                assert_eq!(denied["error"]["message"], "research session not found");
            }
            research_idle(&state).await;
            let done = research_call(
                &format!("{url}{origin}"),
                &key.plaintext,
                json!({"session":session}),
            )
            .await;
            assert_eq!(done["result"]["content"][0]["text"], "durable report");
        }
        server.abort();
    }

    #[tokio::test]
    async fn mcp_raw_path_variants_are_not_found() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (url, key, _state, server, _provider) = research_server(Duration::ZERO, 4).await;
        let addr = url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/mcp")
            .unwrap();
        for path in [
            "/mcp/directory/%6fpenai",
            "/mcp/directory/OpenAI",
            "/mcp/",
            "/mcp/directory/openai/",
            "/mcp/directory/anthropic/",
            "/mcp//directory/openai",
            "/mcp/directory/../openai",
            "/mcp/directory/%2e%2e/openai",
            "/mcp/unknown",
        ] {
            for authorization in [
                String::new(),
                format!("Authorization: Bearer {}\r\n", key.plaintext),
            ] {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
                stream.write_all(format!("POST {path} HTTP/1.1\r\nHost: {addr}\r\n{authorization}Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                assert!(response.starts_with("HTTP/1.1 404"), "{path}: {response}");
                assert!(!response.contains("create_image"));
            }
        }
        server.abort();
    }

    struct Held(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

    impl wiremock::Respond for Held {
        fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
            let _ = self.0.lock().unwrap().recv_timeout(Duration::from_secs(30));
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"output":{"content":"durable report"}}))
        }
    }

    #[tokio::test]
    async fn worker_research_poll_uses_no_extra_tenant_slot() {
        use base64::Engine;
        let (url, key, state, server, provider) =
            research_server_with_worker(Duration::ZERO, 1, true).await;
        let (release, held) = std::sync::mpsc::channel();
        provider.reset().await;
        wiremock::Mock::given(wiremock::matchers::path("/search"))
            .respond_with(Held(std::sync::Mutex::new(held)))
            .mount(&provider)
            .await;
        let context = crate::gateway::proxy::Context {
            tenant: "tenant".into(),
            subject: "owner".into(),
            role: "owner".into(),
            scopes: vec!["mcp".into()],
            generation: 0,
            request_id: "a".repeat(32),
            expires: Utc::now().timestamp() + 60,
            credential: key.id.clone(),
            rpm: 1000,
            daily_limit: 200,
            monthly_limit: 0,
            concurrency_limit: 1,
            tenant_concurrency_limit: 1,
        };
        let client = reqwest::Client::new();
        let call = |args: serde_json::Value, credential: &str| {
            let mut context = context.clone();
            context.credential = credential.into();
            context.request_id = format!("{:032x}", rand::random::<u128>());
            client.post(&url)
                .header("accept", "application/json, text/event-stream")
                .header(crate::gateway::proxy::HEADER, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&context).unwrap()))
                .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"deep_research","arguments":args}}))
        };
        let reply = call(json!({"query":"question", "provider":"exa"}), &key.id)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(
            reply
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap();
        let session = research_session(&reply);
        assert_eq!(
            state
                .tenant_active
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert_eq!(
            call(json!({"query":"another", "provider":"exa"}), &key.id)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            call(json!({"session":session}), "foreign")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let pending = call(json!({"session":session}), &key.id)
            .send()
            .await
            .unwrap();
        assert_eq!(pending.status(), StatusCode::OK);
        let pending = pending.text().await.unwrap();
        assert!(pending.contains(&session));
        assert_eq!(
            state
                .tenant_active
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        let mut cancel = context.clone();
        cancel.request_id = format!("{:032x}", rand::random::<u128>());
        let cancelled = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header(
                crate::gateway::proxy::HEADER,
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(&cancel).unwrap()),
            )
            .json(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2,"reason":"test"}}))
            .send()
            .await
            .unwrap();
        assert!(cancelled.status().is_success());
        assert_eq!(
            state
                .tenant_active
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert_eq!(
            call(json!({"query":"another", "provider":"exa"}), &key.id)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let pending = call(json!({"session":session}), &key.id)
            .send()
            .await
            .unwrap();
        assert_eq!(pending.status(), StatusCode::OK);
        assert!(pending.text().await.unwrap().contains(&session));
        release.send(()).unwrap();
        research_idle(&state).await;
        server.abort();
    }

    #[tokio::test]
    async fn research_slow_poll_ownership_and_permits() {
        let (url, key, state, server, _provider) =
            research_server(Duration::from_millis(400), 1).await;
        let reply = research_call(
            &url,
            &key.plaintext,
            json!({"query":"question", "provider":"exa"}),
        )
        .await;
        let session = research_session(&reply);
        assert_eq!(state.active.available_permits(), 63);
        let pending = research_call(&url, &key.plaintext, json!({"session":session})).await;
        assert_eq!(research_session(&pending), session);
        let foreign = auth::generate_key("foreign", [auth::Scope::Mcp]).unwrap();
        state.store.save_api_key(&foreign, "foreign").await.unwrap();
        let denied = research_call(&url, &foreign.plaintext, json!({"session":session})).await;
        let unknown = research_call(
            &url,
            &foreign.plaintext,
            json!({"session":"research:unknown"}),
        )
        .await;
        assert_eq!(denied["error"], unknown["error"]);
        research_idle(&state).await;
        let rows = state
            .store
            .recent_requests(Some(&key.id), 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row["status"] == 200), "{rows:?}");
        let done = research_call(&url, &key.plaintext, json!({"session":session})).await;
        assert_eq!(done["result"]["content"][0]["text"], "durable report");
        assert_eq!(
            state.key_active.lock().await[&key.id].available_permits(),
            1
        );
        server.abort();
    }

    #[tokio::test]
    async fn research_remote_cli_waits_for_report() {
        let (url, key, state, server, _provider) =
            research_server(Duration::from_millis(400), 1).await;
        let mut cfg = config::Config::default();
        cfg.remote.endpoint = Some(url);
        cfg.remote.api_key = Some(key.plaintext);
        let reply = crate::remote::call_tool(
            &cfg,
            "deep_research",
            json!({"query":"question", "provider":"exa"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            reply.content[0].raw.as_text().unwrap().text,
            "durable report"
        );
        research_idle(&state).await;
        server.abort();
    }

    #[tokio::test]
    async fn research_fast_inline_and_key_cap() {
        let (url, key, state, server, _provider) = research_server(Duration::ZERO, 4).await;
        let reply = research_call(
            &url,
            &key.plaintext,
            json!({"query":"question", "provider":"exa"}),
        )
        .await;
        assert_eq!(reply["result"]["content"][0]["text"], "durable report");
        research_idle(&state).await;
        server.abort();
        let (url, key, state, server, _provider) = research_server(Duration::from_secs(2), 4).await;
        for _ in 0..2 {
            let reply = research_call(
                &url,
                &key.plaintext,
                json!({"query":"question", "provider":"exa"}),
            )
            .await;
            assert!(research_session(&reply).starts_with("research:"));
        }
        let denied = research_call(
            &url,
            &key.plaintext,
            json!({"query":"question", "provider":"exa"}),
        )
        .await;
        assert!(denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Two research jobs"));
        research_idle(&state).await;
        server.abort();
    }

    #[tokio::test]
    async fn research_disconnect_survives_and_forced_update_interrupts() {
        let (url, key, state, server, provider) =
            research_server(Duration::from_millis(400), 1).await;
        let response = mcp_post(&reqwest::Client::new(), &url, &key.plaintext,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"deep_research","arguments":{"query":"question","provider":"exa"}}}))
            .send().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while provider.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        drop(response);
        assert_eq!(state.active.available_permits(), 63);
        research_idle(&state).await;
        let attempts = state
            .store
            .recent_requests(Some(&key.id), 10)
            .await
            .unwrap();
        assert!(attempts
            .iter()
            .any(|r| r["attempts"].as_i64().unwrap_or(0) > 0));
        assert!(state
            .store
            .recent_routes(10)
            .await
            .unwrap()
            .iter()
            .any(|r| r.status == 200 && r.capability == "deep_research"));
        server.abort();
        let (url, key, state, server, _provider) =
            research_server(Duration::from_secs(10), 1).await;
        let reply = research_call(
            &url,
            &key.plaintext,
            json!({"query":"question", "provider":"exa"}),
        )
        .await;
        let session = research_session(&reply);
        let barrier = crate::hosted_update::drain(state.active.clone(), &state.updates, true)
            .await
            .unwrap();
        let row = state
            .store
            .research_job(session.strip_prefix("research:").unwrap(), &key.id, "/mcp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.0, "failed");
        assert!(row.2.unwrap().contains("interrupted"));
        drop(barrier);
        server.abort();
    }

    #[test]
    fn protocol_is_stable() {
        assert_eq!(PROTOCOL_VERSION, "1");
    }

    #[test]
    fn account_window_matches_local_ui() {
        assert_eq!(reset_window("lifetime"), "lifetime");
        assert_eq!(reset_window("2026-08-30"), "daily");
        assert_eq!(reset_window("2026-08"), "monthly");
        assert_eq!(window_or_period(None, "2026-08"), "monthly");
        assert_eq!(window_or_period(Some(7200), "2026-08"), "2h");
        assert_eq!(mask_proxy("direct"), "direct");
        for proxy in [
            "http://user:pass@192.0.2.123:6184",
            "192.0.2.123:6184:user:pass",
        ] {
            assert_eq!(mask_proxy(proxy), "192.0.2.x:6184");
        }
    }

    #[tokio::test]
    async fn cancelled_calls_refund_only_unused_quota() {
        for json_response in [false, true] {
            for charged in [false, true] {
                let store = fresh_store("cancelled_quota").await;
                let key = auth::generate_key("quota", [auth::Scope::Mcp]).unwrap();
                store
                    .save_api_key_with_limits(&key, "test", 100, 1, 0, 1, None)
                    .await
                    .unwrap();
                let service = BlockingMcp {
                    started: Arc::new(tokio::sync::Semaphore::new(0)),
                    release: Arc::new(tokio::sync::Semaphore::new(0)),
                    cancelled: Arc::new(tokio::sync::Semaphore::new(0)),
                };
                let state = test_state(store.clone());
                let mcp = StreamableHttpService::new(
                    {
                        let service = service.clone();
                        move || Ok(service.clone())
                    },
                    Arc::new(LocalSessionManager::default()),
                    mcp_http_config(CancellationToken::new(), None)
                        .with_json_response(json_response),
                );
                let app = axum::Router::new()
                    .route_service("/mcp", mcp)
                    .layer(middleware::from_fn_with_state(state.clone(), authenticate))
                    .with_state(state.clone());
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}/mcp", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
                let request = mcp_post(
                    &reqwest::Client::new(),
                    &url,
                    &key.plaintext,
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":if charged { "charged" } else { "slow" },"arguments":{}}}),
                );
                let call = tokio::spawn(async move { request.send().await.unwrap() });
                tokio::time::timeout(Duration::from_secs(2), service.started.acquire())
                    .await
                    .unwrap()
                    .unwrap()
                    .forget();
                if json_response {
                    state.updates.token().await.cancel();
                    let response = call.await.unwrap();
                    let _ = response.bytes().await.unwrap();
                } else {
                    drop(call.await.unwrap());
                }
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let rows = store.recent_requests(Some(&key.id), 10).await.unwrap();
                        if (charged && rows.iter().any(|row| row["status"] == 499))
                            || (!charged && rows.is_empty())
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("cancelled quota settles");
                assert_eq!(
                    store
                        .reserve_request("replacement", &key.id, 100, 1, 0)
                        .await
                        .unwrap()
                        .is_some(),
                    !charged
                );
                assert_eq!(state.active.available_permits(), 64);
                server.abort();
            }
        }
    }

    #[tokio::test]
    async fn rmcp_disconnections_do_not_leak_tasks() {
        let store = fresh_store("rmcp_tasks").await;
        let key = auth::generate_key("tasks", [auth::Scope::Mcp]).unwrap();
        store
            .save_api_key_with_limits(&key, "test", 100, 0, 0, 1, None)
            .await
            .unwrap();
        let service = BlockingMcp {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            cancelled: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let (app, _) = test_mcp_app(store, service.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        initialize_mcp(&client, &url, &key.plaintext).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();
        for id in 2..8 {
            let response = mcp_post(&client, &url, &key.plaintext, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"slow","arguments":{}}})).send().await.unwrap();
            service.started.acquire().await.unwrap().forget();
            drop(response);
            tokio::time::timeout(Duration::from_secs(1), service.cancelled.acquire())
                .await
                .unwrap()
                .unwrap()
                .forget();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.num_alive_tasks() > before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnected request tasks terminate");
        eprintln!(
            "six disconnects: live tasks {before} -> {}",
            metrics.num_alive_tasks()
        );
        server.abort();
    }

    #[tokio::test]
    async fn rmcp_disconnect_cancels_tool_and_releases_permits() {
        let store = fresh_store("rmcp_lease").await;
        let key = auth::generate_key("rmcp-lease", [auth::Scope::Mcp]).expect("key");
        store
            .save_api_key_with_limits(&key, "test", 3, 0, 0, 1, None)
            .await
            .expect("save key");
        let service = BlockingMcp {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            cancelled: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let (app, state) = test_mcp_app(store.clone(), service.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");
        initialize_mcp(&client, &url, &key.plaintext).await;

        let first = mcp_post(
            &client,
            &url,
            &key.plaintext,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"slow","arguments":{}}}),
        )
        .send()
        .await
        .expect("first tool response");
        assert_eq!(first.status(), StatusCode::OK);
        service
            .started
            .acquire()
            .await
            .expect("tool started")
            .forget();
        let blocked = mcp_post(
            &client,
            &url,
            &key.plaintext,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"slow","arguments":{}}}),
        )
        .send()
        .await
        .expect("blocked response");
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(store
            .recent_requests(Some(&key.id), 10)
            .await
            .expect("active request rows")
            .iter()
            .any(|row| row["status"] == 0));

        drop(first);
        tokio::time::timeout(Duration::from_secs(1), service.cancelled.acquire())
            .await
            .expect("disconnect cancels handler")
            .unwrap()
            .forget();
        for _ in 0..100 {
            let available = state
                .key_active
                .lock()
                .await
                .get(&key.id)
                .is_some_and(|sem| sem.available_permits() == 1);
            if available {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            state
                .key_active
                .lock()
                .await
                .get(&key.id)
                .expect("key semaphore")
                .available_permits(),
            1,
            "permit must release when the disconnected tool is cancelled"
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let rows = store
                    .recent_requests(Some(&key.id), 10)
                    .await
                    .expect("completed request rows");
                if rows.iter().all(|row| row["status"] != 0) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("request accounting completes with the handler");

        let cancelled_call = mcp_post(
            &client,
            &url,
            &key.plaintext,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"slow","arguments":{}}}),
        )
        .send()
        .await
        .expect("cancelled tool response");
        service
            .started
            .acquire()
            .await
            .expect("second tool started")
            .forget();
        let cancellation = mcp_post(
            &client,
            &url,
            &key.plaintext,
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4,"reason":"test"}}),
        )
        .send()
        .await
        .expect("cancellation response");
        assert!(cancellation.status().is_success());
        assert!(service.cancelled.try_acquire().is_err());
        drop(cancelled_call);
        tokio::time::timeout(Duration::from_secs(1), service.cancelled.acquire())
            .await
            .expect("handler cancelled on disconnect")
            .unwrap()
            .forget();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state
                    .key_active
                    .lock()
                    .await
                    .get(&key.id)
                    .is_some_and(|sem| sem.available_permits() == 1)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("permit released after cancellation");
        server.abort();
    }

    #[tokio::test]
    async fn rmcp_is_stateless_between_keys() {
        let store = fresh_store("rmcp_stateless").await;
        let keys = [
            auth::generate_key("key-a", [auth::Scope::Mcp]).unwrap(),
            auth::generate_key("key-b", [auth::Scope::Mcp]).unwrap(),
        ];
        for key in &keys {
            store
                .save_api_key_with_limits(key, "test", 20, 0, 0, 1, None)
                .await
                .unwrap();
        }
        let service = BlockingMcp {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(2)),
            cancelled: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let (app, _) = test_mcp_app(store.clone(), service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        initialize_mcp(&client, &url, &keys[0].plaintext).await;
        for key in &keys {
            let call = mcp_post(&client, &url, &key.plaintext, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"slow","arguments":{}}})).send().await.unwrap();
            assert_eq!(call.status(), StatusCode::OK);
            assert!(call.headers().get("mcp-session-id").is_none());
            assert!(call.text().await.unwrap().contains("done"));
            for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
                let response = client
                    .request(method, &url)
                    .bearer_auth(&key.plaintext)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            }
        }
        for key in &keys {
            assert!(!store
                .recent_requests(Some(&key.id), 10)
                .await
                .unwrap()
                .is_empty());
        }
        server.abort();
    }

    #[tokio::test]
    async fn mcp_auth_rejects_expired_key_even_with_offset_timestamp() {
        let store = fresh_store("expired_offset").await;
        let key = auth::generate_key("expired-offset", [auth::Scope::Mcp]).expect("key");
        let expired = (Utc::now() - ChronoDuration::minutes(30))
            .with_timezone(&FixedOffset::east_opt(2 * 3600).expect("offset"))
            .to_rfc3339();
        store
            .save_api_key_with_limits(&key, "expired", 10, 0, 0, 1, Some(&expired))
            .await
            .expect("save key");
        let app = test_app_with_state(store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");
        let response = client
            .get(&url)
            .header("authorization", format!("Bearer {}", key.plaintext))
            .send()
            .await
            .expect("response");
        server.abort();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn scope_matrix_matches_endpoints() {
        let store = fresh_store("scope_matrix").await;
        let mcp_key = auth::generate_key("mcp-only", [auth::Scope::Mcp]).expect("mcp key");
        let usage_key =
            auth::generate_key("usage-only", [auth::Scope::UsageRead]).expect("usage key");
        store
            .save_api_key_with_limits(&mcp_key, "mcp", 10, 0, 0, 1, None)
            .await
            .expect("save mcp key");
        store
            .save_api_key_with_limits(&usage_key, "usage", 10, 0, 0, 1, None)
            .await
            .expect("save usage key");
        let app = test_app_with_state(store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });
        let client = reqwest::Client::new();
        let auth_url = format!("http://{addr}/auth/check");
        let remote_url = format!("http://{addr}/remote/check");
        let usage_url = format!("http://{addr}/usage");

        let auth_ok = client
            .get(&auth_url)
            .header("authorization", format!("Bearer {}", mcp_key.plaintext))
            .send()
            .await
            .expect("auth ok");
        let remote_ok = client
            .get(&remote_url)
            .header("authorization", format!("Bearer {}", mcp_key.plaintext))
            .send()
            .await
            .expect("remote ok");
        let usage_forbidden = client
            .get(&usage_url)
            .header("authorization", format!("Bearer {}", mcp_key.plaintext))
            .send()
            .await
            .expect("usage forbidden");
        let auth_forbidden = client
            .get(&auth_url)
            .header("authorization", format!("Bearer {}", usage_key.plaintext))
            .send()
            .await
            .expect("auth forbidden");
        let remote_forbidden = client
            .get(&remote_url)
            .header("authorization", format!("Bearer {}", usage_key.plaintext))
            .send()
            .await
            .expect("remote forbidden");
        let usage_ok = client
            .get(&usage_url)
            .header("authorization", format!("Bearer {}", usage_key.plaintext))
            .send()
            .await
            .expect("usage ok");
        server.abort();

        assert_eq!(auth_ok.status(), StatusCode::OK);
        assert_eq!(remote_ok.status(), StatusCode::OK);
        assert_eq!(usage_forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(auth_forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(remote_forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(usage_ok.status(), StatusCode::OK);
    }

    fn unique_home(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "fetchira_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("home");
        path
    }

    fn sample_view(
        provider: &'static str,
        quota: i64,
        limits: Option<crate::providers::LiveLimits>,
    ) -> crate::router::UsageView {
        crate::router::UsageView {
            provider,
            label: "x".into(),
            period: "monthly".into(),
            quota,
            used: 0,
            remaining: quota,
            exhausted: false,
            proxy: "direct".into(),
            window_secs: None,
            limits,
            usd: None,
            pending: false,
            reset_at: None,
            fetched_at: None,
            unmetered: false,
        }
    }

    #[test]
    fn web_miss_omits_soft_router_quota() {
        let rows = provider_limit_rows(&sample_view("grok_web", 100, None));
        assert!(rows.is_empty());
    }

    #[test]
    fn grok_live_models_are_limit_rows_not_router_quota() {
        let ll = crate::providers::LiveLimits {
            tier: Some("SuperGrok Heavy".into()),
            models: vec![crate::providers::ModelInfo {
                id: "grok-4".into(),
                name: "grok-4".into(),
                levels: vec![],
                remaining: Some(12),
                total: Some(20),
                window_secs: Some(7200),
                reset_after: None,
                locked: false,
            }],
            ..Default::default()
        };
        let rows = provider_limit_rows(&sample_view("grok_web", 100, Some(ll)));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["label"], "grok-4");
        assert_eq!(rows[0]["quota"], 20);
        assert_eq!(rows[0]["used"], 8);
        assert_eq!(rows[0]["window"], "2h");
    }

    #[test]
    fn api_key_provider_keeps_router_quota() {
        let rows = provider_limit_rows(&sample_view("serper", 2500, None));
        assert_eq!(rows[0]["label"], "router quota");
        assert_eq!(rows[0]["quota"], 2500);
    }

    #[test]
    fn stored_admin_hash_round_trips_once() {
        let home = unique_home("admin_hash");
        assert!(stored_admin_hash(&home).is_none());
        write_bootstrap_hash(&home, "$argon2id$test").expect("write");
        assert_eq!(stored_admin_hash(&home).as_deref(), Some("$argon2id$test"));
        assert!(write_bootstrap_hash(&home, "other").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn empty_admin_password_file_allows_one_setup() {
        if env_admin_hash().is_some() {
            return;
        }
        let home = unique_home("empty_admin_hash");
        let path = home.join("admin-password");
        std::fs::write(&path, "").unwrap();
        let mut st = test_state(fresh_store("empty_admin_hash").await);
        st.home = home.clone();
        let setup = |password: &str| {
            admin_setup(
                State(st.clone()),
                Default::default(),
                Json(LoginRequest {
                    password: password.into(),
                    remember: false,
                }),
            )
        };
        let (a, b) = tokio::join!(setup("first password"), setup("second password"));
        let mut codes = [a.status(), b.status()];
        codes.sort();
        assert_eq!(codes, [StatusCode::OK, StatusCode::CONFLICT]);
        assert!(stored_admin_hash(&home).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            write_bootstrap_hash(&home, "other").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn first_visit_sets_admin_password() {
        if env_admin_hash().is_some() {
            return;
        }
        let home = unique_home("admin_setup");
        let store = fresh_store("admin_setup").await;
        let state = HostedState {
            socket_root: None,
            scheduler: None,
            activity: Default::default(),
            worker: None,
            subjects: Default::default(),
            identity: None,
            oauth: None,
            settings: Default::default(),
            setup_token: Default::default(),
            login: Default::default(),
            router: Arc::new(tokio::sync::RwLock::new(Arc::new(Router::from_parts(
                vec![],
                store.clone(),
            )))),
            store,
            active: Arc::new(tokio::sync::Semaphore::new(64)),
            tenant_active: Default::default(),
            key_active: Default::default(),
            public_url: None,
            updates: Default::default(),
            last_warm: Default::default(),
            home: home.clone(),
            db_path: String::new(),
        };
        let app = axum::Router::new()
            .route("/admin/setup", get(admin_setup_status).post(admin_setup))
            .route("/admin/login", axum::routing::post(admin_login))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });
        let client = reqwest::Client::new();
        let setup = format!("http://{addr}/admin/setup");
        let login = format!("http://{addr}/admin/login");

        let status = client.get(&setup).send().await.expect("status");
        assert_eq!(status.status(), StatusCode::OK);
        let body: serde_json::Value = status.json().await.expect("json");
        assert_eq!(body["configured"], false);

        let too_short = client
            .post(&setup)
            .json(&json!({"password": "short"}))
            .send()
            .await
            .expect("short");
        assert_eq!(too_short.status(), StatusCode::BAD_REQUEST);

        let created = client
            .post(&setup)
            .json(&json!({"password": "twelve chars"}))
            .send()
            .await
            .expect("setup");
        assert_eq!(created.status(), StatusCode::OK);
        let cookies: Vec<_> = created.headers().get_all("set-cookie").iter().collect();
        assert!(cookies.len() >= 2, "setup must mint admin and csrf cookies");

        let again = client
            .post(&setup)
            .json(&json!({"password": "twelve chars"}))
            .send()
            .await
            .expect("again");
        assert_eq!(again.status(), StatusCode::CONFLICT);

        let configured = client.get(&setup).send().await.expect("configured");
        let body: serde_json::Value = configured.json().await.expect("json");
        assert_eq!(body["configured"], true);

        let signed_in = client
            .post(&login)
            .json(&json!({"password": "twelve chars"}))
            .send()
            .await
            .expect("login");
        assert_eq!(signed_in.status(), StatusCode::OK);
        let remembered = client
            .post(&login)
            .json(&json!({"password": "twelve chars", "remember": true}))
            .send()
            .await
            .expect("remember");
        assert_eq!(remembered.status(), StatusCode::OK);
        let cookies: Vec<_> = remembered
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect();
        assert!(
            cookies.iter().any(|c| c.contains("Max-Age=2592000")),
            "remember me lasts 30 days: {cookies:?}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn balance_session_accounts_log_in_through_challenges() {
        let _guard = crate::secrets::env_lock();
        std::env::set_var("FETCHIRA_MASTER_KEY", "challenge-test-master");
        let home = unique_home("balance_challenge");
        std::fs::write(
            home.join("fetchira.toml"),
            r#"
[[account]]
provider = "octen"
label = "octen-1"
api_key = "k"
proxy = "http://127.0.0.1:9"

[[account]]
provider = "keenable"
label = "keenable-1"
proxy = "http://127.0.0.1:9"

[[account]]
provider = "langsearch"
label = "ls-1"
api_key = "k"
proxy = "http://127.0.0.1:9"

[[account]]
provider = "gemini_web"
label = "gem-1"
proxy = "http://127.0.0.1:9"
"#,
        )
        .expect("config");
        let store = fresh_store("balance_challenge").await;
        let key = auth::generate_key("ops", [auth::Scope::AccountsManage]).expect("key");
        store
            .save_api_key_with_limits(&key, "ops", 10, 0, 0, 1, None)
            .await
            .expect("save key");
        let st = HostedState {
            home: home.clone(),
            ..test_state(store)
        };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", key.plaintext).parse().expect("header"),
        );
        let accounts = || {
            config::load_hosted(&home.join("fetchira.toml"))
                .expect("config")
                .accounts
                .len()
        };
        let challenge = |provider, label: &str| {
            admin_create_challenge(
                State(st.clone()),
                headers.clone(),
                Json(ChallengeRequest {
                    provider,
                    label: label.into(),
                }),
            )
        };
        let challenge_id = |label: &'static str| {
            let created = challenge(None, label);
            async move {
                let created = created.await;
                assert_eq!(created.status(), StatusCode::OK);
                let body: serde_json::Value = serde_json::from_slice(
                    &axum::body::to_bytes(created.into_body(), usize::MAX)
                        .await
                        .expect("body"),
                )
                .expect("json");
                body["challenge"].as_str().expect("challenge").to_string()
            }
        };
        let upload = |id: &str, session: &str| {
            challenge_upload(
                State(st.clone()),
                headers.clone(),
                axum::extract::Path(id.into()),
                Json(ChallengeUpload {
                    session: session.into(),
                    identity: None,
                    plan: None,
                    limits: None,
                }),
            )
        };
        let paste = |provider, label: &str, session: &str| {
            admin_provider_session(
                State(st.clone()),
                headers.clone(),
                Json(ProviderSessionRequest {
                    provider,
                    label: label.into(),
                    session: session.into(),
                    proxy: None,
                }),
            )
        };
        let storage = r#"{"cookies":[],"storage":{"access_token":"x"}}"#;
        let cookies = r#"{"cookies":[{"name":"sid","value":"x","domain":".langsearch.com"}]}"#;
        let keenable = Some(crate::providers::ProviderKind::Keenable);
        let before = accounts();

        assert_eq!(challenge(None, "octen-1").await.status(), StatusCode::OK);
        assert_eq!(
            challenge(None, "keenable-1").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            challenge(keenable, "").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            paste(keenable, "keenable-2", storage).await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(accounts(), before);

        let gem = challenge_id("gem-1").await;
        assert_eq!(
            upload(&gem, storage).await.status(),
            StatusCode::BAD_REQUEST
        );

        let ls = challenge_id("ls-1").await;
        assert_eq!(upload(&ls, "{}").await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(upload(&ls, cookies).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(upload(&ls, storage).await.status(), StatusCode::OK);
        let raw = st
            .store
            .load_session("ls-1")
            .await
            .expect("load")
            .expect("session");
        assert_eq!(crate::web::parse_session(&raw).storage["access_token"], "x");
        assert_eq!(paste(None, "ls-1", storage).await.status(), StatusCode::OK);

        std::env::remove_var("FETCHIRA_MASTER_KEY");
        let _ = std::fs::remove_dir_all(&home);
    }
    #[tokio::test]
    async fn public_bootstrap_requires_single_use_token() {
        if env_admin_hash().is_some() {
            return;
        }
        let home = unique_home("bootstrap_token");
        let mut st = test_state(fresh_store("bootstrap_token").await);
        st.home = home.clone();
        st.oauth = Some(Arc::new(oauth::OAuthState::new("http://127.0.0.1".into())));
        *st.setup_token.lock().await = Some(auth::hash_key("test-setup-token"));
        let app = AxumRouter::new()
            .route("/admin/setup", axum::routing::post(admin_setup))
            .with_state(st.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/admin/setup", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        for token in ["", "wrong"] {
            let response = client
                .post(&url)
                .header("x-fetchira-setup-token", token)
                .json(&json!({"password":"bootstrap-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(stored_admin_hash(&home).is_none());
        }
        std::fs::remove_dir_all(&home).unwrap();
        let response = client
            .post(&url)
            .header("x-fetchira-setup-token", "test-setup-token")
            .json(&json!({"password":"bootstrap-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(st.setup_token.lock().await.is_some());
        std::fs::create_dir_all(&home).unwrap();
        let response = client
            .post(&url)
            .header("x-fetchira-setup-token", "test-setup-token")
            .json(&json!({"password":"bootstrap-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(auth::verify_password(
            "bootstrap-password",
            &stored_admin_hash(&home).unwrap()
        ));
        assert!(st.setup_token.lock().await.is_none());
        std::fs::remove_file(home.join("admin-password")).unwrap();
        assert_eq!(
            client
                .post(&url)
                .header("x-fetchira-setup-token", "test-setup-token")
                .json(&json!({"password":"bootstrap-password"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        task.abort();
        let _ = std::fs::remove_dir_all(home);
    }
}

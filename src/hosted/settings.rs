use super::*;
use crate::providers::ProviderKind;
use axum::http::HeaderMap;

const COOKIE: &str = "__Host-fetchira_settings";
fn cookie_name(st: &HostedState) -> String {
    st.worker
        .as_ref()
        .map(|w| crate::gateway::proxy::settings_cookie(&w.tenant))
        .unwrap_or_else(|| COOKIE.into())
}

const TTL: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct Records {
    links: HashMap<String, Link>,
    sessions: HashMap<String, Session>,
}

struct Link {
    provider: Option<ProviderKind>,
    expires: Instant,
}

struct Session {
    csrf: String,
    link: Link,
    expires: Instant,
}

impl Records {
    fn prune(&mut self) {
        let now = Instant::now();
        self.links.retain(|_, link| link.expires > now);
        self.sessions.retain(|_, session| session.expires > now);
    }
}

#[derive(Clone)]
pub(crate) struct Context {
    state: HostedState,
    allowed: bool,
}

impl Context {
    pub(super) fn new(state: HostedState, allowed: bool) -> Self {
        Self { state, allowed }
    }

    pub(crate) async fn create(
        &self,
        provider: Option<ProviderKind>,
    ) -> Result<String, &'static str> {
        if !self.allowed || self.state.identity.is_some() {
            return Err("Ask the instance owner to configure provider credentials.");
        }
        let origin =
            self.state.public_url.as_ref().ok_or(
                "Settings links need FETCHIRA_PUBLIC_URL configured by the instance owner.",
            )?;
        if provider.is_some_and(|provider| !provider.takes_key()) {
            return Err("Choose an API-key provider.");
        }
        let token = random();
        let mut records = self.state.settings.lock().await;
        records.prune();
        if records.links.len() >= 1000 {
            return Err("Settings links are busy; try again later.");
        }
        records.links.insert(
            auth::hash_key(&token),
            Link {
                provider,
                expires: Instant::now() + TTL,
            },
        );
        Ok(format!(
            "{}{}/settings#{token}",
            origin.origin().ascii_serialization(),
            self.state
                .worker
                .as_ref()
                .map(|w| format!("/t/{}", w.tenant))
                .unwrap_or_default()
        ))
    }
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(super) fn routes() -> AxumRouter<HostedState> {
    AxumRouter::new()
        .route("/settings", get(page))
        .route("/settings/script.js", get(script))
        .route("/settings/exchange", axum::routing::post(exchange))
        .route("/settings/key", axum::routing::post(save))
        .route("/settings/export", axum::routing::post(export))
        .layer(middleware::from_fn(headers))
}

async fn headers(req: Request<axum::body::Body>, next: Next) -> Response {
    let mut response = next.run(req).await;
    for (name, value) in [
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("content-security-policy", "default-src 'none'; script-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
    ] {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn page(State(st): State<HostedState>) -> Response {
    if st.identity.is_some() || st.public_url.is_none() {
        return (StatusCode::NOT_FOUND, "Settings links are unavailable.").into_response();
    }
    let options = ProviderKind::all()
        .iter()
        .filter(|p| p.takes_key())
        .map(|p| format!("<option value=\"{0}\">{0}</option>", p.as_str()))
        .collect::<String>();
    let prefix = st
        .worker
        .as_ref()
        .map(|w| format!("/t/{}", w.tenant))
        .unwrap_or_default();
    let export = if st.worker.is_some() {
        "<section id=\"export\" hidden><h2>Export</h2><p>Download your configuration and workload state. Sessions and access tokens are excluded.</p><label><input id=\"include-credentials\" type=\"checkbox\">Include provider credentials</label><p><button id=\"download\" type=\"button\">Download export</button></p></section>"
    } else {
        ""
    };
    axum::response::Html(format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Provider settings</title><script src=\"{prefix}/settings/script.js\" defer></script><body><h1>Provider settings</h1><p id=\"status\">Click to open your settings link.</p><button id=\"open\" type=\"button\">Open settings</button><form id=\"credentials\" hidden><label>Provider <select id=\"provider\">{options}</select></label><p><label>Account label (optional; use an existing label to replace its key) <input id=\"label\"></label></p><p><label>API key <input id=\"key\" type=\"password\" required autocomplete=\"off\"></label></p><button>Save credentials</button></form>{export}</body></html>")).into_response()
}

async fn script(State(st): State<HostedState>) -> Response {
    if st.identity.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    (
        [("content-type", "text/javascript; charset=utf-8")],
        include_str!("../../webui/hosted/settings.js"),
    )
        .into_response()
}

fn browser_origin(st: &HostedState, headers: &HeaderMap) -> Result<(), &'static str> {
    let origin = st
        .public_url
        .as_ref()
        .map(|url| url.origin().ascii_serialization());
    let mut origins = headers.get_all("origin").iter();
    if origin.is_none()
        || origins.next().and_then(|v| v.to_str().ok()) != origin.as_deref()
        || origins.next().is_some()
        || headers.contains_key("authorization")
    {
        return Err("Settings request rejected.");
    }
    Ok(())
}

fn browser_session(st: &HostedState, headers: &HeaderMap) -> Result<String, &'static str> {
    browser_origin(st, headers)?;
    crate::gateway::cookie(headers, &cookie_name(st))
        .map(|token| auth::hash_key(&token))
        .ok_or("Settings session required.")
}

fn valid_csrf(session: &Session, headers: &HeaderMap) -> bool {
    session.expires > Instant::now()
        && headers
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|csrf| auth::constant_time_eq(&session.csrf, &auth::hash_key(csrf)))
}

#[derive(serde::Deserialize)]
struct Exchange {
    token: String,
}

async fn exchange(
    State(st): State<HostedState>,
    headers: HeaderMap,
    Json(input): Json<Exchange>,
) -> Response {
    if st.identity.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if browser_origin(&st, &headers).is_err() || input.token.len() > 128 {
        return (StatusCode::FORBIDDEN, "Settings request rejected.").into_response();
    }
    let mut records = st.settings.lock().await;
    records.prune();
    if records.sessions.len() >= 1000 {
        return (StatusCode::TOO_MANY_REQUESTS, "Try again later.").into_response();
    }
    let Some(link) = records.links.remove(&auth::hash_key(&input.token)) else {
        return (
            StatusCode::FORBIDDEN,
            "Settings link expired or already used.",
        )
            .into_response();
    };
    let provider = link.provider.map(|provider| provider.as_str());
    let cookie = random();
    let csrf = random();
    records.sessions.insert(
        auth::hash_key(&cookie),
        Session {
            csrf: auth::hash_key(&csrf),
            expires: link.expires,
            link,
        },
    );
    let mut response = Json(json!({"provider":provider,"csrf":csrf})).into_response();
    response.headers_mut().insert(
        "set-cookie",
        format!(
            "{}={cookie}; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=300",
            cookie_name(&st)
        )
        .parse()
        .unwrap(),
    );
    response
}

#[derive(serde::Deserialize)]
struct Key {
    provider: ProviderKind,
    key: String,
    label: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    include_credentials: bool,
}

fn fresh_export(export_only: bool, context: &crate::gateway::proxy::Context) -> bool {
    export_only
        && context.role == "owner"
        && context
            .scopes
            .iter()
            .any(|scope| scope == crate::gateway::proxy::EXPORT_SCOPE)
}

async fn export(
    State(st): State<HostedState>,
    context: Option<axum::Extension<crate::gateway::proxy::Context>>,
    mut headers: HeaderMap,
    axum::Form(input): axum::Form<ExportForm>,
) -> Response {
    if st.worker.is_none() || st.identity.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if config::export_worker() {
        if browser_origin(&st, &headers).is_err()
            || !context.is_some_and(|context| fresh_export(true, &context))
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        return super::export::download(
            st,
            super::export::Options {
                include_credentials: input.include_credentials,
            },
        )
        .await;
    }
    if context.is_some_and(|context| {
        context
            .scopes
            .iter()
            .any(|scope| scope == crate::gateway::proxy::EXPORT_SCOPE)
    }) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let id = match browser_session(&st, &headers) {
        Ok(id) => id,
        Err(message) => return (StatusCode::FORBIDDEN, message).into_response(),
    };
    if let Ok(csrf) = input.csrf.parse() {
        headers.insert("x-csrf-token", csrf);
    }
    let mut records = st.settings.lock().await;
    if !records
        .sessions
        .get(&id)
        .is_some_and(|session| valid_csrf(session, &headers))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    records.sessions.remove(&id);
    drop(records);
    super::export::download(
        st,
        super::export::Options {
            include_credentials: input.include_credentials,
        },
    )
    .await
}

async fn save(
    State(st): State<HostedState>,
    headers: HeaderMap,
    Json(input): Json<Key>,
) -> Response {
    if st.identity.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let id = match browser_session(&st, &headers) {
        Ok(id) => id,
        Err(message) => return (StatusCode::FORBIDDEN, message).into_response(),
    };
    let mut records = st.settings.lock().await;
    records.prune();
    let valid = records.sessions.get(&id).is_some_and(|session| {
        valid_csrf(session, &headers)
            && session
                .link
                .provider
                .is_none_or(|provider| provider == input.provider)
    });
    if !valid
        || !input.provider.takes_key()
        || input.key.trim().is_empty()
        || input.key.len() > 16384
        || input.label.as_ref().is_some_and(|label| label.len() > 80)
    {
        return (StatusCode::FORBIDDEN, "Settings request rejected.").into_response();
    }
    records.sessions.remove(&id);
    drop(records);
    let response = save_provider_key(
        &st,
        ProviderKeyRequest {
            provider: input.provider,
            label: input.label,
            key: Some(input.key),
            proxy: None,
        },
        true,
    )
    .await;
    if response.status().is_success() {
        response
    } else {
        (response.status(), "Unable to save credentials. Request a new settings link and check the provider and account label.").into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_assertion_requires_owner_and_internal_scope() {
        let mut context: crate::gateway::proxy::Context = serde_json::from_value(json!({
            "tenant":"tenant", "subject":"owner", "role":"owner", "scopes":["accounts:manage"],
            "generation":0, "request_id":"a".repeat(32), "expires":i64::MAX,
            "credential":"", "tenant_concurrency_limit":2
        }))
        .unwrap();
        assert!(!fresh_export(true, &context));
        context
            .scopes
            .push(crate::gateway::proxy::EXPORT_SCOPE.into());
        assert!(fresh_export(true, &context));
        assert!(!fresh_export(false, &context));
        context.role = "member".into();
        assert!(!fresh_export(true, &context));
    }

    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;

    async fn state() -> HostedState {
        let mut st =
            crate::hosted::tests::test_state(crate::hosted::tests::fresh_store("settings").await);
        st.public_url = Some(reqwest::Url::parse("https://settings.example").unwrap());
        st
    }

    fn app(st: &HostedState) -> AxumRouter {
        routes()
            .route("/admin/providers", get(admin_providers))
            .with_state(st.clone())
    }

    async fn browser(st: &HostedState) -> (String, String) {
        let response = app(st)
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'") && !csp.contains("unsafe-inline"));
        assert!(!response.headers().contains_key("set-cookie"));
        (String::new(), String::new())
    }

    async fn exchanged(response: Response) -> (String, String) {
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .to_string();
        for flag in ["__Host-", "Secure", "HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(cookie.contains(flag));
        }
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        (
            cookie.split(';').next().unwrap().to_string(),
            body["csrf"].as_str().unwrap().to_string(),
        )
    }

    fn post(
        path: &str,
        cookie: &str,
        csrf: &str,
        origin: &str,
        data: serde_json::Value,
    ) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("cookie", cookie)
            .header("x-csrf-token", csrf)
            .header("origin", origin)
            .header(
                "content-type",
                if path == "/settings/export" {
                    "application/x-www-form-urlencoded"
                } else {
                    "application/json"
                },
            )
            .body(Body::from(if path == "/settings/export" {
                format!("csrf={csrf}&include_credentials=false")
            } else {
                data.to_string()
            }))
            .unwrap()
    }

    async fn link(st: &HostedState, provider: Option<ProviderKind>) -> String {
        Context::new(st.clone(), true)
            .create(provider)
            .await
            .unwrap()
            .split('#')
            .nth(1)
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn export_requires_worker_settings_session_and_exact_origin() {
        let mut st = state().await;
        st.worker = Some(crate::gateway::proxy::Worker {
            tenant: "tenant".into(),
            socket: PathBuf::from("/unused"),
            gateway_uid: 0,
        });
        let token = link(&st, None).await;
        let response = app(&st)
            .oneshot(post(
                "/settings/exchange",
                "",
                "",
                "https://settings.example",
                json!({"token":token}),
            ))
            .await
            .unwrap();
        let (cookie, csrf) = exchanged(response).await;
        for (cookie, csrf, origin) in [
            (cookie.as_str(), csrf.as_str(), "https://other.example"),
            (cookie.as_str(), "wrong", "https://settings.example"),
            (
                "__Host-fetchira_settings_other=wrong",
                csrf.as_str(),
                "https://settings.example",
            ),
        ] {
            assert_eq!(
                app(&st)
                    .oneshot(post("/settings/export", cookie, csrf, origin, json!({})))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let mut scoped = post(
            "/settings/export",
            &cookie,
            &csrf,
            "https://settings.example",
            json!({}),
        );
        scoped.extensions_mut().insert(
            serde_json::from_value::<crate::gateway::proxy::Context>(json!({
                "tenant":"tenant", "subject":"owner", "role":"owner",
                "scopes":["accounts:manage", crate::gateway::proxy::EXPORT_SCOPE],
                "generation":0, "request_id":"a".repeat(32), "expires":i64::MAX,
                "credential":"", "tenant_concurrency_limit":2
            }))
            .unwrap(),
        );
        assert_eq!(
            app(&st).oneshot(scoped).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        st.worker = None;
        assert_eq!(
            app(&st)
                .oneshot(post(
                    "/settings/export",
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    json!({})
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn settings_save_uses_encrypted_storage_and_is_single_use() {
        let _guard = crate::secrets::env_lock();
        std::env::set_var("FETCHIRA_MASTER_KEY", "settings-test-master");
        let mut st = state().await;
        st.home = std::env::temp_dir().join(format!("settings-home-{}", random()));
        std::fs::create_dir_all(&st.home).unwrap();
        let log_path = st.home.join("test.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || log.try_clone().unwrap())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        for secret in ["settings-first-secret", "settings-replacement-secret"] {
            let token = link(&st, Some(ProviderKind::Exa)).await;
            let (cookie, csrf) = browser(&st).await;
            let response = app(&st)
                .oneshot(post(
                    "/settings/exchange",
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    json!({"token":token}),
                ))
                .await
                .unwrap();
            let (cookie, csrf) = exchanged(response).await;
            let request = || {
                post(
                    "/settings/key",
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    json!({"provider":"exa","key":secret,"label":"settings-account"}),
                )
            };
            assert_eq!(
                app(&st).oneshot(request()).await.unwrap().status(),
                StatusCode::OK
            );
            assert_eq!(
                app(&st).oneshot(request()).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
            let text = std::fs::read_to_string(st.home.join("fetchira.toml")).unwrap();
            assert!(!text.contains(secret) && !text.contains(&token));
            let logs = std::fs::read_to_string(&log_path).unwrap();
            assert!(!logs.contains(secret) && !logs.contains(&token));
            let cfg = config::load_hosted(&st.home.join("fetchira.toml")).unwrap();
            let account = cfg
                .accounts
                .iter()
                .find(|a| a.label == "settings-account")
                .unwrap();
            assert_eq!(
                config::resolve_secret(account.api_key.as_deref().unwrap()).unwrap(),
                secret
            );
        }
        std::fs::remove_dir_all(&st.home).unwrap();
        std::env::remove_var("FETCHIRA_MASTER_KEY");
    }

    #[tokio::test]
    async fn settings_creation_permissions_and_configuration() {
        use tracing_subscriber::prelude::*;
        let st = state().await;
        let log_path = std::env::temp_dir().join(format!("settings-transport-{}.log", random()));
        let log = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                "trace,rmcp=trace,rmcp::service=trace",
            ))
            .with(tracing_subscriber::filter::filter_fn(
                crate::log_event_enabled,
            ))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || log.try_clone().unwrap()),
            );
        let _subscriber = tracing::subscriber::set_default(subscriber);
        tracing::debug!("settings debug capture active");
        tracing::debug!(target: "rmcp::service", "settings filtered debug");
        tracing::trace!(target: "rmcp::service", "settings filtered trace");
        let captured = std::fs::read_to_string(&log_path).unwrap();
        assert!(captured.contains("settings debug capture active"));
        assert!(!captured.contains("settings filtered"));
        for scopes in [
            vec!["*".to_string()],
            vec!["accounts:manage".to_string()],
            vec!["mcp".to_string()],
        ] {
            let mut key = auth::generate_key(
                format!("settings-{}", st.settings.lock().await.links.len()),
                [auth::Scope::Mcp],
            )
            .unwrap();
            key.scopes = scopes.clone();
            if !key
                .scopes
                .iter()
                .any(|scope| scope == "*" || scope == "mcp")
            {
                key.scopes.push("mcp".to_string());
            }
            st.store.save_api_key(&key, "settings").await.unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                format!("Bearer {}", key.plaintext).parse().unwrap(),
            );
            let caller = oauth::resolve_caller(&st, &headers, auth::Scope::Mcp)
                .await
                .unwrap();
            let allowed = auth::has_scope(&caller.scopes, auth::Scope::AccountsManage);
            let router = st.router.clone();
            let service = StreamableHttpService::new(
                move || Ok(Fetchira::new_shared(router.clone())),
                Arc::new(LocalSessionManager::default()),
                mcp_http_config(CancellationToken::new(), st.public_url.as_ref()),
            );
            let app = AxumRouter::new()
                .route_service("/mcp/directory/openai", service.clone())
                .route_service("/mcp", service)
                .layer(middleware::from_fn_with_state(st.clone(), authenticate))
                .with_state(st.clone());
            let response = app.clone().oneshot(Request::builder().method("POST").uri("/mcp").header("host", "settings.example").header("user-agent", "openai-mcp/1.0.0").header("authorization", format!("Bearer {}", key.plaintext)).header("accept", "application/json, text/event-stream").header("content-type", "application/json").body(Body::from(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"setup","arguments":{}}}).to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = String::from_utf8(
                to_bytes(response.into_body(), 100000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(!body.contains("tool is not available"));
            assert_eq!(body.contains("/settings#"), allowed);
            if allowed {
                let token = body
                    .split("/settings#")
                    .nth(1)
                    .unwrap()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect::<String>();
                assert!(!token.is_empty());
                let logs = std::fs::read_to_string(&log_path).unwrap();
                assert!(!logs.contains(&token));
                assert!(!logs.contains("/settings#"));
                let requests = st.store.recent_requests(None, 100).await.unwrap();
                assert!(!serde_json::to_string(&requests).unwrap().contains(&token));
                assert!(st.store.recent_debug(10).await.unwrap().is_empty());
                assert!(st.store.recent_routes(10).await.unwrap().is_empty());
            }
            let response = app.clone().oneshot(Request::builder().method("POST").uri("/mcp/directory/openai").header("host", "settings.example").header("user-agent", "openai-mcp/1.0.0").header("authorization", format!("Bearer {}", key.plaintext)).header("accept", "application/json, text/event-stream").header("content-type", "application/json").body(Body::from(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"setup","arguments":{}}}).to_string())).unwrap()).await.unwrap();
            let body = String::from_utf8(
                to_bytes(response.into_body(), 100000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.contains("tool is not available"));

            let result = Context::new(st.clone(), allowed).create(None).await;
            assert_eq!(result.is_ok(), allowed);
            if !allowed {
                assert!(result.unwrap_err().contains("instance owner"));
            }
        }
        assert!(Context::new(st.clone(), true)
            .create(Some(ProviderKind::GrokWeb))
            .await
            .is_err());
        let mut st = st;
        st.public_url = None;
        assert!(Context::new(st, true)
            .create(None)
            .await
            .unwrap_err()
            .contains("FETCHIRA_PUBLIC_URL"));
    }

    #[tokio::test]
    async fn settings_exchange_is_atomic_single_use_and_get_is_safe() {
        let st = state().await;
        let token = link(&st, Some(ProviderKind::Exa)).await;
        let (cookie, csrf) = browser(&st).await;
        let (other, other_csrf) = browser(&st).await;
        for _ in 0..1001 {
            browser(&st).await;
        }
        assert!(st.settings.lock().await.sessions.is_empty());
        assert!(st
            .settings
            .lock()
            .await
            .links
            .contains_key(&auth::hash_key(&token)));
        assert!(!st.settings.lock().await.links.contains_key(&token));
        let request = |c: &str, s: &str| {
            post(
                "/settings/exchange",
                c,
                s,
                "https://settings.example",
                json!({"token":token}),
            )
        };
        let (a, b) = tokio::join!(
            app(&st).oneshot(request(&cookie, &csrf)),
            app(&st).oneshot(request(&other, &other_csrf))
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            [a.status(), b.status()]
                .iter()
                .filter(|s| **s == StatusCode::OK)
                .count(),
            1
        );
        assert_eq!(
            app(&st)
                .oneshot(request(&cookie, &csrf))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let winner = if a.status() == StatusCode::OK { a } else { b };
        let (cookie, _) = exchanged(winner).await;
        let response = app(&st)
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!response.headers().contains_key("set-cookie"));
        assert!(st
            .settings
            .lock()
            .await
            .sessions
            .contains_key(&auth::hash_key(cookie.split_once('=').unwrap().1)));
        assert!(cookie.starts_with("__Host-"));
        let response = app(&st)
            .oneshot(
                Request::builder()
                    .uri("/admin/providers")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let snapshot = std::env::temp_dir().join(format!("settings-snapshot-{}.db", random()));
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot.to_str().unwrap())
            .execute(st.store.pool())
            .await
            .unwrap();
        let bytes = std::fs::read(&snapshot).unwrap();
        assert!(!bytes
            .windows(token.len())
            .any(|bytes| bytes == token.as_bytes()));
        std::fs::remove_file(snapshot).unwrap();
    }

    #[tokio::test]
    async fn settings_origin_csrf_expiry_and_provider_scope() {
        let st = state().await;
        let token = link(&st, Some(ProviderKind::Exa)).await;
        let (cookie, csrf) = browser(&st).await;
        let (_, foreign_csrf) = browser(&st).await;
        for (origin, supplied) in [("https://evil.example", csrf.as_str())] {
            assert_eq!(
                app(&st)
                    .oneshot(post(
                        "/settings/exchange",
                        &cookie,
                        supplied,
                        origin,
                        json!({"token":token})
                    ))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let response = app(&st)
            .oneshot(post(
                "/settings/exchange",
                &cookie,
                &csrf,
                "https://settings.example",
                json!({"token":token}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (cookie, csrf) = exchanged(response).await;
        for (origin, supplied, provider) in [
            ("https://evil.example", csrf.as_str(), "exa"),
            ("https://settings.example", "", "exa"),
            ("https://settings.example", foreign_csrf.as_str(), "exa"),
            ("https://settings.example", csrf.as_str(), "tavily"),
        ] {
            assert_eq!(
                app(&st)
                    .oneshot(post(
                        "/settings/key",
                        &cookie,
                        supplied,
                        origin,
                        json!({"provider":provider,"key":"secret"})
                    ))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let id = auth::hash_key(cookie.split_once('=').unwrap().1);
        st.settings
            .lock()
            .await
            .sessions
            .get_mut(&id)
            .unwrap()
            .expires = Instant::now() - Duration::from_secs(1);
        assert_eq!(
            app(&st)
                .oneshot(post(
                    "/settings/key",
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    json!({"provider":"exa","key":"secret"})
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let token = link(&st, None).await;
        st.settings
            .lock()
            .await
            .links
            .get_mut(&auth::hash_key(&token))
            .unwrap()
            .expires = Instant::now() - Duration::from_secs(1);
        let (cookie, csrf) = browser(&st).await;
        assert_eq!(
            app(&st)
                .oneshot(post(
                    "/settings/exchange",
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    json!({"token":token})
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    #[tokio::test]
    async fn settings_mutations_reject_invalid_origins_and_sizes() {
        let st = state().await;
        let token = link(&st, None).await;
        let response = app(&st)
            .oneshot(post(
                "/settings/exchange",
                "",
                "",
                "https://settings.example",
                json!({"token":token}),
            ))
            .await
            .unwrap();
        let (cookie, csrf) = exchanged(response).await;
        for (path, data) in [
            ("/settings/exchange", json!({"token":token})),
            ("/settings/key", json!({"provider":"exa","key":"secret"})),
        ] {
            for origin in [None, Some("null"), Some("duplicate")] {
                let mut request = post(
                    path,
                    &cookie,
                    &csrf,
                    "https://settings.example",
                    data.clone(),
                );
                request.headers_mut().remove("origin");
                if let Some(origin) = origin {
                    if origin == "duplicate" {
                        request
                            .headers_mut()
                            .append("origin", "https://settings.example".parse().unwrap());
                        request
                            .headers_mut()
                            .append("origin", "https://settings.example".parse().unwrap());
                    } else {
                        request
                            .headers_mut()
                            .insert("origin", origin.parse().unwrap());
                    }
                }
                assert_eq!(
                    app(&st).oneshot(request).await.unwrap().status(),
                    StatusCode::FORBIDDEN
                );
            }
        }
        for (path, data) in [
            ("/settings/exchange", json!({"token":"x".repeat(129)})),
            (
                "/settings/key",
                json!({"provider":"exa","key":"secret","label":"x".repeat(81)}),
            ),
            (
                "/settings/key",
                json!({"provider":"exa","key":"x".repeat(16385)}),
            ),
        ] {
            assert_eq!(
                app(&st)
                    .oneshot(post(path, &cookie, &csrf, "https://settings.example", data))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn replacement_revives_rejected_account_and_rejects_duplicate_keys() {
        use crate::config::Reset;
        use crate::providers::{Capability, Input, Provider};
        use crate::router::{Bucket, Conn, Router};
        use wiremock::{
            matchers::{header, path},
            Mock, MockServer, ResponseTemplate,
        };
        let _guard = crate::secrets::env_lock();
        std::env::set_var("FETCHIRA_MASTER_KEY", "replacement-test-master");
        let mut st = state().await;
        st.home = std::env::temp_dir().join(format!("replacement-home-{}", random()));
        std::fs::create_dir_all(&st.home).unwrap();
        let server = MockServer::start().await;
        Mock::given(path("/search"))
            .and(header("x-api-key", "old-key"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(path("/search"))
            .and(header("x-api-key", "new-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[]})))
            .expect(1)
            .mount(&server)
            .await;
        let request = |label: &str, key: &str| ProviderKeyRequest {
            provider: ProviderKind::Exa,
            label: Some(label.into()),
            key: Some(key.into()),
            proxy: None,
        };
        assert_eq!(
            save_provider_key(&st, request("account", "old-key"), false)
                .await
                .status(),
            StatusCode::OK
        );
        let router = |key: &str| {
            Router::from_parts(
                vec![Bucket {
                    provider: Provider::with_base(ProviderKind::Exa, server.uri()),
                    conn: Conn::Api(reqwest::Client::new()),
                    key: key.into(),
                    label: "account".into(),
                    quota: 100,
                    reset: Reset::Monthly,
                    dr_quota: 100,
                    dr_reset: Reset::Monthly,
                    pinned: true,
                    dr_pinned: true,
                    proxy: None,
                }],
                st.store.clone(),
            )
        };
        let input = Input {
            query: Some("test".into()),
            ..Default::default()
        };
        assert!(st
            .store
            .reserve("exa", "account", 100, "history", 7, None)
            .await
            .unwrap());
        let old = router("old-key");
        assert!(old
            .call(Capability::Search, &input, Some(ProviderKind::Exa))
            .await
            .is_err());
        assert!(st
            .store
            .cooldown_remaining("account#rejected")
            .await
            .unwrap()
            .is_some());
        let history: i64 = sqlx::query_scalar("SELECT SUM(used) FROM usage")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(
            save_provider_key(&st, request("account", "new-key"), true)
                .await
                .status(),
            StatusCode::OK
        );
        let after: i64 = sqlx::query_scalar("SELECT SUM(used) FROM usage")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(history, after);
        assert!(st
            .store
            .cooldown_remaining("account#rejected")
            .await
            .unwrap()
            .is_none());
        assert!(router("new-key")
            .call(Capability::Search, &input, Some(ProviderKind::Exa))
            .await
            .is_ok());
        assert_eq!(
            save_provider_key(&st, request("other", "other-key"), false)
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            save_provider_key(&st, request("account", "other-key"), true)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let cfg = config::load_hosted(&st.home.join("fetchira.toml")).unwrap();
        assert_eq!(
            config::resolve_secret(
                cfg.accounts
                    .iter()
                    .find(|a| a.label == "account")
                    .unwrap()
                    .api_key
                    .as_deref()
                    .unwrap()
            )
            .unwrap(),
            "new-key"
        );
        std::fs::remove_dir_all(&st.home).unwrap();
        std::env::remove_var("FETCHIRA_MASTER_KEY");
    }
}

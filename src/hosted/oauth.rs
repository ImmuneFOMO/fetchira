use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{DefaultBodyLimit, Form, Query, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router as AxumRouter,
};
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;

use super::{
    admin_hash, admin_token, cookie_value, issue_admin_session, require_admin, HostedState,
};
use crate::auth;

const SCOPES: [&str; 1] = ["mcp"];
const ALLOWED_SCOPES: [&str; 2] = ["mcp", "accounts:manage"];
const OWNER: &str = "owner";
const BODY_LIMIT: usize = 16 * 1024;

pub(super) struct OAuthState {
    public: String,
    clients: tokio::sync::Mutex<HashMap<String, (Instant, Instant, Client)>>,
    hosts: tokio::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>>,
    registrations: tokio::sync::Mutex<(Instant, f64)>,
    refreshes: tokio::sync::Mutex<HashMap<String, (Instant, u32)>>,
    fetches: tokio::sync::Semaphore,
}

impl OAuthState {
    pub(super) fn new(public: String) -> Self {
        Self {
            public,
            clients: Default::default(),
            hosts: Default::default(),
            registrations: tokio::sync::Mutex::new((Instant::now(), 30.0)),
            refreshes: Default::default(),
            fetches: tokio::sync::Semaphore::new(8),
        }
    }
    fn resource(&self) -> String {
        format!("{}/mcp", self.public)
    }
    fn target(&self, resource: Option<&str>) -> Option<String> {
        ["/mcp", "/mcp/directory/anthropic", "/mcp/directory/openai"]
            .into_iter()
            .map(|path| format!("{}{path}", self.public))
            .find(|target| resource.is_none_or(|raw| resource_matches(raw, target)))
    }
}

pub(super) fn routes(enabled: bool) -> AxumRouter<HostedState> {
    if !enabled {
        return AxumRouter::new();
    }
    AxumRouter::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp/directory/anthropic",
            get(resource_metadata).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp/directory/openai",
            get(resource_metadata).options(preflight),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata).options(preflight),
        )
        .route("/oauth/register", post(register).options(preflight))
        .route("/oauth/authorize", get(authorize).post(consent))
        .route("/oauth/token", post(token).options(preflight))
        .route("/oauth/revoke", post(revoke).options(preflight))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(endpoint_headers))
}

async fn preflight() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn endpoint_headers(req: Request<axum::body::Body>, next: Next) -> Response {
    if req.uri().to_string().len() > BODY_LIMIT {
        return error(StatusCode::URI_TOO_LONG, "invalid_request");
    }
    let public = req.uri().path() != "/oauth/authorize";
    if !public
        && req.method() == axum::http::Method::POST
        && req.headers().get_all("origin").iter().count() > 1
    {
        return error(StatusCode::FORBIDDEN, "invalid_request");
    }
    let mut response = no_store(next.run(req).await);
    if public {
        for (name, value) in [
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "GET, POST, OPTIONS"),
            (
                "access-control-allow-headers",
                "Content-Type, Authorization, MCP-Protocol-Version",
            ),
        ] {
            response
                .headers_mut()
                .insert(name, axum::http::HeaderValue::from_static(value));
        }
    }
    response
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static(
            "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
        .headers_mut()
        .insert("pragma", axum::http::HeaderValue::from_static("no-cache"));
    response
}

fn error(status: StatusCode, code: &str) -> Response {
    no_store((status, Json(json!({"error":code}))).into_response())
}

fn internal(_: impl std::fmt::Display) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "server_error")
}

async fn resource_metadata(State(st): State<HostedState>, uri: axum::http::Uri) -> Response {
    let Some(oauth) = &st.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = uri
        .path()
        .strip_prefix("/.well-known/oauth-protected-resource")
        .filter(|p| !p.is_empty())
        .unwrap_or("/mcp");
    no_store(Json(json!({"resource":format!("{}{path}", oauth.public),"authorization_servers":[oauth.public],"bearer_methods_supported":["header"],"scopes_supported":SCOPES,"resource_name":"Fetchira"})).into_response())
}

async fn server_metadata(State(st): State<HostedState>) -> Response {
    let Some(oauth) = &st.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    no_store(Json(json!({"issuer":oauth.public,"authorization_endpoint":format!("{}/oauth/authorize",oauth.public),"token_endpoint":format!("{}/oauth/token",oauth.public),"registration_endpoint":format!("{}/oauth/register",oauth.public),"revocation_endpoint":format!("{}/oauth/revoke",oauth.public),"response_types_supported":["code"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],"revocation_endpoint_auth_methods_supported":["none"],"client_id_metadata_document_supported":true,"authorization_response_iss_parameter_supported":true,"scopes_supported":SCOPES})).into_response())
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Clone, Deserialize, Serialize)]
struct Client {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_name: String,
    redirect_uris: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
}

fn redirect_uri(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    if raw.len() > 2048
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" && url.host_str().is_some()
            || url.scheme() == "http" && loopback(&url)
            || native_scheme(url.scheme()) && url.path().starts_with('/'))
    {
        return None;
    }
    Some(url)
}

fn native_scheme(scheme: &str) -> bool {
    scheme.contains('.') || matches!(scheme, "cursor" | "vscode" | "vscode-insiders")
}

fn resource_matches(raw: &str, expected: &str) -> bool {
    fn parts(raw: &str) -> Option<(&str, &str, &str)> {
        let (scheme, rest) = raw.split_once("://")?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        Some((scheme, &rest[..end], &rest[end..]))
    }
    match (parts(raw), parts(expected)) {
        (Some((a, b, c)), Some((x, y, z))) => {
            a.eq_ignore_ascii_case(x) && b.eq_ignore_ascii_case(y) && c == z
        }
        _ => false,
    }
}

fn clean_name(client: &mut Client) {
    client.client_name.retain(|c| !c.is_control() && !matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'));
}

fn loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn redirect_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Some(a), Some(b)) = (redirect_uri(registered), redirect_uri(requested)) else {
        return false;
    };
    if !registered.starts_with("http://")
        || !requested.starts_with("http://")
        || a.scheme() != "http"
        || b.scheme() != "http"
        || !loopback(&a)
        || !loopback(&b)
    {
        return false;
    }
    fn without_port(raw: &str) -> String {
        let tail = &raw[7..];
        let end = tail.find(['/', '?']).unwrap_or(tail.len());
        let authority = &tail[..end];
        let host = authority
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority, |(host, _)| host);
        format!("http://{host}{}", &tail[end..])
    }
    without_port(registered) == without_port(requested)
}

fn valid_client(client: &Client) -> bool {
    client.client_name.len() <= 200
        && !client.redirect_uris.is_empty()
        && client.redirect_uris.len() <= 10
        && client
            .redirect_uris
            .iter()
            .all(|uri| redirect_uri(uri).is_some())
        && client
            .token_endpoint_auth_method
            .as_deref()
            .is_none_or(|method| method == "none")
        && client.grant_types.as_ref().is_none_or(|grants| {
            grants.iter().any(|grant| grant == "authorization_code")
                && grants
                    .iter()
                    .all(|grant| matches!(grant.as_str(), "authorization_code" | "refresh_token"))
        })
        && client
            .response_types
            .as_ref()
            .is_none_or(|types| types == &["code"])
}

async fn register(
    State(st): State<HostedState>,
    input: Result<Json<Client>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let mut client = match input {
        Ok(Json(client)) => client,
        Err(rejection) => {
            return error(
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    rejection.status()
                } else {
                    StatusCode::BAD_REQUEST
                },
                "invalid_client_metadata",
            )
        }
    };
    if client.redirect_uris.is_empty()
        || client
            .redirect_uris
            .iter()
            .any(|uri| redirect_uri(uri).is_none())
    {
        return error(StatusCode::BAD_REQUEST, "invalid_redirect_uri");
    }
    if !valid_client(&client) {
        return error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    }
    clean_name(&mut client);
    let Some(oauth) = &st.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    {
        let mut budget = oauth.registrations.lock().await;
        budget.1 = (budget.1 + budget.0.elapsed().as_secs_f64() * 2.0).min(30.0);
        budget.0 = Instant::now();
        if budget.1 < 1.0 {
            return error(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable");
        }
        budget.1 -= 1.0;
    }
    client.client_id = random();
    client.token_endpoint_auth_method = Some("none".into());
    let result = async {
        let mut tx = st.store.pool().begin().await?;
        let now = Utc::now().timestamp();
        sqlx::query("DELETE FROM oauth_client WHERE created_at < ? AND NOT EXISTS (SELECT 1 FROM oauth_grant g WHERE g.client_id=oauth_client.id)")
            .bind(now-3600).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM oauth_client WHERE id IN (SELECT c.id FROM oauth_client c WHERE NOT EXISTS (SELECT 1 FROM oauth_grant g WHERE g.client_id=c.id) ORDER BY c.last_used_at,c.created_at,c.rowid LIMIT MAX((SELECT COUNT(*) FROM oauth_client)-999,0))")
            .execute(&mut *tx).await?;
        let inserted = sqlx::query("INSERT INTO oauth_client (id,metadata,created_at,last_used_at) SELECT ?,?,?,? WHERE (SELECT COUNT(*) FROM oauth_client)<1000")
            .bind(&client.client_id).bind(serde_json::to_string(&client).map_err(|e| sqlx::Error::Protocol(e.to_string()))?).bind(now).bind(now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok::<_,sqlx::Error>(inserted)
    }.await;
    match result {
        Ok(1) => no_store((StatusCode::CREATED, Json(json!({"client_id":client.client_id,"client_name":client.client_name,"redirect_uris":client.redirect_uris,"token_endpoint_auth_method":"none","grant_types":["authorization_code","refresh_token"],"response_types":["code"]}))).into_response()),
        Ok(_) => error(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable"),
        Err(e) => internal(e),
    }
}

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    if crate::config::hosted_worker() && crate::invoke::blocked_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(matches!(a, 0 | 10 | 127)
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && (b == 168 || (b == 0 && c <= 2) || (b == 88 && c == 99)))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8))
                && s[0] != 0x2002
                && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

async fn fetch_client(id: &str) -> anyhow::Result<(Client, Duration)> {
    let url = reqwest::Url::parse(id)?;
    let test_loopback = cfg!(test) && loopback(&url);
    anyhow::ensure!(
        (url.scheme() == "https" || (test_loopback && url.scheme() == "http"))
            && url.host_str().is_some()
            && url.path() != "/"
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid client id"
    );
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("invalid port"))?;
    let addrs: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
    anyhow::ensure!(
        !addrs.is_empty()
            && addrs
                .iter()
                .all(|addr| public_ip(addr.ip()) || (test_loopback && addr.ip().is_loopback())),
        "non-public client id"
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .resolve_to_addrs(host, &addrs)
        .build()?;
    let mut response = client.get(url).send().await?;
    anyhow::ensure!(
        response.status() == StatusCode::OK
            && response
                .content_length()
                .is_none_or(|len| len <= BODY_LIMIT as u64),
        "invalid metadata response"
    );
    let mut ttl = 300;
    if let Some(control) = response
        .headers()
        .get("cache-control")
        .and_then(|header| header.to_str().ok())
    {
        for directive in control.split(',').map(str::trim) {
            if directive.eq_ignore_ascii_case("no-store")
                || directive.eq_ignore_ascii_case("no-cache")
            {
                ttl = 0;
                break;
            }
            if let Some((key, value)) = directive.split_once('=') {
                if key.eq_ignore_ascii_case("max-age") {
                    ttl = value.trim_matches('"').parse::<u64>().unwrap_or(0).min(300);
                }
            }
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(body.len() + chunk.len() <= BODY_LIMIT, "metadata too large");
        body.extend_from_slice(&chunk);
    }
    let mut client: Client = serde_json::from_slice(&body)?;
    anyhow::ensure!(
        client.client_id == id && !client.client_name.trim().is_empty() && valid_client(&client),
        "invalid client metadata"
    );
    clean_name(&mut client);
    Ok((client, Duration::from_secs(ttl)))
}

async fn find_client(st: &HostedState, id: &str) -> Result<Client, Box<Response>> {
    if id.len() > 2048 {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_client")));
    }
    if id.starts_with("https://") || (cfg!(test) && id.starts_with("http://")) {
        let Some(oauth) = &st.oauth else {
            return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
        };
        {
            let mut cache = oauth.clients.lock().await;
            cache.retain(|_, (expiry, _, _)| *expiry > Instant::now());
            if let Some((_, used, client)) = cache.get_mut(id) {
                *used = Instant::now();
                return Ok(client.clone());
            }
        }
        let host = reqwest::Url::parse(id)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_client"))?;
        let host_sem = {
            let mut hosts = oauth.hosts.lock().await;
            hosts.retain(|_, sem| sem.strong_count() > 0);
            let sem = hosts
                .get(&host)
                .and_then(std::sync::Weak::upgrade)
                .unwrap_or_else(|| Arc::new(tokio::sync::Semaphore::new(2)));
            hosts.insert(host, Arc::downgrade(&sem));
            sem
        };
        let _permit = tokio::time::timeout(Duration::from_millis(100), oauth.fetches.acquire())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"))?;
        let _host = tokio::time::timeout(Duration::from_millis(100), host_sem.acquire())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"))?;
        let (client, ttl) = tokio::time::timeout(Duration::from_secs(3), fetch_client(id))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_client"))?;
        if !ttl.is_zero() {
            let mut cache = oauth.clients.lock().await;
            if cache.len() >= 128 {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (_, used, _))| *used)
                    .map(|(id, _)| id.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                id.to_string(),
                (Instant::now() + ttl, Instant::now(), client.clone()),
            );
        }
        return Ok(client);
    }
    let row: Option<String> = sqlx::query_scalar("SELECT metadata FROM oauth_client WHERE id=?")
        .bind(id)
        .fetch_optional(st.store.pool())
        .await
        .map_err(internal)?;
    let mut client: Client = row
        .and_then(|metadata| serde_json::from_str(&metadata).ok())
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_client"))?;
    clean_name(&mut client);
    Ok(client)
}

#[derive(Deserialize, Serialize)]
struct Authorization {
    client_id: String,
    redirect_uri: String,
    #[serde(default)]
    response_type: String,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    scope: Option<String>,
    resource: Option<String>,
    state: Option<String>,
}

fn redirect(req: &Authorization, oauth: &OAuthState, name: &str, value: &str) -> Response {
    let Ok(mut uri) = reqwest::Url::parse(&req.redirect_uri) else {
        return page(StatusCode::BAD_REQUEST, "Invalid redirect URI".into());
    };
    {
        let mut query = uri.query_pairs_mut();
        query
            .append_pair(name, value)
            .append_pair("iss", &oauth.public);
        if let Some(state) = &req.state {
            query.append_pair("state", state);
        }
    }
    no_store(Redirect::to(uri.as_str()).into_response())
}

async fn authorization_error(
    st: &HostedState,
    req: &Authorization,
    oauth: &OAuthState,
    code: &str,
) -> Response {
    let approved: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM oauth_grant g JOIN api_key k ON k.id=g.id WHERE g.client_id=? AND g.subject=? AND g.resource=? AND g.expires_at>? AND k.revoked=0 AND (k.expires_at IS NULL OR julianday(k.expires_at)>julianday('now')))")
        .bind(&req.client_id).bind(OWNER).bind(oauth.target(req.resource.as_deref()).unwrap_or_else(|| oauth.resource())).bind(Utc::now().timestamp()).fetch_one(st.store.pool()).await.unwrap_or(false);
    let response = redirect(req, oauth, "error", code);
    if approved {
        return response;
    }
    let location = response
        .headers()
        .get("location")
        .and_then(|location| location.to_str().ok())
        .unwrap_or_default();
    let host = reqwest::Url::parse(&req.redirect_uri)
        .ok()
        .and_then(|uri| uri.host_str().map(str::to_string))
        .unwrap_or_else(|| "your application".into());
    page(
        StatusCode::BAD_REQUEST,
        format!(
            "<p>Authorization failed: {}.</p><p><a href=\"{}\">Continue to {}</a></p>",
            escape(code),
            escape(location),
            escape(&host)
        ),
    )
}

fn page(status: StatusCode, body: String) -> Response {
    let mut response = no_store((status,Html(format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Fetchira authorization</title><body><h1>Fetchira</h1>{body}</body></html>"))).into_response());
    response.headers_mut().insert(
        "x-frame-options",
        axum::http::HeaderValue::from_static("DENY"),
    );
    response.headers_mut().insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static(
            "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    response.headers_mut().insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response
}

fn escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn form(
    ticket: &str,
    csrf: &str,
    client: &Client,
    req: &Authorization,
    logged_in: bool,
    account: &str,
) -> Response {
    let callback = reqwest::Url::parse(&req.redirect_uri).ok();
    let host = callback
        .as_ref()
        .and_then(|uri| uri.host_str())
        .unwrap_or("native application");
    let client_host = reqwest::Url::parse(&client.client_id)
        .ok()
        .and_then(|uri| uri.host_str().map(str::to_string));
    let name = if client.client_name.is_empty() {
        client_host.as_deref().unwrap_or(host)
    } else {
        &client.client_name
    };
    let source = client_host
        .as_ref()
        .map(|host| format!("<p>Client identity: {}</p>", escape(host)))
        .unwrap_or_default();
    let warning = if callback.as_ref().is_some_and(loopback) {
        "<p>Warning: this callback runs on your computer. Approve only if you started this connection in a local application.</p>"
    } else {
        ""
    };
    let elevated = if req.scope.as_deref().is_some_and(|scope| {
        scope
            .split_whitespace()
            .any(|scope| scope == "accounts:manage")
    }) {
        "<p>Warning: this client can replace provider credentials and delete provider accounts. Select Deny if you do not want to grant this access.</p>"
    } else {
        ""
    };
    let account = if account.is_empty() {
        String::new()
    } else {
        format!("<p>{}</p>", escape(account))
    };
    let fields = if logged_in {
        "<button name=\"action\" value=\"approve\">Approve</button> <button name=\"action\" value=\"deny\">Deny</button>"
    } else {
        "<label>Admin password <input name=\"password\" type=\"password\" required autocomplete=\"current-password\" maxlength=\"1024\"></label> <button name=\"action\" value=\"login\">Sign in</button>"
    };
    page(StatusCode::OK,format!("<p>Authorize <strong>{}</strong> to access this server.</p>{source}{account}<p>Callback: {}</p>{warning}<p>Permissions: {}</p>{elevated}<p>Grant lifetime: 30 days. Access tokens last at most one hour.</p><form method=\"post\" action=\"/oauth/authorize\"><input type=\"hidden\" name=\"ticket\" value=\"{}\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">{fields}</form>",escape(name),escape(host),escape(req.scope.as_deref().unwrap_or_default()),escape(ticket),escape(csrf)))
}

fn pkce_verifier(raw: &str) -> bool {
    (43..=128).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

async fn browser_session(st: &HostedState, headers: &HeaderMap) -> Option<(String, String)> {
    if let Some(identity) = &st.identity {
        let token = crate::gateway::session(headers)?;
        let subject = identity.subject(&token).await.ok()??;
        return Some((auth::hash_key(&token), subject));
    }
    if require_admin(st, headers).await {
        return Some((auth::hash_key(&admin_token(headers)?), OWNER.into()));
    }
    None
}

async fn valid_subject(st: &HostedState, subject: &str) -> bool {
    if let Some(identity) = &st.identity {
        identity.has_subject(subject).await
    } else {
        subject == OWNER
    }
}

async fn authorize(
    State(st): State<HostedState>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    input: Result<Query<Authorization>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let mut req = match input {
        Ok(Query(req)) => req,
        Err(_) => {
            return page(
                StatusCode::BAD_REQUEST,
                "Invalid authorization request".into(),
            )
        }
    };
    let Some(oauth) = &st.oauth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if serde_json::to_vec(&req).map_or(true, |bytes| bytes.len() > BODY_LIMIT) {
        return page(StatusCode::BAD_REQUEST, "Request too large".into());
    }
    let client = match find_client(&st, &req.client_id).await {
        Ok(client) => client,
        Err(_) => return page(StatusCode::BAD_REQUEST, "Invalid client metadata".into()),
    };
    if redirect_uri(&req.redirect_uri).is_none()
        || !client
            .redirect_uris
            .iter()
            .any(|uri| redirect_matches(uri, &req.redirect_uri))
    {
        return page(StatusCode::BAD_REQUEST, "Invalid redirect URI".into());
    }
    let invalid = if req.response_type.is_empty() {
        Some("invalid_request")
    } else if req.response_type != "code" {
        Some("unsupported_response_type")
    } else if req.code_challenge_method.as_deref() != Some("S256")
        || !req.code_challenge.as_deref().is_some_and(|challenge| {
            challenge.len() == 43
                && base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(challenge)
                    .is_ok_and(|bytes| bytes.len() == 32)
        })
    {
        Some("invalid_request")
    } else if oauth.target(req.resource.as_deref()).is_none() {
        Some("invalid_target")
    } else if req.scope.as_deref().is_some_and(|scope| {
        scope
            .split_whitespace()
            .any(|scope| !ALLOWED_SCOPES.contains(&scope))
    }) {
        Some("invalid_scope")
    } else {
        None
    };
    if let Some(code) = invalid {
        return authorization_error(&st, &req, oauth, code).await;
    }
    req.scope = Some(
        req.scope
            .unwrap_or_else(|| SCOPES.join(" "))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    );
    if st.identity.is_some() && browser_session(&st, &headers).await.is_none() {
        let Ok(mut login) = reqwest::Url::parse(&format!("{}/identity/login", oauth.public)) else {
            return internal("invalid origin");
        };
        login
            .query_pairs_mut()
            .append_pair("next", &uri.to_string());
        return no_store(Redirect::to(login.as_str()).into_response());
    }
    let browser = cookie_value(&headers, "fetchira_oauth")
        .filter(|cookie| cookie.len() == 43)
        .unwrap_or_else(random);
    let ticket = random();
    let csrf = random();
    let current = browser_session(&st, &headers).await;
    let account = if let Some((_, subject)) = &current {
        if let Some(identity) = &st.identity {
            let tenant: Option<String> =
                sqlx::query_scalar("SELECT tenant FROM subject WHERE id=?")
                    .bind(subject)
                    .fetch_optional(&identity.pool)
                    .await
                    .unwrap_or(None);
            format!("Account: {subject}; tenant: {}", tenant.unwrap_or_default())
        } else {
            format!("Account: {subject}")
        }
    } else {
        String::new()
    };
    let subject = current.as_ref().map(|(_, subject)| subject.clone());
    let session = current.map(|(hash, _)| hash);
    let result = async {
        let mut tx = st.store.pool().begin().await?;
        sqlx::query("DELETE FROM oauth_pending WHERE session_hash=?").bind(&session).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM oauth_pending WHERE id IN (SELECT id FROM oauth_pending WHERE subject=? ORDER BY expires_at,rowid LIMIT MAX((SELECT COUNT(*) FROM oauth_pending WHERE subject=?)-9,0))").bind(&subject).bind(&subject).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM oauth_pending WHERE expires_at<=?").bind(Utc::now().timestamp()).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM oauth_pending WHERE id IN (SELECT id FROM oauth_pending WHERE session_hash IS NULL ORDER BY expires_at,rowid LIMIT MAX((SELECT COUNT(*) FROM oauth_pending)-999,0))").execute(&mut *tx).await?;
        let inserted = sqlx::query("INSERT INTO oauth_pending (id,request,client_snapshot,browser_hash,csrf_hash,session_hash,subject,expires_at) SELECT ?,?,?,?,?,?,?,? WHERE (SELECT COUNT(*) FROM oauth_pending)<1000")
            .bind(auth::hash_key(&ticket)).bind(serde_json::to_string(&req).map_err(|e|sqlx::Error::Protocol(e.to_string()))?).bind(serde_json::to_string(&client).map_err(|e|sqlx::Error::Protocol(e.to_string()))?).bind(auth::hash_key(&browser)).bind(auth::hash_key(&csrf)).bind(&session).bind(&subject).bind(Utc::now().timestamp()+600).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(inserted)
    }.await;
    match result {
        Ok(inserted) if inserted.rows_affected() == 1 => {
            let mut response = form(&ticket, &csrf, &client, &req, session.is_some(), &account);
            let secure = if oauth.public.starts_with("https://") {
                "; Secure"
            } else {
                ""
            };
            if let Ok(cookie)=format!("fetchira_oauth={browser}; HttpOnly; SameSite=Lax; Path=/oauth; Max-Age=600{secure}").parse() { response.headers_mut().append("set-cookie",cookie); }
            response
        }
        Ok(_) => error(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable"),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Consent {
    ticket: String,
    csrf: String,
    action: String,
    password: Option<String>,
}

async fn consent(
    State(st): State<HostedState>,
    headers: HeaderMap,
    input: Result<Form<Consent>, axum::extract::rejection::FormRejection>,
) -> Response {
    let input = match input {
        Ok(Form(input)) => input,
        Err(_) => {
            return page(
                StatusCode::BAD_REQUEST,
                "Invalid authorization request".into(),
            )
        }
    };
    match consent_inner(&st, &headers, input).await {
        Ok(response) => response,
        Err(response) => *response,
    }
}

async fn consent_inner(
    st: &HostedState,
    headers: &HeaderMap,
    input: Consent,
) -> Result<Response, Box<Response>> {
    let oauth = st
        .oauth
        .as_ref()
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let ticket = auth::hash_key(&input.ticket);
    let row = sqlx::query("SELECT * FROM oauth_pending WHERE id=? AND expires_at>?")
        .bind(&ticket)
        .bind(Utc::now().timestamp())
        .fetch_optional(st.store.pool())
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            page(
                StatusCode::BAD_REQUEST,
                "Authorization expired. Start again from your client.".into(),
            )
        })?;
    if !auth::constant_time_eq(
        &row.get::<String, _>("browser_hash"),
        &auth::hash_key(&cookie_value(headers, "fetchira_oauth").unwrap_or_default()),
    ) || !auth::constant_time_eq(
        &row.get::<String, _>("csrf_hash"),
        &auth::hash_key(&input.csrf),
    ) {
        return Err(Box::new(page(
            StatusCode::FORBIDDEN,
            "Invalid authorization request".into(),
        )));
    }
    let req: Authorization =
        serde_json::from_str(&row.get::<String, _>("request")).map_err(internal)?;
    let client: Client = serde_json::from_str(
        &row.get::<Option<String>, _>("client_snapshot")
            .ok_or_else(|| {
                page(
                    StatusCode::BAD_REQUEST,
                    "Authorization expired; reconnect from your client.".into(),
                )
            })?,
    )
    .map_err(internal)?;
    if st.identity.is_some()
        && headers.get("origin").and_then(|h| h.to_str().ok()) != Some(oauth.public.as_str())
    {
        return Err(Box::new(error(StatusCode::FORBIDDEN, "invalid_request")));
    }
    if input.action == "login" {
        if st.identity.is_some() {
            return Err(Box::new(error(StatusCode::FORBIDDEN, "invalid_request")));
        }
        let Some(password) = input.password.filter(|password| password.len() <= 1024) else {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
        };
        let Some(hash) = admin_hash(&st.home) else {
            return Err(Box::new(page(
                StatusCode::UNAUTHORIZED,
                "The server owner must finish bootstrap using the one-time token from the server startup log.".into(),
            )));
        };
        let updated = sqlx::query("UPDATE oauth_pending SET attempts=attempts+1 WHERE id=? AND attempts<5 AND session_hash IS NULL").bind(&ticket).execute(st.store.pool()).await.map_err(internal)?;
        if updated.rows_affected() != 1 {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
        }
        let valid = st.login.verify(password, hash).await?;
        if !valid {
            return Err(Box::new(page(
                StatusCode::UNAUTHORIZED,
                "Invalid credentials. Return to your client and try again.".into(),
            )));
        }
        let login = issue_admin_session(st, "oauth.login", false).await;
        let token = login
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|cookie| cookie.to_str().ok())
            .find_map(|cookie| {
                cookie
                    .strip_prefix("fetchira_admin=")
                    .and_then(|cookie| cookie.split(';').next())
            })
            .ok_or_else(|| internal("session"))?;
        if !st
            .store
            .valid_admin_session(&auth::hash_key(token))
            .await
            .map_err(internal)?
        {
            return Err(Box::new(internal("session")));
        }
        let csrf = random();
        let mut tx = st.store.pool().begin().await.map_err(internal)?;
        sqlx::query("DELETE FROM oauth_pending WHERE id IN (SELECT id FROM oauth_pending WHERE subject='owner' ORDER BY expires_at,rowid LIMIT MAX((SELECT COUNT(*) FROM oauth_pending WHERE subject='owner')-9,0))").execute(&mut *tx).await.map_err(internal)?;
        let updated = sqlx::query("UPDATE oauth_pending SET session_hash=?,csrf_hash=?,subject='owner',attempts=0 WHERE id=? AND session_hash IS NULL")
            .bind(auth::hash_key(token)).bind(auth::hash_key(&csrf)).bind(&ticket).execute(&mut *tx).await.map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        if updated.rows_affected() != 1 {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
        }
        let mut response = form(&input.ticket, &csrf, &client, &req, true, "Account: owner");
        for cookie in login.headers().get_all("set-cookie") {
            response.headers_mut().append("set-cookie", cookie.clone());
        }
        return Ok(response);
    }
    let session: Option<String> = row.get("session_hash");
    let current = browser_session(st, headers).await;
    if !session
        .as_ref()
        .zip(current.as_ref())
        .is_some_and(|(expected, (actual, _))| auth::constant_time_eq(expected, actual))
    {
        return Err(Box::new(page(
            StatusCode::FORBIDDEN,
            "Sign in again from your client.".into(),
        )));
    }
    if !matches!(input.action.as_str(), "approve" | "deny") {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
    }
    let mut tx = st.store.pool().begin().await.map_err(internal)?;
    let deleted = sqlx::query(
        "DELETE FROM oauth_pending WHERE id=? AND csrf_hash=? AND expires_at>? RETURNING id",
    )
    .bind(&ticket)
    .bind(auth::hash_key(&input.csrf))
    .bind(Utc::now().timestamp())
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    if deleted.is_none() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
    }
    if input.action == "deny" {
        tx.commit().await.map_err(internal)?;
        return Ok(redirect(&req, oauth, "error", "access_denied"));
    }
    let (_, subject) = current.ok_or_else(|| error(StatusCode::FORBIDDEN, "invalid_request"))?;
    let ids: Vec<String> = sqlx::query_scalar("SELECT g.id FROM oauth_grant g JOIN api_key k ON k.id=g.id WHERE g.subject=? AND g.expires_at>unixepoch() AND k.revoked=0")
        .bind(&subject).fetch_all(&mut *tx).await.map_err(internal)?;
    let mut grants = ids.len();
    // Grants revoked through the gateway identity stay in this store until they expire.
    if let Some(identity) = &st.identity {
        for id in &ids {
            if identity.grant(id, None, false).await.is_err() {
                grants -= 1;
            }
        }
    }
    if grants >= 20 {
        return Err(Box::new(error(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
        )));
    }
    let id = format!("oauth-{}", &random()[..20]);
    let now = Utc::now();
    let scope = req.scope.as_deref().unwrap_or_default();
    if let Some(identity) = &st.identity {
        identity
            .bind_session_grant(
                &id,
                &subject,
                &oauth
                    .target(req.resource.as_deref())
                    .unwrap_or_else(|| oauth.resource()),
                &scope
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                crate::gateway::session(headers).as_deref(),
            )
            .await
            .map_err(|_| error(StatusCode::FORBIDDEN, "access_denied"))?;
    }
    sqlx::query("INSERT INTO api_key (id,name,secret_hash,scopes,created_at,expires_at) VALUES (?,?,?,?,?,?)")
        .bind(&id)
        .bind(format!(
            "OAuth: {}",
            if client.client_name.is_empty() {
                &client.client_id
            } else {
                &client.client_name
            }
        ))
        .bind(auth::hash_key(&random()))
        .bind(scope.replace(' ', ","))
        .bind(now.to_rfc3339())
        .bind((now + chrono::Duration::days(30)).to_rfc3339())
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    sqlx::query("INSERT INTO oauth_grant (id,client_id,subject,resource,scope,created_at,expires_at) VALUES (?,?,?,?,?,?,?)")
        .bind(&id).bind(&req.client_id).bind(&subject).bind(oauth.target(req.resource.as_deref()).unwrap_or_else(|| oauth.resource())).bind(scope).bind(now.timestamp()).bind(now.timestamp()+30*86400).execute(&mut *tx).await.map_err(internal)?;
    let code = random();
    sqlx::query("INSERT INTO oauth_token (hash,kind,grant_id,expires_at,challenge,redirect_uri,scope) VALUES (?,'code',?,?,?,?,?)")
        .bind(auth::hash_key(&code)).bind(&id).bind(now.timestamp()+120).bind(&req.code_challenge).bind(&req.redirect_uri).bind(scope).execute(&mut *tx).await.map_err(internal)?;
    sqlx::query("UPDATE oauth_client SET last_used_at=? WHERE id=?")
        .bind(now.timestamp())
        .bind(&req.client_id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(redirect(&req, oauth, "code", &code))
}

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    client_id: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
    client_secret: Option<String>,
}

async fn token(
    State(st): State<HostedState>,
    headers: HeaderMap,
    input: Result<Form<TokenRequest>, axum::extract::rejection::FormRejection>,
) -> Response {
    let req = match input {
        Ok(Form(req)) => req,
        Err(rejection) => {
            return error(
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    rejection.status()
                } else {
                    StatusCode::BAD_REQUEST
                },
                "invalid_request",
            )
        }
    };
    if headers.contains_key("authorization") || req.client_secret.is_some() {
        let mut response = error(StatusCode::UNAUTHORIZED, "invalid_client");
        response.headers_mut().insert(
            "www-authenticate",
            axum::http::HeaderValue::from_static("Basic realm=\"Fetchira OAuth\""),
        );
        return response;
    }
    match exchange(&st, req).await {
        Ok(response) => response,
        Err(response) => *response,
    }
}

async fn exchange(st: &HostedState, req: TokenRequest) -> Result<Response, Box<Response>> {
    let oauth = st
        .oauth
        .as_ref()
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if oauth.target(req.resource.as_deref()).is_none() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_target")));
    }
    let (kind, secret) = match req.grant_type.as_str() {
        "authorization_code" => ("code", req.code.as_deref()),
        "refresh_token" => ("refresh", req.refresh_token.as_deref()),
        _ => {
            return Err(Box::new(error(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
            )))
        }
    };
    let secret = secret
        .filter(|secret| secret.len() <= 256)
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let hash = auth::hash_key(secret);
    let mut tx = st.store.pool().begin().await.map_err(internal)?;
    // Take the SQLite write lock before reading to serialize rotation and replay detection.
    sqlx::query("UPDATE oauth_token SET hash=hash WHERE hash=?")
        .bind(&hash)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let row=sqlx::query("SELECT t.*,g.client_id,g.subject,g.resource,g.expires_at AS grant_expiry,k.revoked,k.expires_at AS key_expiry FROM oauth_token t JOIN oauth_grant g ON g.id=t.grant_id JOIN api_key k ON k.id=g.id WHERE t.hash=? AND t.kind=?")
        .bind(&hash).bind(kind).fetch_optional(&mut *tx).await.map_err(internal)?.ok_or_else(||error(StatusCode::BAD_REQUEST,"invalid_grant"))?;
    let id: String = row.get("grant_id");
    let resource: String = row.get("resource");
    if let Some(identity) = &st.identity {
        if identity.grant(&id, Some(&resource), false).await.is_err() {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
        }
    }
    if row.get::<String, _>("client_id") != req.client_id
        || oauth.target(Some(&resource)).is_none()
        || req
            .resource
            .as_deref()
            .is_some_and(|target| !resource_matches(target, &resource))
        || !valid_subject(st, &row.get::<String, _>("subject")).await
    {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
    }
    if kind == "code" {
        let verifier = req.code_verifier.as_deref().unwrap_or_default();
        if req
            .redirect_uri
            .as_deref()
            .is_some_and(|uri| Some(uri) != row.get::<Option<String>, _>("redirect_uri").as_deref())
            || !pkce_verifier(verifier)
            || !auth::constant_time_eq(
                &auth::hash_key(verifier),
                row.get::<Option<String>, _>("challenge")
                    .as_deref()
                    .unwrap_or_default(),
            )
        {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
        }
    }
    if row.get::<Option<i64>, _>("used_at").is_some() {
        sqlx::query("UPDATE api_key SET revoked=1 WHERE id=?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
    }
    let now = Utc::now().timestamp();
    if row
        .get::<Option<String>, _>("key_expiry")
        .is_some_and(|expiry| {
            expiry
                .parse::<DateTime<Utc>>()
                .map_or(true, |expiry| expiry <= Utc::now())
        })
        || row.get::<i64, _>("revoked") != 0
        || row.get::<i64, _>("expires_at") <= now
        || row.get::<i64, _>("grant_expiry") <= now
    {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
    }
    if kind == "refresh" {
        let mut limits = oauth.refreshes.lock().await;
        limits.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(60));
        let limit = limits.entry(id.clone()).or_insert((Instant::now(), 0));
        if limit.1 >= 30 {
            return Err(Box::new(error(StatusCode::TOO_MANY_REQUESTS, "slow_down")));
        }
        limit.1 += 1;
    }
    let expiry = row
        .get::<Option<String>, _>("key_expiry")
        .and_then(|expiry| expiry.parse::<DateTime<Utc>>().ok())
        .map_or(row.get::<i64, _>("grant_expiry"), |expiry| {
            expiry.timestamp().min(row.get("grant_expiry"))
        });
    let access_expiry = (now + 3600).min(expiry);
    if access_expiry <= now {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_grant")));
    }
    let mut scope: String = row.get("scope");
    if let Some(requested) = req.scope {
        if kind == "code"
            || requested
                .split_whitespace()
                .any(|s| !scope.split_whitespace().any(|granted| granted == s))
        {
            return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_scope")));
        }
        scope = requested.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    sqlx::query("UPDATE oauth_token SET used_at=? WHERE hash=?")
        .bind(now)
        .bind(&hash)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let access = format!("fo_at_{}", random());
    let refresh = format!("fo_rt_{}", random());
    for (secret, kind, expires) in [
        (&access, "access", access_expiry),
        (&refresh, "refresh", expiry),
    ] {
        sqlx::query(
            "INSERT INTO oauth_token (hash,kind,grant_id,expires_at,scope) VALUES (?,?,?,?,?)",
        )
        .bind(auth::hash_key(secret))
        .bind(kind)
        .bind(&id)
        .bind(expires)
        .bind(&scope)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    sqlx::query("UPDATE oauth_client SET last_used_at=? WHERE id=?")
        .bind(now)
        .bind(&req.client_id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(no_store(Json(json!({"access_token":access,"token_type":"Bearer","expires_in":access_expiry-now,"refresh_token":refresh,"scope":scope})).into_response()))
}

#[derive(Deserialize)]
struct Revocation {
    token: String,
    client_id: String,
}

async fn revoke(
    State(st): State<HostedState>,
    input: Result<Form<Revocation>, axum::extract::rejection::FormRejection>,
) -> Response {
    let req = match input {
        Ok(Form(req)) => req,
        Err(rejection) => {
            return error(
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    rejection.status()
                } else {
                    StatusCode::BAD_REQUEST
                },
                "invalid_request",
            )
        }
    };
    match sqlx::query("UPDATE api_key SET revoked=1 WHERE id IN (SELECT g.id FROM oauth_grant g JOIN oauth_token t ON t.grant_id=g.id WHERE t.hash=? AND g.client_id=? AND t.kind IN ('access','refresh'))")
        .bind(auth::hash_key(&req.token)).bind(&req.client_id).execute(st.store.pool()).await {
        Ok(_)=>no_store(StatusCode::OK.into_response()), Err(e)=>internal(e),
    }
}

fn challenge_for_resource(
    st: &HostedState,
    path: &str,
    needed: auth::Scope,
    status: StatusCode,
    sent: bool,
    text: &'static str,
) -> Response {
    let mut response = (status, text).into_response();
    if let Some(oauth) = &st.oauth {
        let code = if status == StatusCode::FORBIDDEN {
            ", error=\"insufficient_scope\""
        } else if sent {
            ", error=\"invalid_token\""
        } else {
            ""
        };
        if let Ok(value)=format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource{}\", scope=\"{}\"{code}",oauth.public,path,needed.as_str()).parse() { response.headers_mut().insert("www-authenticate",value); }
    }
    response
}

pub(super) async fn resolve_caller(
    st: &HostedState,
    headers: &HeaderMap,
    needed: auth::Scope,
) -> Result<crate::usage::ApiKeyRow, Box<Response>> {
    resolve_caller_for_resource(st, headers, needed, "/mcp").await
}

pub(super) async fn resolve_caller_for_resource(
    st: &HostedState,
    headers: &HeaderMap,
    needed: auth::Scope,
    path: &str,
) -> Result<crate::usage::ApiKeyRow, Box<Response>> {
    if st.identity.is_some()
        && (crate::gateway::session(headers).is_some()
            || headers.get_all("authorization").iter().count() != 1)
    {
        return Err(Box::new(StatusCode::UNAUTHORIZED.into_response()));
    }
    let sent = headers.contains_key("authorization");
    let value = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            challenge_for_resource(
                st,
                path,
                needed,
                StatusCode::UNAUTHORIZED,
                sent,
                "missing bearer token",
            )
        })?;
    let token = value
        .split_once(' ')
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty())
        .map(|(_, token)| token)
        .ok_or_else(|| {
            challenge_for_resource(
                st,
                path,
                needed,
                StatusCode::UNAUTHORIZED,
                true,
                "expected bearer token",
            )
        })?;
    if token.starts_with("fk_live_") {
        let key = st
            .store
            .find_api_key_by_hash(&auth::hash_key(token))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                challenge_for_resource(
                    st,
                    path,
                    needed,
                    StatusCode::UNAUTHORIZED,
                    true,
                    "invalid API key",
                )
            })?;
        let bound = if let Some(identity) = &st.identity {
            let resource = st
                .public_url
                .as_ref()
                .map(|url| format!("{}{path}", url.origin().ascii_serialization()));
            identity
                .grant(
                    &key.id,
                    resource.as_deref(),
                    needed == auth::Scope::AccountsManage,
                )
                .await
                .is_ok()
        } else {
            true
        };
        let invalid = !bound
            || key.revoked
            || key
                .expires_at
                .as_deref()
                .and_then(|expiry| expiry.parse::<DateTime<Utc>>().ok())
                .is_some_and(|expiry| expiry <= Utc::now());
        if invalid || !auth::has_scope(&key.scopes, needed) {
            let status = if st.oauth.is_none() || !invalid {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNAUTHORIZED
            };
            return Err(Box::new(challenge_for_resource(
                st,
                path,
                needed,
                status,
                true,
                "API key is revoked or lacks mcp scope",
            )));
        }
        return Ok(key);
    }
    let Some(oauth) = &st.oauth else {
        return Err(Box::new(challenge_for_resource(
            st,
            path,
            needed,
            StatusCode::UNAUTHORIZED,
            true,
            "invalid API key",
        )));
    };
    let row=sqlx::query("SELECT g.id,g.subject,g.resource,g.expires_at AS grant_expiry,t.scope,t.expires_at FROM oauth_token t JOIN oauth_grant g ON g.id=t.grant_id WHERE t.hash=? AND t.kind='access'")
        .bind(auth::hash_key(token)).fetch_optional(st.store.pool()).await.ok().flatten().ok_or_else(||challenge_for_resource(st, path,needed,StatusCode::UNAUTHORIZED,true,"invalid token"))?;
    if let Some(identity) = &st.identity {
        if identity
            .grant(
                &row.get::<String, _>("id"),
                Some(&row.get::<String, _>("resource")),
                needed == auth::Scope::AccountsManage,
            )
            .await
            .is_err()
        {
            return Err(Box::new(StatusCode::UNAUTHORIZED.into_response()));
        }
    }
    let now = Utc::now().timestamp();
    if !resource_matches(
        &row.get::<String, _>("resource"),
        &format!("{}{path}", oauth.public),
    ) || !valid_subject(st, &row.get::<String, _>("subject")).await
        || row.get::<i64, _>("expires_at") <= now
        || row.get::<i64, _>("grant_expiry") <= now
    {
        return Err(Box::new(challenge_for_resource(
            st,
            path,
            needed,
            StatusCode::UNAUTHORIZED,
            true,
            "invalid token",
        )));
    }
    let mut key = st
        .store
        .api_key(&row.get::<String, _>("id"))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            challenge_for_resource(
                st,
                path,
                needed,
                StatusCode::UNAUTHORIZED,
                true,
                "invalid token",
            )
        })?;
    if key.revoked
        || key.expires_at.as_deref().is_some_and(|expiry| {
            expiry
                .parse::<DateTime<Utc>>()
                .map_or(true, |expiry| expiry <= Utc::now())
        })
    {
        return Err(Box::new(challenge_for_resource(
            st,
            path,
            needed,
            StatusCode::UNAUTHORIZED,
            true,
            "invalid token",
        )));
    }
    let scope: String = row.get("scope");
    key.scopes
        .retain(|s| scope.split_whitespace().any(|granted| granted == s));
    if !auth::has_scope(&key.scopes, needed) {
        return Err(Box::new(challenge_for_resource(
            st,
            path,
            needed,
            StatusCode::FORBIDDEN,
            true,
            "mcp scope required",
        )));
    }
    Ok(key)
}

pub(super) async fn cleanup(store: &crate::usage::Store) -> crate::error::Result<()> {
    let now = Utc::now().timestamp();
    let mut tx = store.pool().begin().await?;
    sqlx::query("UPDATE api_key SET expires_at=(SELECT strftime('%Y-%m-%dT%H:%M:%SZ',g.expires_at,'unixepoch') FROM oauth_grant g WHERE g.id=api_key.id) WHERE expires_at IS NULL AND id IN (SELECT id FROM oauth_grant)").execute(&mut *tx).await?;

    sqlx::query("DELETE FROM oauth_token WHERE (expires_at<=? AND (kind='access' OR used_at IS NULL)) OR grant_id IN (SELECT g.id FROM oauth_grant g JOIN api_key k ON k.id=g.id WHERE g.expires_at<=? OR k.revoked=1)").bind(now).bind(now).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM oauth_grant WHERE expires_at<=? OR id IN (SELECT id FROM api_key WHERE revoked=1)").bind(now).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM oauth_pending WHERE expires_at<=?")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM oauth_client WHERE created_at<? AND NOT EXISTS (SELECT 1 FROM oauth_grant g WHERE g.client_id=oauth_client.id)").bind(now-3600).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;

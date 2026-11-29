use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(crate) const STATUS_PATH: &str = "/internal/status";
pub(crate) const STATUS_SCOPE: &str = "internal:status";

pub(crate) const REVOKE_PATH: &str = "/internal/revoke-subject";
pub(crate) const REVOKE_SCOPE: &str = "internal:revoke-subject";

pub(crate) const EXPORT_SCOPE: &str = "internal:fresh-owner-export";

pub(crate) const HEADER: &str = "x-fetchira-context";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Context {
    pub tenant: String,
    pub subject: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub generation: i64,
    pub request_id: String,
    pub expires: i64,
    pub credential: String,
    #[serde(default)]
    pub rpm: i64,
    #[serde(default)]
    pub daily_limit: i64,
    #[serde(default)]
    pub monthly_limit: i64,
    #[serde(default)]
    pub concurrency_limit: i64,
    pub tenant_concurrency_limit: i64,
}

pub(crate) fn valid_tenant(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn settings_cookie(tenant: &str) -> String {
    format!("__Host-fetchira_settings_{tenant}")
}

pub(crate) fn settings_path(path: &str) -> Option<(&str, &str)> {
    let (tenant, tail) = path.strip_prefix("/t/")?.split_once('/')?;
    (valid_tenant(tenant)
        && matches!(
            tail,
            "settings"
                | "settings/script.js"
                | "settings/exchange"
                | "settings/key"
                | "settings/export"
        ))
    .then_some((tenant, tail))
}

pub(crate) fn allowed(method: &http::Method, path: &str, context: &Context) -> bool {
    if context.scopes.iter().any(|s| s == STATUS_SCOPE) {
        return context.scopes == [STATUS_SCOPE]
            && *method == http::Method::GET
            && path == STATUS_PATH;
    }
    if context.scopes == [REVOKE_SCOPE] {
        return *method == http::Method::POST && path == REVOKE_PATH;
    }
    let mcp = crate::mcp::Profile::from_path(path).is_some()
        && matches!(
            *method,
            http::Method::GET | http::Method::POST | http::Method::DELETE
        )
        && context.scopes.iter().any(|s| s == "mcp");
    let settings = context.role == "owner"
        && context.scopes.iter().any(|s| s == "accounts:manage")
        && matches!(
            (method.as_str(), path),
            ("GET", "/settings" | "/settings/script.js")
                | (
                    "POST",
                    "/settings/exchange" | "/settings/key" | "/settings/export"
                )
        );
    (context.role == "owner" || context.role == "member") && (mcp || settings)
}

pub(crate) fn decode(headers: &HeaderMap, tenant: &str) -> Option<Context> {
    if headers.get_all(HEADER).iter().count() != 1 {
        return None;
    }
    let raw = headers.get(HEADER)?.to_str().ok()?;
    if raw.len() > 8192 {
        return None;
    }
    let context: Context = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .ok()?,
    )
    .ok()?;
    (context.tenant == tenant
        && valid_tenant(tenant)
        && !context.subject.is_empty()
        && context.expires > chrono::Utc::now().timestamp()
        && context.generation >= 0
        && context.request_id.len() == 32
        && context.request_id.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(context)
}

fn strip(headers: &mut HeaderMap, tenant: &str) {
    let cookie = super::cookie(headers, &settings_cookie(tenant));
    let connection: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for name in connection {
        headers.remove(name);
    }
    let names: Vec<_> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            matches!(
                name,
                "authorization"
                    | "cookie"
                    | "forwarded"
                    | "host"
                    | "connection"
                    | "keep-alive"
                    | "proxy-authenticate"
                    | "proxy-authorization"
                    | "te"
                    | "trailer"
                    | "transfer-encoding"
                    | "upgrade"
                    | HEADER
            ) || name.starts_with("x-forwarded-")
                || name.starts_with("x-fetchira-")
        })
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
    if let Some(cookie) = cookie {
        if let Ok(value) = format!("{}={cookie}", settings_cookie(tenant)).parse() {
            headers.insert("cookie", value);
        }
    }
    headers.insert("host", http::HeaderValue::from_static("worker"));
}

pub(crate) fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", "1")],
        "Tenant unavailable",
    )
        .into_response()
}

struct Connection(tokio::task::JoinHandle<()>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(unix)]
pub(crate) async fn send(
    root: &Path,
    mut req: Request<Body>,
    context: &Context,
    cancellation: CancellationToken,
    lease: Option<super::team::SubjectLease>,
    watcher: CancellationToken,
) -> Response {
    let watcher = watcher.drop_guard();
    let guard = cancellation.clone().drop_guard();
    if !valid_tenant(&context.tenant) {
        return StatusCode::FORBIDDEN.into_response();
    }
    strip(req.headers_mut(), &context.tenant);
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(context).unwrap());
    req.headers_mut().insert(HEADER, raw.parse().unwrap());
    let socket = root.join(&context.tenant).join("worker.sock");
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(
            (context.expires - chrono::Utc::now().timestamp()).max(0) as u64
        );
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let stream = tokio::net::UnixStream::connect(socket).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(std::io::Error::other)?;
        let connection = Connection(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let response = sender
            .send_request(req)
            .await
            .map_err(std::io::Error::other)?;
        Ok::<_, std::io::Error>((response, connection))
    });
    let (response, connection) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return StatusCode::UNAUTHORIZED.into_response(),
        _ = tokio::time::sleep_until(deadline) => return StatusCode::UNAUTHORIZED.into_response(),
        result = result => match result { Ok(Ok(result)) => result, _ => return unavailable() },
    };
    let (parts, body) = response.into_parts();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let emission = cancellation.clone();
    tokio::spawn(async move {
        let (_connection, _lease, _watcher) = (connection, lease, watcher);
        let mut stream = Body::new(body).into_data_stream();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                _ = sender.closed() => break,
                chunk = stream.next() => match chunk {
                    Some(chunk) => tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => break,
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = sender.closed() => break,
                        sent = sender.send(chunk) => if sent.is_err() { break; },
                    },
                    None => { guard.disarm(); return; },
                }
            }
        }
    });
    let stream = futures_util::stream::unfold(
        (receiver, emission.clone(), emission.drop_guard()),
        |(mut receiver, emission, guard)| async move {
            tokio::select! {
                biased;
                _ = emission.cancelled() => None,
                chunk = receiver.recv() => chunk.map(|chunk| (chunk, (receiver, emission, guard))),
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

#[cfg(unix)]
pub(crate) async fn revoke(
    root: &Path,
    tenant: &str,
    subject: &str,
    generation: i64,
) -> anyhow::Result<()> {
    anyhow::ensure!(valid_tenant(tenant), "invalid tenant");
    let stream = match tokio::net::UnixStream::connect(root.join(tenant).join("worker.sock")).await
    {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error.into()),
    };
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
    let _connection = Connection(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let context = Context {
        tenant: tenant.into(),
        subject: subject.into(),
        role: "member".into(),
        scopes: vec![REVOKE_SCOPE.into()],
        generation,
        request_id: format!("{:032x}", rand::random::<u128>()),
        expires: chrono::Utc::now().timestamp() + 10,
        credential: String::new(),
        rpm: 0,
        daily_limit: 0,
        monthly_limit: 0,
        concurrency_limit: 0,
        tenant_concurrency_limit: 2,
    };
    let raw =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&context)?);
    let response = sender
        .send_request(
            Request::builder()
                .method("POST")
                .uri(REVOKE_PATH)
                .header("host", "worker")
                .header(HEADER, raw)
                .body(Body::empty())?,
        )
        .await?;
    anyhow::ensure!(response.status().is_success(), "worker revocation failed");
    Ok(())
}

#[cfg(unix)]
pub(crate) async fn status(
    root: &Path,
    tenant: &str,
) -> anyhow::Result<crate::node::scheduler::Status> {
    let context = Context {
        tenant: tenant.into(),
        subject: "status".into(),
        role: "member".into(),
        scopes: vec![STATUS_SCOPE.into()],
        generation: 0,
        request_id: format!("{:032x}", rand::random::<u128>()),
        expires: chrono::Utc::now().timestamp() + 2,
        credential: String::new(),
        rpm: 0,
        daily_limit: 0,
        monthly_limit: 0,
        concurrency_limit: 0,
        tenant_concurrency_limit: 0,
    };
    let response = send(
        root,
        Request::builder().uri(STATUS_PATH).body(Body::empty())?,
        &context,
        CancellationToken::new(),
        None,
        CancellationToken::new(),
    )
    .await;
    anyhow::ensure!(response.status().is_success(), "status unavailable");
    Ok(serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024).await?,
    )?)
}

#[derive(Clone)]
pub(crate) struct Worker {
    pub tenant: String,
    pub socket: PathBuf,
    pub gateway_uid: u32,
}

impl Worker {
    pub fn load() -> anyhow::Result<Self> {
        let tenant = std::env::var("FETCHIRA_TENANT_ID")?;
        anyhow::ensure!(valid_tenant(&tenant), "invalid tenant ID");
        let socket = PathBuf::from(std::env::var("FETCHIRA_WORKER_SOCKET")?);
        anyhow::ensure!(socket.is_absolute(), "worker socket must be absolute");
        Ok(Self {
            tenant,
            socket,
            gateway_uid: std::env::var("FETCHIRA_GATEWAY_UID")?.parse()?,
        })
    }
}

pub(crate) fn peer_allowed(peer: Option<u32>, expected: u32) -> bool {
    peer == Some(expected)
}

#[cfg(unix)]
pub(crate) async fn serve(
    worker: Worker,
    app: axum::Router,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let listener = if let Ok(fd) = std::env::var("FETCHIRA_WORKER_LISTEN_FD") {
        use std::os::fd::FromRawFd;
        anyhow::ensure!(fd == "3", "invalid inherited listener");
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
        anyhow::ensure!(
            !listener.local_addr()?.is_unnamed(),
            "inherited listener requires a Unix path"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let mut accepting: libc::c_int = 0;
            let mut length = std::mem::size_of_val(&accepting) as libc::socklen_t;
            anyhow::ensure!(
                unsafe {
                    libc::getsockopt(
                        listener.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ACCEPTCONN,
                        (&mut accepting as *mut libc::c_int).cast(),
                        &mut length,
                    )
                } == 0
                    && accepting == 1,
                "inherited socket must be listening"
            );
        }
        listener.set_nonblocking(true)?;
        tokio::net::UnixListener::from_std(listener)?
    } else {
        let listener = tokio::net::UnixListener::bind(&worker.socket)?;
        std::fs::set_permissions(&worker.socket, std::fs::Permissions::from_mode(0o600))?;
        listener
    };
    loop {
        let (stream, _) = tokio::select! { result = listener.accept() => result?, _ = cancellation.cancelled() => break };
        if !peer_allowed(
            stream.peer_cred().ok().map(|cred| cred.uid()),
            worker.gateway_uid,
        ) {
            continue;
        }
        let service = hyper_util::service::TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            tenant: "tenant".into(),
            subject: "subject".into(),
            role: "owner".into(),
            scopes: vec!["mcp".into(), "accounts:manage".into()],
            generation: 0,
            request_id: "a".repeat(32),
            expires: chrono::Utc::now().timestamp() + 60,
            credential: "key".into(),
            rpm: 0,
            daily_limit: 0,
            monthly_limit: 0,
            concurrency_limit: 2,
            tenant_concurrency_limit: 2,
        }
    }

    #[test]
    fn context_and_route_boundaries() {
        let mut ctx = context();
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER,
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&ctx).unwrap())
                .parse()
                .unwrap(),
        );
        assert!(decode(&headers, "tenant").is_some());
        assert!(decode(&headers, "sibling").is_none());
        for id in ["", ".", "..", "../tenant", "a/b", "a%2fb", "a\\b"] {
            assert!(!valid_tenant(id));
        }
        for path in [
            "/admin",
            "/admin/setup",
            "/admin/login",
            "/admin/keys",
            "/admin/update",
            "/admin/usage",
            "/admin/debug/1",
            "/admin/providers/key",
            "/admin/account/remove",
            "/oauth/token",
            "/usage",
            "/mcp/other",
        ] {
            assert!(!allowed(&http::Method::POST, path, &ctx));
        }
        assert!(!allowed(&http::Method::POST, REVOKE_PATH, &ctx));
        let mut revocation = ctx.clone();
        let mut status = ctx.clone();
        assert!(!allowed(&http::Method::GET, STATUS_PATH, &status));
        status.scopes = vec![STATUS_SCOPE.into()];
        assert!(allowed(&http::Method::GET, STATUS_PATH, &status));
        assert!(!allowed(&http::Method::POST, REVOKE_PATH, &status));
        assert!(!allowed(&http::Method::POST, "/mcp", &status));
        revocation.scopes = vec![REVOKE_SCOPE.into()];
        assert!(allowed(&http::Method::POST, REVOKE_PATH, &revocation));
        assert!(!allowed(&http::Method::POST, "/mcp", &revocation));
        revocation.scopes.push("mcp".into());
        assert!(!allowed(&http::Method::POST, REVOKE_PATH, &revocation));
        assert!(allowed(&http::Method::POST, "/mcp", &ctx));
        assert!(allowed(&http::Method::POST, "/settings/key", &ctx));
        assert!(allowed(&http::Method::POST, "/settings/export", &ctx));
        ctx.scopes = vec!["mcp".into()];
        assert!(!allowed(&http::Method::POST, "/settings/export", &ctx));
        ctx.scopes.push("accounts:manage".into());
        ctx.role = "member".into();
        assert!(!allowed(&http::Method::POST, "/settings/export", &ctx));
        assert!(!allowed(&http::Method::POST, "/settings/key", &ctx));
        assert!(!peer_allowed(Some(42), 43));
        assert!(!peer_allowed(None, 43));
        assert!(peer_allowed(Some(43), 43));
    }

    #[test]
    fn strips_forged_identity_forwarding_and_sibling_cookies() {
        let mut headers = HeaderMap::new();
        for name in [
            "authorization",
            HEADER,
            "x-forwarded-for",
            "forwarded",
            "x-fetchira-request-id",
        ] {
            headers.insert(name, "forged".parse().unwrap());
        }
        headers.insert("cookie", "__Host-fetchira_settings_tenant=right; __Host-fetchira_settings_sibling=wrong; __Host-fetchira_session=secret".parse().unwrap());
        headers.insert("connection", "x-poison".parse().unwrap());
        headers.insert("x-poison", "secret".parse().unwrap());
        strip(&mut headers, "tenant");
        assert_eq!(headers["cookie"], "__Host-fetchira_settings_tenant=right");
        for name in [
            "authorization",
            HEADER,
            "x-forwarded-for",
            "forwarded",
            "x-fetchira-request-id",
            "connection",
            "x-poison",
        ] {
            assert!(!headers.contains_key(name));
        }
    }

    #[tokio::test]
    async fn invalid_tenant_cancels_before_connecting() {
        let mut context = context();
        context.tenant = "../tenant".into();
        let token = CancellationToken::new();
        let response = send(
            Path::new("/nonexistent"),
            Request::new(Body::empty()),
            &context,
            token.clone(),
            None,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn occupied_socket_path_is_preserved() {
        let socket = std::path::PathBuf::from(format!("/tmp/fo-{}", rand::random::<u64>()));
        std::fs::write(&socket, "occupied").unwrap();
        let result = serve(
            Worker {
                tenant: "tenant".into(),
                socket: socket.clone(),
                gateway_uid: unsafe { libc::geteuid() },
            },
            axum::Router::new(),
            CancellationToken::new(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&socket).unwrap(), "occupied");
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn revocation_accepts_only_stopped_or_successful_workers() {
        let root = std::path::PathBuf::from(format!("/tmp/fv-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        assert!(revoke(&root, "tenant", "subject", 1).await.is_ok());
        let socket = root.join("tenant/worker.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        drop(listener);
        assert!(revoke(&root, "tenant", "subject", 1).await.is_ok());
        std::fs::remove_file(&socket).unwrap();
        assert!(revoke(&root, "../tenant", "subject", 1).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unread_response_eof_stops_watcher_without_cancelling_emission() {
        let root = std::path::PathBuf::from(format!("/tmp/fw-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        let worker = Worker {
            tenant: "tenant".into(),
            socket: root.join("tenant/worker.sock"),
            gateway_uid: unsafe { libc::geteuid() },
        };
        let shutdown = CancellationToken::new();
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "done" }));
        let server = tokio::spawn(serve(worker.clone(), app, shutdown.clone()));
        while !worker.socket.exists() {
            tokio::task::yield_now().await;
        }
        let cancellation = CancellationToken::new();
        let watcher = CancellationToken::new();
        let response = send(
            &root,
            Request::new(Body::empty()),
            &context(),
            cancellation.clone(),
            None,
            watcher.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher.cancelled())
            .await
            .unwrap();
        assert!(!cancellation.is_cancelled());
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap(),
            "done"
        );
        shutdown.cancel();
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn missing_socket_is_retryable() {
        let response = send(
            Path::new("/nonexistent"),
            Request::new(Body::empty()),
            &context(),
            CancellationToken::new(),
            None,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }
}

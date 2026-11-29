use super::*;
use crate::{mcp::Fetchira, router::Router, usage::Store};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpService,
};

const PASSWORD: &str = "test-owner-password";
const CALLBACK: &str = "https://chatgpt.com/connector_platform_oauth_redirect";
const VERIFIER: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";

struct Server {
    url: String,
    client: reqwest::Client,
    store: Store,
    state: HostedState,
    cookies: HashMap<String, String>,
    task: tokio::task::JoinHandle<()>,
    home: PathBuf,
}

use std::path::PathBuf;

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn encoded(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://localhost").unwrap();
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or_default().to_string()
}

fn hidden(html: &str, name: &str) -> String {
    html.split(&format!("name=\"{name}\" value=\""))
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string()
}

impl Server {
    async fn new(enabled: bool) -> Self {
        let home = std::env::temp_dir().join(format!("fetchira-oauth-{}", random()));
        std::fs::create_dir(&home).unwrap();
        let store = Store::open(home.join("usage.db").to_str().unwrap())
            .await
            .unwrap();
        std::fs::write(
            home.join("admin-password"),
            auth::hash_password(PASSWORD).unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared_router = Arc::new(tokio::sync::RwLock::new(Arc::new(Router::from_parts(
            vec![],
            store.clone(),
        ))));
        let state = HostedState {
            worker: None,
            subjects: Default::default(),
            socket_root: None,
            scheduler: None,
            activity: Default::default(),
            identity: None,
            settings: Default::default(),
            setup_token: Default::default(),
            login: Default::default(),
            oauth: enabled.then(|| Arc::new(OAuthState::new(url.clone()))),
            router: shared_router.clone(),
            store: store.clone(),
            active: Arc::new(tokio::sync::Semaphore::new(64)),
            tenant_active: Default::default(),
            key_active: Default::default(),
            public_url: enabled.then(|| reqwest::Url::parse(&url).unwrap()),
            last_warm: Default::default(),
            updates: Default::default(),
            home: home.clone(),
            db_path: home.join("usage.db").to_string_lossy().into_owned(),
        };
        let mcp = StreamableHttpService::new(
            move || Ok(Fetchira::new_shared(shared_router.clone())),
            Arc::new(LocalSessionManager::default()),
            super::super::mcp_http_config(Default::default(), state.public_url.as_ref()),
        );
        let app = AxumRouter::new()
            .merge(routes(enabled))
            .route(
                "/admin/scoped",
                get(
                    |State(st): State<HostedState>, headers: HeaderMap| async move {
                        match super::super::require_admin_or_scope(
                            &st,
                            &headers,
                            auth::Scope::AccountsManage,
                        )
                        .await
                        {
                            Ok(()) => StatusCode::OK.into_response(),
                            Err(response) => *response,
                        }
                    },
                ),
            )
            .route("/admin/login", post(super::super::admin_login))
            .route("/admin/keys", get(super::super::admin_keys))
            .route(
                "/admin/keys/{id}/revoke",
                post(super::super::admin_revoke_key),
            )
            .route_service("/mcp/directory/anthropic", mcp.clone())
            .route_service("/mcp/directory/openai", mcp.clone())
            .route_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(
                state.clone(),
                super::super::authenticate,
            ))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            store,
            state,
            cookies: HashMap::new(),
            task,
            home,
        }
    }
    fn cookie(&self) -> String {
        self.cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
    fn absorb(&mut self, response: &reqwest::Response) {
        for cookie in response.headers().get_all("set-cookie") {
            let (name, value) = cookie
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .split_once('=')
                .unwrap();
            self.cookies.insert(name.to_string(), value.to_string());
        }
    }
    fn post(&self, path: &str, pairs: &[(&str, &str)]) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.url))
            .header("cookie", self.cookie())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(encoded(pairs))
    }
    async fn register(&self) -> String {
        let response=self.client.post(format!("{}/oauth/register",self.url)).json(&json!({"client_name":"Test client","redirect_uris":[CALLBACK],"token_endpoint_auth_method":"none"})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.json::<serde_json::Value>().await.unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string()
    }
    async fn begin(&mut self, id: &str, scope: &str) -> (String, String, String) {
        self.begin_resource(id, scope, "/mcp").await
    }
    async fn begin_resource(
        &mut self,
        id: &str,
        scope: &str,
        path: &str,
    ) -> (String, String, String) {
        let challenge = auth::hash_key(VERIFIER);
        let resource = format!("{}{path}", self.url);
        let response = self
            .client
            .get(format!(
                "{}/oauth/authorize?{}",
                self.url,
                encoded(&[
                    ("client_id", id),
                    ("redirect_uri", CALLBACK),
                    ("response_type", "code"),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("resource", &resource),
                    ("scope", scope),
                    ("state", "state-value")
                ])
            ))
            .header("cookie", self.cookie())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-frame-options"], "DENY");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(!csp.contains("form-action"));
        self.absorb(&response);
        let html = response.text().await.unwrap();
        (hidden(&html, "ticket"), hidden(&html, "csrf"), html)
    }
    async fn code(&mut self, id: &str, scope: &str) -> String {
        self.code_resource(id, scope, "/mcp").await
    }
    async fn code_resource(&mut self, id: &str, scope: &str, path: &str) -> String {
        let (ticket, mut csrf, html) = self.begin_resource(id, scope, path).await;
        if html.contains("name=\"password\"") {
            let response = self
                .post(
                    "/oauth/authorize",
                    &[
                        ("ticket", &ticket),
                        ("csrf", &csrf),
                        ("action", "login"),
                        ("password", PASSWORD),
                    ],
                )
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            self.absorb(&response);
            let html = response.text().await.unwrap();
            assert!(!html.contains("name=\"password\""));
            csrf = hidden(&html, "csrf");
        }
        let response = self
            .post(
                "/oauth/authorize",
                &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")],
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let url = reqwest::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["state"], "state-value");
        assert_eq!(query["iss"], self.url);
        let replay = self
            .post(
                "/oauth/authorize",
                &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")],
            )
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        query["code"].to_string()
    }
    async fn exchange(&self, id: &str, code: &str, verifier: &str) -> reqwest::Response {
        self.post(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", id),
                ("code", code),
                ("redirect_uri", CALLBACK),
                ("code_verifier", verifier),
                ("resource", &format!("{}/mcp", self.url)),
            ],
        )
        .send()
        .await
        .unwrap()
    }
    async fn tokens(&mut self, id: &str) -> serde_json::Value {
        let code = self.code(id, "mcp accounts:manage").await;
        let response = self.exchange(id, &code, VERIFIER).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.json().await.unwrap()
    }
    async fn refresh(&self, id: &str, refresh: &str) -> reqwest::Response {
        self.post(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", id),
                ("refresh_token", refresh),
                ("resource", &format!("{}/mcp", self.url)),
            ],
        )
        .send()
        .await
        .unwrap()
    }
    async fn check(&self, token: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/mcp", self.url))
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn directory_audiences_and_discovery() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let tokens = server.tokens(&id).await;
    let access = tokens["access_token"].as_str().unwrap();
    let key = server.store.list_api_keys().await.unwrap().remove(0);
    for path in ["/mcp", "/mcp/directory/anthropic", "/mcp/directory/openai"] {
        let metadata: serde_json::Value = server
            .client
            .get(format!(
                "{}/.well-known/oauth-protected-resource{path}",
                server.url
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metadata["resource"], format!("{}{path}", server.url));
        sqlx::query("UPDATE oauth_grant SET resource=? WHERE id=?")
            .bind(format!("{}{path}", server.url))
            .bind(&key.id)
            .execute(server.store.pool())
            .await
            .unwrap();
        for target in ["/mcp", "/mcp/directory/anthropic", "/mcp/directory/openai"] {
            let response = server
                .client
                .post(format!("{}{target}", server.url))
                .bearer_auth(access)
                .header("accept", "application/json, text/event-stream")
                .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
                .send()
                .await
                .unwrap();
            if path == target {
                assert_eq!(response.status(), StatusCode::OK);
            } else {
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                assert!(response.headers()["www-authenticate"]
                    .to_str()
                    .unwrap()
                    .contains(&format!("/.well-known/oauth-protected-resource{target}")));
            }
        }
    }
    for path in ["/mcp/directory/anthropic", "/mcp/directory/openai"] {
        let code = server.code_resource(&id, "mcp", path).await;
        let denied = server.exchange(&id, &code, VERIFIER).await;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        let response = server
            .post(
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &id),
                    ("code", &code),
                    ("redirect_uri", CALLBACK),
                    ("code_verifier", VERIFIER),
                    ("resource", &format!("{}{path}", server.url)),
                ],
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let tokens: serde_json::Value = response.json().await.unwrap();
        let headers = [(
            "authorization".parse().unwrap(),
            format!("Bearer {}", tokens["access_token"].as_str().unwrap())
                .parse()
                .unwrap(),
        )]
        .into_iter()
        .collect();
        assert!(
            resolve_caller_for_resource(&server.state, &headers, auth::Scope::Mcp, path)
                .await
                .is_ok()
        );
        assert!(
            resolve_caller_for_resource(&server.state, &headers, auth::Scope::Mcp, "/mcp")
                .await
                .is_err()
        );
        let refresh = tokens["refresh_token"].as_str().unwrap();
        assert_eq!(
            server.refresh(&id, refresh).await.status(),
            StatusCode::BAD_REQUEST
        );
        let response = server
            .post(
                "/oauth/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &id),
                    ("refresh_token", refresh),
                ],
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn discovery_login_consent_and_mcp_initialize() {
    let mut server = Server::new(true).await;
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let metadata: serde_json::Value = server
            .client
            .get(format!("{}{path}", server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metadata["resource"], format!("{}/mcp", server.url));
        assert_eq!(metadata["authorization_servers"], json!([server.url]));
    }
    let metadata: serde_json::Value = server
        .client
        .get(format!(
            "{}/.well-known/oauth-authorization-server",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        metadata["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
    assert_eq!(metadata["client_id_metadata_document_supported"], true);
    let missing = server
        .client
        .post(format!("{}/mcp", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        missing.headers()["www-authenticate"],
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"mcp\"",
            server.url
        )
    );
    let id = server.register().await;
    let tokens = server.tokens(&id).await;
    let access = tokens["access_token"].as_str().unwrap();
    assert_eq!(server.check(access).await.status(), StatusCode::OK);
    let response=server.client.post(format!("{}/mcp",server.url)).bearer_auth(access).header("accept","application/json, text/event-stream").json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"oauth-test","version":"1"}}})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();
    let keys = server.store.list_api_keys().await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].name, "OAuth: Test client");
    assert!(keys[0].last_used_at.is_some());
    let grant = sqlx::query("SELECT subject,resource FROM oauth_grant WHERE id=?")
        .bind(&keys[0].id)
        .fetch_one(server.store.pool())
        .await
        .unwrap();
    assert_eq!(grant.get::<String, _>("subject"), OWNER);
    assert_eq!(
        grant.get::<String, _>("resource"),
        format!("{}/mcp", server.url)
    );
    let saved: Vec<String> = sqlx::query_scalar("SELECT hash FROM oauth_token")
        .fetch_all(server.store.pool())
        .await
        .unwrap();
    assert!(saved.iter().all(|hash| !hash.contains(access)));
    let response = server
        .client
        .get(format!("{}/admin/keys", server.url))
        .header("cookie", server.cookie())
        .send()
        .await
        .unwrap();
    let inventory: serde_json::Value = response.json().await.unwrap();
    assert!(inventory["keys"][0]["createdAt"].is_string());
    assert!(inventory["keys"][0]["lastUsedAt"].is_string());
}

#[tokio::test]
async fn pkce_binding_and_code_replay() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let code = server.code(&id, "mcp").await;
    assert_eq!(
        server.exchange(&id, &code, "wrong").await.status(),
        StatusCode::BAD_REQUEST
    );
    let other_id = server.register().await;
    assert_eq!(
        server.exchange(&other_id, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &id),
                ("code", &code),
                ("redirect_uri", "https://evil.example/callback"),
                ("code_verifier", VERIFIER),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let tokens: serde_json::Value = server
        .exchange(&id, &code, VERIFIER)
        .await
        .json()
        .await
        .unwrap();
    let access = tokens["access_token"].as_str().unwrap();
    assert_eq!(server.check(access).await.status(), StatusCode::OK);
    assert_eq!(
        server.exchange(&id, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        server.check(access).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .refresh(&id, tokens["refresh_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn refresh_rotation_reuse_and_concurrent_redemption() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let tokens = server.tokens(&id).await;
    let refresh = tokens["refresh_token"].as_str().unwrap();
    assert_eq!(
        server.refresh("other-client", refresh).await.status(),
        StatusCode::BAD_REQUEST
    );
    let response = server.refresh(&id, refresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    let rotated: serde_json::Value = response.json().await.unwrap();
    assert_ne!(tokens["refresh_token"], rotated["refresh_token"]);
    assert_eq!(
        server.refresh(&id, refresh).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        server
            .check(rotated["access_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .refresh(&id, rotated["refresh_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let tokens = server.tokens(&id).await;
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let (a, b) = tokio::join!(server.refresh(&id, refresh), server.refresh(&id, refresh));
    assert!([a.status(), b.status()].contains(&StatusCode::OK));
    assert!([a.status(), b.status()].contains(&StatusCode::BAD_REQUEST));
    assert_eq!(
        server
            .check(tokens["access_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn audience_expiry_subject_scope_and_revocation() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let tokens = server.tokens(&id).await;
    let access = tokens["access_token"].as_str().unwrap();
    let key = server.store.list_api_keys().await.unwrap().remove(0);
    for (column, value) in [
        ("resource", "https://other.example/mcp"),
        ("subject", "another-owner"),
    ] {
        let query = if column == "resource" {
            "UPDATE oauth_grant SET resource=? WHERE id=?"
        } else {
            "UPDATE oauth_grant SET subject=? WHERE id=?"
        };
        sqlx::query(query)
            .bind(value)
            .bind(&key.id)
            .execute(server.store.pool())
            .await
            .unwrap();
        let response = server.check(access).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers()["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("error=\"invalid_token\""));
        sqlx::query(query)
            .bind(if column == "resource" {
                format!("{}/mcp", server.url)
            } else {
                OWNER.to_string()
            })
            .bind(&key.id)
            .execute(server.store.pool())
            .await
            .unwrap();
    }
    sqlx::query("UPDATE oauth_token SET expires_at=0 WHERE hash=?")
        .bind(auth::hash_key(access))
        .execute(server.store.pool())
        .await
        .unwrap();
    assert_eq!(
        server.check(access).await.status(),
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("UPDATE oauth_token SET expires_at=?,scope='accounts:manage' WHERE hash=?")
        .bind(Utc::now().timestamp() + 3600)
        .bind(auth::hash_key(access))
        .execute(server.store.pool())
        .await
        .unwrap();
    let response = server.check(access).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .contains("insufficient_scope"));
    sqlx::query("UPDATE oauth_token SET scope='mcp' WHERE hash=?")
        .bind(auth::hash_key(access))
        .execute(server.store.pool())
        .await
        .unwrap();
    assert_eq!(server.check(access).await.status(), StatusCode::OK);
    assert_eq!(
        server
            .post(
                "/oauth/revoke",
                &[("client_id", "other-client"), ("token", access)]
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(server.check(access).await.status(), StatusCode::OK);
    assert_eq!(
        server
            .post("/oauth/revoke", &[("client_id", &id), ("token", access)])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        server.check(access).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let tokens = server.tokens(&id).await;
    let key = server.store.list_api_keys().await.unwrap().pop().unwrap();
    let response = server
        .client
        .post(format!("{}/admin/keys/{}/revoke", server.url, key.id))
        .header("cookie", server.cookie())
        .header("x-csrf-token", &server.cookies["fetchira_csrf"])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        server
            .check(tokens["access_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn oauth_disabled_and_api_key_compatibility() {
    for enabled in [false, true] {
        let server = Server::new(enabled).await;
        if !enabled {
            for path in [
                "/.well-known/oauth-protected-resource",
                "/.well-known/oauth-protected-resource/mcp",
                "/.well-known/oauth-authorization-server",
                "/oauth/authorize",
            ] {
                assert_eq!(
                    server
                        .client
                        .get(format!("{}{path}", server.url))
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::NOT_FOUND
                );
            }
            let response = server.check("invalid").await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(!response.headers().contains_key("www-authenticate"));
        }
        let key = auth::generate_key("legacy", [auth::Scope::Mcp]).unwrap();
        server.store.save_api_key(&key, "Legacy").await.unwrap();
        assert_eq!(server.check(&key.plaintext).await.status(), StatusCode::OK);
        server.store.revoke_api_key(&key.id).await.unwrap();
        assert_eq!(
            server.check(&key.plaintext).await.status(),
            if enabled {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
}

#[tokio::test]
async fn invalid_authorization_redirects_and_consent_csrf() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    for (name, value, error) in [
        ("code_challenge_method", "plain", "invalid_request"),
        ("code_challenge", "", "invalid_request"),
        ("scope", "server:update", "invalid_scope"),
        ("resource", "https://other.example/mcp", "invalid_target"),
        ("response_type", "token", "unsupported_response_type"),
    ] {
        let challenge = auth::hash_key(VERIFIER);
        let mut pairs = vec![
            ("client_id", id.as_str()),
            ("redirect_uri", CALLBACK),
            ("response_type", "code"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", server.url.as_str()),
            ("scope", "mcp"),
        ];
        pairs.retain(|(key, _)| *key != "resource" && *key != name);
        pairs.push((name, value));
        let response = server
            .client
            .get(format!(
                "{}/oauth/authorize?{}",
                server.url,
                encoded(&pairs)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key("location"));
        let html = response.text().await.unwrap();
        assert!(html.contains("Continue to chatgpt.com"));
        assert!(html.contains(&format!("error={error}")));
    }
    let missing = server
        .client
        .get(format!(
            "{}/oauth/authorize?{}",
            server.url,
            encoded(&[("client_id", &id), ("redirect_uri", CALLBACK)])
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let html = missing.text().await.unwrap();
    assert!(html.contains("Continue to chatgpt.com"));
    assert!(html.contains("error=invalid_request"));
    let response = server
        .client
        .get(format!(
            "{}/oauth/authorize?{}",
            server.url,
            encoded(&[
                ("client_id", &id),
                ("redirect_uri", "https://evil.example/callback"),
                ("response_type", "code")
            ])
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("location"));
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    assert_eq!(
        server
            .post(
                "/oauth/authorize",
                &[
                    ("ticket", &ticket),
                    ("csrf", "wrong"),
                    ("action", "login"),
                    ("password", PASSWORD)
                ]
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = server
        .client
        .post(format!("{}/oauth/authorize", server.url))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(encoded(&[
            ("ticket", &ticket),
            ("csrf", &csrf),
            ("action", "login"),
            ("password", PASSWORD),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let _ = server.tokens(&id).await;
    let (ticket, csrf, html) = server.begin(&id, "mcp").await;
    assert!(!html.contains("name=\"password\""));
    let response = server
        .post(
            "/oauth/authorize",
            &[("ticket", &ticket), ("csrf", &csrf), ("action", "deny")],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(response.headers()["location"]
        .to_str()
        .unwrap()
        .contains("error=access_denied"));
}

#[tokio::test]
async fn cimd_flow_and_metadata_limits() {
    let mut server = Server::new(true).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let id = format!("http://{}/client.json", listener.local_addr().unwrap());
    let metadata =
        json!({"client_id":id,"client_name":"<script>client</script>","redirect_uris":[CALLBACK]});
    let app=AxumRouter::new().route("/client.json",get(move ||{let metadata=metadata.clone();async move{Json(metadata)}})).route("/large.json",get(||async{"x".repeat(BODY_LIMIT+1)})).route("/redirect.json",get(||async{Redirect::temporary("http://169.254.169.254/")})).route("/wrong.json",get(||async{Json(json!({"client_id":"https://other.example/client.json","redirect_uris":[CALLBACK]}))}));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let tokens = server.tokens(&id).await;
    assert_eq!(
        server
            .check(tokens["access_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::OK
    );
    for name in ["large.json", "redirect.json", "wrong.json"] {
        assert!(fetch_client(&id.replace("client.json", name))
            .await
            .is_err());
    }
    task.abort();
}

#[tokio::test]
async fn public_registration_validation_size_and_cors() {
    let server = Server::new(true).await;
    for path in ["/oauth/token", "/oauth/revoke"] {
        let response = server.post(path, &[]).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"],
            "invalid_request"
        );
    }

    for metadata in [
        json!({"redirect_uris":["http://example.com/callback"]}),
        json!({"redirect_uris":["https://example.com/callback#fragment"]}),
        json!({"redirect_uris":[CALLBACK],"token_endpoint_auth_method":"client_secret_post"}),
    ] {
        let response = server
            .client
            .post(format!("{}/oauth/register", server.url))
            .json(&metadata)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = server
        .client
        .post(format!("{}/oauth/register", server.url))
        .header("content-type", "application/json")
        .body("x".repeat(BODY_LIMIT + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let response = server
        .client
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/oauth/token", server.url),
        )
        .header("origin", "http://localhost:6274")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
}

#[test]
fn redirect_matching_and_ssrf_addresses() {
    for host in ["127.0.0.1", "[::1]", "localhost"] {
        assert!(redirect_matches(
            &format!("http://{host}:3000/callback?x=1"),
            &format!("http://{host}:4000/callback?x=1")
        ));
        assert!(!redirect_matches(
            &format!("http://{host}:3000/callback?x=1"),
            &format!("http://{host}:4000/callback?x=2")
        ));
    }
    assert!(!redirect_matches(
        "https://example.com:3000/callback",
        "https://example.com:4000/callback"
    ));
    assert!(!redirect_matches(
        "http://localhost:3000/callback",
        "http://LOCALHOST:4000/callback"
    ));
    assert!(!redirect_matches(
        "http://localhost:3000/%63allback",
        "http://localhost:4000/callback"
    ));
    assert!(!redirect_matches(
        "HTTP://localhost:3000/callback",
        "http://localhost:4000/callback"
    ));
    for ip in [
        "0.0.0.0",
        "10.1.2.3",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.168.1.1",
        "192.0.0.1",
        "192.0.2.1",
        "198.18.0.1",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::ffff:127.0.0.1",
        "fc00::1",
        "fe80::1",
        "2001:db8::1",
        "2002:7f00:1::1",
    ] {
        assert!(!public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        assert!(public_ip(ip.parse().unwrap()), "{ip}");
    }
}

#[tokio::test]
async fn expired_codes_wrong_token_resource_and_scope_narrowing() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let (_, _, html) = server.begin(&id, "mcp accounts:manage").await;
    assert!(html.contains("can replace provider credentials and delete provider accounts"));
    assert!(html.contains("30 days"));
    let code = server.code(&id, "mcp accounts:manage").await;
    sqlx::query("UPDATE oauth_token SET expires_at=0 WHERE hash=?")
        .bind(auth::hash_key(&code))
        .execute(server.store.pool())
        .await
        .unwrap();
    assert_eq!(
        server.exchange(&id, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
    let code = server.code(&id, "mcp accounts:manage").await;
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &id),
                ("code", &code),
                ("redirect_uri", CALLBACK),
                ("code_verifier", VERIFIER),
                ("resource", "https://other.example/mcp"),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["error"],
        "invalid_target"
    );
    let tokens: serde_json::Value = server
        .exchange(&id, &code, VERIFIER)
        .await
        .json()
        .await
        .unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", refresh),
                ("scope", "server:update"),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", refresh),
                ("scope", "mcp"),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let tokens: serde_json::Value = response.json().await.unwrap();
    assert_eq!(tokens["scope"], "mcp");
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
                ("scope", "accounts:manage"),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn oauth_quota_and_session_bound_consent() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let tokens = server.tokens(&id).await;
    let access = tokens["access_token"].as_str().unwrap();
    let key = server.store.list_api_keys().await.unwrap().remove(0);
    sqlx::query("UPDATE api_key SET rpm=1 WHERE id=?")
        .bind(&key.id)
        .execute(server.store.pool())
        .await
        .unwrap();
    assert_eq!(server.check(access).await.status(), StatusCode::OK);
    assert_eq!(
        server.check(access).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    let other = random();
    server
        .store
        .save_admin_session(
            &auth::hash_key(&other),
            &(Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        )
        .await
        .unwrap();
    server.cookies.insert("fetchira_admin".into(), other);
    assert_eq!(
        server
            .post(
                "/oauth/authorize",
                &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")]
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn consent_limits_grants_per_subject() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let _ = server.tokens(&id).await;
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<19) INSERT INTO oauth_grant SELECT 'extra-'||i,client_id,subject,resource,scope,created_at,expires_at FROM oauth_grant,n WHERE id NOT LIKE 'extra-%'").execute(server.store.pool()).await.unwrap();
    sqlx::query("INSERT INTO api_key(id,name,secret_hash,scopes,created_at) SELECT id,id,id,'mcp',datetime('now') FROM oauth_grant WHERE id LIKE 'extra-%'").execute(server.store.pool()).await.unwrap();
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    let response = server
        .post(
            "/oauth/authorize",
            &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    sqlx::query("UPDATE api_key SET revoked=1 WHERE id='extra-1'")
        .execute(server.store.pool())
        .await
        .unwrap();
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    let response = server
        .post(
            "/oauth/authorize",
            &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn registration_cap_and_unused_pruning() {
    let server = Server::new(true).await;
    let now = Utc::now().timestamp();
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000) INSERT INTO oauth_client (id,metadata,created_at,last_used_at) SELECT CAST(i AS TEXT),'{}',?,? FROM n")
        .bind(now).bind(now).execute(server.store.pool()).await.unwrap();
    let metadata = json!({"redirect_uris":[CALLBACK]});
    let response = server
        .client
        .post(format!("{}/oauth/register", server.url))
        .json(&metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_client WHERE id='1'")
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        0
    );
    sqlx::query("UPDATE oauth_client SET created_at=0,last_used_at=? WHERE id='2'")
        .bind(now)
        .execute(server.store.pool())
        .await
        .unwrap();
    let response = server
        .client
        .post(format!("{}/oauth/register", server.url))
        .json(&metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_client")
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        1000
    );
}

#[tokio::test]
async fn shared_login_backoff_and_fifth_attempt_consent() {
    let mut server = Server::new(true).await;
    let mut statuses = Vec::new();
    for _ in 0..5 {
        let attempts = (0..8).map(|_| {
            server
                .client
                .post(format!("{}/admin/login", server.url))
                .json(&json!({"password":"wrong-password"}))
                .send()
        });
        for response in futures_util::future::join_all(attempts).await {
            statuses.push(response.unwrap().status());
        }
    }
    assert!(statuses.contains(&StatusCode::TOO_MANY_REQUESTS));
    assert!(statuses.iter().all(|status| matches!(
        *status,
        StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS
    )));
    let response = server
        .client
        .post(format!("{}/admin/login", server.url))
        .json(&json!({"password":PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let id = server.register().await;
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    for _ in 0..4 {
        assert_eq!(
            server
                .post(
                    "/oauth/authorize",
                    &[
                        ("ticket", &ticket),
                        ("csrf", &csrf),
                        ("action", "login"),
                        ("password", "wrong-password")
                    ]
                )
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let response = server
        .post(
            "/oauth/authorize",
            &[
                ("ticket", &ticket),
                ("csrf", &csrf),
                ("action", "login"),
                ("password", PASSWORD),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    server.absorb(&response);
    let csrf = hidden(&response.text().await.unwrap(), "csrf");
    assert_eq!(
        server
            .post(
                "/oauth/authorize",
                &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")]
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn pending_consent_is_bounded_across_subject_sessions() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let _ = server.tokens(&id).await;
    for index in 0..15 {
        let token = random();
        server
            .store
            .save_admin_session(
                &auth::hash_key(&token),
                &(Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            )
            .await
            .unwrap();
        server.cookies.insert("fetchira_admin".into(), token);
        let _ = server.begin(&id, "mcp").await;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM oauth_pending WHERE subject='owner'"
            )
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
            (index + 1).min(10)
        );
    }
}

#[tokio::test]
async fn pending_flood_preserves_authenticated_consent() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let _ = server.tokens(&id).await;
    for _ in 0..10 {
        let _ = server.begin(&id, "mcp").await;
    }
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<999) INSERT INTO oauth_pending (id,request,browser_hash,csrf_hash,expires_at) SELECT CAST(i AS TEXT),'{}','','',? FROM n")
        .bind(Utc::now().timestamp()+600).execute(server.store.pool()).await.unwrap();
    let challenge = auth::hash_key(VERIFIER);
    for _ in 0..10 {
        let response = server
            .client
            .get(format!(
                "{}/oauth/authorize?{}",
                server.url,
                encoded(&[
                    ("client_id", &id),
                    ("redirect_uri", CALLBACK),
                    ("response_type", "code"),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256")
                ])
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_pending")
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        1000
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM oauth_pending WHERE session_hash IS NOT NULL"
        )
        .fetch_one(server.store.pool())
        .await
        .unwrap(),
        1
    );
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    assert_eq!(
        server
            .post(
                "/oauth/authorize",
                &[("ticket", &ticket), ("csrf", &csrf), ("action", "approve")]
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn defaults_scopes_optional_redirect_and_bounded_expiry() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let query = encoded(&[
        ("client_id", &id),
        ("redirect_uri", CALLBACK),
        ("response_type", "code"),
        ("code_challenge", &auth::hash_key(VERIFIER)),
        ("code_challenge_method", "S256"),
    ]);
    let response = server
        .client
        .get(format!("{}/oauth/authorize?{query}", server.url))
        .send()
        .await
        .unwrap();
    let csp = response.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(!csp.contains("form-action"));
    let html = response.text().await.unwrap();
    assert!(html.contains("Permissions: mcp</p>"));
    assert!(!html.contains("accounts:manage"));
    let code = server.code(&id, "mcp").await;
    let key = server.store.list_api_keys().await.unwrap().pop().unwrap();
    let expiry = Utc::now() + chrono::Duration::seconds(60);
    sqlx::query("UPDATE api_key SET expires_at=? WHERE id=?")
        .bind(expiry.to_rfc3339())
        .bind(&key.id)
        .execute(server.store.pool())
        .await
        .unwrap();
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &id),
                ("code", &code),
                ("code_verifier", VERIFIER),
                (
                    "resource",
                    &format!("{}/mcp", server.url.replacen("http", "HTTP", 1)),
                ),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let tokens: serde_json::Value = response.json().await.unwrap();
    assert!((1..=60).contains(&tokens["expires_in"].as_i64().unwrap()));
    let access = tokens["access_token"].as_str().unwrap();
    assert_eq!(
        server
            .client
            .post(format!("{}/mcp", server.url))
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
            .header("authorization", format!("bEaReR {access}"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let response = server
        .client
        .get(format!("{}/admin/scoped", server.url))
        .bearer_auth(access)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .contains("scope=\"accounts:manage\""));
    let response = server
        .post(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
                ("client_secret", "wrong"),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key("www-authenticate"));
    assert!(redirect_uri("cursor://anysphere.cursor-mcp/oauth/callback").is_some());
    assert!(redirect_uri("com.example.app:/oauth2redirect").is_some());
    assert!(redirect_uri("javascript:alert(1)").is_none());
    assert!(!redirect_matches(
        "cursor://app/callback",
        "cursor://app/callback/"
    ));
    assert!(resource_matches(
        "HTTPS://MCP.EXAMPLE.COM/mcp",
        "https://mcp.example.com/mcp"
    ));
    assert!(!resource_matches(
        "https://mcp.example.com/MCP",
        "https://mcp.example.com/mcp"
    ));
}

#[tokio::test]
async fn registration_rate_and_unauthorized_usage_do_not_keep_junk() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    sqlx::query("UPDATE oauth_client SET last_used_at=0 WHERE id=?")
        .bind(&id)
        .execute(server.store.pool())
        .await
        .unwrap();
    let _ = server.begin(&id, "mcp").await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT last_used_at FROM oauth_client WHERE id=?")
            .bind(&id)
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        0
    );
    let mut rejected = 0;
    for _ in 0..60 {
        let response = server
            .client
            .post(format!("{}/oauth/register", server.url))
            .json(&json!({"redirect_uris":[CALLBACK]}))
            .send()
            .await
            .unwrap();
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            rejected += 1;
        } else {
            assert_eq!(response.status(), StatusCode::CREATED);
        }
    }
    assert!(rejected > 0);
    sqlx::query("UPDATE oauth_client SET created_at=?,last_used_at=? WHERE id=?")
        .bind(Utc::now().timestamp() - 3601)
        .bind(Utc::now().timestamp())
        .bind(&id)
        .execute(server.store.pool())
        .await
        .unwrap();
    cleanup(&server.store).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_client WHERE id=?")
            .bind(&id)
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn cimd_lru_cache_policy_and_pending_snapshot() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut server = Server::new(true).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prefix = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let reads = count.clone();
    let base = prefix.clone();
    let app=AxumRouter::new().route("/{name}", get(move |axum::extract::Path(name): axum::extract::Path<String>| {
        let base=base.clone();let reads=reads.clone();
        async move {
            reads.fetch_add(1,Ordering::Relaxed);
            let control=if name=="no-store" {"no-store"} else if name=="short" {"max-age=1"} else {"max-age=900"};
            let mut response=Json(json!({"client_id":format!("{base}/{name}"),"client_name":"Safe\u{202e}\nname","redirect_uris":[CALLBACK]})).into_response();
            response.headers_mut().insert("cache-control",axum::http::HeaderValue::from_static(control));response
        }
    }));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let id = format!("{prefix}/cached");
    let client = find_client(&server.state, &id).await.unwrap();
    assert_eq!(client.client_name, "Safename");
    let _ = find_client(&server.state, &id).await.unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    for _ in 0..2 {
        let _ = find_client(&server.state, &format!("{prefix}/no-store"))
            .await
            .unwrap();
    }
    assert_eq!(count.load(Ordering::Relaxed), 3);
    let _ = find_client(&server.state, &format!("{prefix}/short"))
        .await
        .unwrap();
    assert!(
        server.state.oauth.as_ref().unwrap().clients.lock().await[&format!("{prefix}/short")].0
            <= Instant::now() + Duration::from_secs(1)
    );
    {
        let mut cache = server.state.oauth.as_ref().unwrap().clients.lock().await;
        cache.clear();
        for n in 0..128 {
            cache.insert(
                format!("cached-{n}"),
                (
                    Instant::now() + Duration::from_secs(300),
                    Instant::now(),
                    client.clone(),
                ),
            );
        }
        cache.get_mut("cached-0").unwrap().1 = Instant::now() - Duration::from_secs(60);
    }
    let _ = find_client(&server.state, &id).await.unwrap();
    {
        let cache = server.state.oauth.as_ref().unwrap().clients.lock().await;
        assert_eq!(cache.len(), 128);
        assert!(!cache.contains_key("cached-0"));
        assert!(cache.contains_key(&id));
    }
    let (ticket, csrf, _) = server.begin(&id, "mcp").await;
    server
        .state
        .oauth
        .as_ref()
        .unwrap()
        .clients
        .lock()
        .await
        .clear();
    task.abort();
    let response = server
        .post(
            "/oauth/authorize",
            &[
                ("ticket", &ticket),
                ("csrf", &csrf),
                ("action", "login"),
                ("password", PASSWORD),
            ],
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn refresh_rate_and_expired_family_cleanup() {
    let mut server = Server::new(true).await;
    let id = server.register().await;
    let mut tokens = server.tokens(&id).await;
    for _ in 0..30 {
        let response = server
            .refresh(&id, tokens["refresh_token"].as_str().unwrap())
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        tokens = response.json().await.unwrap();
    }
    assert_eq!(
        server
            .refresh(&id, tokens["refresh_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        server
            .check(tokens["access_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::OK
    );
    let key = server.store.list_api_keys().await.unwrap().pop().unwrap();
    sqlx::query("UPDATE oauth_token SET expires_at=0 WHERE kind='access'")
        .execute(server.store.pool())
        .await
        .unwrap();
    cleanup(&server.store).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_token WHERE kind='access'")
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        0
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_token WHERE used_at IS NOT NULL")
            .fetch_one(server.store.pool())
            .await
            .unwrap()
            > 0
    );
    server.store.revoke_api_key(&key.id).await.unwrap();
    cleanup(&server.store).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM oauth_token")
            .fetch_one(server.store.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn gateway_authorization_requires_passkey_session() {
    use tower::ServiceExt;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};
    let server = Server::new(true).await;
    let mut st = server.state.clone();
    let origin: reqwest::Url = "https://gateway.example".parse().unwrap();
    let identity =
        crate::gateway::identity::Identity::open(&server.home.join("identity.db"), &origin)
            .await
            .unwrap();
    st.identity = Some(identity.clone());
    st.oauth = Some(Arc::new(OAuthState::new(
        origin.origin().ascii_serialization(),
    )));
    let client = Client {
        client_id: "gateway-client".into(),
        client_name: "Client".into(),
        redirect_uris: vec![CALLBACK.into()],
        token_endpoint_auth_method: None,
        grant_types: None,
        response_types: None,
    };
    sqlx::query("INSERT INTO oauth_client(id,metadata,created_at,last_used_at) VALUES (?,?,?,?)")
        .bind(&client.client_id)
        .bind(serde_json::to_string(&client).unwrap())
        .bind(Utc::now().timestamp())
        .bind(Utc::now().timestamp())
        .execute(st.store.pool())
        .await
        .unwrap();
    let admin = super::super::admin_login(
        State(st.clone()),
        Json(super::super::LoginRequest {
            password: PASSWORD.into(),
            remember: false,
        }),
    )
    .await;
    assert_eq!(admin.status(), StatusCode::UNAUTHORIZED);
    let old = super::super::issue_admin_session(&st, "test", false).await;
    let admin_cookie = old
        .headers()
        .get_all("set-cookie")
        .iter()
        .find_map(|h| {
            h.to_str()
                .unwrap()
                .split(';')
                .next()
                .filter(|c| c.starts_with("fetchira_admin="))
        })
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("cookie", admin_cookie.parse().unwrap());
    assert!(!super::super::require_admin(&st, &headers).await);
    let app = routes(true)
        .merge(crate::gateway::routes(Some(identity.clone())))
        .with_state(st.clone());
    let query = encoded(&[
        ("client_id", &client.client_id),
        ("redirect_uri", CALLBACK),
        ("response_type", "code"),
        ("code_challenge", &auth::hash_key(VERIFIER)),
        ("code_challenge_method", "S256"),
        ("scope", "mcp"),
        ("resource", "https://gateway.example/mcp/directory/openai"),
    ]);
    let uri = format!("/oauth/authorize?{query}");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&uri)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.headers()["location"]
        .to_str()
        .unwrap()
        .starts_with("https://gateway.example/identity/login?next="));
    let link = identity.mint_voucher("tenant").await.unwrap();
    let voucher = link.split_once('#').unwrap().1;
    let (id, options) = identity
        .register_start("browser", Some(voucher), None)
        .await
        .unwrap();
    let credential = SoftPasskey::new(true)
        .do_registration(origin, options)
        .unwrap();
    let (subject, token) = identity
        .register_finish("browser", &id, Some(voucher), &credential)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&uri)
                .header("cookie", format!("__Host-fetchira_session={token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let browser = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("Admin password"));
    assert!(html.contains("Approve"));
    let ticket = hidden(&html, "ticket");
    let csrf = hidden(&html, "csrf");
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20) INSERT INTO oauth_grant SELECT 'stale-'||i,'gateway-client',?,'https://gateway.example/mcp','mcp',unixepoch(),unixepoch()+3600 FROM n").bind(&subject).execute(st.store.pool()).await.unwrap();
    sqlx::query("INSERT INTO api_key(id,name,secret_hash,scopes,created_at) SELECT id,id,id,'mcp',datetime('now') FROM oauth_grant WHERE id LIKE 'stale-%'").execute(st.store.pool()).await.unwrap();
    let mut code = String::new();
    for (origin, action, expected) in [
        ("https://wrong.example", "approve", StatusCode::FORBIDDEN),
        ("https://gateway.example", "login", StatusCode::FORBIDDEN),
        ("https://gateway.example", "approve", StatusCode::SEE_OTHER),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/oauth/authorize")
                    .header("origin", origin)
                    .header(
                        "cookie",
                        format!("{browser}; __Host-fetchira_session={token}"),
                    )
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(encoded(&[
                        ("ticket", &ticket),
                        ("csrf", &csrf),
                        ("action", action),
                        ("password", PASSWORD),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::SEE_OTHER {
            code = reqwest::Url::parse(response.headers()["location"].to_str().unwrap())
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "code")
                .unwrap()
                .1
                .into_owned();
        }
    }
    sqlx::query("DELETE FROM oauth_grant WHERE id LIKE 'stale-%'")
        .execute(st.store.pool())
        .await
        .unwrap();
    let bound: String = sqlx::query_scalar("SELECT subject FROM oauth_grant")
        .fetch_one(st.store.pool())
        .await
        .unwrap();
    assert_eq!(bound, subject);
    let mut refresh = String::new();
    for grant_type in ["authorization_code", "refresh_token"] {
        let secret = if grant_type == "authorization_code" {
            code.clone()
        } else {
            refresh.clone()
        };
        for (column, value) in [
            ("subject", OWNER),
            ("subject", "unknown"),
            (
                "resource",
                "https://gateway.example/mcp/directory/anthropic",
            ),
            ("subject", subject.as_str()),
        ] {
            if column == "subject" {
                sqlx::query("UPDATE oauth_grant SET subject=?")
                    .bind(value)
                    .execute(st.store.pool())
                    .await
                    .unwrap();
            } else {
                sqlx::query("UPDATE oauth_grant SET subject=?")
                    .bind(&subject)
                    .execute(st.store.pool())
                    .await
                    .unwrap();
                sqlx::query("UPDATE oauth_grant SET resource=?")
                    .bind(value)
                    .execute(st.store.pool())
                    .await
                    .unwrap();
            }
            if value == subject {
                sqlx::query("UPDATE oauth_grant SET resource='https://gateway.example/mcp/directory/openai'").execute(st.store.pool()).await.unwrap();
            }
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/oauth/token")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(axum::body::Body::from(encoded(&[
                            ("grant_type", grant_type),
                            ("client_id", &client.client_id),
                            ("code", &secret),
                            ("refresh_token", &secret),
                            ("code_verifier", VERIFIER),
                            ("redirect_uri", CALLBACK),
                            ("resource", "https://gateway.example/mcp/directory/openai"),
                        ])))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if value == subject {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                }
            );
            if value == subject {
                let tokens: serde_json::Value = serde_json::from_slice(
                    &axum::body::to_bytes(response.into_body(), 65536)
                        .await
                        .unwrap(),
                )
                .unwrap();
                refresh = tokens["refresh_token"].as_str().unwrap().into();
                let mut headers = HeaderMap::new();
                headers.insert(
                    "authorization",
                    format!("Bearer {}", tokens["access_token"].as_str().unwrap())
                        .parse()
                        .unwrap(),
                );
                assert!(resolve_caller_for_resource(
                    &st,
                    &headers,
                    auth::Scope::Mcp,
                    "/mcp/directory/openai"
                )
                .await
                .is_ok());
                assert!(resolve_caller_for_resource(
                    &st,
                    &headers,
                    auth::Scope::Mcp,
                    "/mcp/directory/anthropic"
                )
                .await
                .is_err());
                for invalid in [OWNER, "unknown"] {
                    sqlx::query("UPDATE oauth_grant SET subject=?")
                        .bind(invalid)
                        .execute(st.store.pool())
                        .await
                        .unwrap();
                    assert!(resolve_caller_for_resource(
                        &st,
                        &headers,
                        auth::Scope::Mcp,
                        "/mcp/directory/openai"
                    )
                    .await
                    .is_err());
                }
                sqlx::query("UPDATE oauth_grant SET subject=?")
                    .bind(&subject)
                    .execute(st.store.pool())
                    .await
                    .unwrap();
            }
        }
    }
    let grant: String = sqlx::query_scalar("SELECT id FROM identity_grant LIMIT 1")
        .fetch_one(&identity.pool)
        .await
        .unwrap();
    identity.remove_other_factors(&token).await.unwrap();
    assert!(identity.grant(&grant, None, false).await.is_err());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(encoded(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", &client.client_id),
                    ("refresh_token", &refresh),
                    ("resource", "https://gateway.example/mcp/directory/openai"),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    identity
        .bind_grant(
            "new-authorization",
            &subject,
            "https://gateway.example/mcp/directory/openai",
            &["mcp".into()],
        )
        .await
        .unwrap();
    assert!(identity
        .grant("new-authorization", None, false)
        .await
        .is_ok());
    let codes = identity.recovery_codes(&token).await.unwrap();
    let (_, recovery) = identity.recover(&codes[0]).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "cookie",
        format!("__Host-fetchira_session={recovery}")
            .parse()
            .unwrap(),
    );
    assert!(browser_session(&st, &headers).await.is_none());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&uri)
                .header("cookie", format!("__Host-fetchira_session={token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let pending_cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("origin", "https://gateway.example")
                .header(
                    "cookie",
                    format!("{pending_cookie}; __Host-fetchira_session={recovery}"),
                )
                .header("content-type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(encoded(&[
                    ("ticket", &hidden(&html, "ticket")),
                    ("csrf", &hidden(&html, "csrf")),
                    ("action", "approve"),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let csrf = crate::gateway::identity::random();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/identity/logout")
                .header("origin", "https://gateway.example")
                .header("x-csrf-token", &csrf)
                .header(
                    "cookie",
                    format!("__Host-fetchira_session={token}; __Host-fetchira_csrf={csrf}"),
                )
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .ends_with("Max-Age=0"));
    assert!(identity.subject(&token).await.unwrap().is_none());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("origin", "https://gateway.example")
                .header(
                    "cookie",
                    format!("{pending_cookie}; __Host-fetchira_session={token}"),
                )
                .header("content-type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(encoded(&[
                    ("ticket", &hidden(&html, "ticket")),
                    ("csrf", &hidden(&html, "csrf")),
                    ("action", "approve"),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    headers.insert(
        "cookie",
        format!("__Host-fetchira_session={token}").parse().unwrap(),
    );
    assert!(browser_session(&st, &headers).await.is_none());
}

#[tokio::test]
async fn reviewer_password_consent_and_revocation_cover_all_resources() {
    use tower::ServiceExt;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};
    let server = Server::new(true).await;
    let mut st = server.state.clone();
    let public: reqwest::Url = "https://gateway.example".parse().unwrap();
    let path = server.home.join("identity.db");
    let identity = crate::gateway::identity::Identity::open(&path, &public)
        .await
        .unwrap();
    let link = identity.mint_voucher("synthetic").await.unwrap();
    let voucher = link.split_once('#').unwrap().1;
    let (id, options) = identity
        .register_start("browser", Some(voucher), None)
        .await
        .unwrap();
    let credential = SoftPasskey::new(true)
        .do_registration(public.clone(), options)
        .unwrap();
    identity
        .register_finish("browser", &id, Some(voucher), &credential)
        .await
        .unwrap();
    identity
        .set_entitlement("synthetic", "team", false)
        .await
        .unwrap();
    crate::gateway::reviewer::command(vec![
        "create".into(),
        path.display().to_string(),
        "synthetic".into(),
    ])
    .await
    .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let subject: String = sqlx::query_scalar("SELECT subject FROM reviewer_password")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE reviewer_password SET hash=?")
        .bind(auth::hash_password(PASSWORD).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    st.identity = Some(identity.clone());
    st.oauth = Some(Arc::new(OAuthState::new(
        public.origin().ascii_serialization(),
    )));
    st.public_url = Some(public);
    st.socket_root = Some(server.home.join("sockets"));
    let client = Client {
        client_id: "reviewer-client".into(),
        client_name: "Reviewer".into(),
        redirect_uris: vec![CALLBACK.into()],
        token_endpoint_auth_method: None,
        grant_types: None,
        response_types: None,
    };
    sqlx::query("INSERT INTO oauth_client(id,metadata,created_at,last_used_at) VALUES (?,?,?,?)")
        .bind(&client.client_id)
        .bind(serde_json::to_string(&client).unwrap())
        .bind(Utc::now().timestamp())
        .bind(Utc::now().timestamp())
        .execute(st.store.pool())
        .await
        .unwrap();
    let app = routes(true)
        .merge(crate::gateway::routes(Some(identity.clone())))
        .merge(super::super::transport::identity_routes(true))
        .layer(axum::middleware::from_fn_with_state(
            st.clone(),
            super::super::authenticate_inner,
        ))
        .with_state(st.clone());
    let csrf = random();
    let login = serde_json::json!({"subject":subject,"password":PASSWORD}).to_string();
    for origin in ["https://wrong.example", "https://gateway.example"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/identity/login/password")
                    .header("origin", origin)
                    .header("cookie", format!("__Host-fetchira_csrf={csrf}"))
                    .header("x-csrf-token", &csrf)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(login.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if origin == "https://gateway.example" {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    let token = identity
        .password_sign_in(&subject, PASSWORD.into())
        .await
        .unwrap();
    let session = format!("__Host-fetchira_session={token}");
    let mut headers = HeaderMap::new();
    headers.insert(
        "cookie",
        format!("{session}; __Host-fetchira_csrf={csrf}")
            .parse()
            .unwrap(),
    );
    headers.insert("origin", "https://gateway.example".parse().unwrap());
    headers.insert("x-csrf-token", csrf.parse().unwrap());
    assert_eq!(
        super::super::identity::revoke(&st, &headers, "missing")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(super::super::transport::public("/identity/login/password"));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/identity/keys")
                .header("origin", "https://gateway.example")
                .header("cookie", headers["cookie"].clone())
                .header("x-csrf-token", headers["x-csrf-token"].clone())
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"id":"key","name":"Reviewer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    for path in [
        "/t/synthetic/settings",
        "/t/synthetic/settings/key",
        "/t/other/settings",
    ] {
        let response = super::super::transport::gateway(
            &st,
            Request::builder()
                .uri(path)
                .header("cookie", &session)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let mut issued = Vec::new();
    for path in ["/mcp", "/mcp/directory/anthropic", "/mcp/directory/openai"] {
        let resource = format!("https://gateway.example{path}");
        let query = encoded(&[
            ("client_id", &client.client_id),
            ("redirect_uri", CALLBACK),
            ("response_type", "code"),
            ("code_challenge", &auth::hash_key(VERIFIER)),
            ("code_challenge_method", "S256"),
            ("scope", "mcp"),
            ("resource", &resource),
        ]);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/oauth/authorize?{query}"))
                    .header("cookie", &session)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let browser = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/oauth/authorize")
                    .header("origin", "https://gateway.example")
                    .header("cookie", format!("{browser}; {session}"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(encoded(&[
                        ("ticket", &hidden(&html, "ticket")),
                        ("csrf", &hidden(&html, "csrf")),
                        ("action", "approve"),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let code = reqwest::Url::parse(response.headers()["location"].to_str().unwrap())
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "code")
            .unwrap()
            .1
            .into_owned();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/oauth/token")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(encoded(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", &client.client_id),
                        ("code", &code),
                        ("code_verifier", VERIFIER),
                        ("redirect_uri", CALLBACK),
                        ("resource", &resource),
                    ])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let tokens: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", tokens["access_token"].as_str().unwrap())
                .parse()
                .unwrap(),
        );
        assert!(
            resolve_caller_for_resource(&st, &headers, auth::Scope::Mcp, path)
                .await
                .is_ok()
        );
        assert!(
            resolve_caller_for_resource(&st, &headers, auth::Scope::AccountsManage, path)
                .await
                .is_err()
        );
        issued.push((
            path,
            resource,
            headers,
            tokens["refresh_token"].as_str().unwrap().to_string(),
        ));
    }
    for action in ["rotate", "disable"] {
        crate::gateway::reviewer::command(vec![
            action.into(),
            path.display().to_string(),
            "synthetic".into(),
        ])
        .await
        .unwrap();
        assert!(identity.subject(&token).await.unwrap().is_none());
        for (path, resource, headers, refresh) in &issued {
            assert!(
                resolve_caller_for_resource(&st, headers, auth::Scope::Mcp, path)
                    .await
                    .is_err()
            );
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/oauth/token")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(axum::body::Body::from(encoded(&[
                            ("grant_type", "refresh_token"),
                            ("client_id", &client.client_id),
                            ("refresh_token", refresh),
                            ("resource", resource),
                        ])))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }
    pool.close().await;
}

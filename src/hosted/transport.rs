use super::*;
use crate::gateway::proxy::{self, Context};

pub(super) async fn gateway(st: &HostedState, req: Request<axum::body::Body>) -> Response {
    let private = req.uri().path().strip_prefix("/t/").is_some_and(|path| {
        path.split_once('/')
            .is_some_and(|(_, tail)| tail.starts_with("settings"))
    });
    let mut response = dispatch(st, req).await;
    if private {
        response
            .headers_mut()
            .insert("cache-control", http::HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            "referrer-policy",
            http::HeaderValue::from_static("no-referrer"),
        );
    }
    response
}

async fn export_mutation(
    identity: &crate::gateway::identity::Identity,
    req: &mut Request<axum::body::Body>,
) -> bool {
    let mut headers = req.headers().clone();
    if !headers.contains_key("x-csrf-token") {
        let body = std::mem::replace(req.body_mut(), axum::body::Body::empty());
        let Ok(body) = axum::body::to_bytes(body, 4096).await else {
            return false;
        };
        let Ok(text) = std::str::from_utf8(&body) else {
            return false;
        };
        let mut form = reqwest::Url::parse("http://localhost/").unwrap();
        form.set_query(Some(text));
        let fields: Vec<_> = form
            .query_pairs()
            .filter(|(key, _)| key == "csrf")
            .collect();
        if fields.len() == 1 {
            if let Ok(token) = fields[0].1.parse() {
                headers.insert("x-csrf-token", token);
            }
        }
        *req.body_mut() = axum::body::Body::from(body);
    }
    let Some(csrf) = crate::gateway::cookie(&headers, "__Host-fetchira_csrf") else {
        return false;
    };
    let Some(session) = crate::gateway::session(&headers) else {
        return false;
    };
    if !headers
        .get("x-csrf-token")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|token| {
            auth::constant_time_eq(token, &crate::gateway::export_csrf(&csrf, &session))
        })
    {
        return false;
    }
    let Ok(csrf) = csrf.parse() else {
        return false;
    };
    headers.insert("x-csrf-token", csrf);
    crate::gateway::mutation(identity, &headers)
}

async fn dispatch(st: &HostedState, mut req: Request<axum::body::Body>) -> Response {
    let identity = st.identity.as_ref().unwrap();
    let path = req.uri().path().to_string();
    let settings = proxy::settings_path(&path);
    let resource = crate::mcp::Profile::from_path(&path);
    if resource.is_none() && settings.is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.headers().contains_key("authorization") && req.headers().contains_key("cookie") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let headers = req.headers().clone();
    let cancellation = CancellationToken::new();
    let guard = cancellation.clone().drop_guard();
    let (member, scopes, credential, limits, expires) = if let Some(profile) = resource {
        let key = match oauth::resolve_caller_for_resource(
            st,
            &headers,
            auth::Scope::Mcp,
            profile.path(),
        )
        .await
        {
            Ok(key) => key,
            Err(response) => return *response,
        };
        let Ok(member) = identity.grant(&key.id, None, false).await else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        (
            member,
            key.scopes,
            key.id,
            [
                key.rpm,
                key.daily_limit,
                key.monthly_limit,
                key.concurrency_limit,
            ],
            key.expires_at
                .as_deref()
                .and_then(|expiry| chrono::DateTime::parse_from_rfc3339(expiry).ok())
                .map(|expiry| expiry.timestamp()),
        )
    } else {
        let session = crate::gateway::session(&headers).unwrap_or_default();
        let fresh = matches!(settings.unwrap().1, "settings/key" | "settings/export");
        let Ok(member) = identity.owner(&session, fresh).await else {
            return StatusCode::FORBIDDEN.into_response();
        };
        (
            member,
            vec!["accounts:manage".into()],
            String::new(),
            [0, 0, 0, 1],
            None,
        )
    };
    if let Some((tenant, tail)) = settings {
        if tenant != member.tenant {
            return StatusCode::FORBIDDEN.into_response();
        }
        let query = req
            .uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        *req.uri_mut() = format!("/{tail}{query}").parse().unwrap();
    }
    if !proxy::valid_tenant(&member.tenant) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let gate = identity.node_lifecycle(&member.tenant);
    let lifecycle = match tokio::time::timeout(Duration::from_secs(1), gate.lock()).await {
        Ok(guard) => guard,
        Err(_) => return proxy::unavailable(),
    };
    let export = settings.is_some_and(|(_, tail)| tail == "settings/export");
    if !identity
        .node_admits(&member.tenant, export)
        .await
        .unwrap_or(false)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let admission = tokio::time::timeout(Duration::from_secs(1), async {
        if settings.is_some() {
            match identity.admit_settings(&member.tenant).await? {
                Ok(_) => (),
                Err(retry) => return Ok(Err(retry)),
            }
        }
        if resource.is_some() || settings.is_some_and(|(_, tail)| tail == "settings/key") {
            identity.admit_tenant(&member.tenant).await
        } else {
            Ok(Ok(2))
        }
    })
    .await;
    let tenant_concurrency_limit = match admission {
        Ok(Ok(Ok(limit))) => limit,
        Ok(Ok(Err(retry))) => return rate_limited("Tenant quota exceeded", retry, None),
        _ => return proxy::unavailable(),
    };
    let mut context = Context {
        tenant: member.tenant,
        subject: member.subject,
        role: member.role,
        scopes,
        generation: member.generation,
        request_id: format!("{:032x}", rand::random::<u128>()),
        expires: (Utc::now().timestamp() + 3600).min(expires.unwrap_or(i64::MAX)),
        credential,
        rpm: limits[0],
        daily_limit: limits[1],
        monthly_limit: limits[2],
        concurrency_limit: limits[3],
        tenant_concurrency_limit,
    };
    if !proxy::allowed(req.method(), req.uri().path(), &context) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let lease = if resource.is_some() {
        match tokio::time::timeout(
            Duration::from_secs(1),
            identity.admit(&context.credential, cancellation.clone()),
        )
        .await
        {
            Ok(Ok(lease)) => Some(lease),
            Ok(Err(_)) => return rate_limited("Member quota exceeded", 60, None),
            Err(_) => return proxy::unavailable(),
        }
    } else {
        None
    };
    let activity = if let Some(scheduler) = &st.scheduler {
        let export_only = export
            && !identity
                .node_admits(&context.tenant, false)
                .await
                .unwrap_or(false);
        if export_only && !export_mutation(identity, &mut req).await {
            return StatusCode::FORBIDDEN.into_response();
        }
        if export_only {
            context.scopes.push(proxy::EXPORT_SCOPE.into());
        }
        let ready = if export_only {
            scheduler.ready_mode(&context.tenant, true).await
        } else {
            scheduler.ready(&context.tenant).await
        };
        match ready {
            Ok(lease) => Some(lease),
            Err(_) => return crate::node::scheduler::unavailable(),
        }
    } else {
        None
    };
    drop(lifecycle);
    let watcher = CancellationToken::new();
    let lifetime = watcher.clone();
    let watch_state = st.clone();
    let token = cancellation.clone();
    let check = context.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! { _ = lifetime.cancelled() => break, _ = token.cancelled() => break, _ = tokio::time::sleep(Duration::from_secs(1)) => () }
            let valid = if let Some(profile) = resource {
                oauth::resolve_caller_for_resource(
                    &watch_state,
                    &headers,
                    auth::Scope::Mcp,
                    profile.path(),
                )
                .await
                .is_ok()
            } else {
                watch_state
                    .identity
                    .as_ref()
                    .unwrap()
                    .owner(
                        &crate::gateway::session(&headers).unwrap_or_default(),
                        false,
                    )
                    .await
                    .is_ok_and(|m| m.tenant == check.tenant && m.generation == check.generation)
            };
            if !valid {
                token.cancel();
                break;
            }
        }
    });
    let response = proxy::send(
        st.socket_root.as_ref().unwrap(),
        req,
        &context,
        guard.disarm(),
        lease,
        watcher,
    )
    .await;
    match activity {
        Some(lease) => crate::node::scheduler::hold(response, lease),
        None => response,
    }
}

pub(super) fn identity_routes(enabled: bool) -> AxumRouter<HostedState> {
    if !enabled {
        return AxumRouter::new();
    }
    AxumRouter::new()
        .route("/identity/keys", get(admin_keys).post(admin_create_key))
        .route(
            "/identity/keys/{id}/revoke",
            axum::routing::post(admin_revoke_key),
        )
}

pub(super) fn public(path: &str) -> bool {
    (path.starts_with("/identity/keys/")
        && path
            .strip_prefix("/identity/keys/")
            .is_some_and(|p| p.ends_with("/revoke") && p.split('/').count() == 2))
        || matches!(
            path,
            "/identity/keys"
                | "/healthz"
                | "/readyz"
                | "/claim"
                | "/invite"
                | "/identity/login"
                | "/identity/factors"
                | "/identity/factors/remove-others"
                | "/identity/team"
                | "/identity/members"
                | "/identity/team/action"
                | "/identity/register/start"
                | "/identity/register/finish"
                | "/identity/login/password"
                | "/identity/login/start"
                | "/identity/login/finish"
                | "/identity/recovery/codes"
                | "/identity/recovery/use"
                | "/identity/logout"
                | "/identity/export"
                | "/oauth/authorize"
                | "/oauth/token"
                | "/oauth/register"
                | "/oauth/revoke"
        )
        || matches!(
            path,
            "/.well-known/oauth-authorization-server"
                | "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-protected-resource/mcp"
                | "/.well-known/oauth-protected-resource/mcp/directory/anthropic"
                | "/.well-known/oauth-protected-resource/mcp/directory/openai"
        )
}

pub(super) fn worker(
    req: &mut Request<axum::body::Body>,
    worker: &proxy::Worker,
) -> Result<(), StatusCode> {
    if matches!(req.uri().path(), "/healthz" | "/readyz") && req.method() == http::Method::GET {
        return Ok(());
    }
    let Some(context) = proxy::decode(req.headers(), &worker.tenant) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    if !proxy::allowed(req.method(), req.uri().path(), &context) {
        return Err(StatusCode::FORBIDDEN);
    }
    if req.headers().contains_key("authorization") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    req.extensions_mut()
        .insert(WorkerRequestId(context.request_id.clone()));
    req.extensions_mut().insert(context);
    Ok(())
}

pub(super) fn key(context: &Context) -> crate::usage::ApiKeyRow {
    crate::usage::ApiKeyRow {
        id: context.credential.clone(),
        name: String::new(),
        secret_hash: String::new(),
        scopes: context.scopes.clone(),
        revoked: false,
        expires_at: None,
        rpm: context.rpm,
        daily_limit: context.daily_limit,
        monthly_limit: context.monthly_limit,
        concurrency_limit: context.concurrency_limit.max(1),
        last_used_at: None,
        created_at: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};

    #[test]
    fn gateway_pages_are_not_proxied() {
        for part in include_str!("../gateway/mod.rs").split(".route(").skip(1) {
            let path = part.trim_start().split('"').nth(1).unwrap();
            assert!(public(path), "{path}");
        }
    }

    async fn enroll(identity: &crate::gateway::identity::Identity, link: &str) -> (String, String) {
        let voucher = link.split_once('#').unwrap().1;
        let (id, options) = identity
            .register_start("browser", Some(voucher), None)
            .await
            .unwrap();
        let credential = SoftPasskey::new(true)
            .do_registration("https://gateway.example".parse().unwrap(), options)
            .unwrap();
        identity
            .register_finish("browser", &id, Some(voucher), &credential)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn export_form_checks_identity_csrf_and_preserves_body() {
        let identity = crate::gateway::identity::Identity::open(
            Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        let csrf = crate::gateway::identity::random();
        let token = crate::gateway::export_csrf(&csrf, "session");
        for (origin, body, valid) in [
            (
                "https://gateway.example",
                format!("csrf={token}&include_credentials=false"),
                true,
            ),
            ("https://other.example", format!("csrf={token}"), false),
            ("https://gateway.example", "csrf=wrong".into(), false),
            (
                "https://gateway.example",
                format!(
                    "csrf={}",
                    crate::gateway::export_csrf(&csrf, "previous-session")
                ),
                false,
            ),
            (
                "https://gateway.example",
                format!("csrf={token}&csrf={csrf}"),
                false,
            ),
        ] {
            let mut req = Request::builder()
                .method("POST")
                .uri("/settings/export")
                .header("origin", origin)
                .header(
                    "cookie",
                    format!("__Host-fetchira_csrf={csrf}; __Host-fetchira_session=session"),
                )
                .body(Body::from(body.clone()))
                .unwrap();
            assert_eq!(export_mutation(&identity, &mut req).await, valid);
            assert_eq!(to_bytes(req.into_body(), 4096).await.unwrap(), body);
        }
    }

    #[tokio::test]
    async fn trial_settings_page_and_script_leave_call_bucket_available() {
        let public = "https://gateway.example".parse().unwrap();
        let identity = crate::gateway::identity::Identity::open(Path::new(":memory:"), &public)
            .await
            .unwrap();
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "personal", true)
            .await
            .unwrap();
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("trial-settings").await,
        );
        let root = PathBuf::from(format!("/tmp/fs-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        let worker = proxy::Worker {
            tenant: "tenant".into(),
            socket: root.join("tenant/worker.sock"),
            gateway_uid: unsafe { libc::geteuid() },
        };
        let mut worker_state = st.clone();
        worker_state.worker = Some(worker.clone());
        worker_state.public_url = Some(public);
        let service = settings::routes()
            .layer(middleware::from_fn_with_state(
                worker_state.clone(),
                authenticate,
            ))
            .with_state(worker_state);
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(proxy::serve(worker.clone(), service, shutdown.clone()));
        while !worker.socket.exists() {
            tokio::task::yield_now().await;
        }
        st.identity = Some(identity.clone());
        st.socket_root = Some(root.clone());
        for path in ["/t/tenant/settings", "/t/tenant/settings/script.js"] {
            let response = gateway(
                &st,
                Request::builder()
                    .uri(path)
                    .header("cookie", format!("__Host-fetchira_session={owner}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .is_empty());
        }
        assert_eq!(identity.admit_tenant("tenant").await.unwrap(), Ok(1));
        let response = gateway(
            &st,
            Request::builder()
                .method("POST")
                .uri("/t/tenant/settings/key")
                .header("cookie", format!("__Host-fetchira_session={owner}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        shutdown.cancel();
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn removal_wait_does_not_block_other_tenant_admission() {
        let identity = crate::gateway::identity::Identity::open(
            Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (subject, _) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &subject).await.unwrap();
        identity
            .set_entitlement("other", "personal", false)
            .await
            .unwrap();
        let cancellation = CancellationToken::new();
        let lease = identity
            .active
            .register(&subject, cancellation.clone())
            .unwrap();
        let removal = tokio::spawn({
            let identity = identity.clone();
            async move { identity.remove_member(&owner, &subject).await }
        });
        cancellation.cancelled().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(200), identity.admit_tenant("other"))
                .await
                .unwrap()
                .unwrap(),
            Ok(2)
        );
        assert!(!removal.is_finished());
        drop(lease);
        removal.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn enabling_trial_clamps_existing_member_limits_and_new_keys() {
        let identity = crate::gateway::identity::Identity::open(
            Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        let (subject, owner) =
            enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (member, _) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &member).await.unwrap();
        identity
            .set_member_limit(&owner, &member, 1000)
            .await
            .unwrap();
        assert_eq!(identity.key_limits(&subject).await.unwrap(), (60, 0, 0, 2));
        identity
            .set_entitlement("tenant", "team", true)
            .await
            .unwrap();
        assert_eq!(
            identity.key_limits(&subject).await.unwrap(),
            (10, 200, 0, 1)
        );
        assert_eq!(identity.key_limits(&member).await.unwrap(), (10, 200, 0, 1));
        assert!(identity
            .set_member_limit(&owner, &member, 201)
            .await
            .is_err());
        identity
            .set_member_limit(&owner, &member, 200)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn members_and_keys_share_tenant_admission_before_worker_connect() {
        let public = "https://gateway.example".parse().unwrap();
        let db = std::env::temp_dir().join(format!("tenant-quota-{}.db", rand::random::<u64>()));
        let identity = crate::gateway::identity::Identity::open(&db, &public)
            .await
            .unwrap();
        let (owner_subject, owner) =
            enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (member, _) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &member).await.unwrap();
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("tenant-quota").await,
        );
        let mut keys = Vec::new();
        for subject in [owner_subject, member] {
            let key = auth::generate_key(&subject, [auth::Scope::Mcp]).unwrap();
            st.store.save_api_key(&key, "quota").await.unwrap();
            identity
                .bind_grant(
                    &key.id,
                    &subject,
                    "https://gateway.example/mcp",
                    &key.scopes,
                )
                .await
                .unwrap();
            keys.push(key);
        }
        st.identity = Some(identity.clone());
        st.public_url = Some(public);
        st.socket_root = Some(PathBuf::from("/nonexistent"));
        let request = |index: usize| {
            Request::builder()
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", keys[index].plaintext))
                .body(Body::empty())
                .unwrap()
        };
        for index in 0..2 {
            assert_eq!(
                gateway(&st, request(index)).await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        let response = gateway(&st, request(0)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "1");
        identity
            .set_entitlement("tenant", "team", true)
            .await
            .unwrap();
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        sqlx::query("UPDATE tenant_admission SET tokens=1,updated=?,used=0")
            .bind(Utc::now().timestamp_millis())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            gateway(&st, request(0)).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let response = gateway(&st, request(1)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "6");
        sqlx::query("UPDATE tenant_admission SET tokens=1,used=200")
            .execute(&pool)
            .await
            .unwrap();
        let response = gateway(&st, request(1)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            response.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > 0
        );
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            "Tenant quota exceeded"
        );
        sqlx::query("UPDATE tenant_admission SET tokens=1,used=0")
            .execute(&pool)
            .await
            .unwrap();
        let mut blocked = pool.begin().await.unwrap();
        sqlx::query("UPDATE entitlement SET rpm=rpm")
            .execute(&mut *blocked)
            .await
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), gateway(&st, request(0)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        blocked.rollback().await.unwrap();
        pool.close().await;
        std::fs::remove_file(db).unwrap();
    }

    #[tokio::test]
    async fn export_requires_fresh_matching_owner() {
        let public = "https://gateway.example".parse().unwrap();
        let db = PathBuf::from(format!("/tmp/export-identity-{}.db", rand::random::<u64>()));
        let identity = crate::gateway::identity::Identity::open(&db, &public)
            .await
            .unwrap();
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        let (_, other) = enroll(&identity, &identity.mint_voucher("other").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (subject, member) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &subject).await.unwrap();
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("export-auth").await,
        );
        st.identity = Some(identity);
        st.socket_root = Some(PathBuf::from("/nonexistent"));
        let request = |path: &str, token: &str| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header("cookie", format!("__Host-fetchira_session={token}"))
                .body(Body::empty())
                .unwrap()
        };
        for path in [
            "/t/tenant/settings/export/",
            "/t/tenant/settings/%65xport",
            "/t/other/../tenant/settings/export",
            "/t/tenant%2f/settings/export",
        ] {
            assert_eq!(
                gateway(&st, request(path, &owner)).await.status(),
                StatusCode::FORBIDDEN
            );
        }
        use base64::Engine;
        let forged_context = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "tenant":"tenant", "subject":"owner", "role":"owner",
                "scopes":["accounts:manage", proxy::EXPORT_SCOPE], "generation":0,
                "request_id":"a".repeat(32), "expires":i64::MAX,
                "credential":"", "tenant_concurrency_limit":2
            }))
            .unwrap(),
        );
        for token in [&member, &"forged-session".to_string()] {
            let mut forged = request("/t/tenant/settings/export", token);
            forged
                .headers_mut()
                .insert(proxy::HEADER, forged_context.parse().unwrap());
            assert_eq!(gateway(&st, forged).await.status(), StatusCode::FORBIDDEN);
        }
        for token in [&other, &member, &"expired".to_string()] {
            let response = gateway(&st, request("/t/tenant/settings/export", token)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        }
        let response = gateway(&st, request("/t/tenant/settings/export", &owner)).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        sqlx::query("UPDATE session SET uv=? WHERE hash=?")
            .bind(Utc::now().timestamp() - 301)
            .bind(auth::hash_key(&owner))
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            gateway(&st, request("/t/tenant/settings/export", &owner))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        pool.close().await;
        std::fs::remove_file(db).unwrap();
    }

    #[tokio::test]
    async fn gateway_denies_local_admin_and_revokes_proxied_stream() {
        revoke_proxied_stream(false).await;
    }

    #[tokio::test]
    async fn factor_removal_revokes_proxied_stream() {
        revoke_proxied_stream(true).await;
    }

    async fn revoke_proxied_stream(factors: bool) {
        let mut st =
            crate::hosted::tests::test_state(crate::hosted::tests::fresh_store("proxy").await);
        let public = "https://gateway.example".parse().unwrap();
        let identity = crate::gateway::identity::Identity::open(Path::new(":memory:"), &public)
            .await
            .unwrap();
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (subject, member_session) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &subject).await.unwrap();
        let key = auth::generate_key("member", [auth::Scope::Mcp]).unwrap();
        st.store.save_api_key(&key, "member").await.unwrap();
        identity
            .bind_grant(
                &key.id,
                &subject,
                "https://gateway.example/mcp",
                &key.scopes,
            )
            .await
            .unwrap();
        st.identity = Some(identity.clone());
        st.public_url = Some(public);
        let root = PathBuf::from("/tmp").join(format!("fp-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        st.socket_root = Some(root.clone());
        let cancellation = CancellationToken::new();
        let service = AxumRouter::new().route(
            "/mcp",
            get(|| async {
                Body::from_stream(futures_util::stream::repeat(Ok::<
                    _,
                    std::convert::Infallible,
                >(
                    axum::body::Bytes::from(vec![0; 65536]),
                )))
            }),
        );
        let worker = crate::gateway::proxy::Worker {
            tenant: "tenant".into(),
            socket: root.join("tenant/worker.sock"),
            gateway_uid: unsafe { libc::geteuid() },
        };
        let server = tokio::spawn(crate::gateway::proxy::serve(
            worker,
            service,
            cancellation.clone(),
        ));
        while !root.join("tenant/worker.sock").exists() {
            tokio::task::yield_now().await;
        }
        let app = AxumRouter::new()
            .fallback(|| async { StatusCode::IM_A_TEAPOT })
            .layer(middleware::from_fn_with_state(st.clone(), authenticate))
            .with_state(st);
        for credential in [
            format!("Bearer {}", key.plaintext),
            format!("__Host-fetchira_session={owner}"),
        ] {
            for path in [
                "/admin/usage",
                "/admin/debug/1",
                "/admin/providers",
                "/admin/providers/key",
                "/admin/account/remove",
                "/admin/keys",
                "/settings",
            ] {
                let header = if credential.starts_with("Bearer") {
                    "authorization"
                } else {
                    "cookie"
                };
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(header, &credential)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
        }
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header("authorization", format!("Bearer {}", key.plaintext))
                    .header(crate::gateway::proxy::HEADER, "forged")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            if factors {
                identity.remove_other_factors(&member_session).await
            } else {
                identity.remove_member(&owner, &subject).await
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert!(identity.active.is_empty());
        assert!(to_bytes(response.into_body(), 100)
            .await
            .unwrap()
            .is_empty());
        cancellation.cancel();
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn worker_members_and_keys_share_two_slots() {
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("worker-slots").await,
        );
        st.worker = Some(proxy::Worker {
            tenant: "tenant".into(),
            socket: PathBuf::from("/unused"),
            gateway_uid: 0,
        });
        let app = AxumRouter::new()
            .route(
                "/mcp",
                get(|| async { "done" }).post(std::future::pending::<StatusCode>),
            )
            .layer(middleware::from_fn_with_state(st.clone(), authenticate))
            .with_state(st.clone());
        let request = |index: usize| {
            let context = Context {
                tenant: "tenant".into(),
                subject: format!("member-{index}"),
                role: "member".into(),
                scopes: vec!["mcp".into()],
                generation: 0,
                request_id: format!("{index:032x}"),
                expires: Utc::now().timestamp() + 60,
                credential: format!("key-{index}"),
                rpm: 0,
                daily_limit: 0,
                monthly_limit: 0,
                concurrency_limit: 2,
                tenant_concurrency_limit: 2,
            };
            use base64::Engine;
            Request::builder()
                .uri("/mcp")
                .header(
                    proxy::HEADER,
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .encode(serde_json::to_vec(&context).unwrap()),
                )
                .body(Body::empty())
                .unwrap()
        };
        let mut first_req = request(0);
        *first_req.method_mut() = http::Method::POST;
        let mut second_req = request(1);
        *second_req.method_mut() = http::Method::POST;
        let first = tokio::spawn(app.clone().oneshot(first_req));
        let second = tokio::spawn(app.clone().oneshot(second_req));
        tokio::time::timeout(Duration::from_secs(2), async {
            while st.tenant_active.load(std::sync::atomic::Ordering::Acquire) != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let rejected = app.clone().oneshot(request(2)).await.unwrap();
        assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(rejected.headers()["retry-after"], "1");
        first.abort();
        let _ = first.await;
        let admitted = app.oneshot(request(2)).await.unwrap();
        assert_eq!(admitted.status(), StatusCode::OK);
        assert_eq!(to_bytes(admitted.into_body(), 1024).await.unwrap(), "done");
        second.abort();
        let _ = second.await;
        assert_eq!(
            st.tenant_active.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[tokio::test]
    async fn worker_settings_stop_at_context_expiry() {
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("settings_expiry").await,
        );
        st.worker = Some(proxy::Worker {
            tenant: "tenant".into(),
            socket: PathBuf::from("/unused"),
            gateway_uid: 0,
        });
        let app = AxumRouter::new()
            .route(
                "/settings",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    StatusCode::OK
                }),
            )
            .layer(middleware::from_fn_with_state(st.clone(), authenticate))
            .with_state(st);
        let context = Context {
            tenant: "tenant".into(),
            subject: "owner".into(),
            role: "owner".into(),
            scopes: vec!["accounts:manage".into()],
            generation: 0,
            request_id: "a".repeat(32),
            expires: Utc::now().timestamp() + 1,
            credential: String::new(),
            rpm: 0,
            daily_limit: 0,
            monthly_limit: 0,
            concurrency_limit: 1,
            tenant_concurrency_limit: 2,
        };
        use base64::Engine;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&context).unwrap());
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            app.oneshot(
                Request::builder()
                    .uri("/settings")
                    .header(proxy::HEADER, raw)
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn invalid_gateway_tenant_does_not_start_watcher() {
        let public = "https://gateway.example".parse().unwrap();
        let db = PathBuf::from(format!("/tmp/fi-{}.db", rand::random::<u64>()));
        let identity = crate::gateway::identity::Identity::open(&db, &public)
            .await
            .unwrap();
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let (subject, _) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        sqlx::query("DROP TRIGGER immutable_binding")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subject SET tenant='../tenant' WHERE id=?")
            .bind(&subject)
            .execute(&pool)
            .await
            .unwrap();
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("invalid_tenant").await,
        );
        let key = auth::generate_key("key", [auth::Scope::Mcp]).unwrap();
        st.store.save_api_key(&key, "key").await.unwrap();
        identity
            .bind_grant(
                &key.id,
                &subject,
                "https://gateway.example/mcp",
                &key.scopes,
            )
            .await
            .unwrap();
        st.identity = Some(identity.clone());
        st.public_url = Some(public);
        st.socket_root = Some(PathBuf::from("/nonexistent"));
        let references = Arc::strong_count(&identity);
        let response = gateway(
            &st,
            Request::builder()
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", key.plaintext))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(Arc::strong_count(&identity), references);
        assert!(identity.active.is_empty());
        pool.close().await;
        std::fs::remove_file(db).unwrap();
    }

    #[tokio::test]
    async fn detached_worker_research_stops_before_removal_returns() {
        detached_worker_research("remove").await;
    }

    #[tokio::test]
    async fn detached_worker_research_is_revoked_after_gateway_restart() {
        detached_worker_research("restart").await;
    }

    #[tokio::test]
    async fn detached_worker_research_stops_at_context_deadline() {
        detached_worker_research("expiry").await;
    }

    #[tokio::test]
    async fn detached_trial_research_holds_slot_until_completion() {
        detached_worker_research("finish").await;
    }

    async fn detached_worker_research(mode: &str) {
        let public = "https://gateway.example".parse().unwrap();
        let db = PathBuf::from(format!("/tmp/fi-{}", rand::random::<u64>()));
        let identity = crate::gateway::identity::Identity::open(&db, &public)
            .await
            .unwrap();
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (subject, _) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &subject).await.unwrap();
        identity
            .bind_grant(
                "key",
                &subject,
                "https://gateway.example/mcp",
                &["mcp".into()],
            )
            .await
            .unwrap();
        let root = PathBuf::from(format!("/tmp/fr-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        *identity.socket_root.write().unwrap() = Some(root.clone());
        let worker = proxy::Worker {
            tenant: "tenant".into(),
            socket: root.join("tenant/worker.sock"),
            gateway_uid: unsafe { libc::geteuid() },
        };
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("worker_research").await,
        );
        st.worker = Some(worker.clone());
        let finish = Arc::new(tokio::sync::Notify::new());
        let work_finish = finish.clone();
        let app = AxumRouter::new()
            .route(
                "/mcp",
                axum::routing::post(move |req: Request<Body>| {
                    let finish = work_finish.clone();
                    async move {
                        let context = req.extensions().get::<research::Context>().unwrap().clone();
                        axum::Json(
                            context
                                .start(crate::mcp::Profile::Full, "exa", async move {
                                    finish.notified().await;
                                    Ok(rmcp::model::CallToolResult::success(vec![]))
                                })
                                .await
                                .unwrap(),
                        )
                    }
                }),
            )
            .layer(middleware::from_fn_with_state(st.clone(), authenticate))
            .with_state(st.clone());
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(proxy::serve(worker.clone(), app, shutdown.clone()));
        while !worker.socket.exists() {
            tokio::task::yield_now().await;
        }
        let mut context = Context {
            tenant: "tenant".into(),
            subject: subject.clone(),
            role: "member".into(),
            scopes: vec!["mcp".into()],
            generation: 0,
            request_id: "a".repeat(32),
            expires: Utc::now().timestamp() + if mode == "expiry" { 3 } else { 60 },
            credential: "key".into(),
            rpm: 0,
            daily_limit: 0,
            monthly_limit: 0,
            concurrency_limit: 2,
            tenant_concurrency_limit: 1,
        };
        let token = CancellationToken::new();
        let lease = identity.admit("key", token.clone()).await.unwrap();
        let response = proxy::send(
            &root,
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
            &context,
            token,
            Some(lease),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let reply: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
        let session = reply["_meta"]["fetchira/research_session"]
            .as_str()
            .unwrap()
            .strip_prefix("research:")
            .unwrap();
        assert_eq!(
            st.store
                .research_job(session, "key", "/mcp")
                .await
                .unwrap()
                .unwrap()
                .0,
            "running"
        );
        assert!(identity.active.is_empty());
        assert!(!st.subjects.is_empty());
        let mut other = context.clone();
        other.subject = "other-member".into();
        other.credential = "other-key".into();
        other.request_id = "b".repeat(32);
        let response = proxy::send(
            &root,
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
            &other,
            CancellationToken::new(),
            None,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "1");
        if mode == "finish" {
            finish.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                while st.tenant_active.load(std::sync::atomic::Ordering::Acquire) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let response = proxy::send(
                &root,
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .body(Body::empty())
                    .unwrap(),
                &other,
                CancellationToken::new(),
                None,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let _ = to_bytes(response.into_body(), 65536).await.unwrap();
            st.updates.token().await.cancel();
            shutdown.cancel();
            server.await.unwrap().unwrap();
            std::fs::remove_file(db).unwrap();
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if mode == "expiry" {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (status, _, error) = st
                        .store
                        .research_job(session, "key", "/mcp")
                        .await
                        .unwrap()
                        .unwrap();
                    if status != "running" {
                        assert_eq!(
                            error.as_deref(),
                            Some("Research cancelled because request context expired.")
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), st.subjects.wait(&subject))
                .await
                .unwrap();
            shutdown.cancel();
            server.await.unwrap().unwrap();
            drop(identity);
            std::fs::remove_file(db).unwrap();
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        for role in ["owner", "member"] {
            context.role = role.into();
            context.scopes = vec!["mcp".into(), "accounts:manage".into()];
            let response = proxy::send(
                &root,
                Request::builder()
                    .method("POST")
                    .uri(proxy::REVOKE_PATH)
                    .body(Body::empty())
                    .unwrap(),
                &context,
                CancellationToken::new(),
                None,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let identity = if mode == "restart" {
            *identity.socket_root.write().unwrap() = None;
            identity.remove_member(&owner, &subject).await.unwrap();
            assert!(!st.subjects.is_empty());
            drop(identity);
            let identity = crate::gateway::identity::Identity::open(&db, &public)
                .await
                .unwrap();
            *identity.socket_root.write().unwrap() = Some(root.clone());
            identity.cleanup().await.unwrap();
            identity
        } else {
            tokio::time::timeout(
                Duration::from_secs(2),
                identity.remove_member(&owner, &subject),
            )
            .await
            .unwrap()
            .unwrap();
            identity
        };
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_worker_revocation")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pending, 0);
        pool.close().await;
        let (status, _, error) = st
            .store
            .research_job(session, "key", "/mcp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(
            error.as_deref(),
            Some("Research cancelled because team membership was removed.")
        );
        assert!(st.subjects.is_empty());
        identity.remove_member(&owner, &subject).await.unwrap();
        assert!(st
            .subjects
            .register(&subject, CancellationToken::new())
            .is_err());
        shutdown.cancel();
        server.await.unwrap().unwrap();
        drop(identity);
        std::fs::remove_file(db).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

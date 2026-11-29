use super::*;

async fn caller(
    st: &HostedState,
    headers: &axum::http::HeaderMap,
    mutation: bool,
) -> anyhow::Result<String> {
    let identity = st
        .identity
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("identity required"))?;
    anyhow::ensure!(
        !headers.contains_key("authorization")
            && (!mutation || crate::gateway::mutation(identity, headers)),
        "invalid request"
    );
    if mutation {
        let valid = identity
            .passkey_session(&crate::gateway::session(headers).unwrap_or_default())
            .await?;
        anyhow::ensure!(valid, "passkey required");
    }
    identity
        .subject(&crate::gateway::session(headers).unwrap_or_default())
        .await?
        .ok_or_else(|| anyhow::anyhow!("sign in first"))
}

pub(super) async fn keys(st: &HostedState, headers: &axum::http::HeaderMap) -> Response {
    let Ok(subject) = caller(st, headers, false).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut out = Vec::new();
    for key in st.store.list_api_keys().await.unwrap_or_default() {
        if st
            .identity
            .as_ref()
            .unwrap()
            .grant(&key.id, None, false)
            .await
            .is_ok_and(|member| member.subject == subject)
        {
            out.push(
                json!({"id":key.id,"name":key.name,"scopes":key.scopes,"expiresAt":key.expires_at}),
            );
        }
    }
    Json(json!({"keys":out})).into_response()
}

pub(super) async fn create(
    st: &HostedState,
    headers: &axum::http::HeaderMap,
    mut req: CreateKeyRequest,
) -> Response {
    let Ok(subject) = caller(st, headers, true).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let result: anyhow::Result<auth::ApiKey> = async {
        anyhow::ensure!(
            !req.scopes.is_empty()
                && req
                    .scopes
                    .iter()
                    .all(|s| matches!(s.as_str(), "mcp" | "usage:read" | "accounts:manage")),
            "invalid scopes"
        );
        anyhow::ensure!(
            req.rpm >= 0
                && req.daily_limit >= 0
                && req.monthly_limit >= 0
                && (1..=64).contains(&req.concurrency_limit)
                && req
                    .expires_at
                    .as_deref()
                    .is_none_or(|v| v.parse::<DateTime<Utc>>().is_ok()),
            "invalid limits"
        );
        let (rpm, daily, monthly, concurrency) =
            anyhow::Context::context(st.identity.as_ref(), "gateway identity required")?
                .key_limits(&subject)
                .await?;
        let clamp = |requested: i64, cap: i64| {
            if cap == 0 {
                requested
            } else if requested == 0 {
                cap
            } else {
                requested.min(cap)
            }
        };
        req.rpm = clamp(req.rpm, rpm);
        req.daily_limit = clamp(req.daily_limit, daily);
        req.monthly_limit = clamp(req.monthly_limit, monthly);
        req.concurrency_limit = req.concurrency_limit.min(concurrency);
        let mut key = auth::generate_key(webauthn_rs::prelude::Uuid::new_v4().to_string(), [])?;
        key.scopes = req.scopes;
        let resource = format!(
            "{}/mcp",
            st.public_url
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("public URL required"))?
                .origin()
                .ascii_serialization()
        );
        st.identity
            .as_ref()
            .unwrap()
            .bind_session_grant(
                &key.id,
                &subject,
                &resource,
                &key.scopes,
                crate::gateway::session(headers).as_deref(),
            )
            .await?;
        st.store
            .save_api_key_with_limits(
                &key,
                &req.name,
                req.rpm,
                req.daily_limit,
                req.monthly_limit,
                req.concurrency_limit,
                req.expires_at.as_deref(),
            )
            .await?;
        Ok(key)
    }
    .await;
    match result {
        Ok(key) => Json(json!({"ok":true,"key":key.plaintext,"id":key.id})).into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub(super) async fn revoke(
    st: &HostedState,
    headers: &axum::http::HeaderMap,
    id: &str,
) -> Response {
    let Ok(subject) = caller(st, headers, true).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !st
        .identity
        .as_ref()
        .unwrap()
        .grant(id, None, false)
        .await
        .is_ok_and(|m| m.subject == subject)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    Json(json!({"ok":st.store.revoke_api_key(id).await.unwrap_or(false)})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};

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
    async fn removed_member_tokens_and_stream_fail() {
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("member_revocation").await,
        );
        let public = "https://gateway.example".parse().unwrap();
        let identity = crate::gateway::identity::Identity::open(Path::new(":memory:"), &public)
            .await
            .unwrap();
        st.public_url = Some(public);
        st.oauth = Some(Arc::new(oauth::OAuthState::new(
            "https://gateway.example".into(),
        )));
        st.identity = Some(identity.clone());
        let (_, owner) = enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let invitation = identity.invite(&owner, "Member").await.unwrap();
        let response = crate::gateway::routes::<()>(Some(identity.clone()))
            .oneshot(
                Request::builder()
                    .uri("/invite")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert!(response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
        let (subject, session) = enroll(&identity, &invitation).await;
        identity.approve(&owner, &subject).await.unwrap();
        let key = auth::generate_key("member", [auth::Scope::Mcp, auth::Scope::UsageRead]).unwrap();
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
        sqlx::query("INSERT INTO oauth_grant(id,client_id,subject,resource,scope,created_at,expires_at) VALUES (?,'client',?,'https://gateway.example/mcp','mcp',?,?)").bind(&key.id).bind(&subject).bind(Utc::now().timestamp()).bind(Utc::now().timestamp()+3600).execute(st.store.pool()).await.unwrap();
        for (token, kind) in [("access", "access"), ("refresh", "refresh")] {
            sqlx::query("INSERT INTO oauth_token(hash,kind,grant_id,expires_at,scope) VALUES (?,?,?,?,'mcp')").bind(auth::hash_key(token)).bind(kind).bind(&key.id).bind(Utc::now().timestamp()+3600).execute(st.store.pool()).await.unwrap();
        }
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("authorization", "Bearer access".parse().unwrap());
        assert!(oauth::resolve_caller(&st, &headers, auth::Scope::Mcp)
            .await
            .is_ok());
        let app = AxumRouter::new()
            .route(
                "/mcp",
                get(|| async {
                    let stream = futures_util::stream::pending::<
                        Result<axum::body::Bytes, std::io::Error>,
                    >();
                    Body::from_stream(stream)
                }),
            )
            .layer(middleware::from_fn_with_state(st.clone(), authenticate))
            .with_state(st.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header("authorization", format!("Bearer {}", key.plaintext))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let research_app =
            AxumRouter::new()
                .route(
                    "/mcp",
                    get(
                        |axum::extract::Extension(ctx): axum::extract::Extension<
                            research::Context,
                        >| async move {
                            let reply = ctx
                                .start(
                                    crate::mcp::Profile::from_path("/mcp").unwrap(),
                                    "test",
                                    std::future::pending(),
                                )
                                .await
                                .unwrap();
                            Json(reply)
                        },
                    ),
                )
                .layer(middleware::from_fn_with_state(st.clone(), authenticate))
                .with_state(st.clone());
        let research_response = research_app
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header("authorization", format!("Bearer {}", key.plaintext))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(research_response.into_body(), 4096).await.unwrap())
                .unwrap();
        let job = body["_meta"]["fetchira/research_session"]
            .as_str()
            .unwrap()
            .strip_prefix("research:")
            .unwrap();
        identity.remove_member(&owner, &subject).await.unwrap();
        let (status, _, error) = st
            .store
            .research_job(job, &key.id, "/mcp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(
            error.as_deref(),
            Some("Research cancelled because team membership was removed.")
        );
        let bytes =
            tokio::time::timeout(Duration::from_secs(1), to_bytes(response.into_body(), 1024))
                .await
                .unwrap()
                .unwrap();
        assert!(bytes.is_empty());
        assert!(identity.subject(&session).await.unwrap().is_none());
        assert!(oauth::resolve_caller(&st, &headers, auth::Scope::Mcp)
            .await
            .is_err());
        headers.insert(
            "authorization",
            format!("Bearer {}", key.plaintext).parse().unwrap(),
        );
        assert!(oauth::resolve_caller(&st, &headers, auth::Scope::Mcp)
            .await
            .is_err());
        let app = oauth::routes(true).with_state(st);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/oauth/token")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "grant_type=refresh_token&client_id=client&refresh_token=refresh",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn member_cannot_access_owner_settings_or_other_keys() {
        let mut st = crate::hosted::tests::test_state(
            crate::hosted::tests::fresh_store("member_permissions").await,
        );
        let public = "https://gateway.example".parse().unwrap();
        let identity = crate::gateway::identity::Identity::open(Path::new(":memory:"), &public)
            .await
            .unwrap();
        st.public_url = Some(public);
        st.identity = Some(identity.clone());
        let (owner_subject, owner) =
            enroll(&identity, &identity.mint_voucher("tenant").await.unwrap()).await;
        identity
            .set_entitlement("tenant", "team", false)
            .await
            .unwrap();
        let (subject, session) =
            enroll(&identity, &identity.invite(&owner, "Member").await.unwrap()).await;
        identity.approve(&owner, &subject).await.unwrap();
        for (id, subject) in [("owner", &owner_subject), ("member", &subject)] {
            let key = auth::generate_key(id, [auth::Scope::Mcp]).unwrap();
            st.store.save_api_key(&key, id).await.unwrap();
            identity
                .bind_grant(id, subject, "https://gateway.example/mcp", &key.scopes)
                .await
                .unwrap();
        }
        let csrf = "a".repeat(43);
        let app = AxumRouter::new()
            .route("/admin/usage", get(admin_usage))
            .route("/admin/debug/{id}", get(admin_debug_one))
            .merge(settings::routes())
            .with_state(st.clone());
        for path in [
            "/admin/usage",
            "/admin/debug/1",
            "/settings",
            "/settings/script.js",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("cookie", format!("__Host-fetchira_session={owner}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(!response.status().is_success(), "{path}");
        }
        let mut owner_headers = axum::http::HeaderMap::new();
        owner_headers.insert(
            "cookie",
            format!("__Host-fetchira_session={owner}; __Host-fetchira_csrf={csrf}")
                .parse()
                .unwrap(),
        );
        owner_headers.insert("origin", "https://gateway.example".parse().unwrap());
        owner_headers.insert("x-csrf-token", csrf.parse().unwrap());
        assert!(
            require_admin_or_scope(&st, &owner_headers, auth::Scope::AccountsManage)
                .await
                .is_err()
        );
        assert!(settings::Context::new(st.clone(), true)
            .create(None)
            .await
            .is_err());
        for (path, body) in [
            ("/settings/exchange", r#"{"token":"anything"}"#),
            ("/settings/key", r#"{"provider":"tavily","key":"secret"}"#),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json");
            *request.headers_mut().unwrap() = owner_headers.clone();
            request = request.header("content-type", "application/json");
            let response = app
                .clone()
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        identity
            .set_member_limit(&owner, &subject, 7)
            .await
            .unwrap();
        assert!(identity
            .set_member_limit(&owner, &subject, -1)
            .await
            .is_err());
        let mut member_headers = owner_headers.clone();
        member_headers.insert(
            "cookie",
            format!("__Host-fetchira_session={session}; __Host-fetchira_csrf={csrf}")
                .parse()
                .unwrap(),
        );
        let request = CreateKeyRequest {
            id: String::new(),
            name: "clamped".into(),
            scopes: vec!["mcp".into()],
            rpm: 0,
            daily_limit: 0,
            monthly_limit: 0,
            concurrency_limit: 64,
            expires_at: None,
        };
        let response = create(&st, &member_headers, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        let key = st
            .store
            .api_key(body["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                key.rpm,
                key.daily_limit,
                key.monthly_limit,
                key.concurrency_limit
            ),
            (60, 7, 0, 2)
        );
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "cookie",
            format!("__Host-fetchira_session={session}")
                .parse()
                .unwrap(),
        );
        assert!(!require_admin(&st, &headers).await);
        assert!(
            require_admin_or_scope(&st, &headers, auth::Scope::AccountsManage)
                .await
                .is_err()
        );
        assert!(settings::Context::new(st.clone(), false)
            .create(None)
            .await
            .is_err());
        let response = keys(&st, &headers).await;
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["keys"].as_array().unwrap().len(), 2);
        assert!(body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["id"] == "member"));
        assert_eq!(identity.members(&session).await.unwrap().len(), 1);
        assert!(identity.owner(&session, true).await.is_err());
    }
}

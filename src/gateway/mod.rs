pub mod identity;
pub(crate) mod proxy;
pub mod reviewer;
pub(crate) mod team;

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use webauthn_rs::prelude::{PublicKeyCredential, RegisterPublicKeyCredential};

use identity::Identity;

pub(crate) fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut found = headers
        .get_all("cookie")
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|part| part.trim().split_once('='))
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string());
    let value = found.next()?;
    found.next().is_none().then_some(value)
}

pub(crate) fn session(headers: &HeaderMap) -> Option<String> {
    cookie(headers, "__Host-fetchira_session")
}

pub(crate) fn routes<S: Clone + Send + Sync + 'static>(
    identity: Option<Arc<Identity>>,
) -> Router<S> {
    let Some(identity) = identity else {
        return Router::new();
    };
    Router::new()
        .route("/claim", get(page))
        .route("/invite", get(page))
        .route("/identity/team", get(page))
        .route("/identity/members", get(members))
        .route("/identity/team/action", post(team_action))
        .route("/identity/login", get(page))
        .route("/identity/factors", get(page))
        .route("/identity/export", get(export_page))
        .route("/identity/register/start", post(register_start))
        .route("/identity/register/finish", post(register_finish))
        .route("/identity/login/start", post(login_start))
        .route("/identity/login/password", post(password_login))
        .route("/identity/login/finish", post(login_finish))
        .route("/identity/recovery/codes", post(recovery_codes))
        .route("/identity/recovery/use", post(recover))
        .route("/identity/logout", post(logout))
        .route(
            "/identity/factors/remove-others",
            post(remove_other_factors),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(identity.clone(), protect))
        .with_state(identity)
}

async fn protect(
    State(st): State<Arc<Identity>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let valid = !req.headers().contains_key("authorization")
        && (req.method() == axum::http::Method::GET
            || (req.headers().get_all("origin").iter().count() == 1
                && req.headers().get("origin").and_then(|h| h.to_str().ok()) == Some(&st.origin)
                && cookie(req.headers(), "__Host-fetchira_csrf").is_some_and(|csrf| {
                    csrf.len() == 43
                        && req
                            .headers()
                            .get("x-csrf-token")
                            .and_then(|h| h.to_str().ok())
                            .is_some_and(|h| crate::auth::constant_time_eq(h, &csrf))
                })));
    let mut response = if valid {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    };
    for (name, value) in [("cache-control", "no-store"), ("referrer-policy", "no-referrer"), ("x-content-type-options", "nosniff"), ("content-security-policy", "default-src 'none'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")] {
        if name != "content-security-policy" || !response.headers().contains_key(name) {
            response.headers_mut().insert(name, axum::http::HeaderValue::from_static(value));
        }
    }
    response
}

async fn page(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    let notice = st.recovery_notice(&session(&headers).unwrap_or_default()).await.ok().flatten().map(|date| format!("A passkey was added through recovery on {date} UTC. If this was not you, verify an existing passkey and select Remove other passkeys and sign out other sessions.")).unwrap_or_default();
    let csrf = cookie(&headers, "__Host-fetchira_csrf")
        .filter(|token| {
            token.len() == 43
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or_else(identity::random);
    let mut response = Html(
        include_str!("identity.html")
            .replace("CSRF_TOKEN", &csrf)
            .replace("RECOVERY_NOTICE", &notice)
            .replace("nonce-fetchira", &csrf),
    )
    .into_response();
    if let Ok(csp) = format!("default-src 'none'; script-src 'nonce-{csrf}'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'").parse() { response.headers_mut().insert("content-security-policy", csp); }
    if let Ok(cookie) = format!(
        "__Host-fetchira_csrf={csrf}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=600"
    )
    .parse()
    {
        response.headers_mut().append("set-cookie", cookie);
    }
    response
}

async fn export_page(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    let Ok(member) = st.owner(&session(&headers).unwrap_or_default(), true).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !st.node_admits(&member.tenant, true).await.unwrap_or(false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let token = session(&headers).unwrap_or_default();
    let mut response = page(State(st), headers).await;
    let csrf = response
        .headers()
        .get("set-cookie")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| {
            h.split_once('=')
                .map(|(_, v)| v.split(';').next().unwrap_or_default())
        })
        .unwrap_or_default()
        .to_string();
    let csrf = export_csrf(&csrf, &token);
    let html = format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Export account</title><h1>Export account</h1><form method=\"post\" action=\"/t/{}/settings/export\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><label><input type=\"checkbox\" name=\"include_credentials\" value=\"true\">Include provider credentials</label><button>Download export</button></form></html>", member.tenant);
    *response.body_mut() = axum::body::Body::from(html);
    response
}

fn reply(result: anyhow::Result<Value>) -> Response {
    match result {
        Ok(body) => Json(body).into_response(),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Identity verification failed. Start again."})),
        )
            .into_response(),
    }
}

fn signed_in(result: anyhow::Result<(String, String)>, max_age: u32) -> Response {
    match result {
        Ok((subject, token)) => {
            let mut response = Json(json!({"subject":subject})).into_response();
            if let Ok(cookie) = format!("__Host-fetchira_session={token}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}").parse() { response.headers_mut().append("set-cookie", cookie); }
            response
        }
        Err(e) => reply(Err(e)),
    }
}

#[derive(Deserialize)]
struct RegistrationStart {
    voucher: Option<String>,
}
async fn register_start(
    State(st): State<Arc<Identity>>,
    headers: HeaderMap,
    Json(input): Json<RegistrationStart>,
) -> Response {
    reply(
        async {
            let (id, options) = st
                .register_start(
                    &cookie(&headers, "__Host-fetchira_csrf").unwrap_or_default(),
                    input.voucher.as_deref(),
                    session(&headers).as_deref(),
                )
                .await?;
            Ok(json!({"id":id,"options":options}))
        }
        .await,
    )
}

#[derive(Deserialize)]
struct RegistrationFinish {
    id: String,
    voucher: Option<String>,
    credential: RegisterPublicKeyCredential,
}
async fn register_finish(
    State(st): State<Arc<Identity>>,
    headers: HeaderMap,
    Json(input): Json<RegistrationFinish>,
) -> Response {
    signed_in(
        st.register_finish(
            &cookie(&headers, "__Host-fetchira_csrf").unwrap_or_default(),
            &input.id,
            input.voucher.as_deref(),
            &input.credential,
        )
        .await,
        3600,
    )
}

#[derive(Deserialize)]
struct LoginStart {
    subject: String,
}
async fn login_start(
    State(st): State<Arc<Identity>>,
    headers: HeaderMap,
    Json(input): Json<LoginStart>,
) -> Response {
    reply(
        async {
            let (id, options) = st
                .login_start(
                    &cookie(&headers, "__Host-fetchira_csrf").unwrap_or_default(),
                    &input.subject,
                )
                .await?;
            Ok(json!({"id":id,"options":options}))
        }
        .await,
    )
}

#[derive(Deserialize)]
struct LoginFinish {
    id: String,
    credential: PublicKeyCredential,
}
async fn login_finish(
    State(st): State<Arc<Identity>>,
    headers: HeaderMap,
    Json(input): Json<LoginFinish>,
) -> Response {
    signed_in(
        async {
            let token = st
                .login_finish(
                    &cookie(&headers, "__Host-fetchira_csrf").unwrap_or_default(),
                    &input.id,
                    &input.credential,
                )
                .await?;
            let subject = st
                .subject(&token)
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing session"))?;
            Ok((subject, token))
        }
        .await,
        3600,
    )
}

async fn recovery_codes(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    reply(
        st.recovery_codes(&session(&headers).unwrap_or_default())
            .await
            .map(|codes| json!({"codes": codes})),
    )
}

#[derive(Deserialize)]
struct Recovery {
    code: String,
}
async fn recover(State(st): State<Arc<Identity>>, Json(input): Json<Recovery>) -> Response {
    signed_in(st.recover(&input.code).await, 300)
}

async fn remove_other_factors(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    reply(
        st.remove_other_factors(&session(&headers).unwrap_or_default())
            .await
            .map(|()| json!({"ok":true})),
    )
}

async fn logout(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    let mut response = reply(
        st.logout(&session(&headers).unwrap_or_default())
            .await
            .map(|()| json!({"ok":true})),
    );
    response.headers_mut().append(
        "set-cookie",
        axum::http::HeaderValue::from_static(
            "__Host-fetchira_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0",
        ),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn pages_preserve_csrf_and_logout_requires_protection() {
        let st = Identity::open(
            std::path::Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        let app = routes::<()>(Some(st));
        let csrf = identity::random();
        assert!(
            signed_in(Ok(("subject".into(), "token".into())), 300).headers()["set-cookie"]
                .to_str()
                .unwrap()
                .ends_with("Max-Age=300")
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/identity/login")
                    .header("cookie", format!("__Host-fetchira_csrf={csrf}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with(&format!("__Host-fetchira_csrf={csrf};")));
        for valid in [false, true] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/identity/logout")
                .header("cookie", format!("__Host-fetchira_csrf={csrf}"));
            if valid {
                request = request
                    .header("origin", "https://gateway.example")
                    .header("x-csrf-token", &csrf);
            }
            let response = app
                .clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if valid {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                }
            );
            if valid {
                assert!(response.headers()["set-cookie"]
                    .to_str()
                    .unwrap()
                    .ends_with("Max-Age=0"));
            }
        }
    }

    #[tokio::test]
    async fn get_preserves_voucher_and_mutations_require_origin_and_csrf() {
        let st = Identity::open(
            std::path::Path::new(":memory:"),
            &"https://gateway.example".parse().unwrap(),
        )
        .await
        .unwrap();
        let link = st.mint_voucher("tenant").await.unwrap();
        let app = routes::<()>(Some(st.clone()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/claim")
                    .body(axum::body::Body::empty())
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
        assert!(st
            .register_start("browser", Some(link.split_once('#').unwrap().1), None)
            .await
            .is_ok());
        for (origin, csrf) in [
            ("https://wrong.example", true),
            ("https://gateway.example", false),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/identity/register/start")
                .header("origin", origin)
                .header("content-type", "application/json");
            if csrf {
                let token = "a".repeat(43);
                request = request
                    .header("cookie", format!("__Host-fetchira_csrf={token}"))
                    .header("x-csrf-token", token);
            }
            let response = app
                .clone()
                .oneshot(request.body(axum::body::Body::from("{}")).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
}

async fn members(State(st): State<Arc<Identity>>, headers: HeaderMap) -> Response {
    reply(
        st.members(&session(&headers).unwrap_or_default())
            .await
            .map(|members| json!({"members":members})),
    )
}

#[derive(Deserialize)]
struct TeamAction {
    action: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    limit: i64,
}

async fn team_action(
    State(st): State<Arc<Identity>>,
    headers: HeaderMap,
    Json(input): Json<TeamAction>,
) -> Response {
    let token = session(&headers).unwrap_or_default();
    reply(
        async {
            match input.action.as_str() {
                "invite" => return Ok(json!({"link":st.invite(&token, &input.value).await?})),
                "invitations" => return Ok(json!({"invitations":st.invitations(&token).await?})),
                "revoke" => st.revoke_invitation(&token, &input.value).await?,
                "accept" => st.accept(&token, &input.value).await?,
                "approve" => st.approve(&token, &input.value).await?,
                "reject" => st.reject(&token, &input.value).await?,
                "remove" => st.remove_member(&token, &input.value).await?,
                "limit" => {
                    st.set_member_limit(&token, &input.value, input.limit)
                        .await?
                }
                _ => anyhow::bail!("invalid action"),
            }
            Ok(json!({"ok":true}))
        }
        .await,
    )
}

pub(crate) fn export_csrf(csrf: &str, session: &str) -> String {
    crate::auth::hash_key(&format!("{csrf}:{}", crate::auth::hash_key(session)))
}

pub(crate) fn mutation(identity: &Identity, headers: &HeaderMap) -> bool {
    !headers.contains_key("authorization")
        && headers.get_all("origin").iter().count() == 1
        && headers.get("origin").and_then(|v| v.to_str().ok()) == Some(&identity.origin)
        && cookie(headers, "__Host-fetchira_csrf").is_some_and(|csrf| {
            csrf.len() == 43
                && headers
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|value| crate::auth::constant_time_eq(value, &csrf))
        })
}

#[derive(Deserialize)]
struct PasswordInput {
    subject: String,
    password: String,
}

async fn password_login(
    State(st): State<Arc<Identity>>,
    Json(input): Json<PasswordInput>,
) -> Response {
    match st.password_sign_in(&input.subject, input.password).await {
        Ok(token) => signed_in(Ok((input.subject, token)), 3600),
        Err(response) => *response,
    }
}

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{with_sources, FeatureLimit, Input, LiveLimits, ModelInfo, Outcome};
use crate::error::{Error, Result};

// chatgpt.com account reads and conversation parsing. Turns run in `chatgpt_browser`: the anti-bot gate
// rejects them over plain HTTP.

// `/api/auth/session` rotates the chunked NextAuth session-token (`__Secure-next-auth.session-token.0/.1`)
// on every hit; the cookie jar can't keep both chunks in sync across rapid rotations, and after a few
// the reassembled token decodes to a stale (expired) accessToken — the session dies. The accessToken is
// good for ~34h, so we mint it once per account and reuse it until it nears expiry instead of re-fetching.
static CTX: LazyLock<Mutex<HashMap<String, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const BEARER_MARGIN: i64 = 300;

/// Bearer + account id for an account, minted from `/api/auth/session` once and cached until near
/// expiry. Re-hitting that endpoint rotates the chunked NextAuth session cookie, and rapid
/// rotations desync the two chunks → a stale accessToken → the session dies; caching stops the
/// churn. On a cache miss we also hand back the response's `Set-Cookie` updates so the caller can
/// persist the freshly-rotated token (keeps the refresh chain alive across processes).
async fn ensure_bearer(
    base: &str,
    client: &wreq::Client,
    acct: &str,
) -> Result<(String, String, Vec<(String, String)>)> {
    let mut cache = CTX.lock().await;
    if let Some((bearer, account_id)) = cache.get(acct) {
        if jwt_exp_in(bearer) > BEARER_MARGIN {
            return Ok((bearer.clone(), account_id.clone(), Vec::new()));
        }
    }
    let resp = match client.get(format!("{base}/api/auth/session")).send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(provider = "chatgpt_web", account = %acct, error = %e, "chatgpt auth session request failed");
            return Err(e.into());
        }
    };
    let updates = crate::web::set_cookie_updates(resp.headers());
    let text = resp.text().await.unwrap_or_default();
    let sess: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let Some(bearer) = sess.get("accessToken").and_then(|x| x.as_str()) else {
        tracing::warn!(provider = "chatgpt_web", account = %acct, body = %text.chars().take(240).collect::<String>(), "chatgpt auth session has no access token");
        return Err(Error::Provider {
            provider: "chatgpt_web",
            status: 401,
            body: format!(
                "no session token; {}",
                crate::usage::provider_login_hint("chatgpt_web")
            ),
        });
    };
    let bearer = bearer.to_string();
    // A dead refresh chain makes `/api/auth/session` keep handing back an already-expired
    // accessToken — caching it would loop forever, so bail loudly and let the caller re-login.
    if jwt_exp_in(&bearer) <= BEARER_MARGIN {
        return Err(Error::Provider {
            provider: "chatgpt_web",
            status: 403,
            body: format!(
                "session/cloudflare; {}",
                crate::usage::provider_login_hint("chatgpt_web")
            ),
        });
    }
    let account_id = account_from_jwt(&bearer).unwrap_or_default();
    cache.insert(acct.to_string(), (bearer.clone(), account_id.clone()));
    Ok((bearer, account_id, updates))
}

fn jwt_payload(bearer: &str) -> Option<Value> {
    let payload = bearer.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn account_from_jwt(bearer: &str) -> Option<String> {
    jwt_payload(bearer)?
        .get("https://api.openai.com/auth")
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn plan_from_jwt(bearer: &str) -> Option<String> {
    jwt_payload(bearer)?
        .get("https://api.openai.com/auth")
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn jwt_exp_in(bearer: &str) -> i64 {
    let Some(payload) = bearer.split('.').nth(1) else {
        return -1;
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        return -1;
    };
    let exp = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("exp").and_then(Value::as_i64))
        .unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    exp - now
}

fn email_from_jwt(bearer: &str) -> Option<String> {
    jwt_payload(bearer)?
        .get("https://api.openai.com/profile")
        .and_then(|p| p.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn identity_from_session(v: &Value) -> Option<String> {
    v.pointer("/user/email")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            v.get("accessToken")
                .and_then(Value::as_str)
                .and_then(email_from_jwt)
        })
}

/// The visible answer to a user message that is not in `known`, or `None` while the turn still
/// runs: a preamble before a tool call carries `end_turn: false`.
pub(crate) fn finished_answer(mut conv: Value, known: &HashSet<String>) -> Option<Outcome> {
    if let Some(mapping) = conv["mapping"].as_object_mut() {
        mapping.retain(|id, _| !known.contains(id));
    }
    let conv = &conv;
    let node = |id: &Value| conv["mapping"].get(id.as_str()?);
    let m = conv["mapping"]
        .as_object()?
        .values()
        .filter(|n| {
            std::iter::successors(node(&n["parent"]), |n| node(&n["parent"]))
                .any(|n| role(&n["message"]) == "user" && !hidden(&n["message"]))
        })
        .map(|n| &n["message"])
        .filter(|m| role(m) == "assistant" && !hidden(m) && !text_parts(m).trim().is_empty())
        .max_by(|a, b| create_time(a).total_cmp(&create_time(b)))?;
    if in_progress(conv) || m["status"] == "in_progress" || m["end_turn"] == false {
        return None;
    }
    let mut sources = Vec::new();
    collect_refs(m.get("metadata"), &mut sources);
    Some(Outcome::new(with_sources(text_parts(m), &sources), 1))
}

/// A reply cut off upstream may never leave this state, so one older than an hour doesn't count.
pub(crate) fn in_progress(conv: &Value) -> bool {
    let stale = (chrono::Utc::now().timestamp() - 3600) as f64;
    nodes(conv).iter().any(|m| {
        m["status"] == "in_progress" && m["create_time"].as_f64().is_none_or(|at| at > stale)
    })
}

/// The finished deep-research report lives in `metadata.chatgpt_sdk.widget_state` (a JSON string),
/// not a plain message node; `status == "completed"` is the done signal.
pub(crate) fn dr_report(conv: &Value) -> Option<(String, Vec<String>)> {
    for m in nodes(conv) {
        let ws = match m
            .pointer("/metadata/chatgpt_sdk/widget_state")
            .and_then(|x| x.as_str())
        {
            Some(s) => s,
            None => continue,
        };
        let w: Value = match serde_json::from_str(ws) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if w.get("status").and_then(|x| x.as_str()) != Some("completed") {
            continue;
        }
        let rm = w.get("report_message")?;
        let report = text_parts(rm);
        if report.trim().is_empty() {
            continue;
        }
        let mut sources = Vec::new();
        collect_refs(rm.get("metadata"), &mut sources);
        return Some((report, sources));
    }
    None
}

fn nodes(conv: &Value) -> Vec<&Value> {
    conv.get("mapping")
        .and_then(|m| m.as_object())
        .map(|m| m.values().filter_map(|n| n.get("message")).collect())
        .unwrap_or_default()
}

fn role(m: &Value) -> &str {
    m.pointer("/author/role")
        .and_then(|x| x.as_str())
        .unwrap_or("")
}

fn hidden(m: &Value) -> bool {
    m.pointer("/metadata/is_visually_hidden_from_conversation")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
}

fn create_time(m: &Value) -> f64 {
    m.get("create_time").and_then(|x| x.as_f64()).unwrap_or(0.0)
}

/// Join the message's text parts, stripping inline citation markers (PUA ``..`` and `<Cite .../>`).
fn text_parts(m: &Value) -> String {
    static CITE_TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#" ?<Cite\s+ref="turn[^"]*"\s*/>"#).unwrap());
    let parts = match m.pointer("/content/parts").and_then(|p| p.as_array()) {
        Some(p) => p,
        None => return String::new(),
    };
    let raw: String = parts.iter().filter_map(|p| p.as_str()).collect();
    let mut out = String::with_capacity(raw.len());
    let mut in_cite = false;
    for c in raw.chars() {
        match c {
            '\u{e200}' => in_cite = true,
            '\u{e201}' => in_cite = false,
            _ if in_cite => {}
            _ if ('\u{e202}'..='\u{e2ff}').contains(&c) => {}
            _ => out.push(c),
        }
    }
    CITE_TAG.replace_all(&out, "").into_owned()
}

/// Collect source URLs from `content_references` + `safe_urls` (shapes vary; any http string counts).
fn collect_refs(meta: Option<&Value>, out: &mut Vec<String>) {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                if s.starts_with("http") && !out.iter().any(|u| u == s) {
                    out.push(s.clone());
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => o.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let meta = match meta {
        Some(m) => m,
        None => return,
    };
    if let Some(cr) = meta.get("content_references") {
        walk(cr, out);
    }
    if let Some(su) = meta.get("safe_urls") {
        walk(su, out);
    }
}

/// Live per-tier limits: the tool allowances from `conversation/init` plus the subscription plan.
/// All three calls are plain authenticated reads (not behind the generation anti-bot gate), so the
/// lightweight cookie client handles them — no browser needed.
pub(crate) async fn limits(base: &str, client: &wreq::Client, acct: &str) -> Result<LiveLimits> {
    // Shares the bearer cache with the turn path, so polling limits doesn't re-hit
    // `/api/auth/session` (which rotates the session cookie); the captured `Set-Cookie` updates are
    // handed back for the router to persist.
    let (bearer, account_id, updates) = ensure_bearer(base, client, acct).await?;
    let auth = format!("Bearer {bearer}");

    let init: Value = {
        let resp = client
            .post(format!("{base}/backend-api/conversation/init"))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            tracing::warn!(provider = "chatgpt_web", endpoint = "conversation/init", %status, body = %body.chars().take(240).collect::<String>(), "live limits request failed");
        }
        serde_json::from_str(&body).unwrap_or(Value::Null)
    };

    let tier = account_tier(base, client, &auth, &account_id)
        .await
        .and_then(|p| friendly_plan(Some(p)))
        .or_else(|| plan_from_jwt(&bearer).and_then(|p| friendly_plan(Some(p))));
    let models = model_catalog(base, client, &auth).await;
    let mut payload = json!({"init": init, "models": Value::Null, "tier": tier});
    payload["models"] = serde_json::to_value(&models).unwrap_or(Value::Null);
    let mut out = parse_limits_json(&payload)?;
    out.models = models;
    out.cookie_updates = updates;
    if out.identity.is_none() {
        out.identity = email_from_jwt(&bearer);
    }
    if out.tier.is_none() {
        out.tier = plan_from_jwt(&bearer).and_then(|p| friendly_plan(Some(p)));
    }
    Ok(out)
}

pub(crate) fn parse_limits_json(payload: &Value) -> Result<LiveLimits> {
    let parsed = |key: &str| match &payload[key] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        v => v.clone(),
    };
    let init = parsed("init");
    let model_json = parsed("models");
    let tier_json = parsed("tier");
    let feat = |v: &Value, name_key: &str| {
        Some(FeatureLimit::simple(
            v[name_key].as_str().filter(|s| !s.is_empty())?,
            v["remaining"].as_i64()?,
            v["reset_after"].as_str().map(str::to_string),
        ))
    };
    let mut features: Vec<FeatureLimit> = Vec::new();
    if let Some(arr) = init["limits_progress"].as_array() {
        features.extend(arr.iter().filter_map(|v| feat(v, "feature_name")));
    }
    // Per-model message caps (usually empty on Plus until you near a cap — the "X messages left").
    if let Some(arr) = init["model_limits"].as_array() {
        features.extend(arr.iter().filter_map(|v| {
            let slug = v["model_slug"].as_str()?;
            Some(FeatureLimit::simple(
                format!("model:{slug}"),
                v["remaining"].as_i64()?,
                v["reset_after"].as_str().map(str::to_string),
            ))
        }));
    }

    let session = parsed("session");
    Ok(LiveLimits {
        tier: tier_json.as_str().map(str::to_string).or_else(|| {
            account_tier_value(&tier_json)
                .or_else(|| account_tier_value(&init))
                .or_else(|| {
                    session
                        .get("accessToken")
                        .and_then(Value::as_str)
                        .and_then(plan_from_jwt)
                })
                .and_then(|v| friendly_plan(Some(v)))
        }),
        features,
        models: model_catalog_value(&model_json),
        cookie_updates: Vec::new(),
        identity: identity_from_session(&session),
    })
}

fn model_catalog_value(v: &Value) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    for preset in presets(v) {
        if models.last().is_none_or(|m| m.name != preset.model) {
            models.push(ModelInfo {
                id: preset.model.to_lowercase(),
                name: preset.model,
                levels: Vec::new(),
                remaining: None,
                total: None,
                window_secs: None,
                reset_after: None,
                locked: false,
            });
        }
        if let Some(model) = models.last_mut() {
            model.levels.push(preset.level);
        }
    }
    models
}

pub(crate) const MODELS_PATH: &str = "/backend-api/models?history_and_training_disabled=false";

/// One choice of the composer's model picker, with the names its send request uses.
pub(crate) struct Preset {
    model: String,
    level: String,
    pub(crate) slug: String,
    pub(crate) effort: Option<String>,
}

pub(crate) fn presets(models: &Value) -> Vec<Preset> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for version in list(&models["versions"]) {
        if version["enabled"] == false {
            continue;
        }
        for choice in list(&version["intelligence_presets"]) {
            let (Some(model), Some(level), Some(slug), "available") = (
                version["display_text_for_intelligence"].as_str(),
                choice["title"].as_str(),
                choice["model_slug"].as_str(),
                choice["preset_type"].as_str().unwrap_or("available"),
            ) else {
                continue;
            };
            out.push(Preset {
                model: model.to_string(),
                level: level.to_lowercase(),
                slug: slug.to_string(),
                effort: choice["thinking_effort"].as_str().map(str::to_string),
            });
        }
    }
    out
}

/// The presets `want` can mean: "gpt-6.2" and "high" leave the other half open.
pub(crate) fn named_presets<'a>(presets: &'a [Preset], want: &str) -> Result<Vec<&'a Preset>> {
    let key = |parts: &[&str]| -> String {
        let chars = parts.iter().flat_map(|part| part.chars());
        chars
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let wanted = key(&[want]);
    let named: Vec<&Preset> = presets
        .iter()
        .filter(|p| {
            let (model, level) = (p.model.as_str(), p.level.as_str());
            [&[model][..], &[level], &[model, level], &[level, model]]
                .iter()
                .any(|name| key(name) == wanted)
        })
        .collect();
    if !named.is_empty() {
        return Ok(named);
    }
    if presets.is_empty() {
        return Err(Error::BadResponse("chatgpt_web: model list"));
    }
    let mut offered: Vec<String> = Vec::new();
    for p in presets {
        match offered
            .last_mut()
            .filter(|line| line.starts_with(&format!("{} (", p.model)))
        {
            Some(line) => line.insert_str(line.len() - 1, &format!(", {}", p.level)),
            None => offered.push(format!("{} ({})", p.model, p.level)),
        }
    }
    Err(Error::Provider {
        provider: "chatgpt_web",
        status: 400,
        body: format!(
            "unknown model {want:?}; use a model, a level or both, such as \"{} {}\". Offered: {}",
            presets[0].model.to_lowercase(),
            presets[0].level,
            offered.join(", ")
        ),
    })
}

pub(crate) fn unknown_model(e: &Error) -> bool {
    matches!(e, Error::Provider { status: 400, body, .. } if body.starts_with("unknown model"))
}

/// Fill the half that was left open from the account's own selection, else with medium thinking.
pub(crate) fn closest_preset<'a>(
    presets: &[Preset],
    named: &[&'a Preset],
    account: &Value,
) -> &'a Preset {
    let config = &account["settings"]["last_used_model_config"];
    let own = |map: &str, key: &str| {
        let on = |client: &str| config[map][client][key].as_str();
        on("web").or_else(|| on("default"))
    };
    let slugs = &config["slugs"];
    let slug = slugs["web"].as_str().or_else(|| slugs["default"].as_str());
    let effort = slug.and_then(|slug| own("juices", slug));
    let current = presets.iter().find(|p| {
        Some(p.slug.as_str()) == slug && (p.effort.is_none() || p.effort.as_deref() == effort)
    });
    let rank = |p: &&&Preset| {
        let same = current.map_or(0, |c| {
            i32::from(c.model == p.model) + i32::from(c.level == p.level)
        });
        (same, p.level == "medium")
    };
    named
        .iter()
        .rev()
        .max_by_key(rank)
        .copied()
        .unwrap_or(named[0])
}

fn account_tier_value(v: &Value) -> Option<String> {
    v["accounts"].as_object()?.values().find_map(|a| {
        a.pointer("/account/plan_type")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

/// Best-effort account email (masked in the dashboard + duplicate-account detection): `user.email`
/// from the session, falling back to the access-token JWT's `.../profile` email claim.
pub(crate) async fn identity(base: &str, client: &wreq::Client) -> Result<Option<String>> {
    let sess = client
        .get(format!("{base}/api/auth/session"))
        .send()
        .await?
        .text()
        .await
        .unwrap_or_default();
    let sess: Value = serde_json::from_str(&sess)?;
    if let Some(email) = sess.pointer("/user/email").and_then(|x| x.as_str()) {
        return Ok(Some(email.to_string()));
    }
    Ok(sess
        .get("accessToken")
        .and_then(|x| x.as_str())
        .and_then(email_from_jwt))
}

/// The models an agent can pass as `model`. Best-effort; empty on any failure.
async fn model_catalog(base: &str, client: &wreq::Client, auth: &str) -> Vec<ModelInfo> {
    let (status, text) = async {
        let resp = client
            .get(format!("{base}{MODELS_PATH}"))
            .header("authorization", auth)
            .send()
            .await
            .ok()?;
        let status = resp.status();
        let text = resp.text().await.ok()?;
        Some((status, text))
    }
    .await
    .unwrap_or_else(|| (wreq::StatusCode::INTERNAL_SERVER_ERROR, String::new()));
    if !status.is_success() {
        tracing::warn!(provider = "chatgpt_web", endpoint = "models", %status, body = %text.chars().take(240).collect::<String>(), "live model catalog request failed");
    }
    model_catalog_value(&serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn account_tier(
    base: &str,
    client: &wreq::Client,
    auth: &str,
    account_id: &str,
) -> Option<String> {
    let mut req = client
        .get(format!("{base}/backend-api/accounts/check/v4-2023-04-27"))
        .header("authorization", auth);
    if !account_id.is_empty() {
        req = req.header("chatgpt-account-id", account_id);
    }
    let resp = req.send().await.ok()?;
    let status = resp.status();
    let body = resp.text().await.ok()?;
    if !status.is_success() {
        tracing::warn!(provider = "chatgpt_web", endpoint = "accounts/check", %status, body = %body.chars().take(240).collect::<String>(), "live account tier request failed");
    }
    let v: Value = serde_json::from_str(&body).ok()?;
    v["accounts"].as_object()?.values().find_map(|a| {
        a.pointer("/account/plan_type")
            .and_then(|x| x.as_str())
            .map(str::to_string)
    })
}

/// OpenAI's `plan_type` / `subscription_plan` (`plus`, `chatgptplusplan`, …) → a short badge.
/// Missing plan is `None` (don't invent free); an explicit `free` plan still badges as `free`.
fn friendly_plan(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let lower = raw.to_ascii_lowercase();
    let stripped = lower.strip_prefix("chatgpt").unwrap_or(&lower);
    let key = stripped.strip_suffix("plan").unwrap_or(stripped);
    Some(match key {
        "" | "free" => "free".to_string(),
        "plus" => "Plus".into(),
        "pro" => "Pro".into(),
        "team" => "Team".into(),
        "enterprise" => "Enterprise".into(),
        "max" => "Max".into(),
        "max5" => "Max 5×".into(),
        "max20" => "Max 20×".into(),
        _ => capitalize(key),
    })
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Web search is on by default for the search capability; `mode` of chat/off/none turns it off.
pub(crate) fn web_search_on(input: &Input) -> bool {
    !matches!(
        input
            .mode
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("chat" | "off" | "none" | "nosearch")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_latest_visible_answer() {
        let conv = json!({"mapping": {
            "a": {"message": {"id": "a", "author": {"role": "user"}, "recipient": "all",
                "create_time": 1.0, "content": {"content_type": "text", "parts": ["hi"]}}},
            "b": {"parent": "a", "message": {"id": "b", "author": {"role": "assistant"}, "recipient": "all",
                "create_time": 2.0, "content": {"content_type": "text", "parts": ["older"]}}},
            "c": {"parent": "b", "message": {"id": "c", "author": {"role": "assistant"}, "recipient": "all",
                "create_time": 3.0, "content": {"content_type": "text", "parts": ["The \u{e200}cite\u{e201}answer."]},
                "metadata": {"safe_urls": ["https://example.com"]}}},
        }});
        let out = finished_answer(conv, &HashSet::new()).unwrap();
        assert!(out.text.contains("The answer."));
        assert!(!out.text.contains('\u{e200}'));
        assert!(out.text.contains("example.com"));
    }

    #[test]
    fn only_a_finished_answer_counts() {
        let now = chrono::Utc::now().timestamp() as f64;
        let msg = |t: f64, text: &str, status: &str, end: Value| {
            json!({"parent": "q", "message": {"author": {"role": "assistant"}, "create_time": now + t,
                "status": status, "end_turn": end,
                "content": {"content_type": "text", "parts": [text]}}})
        };
        let done = "finished_successfully";
        let preamble = msg(1.0, "I'll look that up.", done, json!(false));
        let old = HashSet::from(["old".to_string()]);
        let answer = |mut conv: Value| {
            conv["mapping"]["q"] =
                json!({"parent": "old", "message": {"author": {"role": "user"}}});
            finished_answer(conv, &old).map(|out| out.text)
        };

        let mut earlier = msg(9.0, "Earlier answer", done, json!(true));
        assert_eq!(answer(json!({"mapping": {"old": earlier}})), None);
        earlier["parent"] = json!("old");
        assert_eq!(answer(json!({"mapping": {"late": earlier}})), None);
        assert_eq!(answer(json!({"mapping": {"a": preamble}})), None);
        let half = msg(2.0, "Half of", "in_progress", Value::Null);
        assert_eq!(answer(json!({"mapping": {"a": preamble, "b": half}})), None);
        let full = msg(2.0, "42", done, json!(true));
        let thoughts = msg(3.0, "", done, json!(false));
        assert_eq!(
            answer(json!({"mapping": {"a": preamble, "b": full, "c": thoughts}})).as_deref(),
            Some("42")
        );
        let abandoned = msg(-7200.0, "Half of", "in_progress", Value::Null);
        assert_eq!(
            answer(json!({"mapping": {"a": abandoned, "b": full}})).as_deref(),
            Some("42")
        );
        assert_eq!(answer(json!({"mapping": {"a": abandoned}})), None);
    }

    #[test]
    fn extracts_assistant_without_recipient() {
        let conv = json!({"mapping": {
            "q": {"message": {"author": {"role": "user"}}},
            "x": {"parent": "q", "message": {"author": {"role": "assistant"}, "create_time": 4.0,
                "content": {"content_type": "text", "parts": ["current <Cite ref=\"turn740992793search2\"/>"]}}}
        }});
        let out = finished_answer(conv, &HashSet::new()).unwrap();
        assert_eq!(out.text, "current");
    }

    #[test]
    fn a_model_choice_is_checked_whole() {
        let version = |name: &str, slug: &str| {
            let choice = |title: &str, lane: &str, effort: Value| {
                json!({"title": title, "model_slug": format!("{slug}-{lane}"),
                    "thinking_effort": effort, "preset_type": "available"})
            };
            json!({"display_text_for_intelligence": name, "enabled": true, "intelligence_presets": [
                choice("Instant", "instant", Value::Null),
                choice("Medium", "thinking", json!("standard")),
                choice("High", "thinking", json!("extended")),
            ]})
        };
        let models =
            json!({"versions": [version("GPT-6.2", "gpt-6-2"), version("GPT-6", "gpt-6")]});
        let presets = presets(&models);
        let account = json!({"settings": {"last_used_model_config": {
            "slugs": {"default": "gpt-6-thinking", "web": "gpt-6-2-thinking"},
            "juices": {"web": {"gpt-6-2-thinking": "extended"}},
        }}});
        let pick = |want: &str, account: &Value| {
            let named = named_presets(&presets, want)?;
            let preset = closest_preset(&presets, &named, account);
            Ok::<_, Error>((preset.slug.clone(), preset.effort.clone()))
        };
        for (want, slug, effort) in [
            ("GPT-6 instant", "gpt-6-instant", None),
            ("high, gpt-6", "gpt-6-thinking", Some("extended")),
            ("medium", "gpt-6-2-thinking", Some("standard")),
            ("gpt-6", "gpt-6-thinking", Some("extended")),
        ] {
            let got = pick(want, &account).unwrap();
            assert_eq!(got, (slug.into(), effort.map(String::from)), "{want}");
        }
        let unread = pick("gpt-6", &Value::Null).unwrap();
        assert_eq!(unread.1.as_deref(), Some("standard"));
        for want in ["o3 high", "high gpt-7", "gpt-6 turbo"] {
            assert!(unknown_model(&pick(want, &account).unwrap_err()));
        }
        let catalog = model_catalog_value(&models);
        assert_eq!(catalog[1].id, "gpt-6");
        assert_eq!(catalog[1].levels, ["instant", "medium", "high"]);
    }

    #[test]
    fn dr_report_from_widget_state() {
        let ws = json!({
            "status": "completed",
            "report_message": {"content": {"content_type": "text", "parts": ["# Report\nbody"]},
                "metadata": {"content_references": [{"url": "https://src.dev"}]}}
        })
        .to_string();
        let conv = json!({"mapping": {
            "x": {"message": {"author": {"role": "assistant"},
                "metadata": {"chatgpt_sdk": {"widget_state": ws}}}}
        }});
        let (report, sources) = dr_report(&conv).unwrap();
        assert!(report.contains("# Report"));
        assert_eq!(sources, ["https://src.dev"]);
    }

    #[test]
    fn dr_report_none_while_running() {
        let ws = json!({"status": "running", "report_message": null}).to_string();
        let conv = json!({"mapping": {
            "x": {"message": {"metadata": {"chatgpt_sdk": {"widget_state": ws}}}}
        }});
        assert!(dr_report(&conv).is_none());
    }

    #[test]
    fn friendly_plan_badges() {
        assert_eq!(friendly_plan(None), None);
        assert_eq!(
            friendly_plan(Some("chatgptfreeplan".into())).as_deref(),
            Some("free")
        );
        assert_eq!(
            friendly_plan(Some("chatgptplusplan".into())).as_deref(),
            Some("Plus")
        );
        assert_eq!(
            friendly_plan(Some("chatgptproplan".into())).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            friendly_plan(Some("chatgptmaxplan".into())).as_deref(),
            Some("Max")
        );
        assert_eq!(
            friendly_plan(Some("chatgptmax5plan".into())).as_deref(),
            Some("Max 5×")
        );
        assert_eq!(
            friendly_plan(Some("chatgptmax20plan".into())).as_deref(),
            Some("Max 20×")
        );
        assert_eq!(
            friendly_plan(Some("chatgptteamplan".into())).as_deref(),
            Some("Team")
        );
        // `account.plan_type` hands back bare lower-case tiers (the real current plan).
        assert_eq!(friendly_plan(Some("free".into())).as_deref(), Some("free"));
        assert_eq!(friendly_plan(Some("plus".into())).as_deref(), Some("Plus"));
        assert_eq!(friendly_plan(Some("pro".into())).as_deref(), Some("Pro"));
        assert_eq!(friendly_plan(Some("max".into())).as_deref(), Some("Max"));
        assert_eq!(friendly_plan(Some("team".into())).as_deref(), Some("Team"));
    }

    #[test]
    fn parse_limits_reads_plan_and_email_from_browser_payload() {
        let payload = json!({
            "init": json!({"limits_progress":[{"feature_name":"image_gen","remaining":2}]}).to_string(),
            "models": "{}",
            "tier": json!({"accounts":{"default":{"account":{"plan_type":"plus"}}}}).to_string(),
            "session": {"user":{"email":"a@t.org"}},
        });
        let ll = parse_limits_json(&payload).unwrap();
        assert_eq!(ll.tier.as_deref(), Some("Plus"));
        assert_eq!(ll.identity.as_deref(), Some("a@t.org"));
        assert_eq!(ll.features[0].feature, "image_gen");
    }

    #[test]
    fn parse_limits_reads_plan_from_session_jwt_when_check_fails() {
        let claims = json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acc",
                "chatgpt_plan_type": "plus"
            },
            "https://api.openai.com/profile": {"email": "a@t.org"}
        });
        let jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let payload = json!({
            "init": json!({"limits_progress":[{"feature_name":"image_gen","remaining":2}]}).to_string(),
            "models": "{}",
            "tier": "<html>denied</html>",
            "session": {"accessToken": jwt, "user":{"email":"a@t.org"}},
        });
        let ll = parse_limits_json(&payload).unwrap();
        assert_eq!(ll.tier.as_deref(), Some("Plus"));
        assert_eq!(ll.identity.as_deref(), Some("a@t.org"));
    }
}

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use super::{uuid4, with_sources, Capability, Input, LiveLimits, ModelInfo, OutImage, Outcome};
use crate::error::{Error, Result};

// Inline poll budgets, as in chatgpt_web: brief on kickoff, longer once the caller is polling.
const KICKOFF_WAIT: u64 = 90;
const POLL_WAIT: u64 = 240;
// Runs finish in minutes; one still empty after this died upstream and would read as running forever.
const DR_MAX_AGE: i64 = 3600;
const PREFLIGHT_URL: &str = "https://www.google.com";
const ROTATE_URL: &str = "https://accounts.google.com/RotateCookies";
const BOOTSTRAP_TTL: Duration = Duration::from_secs(300);
const ROTATE_EVERY: Duration = Duration::from_secs(60);
const MAX_BOOTSTRAP_CACHE: usize = 64;
const SORRY_COOLDOWN: Duration = Duration::from_secs(300);
// Stable account cookies; rotating cookies (1PSIDTS/3PSIDTS/AEC/SIDCC) stay out of the key.
const SESSION_COOKIES: &[&str] = &[
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-OSID",
    "OSID",
    "SID",
    "SAPISID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
    "HSID",
    "SSID",
    "APISID",
];

type CacheKey = (String, Vec<(String, String)>);
// Holds a bootstrap the cache won't keep, a failure or guest tokens, for the calls already waiting.
type Flight = tokio::sync::Mutex<Option<Result<Tokens>>>;

#[derive(Clone)]
struct Tokens {
    at: String,
    bl: String,
    fsid: String,
}

struct CachedTokens {
    tokens: Tokens,
    fetched_at: Instant,
    seq: u64,
}

#[derive(Default)]
struct BootstrapCache {
    entries: HashMap<CacheKey, CachedTokens>,
    locks: HashMap<CacheKey, Weak<Flight>>,
    rotated: HashMap<CacheKey, Instant>,
    next_seq: u64,
}

static BOOTSTRAP_CACHE: LazyLock<Mutex<BootstrapCache>> =
    LazyLock::new(|| Mutex::new(BootstrapCache::default()));

fn session_lock(key: &CacheKey) -> Arc<Flight> {
    let mut cache = BOOTSTRAP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.locks.retain(|_, w| w.strong_count() > 0);
    if let Some(lock) = cache.locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Flight::default());
    cache.locks.insert(key.clone(), Arc::downgrade(&lock));
    lock
}

fn cache_key(base: &str, client: &wreq::Client) -> CacheKey {
    let mut cookies = Vec::new();
    if let Some(hv) = wreq::Url::parse(&format!("{base}/app"))
        .ok()
        .and_then(|url| client.get_cookies(&url))
    {
        // `to_str` rejects the whole header over one non-ASCII cookie.
        for part in String::from_utf8_lossy(hv.as_bytes()).split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                cookies.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    // A session without any stable cookie keys on everything it has, so it never shares tokens.
    if cookies
        .iter()
        .any(|(k, _)| SESSION_COOKIES.contains(&k.as_str()))
    {
        cookies.retain(|(k, _)| SESSION_COOKIES.contains(&k.as_str()));
    }
    cookies.sort_unstable();
    (base.to_string(), cookies)
}

fn cached_tokens(key: &CacheKey, ttl: Duration) -> Option<(Tokens, u64)> {
    let mut cache = BOOTSTRAP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match cache.entries.get(key) {
        Some(entry) if entry.fetched_at.elapsed() < ttl => Some((entry.tokens.clone(), entry.seq)),
        Some(_) => {
            cache.entries.remove(key);
            None
        }
        None => None,
    }
}

fn store_tokens(key: CacheKey, tokens: Tokens) {
    // Guest tokens would keep answering for a session that has since signed in.
    if tokens.at.is_empty() {
        return;
    }
    let mut cache = BOOTSTRAP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entries
        .retain(|_, v| v.fetched_at.elapsed() < BOOTSTRAP_TTL);
    if cache.entries.len() >= MAX_BOOTSTRAP_CACHE && !cache.entries.contains_key(&key) {
        if let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, v)| v.fetched_at)
            .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest);
        }
    }
    cache.next_seq += 1;
    let seq = cache.next_seq;
    cache.entries.insert(
        key,
        CachedTokens {
            tokens,
            fetched_at: Instant::now(),
            seq,
        },
    );
}

fn invalidate_tokens(key: &CacheKey) {
    BOOTSTRAP_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .remove(key);
}

fn rotation_due(key: CacheKey) -> bool {
    let mut cache = BOOTSTRAP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.rotated.retain(|_, at| at.elapsed() < ROTATE_EVERY);
    let due = !cache.rotated.contains_key(&key);
    if due {
        cache.rotated.insert(key, Instant::now());
    }
    due
}

fn forget_rotation(key: &CacheKey) {
    BOOTSTRAP_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .rotated
        .remove(key);
}

fn is_auth_retryable(err: &Error) -> bool {
    matches!(err, Error::Provider { status: 400 | 401, body, .. } if !body.starts_with("no session token"))
}

fn no_session_err() -> Error {
    Error::Provider {
        provider: "gemini_web",
        status: 401,
        body: format!(
            "no session token; {}",
            crate::usage::provider_login_hint("gemini_web")
        ),
    }
}

fn signed_out_err() -> Error {
    Error::Provider {
        provider: "gemini_web",
        status: 401,
        body: format!(
            "gemini session is signed out; {}",
            crate::usage::provider_login_hint("gemini_web")
        ),
    }
}

fn is_sorry(resp: &wreq::Response) -> bool {
    resp.url().path().contains("/sorry")
        || resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|l| l.contains("/sorry"))
}

fn throttled(resp: &wreq::Response) -> Option<Error> {
    // Google's unusual-traffic page blocks the address, so a dead session is only one possible cause.
    if is_sorry(resp) {
        return Some(Error::rate_limit_after(
            "gemini_web: Google served its unusual-traffic page; retry later or sign in again",
            Some(SORRY_COOLDOWN),
        ));
    }
    (resp.status().as_u16() == 429).then(|| {
        Error::rate_limit_after(
            "gemini_web: rate limited",
            crate::error::parse_retry_after(
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            ),
        )
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn app_page(base: &str, client: &wreq::Client) -> Result<String> {
    let mut resp = client.get(format!("{base}/app")).send().await?;
    if let Some(e) = throttled(&resp) {
        return Err(e);
    }
    if resp.status().is_server_error() {
        return Err(Error::Provider {
            provider: "gemini_web",
            status: resp.status().as_u16(),
            body: "app page failed".into(),
        });
    }
    // On HTTP/2, stop once WIZ_global_data's script block closes (~130 KB vs ~870 KB); dropping
    // resets the stream without tearing down the pooled connection.
    let early_stop = resp.version() == wreq::Version::HTTP_2;
    let mut buf = Vec::new();
    let mut wiz_pos = None;
    while let Some(chunk) = resp.chunk().await? {
        let prev = buf.len();
        buf.extend_from_slice(&chunk);
        if !early_stop {
            continue;
        }
        if wiz_pos.is_none() {
            let from = prev.saturating_sub(b"WIZ_global_data".len());
            if let Some(off) = find_bytes(&buf[from..], b"WIZ_global_data") {
                wiz_pos = Some(from + off);
            }
        }
        if let Some(start) = wiz_pos {
            let from = prev.saturating_sub(b"</script>".len()).max(start);
            if find_bytes(&buf[from..], b"</script>").is_some() {
                break;
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn tokens_from_page(page: &str) -> Option<Tokens> {
    if !booted(page) {
        return None;
    }
    Some(Tokens {
        at: scrape(page, "SNlM0e").unwrap_or_default(),
        bl: scrape(page, "cfb2h").unwrap_or_default(),
        fsid: scrape(page, "FdrFJe").unwrap_or_default(),
    })
}

async fn fetch_bootstrap(
    base: &str,
    client: &wreq::Client,
    preflight: &str,
    rotate: &str,
) -> Result<Tokens> {
    // Hit /app directly first: full captured cookie sets already carry consent cookies, and
    // unconditional RotateCookies clobbers a valid 1PSIDTS. Fall back to preflight + rotate once.
    let first = tokens_from_page(&app_page(base, client).await?);
    if let Some(tokens) = first.as_ref().filter(|t| !t.at.is_empty()) {
        return Ok(tokens.clone());
    }
    let key = cache_key(base, client);
    if !rotation_due(key.clone()) {
        return first.ok_or_else(no_session_err);
    }
    let _ = tokio::join!(
        client.get(preflight).send(),
        client
            .post(rotate)
            .header("content-type", "application/json")
            .header("origin", "https://accounts.google.com")
            .body("[000,\"-0000000000000000000\"]")
            .send(),
    );
    let second = tokens_from_page(&app_page(base, client).await?);
    // The new cookies live in this client only; one rebuilt from the saved session rotates again.
    if second.as_ref().is_some_and(|t| !t.at.is_empty()) {
        forget_rotation(&key);
    }
    second.or(first).ok_or_else(no_session_err)
}

async fn fetch_and_cache(
    base: &str,
    client: &wreq::Client,
    preflight: &str,
    rotate: &str,
    pre_key: &CacheKey,
    flight: &mut Option<Result<Tokens>>,
) -> Result<Tokens> {
    if let Some(res) = flight {
        return share(res);
    }
    let res = fetch_bootstrap(base, client, preflight, rotate).await;
    invalidate_tokens(pre_key);
    match &res {
        Ok(tokens) if !tokens.at.is_empty() => {
            store_tokens(cache_key(base, client), tokens.clone())
        }
        _ => *flight = Some(share(&res)),
    }
    res
}

fn share(res: &Result<Tokens>) -> Result<Tokens> {
    let (status, body) = match res {
        Ok(tokens) => return Ok(tokens.clone()),
        Err(Error::RateLimit {
            message,
            retry_after,
        }) => return Err(Error::rate_limit_after(message, *retry_after)),
        Err(Error::Provider { status, body, .. }) => (*status, body.clone()),
        Err(e) => (0, e.to_string()),
    };
    Err(Error::Provider {
        provider: "gemini_web",
        status,
        body,
    })
}

async fn bootstrap_with(
    base: &str,
    client: &wreq::Client,
    preflight: &str,
    rotate: &str,
    ttl: Duration,
) -> Result<(Tokens, Option<u64>)> {
    let key = cache_key(base, client);
    if let Some((tokens, seq)) = cached_tokens(&key, ttl) {
        return Ok((tokens, Some(seq)));
    }
    let lock = session_lock(&key);
    let mut flight = lock.lock().await;
    let key = cache_key(base, client);
    if let Some((tokens, seq)) = cached_tokens(&key, ttl) {
        return Ok((tokens, Some(seq)));
    }
    Ok((
        fetch_and_cache(base, client, preflight, rotate, &key, &mut flight).await?,
        None,
    ))
}

async fn bootstrap(base: &str, client: &wreq::Client) -> Result<(Tokens, Option<u64>)> {
    bootstrap_with(base, client, PREFLIGHT_URL, ROTATE_URL, BOOTSTRAP_TTL).await
}

async fn refresh_tokens(base: &str, client: &wreq::Client, stale_seq: u64) -> Result<Tokens> {
    let key = cache_key(base, client);
    let lock = session_lock(&key);
    let mut flight = lock.lock().await;
    let key = cache_key(base, client);
    if let Some((tokens, seq)) = cached_tokens(&key, BOOTSTRAP_TTL) {
        if seq != stale_seq {
            return Ok(tokens);
        }
        invalidate_tokens(&key);
    }
    fetch_and_cache(base, client, PREFLIGHT_URL, ROTATE_URL, &key, &mut flight).await
}

pub async fn call(
    base: &str,
    client: &wreq::Client,
    cap: Capability,
    input: &Input,
) -> Result<Outcome> {
    if !matches!(
        cap,
        Capability::Search | Capability::DeepResearch | Capability::Image
    ) {
        return Err(Error::Unsupported("gemini_web"));
    }
    // Deep research is a 3-step flow, threaded via the session token:
    //   1. deep_research(query)        -> DR-flagged turn returns a PLAN + a `dr|<ids>` session
    //   2. deep_research(session, ...) -> "start" launches the research; other text edits the plan
    //   3. deep_research(`dr|poll|<cid>`) -> reads the conversation until the report lands
    let raw_session = input.session.as_deref();
    let poll_cid = raw_session.and_then(|s| s.strip_prefix("dr|poll|"));
    let q = match poll_cid {
        Some(_) => "",
        None => input.need_query()?,
    };
    let is_dr_run = raw_session.is_some_and(|s| s.starts_with("dr|"));
    let resume_meta = raw_session.map(|s| s.strip_prefix("dr|").unwrap_or(s));
    let want_dr_plan = matches!(cap, Capability::DeepResearch) && !is_dr_run;
    let dr_start = is_dr_run
        && matches!(
            q.trim().to_ascii_lowercase().as_str(),
            "start" | "start research" | "go" | "run" | ""
        );
    // A run goes on upstream even when its start turn ends unfinished.
    let launched = |text: &str| {
        is_dr_run && (text.contains("immersive_entry_chip") || dr_start && cut_short(text))
    };
    let query = if dr_start { "Start research" } else { q };
    let model = match cap {
        Capability::DeepResearch => model_id(input.model.as_deref()),
        _ => pick_model(input.model.as_deref())?,
    };

    let (mut tokens, mut cached_seq) = bootstrap(base, client).await?;

    if let Some(ids) = poll_cid {
        let started = Instant::now();
        let res = wait_for_dr(base, client, &tokens, ids, POLL_WAIT, 0).await;
        if let (Err(ref e), Some(stale)) = (&res, cached_seq) {
            // Cached tokens can outlive the login, which reads as a missing run.
            if is_auth_retryable(e) || matches!(e, Error::Provider { status: 404, .. }) {
                let fresh = refresh_tokens(base, client, stale).await?;
                let left = POLL_WAIT.saturating_sub(started.elapsed().as_secs());
                return wait_for_dr(base, client, &fresh, ids, left, 0).await;
            }
        }
        return res;
    }

    // File turns need the `at` (SNlM0e) token: without it push.clients6 issues an unsigned upload id
    // and the file turn fails with Bard 1100. Chat/deep-research work fine without it, but for an
    // attachment a token-less session is unusable — fail with a retryable error so the router fails
    // over to a sibling gemini session that still carries the token.
    if !input.file.is_empty() && tokens.at.is_empty() {
        return Err(Error::Provider {
            provider: "gemini_web",
            status: 0,
            body: format!(
                "gemini session can't attach files; {}",
                crate::usage::provider_login_hint("gemini_web")
            ),
        });
    }

    // Gemini has no image flag — it decides from prompt intent, so make the ask explicit.
    let img_prompt;
    let query: &str = if matches!(cap, Capability::Image) {
        img_prompt = format!("Generate an image of {query}");
        &img_prompt
    } else {
        query
    };

    // Optional attachments: upload each (content-push single multipart, like HanaokaYuzu's working
    // browserless client) and reference them in message_content[3] = [[[id], name], ...].
    let refs = if !input.file.is_empty() {
        let mut refs = Vec::with_capacity(input.file.len());
        for p in &input.file {
            let (name, _mime, bytes) = super::read_attachment(p)?;
            let id = upload(base, client, &bytes).await?;
            refs.push(json!([[id], name]));
        }
        Some(refs)
    } else {
        None
    };

    let text = loop {
        let uuid = uuid4().to_uppercase();
        let mut inner_val = build_inner(query, &uuid, resume_meta);
        // Plan edits and the start turn need the flags too: without them Gemini answers in chat.
        if want_dr_plan || is_dr_run {
            if let Value::Array(a) = &mut inner_val {
                let blob: String = std::iter::repeat_with(|| uuid4().replace('-', ""))
                    .take(82)
                    .collect();
                a[3] = json!(format!("!{}", &blob[..2600.min(blob.len())]));
                a[4] = json!(uuid4().replace('-', ""));
                a[49] = json!(1);
                a[54] = json!([[[[[1]]]]]);
                a[55] = json!([[1]]);
            }
        }
        if let Some(refs) = &refs {
            if let Value::Array(a) = &mut inner_val {
                if let Some(Value::Array(mc)) = a.get_mut(0) {
                    mc[3] = json!(refs);
                }
            }
        }
        let inner = serde_json::to_string(&inner_val)?;
        let freq = serde_json::to_string(&json!([Value::Null, inner]))?;
        let url = format!(
            "{base}/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate\
             ?bl={}&f.sid={}&hl=en&_reqid={}&rt=c",
            tokens.bl,
            tokens.fsid,
            reqid()
        );

        let mut req = client
            .post(url)
            .header(
                "content-type",
                "application/x-www-form-urlencoded;charset=utf-8",
            )
            .header("origin", "https://gemini.google.com")
            .header("referer", "https://gemini.google.com/")
            .header("x-same-domain", "1")
            .header("x-goog-ext-525005358-jspb", format!("[\"{uuid}\",1]"));
        if let Some(id) = &model {
            req = req.header(
                "x-goog-ext-525001261-jspb",
                format!("[1,null,null,null,\"{id}\",null,null,0,[4]]"),
            );
        }
        let mut resp = req
            .body(form_encode(&[("at", &tokens.at), ("f.req", &freq)]))
            .send()
            .await?;
        if let Some(e) = throttled(&resp) {
            return Err(e);
        }
        match resp.status().as_u16() {
            status @ (400 | 401) => {
                if let Some(stale) = cached_seq.take() {
                    tokens = refresh_tokens(base, client, stale).await?;
                    continue;
                }
                invalidate_tokens(&cache_key(base, client));
                return Err(Error::Provider {
                    provider: "gemini_web",
                    status,
                    body: format!(
                        "session may be expired; {}",
                        crate::usage::provider_login_hint("gemini_web")
                    ),
                });
            }
            _ => {
                let mut buf = Vec::new();
                let cut = loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => buf.extend_from_slice(&chunk),
                        Ok(None) => break None,
                        Err(e) => break Some(e),
                    }
                };
                let text = String::from_utf8_lossy(&buf).into_owned();
                match cut {
                    // The poll token of a launched run must survive the cut.
                    Some(e) if !launched(&text) => return Err(e.into()),
                    _ => break text,
                }
            }
        }
    };
    // Guest mode (no SNlM0e) still chats, but refuses images in the prompt's language and research
    // with Bard 1061.
    if tokens.at.is_empty()
        && match cap {
            Capability::Image => parse(&text).is_ok() && matches!(scan_image(&text), Ok(None)),
            Capability::DeepResearch => text.contains("(1061)"),
            _ => false,
        }
    {
        return Err(signed_out_err());
    }
    match bard_error(&text) {
        Some((1040, _)) => {
            invalidate_tokens(&cache_key(base, client));
            return Err(Error::Provider {
                provider: "gemini_web",
                status: 401,
                body: "gemini account must accept the updated terms at https://gemini.google.com"
                    .into(),
            });
        }
        Some((code, msg)) if code != 1037 && code != 1100 => {
            return Err(Error::Provider {
                provider: "gemini_web",
                status: 0,
                body: format!("gemini refused the turn ({code}): {msg}"),
            })
        }
        _ => {}
    }
    if matches!(cap, Capability::Image) {
        image_out(base, client, &text).await
    } else if launched(&text) {
        let out = parse(&text)?;
        // The report lands on this start turn, so poll by its `cid,rid` plus the start time.
        let ids = out
            .session
            .as_deref()
            .and_then(|m| m.rsplit_once(','))
            .map_or("", |(ids, _)| ids);
        let ids = format!("{ids},{}", chrono::Utc::now().timestamp());
        let mut run = wait_for_dr(base, client, &tokens, &ids, KICKOFF_WAIT, 1).await?;
        // Without its document link the turn may be a refusal, so show what it says.
        if run.session.is_some() && !text.contains("immersive_entry_chip") {
            run.text = format!("{}\n\n{}", out.text, run.text);
        }
        Ok(run)
    } else if want_dr_plan || (is_dr_run && !dr_start) {
        parse_plan(&text)
    } else {
        let mut out = parse(&text)?;
        if is_dr_run {
            out.session = out.session.map(|s| format!("dr|{s}"));
        } else if cut_short(&text) {
            return Err(Error::Provider {
                provider: "gemini_web",
                status: 0,
                body: "gemini stopped before finishing the answer; try again".into(),
            });
        }
        Ok(out)
    }
}

/// Extract a generated image and download its bytes. Gemini has no image flag — the prompt intent
/// triggers it; the URL lives at `candidate[12][7][0][k][0][3][3]` (googleusercontent, auth-scoped),
/// so we fetch it with the same session and return the bytes. Empty `[12][7]` = a text-only reply.
async fn image_out(base: &str, client: &wreq::Client, body: &str) -> Result<Outcome> {
    let url = match scan_image(body)? {
        Some(u) => u,
        None => {
            // Gemini answers a spent image quota with a plain-text "limit reached" turn.
            if body.contains("Image Generation Limit") {
                return Err(Error::QuotaExceeded(
                    "gemini_web: image generation limit reached — resets daily".into(),
                ));
            }
            // Where image generation is region-gated, Gemini replies in text saying so rather than
            // rendering an image.
            if body.contains("your location") {
                return Err(Error::Provider {
                    provider: "gemini_web",
                    status: 0,
                    body:
                        "image generation isn't available for this account/region on gemini_web; \
                           use grok_web or chatgpt_web"
                            .into(),
                });
            }
            return Err(Error::BadResponse(
                "gemini_web: no generated image (text-only reply?)",
            ));
        }
    };
    crate::outbound::validate_target(&url)?;
    let mut resp = client
        .get(&url)
        .header("referer", format!("{base}/"))
        .header("origin", base)
        .send()
        .await?;
    // The image URL 302s to a signed download host, and the session client doesn't follow redirects.
    for _ in 0..5 {
        let loc = match resp.headers().get("location").and_then(|v| v.to_str().ok()) {
            Some(l) if resp.status().is_redirection() => resp
                .url()
                .join(l)
                .map_err(|_| Error::BadResponse("gemini_web"))?,
            _ => break,
        };
        crate::outbound::validate_target(loc.as_str())?;
        resp = client.get(loc).send().await?;
    }
    let mime = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !resp.status().is_success() || !mime.starts_with("image/") {
        return Err(Error::BadResponse("gemini_web: image download failed"));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|_| Error::BadResponse("gemini_web"))?;
    let mut out = Outcome::new(String::new(), 1);
    out.image = Some(OutImage {
        mime,
        b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
    });
    Ok(out)
}

/// Find the last generated-image URL in the framed response. Live-confirmed path:
/// `candidate[12][7][0][k][0][3][3]` (candidate = `resp[4][i]`); an edit has key "8" for slot 7.
fn scan_image(body: &str) -> Result<Option<String>> {
    let mut found = None;
    for resp in replies(body) {
        for cand in resp?[4].as_array().into_iter().flatten() {
            for g in field(&cand[12], 8)[0].as_array().into_iter().flatten() {
                if let Some(u) = g[0][3][3].as_str() {
                    found = Some(u.to_string());
                }
            }
        }
    }
    Ok(found)
}

/// Upload one attachment to Google's Scotty push service and return its opaque id (a
/// `/contrib_service/ttl_1d/…_AX…` path) for `message_content[3]`. The web client uses a resumable
/// upload to `push.clients6.google.com` (NOT content-push.googleapis.com, which returns a shorter,
/// un-suffixed id the file turn then rejects with Bard 1100): a `start` POST returns an upload URL,
/// then an `upload, finalize` POST of the bytes returns the signed id in its body.
async fn upload(base: &str, client: &wreq::Client, bytes: &[u8]) -> Result<String> {
    // Upload to push.clients6.google.com (a *.google.com host, so the session cookies apply — unlike
    // content-push.googleapis.com which is *.googleapis.com and gets no cookies → unsigned id).
    // Resumable: `start` returns an upload URL; `upload, finalize` returns the signed id in its body.
    let start = client
        .post("https://push.clients6.google.com/upload/")
        .header("push-id", "feeds/mcudyrk2a4khkz")
        .header("x-tenant-id", "bard-storage")
        .header("x-goog-upload-protocol", "resumable")
        .header("x-goog-upload-command", "start")
        .header(
            "x-goog-upload-header-content-length",
            bytes.len().to_string(),
        )
        .header(
            "content-type",
            "application/x-www-form-urlencoded;charset=utf-8",
        )
        .header("origin", base)
        .header("referer", format!("{base}/"))
        .body(Vec::new())
        .send()
        .await?;
    if start.status().as_u16() == 429 {
        return Err(Error::rate_limit_after(
            "gemini_web: file upload rate limited",
            crate::error::parse_retry_after(
                start
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            ),
        ));
    }
    let upload_url = start
        .headers()
        .get("x-goog-upload-url")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .ok_or(Error::BadResponse("gemini_web"))?;
    let fin = client
        .post(&upload_url)
        .header("push-id", "feeds/mcudyrk2a4khkz")
        .header("x-tenant-id", "bard-storage")
        .header("x-goog-upload-command", "upload, finalize")
        .header("x-goog-upload-offset", "0")
        .header(
            "content-type",
            "application/x-www-form-urlencoded;charset=utf-8",
        )
        .header("origin", base)
        .header("referer", format!("{base}/"))
        .body(bytes.to_vec())
        .send()
        .await?;
    if fin.status().as_u16() == 429 {
        return Err(Error::rate_limit_after(
            "gemini_web: file upload rate limited",
            crate::error::parse_retry_after(
                fin.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            ),
        ));
    }
    if fin.status().as_u16() != 200 {
        return Err(Error::Provider {
            provider: "gemini_web",
            status: fin.status().as_u16(),
            body: "file upload rejected".into(),
        });
    }
    let id = fin.text().await.unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return Err(Error::BadResponse("gemini_web"));
    }
    Ok(id)
}

/// The inner f.req array (length 69): only a handful of indices carry data, the rest are null.
/// `resume` is a prior `cid,rid,rcid` token; setting inner[2] to it continues that conversation.
fn build_inner(prompt: &str, uuid: &str, resume: Option<&str>) -> Value {
    let mut a = vec![Value::Null; 69];
    a[0] = json!([prompt, 0, null, null, null, null, 0]);
    // Google's own messages are matched in English; answers follow the prompt's language anyway.
    a[1] = json!(["en"]);
    a[2] = match resume {
        Some(meta) => {
            let ids: Vec<&str> = meta.split(',').collect();
            json!([
                ids.first().copied().unwrap_or(""),
                ids.get(1).copied().unwrap_or(""),
                ids.get(2).copied().unwrap_or(""),
            ])
        }
        None => json!(["", "", "", null, null, null, null, null, null, ""]),
    };
    a[6] = json!([1]);
    a[7] = json!(1);
    a[10] = json!(1);
    a[11] = json!(0);
    a[17] = json!([[0]]);
    a[18] = json!(0);
    a[27] = json!(1);
    a[30] = json!([4]);
    a[41] = json!([1]);
    a[53] = json!(0);
    a[59] = json!(uuid);
    a[61] = json!([]);
    a[68] = json!(2);
    Value::Array(a)
}

/// Per-turn request id: seeded low, advanced by 100000 each call (matches the web client).
fn reqid() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static R: AtomicU64 = AtomicU64::new(10000);
    R.fetch_add(100_000, Ordering::Relaxed)
}

/// Scrape a `"key":"value"` JS literal from the bootstrap HTML (tolerates whitespace after `:`).
fn scrape(html: &str, key: &str) -> Option<String> {
    let anchor = format!("\"{key}\":");
    let i = html.find(&anchor)? + anchor.len();
    let rest = html[i..].trim_start().strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Any WIZ boot token is enough to chat. Guest pages carry all but `SNlM0e`, so this proves no login.
fn booted(page: &str) -> bool {
    ["SNlM0e", "cfb2h", "FdrFJe", "TuX5cc"]
        .iter()
        .any(|k| scrape(page, k).is_some())
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The JSON payloads of a response's `wrb.fr` items; a spent quota (1037) is an error.
fn replies(body: &str) -> impl Iterator<Item = Result<Value>> {
    frames(body)
        .into_iter()
        .filter_map(|f| serde_json::from_str::<Vec<Value>>(&f).ok())
        .flatten()
        .filter(|it| it[0] == "wrb.fr")
        .filter_map(|it| {
            if usage_limited(&it) {
                return Some(Err(Error::QuotaExceeded(
                    "gemini_web: usage limit exceeded".into(),
                )));
            }
            serde_json::from_str(it[2].as_str()?).ok().map(Ok)
        })
}

/// Field `n` of a message: slot `n - 1`, or a key of the object that ends a sparse array.
fn field(msg: &Value, n: usize) -> &Value {
    msg.as_array()
        .and_then(|a| a.last()?.get(n.to_string()))
        .unwrap_or(&msg[n - 1])
}

/// Conversation ids of a turn: cid,rid at `resp[1]`, rcid at `resp[4][0][0]`.
/// The closing frames of a reply carry no candidate, so an rcid once seen is kept.
fn turn_ids(resp: &Value, seen: Option<String>) -> Option<String> {
    let (Some(cid), Some(rid)) = (resp[1][0].as_str(), resp[1][1].as_str()) else {
        return seen;
    };
    let turn = format!("{cid},{rid},");
    match resp[4][0][0].as_str() {
        Some(rcid) => Some(turn + rcid),
        None => seen.filter(|ids| ids.starts_with(&turn)).or(Some(turn)),
    }
}

/// A card reply (weather, an error notice) starts with a link; its text follows or is at `[22][0]`.
fn reply_text(candidate: &Value) -> Option<&str> {
    let text = candidate[1][0].as_str()?;
    let Some(card) = text.strip_prefix("http://googleusercontent.com/card_content/") else {
        return Some(text);
    };
    match card
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start()
    {
        "" => candidate[22][0].as_str(),
        text => Some(text),
    }
}

/// Parse the framed StreamGenerate response. Frames are cumulative snapshots, so keep the finished
/// answer, else the longest, and the latest conversation ids for follow-ups.
fn parse(body: &str) -> Result<Outcome> {
    let mut best = String::new();
    let mut meta: Option<String> = None;
    for resp in replies(body) {
        let resp = resp?;
        if let Some(t) = reply_text(&resp[4][0]) {
            // The finished text can be shorter than the draft it replaces.
            if t.len() > best.len() || resp[4][0][8][0] == 2 {
                best = t.to_string();
            }
        }
        meta = turn_ids(&resp, meta);
    }
    if best.is_empty() {
        // Bard error 1100 on a file-attached turn: the session's upload id came back unsigned. This
        // tracks the `at` token — a session carrying SNlM0e signs the upload and works; one without
        // it (older/downgraded) gets 1100. The empty-`at` guard in `call` catches that case up front,
        // so reaching here means a token-carrying session still failed — surface it for failover.
        if matches!(bard_error(body), Some((1100, _))) {
            return Err(Error::Provider {
                provider: "gemini_web",
                status: 1100,
                body: format!(
                    "gemini rejected the attachment; {}",
                    crate::usage::provider_login_hint("gemini_web")
                ),
            });
        }
        return Err(Error::BadResponse("gemini_web"));
    }
    let reply = best.trim();
    // A canned reply is one or two short sentences; a real answer may quote it.
    let canned = [
        "I seem to be encountering an error",
        "I encountered an error doing what you asked",
    ];
    if reply.len() < 120 && canned.iter().any(|c| reply.starts_with(c)) {
        return Err(Error::BadResponse("gemini_web: temporary error reply"));
    }
    let mut out = Outcome::new(best, 1);
    out.session = meta;
    Ok(out)
}

/// Gemini marks an answer 1 while it grows and 2 once finished; a refusal may carry no mark.
fn cut_short(body: &str) -> bool {
    replies(body)
        .flatten()
        .filter_map(|resp| resp[4][0][8][0].as_i64())
        .last()
        .is_some_and(|mark| mark != 2)
}

/// Extract a deep-research PLAN (title, ETA, steps) + conversation ids. The plan lives at
/// field 56 of `resp[4][0][12]`: [0]=title, [1]=steps tree, [2]=eta.
fn parse_plan(body: &str) -> Result<Outcome> {
    let mut plan: Option<String> = None;
    let mut meta: Option<String> = None;
    for resp in replies(body) {
        let resp = resp?;
        let p = field(&resp[4][0][12], 56);
        if !p.is_null() {
            let title = p[0].as_str().unwrap_or("Research plan");
            let eta = p[2].as_str().unwrap_or_default();
            let mut steps = Vec::new();
            collect_strings(&p[1], &mut steps);
            plan = Some(format!("# {title}\n_{eta}_\n\n{}", steps.join("\n")));
        }
        meta = turn_ids(&resp, meta);
    }
    let plan = plan.ok_or(Error::BadResponse(
        "gemini_web: no research plan (deep research may be unavailable on this account)",
    ))?;
    let mut out = Outcome::new(
        format!("{plan}\n\nReply with this session + query \"start\" to run the research, or send an adjustment to refine the plan."),
        2,
    );
    out.session = meta.map(|m| format!("dr|{m}"));
    Ok(out)
}

/// Poll until the report lands; on timeout hand back a `dr|poll|<cid>,<rid>` session to resume.
async fn wait_for_dr(
    base: &str,
    client: &wreq::Client,
    tokens: &Tokens,
    ids: &str,
    max_wait: u64,
    cost: i64,
) -> Result<Outcome> {
    let mut parts = ids.split(',');
    let (Some(cid), Some(rid)) = (
        parts.next().filter(|c| !c.is_empty()),
        parts.next().filter(|r| !r.is_empty()),
    ) else {
        return Err(Error::Config(
            "invalid session: pass the exact token returned by Fetchira".into(),
        ));
    };
    let started = parts.next().and_then(|t| t.parse::<i64>().ok());
    let deadline = Instant::now() + Duration::from_secs(max_wait);
    let payload = serde_json::to_string(&json!([cid, 10, null, 1, [1], [4], null, 1]))?;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let read = rpc(base, client, tokens, "hNvQHb", &payload);
        match tokio::time::timeout(left, read).await {
            Ok(Ok(body)) => {
                if let Some((report, sources)) = dr_report(&body, rid) {
                    return Ok(Outcome::new(with_sources(report, &sources), cost));
                }
                // Timeouts, overload and server faults can pass, so keep polling through those.
                let refused = refused_read(&body).filter(|c| !matches!(c, 4 | 8 | 13 | 14));
                match refused {
                    Some(_) if cost == 0 && tokens.at.is_empty() => return Err(signed_out_err()),
                    Some(code) if cost == 0 => {
                        return Err(Error::Provider {
                            provider: "gemini_web",
                            status: 404,
                            body: format!("deep research run not found ({code}); start a new run"),
                        })
                    }
                    _ => {}
                }
            }
            // A poll reports the failure; a kickoff still owes the caller its poll token.
            Ok(Err(e)) if cost == 0 => return Err(e),
            Ok(Err(_)) => break,
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(
            Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
    if started.is_some_and(|t| chrono::Utc::now().timestamp() - t > DR_MAX_AGE) {
        return Err(Error::Provider {
            provider: "gemini_web",
            status: 0,
            body: "deep research produced no report within an hour; start a new run".into(),
        });
    }
    let mut out = Outcome::new(
        "Deep research still running. Call deep_research again with this session to fetch the \
         report when ready."
            .into(),
        cost,
    );
    out.session = Some(format!("dr|poll|{ids}"));
    Ok(out)
}

/// A refused read has no payload, only a gRPC status: `["wrb.fr","hNvQHb",null,null,null,[7]]`.
fn refused_read(body: &str) -> Option<i64> {
    frames(body)
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .find_map(|outer| {
            let read = outer.as_array()?.iter().find(|it| it[1] == "hNvQHb")?;
            read[5][0].as_i64().filter(|_| read[2].is_null())
        })
}

/// `hNvQHb` turns: report doc at `cand[30][0]`, body `[4]` (empty while running), cites `[5][0]["44"]`.
fn dr_report(body: &str, rid: &str) -> Option<(String, Vec<String>)> {
    frames(body)
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .find_map(|outer| {
            outer.as_array()?.iter().find_map(|it| {
                if it.get(1)?.as_str()? != "hNvQHb" {
                    return None;
                }
                let inner: Value = serde_json::from_str(it.get(2)?.as_str()?).ok()?;
                inner.get(0)?.as_array()?.iter().find_map(|turn| {
                    if turn.get(0)?.get(1)?.as_str()? != rid {
                        return None;
                    }
                    turn.get(3)?.get(0)?.as_array()?.iter().find_map(|cand| {
                        let doc = cand.get(30)?.get(0)?;
                        doc.get(3)?.as_str().filter(|s| !s.is_empty())?;
                        let report = doc.get(4)?.as_str().filter(|s| !s.is_empty())?;
                        let mut cites = std::collections::BTreeMap::new();
                        for group in doc[5][0]["44"].as_array().into_iter().flatten() {
                            for e in group[1].as_array().into_iter().flatten() {
                                if let (Some(n), Some(url)) =
                                    (e[3][1].as_i64(), e[3][0][1].as_str())
                                {
                                    cites.entry(n).or_insert_with(|| url.to_string());
                                }
                            }
                        }
                        Some((report.to_string(), cites.into_values().collect()))
                    })
                })
            })
        })
}

/// Recursively gather human-readable strings (dropping googleusercontent artifacts).
fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            if s.len() > 2 && !s.starts_with("http://googleusercontent.com") {
                out.push(s.clone());
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

/// Map a friendly model name to Gemini's opaque model id (or pass a raw id through).
/// Ids rotate with model launches; unknown names fall back to the account default.
pub(crate) fn model_id(m: Option<&str>) -> Option<String> {
    let m = m?;
    let k: String = m
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let id = match k.as_str() {
        "pro" | "3pro" | "31pro" | "gemini3pro" | "gemini31pro" => "e6fa609c3fa255c0",
        "flash" | "3flash" | "35flash" | "gemini3flash" | "gemini35flash" => "56fdd199312815e2",
        "flashlite" | "31flashlite" | "35flashlite" | "geminiflashlite" => "8c46e95b1a07cecc",
        _ if m.len() >= 12 && m.bytes().all(|b| b.is_ascii_hexdigit()) => {
            return Some(m.to_string())
        }
        _ => return None,
    };
    Some(id.to_string())
}

/// Header id for a per-call model. The catalog also lists "Auto", which needs no header, and Pro's
/// thinking levels, which the header can't carry.
fn pick_model(m: Option<&str>) -> Result<Option<String>> {
    let m = m.unwrap_or_default().trim().to_ascii_lowercase();
    if m.is_empty() || m == "auto" {
        return Ok(None);
    }
    let name = m.trim_end_matches("extended").trim_end_matches("standard");
    model_id(Some(name)).map(Some).ok_or_else(|| {
        Error::Config(format!(
            "unknown gemini_web model '{m}'; use auto, pro, flash, flash-lite or a model id"
        ))
    })
}

/// Live model catalog via the `otAQ7b` (LIST_MODELS) batchexecute RPC. Gemini's web app exposes NO
/// live usage/remaining count (verified by capture: only the reactive 1037 in `usage_limited`), so
/// this is a catalog only — the selectable models + their thinking levels, no per-model limit. Model
/// ids rotate, so fetching keeps the picker honest even as they change.
pub(crate) async fn limits(base: &str, client: &wreq::Client) -> Result<LiveLimits> {
    let (tokens, cached_seq) = bootstrap(base, client).await?;
    let res = rpc(base, client, &tokens, "otAQ7b", "[]").await;
    let raw = match (res, cached_seq) {
        (Err(ref e), Some(stale)) if is_auth_retryable(e) => {
            let fresh = refresh_tokens(base, client, stale).await?;
            rpc(base, client, &fresh, "otAQ7b", "[]").await?
        }
        (res, _) => res?,
    };
    Ok(LiveLimits {
        tier: None,
        features: Vec::new(),
        models: parse_models(&raw),
        ..Default::default()
    })
}

/// Best-effort account email for the signed-in session. `ListAccounts` on accounts.google.com comes
/// back empty (a gemini login captures google.com cookies, not the accounts.google.com set that
/// endpoint needs), and a gmail bootstrap doesn't embed the email in plaintext — so this scans the
/// `/app` HTML and usually finds nothing (a workspace account may still surface a real address).
pub(crate) async fn identity(base: &str, client: &wreq::Client) -> Result<Option<String>> {
    let resp = client.get(format!("{base}/app")).send().await?;
    if is_sorry(&resp) {
        invalidate_tokens(&cache_key(base, client));
        return Ok(None);
    }
    let page = resp.text().await.unwrap_or_default();
    if let Some(tokens) = tokens_from_page(&page) {
        store_tokens(cache_key(base, client), tokens);
    }
    Ok(scan_emails(&page).into_iter().next())
}

/// A plausible personal account email in the bootstrap HTML, skipping Google-internal decoys
/// (`googlers@google.com`) and malformed tokens (`.@.null`).
fn scan_emails(html: &str) -> std::collections::BTreeSet<String> {
    const SKIP: &[&str] = &["google.com", "gstatic.com", "googleusercontent.com"];
    let mut out = std::collections::BTreeSet::new();
    for (i, _) in html.match_indices('@') {
        let start = html[..i]
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || ".+-_".contains(c))
            .len();
        let rest = &html[i + 1..];
        let dend = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || ".-".contains(c)))
            .unwrap_or(rest.len());
        let (local, domain) = (&html[start..i], &rest[..dend]);
        let tld_ok = domain
            .rsplit('.')
            .next()
            .is_some_and(|t| t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic()));
        if local.len() >= 3 && !local.starts_with('.') && tld_ok && !SKIP.contains(&domain) {
            out.insert(format!("{local}@{domain}"));
        }
    }
    out
}

/// One batchexecute RPC. Envelope: `f.req=[[[rpcid, <payload-json-string>, null, "generic"]]]` + `at`.
async fn rpc(
    base: &str,
    client: &wreq::Client,
    tokens: &Tokens,
    rpcid: &str,
    payload: &str,
) -> Result<String> {
    let freq = serde_json::to_string(&json!([[[rpcid, payload, Value::Null, "generic"]]]))?;
    let url = format!(
        "{base}/_/BardChatUi/data/batchexecute\
         ?rpcids={rpcid}&source-path=%2Fapp&bl={}&f.sid={}&hl=en&_reqid={}&rt=c",
        tokens.bl,
        tokens.fsid,
        reqid()
    );
    let resp = client
        .post(url)
        .header(
            "content-type",
            "application/x-www-form-urlencoded;charset=utf-8",
        )
        .header("origin", "https://gemini.google.com")
        .header("referer", "https://gemini.google.com/")
        .header("x-same-domain", "1")
        .body(form_encode(&[("f.req", &freq), ("at", &tokens.at)]))
        .send()
        .await?;
    if let Some(e) = throttled(&resp) {
        return Err(e);
    }
    match resp.status().as_u16() {
        status @ (400 | 401) => {
            invalidate_tokens(&cache_key(base, client));
            Err(Error::Provider {
                provider: "gemini_web",
                status,
                body: format!(
                    "session may be expired; {}",
                    crate::usage::provider_login_hint("gemini_web")
                ),
            })
        }
        200 => Ok(resp.text().await.unwrap_or_default()),
        status => Err(Error::Provider {
            provider: "gemini_web",
            status,
            body: "batchexecute failed".into(),
        }),
    }
}

/// Parse `otAQ7b`: models live at frame `inner[15]`, each `[id, name, desc, ...]`. Pro carries a
/// Standard/Extended thinking axis in the picker; Flash/Flash-Lite are single-level.
fn parse_models(body: &str) -> Vec<ModelInfo> {
    for frame in frames(body) {
        let outer: Value = match serde_json::from_str(&frame) {
            Ok(v) => v,
            Err(_) => continue,
        };
        for item in outer.as_array().into_iter().flatten() {
            let it = match item.as_array() {
                Some(x) => x,
                None => continue,
            };
            if it.first().and_then(|x| x.as_str()) != Some("wrb.fr") {
                continue;
            }
            if it.get(1).and_then(|x| x.as_str()) != Some("otAQ7b") {
                continue;
            }
            let inner: Value = match it
                .get(2)
                .and_then(|x| x.as_str())
                .and_then(|p| serde_json::from_str(p).ok())
            {
                Some(v) => v,
                None => continue,
            };
            let Some(arr) = inner.get(15).and_then(|x| x.as_array()) else {
                continue;
            };
            return arr
                .iter()
                .filter_map(|m| {
                    let id = m.get(0).and_then(|x| x.as_str())?;
                    let name = m.get(1).and_then(|x| x.as_str()).unwrap_or(id);
                    let levels = if name.to_ascii_lowercase().contains("pro") {
                        vec!["standard".to_string(), "extended".to_string()]
                    } else {
                        Vec::new()
                    };
                    Some(ModelInfo {
                        id: id.to_string(),
                        name: name.to_string(),
                        levels,
                        remaining: None,
                        total: None,
                        window_secs: None,
                        reset_after: None,
                        locked: false,
                    })
                })
                .collect();
        }
    }
    Vec::new()
}

/// Gemini's only reliable "out of quota" signal: a fatal error code at `wrb.fr[5][2][0][1][0]`,
/// where 1037 = USAGE_LIMIT_EXCEEDED. The web app exposes no remaining-count, so this reactive
/// hit is all there is — map it to a rate-limit so the account is marked exhausted and the router
/// fails over. Index path mirrors HanaokaYuzu/Gemini-API's detection.
fn usage_limited(it: &Value) -> bool {
    it[5][2][0][1][0] == 1037
}

/// A refused turn carries `BardErrorInfo` `[code, _, message]` at `wrb.fr[5][2][0][1]`.
fn bard_error(body: &str) -> Option<(i64, String)> {
    frames(body)
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .find_map(|outer| {
            outer.as_array()?.iter().find_map(|it| {
                let e = it.get(5)?.get(2)?.get(0)?.get(1)?;
                Some((
                    e.get(0)?.as_i64()?,
                    e.get(2)
                        .and_then(|m| m.as_str())
                        .unwrap_or_default()
                        .to_string(),
                ))
            })
        })
}

// Each payload is one compact-JSON array per physical line (Gemini escapes any newline
// inside strings), so split on lines and skip the `)]}'` prelude + bare length markers.
// Line-based: the documented UTF-16 length prefix desyncs the stream here.
fn frames(s: &str) -> Vec<String> {
    s.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("[["))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_framed_answer_with_multibyte() {
        let resp = json!([null, null, null, null, [[null, ["The answer 😀 inside"]]]]).to_string();
        let outer = json!([["wrb.fr", null, resp]]).to_string();
        let n = outer.encode_utf16().count();
        let body = format!(")]}}'\n{n}\n{outer}");
        let out = parse(&body).unwrap();
        assert!(out.text.contains("The answer"));
        assert!(out.text.contains('😀'));
    }

    fn snapshot(text: &str, mark: Value) -> String {
        let cand = json!(["rc", [text], null, null, null, null, null, null, mark]);
        let turn = json!([null, ["c", "r"], null, null, [cand]]).to_string();
        format!(")]}}'\n{}\n", json!([["wrb.fr", null, turn]]))
    }

    #[test]
    fn finished_answer_beats_a_longer_draft() {
        let body = snapshot("A long draft", json!([1])) + &snapshot("Final", json!([2]));
        assert_eq!(parse(&body).unwrap().text, "Final");
    }

    #[test]
    fn session_keeps_the_reply_id_past_the_closing_frames() {
        let ids = |frames: &[Value]| {
            frames
                .iter()
                .fold(None, |seen, resp| turn_ids(resp, seen))
                .unwrap()
        };
        let reply = json!([null, ["c_1", "r_1"], null, null, [["rc_1", ["hi"]]]]);
        let closing = json!([null, ["c_1", "r_1"]]);
        let next = json!([null, ["c_1", "r_2"]]);
        assert_eq!(ids(&[closing.clone(), reply.clone()]), "c_1,r_1,rc_1");
        assert_eq!(ids(&[reply.clone(), closing]), "c_1,r_1,rc_1");
        assert_eq!(ids(&[reply, next]), "c_1,r_2,");
    }

    #[test]
    fn canned_error_reply_returns_transient_error() {
        let frame = |text: &str| {
            let resp = json!([null, null, null, null, [[null, [text]]]]).to_string();
            format!(")]}}'\n{}", json!([["wrb.fr", null, resp]]))
        };
        assert!(matches!(
            parse(&frame(
                "  I seem to be encountering an error. Can I try something else for you?\n"
            )),
            Err(Error::BadResponse(_))
        ));
        assert!(matches!(
            parse(&frame("I seem to be encountering an error.")),
            Err(Error::BadResponse(_))
        ));
        assert!(matches!(
            parse(&frame(
                "I encountered an error doing what you asked. Could you try again?"
            )),
            Err(Error::BadResponse(_))
        ));
        let ok = parse(&frame(
            "Gemini sometimes says: I seem to be encountering an error.",
        ))
        .unwrap();
        assert!(ok.text.starts_with("Gemini sometimes says:"));
        let long = format!(
            "I seem to be encountering an error{}",
            " is a canned reply.".repeat(8)
        );
        assert!(parse(&frame(&long)).is_ok());
    }

    #[test]
    fn scrape_reads_token() {
        let html = r#"...,"SNlM0e":"abc123","cfb2h":"build_42",..."#;
        assert_eq!(scrape(html, "SNlM0e").as_deref(), Some("abc123"));
        assert_eq!(scrape(html, "cfb2h").as_deref(), Some("build_42"));
    }

    // Build nested arrays so the result indexed by `path` equals `leaf`.
    fn nested_at(path: &[usize], leaf: Value) -> Value {
        let mut v = leaf;
        for &i in path.iter().rev() {
            let mut arr = vec![Value::Null; i + 1];
            arr[i] = v;
            v = Value::Array(arr);
        }
        v
    }

    #[test]
    fn scan_image_finds_url_at_confirmed_path() {
        let url = "https://lh3.googleusercontent.com/gen=s512-rj";
        // one image entry g: g[0][3] = [.., .., alt, url]
        let g = json!([[null, null, null, [null, null, "alt", url]]]);
        // live path: resp[4][0][12][7][0] = [g]  (candidate[12][7][0] = images array)
        let resp = nested_at(&[4, 0, 12, 7, 0], json!([g]));
        let inner = json!([["wrb.fr", null, resp.to_string()]]).to_string();
        let n = inner.encode_utf16().count();
        let body = format!(")]}}'\n{n}\n{inner}");
        assert_eq!(scan_image(&body).unwrap().as_deref(), Some(url));

        // usage-limit frame (1037) -> RateLimit
        let limited = json!([[
            "wrb.fr",
            null,
            null,
            null,
            null,
            [null, null, [[null, [1037]]]]
        ]]);
        let n2 = limited.to_string().encode_utf16().count();
        let body2 = format!(")]}}'\n{n2}\n{}", limited);
        assert!(matches!(scan_image(&body2), Err(Error::QuotaExceeded(_))));
    }

    #[test]
    fn reads_fields_from_a_sparse_tail() {
        let turn = |rich: Value| {
            let resp = nested_at(&[4, 0, 12], rich).to_string();
            format!(")]}}'\n{}", json!([["wrb.fr", null, resp]]))
        };
        let url = "https://lh3.googleusercontent.com/gen=s512-rj";
        let g = json!([[null, null, null, [null, null, "alt", url]]]);
        for rich in [
            json!([{"8": [[g]]}]),
            json!([null, [], {"8": [[g]], "56": []}]),
        ] {
            assert_eq!(scan_image(&turn(rich)).unwrap().as_deref(), Some(url));
        }
        let plan = json!(["Title", [["step one"]], "5 mins"]);
        for rich in [json!([{"56": plan}]), json!([null, [], {"56": plan}])] {
            assert!(parse_plan(&turn(rich)).unwrap().text.contains("step one"));
        }
        assert!(parse_plan(&turn(json!([null, []]))).is_err());
    }

    #[test]
    fn parses_otaq7b_model_catalog() {
        let mut inner = vec![Value::Null; 16];
        inner[15] = json!([
            ["e6fa609c3fa255c0", "Pro", "Advanced maths and code"],
            ["8c46e95b1a07cecc", "3.1 Flash-Lite", "Fastest answers"],
        ]);
        let frame = json!([[
            "wrb.fr",
            "otAQ7b",
            Value::Array(inner).to_string(),
            null,
            null,
            null,
            "generic"
        ]]);
        let body = format!(")]}}'\n\n0\n{}", frame);
        let models = parse_models(&body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "Pro");
        assert_eq!(models[0].levels, vec!["standard", "extended"]);
        assert_eq!(models[0].id, "e6fa609c3fa255c0");
        assert!(models[0].remaining.is_none());
        assert!(models[1].levels.is_empty());
    }

    #[test]
    fn usage_limit_maps_to_quota_exhaustion() {
        // wrb.fr item carrying the fatal code at [5][2][0][1][0] = 1037 (USAGE_LIMIT_EXCEEDED).
        let item = json!([
            "wrb.fr",
            null,
            null,
            null,
            null,
            [null, null, [[null, [1037]]]],
            "generic"
        ]);
        let outer = json!([item]).to_string();
        let n = outer.encode_utf16().count();
        let body = format!(")]}}'\n{n}\n{outer}");
        assert!(matches!(parse(&body), Err(Error::QuotaExceeded(_))));
    }

    #[test]
    fn reads_research_report_from_chat_turns() {
        let cite = |n: i64, url: &str| json!([null, null, null, [["", url, "t"], n]]);
        let doc = |body: &str| {
            json!([
                "im_621f054d7f827a20",
                null,
                "PostgreSQL vs MySQL MVCC Comparison",
                "agency-placeholder-task-id",
                body,
                [{
                    "44": [
                        [[" [cite: 2, 1]"], [cite(2, "https://b.dev"), cite(1, "https://a.dev")]],
                        [[" [cite: 1]"], [cite(1, "https://a.dev")]]
                    ],
                    "70": 5
                }]
            ])
        };
        let body = |d: Value| {
            let mut cand = vec![Value::Null; 31];
            cand[0] = json!("rc_e1f8e8a94b54df41");
            cand[8] = json!([2]);
            cand[30] = json!([d]);
            let inner = json!([[[["c_70da2a6b8be9ae32", "r_2"], null, null, [[cand]]]]]);
            let frame = json!([[
                "wrb.fr",
                "hNvQHb",
                inner.to_string(),
                null,
                null,
                null,
                "generic"
            ]]);
            format!(")]}}'\n\n123\n{frame}\n")
        };
        assert_eq!(dr_report(&body(doc("")), "r_2"), None);
        let done = body(doc("# MVCC\n\nText [cite: 1, 2]"));
        assert_eq!(dr_report(&done, "r_1"), None);
        let (report, sources) = dr_report(&done, "r_2").unwrap();
        assert_eq!(report, "# MVCC\n\nText [cite: 1, 2]");
        assert_eq!(sources, vec!["https://a.dev", "https://b.dev"]);
    }

    #[test]
    fn reads_bard_error_code_and_message() {
        let body = r#")]}'

222
[["wrb.fr",null,null,null,null,[9,null,[["type.googleapis.com/assistant.boq.bard.application.BardErrorInfo",[1040,null,"Review the updated Terms. (1040)"]]]]]]
57
[["di",327],["af.httprm",327,"7801980694376242661",34]]
"#;
        assert_eq!(
            bard_error(body),
            Some((1040, "Review the updated Terms. (1040)".into()))
        );
        assert_eq!(bard_error(")]}'\n[[\"di\",327]]"), None);
        assert!(matches!(
            parse(&body.replace("1040", "1100")),
            Err(Error::Provider { status: 1100, .. })
        ));
    }

    #[tokio::test]
    async fn image_download_follows_relative_redirect() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gen"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/dl/img"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dl/img"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/jpeg")
                    .set_body_bytes(b"jpg".to_vec()),
            )
            .mount(&server)
            .await;
        let g = json!([[
            null,
            null,
            null,
            [null, null, "alt", format!("{}/gen", server.uri())]
        ]]);
        let resp = nested_at(&[4, 0, 12, 7, 0], json!([g]));
        let body = format!(")]}}'\n{}", json!([["wrb.fr", null, resp.to_string()]]));
        let client = wreq::Client::new();
        let img = image_out(&server.uri(), &client, &body)
            .await
            .unwrap()
            .image
            .unwrap();
        assert_eq!(img.mime, "image/jpeg");
        assert_eq!(img.b64, "anBn");

        Mock::given(method("GET"))
            .and(path("/gone"))
            .respond_with(ResponseTemplate::new(404).insert_header("content-type", "image/png"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bare"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        for p in ["gone", "bare"] {
            let g = json!([[
                null,
                null,
                null,
                [null, null, "alt", format!("{}/{p}", server.uri())]
            ]]);
            let resp = nested_at(&[4, 0, 12, 7, 0], json!([g]));
            let body = format!(")]}}'\n{}", json!([["wrb.fr", null, resp.to_string()]]));
            assert!(image_out(&server.uri(), &client, &body).await.is_err());
        }
    }

    fn toks(at: &str) -> Tokens {
        Tokens {
            at: at.into(),
            bl: String::new(),
            fsid: String::new(),
        }
    }

    #[tokio::test]
    async fn research_poll_surfaces_dead_session_and_stale_run() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let dead = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&dead)
            .await;
        let client = wreq::Client::new();
        let poll = wait_for_dr(&dead.uri(), &client, &toks(""), "c_1,r_1", 30, 0).await;
        assert!(matches!(poll, Err(Error::Provider { status: 401, .. })));
        let kickoff = wait_for_dr(&dead.uri(), &client, &toks(""), "c_1,r_1", 30, 1)
            .await
            .unwrap();
        assert_eq!(kickoff.session.as_deref(), Some("dr|poll|c_1,r_1"));

        for code in [302, 403, 404, 503] {
            let down = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(code))
                .mount(&down)
                .await;
            let poll = wait_for_dr(&down.uri(), &client, &toks(""), "c_1,r_1,9", 30, 0).await;
            assert!(matches!(poll, Err(Error::Provider { status, .. }) if status == code));
        }

        let empty = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&empty)
            .await;
        let fresh = format!("c_1,r_1,{}", chrono::Utc::now().timestamp());
        let running = wait_for_dr(&empty.uri(), &client, &toks(""), &fresh, 0, 0).await;
        assert!(running.unwrap().session.is_some());
        let stale = wait_for_dr(&empty.uri(), &client, &toks(""), "c_1,r_1,9", 0, 0).await;
        assert!(matches!(stale, Err(Error::Provider { status: 0, .. })));

        let read = |code: i64, at: &'static str, cost: i64| {
            let client = client.clone();
            async move {
                let refused = MockServer::start().await;
                let item = json!([["wrb.fr", "hNvQHb", null, null, null, [code], "generic"]]);
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_string(format!(")]}}'\n\n105\n{item}")),
                    )
                    .mount(&refused)
                    .await;
                wait_for_dr(&refused.uri(), &client, &toks(at), "c_1,r_1", 1, cost).await
            }
        };
        let (signed_out, missing, overloaded, kickoff) = tokio::join!(
            read(7, "", 0),
            read(7, "at", 0),
            read(14, "at", 0),
            read(7, "at", 1)
        );
        assert!(matches!(
            signed_out,
            Err(Error::Provider { status: 401, .. })
        ));
        assert!(matches!(missing, Err(Error::Provider { status: 404, .. })));
        assert!(overloaded.unwrap().session.is_some());
        assert!(kickoff.unwrap().session.is_some());
    }

    #[tokio::test]
    async fn bootstrap_skips_preflight_when_logged_in_and_recovers_on_miss() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let html = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/preflight"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rotate"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = wreq::Client::new();
        let pre = format!("{}/preflight", server.uri());
        let rot = format!("{}/rotate", server.uri());
        let tok = fetch_bootstrap(&server.uri(), &client, &pre, &rot)
            .await
            .unwrap();
        assert_eq!(tok.at, "at1");
        assert_eq!(tok.bl, "bl1");
        assert_eq!(tok.fsid, "fs1");

        let guest = r#"<script>window.WIZ_global_data={"cfb2h":"bl0"};</script>"#;
        let retry = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(guest))
            .up_to_n_times(1)
            .mount(&retry)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(1)
            .mount(&retry)
            .await;
        Mock::given(method("GET"))
            .and(path("/preflight"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&retry)
            .await;
        Mock::given(method("POST"))
            .and(path("/rotate"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&retry)
            .await;
        let pre = format!("{}/preflight", retry.uri());
        let rot = format!("{}/rotate", retry.uri());
        let tok = fetch_bootstrap(&retry.uri(), &client, &pre, &rot)
            .await
            .unwrap();
        assert_eq!(tok.at, "at1");
    }

    #[tokio::test]
    async fn bootstrap_reports_throttling_and_outages_without_retrying() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        async fn boot(app: ResponseTemplate) -> Result<Tokens> {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/app"))
                .respond_with(app)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/rotate"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;
            let pre = format!("{}/preflight", server.uri());
            let rot = format!("{}/rotate", server.uri());
            fetch_bootstrap(&server.uri(), &wreq::Client::new(), &pre, &rot).await
        }
        let sorry = ResponseTemplate::new(302)
            .insert_header("Location", "https://www.google.com/sorry/index");
        assert!(matches!(boot(sorry).await, Err(Error::RateLimit { .. })));
        let limited = ResponseTemplate::new(429).insert_header("retry-after", "7");
        assert!(matches!(
            boot(limited).await,
            Err(Error::RateLimit { retry_after: Some(t), .. }) if t.as_secs() == 7
        ));
        assert!(matches!(
            boot(ResponseTemplate::new(503)).await,
            Err(Error::Provider { status: 503, .. })
        ));
    }

    #[tokio::test]
    async fn bootstrap_passes_on_a_cut_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock.read(&mut [0; 4096]).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 900\r\n\r\n<html>")
                    .await;
            }
        });
        let res = fetch_bootstrap(&base, &wreq::Client::new(), &base, &base).await;
        assert!(matches!(res, Err(Error::Web(_))));
    }

    fn client_with_cookies(base: &str, cookies: &[&str]) -> wreq::Client {
        let jar = std::sync::Arc::new(wreq::cookie::Jar::default());
        let url = wreq::Url::parse(base).unwrap();
        for c in cookies {
            jar.add_cookie_str(c, &url);
        }
        wreq::Client::builder()
            .cookie_provider(jar)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn bootstrap_cache_reuses_tokens_and_separates_sessions() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let html1 = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        let html2 = r#"<script>window.WIZ_global_data={"SNlM0e":"at2","cfb2h":"bl2","FdrFJe":"fs2","TuX5cc":"en"};</script>"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html1))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html2))
            .expect(4)
            .mount(&server)
            .await;

        let pre = format!("{}/preflight", server.uri());
        let rot = format!("{}/rotate", server.uri());
        let url = wreq::Url::parse(&server.uri()).unwrap();
        let c1 = client_with_cookies(
            &server.uri(),
            &[
                "SID=acct1",
                "__Secure-1PSIDTS=ts1",
                "__Secure-3PSIDTS=ts3a",
                "AEC=old",
            ],
        );
        let (t1, hit1) = bootstrap_with(&server.uri(), &c1, &pre, &rot, BOOTSTRAP_TTL)
            .await
            .unwrap();
        assert!(hit1.is_none());
        assert_eq!(t1.at, "at1");

        c1.set_cookie(&url, wreq::header::HeaderValue::from_static("AEC=rotated"));
        c1.set_cookie(
            &url,
            wreq::header::HeaderValue::from_static("__Secure-1PSIDTS=ts2"),
        );
        c1.set_cookie(
            &url,
            wreq::header::HeaderValue::from_static("__Secure-3PSIDTS=ts3b"),
        );
        let (t1_hit, hit2) = bootstrap_with(&server.uri(), &c1, &pre, &rot, BOOTSTRAP_TTL)
            .await
            .unwrap();
        assert!(hit2.is_some());
        assert_eq!(t1_hit.at, "at1");

        let c2 = client_with_cookies(&server.uri(), &["SID=acct2"]);
        let (t2, hit3) = bootstrap_with(&server.uri(), &c2, &pre, &rot, BOOTSTRAP_TTL)
            .await
            .unwrap();
        assert!(hit3.is_none());
        assert_eq!(t2.at, "at2");

        let guest = client_with_cookies(&server.uri(), &["AEC=guest"]);
        let (_, guest_hit) = bootstrap_with(&server.uri(), &guest, &pre, &rot, BOOTSTRAP_TTL)
            .await
            .unwrap();
        assert!(guest_hit.is_none());
        guest.set_cookie(&url, wreq::header::HeaderValue::from_static("SID=acct3"));
        let (_, signed_in_hit) = bootstrap_with(&server.uri(), &guest, &pre, &rot, BOOTSTRAP_TTL)
            .await
            .unwrap();
        assert!(signed_in_hit.is_none());

        let (t1_refreshed, hit4) = bootstrap_with(&server.uri(), &c1, &pre, &rot, Duration::ZERO)
            .await
            .unwrap();
        assert!(hit4.is_none());
        assert_eq!(t1_refreshed.at, "at2");

        let https = "https://gemini.google.com";
        let secure_a = client_with_cookies(
            https,
            &[
                "__Secure-1PSID=p1; Secure",
                "__Secure-1PSIDTS=old; Secure",
                "__Secure-3PSIDTS=old3; Secure",
            ],
        );
        let secure_b = client_with_cookies(
            https,
            &[
                "__Secure-1PSID=p1; Secure",
                "__Secure-1PSIDTS=new; Secure",
                "__Secure-3PSIDTS=new3; Secure",
            ],
        );
        let secure_relogin = client_with_cookies(
            https,
            &["__Secure-1PSID=p2; Secure", "__Secure-1PSIDTS=new; Secure"],
        );
        assert_eq!(cache_key(https, &secure_a), cache_key(https, &secure_b));
        assert_ne!(
            cache_key(https, &secure_a),
            cache_key(https, &secure_relogin)
        );
        let guest_a = client_with_cookies(https, &["NID=a; Secure"]);
        let guest_b = client_with_cookies(https, &["NID=b; Secure"]);
        assert_ne!(cache_key(https, &guest_a), cache_key(https, &guest_b));
        let accent_a = client_with_cookies(https, &["SID=a", "name=é"]);
        let accent_b = client_with_cookies(https, &["SID=b", "name=é"]);
        assert_ne!(cache_key(https, &accent_a), cache_key(https, &accent_b));
    }

    #[tokio::test]
    async fn call_refreshes_tokens_on_auth_error_and_reports_sorry_redirect() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let html_stale = r#"<script>window.WIZ_global_data={"SNlM0e":"stale","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        let html_fresh = r#"<script>window.WIZ_global_data={"SNlM0e":"fresh","cfb2h":"bl2","FdrFJe":"fs2","TuX5cc":"en"};</script>"#;
        let answer_resp = json!([null, ["c_1", "r_1"], null, null, [["rc_1", ["ok"]]]]).to_string();
        let ok_body = format!(")]}}'\n{}", json!([["wrb.fr", null, answer_resp]]));
        let sg_path = "/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate";

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html_stale))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html_fresh))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(sg_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(&ok_body))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(sg_path))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(sg_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(&ok_body))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(sg_path))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "https://www.google.com/sorry/index"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = client_with_cookies(&server.uri(), &["SID=retry-test"]);
        let input = Input {
            query: Some("ping".into()),
            ..Default::default()
        };
        assert_eq!(
            call(&server.uri(), &client, Capability::Search, &input)
                .await
                .unwrap()
                .text,
            "ok"
        );
        assert_eq!(
            call(&server.uri(), &client, Capability::Search, &input)
                .await
                .unwrap()
                .text,
            "ok"
        );
        let key = cache_key(&server.uri(), &client);
        assert_eq!(cached_tokens(&key, BOOTSTRAP_TTL).unwrap().0.at, "fresh");

        let err = call(&server.uri(), &client, Capability::Search, &input).await;
        assert!(matches!(err, Err(Error::RateLimit { .. })));
    }

    #[tokio::test]
    async fn limits_reuses_cache_and_retries_on_401() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let html = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        let mut inner = vec![Value::Null; 16];
        inner[15] = json!([["56fdd199312815e2", "Flash", "Fast"]]);
        let ok_body = format!(
            ")]}}'\n{}",
            json!([["wrb.fr", "otAQ7b", Value::Array(inner).to_string()]])
        );
        let rpc_path = "/_/BardChatUi/data/batchexecute";

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(rpc_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(&ok_body))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(rpc_path))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(rpc_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(&ok_body))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_with_cookies(&server.uri(), &["SID=limits-test"]);
        assert_eq!(
            limits(&server.uri(), &client).await.unwrap().models.len(),
            1
        );
        assert_eq!(
            limits(&server.uri(), &client).await.unwrap().models.len(),
            1
        );
        assert_eq!(
            limits(&server.uri(), &client).await.unwrap().models.len(),
            1
        );
    }

    #[tokio::test]
    async fn concurrent_cold_bootstraps_fetch_once_per_session() {
        use wiremock::{
            matchers::{header_regex, method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let html1 = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        let html2 = r#"<script>window.WIZ_global_data={"SNlM0e":"at2","cfb2h":"bl2","FdrFJe":"fs2","TuX5cc":"en"};</script>"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .and(header_regex("cookie", "SID=same"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(html1)
                    .set_delay(Duration::from_millis(80)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .and(header_regex("cookie", "SID=other"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(html2)
                    .set_delay(Duration::from_millis(80)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let base = server.uri();
        let pre = format!("{base}/preflight");
        let rot = format!("{base}/rotate");
        let c1 = client_with_cookies(&base, &["SID=same"]);
        let c2 = client_with_cookies(&base, &["SID=other"]);
        let (r1, r2, r3) = tokio::join!(
            bootstrap_with(&base, &c1, &pre, &rot, BOOTSTRAP_TTL),
            bootstrap_with(&base, &c1, &pre, &rot, BOOTSTRAP_TTL),
            bootstrap_with(&base, &c2, &pre, &rot, BOOTSTRAP_TTL),
        );
        let (t1, hit1) = r1.unwrap();
        let (t2, hit2) = r2.unwrap();
        let (t3, hit3) = r3.unwrap();
        assert_eq!(t1.at, "at1");
        assert_eq!(t2.at, "at1");
        assert_eq!(t3.at, "at2");
        assert!(hit1.is_some() ^ hit2.is_some());
        assert!(hit3.is_none());
    }

    #[tokio::test]
    async fn research_launch_is_read_from_the_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let chip = "http://googleusercontent.com/immersive_entry_chip/0";
        for (text, query) in [(chip, "Yes, begin the research"), ("I'm on it", "start")] {
            let mut cand = vec![json!("rc_9"), json!([text])];
            cand.resize(8, Value::Null);
            cand.push(json!([1]));
            let turn = json!([null, ["c_9", "r_9"], null, null, [cand]]).to_string();
            let sent = format!(")]}}'\n{}\n", json!([["wrb.fr", null, turn]]));
            let mut cand = vec![Value::Null; 31];
            cand[30] = json!([["im_1", null, "T", "task", "# Report"]]);
            let read = json!([[[["c_9", "r_9"], null, null, [[cand]]]]]).to_string();
            let report = format!(")]}}'\n{}\n", json!([["wrb.fr", "hNvQHb", read]]));
            let html = r#"<script>window.WIZ_global_data={"SNlM0e":"at","cfb2h":"bl"};</script>"#;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut head = vec![0; 8192];
                    let n = sock.read(&mut head).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..n]).into_owned();
                    let (body, missing) = match head.split_whitespace().nth(1).unwrap_or("") {
                        "/app" => (html, 0),
                        p if p.contains("StreamGenerate") => (sent.as_str(), 500),
                        _ => (report.as_str(), 0),
                    };
                    let len = body.len() + missing;
                    let _ = sock
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {len}\r\n\r\n{body}")
                            .as_bytes(),
                    )
                    .await;
                }
            });
            let client = client_with_cookies(&base, &["SID=launch"]);
            let input = |session: Option<&str>| Input {
                query: Some(query.into()),
                session: session.map(str::to_string),
                ..Default::default()
            };
            let run = input(Some("dr|c_9,r_8,rc_8"));
            let out = call(&base, &client, Capability::DeepResearch, &run)
                .await
                .unwrap();
            assert_eq!(out.text, "# Report");
            let cut = call(&base, &client, Capability::Search, &input(None)).await;
            assert!(matches!(cut, Err(Error::Web(_))));
        }
    }

    #[tokio::test]
    async fn a_rebuilt_client_rotates_again_after_a_good_rotation() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let page = |html: &str| ResponseTemplate::new(200).set_body_string(html);
        let server = MockServer::start().await;
        Mock::given(path("/app"))
            .respond_with(page(r#""cfb2h":"bl""#))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/app"))
            .respond_with(page(r#""SNlM0e":"at","cfb2h":"bl""#))
            .mount(&server)
            .await;
        let base = server.uri();
        let client = client_with_cookies(&base, &["SID=rebuilt"]);
        let tokens = fetch_bootstrap(&base, &client, &base, &base).await.unwrap();
        assert_eq!(tokens.at, "at");
        assert!(rotation_due(cache_key(&base, &client)));
    }

    #[test]
    fn card_replies_give_their_text() {
        let link = "http://googleusercontent.com/card_content/0";
        let frame = |text: &str, card: Value| {
            let mut cand = vec![json!("rc"), json!([text])];
            cand.resize(22, Value::Null);
            cand.push(card);
            let resp = json!([null, null, null, null, [cand]]).to_string();
            format!(")]}}'\n{}", json!([["wrb.fr", null, resp]]))
        };
        let sunny = "Sunny, 21 °C";
        for reply in [
            frame(&format!("{link}\n{sunny}"), Value::Null),
            frame(link, json!([sunny])),
        ] {
            assert_eq!(parse(&reply).unwrap().text, sunny);
        }
        assert!(parse(&frame(link, Value::Null)).is_err());
        let notice = json!(["I encountered an error doing what you asked. Could you try again?"]);
        assert!(parse(&frame(link, notice)).is_err());
    }

    #[tokio::test]
    async fn an_unfinished_refused_start_shows_the_refusal() {
        use wiremock::{matchers::path_regex, Mock, MockServer, ResponseTemplate};
        let refusal = "You've reached your limit for Deep Research today.";
        let mut cand = vec![json!("rc"), json!([refusal])];
        cand.resize(8, Value::Null);
        cand.push(json!([1]));
        let turn = json!([null, ["c", "r"], null, null, [cand]]).to_string();
        let server = MockServer::start().await;
        for (path, body) in [
            ("^/app$", r#""SNlM0e":"at","cfb2h":"bl""#.to_string()),
            (
                "StreamGenerate",
                format!(")]}}'\n{}", json!([["wrb.fr", null, turn]])),
            ),
        ] {
            Mock::given(path_regex(path))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        let base = server.uri();
        let client = client_with_cookies(&base, &["SID=refused-start"]);
        let input = Input {
            query: Some("start".into()),
            session: Some("dr|c,r0,rc0".into()),
            ..Default::default()
        };
        let out = call(&base, &client, Capability::DeepResearch, &input)
            .await
            .unwrap();
        assert!(out.text.starts_with(refusal), "{}", out.text);
        assert!(out.session.unwrap().starts_with("dr|poll|c,r,"));
    }

    #[tokio::test]
    async fn guest_tokens_are_not_cached() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let guest = r#"<script>window.WIZ_global_data={"cfb2h":"bl"};</script>"#;
        Mock::given(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(guest))
            .mount(&server)
            .await;
        let base = server.uri();
        let client = client_with_cookies(&base, &["SID=guest-cache"]);
        for _ in 0..2 {
            let (tokens, hit) = bootstrap_with(&base, &client, &base, &base, BOOTSTRAP_TTL)
                .await
                .unwrap();
            assert!(tokens.at.is_empty() && hit.is_none());
        }
        identity(&base, &client).await.unwrap();
        assert!(cached_tokens(&cache_key(&base, &client), BOOTSTRAP_TTL).is_none());
    }

    #[tokio::test]
    async fn waiting_calls_share_a_failed_or_guest_bootstrap() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let guest = r#"<script>window.WIZ_global_data={"cfb2h":"bl"};</script>"#;
        for (app, fetches, rotations) in [
            (ResponseTemplate::new(503), 2, 0),
            (ResponseTemplate::new(200).set_body_string(guest), 3, 1),
        ] {
            let server = MockServer::start().await;
            Mock::given(path("/app"))
                .respond_with(app.set_delay(Duration::from_millis(50)))
                .expect(fetches)
                .mount(&server)
                .await;
            Mock::given(path("/rotate"))
                .respond_with(ResponseTemplate::new(200))
                .expect(rotations)
                .mount(&server)
                .await;
            let base = server.uri();
            let (other, rotate) = (format!("{base}/other"), format!("{base}/rotate"));
            let client = client_with_cookies(&base, &["SID=flight"]);
            for _ in 0..2 {
                let all = futures_util::future::join_all(
                    (0..6).map(|_| bootstrap_with(&base, &client, &other, &rotate, BOOTSTRAP_TTL)),
                )
                .await;
                assert!(all.iter().all(|r| match r {
                    Ok((tokens, _)) => rotations == 1 && tokens.bl == "bl",
                    Err(e) => matches!(e, Error::Provider { status: 503, .. }),
                }));
            }
        }
    }

    #[tokio::test]
    async fn guest_image_refusal_is_signed_out_in_any_language() {
        use wiremock::{
            matchers::{method, path, query_param},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        let guest = r#"<script>window.WIZ_global_data={"cfb2h":"bl","TuX5cc":"es"};</script>"#;
        Mock::given(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_string(guest))
            .mount(&server)
            .await;
        let turn = json!([
            null,
            ["c", "r"],
            null,
            null,
            [["rc", ["No puedo crear imágenes."]]]
        ]);
        let body = format!(")]}}'\n{}", json!([["wrb.fr", null, turn.to_string()]]));
        Mock::given(method("POST"))
            .and(query_param("hl", "en"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = client_with_cookies(&server.uri(), &["SID=guest-image"]);
        let input = Input {
            query: Some("un gato".into()),
            ..Default::default()
        };
        let res = call(&server.uri(), &client, Capability::Image, &input).await;
        assert!(matches!(res, Err(Error::Provider { status: 401, .. })));
    }

    async fn signed_in(cookie: &str, reply: String) -> (wiremock::MockServer, wreq::Client) {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let html = r#"<script>window.WIZ_global_data={"SNlM0e":"at","cfb2h":"bl"};</script>"#;
        for (verb, body) in [("GET", html.to_string()), ("POST", reply)] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        let client = client_with_cookies(&server.uri(), &[cookie]);
        (server, client)
    }

    #[tokio::test]
    async fn unfinished_answer_is_an_error() {
        for (mark, whole) in [(json!([1]), false), (json!([2]), true), (json!(null), true)] {
            let (server, client) = signed_in("SID=cut", snapshot("Half an ans", mark)).await;
            let input = Input {
                query: Some("q".into()),
                ..Default::default()
            };
            let res = call(&server.uri(), &client, Capability::Search, &input).await;
            assert_eq!(res.is_ok(), whole);
        }
    }

    #[tokio::test]
    async fn research_keeps_its_flags_and_session() {
        let turn = |rich: Value| {
            let mut cand = vec![json!("rc"), json!(["Not now."])];
            cand.resize(12, Value::Null);
            cand.push(rich);
            let turn = json!([null, ["c", "r"], null, null, [cand]]).to_string();
            format!(")]}}'\n{}", json!([["wrb.fr", null, turn]]))
        };
        let plan = json!([{"56": ["Title", [["step one"]], "5 mins"]}]);
        for (session, query, rich) in [
            ("c,r,rc", "compare databases", plan),
            ("dr|c,r,rc", "start", Value::Null),
        ] {
            let (server, client) = signed_in("SID=research", turn(rich)).await;
            let input = Input {
                query: Some(query.into()),
                session: Some(session.into()),
                ..Default::default()
            };
            let out = call(&server.uri(), &client, Capability::DeepResearch, &input)
                .await
                .unwrap();
            assert_eq!(out.session.as_deref(), Some("dr|c,r,rc"));
            let sent = server.received_requests().await.unwrap().pop().unwrap();
            let flag = enc("[[[[[1]]]]]");
            assert!(String::from_utf8_lossy(&sent.body).contains(&flag));
        }
    }

    #[test]
    fn scan_emails_survives_non_ascii_neighbours() {
        let found = scan_emails("“jane.doe@example.com” é@x");
        assert_eq!(Vec::from_iter(found), ["jane.doe@example.com"]);
    }

    #[test]
    fn unknown_per_call_model_is_an_error() {
        for m in [None, Some(""), Some("Auto")] {
            assert_eq!(pick_model(m).unwrap(), None);
        }
        let pro = model_id(Some("pro"));
        assert_eq!(pick_model(Some("Pro")).unwrap(), pro);
        assert_eq!(pick_model(Some("Pro extended")).unwrap(), pro);
        assert_eq!(
            pick_model(Some("56fdd199312815e2")).unwrap().as_deref(),
            Some("56fdd199312815e2")
        );
        let err = pick_model(Some("gpt-5")).unwrap_err().to_string();
        assert!(err.contains("gpt-5") && err.contains("flash-lite"));
    }
}

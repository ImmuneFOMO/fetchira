use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::Connection;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use wreq::cookie::Jar;
use wreq::Url;
use wreq_util::Emulation;

use crate::error::{Error, Result};
use crate::providers::ProviderKind;
use crate::proxy::split_auth;

/// A captured browser cookie. Field names match Chrome DevTools (camelCase) so the same
/// shape round-trips through CDP capture and the stored session JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "slash")]
    pub path: String,
    #[serde(default)]
    pub expires: f64,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub session: bool,
}

fn slash() -> String {
    "/".into()
}

/// A captured web session: cookies plus any extra default headers to send with them.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// localStorage entries, for logins that keep their session there instead of in a cookie.
    #[serde(default)]
    pub storage: BTreeMap<String, String>,
}

/// Parse a stored session, accepting both the new `{cookies, headers}` object and the
/// original bare cookie array.
pub fn parse_session(raw: &str) -> Session {
    serde_json::from_str::<Session>(raw)
        .or_else(|_| {
            serde_json::from_str::<Vec<Cookie>>(raw).map(|cookies| Session {
                cookies,
                ..Default::default()
            })
        })
        .unwrap_or_default()
}

/// Name=value of every `Set-Cookie` in a response. NextAuth re-issues the session token on each
/// authed call; capturing + re-saving it keeps a cookie session from expiring.
pub fn set_cookie_updates(headers: &wreq::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .get_all(wreq::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|c| {
            let (name, val) = c.split(';').next()?.split_once('=')?;
            Some((name.trim().to_string(), val.trim().to_string()))
        })
        .collect()
}

/// Build a Chrome-impersonating client with the captured cookies + headers (and optional
/// sticky proxy) baked in. The long timeout covers deep-research turns that run for minutes.
pub fn build_client(
    cookies: &[Cookie],
    headers: &BTreeMap<String, String>,
    proxy: Option<&str>,
) -> Result<wreq::Client> {
    if crate::config::hosted_worker() {
        if let Some(proxy) = proxy {
            crate::outbound::validate_proxy(proxy)?;
        }
    }
    let jar = Jar::default();
    for c in cookies {
        // Respect cookie-prefix rules or cookie_store silently drops these: `__Secure-`
        // requires Secure; `__Host-` requires Secure + Path=/ + no Domain.
        let host_only = c.name.starts_with("__Host-");
        let mut s = format!("{}={}; Path={}", c.name, c.value, c.path);
        if !host_only {
            s.push_str(&format!("; Domain={}", c.domain));
        }
        if c.secure || host_only || c.name.starts_with("__Secure-") {
            s.push_str("; Secure");
        }
        let site = format!("https://{}/", c.domain.trim_start_matches('.'));
        if let Ok(url) = site.parse::<Url>() {
            jar.add_cookie_str(&s, &url);
        }
    }
    let mut b = crate::outbound::secure_web(wreq::Client::builder())
        .emulation(Emulation::Chrome137)
        .cookie_provider(Arc::new(jar))
        .timeout(Duration::from_secs(300));
    if !headers.is_empty() {
        let mut hmap = wreq::header::HeaderMap::new();
        for (k, v) in headers {
            if let (Ok(name), Ok(val)) = (
                wreq::header::HeaderName::from_bytes(k.as_bytes()),
                wreq::header::HeaderValue::from_str(v),
            ) {
                hmap.insert(name, val);
            }
        }
        b = b.default_headers(hmap);
    }
    if let Some(p) = proxy {
        crate::proxy::validate(p)?;
        let (url, auth) = split_auth(p);
        let mut px = wreq::Proxy::all(&url)?;
        if let Some((u, pw)) = auth {
            px = px.basic_auth(&u, &pw);
        }
        b = b.proxy(px);
    }
    Ok(b.build()?)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BrowserKind {
    Chromium,
    Firefox,
}

impl BrowserKind {
    fn tag(self) -> &'static str {
        match self {
            BrowserKind::Chromium => "chrome",
            BrowserKind::Firefox => "firefox",
        }
    }
}

pub(crate) struct Browser {
    pub kind: BrowserKind,
    pub bin: PathBuf,
}

// Candidates are either absolute paths (checked as-is, macOS) or bare names (resolved on $PATH,
// Linux). Chrome is preferred because its CDP capture is proven; Firefox is the fallback.
const CHROMIUM_BINS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "brave-browser",
    "microsoft-edge",
    "/snap/bin/chromium",
];

const FIREFOX_BINS: &[&str] = &[
    "/Applications/Firefox.app/Contents/MacOS/firefox",
    "firefox",
    "firefox-esr",
    "/snap/bin/firefox",
];

fn find_bin(cands: &[&str]) -> Option<PathBuf> {
    cands.iter().find_map(|c| {
        if c.contains('/') {
            Some(PathBuf::from(c)).filter(|p| p.exists())
        } else {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .map(|d| d.join(c))
                .find(|p| p.is_file())
        }
    })
}

/// The preferred usable browser (Chrome, else Firefox). `FETCHIRA_BROWSER=chrome|firefox` pins one.
pub(crate) fn detect_browser() -> Option<Browser> {
    browser_candidates(None).into_iter().next()
}

pub(crate) fn detect_chromium() -> Option<PathBuf> {
    let mut found = browser_candidates(Some("chrome")).into_iter();
    found.next().map(|browser| browser.bin)
}

// Chrome honours only the last `--disable-features`. DBSC binds Google cookies to the TPM so they
// can't be replayed over HTTP; MacAppCodeSignClone leaks a Chrome.app copy per killed macOS run.
pub(crate) const CHROME_DISABLE_FEATURES: &str =
    "--disable-features=DeviceBoundSessionCredentials,\
     StandardDeviceBoundSessionCredentials,MacAppCodeSignClone";

/// SIGKILL leaves the browser's temp dirs behind, so ask it to quit first.
pub(crate) async fn close(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: `child` is not reaped yet, so the pid still names our browser.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if timeout(Duration::from_secs(3), child.wait()).await.is_ok() {
            return;
        }
    }
    let _ = child.kill().await;
}

#[cfg(test)]
pub(crate) async fn chromium_profile_cookies(profile: &Path) -> Result<Vec<Cookie>> {
    let browser = detect_browser().ok_or_else(|| Error::Config("no Chrome/Chromium".into()))?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(9222);
    let mut child = tokio::process::Command::new(&browser.bin)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-allow-origins=*")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-logging")
        .arg("--log-level=3")
        .arg(CHROME_DISABLE_FEATURES)
        .arg("--headless=new")
        .arg("about:blank")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let out = async {
        let ws_url = wait_for_page(port).await?;
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url.as_str()).await?;
        send_cmd(&mut ws, 1, "Network.getAllCookies", Value::Null).await
    }
    .await;
    close(&mut child).await;
    let res = out?;
    Ok(serde_json::from_value(res["cookies"].clone()).unwrap_or_default())
}

pub(crate) fn require_browser() -> Result<()> {
    if crate::config::hosted_worker() {
        return Ok(());
    }
    if std::env::var("FETCHIRA_REQUIRE_BROWSER").as_deref() == Ok("1") && detect_browser().is_none()
    {
        return Err(Error::Config(
            "hosted browser runtime is incomplete: Chromium is missing from the Fetchira image"
                .into(),
        ));
    }
    Ok(())
}

// (url, cookie-domain, auth-cookie, optional page-eval that must be true for a *real* login —
// Google keeps its auth cookie while signed out, so the cookie alone isn't proof).
type LoginTarget = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
);

fn login_target(kind: ProviderKind) -> Result<LoginTarget> {
    Ok(match kind {
        // Google keeps `__Secure-1PSID` even when signed out (remembered account), so the cookie
        // alone isn't proof — gate on the page's `SNlM0e` token, which is empty until truly signed in
        // (and is exactly what the provider needs).
        ProviderKind::GeminiWeb => (
            "https://gemini.google.com/",
            "google.com",
            "__Secure-1PSID",
            Some(
                "(()=>{try{return!!(window.WIZ_global_data&&WIZ_global_data.SNlM0e&&\
                 WIZ_global_data.SNlM0e.length>0)}catch(e){return false}})()",
            ),
        ),
        ProviderKind::GrokWeb => ("https://grok.com/", "grok.com", "sso", None),
        ProviderKind::ChatgptWeb => (
            // NextAuth splits the large session token into `.0`/`.1` chunks — there is no
            // un-suffixed cookie, so wait for the first chunk as the "logged-in" signal.
            "https://chatgpt.com/",
            "chatgpt.com",
            "__Secure-next-auth.session-token.0",
            None,
        ),
        // Api-key providers whose live $ balance is only readable through the dashboard's cookie
        // session. NextAuth (`__Secure-next-auth.session-token`, present only when signed in — the
        // auth-wait also accepts the `.0` chunk when NextAuth splits it).
        ProviderKind::Parallel => (
            "https://platform.parallel.ai/home",
            "parallel.ai",
            "st", // platform session token (JWT); present only when signed in
            None,
        ),
        ProviderKind::Exa => (
            "https://dashboard.exa.ai/billing",
            "exa.ai",
            "next-auth.session-token", // NextAuth session JWT on .exa.ai; present only when signed in
            None,
        ),
        ProviderKind::Octen => (
            "https://octen.ai/platform",
            "octen.ai",
            "x_apt_session_code_v2", // httpOnly session cookie on .octen.ai, set at sign-in
            None,
        ),
        // Supabase keeps the session in localStorage, so there is no auth cookie to wait for.
        ProviderKind::Keenable => (
            "https://app.keenable.ai/console",
            "keenable.ai",
            "",
            Some(
                "(()=>{try{return!!localStorage.getItem('sb-caqmfcgrdovyjdhfnwzw-auth-token')}\
                 catch(e){return false}})()",
            ),
        ),
        // The token carries no expiry, so prove it against the usage endpoint the balance reads.
        ProviderKind::Langsearch => (
            "https://langsearch.com/login",
            "langsearch.com",
            "",
            Some(
                "(async()=>{try{const t=localStorage.getItem('access_token');if(!t)return false;\
                 const r=await fetch('https://langsearch.com/api/v1/plan/usage',\
                 {headers:{Authorization:'Bearer '+t},signal:AbortSignal.timeout(5000)});\
                 return r.ok}catch(e){return false}})()",
            ),
        ),
        other => return Err(Error::Unsupported(other.as_str())),
    })
}

/// Extra cookie hosts to keep after the primary auth cookie shows up. grok.com `sso` is enough
/// for `/rest/auth/get-user`; subscriptions/rate-limits need the `.x.ai` `sso` too (same JWT is
/// fine once Apple MFA has marked the session).
fn companion_domains(kind: ProviderKind) -> &'static [&'static str] {
    match kind {
        ProviderKind::GrokWeb => &["x.ai", "accounts.x.ai"],
        _ => &[],
    }
}

/// localStorage keys that hold the login when it sets no auth cookie.
fn storage_keys(kind: ProviderKind) -> &'static [&'static str] {
    match kind {
        ProviderKind::Keenable => &[crate::providers::keenable::STORAGE_KEY],
        ProviderKind::Langsearch => &[crate::providers::langsearch::STORAGE_KEY],
        _ => &[],
    }
}

/// Whether the session carries what `kind` logs in with: its localStorage keys, else cookies.
pub fn has_login(kind: ProviderKind, sess: &Session) -> bool {
    match storage_keys(kind) {
        [] => !sess.cookies.is_empty(),
        keys => keys.iter().all(|k| sess.storage.contains_key(*k)),
    }
}

/// One browser profile per account label, so multiple accounts of the same provider can each be
/// logged into a different account (e.g. gemini-1 and gemini-2 as two different Google users).
fn profile_dir(home: &Path, tag: &str, label: &str) -> PathBuf {
    home.join(format!("{tag}-{label}"))
}

/// Older logins kept a profile per account; only a live grok account still reuses one.
pub(crate) fn remove_unused_profiles(home: &Path, accounts: &[crate::config::Account]) {
    for e in std::fs::read_dir(home).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // FETCHIRA_HOME can point at a shared dir, so only touch what a browser made.
        let Some((label, mark)) = name
            .strip_prefix("chrome-")
            .map(|l| (l, "Local State"))
            .or_else(|| name.strip_prefix("firefox-").map(|l| (l, "times.json")))
        else {
            continue;
        };
        if !e.file_type().is_ok_and(|t| t.is_dir())
            || !e.path().join(mark).is_file()
            || accounts
                .iter()
                .any(|a| a.provider == ProviderKind::GrokWeb && a.label == label)
        {
            continue;
        }
        // Another fetchira (e.g. an older `ui`) may be mid-login on it; without `ps` we can't tell.
        let running = crate::instances::command_lines();
        if running.is_empty() || running.iter().any(|cmd| cmd.contains(name)) {
            continue;
        }
        let _ = std::fs::remove_dir_all(e.path());
    }
}

/// Browsers to try for login. An explicit `pick` (the UI's Chrome/Firefox toggle) is the ONLY
/// candidate — no silent fallback to the other browser, which surprised users who chose one on
/// purpose. With no pick, `FETCHIRA_BROWSER=chrome|firefox` pins one, else Chrome then Firefox.
fn browser_candidates(pick: Option<&str>) -> Vec<Browser> {
    if crate::config::hosted_worker() {
        return Vec::new();
    }
    let chromium = || {
        let bin = std::env::var_os("FETCHIRA_CHROMIUM_BIN")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| find_bin(CHROMIUM_BINS));
        bin.map(|bin| Browser {
            kind: BrowserKind::Chromium,
            bin,
        })
    };
    let firefox = || {
        find_bin(FIREFOX_BINS).map(|bin| Browser {
            kind: BrowserKind::Firefox,
            bin,
        })
    };
    let choice = pick
        .map(str::to_string)
        .or_else(|| std::env::var("FETCHIRA_BROWSER").ok());
    match choice.as_deref() {
        Some("firefox" | "ff") => firefox().into_iter().collect(),
        Some("chrome" | "chromium") => chromium().into_iter().collect(),
        _ => [chromium(), firefox()].into_iter().flatten().collect(),
    }
}

/// Launch a real browser on this account's dedicated profile, let the user log in, and capture
/// the resulting cookie session once auth completes. Chrome is driven over CDP; Firefox (which
/// dropped CDP) is read straight from its plaintext `cookies.sqlite`. `browser` (from the UI's
/// Chrome/Firefox picker) pins one and is then the only candidate; with none, Chrome is preferred
/// and Firefox is the fallback.
pub async fn login(
    home: &Path,
    kind: ProviderKind,
    label: &str,
    browser: Option<String>,
    seed: Option<&[Cookie]>,
) -> Result<Session> {
    let mut candidates = browser_candidates(browser.as_deref());
    if candidates.is_empty() {
        return Err(Error::Config(
            "no Chrome/Chromium or Firefox found — install one, or attach a session manually \
             with `fetchira session <label>`"
                .into(),
        ));
    }
    let (url, domain, auth, check) = login_target(kind)?;
    let extra = companion_domains(kind);
    let keys = storage_keys(kind);
    if !keys.is_empty() {
        candidates.retain(|b| matches!(b.kind, BrowserKind::Chromium));
        if candidates.is_empty() {
            return Err(Error::Config(format!(
                "{} login needs Chrome/Chromium: its session lives in localStorage, which \
                 Firefox capture can't read",
                kind.as_str()
            )));
        }
    }
    let mut last_err = None;
    for browser in candidates {
        // Empty profile unless we are seeding cookies (grok MFA re-login). Wiping would drop
        // Chrome's iCloud Keychain passkey permission from the previous attempt. Storage logins
        // always start empty: an old profile would refresh a token fetchira already rotated.
        let profile = profile_dir(home, browser.kind.tag(), label);
        if !keys.is_empty() || seed.map(|c| c.is_empty()).unwrap_or(true) {
            let _ = std::fs::remove_dir_all(&profile);
        }
        // Apple passkey on grok needs wall-clock for Touch ID; other providers stay at 5 min.
        let limit = Duration::from_secs(
            std::env::var("FETCHIRA_LOGIN_TIMEOUT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(if extra.contains(&"x.ai") { 600 } else { 300 }),
        );
        let res = match browser.kind {
            BrowserKind::Chromium => {
                capture_chromium(
                    &browser.bin,
                    &profile,
                    url,
                    domain,
                    extra,
                    auth,
                    check,
                    keys,
                    seed,
                    limit,
                )
                .await
            }
            BrowserKind::Firefox => {
                capture_firefox(&browser.bin, &profile, url, domain, extra, auth, limit).await
            }
        };
        // Only a seeded grok re-login reuses its profile; every other login starts empty anyway.
        if kind != ProviderKind::GrokWeb {
            let _ = std::fs::remove_dir_all(&profile);
        }
        match res {
            Ok(session) => return Ok(session),
            // A timeout means the user simply didn't finish, so don't switch on them.
            Err(Error::Timeout("login")) => return Err(Error::Timeout("login")),
            // A capture error (Chrome's DevTools socket resetting, a dead profile) — try the next
            // browser.
            Err(e) => {
                tracing::warn!(browser = ?browser.kind, error = %e, "browser login failed; trying next");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or(Error::Timeout("login")))
}

#[allow(clippy::too_many_arguments)]
async fn capture_chromium(
    bin: &Path,
    profile: &Path,
    url: &str,
    domain: &str,
    extra: &[&str],
    auth: &str,
    login_check: Option<&str>,
    keys: &[&str],
    seed: Option<&[Cookie]>,
    limit: Duration,
) -> Result<Session> {
    // A free ephemeral port — 9222 collides with any other Chrome already exposing a debug port
    // (the user's main browser, an automation instance), which resets the CDP connection.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(9222);
    let grok_mfa = extra.contains(&"x.ai");
    let seeded = seed.is_some_and(|c| !c.is_empty());
    // `--app` windows do not surface the platform authenticator, so Apple passkey never appears.
    let launch_url = if grok_mfa && seeded {
        "about:blank"
    } else {
        url
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-allow-origins=*")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-logging")
        .arg("--log-level=3")
        .arg(CHROME_DISABLE_FEATURES);
    if grok_mfa {
        cmd.arg("--new-window").arg(launch_url);
    } else {
        cmd.arg(format!("--app={launch_url}"));
    }
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    if grok_mfa && seeded {
        let _ = prime_cookies(port, seed.unwrap_or(&[]), GROK_MFA_URL).await;
        macos_notify(
            "fetchira grok login",
            "Unlock this Mac and complete Touch ID in the Fetchira Chrome window",
        );
    }
    let session = timeout(
        limit,
        capture_login(port, domain, extra, auth, login_check, keys),
    )
    .await;
    close(&mut child).await;
    session.map_err(|_| Error::Timeout("login"))?
}

const GROK_MFA_URL: &str = "https://accounts.x.ai/mfa/verify?redirect=grok-com";

/// Click Verify / Try again so a platform-authenticator request stays pending. The challenge
/// times out in 5 minutes; without a refresh, Touch ID has nothing to attach to after unlock.
const CLICK_GROK_VERIFY: &str = r#"( ()=>{
    const click=()=>{
      const t=(x)=>(x.innerText||'').trim();
      const b=[...document.querySelectorAll('button')].find(x=>t(x)==='Verify'||t(x)==='Try again');
      if(b){b.click();return true}
      return false;
    };
    click();
    setInterval(click, 50000);
    document.addEventListener("visibilitychange", ()=>{ if(document.visibilityState==="visible") click(); });
    return false;
})() "#;

/// grok.com `sso` is not sent to accounts.x.ai by the browser (different site). Copy it onto
/// `.x.ai` so `/mfa/verify` sees the session; capture still waits for a *distinct* post-MFA JWT.
fn seed_cdp_cookies(cookies: &[Cookie]) -> Vec<Value> {
    let mut jar: Vec<Value> = cookies.iter().map(cdp_cookie).collect();
    for c in cookies {
        if (c.name == "sso" || c.name == "sso-rw") && c.domain.contains("grok.com") {
            for domain in [".x.ai", "accounts.x.ai"] {
                let mut x = c.clone();
                x.domain = domain.into();
                jar.push(cdp_cookie(&x));
            }
        }
    }
    jar
}

fn cdp_cookie(c: &Cookie) -> Value {
    let mut v = json!({
        "name": c.name, "value": c.value,
        "path": c.path, "secure": c.secure, "httpOnly": c.http_only,
    });
    if !c.name.starts_with("__Host-") {
        v["domain"] = json!(c.domain);
    } else {
        v["url"] = json!("https://grok.com/");
    }
    if c.expires > 0.0 {
        v["expires"] = json!(c.expires);
    }
    v
}

/// Drop stored grok.com cookies into a fresh profile and open the MFA page so re-login is
/// passkey-only instead of email/password again.
async fn prime_cookies(port: u16, cookies: &[Cookie], url: &str) -> Result<()> {
    let ws_url = wait_for_page(port).await?;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url.as_str()).await?;
    send_cmd(&mut ws, 1, "Network.enable", Value::Null).await?;
    let _ = send_cmd(&mut ws, 2, "Page.enable", Value::Null).await;
    send_cmd(
        &mut ws,
        3,
        "Network.setCookies",
        json!({ "cookies": seed_cdp_cookies(cookies) }),
    )
    .await?;
    let _ = send_cmd(
        &mut ws,
        4,
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": CLICK_GROK_VERIFY }),
    )
    .await;
    send_cmd(&mut ws, 5, "Page.navigate", json!({ "url": url })).await?;
    Ok(())
}

/// Connect to Chrome's page target and capture the signed-in session. Login pages redirect (e.g.
/// chatgpt.com → auth.openai.com → back), which resets the CDP connection bound to the old page
/// target; Chrome itself stays up, so on a connection reset we reconnect to the current page target
/// and keep waiting instead of failing the whole login (and orphaning the window). The caller's
/// timeout bounds the wait.
async fn capture_login(
    port: u16,
    domain: &str,
    extra: &[&str],
    auth: &str,
    login_check: Option<&str>,
    keys: &[&str],
) -> Result<Session> {
    loop {
        let ws_url = wait_for_page(port).await?;
        let Ok((ws, _)) = tokio_tungstenite::connect_async(ws_url.as_str()).await else {
            // The page target we resolved is already gone (mid-redirect); re-resolve.
            sleep(Duration::from_secs(1)).await;
            continue;
        };
        let mut src = Cdp { ws, id: 1, port };
        if login_debug() {
            eprintln!("LOGIN_DEBUG: connected to page target {ws_url}");
        }
        if send_cmd(&mut src.ws, 1, "Network.enable", Value::Null)
            .await
            .is_err()
        {
            if login_debug() {
                eprintln!("LOGIN_DEBUG: Network.enable failed; reconnecting");
            }
            sleep(Duration::from_secs(1)).await;
            continue;
        }
        // The auth cookie alone can be present while signed out (Google), so wait for a real login.
        if let Some(check) = login_check {
            match wait_logged_in(&mut src, check).await {
                Ok(()) => {}
                Err(e) if is_cdp_disconnect(&e) => {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        // Capture first (on the stable signed-in page), then swap the page for our confirmation so
        // the user isn't left staring at the provider UI while the window closes.
        match capture(&mut src, domain, extra, auth).await {
            Ok(mut session) => {
                if !keys.is_empty() {
                    // The post-login redirect can drop the page context mid-read; reconnect.
                    let Ok(storage) = src.storage(keys).await else {
                        sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    session.storage = storage;
                }
                show_done(&mut src).await;
                // Let the success state register before Chrome closes; short enough to still feel
                // immediate, long enough that the user sees the verification completed.
                sleep(Duration::from_millis(450)).await;
                // Capture done → close the window ourselves so the user isn't left with a stray
                // browser (and tempted to close it mid-capture). Browser.close quits cleanly; the
                // caller's kill is the backstop.
                let _ = timeout(
                    Duration::from_secs(3),
                    send_cmd(&mut src.ws, src.id + 1, "Browser.close", Value::Null),
                )
                .await;
                return Ok(session);
            }
            Err(e) if is_cdp_disconnect(&e) => {
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A CDP connection reset (the page target navigated away mid-login) — retryable by reconnecting.
fn is_cdp_disconnect(e: &Error) -> bool {
    match e {
        Error::Ws(_) => true,
        Error::BadResponse(msg) => *msg == "cdp connection closed",
        _ => false,
    }
}

fn login_debug() -> bool {
    std::env::var("FETCHIRA_LOGIN_DEBUG").is_ok()
}

fn macos_notify(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display notification \"{}\" with title \"{}\" sound name \"Glass\"",
            esc(body),
            esc(title)
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (title, body);
}

/// Show login progress over the provider page without replacing it, so late network responses can
/// still finish setting companion cookies while the user gets immediate feedback.
async fn show_verifying(src: &mut Cdp) {
    let js = r#"(()=>{let x=document.getElementById('fetchira-login-state');if(!x){x=document.createElement('div');x.id='fetchira-login-state';x.style='position:fixed;inset:0;z-index:2147483647;display:flex;align-items:center;justify-content:center;background:#090b0f;color:#f2f5e9;font-family:ui-monospace,SFMono-Regular,Menlo,monospace';document.documentElement.appendChild(x)}x.innerHTML='<style>@keyframes fxspin{to{transform:rotate(360deg)}}</style><div style="width:min(420px,calc(100vw - 40px));padding:32px;border:1px solid #29301f;border-radius:12px;background:#0e1117;box-shadow:0 24px 70px #0009"><div style="display:flex;align-items:center;gap:13px"><span style="width:20px;height:20px;border:2px solid #3b432c;border-top-color:#c6f94a;border-radius:50%;animation:fxspin .75s linear infinite"></span><strong style="font-size:16px">Authorization received</strong></div><p style="margin:14px 0 0;color:#92998a;font-size:13px;line-height:1.5">Checking the session and saving cookies&hellip;</p></div>'})()"#;
    src.id += 1;
    let _ = send_cmd(
        &mut src.ws,
        src.id,
        "Runtime.evaluate",
        json!({ "expression": js }),
    )
    .await;
}

/// Turn the progress overlay into a success confirmation (best-effort).
async fn show_done(src: &mut Cdp) {
    let js = r#"(()=>{let x=document.getElementById('fetchira-login-state');if(!x)return;x.innerHTML='<div style="width:min(420px,calc(100vw - 40px));padding:32px;border:1px solid #30451f;border-radius:12px;background:#0e1117;box-shadow:0 24px 70px #0009"><div style="display:flex;align-items:center;gap:13px"><span style="display:grid;place-items:center;width:22px;height:22px;border-radius:50%;background:#c6f94a;color:#10130b;font:700 15px system-ui">&#10003;</span><strong style="font-size:16px">Session verified</strong></div><p style="margin:14px 0 0;color:#92998a;font-size:13px;line-height:1.5">Login saved. This window will close now.</p></div>'})()"#;
    src.id += 1;
    let _ = send_cmd(
        &mut src.ws,
        src.id,
        "Runtime.evaluate",
        json!({ "expression": js }),
    )
    .await;
}

/// Poll the page until `check` (a JS expression) evaluates true — a real signed-in state, since
/// some providers keep an auth cookie while signed out. The caller's outer timeout bounds the wait.
async fn wait_logged_in(src: &mut Cdp, check: &str) -> Result<()> {
    src.id += 1;
    let _ = send_cmd(&mut src.ws, src.id, "Runtime.enable", Value::Null).await;
    loop {
        src.id += 1;
        // Tolerate transient eval errors: the page reloads several times during sign-in and the JS
        // context is briefly gone (that comes back as Ok without a bool). A dead CDP connection
        // (page target navigated away mid-redirect) is handed back so the caller can reconnect.
        match send_cmd(
            &mut src.ws,
            src.id,
            "Runtime.evaluate",
            json!({ "expression": check, "returnByValue": true, "awaitPromise": true }),
        )
        .await
        {
            Ok(res) => {
                if res["result"]["value"].as_bool() == Some(true) {
                    return Ok(());
                }
            }
            Err(e) if is_cdp_disconnect(&e) => return Err(e),
            Err(_) => {}
        }
        sleep(Duration::from_secs(1)).await;
    }
}

async fn capture_firefox(
    bin: &Path,
    profile: &Path,
    url: &str,
    domain: &str,
    extra: &[&str],
    auth: &str,
    limit: Duration,
) -> Result<Session> {
    std::fs::create_dir_all(profile).ok();
    let mut child = tokio::process::Command::new(bin)
        .arg("--no-remote")
        .arg("--new-instance")
        .arg("--profile")
        .arg(profile)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let mut src = MozDb {
        path: profile.join("cookies.sqlite"),
    };
    let session = timeout(limit, capture(&mut src, domain, extra, auth)).await;
    close(&mut child).await;
    session.map_err(|_| Error::Timeout("login"))?
}

/// A backend that returns the cookies currently scoped to `domain`. CDP polls Chrome; the
/// SQLite reader tails Firefox's profile.
trait CookieSource {
    async fn fetch(&mut self, domain: &str) -> Result<Vec<Cookie>>;

    /// Best-effort visual feedback after the auth cookie appears. Only CDP-backed Chrome can
    /// render it; Firefox uses the default no-op while its cookie database is sampled.
    async fn auth_detected(&mut self) {}

    /// After grok.com `sso` lands, send the page to accounts.x.ai MFA so Apple passkey can run.
    async fn prompt_companion(&mut self) {}

    /// Current page URL when the backend can see it (Chrome CDP). `None` for Firefox.
    async fn page_url(&mut self) -> Option<String> {
        None
    }
}

/// Two-phase capture shared by both backends: wait for the provider's auth cookie, then hold the
/// fullest set until it stops growing (companions like Google's `__Secure-1PSIDTS` land a beat
/// after the auth cookie). Caller wraps this in a timeout.
async fn capture<S: CookieSource>(
    src: &mut S,
    domain: &str,
    extra: &[&str],
    auth: &str,
) -> Result<Session> {
    // NextAuth splits large session tokens into `<name>.0`/`.1`, so accept the first chunk too.
    let chunk = format!("{auth}.0");
    let mut best = loop {
        let scoped = src.fetch(domain).await?;
        if login_debug() {
            for c in scoped.iter().filter(|c| c.name.contains("session-token")) {
                eprintln!(
                    "LOGIN_DEBUG: {} | v_len={} | session={} | expires={}",
                    c.name,
                    c.value.len(),
                    c.session,
                    c.expires
                );
            }
            eprintln!(
                "LOGIN_DEBUG: {} scoped cookies; waiting for '{auth}' or '{chunk}'",
                scoped.len()
            );
        }
        if auth.is_empty()
            || scoped
                .iter()
                .any(|c| is_auth(c, auth) || is_auth(c, &chunk))
        {
            break scoped;
        }
        sleep(Duration::from_secs(1)).await;
    };
    tracing::debug!(%domain, %auth, count = best.len(), "auth cookie present; capturing");
    if extra.contains(&"x.ai") {
        // Overlay would cover the MFA page. Wait until `.x.ai` sso exists and the tab is back on
        // grok.com (Apple MFA does not rotate the JWT). Outer login timeout bounds this.
        src.prompt_companion().await;
        let started = Instant::now();
        let mut left_grok = false;
        loop {
            let xai = src.fetch("x.ai").await?;
            let has_xai = xai_has_sso(&xai);
            match src.page_url().await {
                None => {
                    if has_xai {
                        break;
                    }
                }
                Some(url) => {
                    if url.contains("accounts.x.ai") || url.contains("/mfa") {
                        left_grok = true;
                    }
                    let on_grok = url.starts_with("https://grok.com");
                    if has_xai
                        && on_grok
                        && (left_grok || started.elapsed() >= Duration::from_secs(2))
                    {
                        break;
                    }
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    } else {
        src.auth_detected().await;
        // Give companion cookies one final beat to land, then close promptly. Waiting for two
        // consecutive stable polls made a successful login look stuck for 2–3 seconds. Keep the
        // latest snapshot when it is at least as complete, since cookie values may rotate in place.
        sleep(Duration::from_secs(1)).await;
    }
    let scoped = src.fetch(domain).await?;
    if scoped.len() >= best.len() {
        best = scoped;
    }
    for d in extra {
        for c in src.fetch(d).await? {
            if !best
                .iter()
                .any(|b| b.name == c.name && b.domain == c.domain)
            {
                best.push(c);
            }
        }
    }
    if extra.contains(&"x.ai") {
        src.auth_detected().await;
    }
    Ok(Session {
        cookies: best,
        ..Default::default()
    })
}

struct Cdp {
    ws: Ws,
    id: u64,
    port: u16,
}

impl Cdp {
    /// The page's localStorage values for `keys`; a missing one means the login isn't there.
    async fn storage(&mut self, keys: &[&str]) -> Result<BTreeMap<String, String>> {
        self.id += 1;
        let js = format!(
            "Object.fromEntries({}.map(k=>[k,localStorage.getItem(k)]))",
            json!(keys)
        );
        let res = send_cmd(
            &mut self.ws,
            self.id,
            "Runtime.evaluate",
            json!({ "expression": js, "returnByValue": true }),
        )
        .await?;
        let vals: BTreeMap<String, Option<String>> =
            serde_json::from_value(res["result"]["value"].clone())?;
        vals.into_iter()
            .map(|(k, v)| {
                v.map(|v| (k, v))
                    .ok_or(Error::BadResponse("login not found in localStorage"))
            })
            .collect()
    }
}

impl CookieSource for Cdp {
    async fn fetch(&mut self, domain: &str) -> Result<Vec<Cookie>> {
        // Closing Chrome's app window does not always tear down the page websocket immediately.
        // Check the DevTools target first so a cancelled login returns to the dashboard promptly
        // instead of waiting for the five-minute outer login timeout.
        let targets: Option<Vec<Value>> =
            match reqwest::get(format!("http://127.0.0.1:{}/json", self.port)).await {
                Ok(r) => r.json().await.ok(),
                Err(_) => None,
            };
        if !targets
            .as_ref()
            .is_some_and(|ts| ts.iter().any(|t| t["type"] == "page"))
        {
            return Err(Error::Timeout("chrome login window closed"));
        }
        self.id += 1;
        let res = send_cmd(&mut self.ws, self.id, "Network.getAllCookies", Value::Null).await?;
        let all: Vec<Cookie> = serde_json::from_value(res["cookies"].clone()).unwrap_or_default();
        Ok(all
            .into_iter()
            .filter(|c| dom_match(&c.domain, domain))
            .collect())
    }

    async fn auth_detected(&mut self) {
        show_verifying(self).await;
    }

    async fn prompt_companion(&mut self) {
        self.id += 1;
        let _ = send_cmd(&mut self.ws, self.id, "Page.enable", Value::Null).await;
        self.id += 1;
        let _ = send_cmd(
            &mut self.ws,
            self.id,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": CLICK_GROK_VERIFY }),
        )
        .await;
        self.id += 1;
        let _ = send_cmd(
            &mut self.ws,
            self.id,
            "Page.navigate",
            json!({ "url": GROK_MFA_URL }),
        )
        .await;
    }

    async fn page_url(&mut self) -> Option<String> {
        self.id += 1;
        let res = send_cmd(
            &mut self.ws,
            self.id,
            "Runtime.evaluate",
            json!({ "expression": "location.href", "returnByValue": true }),
        )
        .await
        .ok()?;
        res.pointer("/result/value")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

struct MozDb {
    path: PathBuf,
}

/// Firefox stores cookie values in plaintext (unlike Chrome), so we read `cookies.sqlite`
/// directly — but it's a live WAL-mode DB Firefox holds locked: a read-only/read-write open of the
/// original fails ("database is locked") and a WAL-blind read sees an empty table, since the fresh
/// cookies live in the `-wal` sidecar. So snapshot the db + its WAL sidecars into a scratch dir and
/// open the copy — opening checkpoints the WAL, making the rows visible. Any error just means "no
/// cookies yet", so the caller keeps polling.
impl CookieSource for MozDb {
    async fn fetch(&mut self, domain: &str) -> Result<Vec<Cookie>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let Some(dir) = self.path.parent().map(|p| p.join(".fetchira-read")) else {
            return Ok(Vec::new());
        };
        let _ = std::fs::remove_dir_all(&dir);
        let snap = dir.join("cookies.sqlite");
        if std::fs::create_dir_all(&dir).is_err() || std::fs::copy(&self.path, &snap).is_err() {
            return Ok(Vec::new());
        }
        for suffix in ["-wal", "-shm"] {
            let side = wal_sibling(&self.path, suffix);
            if side.exists() {
                let _ = std::fs::copy(&side, wal_sibling(&snap, suffix));
            }
        }
        let opts = SqliteConnectOptions::new()
            .filename(&snap)
            .busy_timeout(Duration::from_secs(2));
        let rows = match sqlx::SqliteConnection::connect_with(&opts).await {
            Ok(mut conn) => {
                let rows = sqlx::query_as::<_, MozCookie>(
                    "SELECT COALESCE(name,'') AS name, COALESCE(value,'') AS value, \
                     COALESCE(host,'') AS host, COALESCE(path,'/') AS path, \
                     COALESCE(expiry,0) AS expiry, COALESCE(isSecure,0) AS is_secure, \
                     COALESCE(isHttpOnly,0) AS is_http_only FROM moz_cookies",
                )
                .fetch_all(&mut conn)
                .await
                .unwrap_or_default();
                conn.close().await.ok();
                rows
            }
            Err(_) => Vec::new(),
        };
        let _ = std::fs::remove_dir_all(&dir);
        let total = rows.len();
        let scoped: Vec<Cookie> = rows
            .into_iter()
            .map(Cookie::from)
            .filter(|c| dom_match(&c.domain, domain))
            .collect();
        tracing::debug!(
            total,
            scoped = scoped.len(),
            "firefox cookies.sqlite snapshot read"
        );
        Ok(scoped)
    }
}

/// Sibling path with `suffix` appended to the file name (`cookies.sqlite` + `-wal`), matching
/// SQLite's WAL/shm naming so a snapshot's sidecars line up with its db.
fn wal_sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

#[derive(sqlx::FromRow)]
struct MozCookie {
    name: String,
    value: String,
    host: String,
    path: String,
    expiry: i64,
    is_secure: i64,
    is_http_only: i64,
}

impl From<MozCookie> for Cookie {
    fn from(m: MozCookie) -> Self {
        Cookie {
            name: m.name,
            value: m.value,
            domain: m.host,
            path: m.path,
            expires: m.expiry as f64,
            http_only: m.is_http_only != 0,
            secure: m.is_secure != 0,
            session: m.expiry == 0,
        }
    }
}

fn is_auth(c: &Cookie, auth: &str) -> bool {
    c.name == auth && !c.value.is_empty() && (c.session || c.expires <= 0.0 || c.expires > now())
}

fn xai_has_sso(xai: &[Cookie]) -> bool {
    xai.iter().any(|c| is_auth(c, "sso"))
}

/// Poll the DevTools HTTP endpoint for a page target and return its WebSocket URL.
async fn wait_for_page(port: u16) -> Result<String> {
    let http = reqwest::Client::new();
    // A closed login window should release the dashboard request promptly; waiting 10s leaves the
    // row stuck on "finish in browser…" and looks like a hang.
    for _ in 0..20 {
        if let Ok(resp) = http
            .get(format!("http://127.0.0.1:{port}/json"))
            .send()
            .await
        {
            if let Ok(targets) = resp.json::<Vec<Value>>().await {
                if let Some(ws) = targets.iter().find_map(|t| {
                    (t["type"] == "page")
                        .then(|| t["webSocketDebuggerUrl"].as_str())
                        .flatten()
                }) {
                    return Ok(ws.to_string());
                }
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err(Error::Timeout("chrome devtools"))
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Send one CDP command and read frames until the matching id; events (no id) are skipped.
async fn send_cmd(ws: &mut Ws, id: u64, method: &str, params: Value) -> Result<Value> {
    let mut req = json!({ "id": id, "method": method });
    if !params.is_null() {
        req["params"] = params;
    }
    ws.send(Message::Text(req.to_string().into())).await?;
    while let Some(frame) = ws.next().await {
        if let Message::Text(txt) = frame? {
            let msg: Value = serde_json::from_str(txt.as_str())?;
            if msg["id"].as_u64() == Some(id) {
                return Ok(msg["result"].clone());
            }
        }
    }
    Err(Error::BadResponse("cdp connection closed"))
}

fn dom_match(cookie_domain: &str, want: &str) -> bool {
    let c = cookie_domain.trim_start_matches('.');
    c == want || c.ends_with(&format!(".{want}"))
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_login_keeps_xai_sso_hosts() {
        assert_eq!(
            companion_domains(ProviderKind::GrokWeb),
            &["x.ai", "accounts.x.ai"]
        );
        assert!(companion_domains(ProviderKind::ChatgptWeb).is_empty());
    }

    #[test]
    fn session_round_trips_local_storage() {
        let sess =
            parse_session(r#"{"cookies":[],"headers":{},"storage":{"k":"{\"expires_at\":1}"}}"#);
        assert_eq!(sess.storage["k"], r#"{"expires_at":1}"#);
        let raw = serde_json::to_string(&sess).unwrap();
        assert_eq!(parse_session(&raw).storage, sess.storage);
        assert!(parse_session("[]").storage.is_empty());
        assert_eq!(parse_session(r#"{"storage":{"k":"v"}}"#).storage["k"], "v");
    }

    #[test]
    fn storage_logins_check_the_key_they_capture() {
        use crate::providers::{keenable, langsearch};
        let guard = |kind, key: &str| {
            let (_, _, auth, check) = login_target(kind).unwrap();
            assert!(auth.is_empty());
            assert!(check.unwrap_or_default().contains(key));
            assert_eq!(storage_keys(kind), &[key]);
        };
        guard(ProviderKind::Keenable, keenable::STORAGE_KEY);
        guard(ProviderKind::Langsearch, langsearch::STORAGE_KEY);
    }

    #[test]
    fn grok_mfa_script_retries_try_again() {
        assert!(CLICK_GROK_VERIFY.contains("Try again"));
        assert!(CLICK_GROK_VERIFY.contains("setInterval"));
        assert!(CLICK_GROK_VERIFY.contains("visibilitychange"));
    }

    fn ck(name: &str, value: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
            expires: 9_999_999_999.0,
            http_only: true,
            secure: true,
            session: false,
        }
    }

    #[test]
    fn seed_copies_grok_sso_onto_xai_for_mfa() {
        let jar = seed_cdp_cookies(&[
            ck("sso", "grok-jwt", ".grok.com"),
            ck("sso-rw", "grok-jwt", ".grok.com"),
        ]);
        let hosts: Vec<_> = jar
            .iter()
            .filter(|c| c["name"] == "sso")
            .map(|c| c["domain"].as_str().unwrap_or(""))
            .collect();
        assert!(hosts.contains(&".grok.com"));
        assert!(hosts.contains(&".x.ai"));
        assert!(hosts.contains(&"accounts.x.ai"));
    }

    #[test]
    fn xai_sso_ready_when_present() {
        let grok = "grok-jwt";
        assert!(xai_has_sso(&[ck("sso", grok, ".x.ai")]));
        assert!(xai_has_sso(&[ck("sso", "xai-jwt", ".x.ai")]));
        assert!(!xai_has_sso(&[]));
        assert!(!xai_has_sso(&[ck("sso-rw", grok, ".x.ai")]));
    }

    struct Script {
        grok: Vec<Cookie>,
        xai: Vec<Cookie>,
    }

    impl CookieSource for Script {
        async fn fetch(&mut self, domain: &str) -> Result<Vec<Cookie>> {
            if domain == "grok.com" {
                Ok(self.grok.clone())
            } else if domain == "x.ai" {
                Ok(self.xai.clone())
            } else {
                Ok(Vec::new())
            }
        }
    }

    #[tokio::test]
    async fn grok_capture_keeps_distinct_xai_sso() {
        let mut src = Script {
            grok: vec![ck("sso", "grok-jwt", ".grok.com")],
            xai: vec![ck("sso", "xai-jwt", ".x.ai")],
        };
        let sess = capture(&mut src, "grok.com", &["x.ai"], "sso")
            .await
            .unwrap();
        assert!(sess
            .cookies
            .iter()
            .any(|c| c.domain == ".x.ai" && c.value == "xai-jwt"));
    }

    #[tokio::test]
    async fn grok_capture_accepts_mirrored_xai_sso() {
        let tok = "same-jwt";
        let mut src = Script {
            grok: vec![ck("sso", tok, ".grok.com")],
            xai: vec![ck("sso", tok, ".x.ai")],
        };
        let sess = timeout(
            Duration::from_secs(2),
            capture(&mut src, "grok.com", &["x.ai"], "sso"),
        )
        .await
        .expect("mirrored x.ai sso must finish login")
        .unwrap();
        assert!(sess
            .cookies
            .iter()
            .any(|c| c.domain == ".x.ai" && c.value == tok));
    }

    #[tokio::test]
    async fn capture_without_an_auth_cookie_returns_the_scoped_cookies() {
        let mut src = Script {
            grok: vec![ck("JSESSIONID", "x", "grok.com")],
            xai: Vec::new(),
        };
        let sess = timeout(
            Duration::from_secs(3),
            capture(&mut src, "grok.com", &[], ""),
        )
        .await
        .expect("no auth cookie to wait for")
        .unwrap();
        assert_eq!(sess.cookies.len(), 1);
        assert_eq!(sess.cookies[0].name, "JSESSIONID");
    }

    #[test]
    fn upgrade_removes_unused_profiles() {
        let id = std::process::id();
        let home = std::env::temp_dir().join(format!("fetchira-profiles-{id}"));
        let name = |d: &str| format!("{d}-t{id}");
        for d in [
            "chrome-grok",
            "firefox-grok",
            "chrome-grok-old",
            "chrome-gemini",
            "firefox-chatgpt",
            "chrome-mid-login",
        ] {
            let mark = if d.starts_with("chrome") {
                "Local State"
            } else {
                "times.json"
            };
            std::fs::create_dir_all(home.join(name(d))).unwrap();
            std::fs::write(home.join(name(d)).join(mark), "").unwrap();
        }
        std::fs::create_dir_all(home.join(name("chrome-remote-desktop"))).unwrap();
        std::fs::create_dir_all(home.join("run")).unwrap();
        let mut browser = std::process::Command::new("sh")
            .args(["-c", "read x", &name("chrome-mid-login")])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let acct = |provider, label: &str| crate::config::Account {
            provider,
            label: label.into(),
            api_key: None,
            proxy: None,
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: None,
        };
        remove_unused_profiles(
            &home,
            &[
                acct(ProviderKind::GrokWeb, &format!("grok-t{id}")),
                acct(ProviderKind::GeminiWeb, &format!("gemini-t{id}")),
            ],
        );
        let mut left: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        browser.kill().unwrap();
        browser.wait().unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(
            left,
            [
                name("chrome-grok"),
                name("chrome-mid-login"),
                name("chrome-remote-desktop"),
                name("firefox-grok"),
                "run".into()
            ]
        );
    }

    #[test]
    fn find_bin_resolves_paths_and_path_names() {
        // Bare names resolve on $PATH ("sh" exists on any unix runner); the first hit wins.
        assert!(find_bin(&["fetchira-no-such-browser-xyz", "sh"]).is_some());
        // Absolute candidates are checked as-is; missing ones are skipped.
        assert!(find_bin(&["/no/such/path", "/bin/sh"]).is_some());
        assert!(find_bin(&["/no/such/path"]).is_none());
    }

    #[test]
    fn classifies_only_dead_cdp_connections_as_retryable() {
        assert!(is_cdp_disconnect(&Error::Ws(Box::new(
            tokio_tungstenite::tungstenite::Error::ConnectionClosed,
        ))));
        assert!(is_cdp_disconnect(&Error::BadResponse(
            "cdp connection closed"
        )));
        assert!(!is_cdp_disconnect(&Error::BadResponse("chatgpt_web")));
        assert!(!is_cdp_disconnect(&Error::Timeout("chrome devtools")));
    }

    #[tokio::test]
    async fn firefox_reads_scoped_cookies() {
        let dir = std::env::temp_dir().join(format!("fetchira-moz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cookies.sqlite");

        let opts = SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true);
        let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
        sqlx::query(
            "CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, name TEXT, value TEXT, host TEXT, \
             path TEXT, expiry INTEGER, isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO moz_cookies (name,value,host,path,expiry,isSecure,isHttpOnly,sameSite) \
             VALUES ('sso','tok','.grok.com','/',9999999999,1,1,0), \
                    ('junk','x','example.com','/',0,0,0,0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();

        let cookies = MozDb { path: db }.fetch("grok.com").await.unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(cookies.len(), 1);
        let c = &cookies[0];
        assert_eq!(
            (c.name.as_str(), c.value.as_str(), c.domain.as_str()),
            ("sso", "tok", ".grok.com")
        );
        assert!(c.secure && c.http_only);
        assert!(is_auth(c, "sso"));
    }
}

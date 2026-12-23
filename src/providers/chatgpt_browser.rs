use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use tokio::time::{sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use super::{chatgpt_web, Capability, Input, OutImage, Outcome};
use crate::error::{Error, Result};
use crate::proxy::{Relay, SocksLogin};
use crate::web::{detect_chromium, Cookie, CHROME_DISABLE_FEATURES};

// chatgpt.com generation is gated by an anti-bot defense pure HTTP can't pass (the real browser works,
// a byte-identical replay 403s "unusual activity"). So we drive a real Chrome over CDP: inject the
// captured session cookies, type the prompt into the composer (the page's own send is what passes the
// gate), then read the answer back via an in-page GET (reads are not gated) and reuse chatgpt_web's
// conversation parsers. Deep research / web search are enabled by clicking the composer's tools menu.
//
// Headless vs headful is a launch flag, not a driver split: locally we run `--headless=new`;
// the hosted container sets FETCHIRA_BROWSER_HEADFUL=1 and provides an X display (Xvfb) so the
// browser matches the local, proven environment — headless new-mode renders differently enough
// that image-heavy ChatGPT pages wedged its renderer on the hosted server.

/// One page's CDP socket and what its events told us.
struct Ws {
    sock: WebSocketStream<MaybeTlsStream<TcpStream>>,
    images: Vec<CdpImageResponse>,
    models: Option<Value>,
    /// What to change in the next send, and whether that send has left the page.
    turn: Option<Turn>,
    sent: Option<bool>,
    proxy_login: Option<Value>,
}

/// The page keeps the account's own model and tools; only the request carries these.
#[derive(Default)]
struct Turn {
    model: Option<(String, Option<String>)>,
    search: bool,
}

impl Ws {
    async fn connect(url: &str) -> Result<Self> {
        let (sock, _) = connect_async(url).await?;
        Ok(Self {
            sock,
            images: Vec::new(),
            models: None,
            turn: None,
            sent: None,
            proxy_login: None,
        })
    }
}

const CHAT_WAIT: u64 = 120;
// Image generation runs longer than a chat turn (often 30-60s).
// Kickoff holds the request briefly so fast generations return inline; slower renders hand back
// an `img|poll|` session instead of failing the call, and the follow-up resumes the wait.
const IMAGE_KICKOFF_WAIT: u64 = 90;
const DRIVE_WAIT: Duration = Duration::from_secs(240);
// Fits inside router::bounded_browser (30s) so limits() exits cleanly before cancellation.
const LIMITS_WAIT: Duration = Duration::from_secs(24);
const CDP_COMMAND_WAIT: Duration = Duration::from_secs(20);
const PARK_CDP_WAIT: Duration = Duration::from_secs(2);
const WARM_IDLE: Duration = Duration::from_secs(180);
const EXTRA_TAB_IDLE: Duration = Duration::from_secs(30);
const TRIM_AFTER: Duration = Duration::from_secs(2);
// Past this another provider answers sooner than a free tab turns up.
const BUSY_WAIT: Duration = Duration::from_secs(60);
pub(crate) const BUSY: &str = "chatgpt_web: every browser tab is busy";
// A normal-Chrome UA: the default `--headless` UA contains "HeadlessChrome", an instant Cloudflare tell.
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";
// Chrome honours only the last `--disable-features`, so append to CHROME_DISABLE_FEATURES.
// Drops background browser services, preloaded TopChrome omnibox WebUIs, and the idle spare
// renderer without touching site isolation (deep research drives a cross-origin OOPIF) or JS fingerprints.
const CHATGPT_EXTRA_DISABLE_FEATURES: &str =
    ",Translate,MediaRouter,OptimizationHints,BackForwardCache,\
     PreloadTopChromeWebUI,WebUIOmniboxPopup,WebUIOmniboxFullPopup,WebUIOmniboxAimPopup,\
     SpareRendererForSitePerProcess";

fn headless_arg() -> Option<&'static str> {
    (std::env::var("FETCHIRA_BROWSER_HEADFUL").as_deref() != Ok("1")).then_some("--headless=new")
}

fn in_container() -> bool {
    std::env::var("FETCHIRA_CONTAINER").as_deref() == Ok("1") || Path::new("/.dockerenv").exists()
}

fn normalize_conversation_cid(raw: &str) -> Result<String> {
    let cid = raw.strip_prefix("WEB:").unwrap_or(raw);
    let bytes = cid.as_bytes();
    if bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        Ok(cid.to_ascii_lowercase())
    } else {
        Err(Error::Provider {
            provider: "chatgpt_web",
            status: 400,
            body: "invalid conversation session".into(),
        })
    }
}

/// The `img|poll|<cid>|<query>` session token carries the exact submitted prompt so the poll can
/// match the right user turn in a conversation that already holds image generations. Queries are
/// free text, so everything outside a safe set is percent-escaped; a bare `|` would split the
/// token early.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // `from_str_radix` would take a sign.
        if bytes[i] == b'%' && i + 2 < bytes.len() && bytes[i + 1] != b'+' {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `img|poll|<cid>|<query>|<after>` — `cid` is empty when ChatGPT accepted the prompt but the
/// conversation list has not listed it yet. The follow-up then scans recent threads
/// for that exact query submitted since `after` instead of opening `/c/`.
fn parse_img_poll(session: Option<&str>) -> Result<Option<(String, String, f64)>> {
    let Some(rest) = session.and_then(|s| s.strip_prefix("img|poll|")) else {
        return Ok(None);
    };
    let (raw_cid, raw_query) = rest.split_once('|').unwrap_or((rest, ""));
    let cid = if raw_cid.is_empty() {
        String::new()
    } else {
        normalize_conversation_cid(raw_cid)?
    };
    let (raw_query, after) = raw_query.split_once('|').unwrap_or((raw_query, ""));
    let after = after.parse().unwrap_or(0.0);
    Ok(Some((cid, percent_decode(raw_query), after)))
}

/// Names a profile after its owner. The second half tells runs apart when a container reuses pids.
static PROFILE_PREFIX: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{PROFILE_NAME}{}-{:08x}",
        std::process::id(),
        rand::random::<u32>()
    )
});
const PROFILE_NAME: &str = "fetchira-chatgpt-p";

fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only asks whether the process exists.
        let gone = unsafe { libc::kill(pid as libc::pid_t, 0) } != 0;
        !gone || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        std::process::Command::new("tasklist")
            .args(["/NH", "/FI", &format!("PID eq {pid}")])
            .output()
            .map_or(true, |out| {
                String::from_utf8_lossy(&out.stdout).contains(&format!(" {pid} "))
            })
    }
}

/// A killed process leaves its browser running on a profile that holds the session cookies.
fn reap_orphans(dir: &Path) {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let (orphans, old): (Vec<_>, Vec<_>) = entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let owner = name
                .strip_prefix(PROFILE_NAME)
                .and_then(|rest| rest.split('-').next()?.parse::<u32>().ok());
            let orphan = match owner {
                Some(pid) => {
                    !name.starts_with(PROFILE_PREFIX.as_str())
                        && (pid == std::process::id() || !process_alive(pid))
                }
                // Older versions named no owner.
                None => {
                    name.starts_with("fetchira-cgpt-")
                        && entry.metadata().ok()?.modified().ok()?.elapsed().ok()?
                            > Duration::from_secs(3600)
                }
            };
            orphan.then_some((entry.path(), owner.is_some()))
        })
        .partition(|(_, owned)| *owned);
    if orphans.is_empty() && old.is_empty() {
        return;
    }
    let ps = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    let users = |profile: &Path| -> Option<Vec<i32>> {
        let arg = format!("--user-data-dir={}", profile.display());
        let lines = ps.as_deref()?.lines().filter(|line| line.contains(&arg));
        Some(
            lines
                .filter_map(|line| line.split_whitespace().next()?.parse().ok())
                .collect(),
        )
    };
    for (profile, _) in &orphans {
        #[cfg(unix)]
        for pid in users(profile).unwrap_or_default() {
            // SAFETY: the command line names a profile whose owner is gone.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        // A browser killed just now can still be writing.
        if std::fs::remove_dir_all(profile).is_err() {
            std::thread::sleep(Duration::from_millis(300));
            let _ = std::fs::remove_dir_all(profile);
        }
    }
    for (profile, _) in &old {
        if users(profile).is_some_and(|pids| pids.is_empty()) {
            let _ = std::fs::remove_dir_all(profile);
        }
    }
}

/// Calls that may run at once, each in its own tab. A small hosted server resets CDP under two.
fn tab_limit() -> usize {
    if headless_arg().is_none() || in_container() {
        1
    } else {
        3
    }
}

static TABS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(tab_limit()));
// Held until the browser is reaped, so a hosted launch never overlaps the previous one's shutdown.
static CHROMES: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(tab_limit())));
// Parallel cold calls wait here for the first one's browser instead of starting their own.
static LAUNCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static WARM_ENABLED: AtomicBool = AtomicBool::new(false);
static BROWSERS: Mutex<Vec<Weak<Browser>>> = Mutex::new(Vec::new());
static PARKED: Mutex<Vec<Tab>> = Mutex::new(Vec::new());

pub struct WarmBrowserGuard;

pub fn enable_warm_reuse() -> WarmBrowserGuard {
    WARM_ENABLED.store(true, Ordering::SeqCst);
    WarmBrowserGuard
}

impl Drop for WarmBrowserGuard {
    fn drop(&mut self) {
        WARM_ENABLED.store(false, Ordering::SeqCst);
        drop(take_parked(|_| true));
    }
}

/// Close every browser, also one that is in the middle of a call.
pub async fn close_warm() {
    WARM_ENABLED.store(false, Ordering::SeqCst);
    let open: Vec<_> = std::mem::take(&mut *lock(&BROWSERS))
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for browser in &open {
        browser.close();
    }
    drop(take_parked(|_| true));
    let _ = timeout(
        Duration::from_secs(6),
        CHROMES.acquire_many(tab_limit() as u32),
    )
    .await;
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn warm_enabled() -> bool {
    WARM_ENABLED.load(Ordering::SeqCst)
}

fn warm_idle() -> Duration {
    std::env::var("FETCHIRA_CHATGPT_WARM_IDLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(WARM_IDLE)
}

/// Whether a new browser could do better. Shutdown closes busy browsers and must not start one.
fn should_retry_fresh(prompt_sent: bool, err: &Error) -> bool {
    !prompt_sent
        && warm_enabled()
        && !matches!(
            err,
            Error::RateLimit { .. }
                | Error::Provider {
                    status: 400 | 404 | 503,
                    ..
                }
        )
}

fn hash_account(cookies: &[Cookie], proxy: Option<&str>) -> [u8; 32] {
    let mut parts: Vec<(&str, &str, &str, &str)> = cookies
        .iter()
        .map(|c| {
            (
                c.domain.as_str(),
                c.path.as_str(),
                c.name.as_str(),
                c.value.as_str(),
            )
        })
        .collect();
    parts.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(proxy.unwrap_or_default().as_bytes());
    hasher.update([0]);
    for (domain, path, name, value) in parts {
        hasher.update(domain.as_bytes());
        hasher.update([0]);
        hasher.update(path.as_bytes());
        hasher.update([0]);
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    hasher.finalize().into()
}

/// The process and its profile. Dropping it blocks until both are gone.
struct Proc {
    child: tokio::process::Child,
    profile: PathBuf,
    _relay: Option<Relay>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Proc {
    fn drop(&mut self) {
        // SIGTERM lets the browser remove its own temp dirs; SIGKILL after 3s, as `web::close`.
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            // SAFETY: `child` is not reaped yet, so the pid still names our browser.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
        #[cfg(not(unix))]
        let _ = self.child.start_kill();
        for i in 0..80 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            if i == 60 {
                let _ = self.child.start_kill();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// A Chrome signed in to one account, shared by the tabs of its calls. It closes with the last one.
struct Browser {
    proc: Mutex<Option<Proc>>,
    account: [u8; 32],
    endpoint: OnceLock<String>,
    broken: AtomicBool,
}

impl Browser {
    fn usable(&self, account: &[u8; 32]) -> bool {
        self.account == *account
            && !self.broken.load(Ordering::SeqCst)
            && matches!(self.exited(), Ok(None))
    }

    fn exited(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match lock(&self.proc).as_mut() {
            Some(proc) => proc.child.try_wait(),
            None => Err(std::io::ErrorKind::NotConnected.into()),
        }
    }

    /// Off the response path. Blocking work only: a runtime shutting down waits for a running
    /// blocking task, and one it no longer starts is dropped, which closes the browser in place.
    fn close(&self) {
        let Some(proc) = lock(&self.proc).take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(move || drop(proc))),
            Err(_) => drop(proc),
        }
    }

    /// Run one command on the browser itself rather than on a page.
    async fn cmd(&self, method: &str, params: Value) -> Result<Value> {
        let endpoint = self.endpoint.get().map(String::as_str).unwrap_or_default();
        cmd(&mut Ws::connect(endpoint).await?, method, params).await
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.close();
    }
}

struct Tab {
    ws: Ws,
    id: String,
    /// The conversation it shows, so a follow-up can skip loading it.
    session: Option<String>,
    loaded: bool,
    /// Set once trimmed; holds the window to restore.
    asleep: Option<Option<i64>>,
    parked_at: Instant,
    browser: Arc<Browser>,
}

impl Drop for Tab {
    fn drop(&mut self) {
        // The last tab takes the browser with it; any other has to be closed on its own.
        if Arc::strong_count(&self.browser) == 1 {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (browser, id) = (self.browser.clone(), std::mem::take(&mut self.id));
            rt.spawn(async move {
                let close = browser.cmd("Target.closeTarget", json!({ "targetId": id }));
                let _ = timeout(PARK_CDP_WAIT, close).await;
            });
        }
    }
}

fn take_parked(pick: impl Fn(&Tab) -> bool) -> Vec<Tab> {
    let mut parked = lock(&PARKED);
    let (taken, kept) = std::mem::take(&mut *parked).into_iter().partition(pick);
    *parked = kept;
    taken
}

/// The parked tab that shows `session`, else the one unused for longest.
fn take_reusable(account: &[u8; 32], session: Option<&str>) -> Option<Tab> {
    let mut parked = lock(&PARKED);
    let fits = |t: &Tab| t.browser.usable(account);
    let i = parked
        .iter()
        .position(|t| session.is_some() && t.session.as_deref() == session && fits(t))
        .or_else(|| parked.iter().position(fits))?;
    Some(parked.remove(i))
}

/// Keep the tab for the next call. Trimming waits until the answer is out and no call follows.
fn park(mut tab: Tab, idle: Duration) {
    let at = Instant::now();
    tab.parked_at = at;
    let mut parked = lock(&PARKED);
    if !warm_enabled() {
        return;
    }
    parked.push(tab);
    drop(parked);
    tokio::spawn(async move {
        sleep(TRIM_AFTER.min(idle)).await;
        trim_parked(at).await;
        sleep(EXTRA_TAB_IDLE.min(idle.saturating_sub(at.elapsed()))).await;
        let has_sibling = {
            let parked = lock(&PARKED);
            parked.iter().find(|t| t.parked_at == at).is_some_and(|t| {
                let same = |o: &&Tab| Arc::ptr_eq(&o.browser, &t.browser);
                parked.iter().filter(same).count() > 1
            })
        };
        if !has_sibling {
            sleep(idle.saturating_sub(at.elapsed())).await;
        }
        drop(take_parked(|t| t.parked_at == at));
    });
}

async fn trim_parked(at: Instant) {
    let Some(mut tab) = take_parked(|t| t.parked_at == at).pop() else {
        return;
    };
    let alone = Arc::strong_count(&tab.browser) == 1;
    tab.asleep = Some(trim_for_park(&mut tab.ws, alone).await);
    let mut parked = lock(&PARKED);
    // A launch that emptied `PARKED` meanwhile may be waiting for this browser's permit.
    if warm_enabled() && LAUNCH.try_lock().is_ok() {
        parked.push(tab);
    }
}

/// Memory pressure hits every tab of the browser, so it waits until this is the only one.
async fn trim_for_park(ws: &mut Ws, alone: bool) -> Option<i64> {
    ws.images.clear();
    let quiet = [
        ("Network.disable", json!({})),
        ("DOM.disable", json!({})),
        ("Runtime.discardConsoleEntries", json!({})),
        (
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": false }),
        ),
    ];
    for (method, params) in quiet {
        let _ = cmd_on_within(ws, None, method, params, PARK_CDP_WAIT).await;
    }
    let window_id = cmd_on_within(
        ws,
        None,
        "Browser.getWindowForTarget",
        json!({}),
        PARK_CDP_WAIT,
    )
    .await
    .ok()
    .and_then(|v| v.get("windowId").and_then(Value::as_i64));
    // Hidden pages release GPU surfaces and caches much more aggressively than visible ones.
    // A lost reply may still have minimized it, so wake restores whenever the id is known.
    if let Some(id) = window_id {
        let _ = cmd_on_within(
            ws,
            None,
            "Browser.setWindowBounds",
            json!({ "windowId": id, "bounds": { "windowState": "minimized" } }),
            PARK_CDP_WAIT,
        )
        .await;
    }
    let _ = cmd_on_within(
        ws,
        None,
        "HeapProfiler.collectGarbage",
        json!({}),
        PARK_CDP_WAIT,
    )
    .await;
    if alone {
        let _ = cmd_on_within(
            ws,
            None,
            "Memory.simulatePressureNotification",
            json!({ "level": "critical" }),
            PARK_CDP_WAIT,
        )
        .await;
    }
    window_id
}

async fn wake_warm(ws: &mut Ws, window_id: Option<i64>) -> Result<()> {
    // A page left hidden fails Turnstile, so a failed restore discards the browser.
    if let Some(id) = window_id {
        cmd_on_within(
            ws,
            None,
            "Browser.setWindowBounds",
            json!({ "windowId": id, "bounds": { "windowState": "normal" } }),
            PARK_CDP_WAIT,
        )
        .await?;
    }
    enable_page(ws).await
}

async fn enable_page(ws: &mut Ws) -> Result<()> {
    for method in ["Network.enable", "DOM.enable"] {
        cmd_on_within(ws, None, method, json!({}), PARK_CDP_WAIT).await?;
    }
    // Windows of one browser cover each other, and a covered page stops drawing.
    if headless_arg().is_some() {
        let on = json!({ "enabled": true });
        cmd_on_within(
            ws,
            None,
            "Emulation.setFocusEmulationEnabled",
            on,
            PARK_CDP_WAIT,
        )
        .await?;
    }
    Ok(())
}

fn start_err(why: impl std::fmt::Display) -> Error {
    Error::Provider {
        provider: "chatgpt_web",
        status: 503,
        body: format!("browser did not start: {why}"),
    }
}

/// A new tab in this account's running Chrome, else in a new Chrome, which rules out a retry.
async fn open_tab(
    cookies: &[Cookie],
    proxy: Option<&str>,
    account: [u8; 32],
    may_retry: &mut bool,
) -> Result<Tab> {
    let launching = LAUNCH.lock().await;
    let running = lock(&BROWSERS)
        .iter()
        .filter_map(Weak::upgrade)
        .find(|b| b.usable(&account));
    if let Some(browser) = running {
        drop(launching);
        // Its own window, since a background tab never draws.
        let params = json!({ "url": "about:blank", "newWindow": true });
        let tab = async {
            let target = browser.cmd("Target.createTarget", params).await?;
            attach_tab(browser.clone(), &target["targetId"]).await
        }
        .await;
        if tab.is_err() {
            browser.broken.store(true, Ordering::SeqCst);
        }
        return tab;
    }
    *may_retry = false;
    let bin = detect_chromium().ok_or_else(|| start_err("no Chrome/Chromium found"))?;
    // Another account's parked Chrome would keep its memory, and a hosted server's only permit.
    drop(take_parked(|_| true));
    launch(&bin, cookies, proxy, account).await
}

/// The account's proxy the way Chrome takes it: its address and the login it asks for.
async fn chrome_proxy(proxy: &str) -> Result<(String, Option<(String, String)>, Option<Relay>)> {
    if let Some(socks) = SocksLogin::new(proxy) {
        let relay = socks.relay().await.map_err(start_err)?;
        return Ok((relay.url.clone(), Some(relay.login.clone()), Some(relay)));
    }
    let (url, login) = crate::proxy::split_auth(proxy);
    Ok((url.replacen("socks5h://", "socks5://", 1), login, None))
}

async fn launch(
    bin: &Path,
    cookies: &[Cookie],
    proxy: Option<&str>,
    account: [u8; 32],
) -> Result<Tab> {
    let (server, login, relay) = match proxy {
        Some(proxy) => {
            let (server, login, relay) = chrome_proxy(proxy).await?;
            (Some(server), login, relay)
        }
        None => (None, None, None),
    };
    let permit = CHROMES
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| start_err("closed"))?;
    let profile =
        std::env::temp_dir().join(format!("{}{:08x}", *PROFILE_PREFIX, rand::random::<u32>()));
    tokio::task::spawn_blocking(|| reap_orphans(&std::env::temp_dir()));
    let child = tokio::process::Command::new(bin)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--remote-debugging-port=0")
        .arg("--remote-allow-origins=*")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-logging")
        .arg("--log-level=3")
        .arg(format!(
            "{CHROME_DISABLE_FEATURES}{CHATGPT_EXTRA_DISABLE_FEATURES}"
        ))
        .arg("--disable-extensions")
        .arg("--disable-component-extensions-with-background-pages")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-sync")
        .arg("--disable-default-apps")
        .arg("--mute-audio")
        // The system keychain or keyring may open a prompt that blocks the launch.
        .arg("--use-mock-keychain")
        .arg("--password-store=basic")
        .arg("--disable-dev-shm-usage")
        .args(headless_arg())
        .args(server.as_ref().map(|url| format!("--proxy-server={url}")))
        .arg("--disable-blink-features=AutomationControlled")
        .arg(format!("--user-agent={UA}"))
        .arg("--window-size=1280,1000")
        // The Debian sandbox cannot initialize inside the unprivileged hosted container.
        // The container itself is the isolation boundary; keep the normal local-browser
        // launch sandboxed.
        .args(in_container().then_some("--no-sandbox"))
        .arg("about:blank")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(start_err)?;
    let port_file = profile.join("DevToolsActivePort");
    let browser = Arc::new(Browser {
        proc: Mutex::new(Some(Proc {
            child,
            profile,
            _relay: relay,
            _permit: permit,
        })),
        account,
        endpoint: OnceLock::new(),
        broken: AtomicBool::new(false),
    });
    {
        let mut open = lock(&BROWSERS);
        open.retain(|b| b.strong_count() > 0);
        open.push(Arc::downgrade(&browser));
    }
    // Hosted Chromium can cold-start under CPU contention while loading the ChatGPT shell.
    // Ten seconds made a healthy browser look unavailable and caused an unnecessary failover.
    let deadline = Instant::now() + Duration::from_secs(60);
    let endpoint = loop {
        let ready = std::fs::read_to_string(&port_file).unwrap_or_default();
        if let Some((port, path)) = ready.trim().split_once('\n') {
            break format!("ws://127.0.0.1:{port}{path}");
        }
        if let Some(status) = browser.exited().map_err(start_err)? {
            return Err(start_err(status));
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout("chrome devtools"));
        }
        sleep(Duration::from_millis(25)).await;
    };
    let _ = browser.endpoint.set(endpoint);
    let targets = browser.cmd("Target.getTargets", json!({})).await?;
    let page = targets["targetInfos"]
        .as_array()
        .and_then(|all| all.iter().find(|t| t["type"] == "page"))
        .ok_or_else(|| start_err("no page"))?;
    let mut tab = attach_tab(browser, &page["targetId"]).await?;
    // Install cookies before the first navigation: a conversation opened without them redirects
    // to login and loses the requested cid. `cdp_cookies` gives __Host-* cookies a URL, so they
    // are accepted from about:blank.
    let result = cmd(
        &mut tab.ws,
        "Network.setCookies",
        json!({ "cookies": cdp_cookies(cookies) }),
    )
    .await?;
    if result.get("success").is_some_and(|v| v == false) {
        return Err(Error::BadResponse(
            "chatgpt_web: browser rejected session cookies",
        ));
    }
    if let Some((username, password)) = login {
        // Chrome asks once and remembers the login for all its tabs.
        tab.ws.proxy_login = Some(json!({
            "response": "ProvideCredentials", "username": username, "password": password,
        }));
        let all = json!({ "handleAuthRequests": true });
        cmd(&mut tab.ws, "Fetch.enable", all).await?;
        let page = json!({ "url": "https://chatgpt.com/favicon.ico" });
        cmd(&mut tab.ws, "Page.navigate", page).await?;
        cmd(&mut tab.ws, "Fetch.disable", json!({})).await?;
    }
    Ok(tab)
}

async fn attach_tab(browser: Arc<Browser>, id: &Value) -> Result<Tab> {
    let id = id.as_str().unwrap_or_default().to_string();
    let endpoint = browser.endpoint.get().map(String::as_str);
    let base = endpoint.and_then(|url| url.split_once("browser/"));
    let mut ws = Ws::connect(&format!("{}page/{id}", base.unwrap_or_default().0)).await?;
    cmd(&mut ws, "Page.enable", json!({})).await?;
    let _ = cmd(&mut ws, "Runtime.enable", json!({})).await;
    enable_page(&mut ws).await?;
    Ok(Tab {
        ws,
        id,
        session: None,
        loaded: false,
        asleep: None,
        parked_at: Instant::now(),
        browser,
    })
}

/// One call's place among the running ones, and its tries at finding a working tab.
struct Call<'a> {
    cookies: &'a [Cookie],
    proxy: Option<&'a str>,
    session: Option<&'a str>,
    account: [u8; 32],
    deadline: tokio::time::Instant,
    may_retry: bool,
    browser: Weak<Browser>,
    _slot: SemaphorePermit<'static>,
}

impl<'a> Call<'a> {
    async fn start(
        cookies: &'a [Cookie],
        proxy: Option<&'a str>,
        session: Option<&'a str>,
        wait: Duration,
    ) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + wait;
        let slot = timeout(wait.min(BUSY_WAIT), TABS.acquire()).await;
        Ok(Self {
            cookies,
            proxy,
            session,
            account: hash_account(cookies, proxy),
            deadline,
            may_retry: true,
            browser: Weak::new(),
            _slot: slot.ok().and_then(|s| s.ok()).ok_or_else(busy_err)?,
        })
    }

    async fn tab(&mut self) -> Result<Tab> {
        if let Some(socks) = self.proxy.and_then(SocksLogin::new) {
            // In Chrome a dead proxy is just a page that never loads.
            let reached = socks.connect("chatgpt.com", 443).await;
            reached.map_err(|e| Error::Provider {
                provider: "chatgpt_web",
                status: 503,
                body: format!("the account's SOCKS proxy failed: {e}"),
            })?;
        }
        let mut tab = match take_reusable(&self.account, self.session) {
            Some(tab) => tab,
            None => {
                let may_retry = &mut self.may_retry;
                open_tab(self.cookies, self.proxy, self.account, may_retry).await?
            }
        };
        self.browser = Arc::downgrade(&tab.browser);
        if let Some(window_id) = tab.asleep.take() {
            wake_warm(&mut tab.ws, window_id).await?;
        }
        Ok(tab)
    }

    /// The outcome, or `None` when a stale browser failed before the send and a new one should try.
    fn settle<T>(&mut self, res: Result<(Tab, T)>, sent: bool, keep: bool) -> Result<Option<T>> {
        match res {
            Ok((mut tab, out)) => {
                let idle = warm_idle();
                if keep && warm_enabled() && headless_arg().is_some() && !idle.is_zero() {
                    tab.loaded = true;
                    park(tab, idle);
                }
                Ok(Some(out))
            }
            Err(err)
                if std::mem::take(&mut self.may_retry)
                    && tokio::time::Instant::now() < self.deadline
                    && should_retry_fresh(sent, &err) =>
            {
                tracing::debug!(error = %err, "warm chatgpt browser failed before send; retrying fresh");
                if let Some(browser) = self.browser.upgrade() {
                    browser.broken.store(true, Ordering::SeqCst);
                }
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }
}

fn busy_err() -> Error {
    Error::rate_limit_after(BUSY, Some(Duration::from_secs(5)))
}

/// Two turns at once in one conversation would read each other's answers.
fn conversation_lock(cid: &str) -> Arc<tokio::sync::Mutex<()>> {
    static BUSY: Mutex<Vec<(String, Weak<tokio::sync::Mutex<()>>)>> = Mutex::new(Vec::new());
    let mut busy = lock(&BUSY);
    busy.retain(|(_, turn)| turn.strong_count() > 0);
    if let Some(turn) = busy
        .iter()
        .find(|(id, _)| id == cid)
        .and_then(|(_, t)| t.upgrade())
    {
        return turn;
    }
    let turn = Arc::new(tokio::sync::Mutex::new(()));
    busy.push((cid.to_string(), Arc::downgrade(&turn)));
    turn
}

fn foreign_img_poll(cap: Capability, session: Option<&str>) -> bool {
    !matches!(cap, Capability::Image) && session.is_some_and(|s| s.starts_with("img|poll|"))
}

/// The conversation a chat session continues, if it is one.
fn chat_cid(session: Option<&str>) -> Result<Option<String>> {
    session
        .filter(|s| !s.starts_with("dr|") && !s.starts_with("img|"))
        .map(|s| s.strip_prefix("chatgpt_web:").unwrap_or(s))
        .map(|s| s.split('|').next().unwrap_or(s))
        .map(normalize_conversation_cid)
        .transpose()
}

pub async fn run(
    cookies: &[Cookie],
    proxy: Option<&str>,
    cap: Capability,
    input: &Input,
) -> Result<Outcome> {
    let session = input.session.as_deref();
    // A switched-off create_image must not be reachable through another tool's session.
    if foreign_img_poll(cap, session) && crate::mcp::switched_off("create_image") {
        return Err(Error::Provider {
            provider: "chatgpt_web",
            status: 400,
            body: "image session belongs to create_image".into(),
        });
    }
    let query = input.query.as_deref().unwrap_or_default();
    let search = matches!(cap, Capability::Search) && chatgpt_web::web_search_on(input);
    let cid = chat_cid(session)?;
    let turn = cid.as_deref().map(conversation_lock);
    let _turn = match &turn {
        Some(turn) => Some(
            timeout(BUSY_WAIT, turn.lock())
                .await
                .map_err(|_| busy_err())?,
        ),
        None => None,
    };
    // Images and research kickoffs leave the page in a state no later call wants.
    let keep = match cap {
        Capability::Search => true,
        Capability::DeepResearch => session.is_some_and(|s| s.starts_with("dr|poll|")),
        _ => false,
    };
    let mut call = Call::start(cookies, proxy, cid.as_deref().or(session), DRIVE_WAIT).await?;
    loop {
        let mut sent = false;
        let res = timeout_at(call.deadline, async {
            let mut tab = call.tab().await?;
            tab.ws.images.clear();
            let out = drive(
                &mut tab.ws,
                tab.loaded,
                cap,
                input.model.as_deref(),
                input.default_model,
                search,
                session,
                &input.file,
                query,
                &mut sent,
            )
            .await?;
            tab.session.clone_from(&out.session);
            Ok((tab, out))
        })
        .await
        .unwrap_or(Err(Error::Timeout("chatgpt_web: browser drive")));
        if let Some(out) = call.settle(res, sent, keep)? {
            return Ok(out);
        }
    }
}

/// Read the same authenticated account/model endpoints as the local UI, through the browser
/// session. ChatGPT blocks these reads from the impersonating HTTP client on some VPS networks.
pub async fn limits(cookies: &[Cookie], proxy: Option<&str>) -> Result<super::LiveLimits> {
    let mut call = Call::start(cookies, proxy, None, LIMITS_WAIT).await?;
    loop {
        let res = timeout_at(call.deadline, async {
            let mut tab = call.tab().await?;
            let limits = fetch_limits(&mut tab.ws, tab.loaded).await?;
            Ok((tab, limits))
        })
        .await
        .unwrap_or(Err(Error::Timeout("chatgpt_web: limits browser")));
        if let Some(limits) = call.settle(res, false, true)? {
            return Ok(limits);
        }
    }
}

async fn fetch_limits(ws: &mut Ws, reused: bool) -> Result<super::LiveLimits> {
    if reused {
        let origin = eval_within(ws, "location.origin", Duration::from_secs(3))
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        if origin != "https://chatgpt.com" {
            return Err(Error::BadResponse("chatgpt_web: warm browser unavailable"));
        }
    } else {
        cmd(ws, "Page.navigate", json!({"url":"https://chatgpt.com/"})).await?;
        wait_until(ws, "location.origin === 'https://chatgpt.com'", 15).await?;
    }
    // The backend endpoints return a Guest view unless the browser also supplies the
    // short-lived access token from `/api/auth/session`. The UI does this same exchange.
    // Keep the token browser-side; it never leaves the page or appears in logs.
    let js = r#"(async()=>{const s=async(r)=>({status:r.status,text:await r.text()});const sig=()=>AbortSignal.timeout(10000);let auth={},sess=null;try{const a=await fetch('/api/auth/session',{credentials:'include',signal:sig()});sess=await a.json();if(sess.accessToken){auth={'Authorization':'Bearer '+sess.accessToken};try{let b=sess.accessToken.split('.')[1].replace(/-/g,'+').replace(/_/g,'/');while(b.length%4)b+='=';const p=JSON.parse(atob(b));const id=p['https://api.openai.com/auth']&&p['https://api.openai.com/auth'].chatgpt_account_id;if(id)auth['ChatGPT-Account-ID']=id;}catch(_){}}}catch(_){}const get=(url,options={})=>fetch(url,{...options,credentials:'include',headers:{...auth,...(options.headers||{})},signal:sig()}).then(s).catch(e=>({status:0,text:String(e)}));const [i,m,t]=await Promise.all([get('/backend-api/conversation/init',{method:'POST',headers:{'content-type':'application/json'},body:'{}'}),get('/backend-api/models?history_and_training_disabled=false'),get('/backend-api/accounts/check/v4-2023-04-27')]);return JSON.stringify({init:i,models:m,tier:t,session:sess});})()"#;
    for _ in 0..4 {
        let Ok(raw) = eval(ws, js).await else {
            sleep(Duration::from_secs(2)).await;
            continue;
        };
        let Some(body) = raw.as_str() else {
            sleep(Duration::from_secs(2)).await;
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            sleep(Duration::from_secs(2)).await;
            continue;
        };
        if !v["init"]["status"]
            .as_u64()
            .is_some_and(|s| (200..300).contains(&s))
        {
            sleep(Duration::from_secs(2)).await;
            continue;
        }
        let payload = json!({
            "init": v["init"]["text"],
            "models": v["models"]["text"],
            "tier": v["tier"]["text"],
            "session": v["session"],
        });
        return chatgpt_web::parse_limits_json(&payload);
    }
    Err(Error::BadResponse(
        "chatgpt_web: limits endpoint rejected session",
    ))
}

fn same_conversation_url(href: &str, cid: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    let cid = cid.to_ascii_lowercase();
    lower.starts_with("https://chatgpt.com/c/")
        && (lower.contains(&format!("/c/{cid}")) || lower.contains(&format!("/c/web:{cid}")))
}

fn fresh_chat_ready_js() -> String {
    let sels = serde_json::to_string(&COMPOSER_SELECTORS.join(",")).unwrap_or_default();
    format!(
        "(()=>location.origin==='https://chatgpt.com'&&!location.href.includes('/c/')&&document.querySelectorAll('[data-message-author-role=\"assistant\"]').length===0&&[...document.querySelectorAll({sels})].some(e=>{{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&&!e.disabled}}))()"
    )
}

async fn prepare_fresh_chat_in_spa(ws: &mut Ws) -> Result<bool> {
    let ready = fresh_chat_ready_js();
    if eval_within(ws, &ready, Duration::from_secs(2))
        .await
        .ok()
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Ok(true);
    }
    let find_new = r#"(()=>{
        const vis=e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&&getComputedStyle(e).visibility!=='hidden'&&getComputedStyle(e).display!=='none'};
        const pt=el=>{const r=el.getBoundingClientRect();return [r.left+r.width/2,r.top+r.height/2];};
        for(const sel of ['[data-testid="create-new-chat-button"]','a[href="/"]']){
            const el=[...document.querySelectorAll(sel)].find(vis);
            if(el)return pt(el);
        }
        const labeled=[...document.querySelectorAll('a,button')].find(e=>{
            if(!vis(e))return false;
            const s=(e.getAttribute('aria-label')||e.getAttribute('title')||e.innerText||'').trim().toLowerCase();
            return s==='new chat';
        });
        return labeled?pt(labeled):null;
    })()"#;
    let point = eval_within(ws, find_new, Duration::from_secs(2))
        .await
        .ok()
        .and_then(|v| {
            let a = v.as_array()?;
            (a.len() == 2).then(|| (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0)))
        });
    let Some((x, y)) = point else {
        return Ok(false);
    };
    click_at(ws, x, y).await?;
    wait_until_within(ws, &ready, 2500).await;
    Ok(eval_within(ws, &ready, Duration::from_secs(2))
        .await
        .ok()
        .and_then(|v| v.as_bool())
        == Some(true))
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    ws: &mut Ws,
    reused: bool,
    cap: Capability,
    model: Option<&str>,
    default_model: bool,
    search: bool,
    session: Option<&str>,
    files: &[PathBuf],
    query: &str,
    prompt_sent: &mut bool,
) -> Result<Outcome> {
    // Deep research has a plan step: kickoff drafts a plan (parked), then `dr|plan|<cid>` + "start"
    // approves it. A non-`dr|`/non-`img|` session is a chat conversation to continue
    // (`dr|poll` and `img|poll` stay here; the HTTP chatgpt_web path cannot reuse this cookie jar).
    let dr_plan_cid = session
        .and_then(|s| s.strip_prefix("dr|plan|"))
        .map(normalize_conversation_cid)
        .transpose()?;
    let dr_poll_cid = session
        .and_then(|s| s.strip_prefix("dr|poll|"))
        .map(normalize_conversation_cid)
        .transpose()?;
    // Image poll carries the exact submitted prompt (`img|poll|<cid>|<percent-escaped query>`):
    // matching by `create_time` order alone can bind the response to the wrong turn in a chat
    // that already holds image generations (a same-conversation edit shares the cid).
    let img_poll = parse_img_poll(session)?;
    let approve =
        matches!(cap, Capability::DeepResearch) && dr_plan_cid.is_some() && is_start_word(query);
    let resume = chat_cid(session)?;

    let url = match (
        approve.then_some(dr_plan_cid.as_deref()).flatten(),
        dr_poll_cid.as_deref(),
        img_poll
            .as_ref()
            .map(|(cid, ..)| cid.as_str())
            .filter(|cid| !cid.is_empty()),
        resume.as_deref(),
    ) {
        (Some(cid), _, _, _) | (None, Some(cid), _, _) | (None, None, Some(cid), _) => {
            format!("https://chatgpt.com/c/{cid}")
        }
        (None, None, None, Some(c)) => format!("https://chatgpt.com/c/{c}"),
        (None, None, None, None) => "https://chatgpt.com/".to_string(),
    };
    let wants_conv = resume.is_some()
        || approve
        || dr_poll_cid.is_some()
        || img_poll.as_ref().is_some_and(|(cid, ..)| !cid.is_empty());
    let navigated = if reused {
        let current_href = eval_within(ws, "location.href", Duration::from_secs(3))
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        if !current_href.starts_with("https://chatgpt.com") {
            return Err(Error::BadResponse("chatgpt_web: warm browser unavailable"));
        }
        if dr_poll_cid.is_some() || img_poll.as_ref().is_some_and(|(cid, ..)| cid.is_empty()) {
            tracing::debug!(path = "poll", "warm chatgpt browser transition");
            false
        } else if wants_conv {
            let cid = url.rsplit('/').next().unwrap_or_default();
            if same_conversation_url(&current_href, cid) {
                tracing::debug!(path = "same-conv", "warm chatgpt browser transition");
                false
            } else {
                tracing::debug!(path = "navigate-conv", "warm chatgpt browser transition");
                navigate_to(ws, &url, true).await?;
                true
            }
        } else {
            let ready = if matches!(cap, Capability::Search) {
                prepare_fresh_chat_in_spa(ws).await?
            } else {
                eval_within(ws, &fresh_chat_ready_js(), Duration::from_secs(2))
                    .await
                    .ok()
                    .and_then(|v| v.as_bool())
                    == Some(true)
            };
            if ready {
                tracing::debug!(path = "spa-new-chat", "warm chatgpt browser transition");
                false
            } else {
                tracing::debug!(path = "navigate-home", "warm chatgpt browser transition");
                navigate_to(ws, &url, false).await?;
                true
            }
        }
    } else {
        navigate_to(ws, &url, wants_conv).await?;
        true
    };

    // Wait for the composer to render; Cloudflare's interstitial clears first. The composer alone is
    // NOT proof of a live session: the logged-out homepage renders the same #prompt-textarea, so the
    // old gate let an unauthenticated page through — it then "sent" into the login flow
    // (send_result=sent) and hung in wait_for_cid forever, since no conversation is ever created.
    // Confirm the injected cookies actually authenticate before driving the composer.
    // ChatGPT has shipped both a textarea and a contenteditable composer. Prefer the visible
    // editor; the textarea can remain as a hidden compatibility node on current builds.
    // `/api/auth/session` is a cookie-backed fetch and can hang independently of CDP.
    // Keep this check bounded so an expired/broken browser session returns a useful login error.
    if navigated {
        let logged_in = is_logged_in(ws).await?;
        if !logged_in {
            return Err(login_err());
        }
        // Google OAuth sessions can show ChatGPT's remembered-account modal even though the
        // `/api/auth/session` check is already authenticated. Select the remembered account so the
        // composer is usable instead of silently waiting on the modal.
        if !reused {
            dismiss_account_picker(ws).await?;
        }
        // The auth endpoint can be ahead of the SPA shell (especially with Google OAuth cookies).
        // A visible login button means the composer is a logged-out shell; reload once so tool
        // requests do not get silently accepted and then hang forever waiting for a response.
        if !app_shell_authenticated(ws).await? {
            cmd(
                ws,
                "Page.navigate",
                json!({ "url": "https://chatgpt.com/" }),
            )
            .await?;
            wait_until(ws, "document.readyState === 'complete'", 15).await?;
            // The next send performs the bounded composer lookup.
            dismiss_account_picker(ws).await?;
        }
    }
    if !app_shell_authenticated(ws).await? {
        return Err(login_err());
    }
    // `dr|poll` belongs to whichever account ran the kickoff. The HTTP path in chatgpt_web.rs
    // mints a fresh bearer on every poll and chokes on the rolling-NextAuth rotation that the
    // browser session tolerates; stay in the browser for the whole deep-research lifecycle.
    if let Some(cid) = dr_poll_cid.as_deref() {
        let conv = get_conversation(ws, cid).await?;
        if let Some((report, sources)) = chatgpt_web::dr_report(&conv) {
            return Ok(Outcome::new(
                format!("{report}\n\nSources:\n{}", sources.join("\n")),
                0,
            ));
        }
        let mut out = Outcome::new(
            "Deep research still running. Call deep_research again with this session to fetch the report when ready.".into(),
            0,
        );
        out.session = Some(format!("dr|poll|{cid}"));
        return Ok(out);
    }
    // Image generation resumed after the kickoff handed back its poll session: only fetch the
    // result, never re-submit the prompt. The image source list lives in the already-connected
    // main page; no second page is opened (headful Chrome's page socket can lack the Runtime
    // domain on a freshly attached about:blank target, which wedged the hosted image polls).
    if let Some((cid, poll_query, after)) = img_poll {
        return fetch_polled_image(ws, cid, &poll_query, after, 0, IMAGE_KICKOFF_WAIT).await;
    }
    if resume.is_some() {
        // The first target navigation can still be redirected while ChatGPT establishes the
        // authenticated app shell. Retry only after a redirect: reloading an already-hydrating
        // image conversation can wedge Chromium's renderer on small hosted servers.
        let cid = url
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .trim_start_matches("WEB:");
        let expected = serde_json::to_string(cid).unwrap_or_else(|_| "\"\"".into());
        let on_target = eval(
            ws,
            &format!("location.href.includes('/c/') && location.href.includes({expected})"),
        )
        .await?
        .as_bool()
        .unwrap_or(false);
        if !on_target {
            cmd(ws, "Page.navigate", json!({ "url": url })).await?;
            let web_url = format!("https://chatgpt.com/c/WEB:{cid}");
            if !wait_until(
                ws,
                &format!("location.href.includes('/c/') && location.href.includes({expected})"),
                45,
            )
            .await?
            {
                cmd(ws, "Page.navigate", json!({ "url": web_url })).await?;
                if !wait_until(
                    ws,
                    &format!("location.href.includes('/c/') && location.href.includes({expected})"),
                    45,
                )
                .await?
                {
                    return Err(Error::BadResponse(
                        "chatgpt_web: conversation navigation redirected",
                    ));
                }
            }
        }
    }
    // Approve a parked deep-research plan: click its Start button, then hand back a poll session.
    if let Some(cid) = approve.then_some(dr_plan_cid.as_deref()).flatten() {
        return start_dr_plan(ws, cid, prompt_sent).await;
    }

    let composer_ready = format!(
        "(()=>[...document.querySelectorAll({})].some(e=>{{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&&!e.disabled}}))()",
        serde_json::to_string(&COMPOSER_SELECTORS.join(","))?
    );
    wait_until_within(ws, &composer_ready, 3000).await;

    // Continuing a conversation: everything already in it is not the new answer.
    let before = match resume.as_deref() {
        Some(c) => Some(settled_conversation(ws, c, Duration::from_secs(15)).await?),
        None => None,
    };
    let known: HashSet<String> = before
        .iter()
        .filter_map(|conv| conv["mapping"].as_object())
        .flat_map(|mapping| mapping.keys().cloned())
        .collect();
    let image_sources = before
        .as_ref()
        .map(conversation_image_sources)
        .unwrap_or_default();

    // Sent before the history is there, the turn would not carry it.
    if resume.is_some() {
        let turns = "!!document.querySelector('[data-message-id],[data-turn-key]')";
        wait_until_within(ws, turns, 5000).await;
    }

    // A cold search has just passed the login check and finds its chat by the page URL.
    let known_cids = if resume.is_none() && !(navigated && matches!(cap, Capability::Search)) {
        match recent_conversation_cids(ws, &[]).await {
            Ok(cids) => cids,
            Err(err @ Error::Provider { status: 401, .. }) => return Err(err),
            Err(err) if matches!(cap, Capability::Image) => return Err(err),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    if matches!(cap, Capability::Image) {
        if resume.is_some() {
            edit_existing_image(ws).await?;
            tracing::debug!("chatgpt image edit target enabled");
        }
    } else {
        let model = match model.map(str::trim).filter(|want| !want.is_empty()) {
            Some(want) => match resolve_model(ws, want).await {
                // Retired since it was set, so the site's own choice answers.
                Err(e) if default_model && chatgpt_web::unknown_model(&e) => {
                    tracing::warn!("default model ignored: {e}");
                    None
                }
                picked => Some(picked?),
            },
            None => None,
        };
        if matches!(cap, Capability::DeepResearch) {
            enable_deep_research(ws).await?;
        }
        if model.is_some() || search {
            let patterns = json!([
                { "urlPattern": "*/backend-api/f/conversation*" },
                { "urlPattern": "*/backend-api/conversation" },
            ]);
            cmd(ws, "Fetch.enable", json!({ "patterns": patterns })).await?;
            ws.turn = Some(Turn { model, search });
        }
    }

    // The Edit image modal already carries the selected generated asset and its transformation
    // metadata. Re-uploading the same file targets the background composer and stalls submission.
    if !(files.is_empty() || matches!(cap, Capability::Image) && resume.is_some()) {
        attach_file(ws, files).await?;
    }
    if matches!(cap, Capability::Image) {
        ws.images.clear();
    }
    // Late-rendered history must not pass for the new answer, so mark old turns by id, not by count.
    if !matches!(cap, Capability::Image) {
        let mark = format!(
            "window.__fxStop={STOP_SHOWN_JS};window.__fxKnown=new Set([...{},...[...document.querySelectorAll('[data-message-id]')].map(e=>e.dataset.messageId)]);1",
            serde_json::to_string(&known)?
        );
        eval(ws, &mark).await?;
    }
    let fresh_image_prompt = (matches!(cap, Capability::Image) && resume.is_none())
        .then(|| format!("Generate an image from this request:\n{query}"));
    let submitted_query = fresh_image_prompt.as_deref().unwrap_or(query);
    ws.sent = None;
    let image = matches!(cap, Capability::Image);
    send_prompt(ws, submitted_query, image, prompt_sent).await?;
    tracing::debug!("chatgpt browser prompt submitted");
    if ws.turn.take().is_some() {
        cmd(ws, "Fetch.disable", json!({})).await?;
    }
    // Image submission can navigate immediately and then wedge its renderer. Its fresh verifier
    // below is the acceptance signal; do not put a diagnostic Runtime call back on the hot path.
    if !matches!(cap, Capability::Image) {
        if let Some(message) = browser_rate_limit(ws).await? {
            return Err(Error::rate_limit(message));
        }
    }

    // A fresh ChatGPT turn can render before the SPA exposes its conversation id. Image generation
    // can keep the shell at `/`, so its CID and asset are resolved together below.
    let cid = match resume.as_deref() {
        Some(c) => c.to_string(),
        None if matches!(cap, Capability::DeepResearch) => {
            wait_for_cid(ws, 60, &known_cids, query).await?
        }
        None => String::new(),
    };

    // Deep research: ChatGPT drafts a plan in an embedded widget and waits (it only auto-starts in a
    // focused tab). Read the plan and hand it back parked so the agent can approve or revise it —
    // the render, and the whole run, happen over the HTTP poll the router resumes on `dr|poll|`.
    if matches!(cap, Capability::DeepResearch) {
        if let Some(plan) = await_dr_plan(ws).await? {
            let mut out = Outcome::new(
                format!(
                    "ChatGPT drafted a deep-research plan:\n\n{}\n\nReply with this session + query \
                     \"start\" to run it, or send a revised research request to replace the plan.",
                    plan.text
                ),
                1,
            );
            out.session = Some(format!("dr|plan|{cid}"));
            return Ok(out);
        }
        // No plan surfaced (a narrow query can start researching directly) — poll for the report.
        let mut out = Outcome::new(
            "Deep research started. Call deep_research again with this session to fetch the report \
             when ready (~5-30 min)."
                .into(),
            1,
        );
        out.session = Some(format!("dr|poll|{cid}"));
        return Ok(out);
    }

    // Create image: poll for the generated image on the same page WS after submission. The
    // inline flow already rides `ws`, and using a single socket dodges the fresh-target Runtime
    // gap headful Chrome hits when a second about:blank page is created mid-stream.
    if matches!(cap, Capability::Image) {
        return kickoff_image(
            ws,
            IMAGE_KICKOFF_WAIT,
            &cid,
            &known_cids,
            submitted_query,
            &image_sources,
        )
        .await;
    }

    // Chat / web search: the conversation read is the authority. The rendered text carries page
    // chrome and no sources, so it only stands in when the reads keep failing.
    let page = r#"(()=>{const vis=e=>{const r=e.getBoundingClientRect(),s=getComputedStyle(e);return r.width>0&&r.height>0&&!e.disabled&&s.visibility!=='hidden'&&s.display!=='none'};const stop=[...document.querySelectorAll('[data-testid*=stop],button[aria-label*=Stop]')].some(vis);const a=[...document.querySelectorAll('[data-message-author-role="assistant"]')].filter(e=>e.dataset.messageId&&window.__fxKnown&&!window.__fxKnown.has(e.dataset.messageId)).pop();return [stop,(a?.innerText||'').trim()]})()"#;
    let deadline = Instant::now() + Duration::from_secs(CHAT_WAIT);
    let mut rendered = String::new();
    let mut changed = Instant::now();
    let mut failed_reads = 0_u8;
    let mut last_err = None;
    let mut last_read: Option<Instant> = None;
    let mut polls = 0_u8;
    loop {
        if polls == 0 {
            if let Some(message) = browser_rate_limit(ws).await? {
                return Err(Error::rate_limit(message));
            }
        }
        polls = (polls + 1) % 40;
        // The renderer can ignore Runtime.evaluate briefly while the submitted turn starts.
        // A missed poll is not a failed turn; the bounded outer deadline remains authoritative.
        let state = eval(ws, page).await.unwrap_or(Value::Null);
        let streaming = state[0].as_bool().unwrap_or(true);
        if let Some(text) = state[1].as_str().filter(|text| *text != rendered) {
            rendered = text.to_string();
            changed = Instant::now();
        }
        // Conversation reads are rate limited (429s at about one a second for all tabs): read every
        // 3s while the Stop control shows (it can stick after a stream handoff), right away once it
        // goes.
        let busy = (tab_limit() - TABS.available_permits()) as u64;
        if last_read.is_none_or(|t| {
            t.elapsed() >= Duration::from_secs(if streaming { 3 * busy } else { 1 })
        }) {
            let read = if cid.is_empty() {
                page_cid(ws).await
            } else {
                Some(cid.clone())
            };
            if read.is_some() || !streaming {
                last_read = Some(Instant::now());
            }
            let answer = match &read {
                Some(cid) => get_conversation(ws, cid)
                    .await
                    .map(|conv| chatgpt_web::finished_answer(conv, &known)),
                None => Err(Error::Timeout("chatgpt_web: no answer")),
            };
            match answer {
                Ok(Some(mut out)) => {
                    out.session = read;
                    return Ok(out);
                }
                Ok(None) => failed_reads = 0,
                Err(err @ Error::Provider { status: 401, .. }) => return Err(err),
                Err(err) if !streaming => {
                    failed_reads = failed_reads.saturating_add(1);
                    last_err = Some(err);
                }
                Err(_) => {}
            }
            if failed_reads >= 2
                && !rendered.is_empty()
                && changed.elapsed() >= Duration::from_secs(2)
            {
                let mut out = Outcome::new(rendered, 1);
                out.session = match read {
                    Some(cid) => Some(cid),
                    None => wait_for_cid(ws, 5, &known_cids, query).await.ok(),
                };
                return Ok(out);
            }
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                streaming,
                failed_reads,
                "chatgpt answer did not finish in time"
            );
            return Err(last_err.unwrap_or(Error::Timeout("chatgpt_web: no answer")));
        }
        sleep(Duration::from_millis(250)).await;
    }
}

/// The conversation this page is on. Current builds show a `/c/local-…` placeholder first.
async fn page_cid(ws: &mut Ws) -> Option<String> {
    eval(
        ws,
        r#"location.href.match(/\/c\/(?:WEB:)?([0-9a-f-]{36})/i)?.[1]||null"#,
    )
    .await
    .ok()?
    .as_str()
    .map(str::to_string)
}

async fn navigate_to(ws: &mut Ws, url: &str, wants_conv: bool) -> Result<()> {
    cmd(ws, "Page.navigate", json!({ "url": url })).await?;
    if wants_conv {
        let cid = url.rsplit('/').next().unwrap_or_default();
        let escaped = serde_json::to_string(cid).unwrap_or_else(|_| "\"\"".into());
        wait_until(
            ws,
            &format!(
                "location.origin === 'https://chatgpt.com' && location.href.includes('/c/') && location.href.includes({escaped})"
            ),
            45,
        )
        .await?;
    } else {
        wait_until(ws, "location.origin === 'https://chatgpt.com'", 45).await?;
    }
    Ok(())
}

async fn edit_existing_image(ws: &mut Ws) -> Result<()> {
    // Image turns are virtualized. A bounded hover/click through the AX tree keeps this
    // responsive on a VPS; the old 60 x 30s Runtime.evaluate loop could hang for 30 minutes.
    // Keep each DOM call short. If the renderer is busy, retry the browser-process AX query
    // instead of stacking more Runtime.evaluate requests behind it.
    for _ in 0..3 {
        // Conversation pages are virtualized; scrolling is needed before the image toolbar can
        // mount, but it must remain bounded while the page hydrates.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            eval(ws, "window.scrollTo(0, document.body.scrollHeight)"),
        )
        .await;
        let image =
            match tokio::time::timeout(Duration::from_secs(2), generated_image_point(ws)).await {
                Ok(Ok(point)) => point,
                Ok(Err(Error::Timeout(_))) | Err(_) => None,
                Ok(Err(error)) => return Err(error),
            };
        tracing::debug!(found = image.is_some(), "chatgpt image edit target");
        if let Some((x, y)) = image {
            let _ = hover_at(ws, x, y).await;
            sleep(Duration::from_millis(350)).await;
        }
        // Prefer a real coordinate click scoped to the newest generated-image turn. Full-page AX
        // and text fallbacks can stall the renderer or select an older image in the conversation.
        let edit = match tokio::time::timeout(
            Duration::from_secs(2),
            center_of(
                ws,
                r#"(()=>{const turns=[...document.querySelectorAll('[data-message-author-role="assistant"]')]
                    .filter(t=>t.querySelector('img[alt^="Generated image"],button[aria-label^="Generated image"]'));
                    return turns.at(-1)?.querySelector('button[aria-label="Edit image"]')||null})()"#,
            ),
        )
        .await
        {
            Ok(Ok(point)) => point,
            Ok(Err(Error::Timeout(_))) | Err(_) => None,
            Ok(Err(error)) => return Err(error),
        };
        if let Some((x, y)) = edit {
            click_at(ws, x, y).await?;
            sleep(Duration::from_millis(700)).await;
            return Ok(());
        }
        // Some ChatGPT builds reveal the toolbar only after a real image click.
        if let Some((x, y)) = image {
            let _ = click_at(ws, x, y).await;
            sleep(Duration::from_millis(400)).await;
        }
        sleep(Duration::from_secs(1)).await;
    }
    // ChatGPT can virtualize every previous message while keeping the authenticated composer.
    // In that shell the edit button does not exist; a same-conversation instruction still carries
    // the generated image context and is preferable to failing before submission.
    tracing::debug!("chatgpt image edit modal unavailable; using conversation follow-up");
    Ok(())
}

/// Return the newest visible generated image, excluding user uploads in the same conversation.
async fn generated_image_point(ws: &mut Ws) -> Result<Option<(f64, f64)>> {
    center_of(
        ws,
        r#"(()=>{const turns=[...document.querySelectorAll('[data-message-author-role="assistant"]')]
            .filter(t=>t.querySelector('img[alt^="Generated image"],button[aria-label^="Generated image"]'));
            const nodes=[...(turns.at(-1)?.querySelectorAll('img[alt^="Generated image"],button[aria-label^="Generated image"]')||[])]
                .filter(e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0});
            const image=nodes.at(-1);const target=image?.closest('button')||image;
            target?.scrollIntoView({block:'center'});return target})()"#,
    )
    .await
}

fn cdp_cookies(cookies: &[Cookie]) -> Vec<Value> {
    cookies
        .iter()
        .map(|c| {
            // `__Host-` cookies are host-only by definition: Chrome rejects a CDP cookie
            // carrying Domain (even when the captured cookie's host is chatgpt.com).
            let mut v = json!({
                "name": c.name, "value": c.value,
                "path": c.path, "secure": c.secure, "httpOnly": c.http_only,
            });
            if !c.name.starts_with("__Host-") {
                v["domain"] = json!(c.domain);
            } else {
                // CDP needs a URL when Domain is omitted; otherwise a host-only cookie is
                // rejected against the initial about:blank target and auth silently disappears.
                v["url"] = json!("https://chatgpt.com/");
            }
            if c.expires > 0.0 {
                v["expires"] = json!(c.expires);
            }
            v
        })
        .collect()
}

/// Attach local files to the composer over CDP (`DOM.setFileInputFiles` on the hidden file input),
/// then wait for the upload to settle — ChatGPT rejects a send while an attachment is still uploading.
async fn attach_file(ws: &mut Ws, files: &[PathBuf]) -> Result<()> {
    let abs: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    cmd(ws, "DOM.enable", json!({})).await?;
    let doc = cmd(ws, "DOM.getDocument", json!({"depth": 0})).await?;
    let root = doc
        .pointer("/root/nodeId")
        .and_then(|x| x.as_i64())
        .ok_or(Error::BadResponse("chatgpt_web: no document"))?;
    let q = cmd(
        ws,
        "DOM.querySelector",
        json!({"nodeId": root, "selector": "input[type=file]"}),
    )
    .await?;
    let node = q.get("nodeId").and_then(|x| x.as_i64()).unwrap_or(0);
    if node == 0 {
        return Err(Error::BadResponse("chatgpt_web: no file input in composer"));
    }
    cmd(
        ws,
        "DOM.setFileInputFiles",
        json!({"files": abs, "nodeId": node}),
    )
    .await?;
    // The send button stays disabled until the attachment finishes uploading; since the prompt text
    // is typed afterwards, an enabled send button is a clean "upload done" signal.
    let ready = format!(
        "(()=>{{{SEND_BUTTON_JS}return !!b&&!b.disabled&&b.getAttribute('aria-disabled')!=='true';}})()"
    );
    if wait_until(ws, &ready, 40).await? {
        Ok(())
    } else {
        Err(Error::Timeout("chatgpt_web: file upload did not complete"))
    }
}

const COMPOSER_SELECTORS: &[&str] = &[
    "[role='dialog'] [contenteditable='true'][role='textbox']",
    "#prompt-textarea",
    "textarea[placeholder*='Chat with ChatGPT']",
    "[contenteditable='true'][role='textbox']",
];

const STOP_SHOWN_JS: &str = r#"[...document.querySelectorAll('[data-testid*=stop],button[aria-label*=Stop]')].some(e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0})"#;

const SEND_BUTTON_JS: &str = r#"const vis=e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0};const pick=root=>[...root.querySelectorAll('[data-testid="send-button"],button[aria-label="Send"]')].find(vis);const b=[...document.querySelectorAll('[role="dialog"]')].filter(vis).reverse().map(pick).find(Boolean)||pick(document);"#;

fn prompt_text_needle(query: &str) -> String {
    let token = query
        .split_whitespace()
        .rev()
        .find(|w| w.chars().any(char::is_alphanumeric))
        .or_else(|| query.split_whitespace().last())
        .unwrap_or("");
    token
        .chars()
        .rev()
        .take(32)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

async fn send_prompt(ws: &mut Ws, query: &str, image: bool, prompt_sent: &mut bool) -> Result<()> {
    // The auth checks pass before the SPA mounts the composer on a cold load.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !focus_editor(ws).await? {
        if Instant::now() >= deadline {
            return Err(Error::BadResponse("chatgpt_web: composer not found"));
        }
        sleep(Duration::from_millis(200)).await;
    }
    cmd(ws, "Input.insertText", json!({"text": query})).await?;
    let mut typed = Instant::now();
    // Enter is dropped until Send enables, which lags the text and a just-picked tool. Without
    // a Send button to read (renamed or localized), keep the old fixed delay.
    let needle = serde_json::to_string(&prompt_text_needle(query))?;
    let ed_sel = serde_json::to_string(&COMPOSER_SELECTORS.join(","))?;
    let send = format!(
        r#"(()=>{{{SEND_BUTTON_JS}const all=[...document.querySelectorAll({ed_sel})].filter(vis);if(all.length&&!all.some(e=>('value' in e?e.value:e.innerText||'').trim()))return 'lost';if(!b)return 'none';if(b.disabled||b.getAttribute('aria-disabled')==='true')return 'wait';const needle={needle};if(!needle)return 'ready';const dlgs=[...document.querySelectorAll('[role="dialog"]')].filter(vis).reverse();const act=document.activeElement;const ed=dlgs.map(d=>[...d.querySelectorAll({ed_sel})].find(vis)).find(Boolean)||(act&&act.matches&&act.matches('textarea,[contenteditable="true"],[role="textbox"]')&&vis(act)?act:null)||[...document.querySelectorAll({ed_sel})].find(vis);if(!ed)return 'ready';const txt='value' in ed?(ed.value||''):(ed.innerText||ed.textContent||'');return txt.includes(needle)?'ready':'wait';}})()"#
    );
    let delay = Duration::from_millis(if image { 800 } else { 500 });
    let mut cap = Duration::from_secs(3);
    let mut started = Instant::now();
    let mut saw_disabled = false;
    let mut retypes = 0;
    while let Some(rem) = cap.checked_sub(started.elapsed()) {
        if rem < MIN_EVAL_WAIT {
            break;
        }
        let state = match eval_within(ws, &send, rem).await {
            Ok(v) => v.as_str().map(str::to_owned),
            Err(Error::Timeout(_) | Error::BadResponse("cdp context lost")) => None,
            Err(e) => return Err(e),
        };
        match state.as_deref() {
            Some("ready") => {
                // Send enabled before typing (an upload) says nothing about the typed text.
                if !saw_disabled {
                    sleep(Duration::from_millis(150)).await;
                }
                break;
            }
            Some("wait") => saw_disabled = true,
            Some("none") => cap = delay,
            // A hydrating page replaces the composer, and the typed text goes with it.
            Some("lost") if retypes < 3 && typed.elapsed() >= Duration::from_millis(200) => {
                retypes += 1;
                if focus_editor(ws).await? {
                    cmd(ws, "Input.insertText", json!({"text": query})).await?;
                }
                typed = Instant::now();
                started = typed;
            }
            _ => {}
        }
        let Some(rem) = cap.checked_sub(started.elapsed()) else {
            break;
        };
        sleep(rem.min(Duration::from_millis(50))).await;
    }
    *prompt_sent = true;
    press_enter(ws).await?;
    // An image submission can wedge the renderer, so nothing may be asked of the page here.
    if image || confirm_send(ws, query, &ed_sel).await? {
        return Ok(());
    }
    *prompt_sent = false;
    Err(Error::BadResponse("chatgpt_web: prompt was not sent"))
}

async fn press_enter(ws: &mut Ws) -> Result<()> {
    for kind in ["rawKeyDown", "keyUp"] {
        cmd(
            ws,
            "Input.dispatchKeyEvent",
            json!({
                "type": kind,
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13,
            }),
        )
        .await?;
    }
    Ok(())
}

/// The page drops Enter while it is busy, and loses the text when it replaces the composer.
async fn confirm_send(ws: &mut Ws, query: &str, ed_sel: &str) -> Result<bool> {
    let tail = query.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
    let skip = tail.trim().chars().count().saturating_sub(60);
    let tail: String = tail.trim().chars().skip(skip).collect();
    let tail = serde_json::to_string(&tail)?;
    // [the page shows the turn, the composer still holds text]
    let page = format!(
        r#"(()=>{{const vis=e=>{{const r=e.getBoundingClientRect();return r.width>0&&r.height>0}};const ed=[...document.querySelectorAll({ed_sel})].filter(vis);const held=ed.some(e=>('value' in e?e.value:e.innerText||'').trim());const shown={STOP_SHOWN_JS};window.__fxStop&&=shown;return [shown&&!window.__fxStop||location.pathname.startsWith('/c/local-')||!held&&(document.querySelector('main')||document.body).innerText.includes({tail}),held]}})()"#
    );
    let mut presses = 1;
    let mut retyped = false;
    let mut since = Instant::now();
    loop {
        let state = eval_within(ws, &page, Duration::from_secs(2)).await;
        let state = state.unwrap_or(Value::Null);
        match ws.sent {
            Some(true) => return Ok(true),
            Some(false) => {
                return Err(Error::BadResponse(
                    "chatgpt_web: could not change the request",
                ))
            }
            None => {}
        }
        let waited = since.elapsed();
        if state[0] == true {
            if ws.turn.is_none() {
                return Ok(true);
            }
            // The request to change can still follow. Without it the turn ran on other settings.
            if waited >= Duration::from_secs(20) {
                tracing::warn!("chatgpt turn left the page unseen");
                return match ws.turn.as_ref().and_then(|turn| turn.model.as_ref()) {
                    Some(_) => Err(Error::BadResponse("chatgpt_web: could not set the model")),
                    None => Ok(true),
                };
            }
        } else if state[1] == true && waited >= Duration::from_secs(2) {
            if presses == 4 {
                return Ok(false);
            }
            presses += 1;
            press_enter(ws).await?;
            since = Instant::now();
        } else if state[1] == false && waited >= Duration::from_secs(5) {
            if retyped || !focus_editor(ws).await? {
                return Ok(false);
            }
            retyped = true;
            cmd(ws, "Input.insertText", json!({ "text": query })).await?;
            since = Instant::now();
        } else if waited >= Duration::from_secs(20) {
            return Ok(false);
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn composer_backend_node(tree: &Value) -> Option<i64> {
    tree.get("nodes")?.as_array()?.iter().find_map(|node| {
        let role = node
            .get("role")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = node
            .get("name")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        (role.eq_ignore_ascii_case("textbox")
            && ["chat with chatgpt", "ask chatgpt"]
                .iter()
                .any(|label| name.to_ascii_lowercase().contains(label)))
        .then(|| node.get("backendDOMNodeId").and_then(Value::as_i64))
        .flatten()
    })
}

async fn focus_editor(ws: &mut Ws) -> Result<bool> {
    for selector in COMPOSER_SELECTORS {
        let selector =
            serde_json::to_string(selector).unwrap_or_else(|_| "\"#prompt-textarea\"".into());
        let expr = format!("(()=>{{const e=[...document.querySelectorAll({selector})].find(e=>{{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&&!e.disabled}});if(!e)return false;e.focus();return true;}})()");
        match eval_within(ws, &expr, Duration::from_secs(3)).await {
            Ok(value) if value.as_bool() == Some(true) => return Ok(true),
            Ok(_) | Err(Error::Timeout(_) | Error::BadResponse("cdp context lost")) => {}
            Err(error) => return Err(error),
        }
    }

    // Hosted Chromium can expose the composer in its accessibility tree while page-side DOM
    // queries miss the React/shadow-root node. Focus the same backend node Chrome exposes to AX.
    let tree = match cmd_on_within(
        ws,
        None,
        "Accessibility.getFullAXTree",
        json!({"interestingOnly": false}),
        Duration::from_secs(3),
    )
    .await
    {
        Ok(tree) => tree,
        Err(Error::Timeout(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(backend) = composer_backend_node(&tree) else {
        return Ok(false);
    };
    match cmd_on_within(
        ws,
        None,
        "DOM.focus",
        json!({"backendNodeId": backend}),
        Duration::from_secs(3),
    )
    .await
    {
        Ok(_) => Ok(true),
        Err(Error::Timeout(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Open the composer "+" menu and click "Deep research". React portals ignore synthetic
/// `.click()`, so we dispatch real CDP mouse events at element centers.
async fn enable_deep_research(ws: &mut Ws) -> Result<()> {
    let on = r#"!!document.querySelector('button[aria-label="Remove Deep research"]')"#;
    let mut menu_found = false;
    for _ in 0..3 {
        let Some((x, y)) =
            ax_exact_point_retry(ws, &["Add files and more", "Add photos and files"], 2).await?
        else {
            continue;
        };
        menu_found = true;
        click_at(ws, x, y).await?;
        // A just-opened menu can drop an item click without any DOM sign, so keep this settle.
        sleep(Duration::from_millis(700)).await;
        if let Some((x, y)) = ax_exact_point_retry(ws, &["Deep research"], 2).await? {
            click_at(ws, x, y).await?;
            wait_until_within(ws, on, 900).await;
            return Ok(());
        }
    }
    Err(Error::BadResponse(if menu_found {
        "chatgpt_web: requested tool not available"
    } else {
        "chatgpt_web: tool menu button not found"
    }))
}

fn ax_text<'a>(node: &'a Value, key: &str) -> &'a str {
    node.get(key)
        .and_then(|value| value.get("value"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn ax_focusable(node: &Value) -> bool {
    node.get("properties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|property| {
            property.get("name").and_then(Value::as_str) == Some("focusable")
                && property.pointer("/value/value").and_then(Value::as_bool) == Some(true)
        })
}

fn ax_parent<'a>(nodes: &'a [Value], node: &Value) -> Option<&'a Value> {
    let id = node.get("parentId")?.as_str()?;
    nodes
        .iter()
        .find(|parent| parent.get("nodeId").and_then(Value::as_str) == Some(id))
}

fn ax_exact_backend(tree: &Value, names: &[&str]) -> Option<i64> {
    let nodes = tree.get("nodes")?.as_array()?;
    for node in nodes {
        if node.get("ignored").and_then(Value::as_bool) == Some(true)
            || !names
                .iter()
                .any(|name| ax_text(node, "name").eq_ignore_ascii_case(name))
        {
            continue;
        }
        let mut hit = node;
        let mut current = node;
        let mut history = false;
        for _ in 0..12 {
            let role = ax_text(current, "role");
            let name = ax_text(current, "name");
            if matches!(role, "navigation" | "list" | "listitem" | "link")
                || ["Chat history", "Sidebar"]
                    .iter()
                    .any(|blocked| name.eq_ignore_ascii_case(blocked))
            {
                history = true;
                break;
            }
            if ax_focusable(current) {
                hit = current;
                break;
            }
            let Some(parent) = ax_parent(nodes, current) else {
                break;
            };
            current = parent;
        }
        if !history {
            if let Some(backend) = hit
                .get("backendDOMNodeId")
                .and_then(Value::as_i64)
                .or_else(|| node.get("backendDOMNodeId").and_then(Value::as_i64))
            {
                return Some(backend);
            }
        }
    }
    None
}

async fn ax_exact_point(ws: &mut Ws, names: &[&str]) -> Result<Option<(f64, f64)>> {
    let tree = cmd(
        ws,
        "Accessibility.getFullAXTree",
        json!({"interestingOnly": false}),
    )
    .await?;
    let Some(backend) = ax_exact_backend(&tree, names) else {
        return Ok(None);
    };
    let model = cmd(ws, "DOM.getBoxModel", json!({"backendNodeId": backend})).await?;
    let Some(quad) = model.pointer("/model/content").and_then(Value::as_array) else {
        return Ok(None);
    };
    let numbers: Vec<f64> = quad.iter().filter_map(Value::as_f64).collect();
    if numbers.len() < 8 {
        return Ok(None);
    }
    let x = (numbers[0] + numbers[2] + numbers[4] + numbers[6]) / 4.0;
    let y = (numbers[1] + numbers[3] + numbers[5] + numbers[7]) / 4.0;
    Ok(Some((x, y)))
}

async fn ax_exact_point_retry(
    ws: &mut Ws,
    names: &[&str],
    attempts: usize,
) -> Result<Option<(f64, f64)>> {
    for _ in 0..attempts {
        match ax_exact_point(ws, names).await {
            Ok(Some(point)) => return Ok(Some(point)),
            // A node found before layout has no box model yet ("cdp error"): retry it too.
            Ok(None)
            | Err(Error::Timeout(_) | Error::BadResponse("cdp error" | "cdp context lost")) => {
                sleep(Duration::from_millis(250)).await
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Center (viewport coords) of the element returned by `find`, or `None` if absent / zero-sized.
async fn center_of(ws: &mut Ws, find: &str) -> Result<Option<(f64, f64)>> {
    let js = format!(
        "(()=>{{const e={find};if(!e)return null;const r=e.getBoundingClientRect();\
         return (r.width>0&&r.height>0)?[r.left+r.width/2,r.top+r.height/2]:null;}})()"
    );
    let value = match eval(ws, &js).await {
        Ok(value) => value,
        // ChatGPT replaces the document while hydrating. A stale DOM context is a miss, not a
        // request failure; the caller will retry against the fresh page.
        Err(Error::BadResponse("cdp error" | "cdp context lost")) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(value
        .as_array()
        .filter(|a| a.len() == 2)
        .map(|a| (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0))))
}

async fn click_at(ws: &mut Ws, x: f64, y: f64) -> Result<()> {
    let down =
        json!({"type":"mousePressed","x":x,"y":y,"button":"left","buttons":1,"clickCount":1});
    let up = json!({"type":"mouseReleased","x":x,"y":y,"button":"left","buttons":0,"clickCount":1});
    cmd(ws, "Input.dispatchMouseEvent", down).await?;
    sleep(Duration::from_millis(80)).await;
    cmd(ws, "Input.dispatchMouseEvent", up).await?;
    Ok(())
}

async fn hover_at(ws: &mut Ws, x: f64, y: f64) -> Result<()> {
    cmd(
        ws,
        "Input.dispatchMouseEvent",
        json!({"type":"mouseMoved","x":x,"y":y}),
    )
    .await?;
    Ok(())
}

/// The model and thinking level `want` names, checked before anything is typed.
async fn resolve_model(ws: &mut Ws, want: &str) -> Result<(String, Option<String>)> {
    let models = match ws.models.take() {
        Some(models) => models,
        None => page_get(ws, chatgpt_web::MODELS_PATH).await?,
    };
    let presets = chatgpt_web::presets(&models);
    ws.models = Some(models);
    let named = chatgpt_web::named_presets(&presets, want)?;
    let account = if named.len() > 1 {
        page_get(ws, "/backend-api/settings/user")
            .await
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let preset = chatgpt_web::closest_preset(&presets, &named, &account);
    Ok((preset.slug.clone(), preset.effort.clone()))
}

/// Why a page read failed. An unmapped error body would parse as an empty conversation.
fn read_error(status: u64, challenged: bool, retry_after: Option<&str>) -> Error {
    match status {
        401 => login_err(),
        429 => Error::rate_limit_after(
            "chatgpt_web: too many requests",
            crate::error::parse_retry_after(retry_after),
        ),
        _ if challenged || status == 0 => Error::BadResponse("chatgpt_web: page read blocked"),
        404 => Error::Provider {
            provider: "chatgpt_web",
            status: 404,
            body: "not found on this account, it may have been deleted".into(),
        },
        _ => Error::Provider {
            provider: "chatgpt_web",
            status: status as u16,
            body: "page read rejected".into(),
        },
    }
}

/// Authenticated GET from inside the page. Cookie-only reads 404 or come back empty, so it carries
/// the page's bearer; Google OAuth sessions can omit one and then fall back to the cookies.
async fn page_get(ws: &mut Ws, path: &str) -> Result<Value> {
    let url = serde_json::to_string(path)?;
    let js = format!(
        r#"(async()=>{{
            const signal=AbortSignal.timeout(8000);
            const mint=async()=>{{
                const r=await fetch('/api/auth/session',{{credentials:'include',signal}});
                if(!r.ok)return true;
                const v=await r.json();
                if(v.accessToken)window.__fxBearer=v.accessToken;
                return !!v.user;
            }};
            const get=()=>{{const t=window.__fxBearer;return fetch({url},{{credentials:'include',cache:'no-store',signal,headers:t?{{Authorization:'Bearer '+t}}:{{}}}});}};
            let live=!!window.__fxBearer||await mint(),r=live&&await get();
            if(r&&(r.status===401||r.status===403)&&(live=await mint()))r=await get();
            if(!live)return JSON.stringify({{status:401}});
            const challenged=r.headers.has('cf-mitigated')||!(r.headers.get('content-type')||'').includes('json');
            return JSON.stringify({{status:r.status,challenged,retry:r.headers.get('retry-after'),body:r.ok?await r.text():''}});
        }})()"#
    );
    let bad = || Error::BadResponse("chatgpt_web: page read failed");
    let text = eval(ws, &js).await?;
    let reply: Value = serde_json::from_str(text.as_str().unwrap_or("")).map_err(|_| bad())?;
    let status = reply["status"].as_u64().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(read_error(
            status,
            reply["challenged"] == true,
            reply["retry"].as_str(),
        ));
    }
    serde_json::from_str(reply["body"].as_str().unwrap_or("")).map_err(|_| bad())
}

async fn get_conversation(ws: &mut Ws, cid: &str) -> Result<Value> {
    // ChatGPT now prefixes web conversation URLs with `WEB:` (/c/WEB:<uuid>); the backend-api
    // conversation endpoint wants the bare id and rejects the prefixed form ("Invalid conversation").
    let cid = normalize_conversation_cid(cid)?;
    let path = format!("/backend-api/conversation/{cid}?include_visually_hidden_messages=true");
    let conv = page_get(ws, &path).await?;
    if !conv["mapping"].is_object() {
        return Err(Error::BadResponse("chatgpt_web: conversation"));
    }
    Ok(conv)
}

/// The conversation before a send. Sending without it could pass an old answer off as the new one,
/// so a rate-limited read is retried and a reply still being written is waited for.
async fn settled_conversation(ws: &mut Ws, cid: &str, wait: Duration) -> Result<Value> {
    let deadline = Instant::now() + wait;
    loop {
        let read = get_conversation(ws, cid).await;
        let settled = match &read {
            // 3 is a running turn; finished research and images keep a 4.
            Ok(conv) => {
                conv["async_status"].as_u64().is_none_or(|s| s >= 4)
                    && !chatgpt_web::in_progress(conv)
            }
            Err(e) => matches!(e, Error::Provider { .. }),
        };
        if settled {
            return read;
        }
        if Instant::now() >= deadline {
            // Not a rate limit: that would pause the account's other chats too.
            return read.and(Err(Error::Provider {
                provider: "chatgpt_web",
                status: 400,
                body: "the previous reply is still running; try again in 15 seconds".into(),
            }));
        }
        sleep(Duration::from_millis(1500)).await;
    }
}

async fn is_logged_in(ws: &mut Ws) -> Result<bool> {
    // A broken/stalled auth service must become a provider error, not hold the CDP socket
    // forever. Runtime.evaluate has its own transport timeout, but an explicit browser-side
    // abort gives ChatGPT's page a chance to unwind the promise cleanly.
    let js = r#"(async()=>{try{const r=await fetch('/api/auth/session',{credentials:'include',signal:AbortSignal.timeout(8000)});if(r.headers.has('cf-mitigated')||!(r.headers.get('content-type')||'').includes('json'))return null;if(r.status===401||r.status===403)return false;if(!r.ok)return null;const v=await r.json();if(v&&v.accessToken)window.__fxBearer=v.accessToken;return !!(v&&v.user);}catch(_){return null;}})()"#;
    // Cloudflare's challenge clears by itself within seconds.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        match eval(ws, js).await {
            // Only a definite answer is a logout; a failed check would bench a live session.
            Ok(v) if v.is_boolean() => return Ok(v.as_bool() == Some(true)),
            Ok(_) | Err(Error::BadResponse("cdp context lost")) => {
                sleep(Duration::from_millis(250)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::BadResponse("chatgpt_web: session check failed"))
}

async fn app_shell_authenticated(ws: &mut Ws) -> Result<bool> {
    let js = r#"(()=>{const visible=e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0};return ![...document.querySelectorAll('[data-testid="login-button"],[data-testid="signup-button"]')].some(visible)})()"#;
    Ok(eval(ws, js).await?.as_bool().unwrap_or(false))
}

async fn browser_rate_limit(ws: &mut Ws) -> Result<Option<String>> {
    // Prompts, answers and chat titles can hold these words too, so only notices count.
    let js = r#"(()=>{const t=[...document.querySelectorAll('[role=alert],[role=alertdialog],[role=dialog],[data-sonner-toast],[class*=toast],[class*=text-error]')].filter(e=>{const r=e.getBoundingClientRect();return r.width>8&&r.height>8}).map(e=>e.innerText||'').join('\n').toLowerCase();for(const p of ['making requests too quickly','temporarily limited access to your conversations','you\'ve made too many requests','too many requests','please wait a few minutes before trying again','unusual activity'])if(t.includes(p))return p;return null})()"#;
    match eval(ws, js).await {
        Ok(value) => Ok(value
            .as_str()
            .map(|phrase| format!("chatgpt_web: {phrase}; wait before retrying"))),
        // ChatGPT's renderer can be busy during image submission. A diagnostic probe must not
        // abort the request that is already in flight.
        Err(Error::Timeout(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn dismiss_account_picker(ws: &mut Ws) -> Result<()> {
    let selector = r#"(()=>{const root=[...document.querySelectorAll('[role=dialog],body')].find(e=>/Welcome back|Choose an account/i.test(e.innerText||''));if(!root)return null;const e=[...root.querySelectorAll('*')].find(e=>/^[^\n@]+@[^\n@]+$/.test((e.innerText||'').trim()));if(!e)return null;const b=e.closest('button,a,[role=button]')||e.parentElement;const r=b?.getBoundingClientRect();return r&&r.width&&r.height?[r.left+r.width/2,r.top+r.height/2]:null;})()"#;
    if let Some((x, y)) = center_of(ws, selector).await? {
        click_at(ws, x, y).await?;
        sleep(Duration::from_millis(800)).await;
    }
    Ok(())
}

fn without_known_cids(candidates: Vec<String>, known: &[String]) -> Vec<String> {
    candidates
        .into_iter()
        .filter(|cid| !known.iter().any(|old| old.eq_ignore_ascii_case(cid)))
        .collect()
}

fn conversation_list_cids(list: &Value) -> Vec<String> {
    list.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .filter_map(|cid| normalize_conversation_cid(cid).ok())
        .collect()
}

/// Read the authoritative recent-conversation list without touching the submitted page's DOM.
async fn recent_conversation_cids(ws: &mut Ws, known: &[String]) -> Result<Vec<String>> {
    let list = page_get(
        ws,
        "/backend-api/conversations?offset=0&limit=28&order=updated&is_archived=false",
    )
    .await?;
    Ok(without_known_cids(conversation_list_cids(&list), known))
}

/// Id of the chat just started. Another tab can start one at the same moment, so a chat from the
/// recent list counts only when it holds this prompt.
async fn wait_for_cid(ws: &mut Ws, secs: u64, known: &[String], query: &str) -> Result<String> {
    for i in 0..secs {
        if let Some(cid) = page_cid(ws).await {
            return Ok(cid);
        }
        if i % 5 == 4 {
            for cid in recent_conversation_cids(ws, known)
                .await
                .unwrap_or_default()
            {
                if get_conversation(ws, &cid)
                    .await
                    .is_ok_and(|conv| conversation_query_time(&conv, query).is_some())
                {
                    return Ok(cid);
                }
            }
        }
        sleep(Duration::from_secs(1)).await;
    }
    Err(Error::Timeout("chatgpt_web: no conversation id"))
}

/// Return only an image persisted in the conversation that contains this submitted prompt.
/// DOM and network images are useful byte caches, but cannot prove turn ownership.
async fn wait_for_image(
    ws: &mut Ws,
    secs: u64,
    fixed_cid: Option<&str>,
    known_cids: &[String],
    query: &str,
    after: f64,
    baseline_sources: &[String],
) -> Result<(String, String)> {
    let fixed_cid = fixed_cid.map(str::to_owned);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut query_cid = None;
    while Instant::now() < deadline {
        let mut candidates = match &fixed_cid {
            Some(cid) => vec![cid.clone()],
            None => match timeout(
                Duration::from_secs(8),
                recent_conversation_cids(ws, known_cids),
            )
            .await
            {
                Ok(Ok(cids)) => cids,
                _ => Vec::new(),
            },
        };
        if fixed_cid.is_none() {
            if let Some(cid) = page_cid(ws).await {
                if !candidates.contains(&cid) {
                    candidates.insert(0, cid);
                }
            }
        }
        for cid in candidates {
            let conv = match timeout(Duration::from_secs(10), get_conversation(ws, &cid)).await {
                Ok(Ok(conv)) => conv,
                Ok(Err(Error::Provider { status: 404, .. })) => continue,
                _ => break,
            };
            // An older chat with the same prompt holds an older image.
            if conversation_query_time(&conv, query)
                .is_none_or(|at| fixed_cid.is_none() && at < after)
            {
                continue;
            }
            query_cid = Some(cid.clone());
            let Some(source) =
                conversation_image_source_after_query(&conv, query, baseline_sources)
            else {
                break;
            };
            if let Ok(Ok(Some(source))) = timeout(
                Duration::from_secs(10),
                resolve_conversation_image_source(ws, &source, &cid),
            )
            .await
            {
                return Ok((cid, source));
            }
            break;
        }
        // Image generation is asynchronous; poll often enough to catch the estuary PNG
        // before the kickoff budget ends (15s gaps missed a live asset at t≈77s).
        sleep(Duration::from_secs(4)).await;
    }
    // ChatGPT can accept the prompt and still take longer than one hosted HTTP budget to
    // persist the conversation. Hand back a poll session (empty cid if the thread is not
    // listed yet) so the router never failovers and duplicates the generation.
    if let Some(cid) = query_cid.or(fixed_cid.filter(|cid| !cid.is_empty())) {
        return Ok((cid, String::new()));
    }
    tracing::warn!("chatgpt image conversation not yet listed; parking on poll session");
    Ok((String::new(), String::new()))
}

async fn kickoff_image(
    ws: &mut Ws,
    secs: u64,
    cid: &str,
    known_cids: &[String],
    query: &str,
    baseline_sources: &[String],
) -> Result<Outcome> {
    tracing::debug!("chatgpt waiting for generated image");
    // An equal prompt from before is another call's. The margin covers a clock that runs fast.
    let after = (chrono::Utc::now().timestamp() - 300) as f64;
    let (image_cid, src) = wait_for_image(
        ws,
        secs,
        (!cid.is_empty()).then_some(cid),
        known_cids,
        query,
        after,
        baseline_sources,
    )
    .await?;
    if src.is_empty() {
        // No request and no new chat: the page dropped the prompt. The router retries a 503.
        if ws.sent.is_none() && image_cid == cid {
            return Err(Error::Provider {
                provider: "chatgpt_web",
                status: 503,
                body: "prompt was not sent".into(),
            });
        }
        // Submitted and accepted, but the render outlived this request: park the fetch on an
        // `img|poll|` session instead of erroring so the router never re-submits the prompt
        // (failover to a second account duplicated generations before this contract).
        return fetch_polled_image(ws, image_cid, query, after, 1, 0).await;
    }
    tracing::debug!("chatgpt generated image found");
    let mut out = Outcome::new(String::new(), 1);
    out.image = Some(fetch_image(ws, &src).await?);
    out.session = Some(image_cid);
    Ok(out)
}

/// Fetch the result of an image generation that outlived its kickoff request. Matches the stored
/// submitted prompt, so a same-conversation edit cannot bind the response to an older turn.
async fn fetch_polled_image(
    ws: &mut Ws,
    cid: String,
    query: &str,
    after: f64,
    cost: i64,
    secs: u64,
) -> Result<Outcome> {
    let (image_cid, src) = wait_for_image(
        ws,
        secs,
        (!cid.is_empty()).then_some(cid.as_str()),
        &[],
        query,
        after,
        &[],
    )
    .await?;
    if src.is_empty() {
        let mut out = Outcome::new(
            "Image is still generating. Call create_image again with this session to fetch it when ready."
                .into(),
            cost,
        );
        let park = if image_cid.is_empty() { cid } else { image_cid };
        out.session = Some(format!("img|poll|{park}|{}|{after}", percent_encode(query)));
        return Ok(out);
    }
    tracing::debug!("chatgpt generated image found");
    let mut out = Outcome::new(String::new(), cost.max(1));
    out.image = Some(fetch_image(ws, &src).await?);
    out.session = Some(image_cid);
    Ok(out)
}

fn trusted_estuary_source(source: &str) -> bool {
    fn relative(source: &str) -> bool {
        source
            .strip_prefix("/backend-api/estuary/content")
            .is_some_and(|suffix| {
                suffix.is_empty() || suffix.starts_with('/') || suffix.starts_with('?')
            })
    }
    relative(source)
        || source
            .strip_prefix("https://chatgpt.com")
            .is_some_and(relative)
}

fn sediment_file(source: &str) -> Option<&str> {
    let file = source.strip_prefix("sediment://")?;
    (file.len() > "file_".len()
        && file.starts_with("file_")
        && file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(file)
}

fn conversation_image_sources_after(conv: &Value, after: f64) -> Vec<String> {
    fn walk(v: &Value, image_gen: bool, create_time: f64, out: &mut Vec<(f64, String)>) {
        match v {
            Value::String(s) if trusted_estuary_source(s) => {
                out.push((create_time, s.clone()));
            }
            Value::String(s) if image_gen && sediment_file(s).is_some() => {
                out.push((create_time, s.clone()));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, image_gen, create_time, out)),
            Value::Object(o) => o
                .values()
                .for_each(|x| walk(x, image_gen, create_time, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    let messages: Vec<&Value> = conv
        .get("mapping")
        .and_then(Value::as_object)
        .map(|mapping| {
            mapping
                .values()
                .filter_map(|node| node.get("message"))
                .filter(|message| !message.is_null())
                .collect()
        })
        .unwrap_or_default();
    if messages.is_empty() && after == f64::NEG_INFINITY {
        // Keep parsing older conversation shapes that do not expose a mapping.
        walk(conv, false, 0.0, &mut found);
    } else {
        for message in messages {
            let create_time = message
                .get("create_time")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if create_time < after
                || message.pointer("/author/role").and_then(Value::as_str) == Some("user")
            {
                continue;
            }
            let image_gen = message
                .pointer("/metadata/notification_channel_id")
                .and_then(Value::as_str)
                == Some("image_gen")
                || message
                    .pointer("/metadata/permissions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|permission| {
                        permission
                            .get("notification_channel_id")
                            .and_then(Value::as_str)
                            == Some("image_gen")
                    })
                // Current image tool turns dropped the channel id; the part keeps its generation metadata.
                || message
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|part| part.pointer("/metadata/dalle").is_some_and(|d| !d.is_null()));
            walk(message, image_gen, create_time, &mut found);
        }
    }
    found.sort_by(|(ta, sa), (tb, sb)| ta.total_cmp(tb).then_with(|| sa.cmp(sb)));
    let mut out = Vec::new();
    for (_, source) in found {
        if !out.iter().any(|old| old == &source) {
            out.push(source);
        }
    }
    out
}

fn conversation_image_sources(conv: &Value) -> Vec<String> {
    conversation_image_sources_after(conv, f64::NEG_INFINITY)
}

fn stored_query_matches(stored: &str, query: &str) -> bool {
    const IMAGE_WRAP: &str = "Generate an image from this request:\n";
    let stored = stored.trim();
    let query = query.trim();
    if stored.is_empty() || query.is_empty() {
        return false;
    }
    if stored == query {
        return true;
    }
    query
        .strip_prefix(IMAGE_WRAP)
        .is_some_and(|inner| inner.trim() == stored)
        || stored
            .strip_prefix(IMAGE_WRAP)
            .is_some_and(|inner| inner.trim() == query)
}

fn conversation_query_time(conv: &Value, query: &str) -> Option<f64> {
    conv.get("mapping")?
        .as_object()?
        .values()
        .filter_map(|node| node.get("message"))
        .filter(|message| {
            message.pointer("/author/role").and_then(Value::as_str) == Some("user")
                && message
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        stored_query_matches(
                            &parts
                                .iter()
                                .filter_map(|part| {
                                    part.as_str()
                                        .or_else(|| part.get("text").and_then(Value::as_str))
                                })
                                .collect::<String>(),
                            query,
                        )
                    })
        })
        .filter_map(|message| message.get("create_time").and_then(Value::as_f64))
        .max_by(f64::total_cmp)
}

fn conversation_image_source_after_query(
    conv: &Value,
    query: &str,
    baseline_sources: &[String],
) -> Option<String> {
    let query_time = conversation_query_time(conv, query)?;
    conversation_image_sources_after(conv, query_time)
        .into_iter()
        .rev()
        .find(|source| !baseline_sources.iter().any(|old| old == source))
}

fn sediment_download_url(source: &str, cid: &str) -> Option<String> {
    let file = sediment_file(source)?;
    let cid = normalize_conversation_cid(cid).ok()?;
    Some(format!(
        "/backend-api/files/download/{file}?conversation_id={cid}&inline=false&download_intent=false"
    ))
}

async fn resolve_conversation_image_source(
    ws: &mut Ws,
    source: &str,
    cid: &str,
) -> Result<Option<String>> {
    if trusted_estuary_source(source) {
        return Ok(Some(source.to_string()));
    }
    let Some(download_path) = sediment_download_url(source, cid) else {
        return Ok(None);
    };
    let path = serde_json::to_string(&download_path).unwrap_or_default();
    let js = format!(
        r#"(async()=>{{
            const u={path};
            const signal=AbortSignal.timeout(8000);
            let r=await fetch(u,{{credentials:'include',signal}});
            if(!r.ok){{
                const v=await fetch('/api/auth/session',{{credentials:'include',signal}}).then(x=>x.json()).catch(()=>({{}}));
                if(v.accessToken)r=await fetch(u,{{credentials:'include',signal,headers:{{Authorization:'Bearer '+v.accessToken}}}});
            }}
            if(!r.ok)return null;
            const v=await r.json().catch(()=>null);
            return v&&typeof v.download_url==='string'&&v.download_url?v.download_url:null;
        }})()"#
    );
    Ok(eval(ws, &js)
        .await?
        .as_str()
        .filter(|url| !url.is_empty())
        .map(str::to_owned))
}

/// Fetch the rendered image inside the page (its session cookies satisfy the gate) and split the
/// resulting `data:<mime>;base64,<data>` URL into mime + b64. `eval` already awaits the promise.
async fn fetch_image(ws: &mut Ws, src: &str) -> Result<OutImage> {
    tracing::debug!(
        source_kind = image_url_kind(src),
        "chatgpt fetching generated image bytes"
    );
    // Network.getResponseBody reads the exact authenticated response already received by
    // Chromium. This avoids a second fetch, which can hang or be rejected after the signed URL
    // has been consumed by the page.
    if let Some(item) = cdp_image_response(ws, src) {
        if let Ok(body) = cmd(
            ws,
            "Network.getResponseBody",
            json!({"requestId": item.request_id}),
        )
        .await
        {
            if let (Some(data), Some(base64_encoded)) = (
                body.get("body").and_then(Value::as_str),
                body.get("base64Encoded").and_then(Value::as_bool),
            ) {
                if base64_encoded && !data.is_empty() {
                    return Ok(OutImage {
                        mime: if item.mime.is_empty() {
                            "image/png".into()
                        } else {
                            item.mime
                        },
                        b64: data.into(),
                    });
                }
            }
        }
    }
    let s = serde_json::to_string(src).unwrap_or_default();
    // ChatGPT's signed estuary URL can hang on a second fetch even though Chromium has already
    // decoded and displayed the image. Capture the rendered image element first; this stays
    // inside the authenticated browser and does not depend on the CDN request completing again.
    let clip = eval(
        ws,
        &format!(
            r#"(()=>{{const i=[...document.images].find(i=>(i.currentSrc||i.src)==={s});if(!i)return null;const r=i.getBoundingClientRect();return i.complete&&i.naturalWidth>0&&r.width>0&&r.height>0?{{x:r.left,y:r.top,width:r.width,height:r.height,scale:1}}:null;}})()"#
        ),
    )
    .await?;
    if !clip.is_null() {
        // Chromium can stop answering captureScreenshot while the image compositor is busy.
        // The authenticated in-page fetch below is an equivalent fallback; a screenshot timeout
        // must not discard a successfully rendered image.
        match cmd(
            ws,
            "Page.captureScreenshot",
            json!({"format":"png","fromSurface":true,"captureBeyondViewport":true,"clip":clip}),
        )
        .await
        {
            Ok(shot) => {
                if let Some(b64) = shot
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(OutImage {
                        mime: "image/png".into(),
                        b64: b64.into(),
                    });
                }
            }
            Err(error) => {
                tracing::warn!(%error, "chatgpt browser screenshot unavailable; using in-page image fetch")
            }
        }
    }
    // If the source came from conversation JSON rather than a mounted image element, load it
    // into a tiny detached Image and read it via canvas. This keeps the request cookie-authenticated
    // and avoids a second CDP screenshot of the busy compositor.
    let js = format!(
        r#"(async()=>{{
            try {{
                const b=await fetch({s},{{credentials:'include',signal:AbortSignal.timeout(12000)}})
                    .then(r=>{{if(!r.ok)throw Error('HTTP '+r.status);return r.blob();}});
                return await new Promise(res=>{{const fr=new FileReader();fr.onload=()=>res(fr.result);fr.onerror=()=>res(null);fr.readAsDataURL(b);}});
            }} catch (_) {{ return null; }}
        }})()"#
    );
    let data = match tokio::time::timeout(Duration::from_secs(15), eval(ws, &js)).await {
        Ok(Ok(value)) => value,
        Ok(Err(Error::Timeout(_))) | Err(_) => Value::Null,
        Ok(Err(error)) => return Err(error),
    };
    if data.as_str().is_none() {
        return Err(Error::BadResponse("chatgpt_web: image bytes unavailable"));
    }
    let (mime, b64) = data
        .as_str()
        .and_then(|u| u.strip_prefix("data:"))
        .and_then(|r| r.split_once(";base64,"))
        .ok_or(Error::BadResponse("chatgpt_web: image bytes"))?;
    Ok(OutImage {
        mime: mime.to_string(),
        b64: b64.to_string(),
    })
}

async fn wait_until(ws: &mut Ws, cond: &str, secs: u64) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match eval(ws, cond).await {
            Ok(value) if value.as_bool() == Some(true) => return Ok(true),
            Ok(_) => {}
            Err(Error::Timeout(_) | Error::BadResponse("cdp context lost")) => {
                tracing::debug!("chatgpt browser wait condition transient error; retrying");
            }
            Err(e) => return Err(e),
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        sleep(left.min(Duration::from_millis(250))).await;
    }
}

const MIN_EVAL_WAIT: Duration = Duration::from_millis(25);

/// Best-effort wait in place of a fixed sleep: returns once `cond` holds or `ms` has passed.
async fn wait_until_within(ws: &mut Ws, cond: &str, ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if left < MIN_EVAL_WAIT {
            return;
        }
        match eval_within(ws, cond, left).await {
            Ok(value) if value.as_bool() == Some(true) => return,
            Ok(_) | Err(Error::Timeout(_) | Error::BadResponse("cdp context lost")) => {}
            Err(_) => return,
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        sleep(rem.min(Duration::from_millis(50))).await;
    }
}

async fn eval(ws: &mut Ws, expr: &str) -> Result<Value> {
    eval_within(ws, expr, CDP_COMMAND_WAIT).await
}

async fn eval_within(ws: &mut Ws, expr: &str, wait: Duration) -> Result<Value> {
    let r = cmd_on_within(
        ws,
        None,
        "Runtime.evaluate",
        json!({ "expression": expr, "awaitPromise": true, "returnByValue": true }),
        wait,
    )
    .await?;
    Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

async fn cmd(ws: &mut Ws, method: &str, params: Value) -> Result<Value> {
    cmd_on(ws, None, method, params).await
}

static CDP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct CdpImageResponse {
    request_id: String,
    url: String,
    mime: String,
    finished: bool,
}

fn image_url_kind(url: &str) -> &'static str {
    if url.contains("/estuary/content") {
        "estuary"
    } else if url.contains("/backend-api/files") {
        "file"
    } else if url.contains("/dalle") {
        "dalle"
    } else if url.starts_with("data:image/") {
        "data"
    } else {
        "other"
    }
}

/// A turn being sent. Nothing else posts to these paths.
fn is_turn(request: &Value) -> bool {
    request["method"] == "POST"
        && request["url"].as_str().is_some_and(|url| {
            let path = url.split('?').next().unwrap_or_default();
            path.contains("/backend-api/") && path.ends_with("/conversation")
        })
}

fn rewrite_turn(body: &[u8], turn: &Turn) -> Option<Vec<u8>> {
    let mut req: Value = serde_json::from_slice(body).ok()?;
    let fields = req.as_object_mut()?;
    if let Some((slug, effort)) = &turn.model {
        fields.insert("model".into(), json!(slug));
        match effort {
            Some(effort) => fields.insert("thinking_effort".into(), json!(effort)),
            None => fields.remove("thinking_effort"),
        };
        if let Some(picked) = fields
            .get_mut("model_selection")
            .and_then(Value::as_object_mut)
        {
            picked.insert("model".into(), json!(slug));
            picked.insert("thinking_effort".into(), json!(effort));
        }
    }
    if turn.search {
        fields.insert("system_hints".into(), json!(["search"]));
        let messages = fields.get_mut("messages").and_then(Value::as_array_mut);
        for message in messages.into_iter().flatten() {
            message["metadata"]["system_hints"] = json!(["search"]);
        }
    }
    serde_json::to_vec(&req).ok()
}

/// Long bodies come only as base64 entries.
fn post_body(request: &Value) -> Vec<u8> {
    let entries = request["postDataEntries"].as_array();
    let chunks: Option<Vec<Vec<u8>>> = entries.and_then(|entries| {
        let bytes = entries.iter().map(|entry| entry["bytes"].as_str());
        bytes.map(|b| BASE64.decode(b?).ok()).collect()
    });
    match chunks {
        Some(chunks) if !chunks.is_empty() => chunks.concat(),
        _ => request["postData"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
    }
}

/// A paused request goes on only when it is answered here.
async fn on_cdp_event(ws: &mut Ws, msg: &Value) -> Result<()> {
    let params = &msg["params"];
    let request = &params["request"];
    match msg["method"].as_str() {
        Some("Network.requestWillBeSent") if is_turn(request) && ws.turn.is_none() => {
            ws.sent = Some(true);
        }
        Some("Fetch.requestPaused") => {
            let mut answer = json!({ "requestId": params["requestId"] });
            let mut method = "Fetch.continueRequest";
            if let Some(turn) = ws.turn.as_ref().filter(|_| request["method"] == "POST") {
                let body = rewrite_turn(&post_body(request), turn);
                if is_turn(request) {
                    ws.sent = Some(body.is_some());
                }
                match body {
                    Some(body) => answer["postData"] = json!(BASE64.encode(body)),
                    None if is_turn(request) => {
                        method = "Fetch.failRequest";
                        answer["errorReason"] = json!("Aborted");
                    }
                    None => {}
                }
            }
            send_cdp(ws, None, method, &answer).await?;
        }
        Some("Fetch.authRequired") => {
            // Asked again, the proxy has refused the login.
            let login = ws.proxy_login.take();
            let answer = json!({
                "requestId": params["requestId"],
                "authChallengeResponse": login.unwrap_or(json!({ "response": "CancelAuth" })),
            });
            send_cdp(ws, None, "Fetch.continueWithAuth", &answer).await?;
        }
        Some("Network.responseReceived" | "Network.loadingFinished") => {
            record_cdp_event(&mut ws.images, msg);
        }
        _ => {}
    }
    Ok(())
}

fn record_cdp_event(images: &mut Vec<CdpImageResponse>, msg: &Value) {
    match msg.get("method").and_then(Value::as_str) {
        Some("Network.responseReceived") => {
            let Some(response) = msg.pointer("/params/response") else {
                return;
            };
            let Some(url) = response.get("url").and_then(Value::as_str) else {
                return;
            };
            if url.contains("/backend-api/conversation") || url.contains("/backend-api/files") {
                tracing::debug!(
                    endpoint = image_url_kind(url),
                    "chatgpt browser backend response"
                );
            }
            let mime = response
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !(mime.starts_with("image/")
                || url.contains("/estuary/content")
                || url.contains("/dalle")
                || (url.contains("/backend-api/files") && mime != "application/json"))
            {
                return;
            }
            let Some(request_id) = msg.pointer("/params/requestId").and_then(Value::as_str) else {
                return;
            };
            if !images.iter().any(|item| item.request_id == request_id) {
                tracing::debug!(
                    kind = image_url_kind(url),
                    mime,
                    "chatgpt browser image network response"
                );
                images.push(CdpImageResponse {
                    request_id: request_id.to_string(),
                    url: url.to_string(),
                    mime: mime.to_string(),
                    finished: false,
                });
            }
        }
        Some("Network.loadingFinished") => {
            let Some(request_id) = msg.pointer("/params/requestId").and_then(Value::as_str) else {
                return;
            };
            if let Some(item) = images.iter_mut().find(|item| item.request_id == request_id) {
                item.finished = true;
            }
        }
        _ => {}
    }
}

fn cdp_image_response(ws: &Ws, src: &str) -> Option<CdpImageResponse> {
    ws.images
        .iter()
        .rev()
        .find(|item| item.finished && item.url == src)
        .cloned()
}

fn is_transient_cdp_context_error(msg: &Value) -> bool {
    let text = msg
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = text.to_ascii_lowercase();
    lower.contains("context was destroyed")
        || lower.contains("cannot find context")
        || lower.contains("inspected target navigated")
}

/// Like `cmd` but optionally targets an attached (OOPIF) session by id. Responses carry the same
/// globally-unique `id`, so matching by id works regardless of which session answered.
async fn cmd_on(ws: &mut Ws, sess: Option<&str>, method: &str, params: Value) -> Result<Value> {
    cmd_on_within(ws, sess, method, params, CDP_COMMAND_WAIT).await
}

async fn send_cdp(ws: &mut Ws, sess: Option<&str>, method: &str, params: &Value) -> Result<u64> {
    let id = CDP_ID.fetch_add(1, Ordering::Relaxed);
    let mut frame = json!({ "id": id, "method": method, "params": params });
    if let Some(s) = sess {
        frame["sessionId"] = json!(s);
    }
    // Never abort `ws.send` on a short poll deadline; a partial frame would desync the socket.
    timeout(
        CDP_COMMAND_WAIT,
        ws.sock.send(Message::Text(frame.to_string().into())),
    )
    .await
    .map_err(|_| Error::Timeout("chatgpt_web: cdp command"))??;
    Ok(id)
}

async fn cmd_on_within(
    ws: &mut Ws,
    sess: Option<&str>,
    method: &str,
    params: Value,
    wait: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + wait;
    let id = send_cdp(ws, sess, method, &params).await?;
    let rem = deadline.saturating_duration_since(Instant::now());
    let result = timeout(rem, async {
        while let Some(f) = ws.sock.next().await {
            if let Message::Text(txt) = f? {
                let msg: Value = serde_json::from_str(txt.as_str())?;
                on_cdp_event(ws, &msg).await?;
                if msg["id"].as_u64() == Some(id) {
                    if msg.get("error").is_some() {
                        if is_transient_cdp_context_error(&msg) {
                            tracing::debug!(method, response = %msg, "chatgpt browser CDP context lost during navigation");
                            return Err(Error::BadResponse("cdp context lost"));
                        }
                        tracing::warn!(method, response = %msg, "chatgpt browser CDP returned an error");
                        return Err(Error::BadResponse("cdp error"));
                    }
                    return Ok(msg["result"].clone());
                }
            }
        }
        Err(Error::BadResponse("cdp connection closed"))
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            if wait >= CDP_COMMAND_WAIT {
                let detail = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().take(180).collect::<String>());
                tracing::warn!(method, ?detail, "chatgpt browser CDP command timed out");
            }
            Err(Error::Timeout("chatgpt_web: cdp command"))
        }
    }
}

/// Evaluate `expr` inside a specific execution context of an attached session.
async fn eval_ctx(ws: &mut Ws, sess: &str, ctx: i64, expr: &str) -> Result<Value> {
    let r = cmd_on(
        ws,
        Some(sess),
        "Runtime.evaluate",
        json!({ "expression": expr, "contextId": ctx, "returnByValue": true }),
    )
    .await?;
    Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

struct DrPlan {
    text: String,
    start_x: f64,
    start_y: f64,
}

/// The deep-research query words that approve the current plan (anything else is treated as a
/// revised research request).
fn is_start_word(q: &str) -> bool {
    matches!(
        q.trim().to_ascii_lowercase().as_str(),
        "start" | "go" | "run" | "approve" | "yes" | "ok" | ""
    )
}

/// Drop the widget's button/countdown footer, leaving just the plan title + steps.
fn clean_plan(txt: &str) -> String {
    for marker in ["\nEdit\nCancel", "\nEdit\n", "\nPlan starts in"] {
        if let Some(i) = txt.find(marker) {
            return txt[..i].trim().to_string();
        }
    }
    txt.trim().to_string()
}

/// Attach to the deep-research sandbox iframe (a separate cross-origin target) and return its CDP
/// session id, plus the iframe element's top-page offset (to turn in-frame coords into page coords).
async fn dr_sandbox(ws: &mut Ws) -> Result<Option<(String, f64, f64)>> {
    let tgts = cmd(ws, "Target.getTargets", json!({})).await?;
    let tid = tgts
        .pointer("/targetInfos")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
        .find(|ti| {
            ti.get("url")
                .and_then(|x| x.as_str())
                .is_some_and(|u| u.contains("connector_openai_deep_research"))
        })
        .and_then(|ti| {
            ti.get("targetId")
                .and_then(|x| x.as_str())
                .map(String::from)
        });
    let Some(tid) = tid else { return Ok(None) };
    let at = cmd(
        ws,
        "Target.attachToTarget",
        json!({"targetId": tid, "flatten": true}),
    )
    .await?;
    let Some(sid) = at
        .get("sessionId")
        .and_then(|x| x.as_str())
        .map(String::from)
    else {
        return Ok(None);
    };
    let _ = cmd_on(ws, Some(&sid), "Page.enable", json!({})).await;
    let off = eval(ws, r#"(()=>{const f=[...document.querySelectorAll('iframe')].find(f=>/connector_openai_deep_research/.test(f.src));if(!f)return null;const r=f.getBoundingClientRect();return [r.left,r.top];})()"#).await?;
    let (ox, oy) = off
        .as_array()
        .filter(|a| a.len() == 2)
        .map(|a| (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0)))
        .unwrap_or((0.0, 0.0));
    Ok(Some((sid, ox, oy)))
}

/// Find the plan card (rendered in a same-origin child frame of the sandbox) and read its text plus
/// the Start button's page coordinates.
async fn read_dr_plan(ws: &mut Ws, sid: &str, ox: f64, oy: f64) -> Result<Option<DrPlan>> {
    let tree = cmd_on(ws, Some(sid), "Page.getFrameTree", json!({})).await?;
    let mut frames = Vec::new();
    fn collect(f: &Value, out: &mut Vec<String>) {
        if let Some(id) = f.pointer("/frame/id").and_then(|x| x.as_str()) {
            out.push(id.to_string());
        }
        if let Some(ch) = f.get("childFrames").and_then(|x| x.as_array()) {
            ch.iter().for_each(|c| collect(c, out));
        }
    }
    collect(tree.get("frameTree").unwrap_or(&Value::Null), &mut frames);
    for fid in &frames {
        let iw = cmd_on(
            ws,
            Some(sid),
            "Page.createIsolatedWorld",
            json!({"frameId": fid, "worldName": "fx"}),
        )
        .await?;
        let ctx = match iw.pointer("/executionContextId").and_then(|x| x.as_i64()) {
            Some(c) => c,
            None => continue,
        };
        let v = eval_ctx(ws, sid, ctx, r#"JSON.stringify({txt:(document.body.innerText||''),btn:(()=>{const b=[...document.querySelectorAll('button,[role=button]')].find(b=>/^Start/.test((b.textContent||'').trim()));if(!b)return null;const r=b.getBoundingClientRect();return [r.left+r.width/2,r.top+r.height/2];})()})"#).await?;
        let parsed: Value = v
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        if let Some(btn) = parsed.get("btn").and_then(|x| x.as_array()) {
            let bx = btn.first().and_then(|x| x.as_f64()).unwrap_or(0.0);
            let by = btn.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0);
            let txt = parsed.get("txt").and_then(|x| x.as_str()).unwrap_or("");
            return Ok(Some(DrPlan {
                text: clean_plan(txt),
                start_x: ox + bx,
                start_y: oy + by,
            }));
        }
    }
    Ok(None)
}

/// Poll for the deep-research plan card to render (it appears a few seconds after kickoff).
async fn await_dr_plan(ws: &mut Ws) -> Result<Option<DrPlan>> {
    let mut sess: Option<(String, f64, f64)> = None;
    for _ in 0..16 {
        if sess.is_none() {
            sess = dr_sandbox(ws).await.unwrap_or(None);
        }
        if let Some((sid, ox, oy)) = &sess {
            match read_dr_plan(ws, sid, *ox, *oy).await {
                Ok(Some(plan)) => return Ok(Some(plan)),
                Ok(None) => {}
                // The widget reloads its frames while it starts.
                Err(Error::Timeout(_) | Error::BadResponse("cdp error" | "cdp context lost")) => {
                    sess = None;
                }
                Err(err) => return Err(err),
            }
        }
        sleep(Duration::from_secs(3)).await;
    }
    Ok(None)
}

/// Approve a parked plan: click its Start button, then hand back the poll session. Best-effort — if
/// the plan card is gone (already started/expired), the poll still fetches the eventual report.
async fn start_dr_plan(ws: &mut Ws, cid: &str, prompt_sent: &mut bool) -> Result<Outcome> {
    if let Some(plan) = await_dr_plan(ws).await? {
        *prompt_sent = true;
        click_at(ws, plan.start_x, plan.start_y).await?;
        sleep(Duration::from_secs(3)).await;
    }
    let mut out = Outcome::new(
        "Deep research is now running. Call deep_research again with this session to fetch the \
         report when ready (~5-30 min)."
            .into(),
        1,
    );
    out.session = Some(format!("dr|poll|{cid}"));
    Ok(out)
}

fn login_err() -> Error {
    Error::Provider {
        provider: "chatgpt_web",
        status: 401,
        body: format!(
            "not logged in; {}",
            crate::usage::provider_login_hint("chatgpt_web")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        await_dr_plan, ax_exact_backend, browser_rate_limit, chrome_proxy, close_warm, cmd,
        composer_backend_node, confirm_send, conversation_image_source_after_query,
        conversation_image_sources, conversation_list_cids, conversation_lock,
        conversation_query_time, enable_warm_reuse, eval, foreign_img_poll, get_conversation,
        hash_account, is_logged_in, is_transient_cdp_context_error, kickoff_image, launch, limits,
        lock, normalize_conversation_cid, open_tab, page_get, park, parse_img_poll, percent_decode,
        percent_encode, post_body, prompt_text_needle, read_error, reap_orphans, rewrite_turn,
        same_conversation_url, sediment_download_url, settled_conversation, should_retry_fresh,
        stored_query_matches, tab_limit, take_reusable, trim_for_park, trim_parked,
        trusted_estuary_source, wait_for_image, wake_warm, without_known_cids, Browser, Call,
        Capability, Cookie, Error, Proc, Tab, Turn, BASE64, BROWSERS, CHROMES, LAUNCH, LIMITS_WAIT,
        PARKED, PROFILE_PREFIX, STOP_SHOWN_JS,
    };
    use crate::proxy::tests::socks_handshake;
    use base64::Engine;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn a_rewritten_turn_changes_only_the_model_and_tools() {
        let text = "Τι κάνεις; ".repeat(20_000);
        let body = json!({"model": "own", "thinking_effort": "extended", "x": 1,
            "model_selection": {"model": "own", "thinking_effort": "extended"},
            "messages": [{"content": {"parts": [text]}, "metadata": {"a": 1}}]});
        let bytes = body.to_string().into_bytes();
        let entries: Vec<Value> = bytes
            .chunks(65_537)
            .map(|part| json!({"bytes": BASE64.encode(part)}))
            .collect();
        let sent = |turn: &Turn| -> Value {
            let raw = post_body(&json!({"postDataEntries": entries}));
            assert_eq!(raw, bytes);
            serde_json::from_slice(&rewrite_turn(&raw, turn).unwrap()).unwrap()
        };

        let mut want = body.clone();
        want["model"] = json!("fast");
        want.as_object_mut().unwrap().remove("thinking_effort");
        want["model_selection"] = json!({"model": "fast", "thinking_effort": null});
        let model = Some(("fast".into(), None));
        assert_eq!(
            sent(&Turn {
                model,
                search: false
            }),
            want
        );

        let mut want = body.clone();
        want["system_hints"] = json!(["search"]);
        want["messages"][0]["metadata"] = json!({"a": 1, "system_hints": ["search"]});
        assert_eq!(
            sent(&Turn {
                model: None,
                search: true
            }),
            want
        );

        assert!(rewrite_turn(b"", &Turn::default()).is_none());
        assert_eq!(post_body(&json!({"postData": "plain"})), b"plain");
    }

    async fn confirm(state: impl Fn(u32) -> Value + Send + 'static) -> (bool, u32, u32) {
        let presses = Arc::new(AtomicU32::new(0));
        let typed = Arc::new(AtomicU32::new(0));
        let (seen, texts) = (presses.clone(), typed.clone());
        let (mut ws, _) = mock_page(move |req| {
            let value = match req["method"].as_str().unwrap() {
                "Input.dispatchKeyEvent" if req["params"]["type"] == "keyUp" => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Value::Null
                }
                "Input.insertText" => {
                    texts.fetch_add(1, Ordering::SeqCst);
                    Value::Null
                }
                "Runtime.evaluate" => {
                    if req["params"]["expression"]
                        .as_str()
                        .unwrap()
                        .contains("e.focus()")
                    {
                        json!(true)
                    } else {
                        state(seen.load(Ordering::SeqCst) + 10 * texts.load(Ordering::SeqCst))
                    }
                }
                _ => Value::Null,
            };
            json!({"result": {"result": {"value": value}}})
        })
        .await;
        let sent = confirm_send(&mut ws, "hi there", "\"textarea\"").await;
        (
            sent.unwrap(),
            presses.load(Ordering::SeqCst),
            typed.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn a_dropped_enter_is_pressed_again_and_lost_text_is_typed_again() {
        let (accepted, dropped, replaced) = tokio::join!(
            confirm(|_| json!([true, false])),
            confirm(|presses| json!([presses == 2, presses < 2])),
            confirm(|state| match state {
                0 => json!([false, false]),
                10 => json!([false, true]),
                _ => json!([true, false]),
            }),
        );
        assert_eq!(accepted, (true, 0, 0));
        assert_eq!(dropped, (true, 2, 0));
        assert_eq!(replaced, (true, 1, 1));
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn only_a_new_stop_button_proves_the_send() {
        let _pool = POOL.lock().await;
        let bin = crate::web::detect_chromium().unwrap();
        let mut tab = launch(&bin, &[], None, [8; 32]).await.unwrap();
        let ws = &mut tab.ws;
        let html = "<textarea>hi there</textarea><button aria-label=Stop>x</button>";
        let show = format!("document.body.innerHTML={};1", json!(html));
        eval(ws, &show).await.unwrap();
        assert!(confirm_send(ws, "hi there", "\"textarea\"").await.unwrap());
        let mark = format!("window.__fxStop={STOP_SHOWN_JS}");
        assert_eq!(eval(ws, &mark).await.unwrap(), true);
        assert!(!confirm_send(ws, "hi there", "\"textarea\"").await.unwrap());
    }

    #[tokio::test]
    async fn a_running_reply_holds_back_the_next_question() {
        let cid = "6a7ac323-f374-83eb-b93d-9bd32f32923d";
        for (state, holds) in [(3, true), (4, false)] {
            let body = json!({"async_status": state, "mapping": {}}).to_string();
            let page = json!({"status": 200, "body": body}).to_string();
            let (mut ws, _) =
                mock_page(move |_| json!({"result": {"result": {"value": page}}})).await;
            let read = settled_conversation(&mut ws, cid, Duration::ZERO).await;
            let held = matches!(read, Err(Error::Provider { status: 400, .. }));
            assert_eq!(held, holds);
        }
    }

    #[tokio::test]
    async fn a_plan_survives_a_reload_of_its_frame() {
        let mut worlds = 0;
        let (mut ws, _) = mock_page(move |req| {
            let widget = "https://connector_openai_deep_research.example/";
            let result = match req["method"].as_str().unwrap() {
                "Target.getTargets" => json!({"targetInfos": [{"targetId": "t", "url": widget}]}),
                "Target.attachToTarget" => json!({"sessionId": "s"}),
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "f"}}}),
                "Page.createIsolatedWorld" => {
                    worlds += 1;
                    if worlds == 1 {
                        let message = "No frame for given id found";
                        return json!({"error": {"code": -32000, "message": message}});
                    }
                    json!({"executionContextId": 1})
                }
                "Runtime.evaluate" if req["params"]["contextId"].is_number() => {
                    json!({"result": {"value": r#"{"txt":"Plan","btn":[1,2]}"#}})
                }
                _ => json!({}),
            };
            json!({"result": result})
        })
        .await;
        let plan = await_dr_plan(&mut ws).await.unwrap().unwrap();
        assert_eq!(plan.text, "Plan");
    }

    #[tokio::test]
    async fn an_image_poll_stops_at_the_newest_chat_with_its_prompt() {
        let (new, old) = (
            "00000000-0000-4000-8000-00000000000b",
            "00000000-0000-4000-8000-00000000000a",
        );
        let prompt = json!({"author": {"role": "user"}, "create_time": 1.0,
            "content": {"parts": ["a red cat"]}});
        let image = json!({"author": {"role": "tool"}, "create_time": 2.0,
            "content": {"parts": [{"asset_pointer": "sediment://file_00000000old"}]}});
        let (mut ws, _) = mock_page(move |req| {
            let js = req["params"]["expression"].as_str().unwrap_or_default();
            let body = if js.contains("/backend-api/conversations?") {
                json!({"items": [{"id": new}, {"id": old}]})
            } else if js.contains(new) {
                json!({"mapping": {"u": {"message": prompt}}})
            } else if js.contains(old) {
                json!({"mapping": {"u": {"message": prompt}, "i": {"message": image}}})
            } else {
                return json!({"result": {}});
            };
            let reply = json!({"status": 200, "body": body.to_string()}).to_string();
            json!({"result": {"result": {"value": reply}}})
        })
        .await;
        let found = wait_for_image(&mut ws, 1, None, &[], "a red cat", 0.0, &[]).await;
        assert_eq!(found.unwrap(), (new.to_string(), String::new()));
        let found = wait_for_image(&mut ws, 1, None, &[], "a red cat", 1.5, &[]).await;
        assert_eq!(found.unwrap(), (String::new(), String::new()));
    }

    #[tokio::test]
    async fn an_unsent_image_prompt_gets_no_poll_session() {
        let (mut ws, _) = mock_page(|_| json!({"result": {}})).await;
        let unsent = kickoff_image(&mut ws, 0, "", &[], "a red cat", &[]).await;
        assert!(matches!(unsent, Err(Error::Provider { status: 503, .. })));
        ws.sent = Some(true);
        let sent = kickoff_image(&mut ws, 0, "", &[], "a red cat", &[]).await;
        let (cid, query, after) = parse_img_poll(sent.unwrap().session.as_deref())
            .unwrap()
            .unwrap();
        assert_eq!((cid.as_str(), query.as_str()), ("", "a red cat"));
        assert!(after > 1e9);
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn page_checks_tell_notices_and_challenges_apart() {
        let _pool = POOL.lock().await;
        let bin = crate::web::detect_chromium().unwrap();
        let mut tab = launch(&bin, &[], None, [6; 32]).await.unwrap();
        let ws = &mut tab.ws;
        let show = |html: &str| format!("document.body.innerHTML={};1", json!(html));
        let title = "<nav><a>429 Too Many Requests</a></nav><main>unusual activity</main>";
        eval(ws, &show(title)).await.unwrap();
        assert_eq!(browser_rate_limit(ws).await.unwrap(), None);
        let notice = "<div role=alert>You've made too many requests</div>";
        eval(ws, &show(notice)).await.unwrap();
        assert!(browser_rate_limit(ws).await.unwrap().is_some());

        let answers = |first: &str, then: &str| {
            format!("window.n=0;window.fetch=async()=>n++<3?{first}:{then};1",)
        };
        let challenge = "new Response('<html>',{status:403,headers:{'cf-mitigated':'challenge'}})";
        let user = "Response.json({user:{},accessToken:'t'})";
        eval(ws, &answers(challenge, user)).await.unwrap();
        assert!(is_logged_in(ws).await.unwrap());
        let refused = "Response.json({},{status:403})";
        eval(ws, &answers(refused, user)).await.unwrap();
        assert!(!is_logged_in(ws).await.unwrap());
        eval(
            ws,
            &format!("window.__fxBearer='t';{}", answers(challenge, challenge)),
        )
        .await
        .unwrap();
        assert!(matches!(
            page_get(ws, "/x").await,
            Err(Error::BadResponse(_))
        ));
    }

    #[tokio::test]
    async fn chrome_gets_only_proxies_it_can_use() {
        let login = |user: &str, pass: &str| Some((user.to_string(), pass.to_string()));
        for (proxy, server, wanted) in [
            ("socks5h://h:1", "socks5://h:1", None),
            ("http://token@h:1", "http://h:1", login("token", "")),
            ("http://u:p@h:1", "http://h:1", login("u", "p")),
        ] {
            let (url, asked, relay) = chrome_proxy(proxy).await.unwrap();
            assert_eq!((url.as_str(), asked), (server, wanted));
            assert!(relay.is_none());
        }
        let (url, asked, relay) = chrome_proxy("socks5://u:p@h:1").await.unwrap();
        assert!(url.starts_with("http://127.0.0.1:") && relay.is_some());
        assert_ne!(asked, login("u", "p"));
    }

    #[tokio::test]
    async fn a_refused_socks_login_ends_the_call_before_chrome() {
        let _pool = POOL.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("socks5://user:guess@{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                assert!(socks_handshake(&mut sock).await.is_none());
            }
        });
        for proxy in [&proxy, "socks5://user:guess@127.0.0.1:9"] {
            let started = Instant::now();
            let err = limits(&[], Some(proxy)).await.err().unwrap().to_string();
            assert!(err.contains("SOCKS proxy failed"), "{err}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn the_browser_goes_through_a_socks_proxy_with_a_login() {
        let _pool = POOL.lock().await;
        let bin = crate::web::detect_chromium().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("socks5://user:p%40%2541@{}", listener.local_addr().unwrap());
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let seen = hosts.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let host = socks_handshake(&mut sock).await.unwrap();
                lock(&seen).push(host);
            }
        });
        let first = launch(&bin, &[], Some(&proxy), [8; 32]).await.unwrap();
        assert!(lock(&hosts).iter().any(|host| host == "chatgpt.com"));
        let mut second = open_tab(&[], Some(&proxy), [8; 32], &mut true)
            .await
            .unwrap();
        let page = json!({"url": "https://example.invalid/"});
        cmd(&mut second.ws, "Page.navigate", page).await.unwrap();
        assert!(lock(&hosts).iter().any(|host| host == "example.invalid"));
        let relay = {
            let proc = lock(&first.browser.proc);
            let url = proc.as_ref().unwrap()._relay.as_ref().unwrap().url.clone();
            url.replace("http://", "")
        };
        assert!(tokio::net::TcpStream::connect(&relay).await.is_ok());
        drop((first, second));
        let _ = CHROMES.acquire_many(tab_limit() as u32).await.unwrap();
        assert!(tokio::net::TcpStream::connect(&relay).await.is_err());
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn the_browser_logs_in_to_the_accounts_proxy() {
        let _pool = POOL.lock().await;
        let bin = crate::web::detect_chromium().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://user:pa55@{}", listener.local_addr().unwrap());
        let logins = Arc::new(AtomicU32::new(0));
        let seen = logins.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]).into_owned();
                let login = format!("Proxy-Authorization: Basic {}", BASE64.encode("user:pa55"));
                let reply = if request.contains(&login) {
                    seen.fetch_add(1, Ordering::SeqCst);
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"p\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let first = launch(&bin, &[], Some(&proxy), [7; 32]).await.unwrap();
        let after_launch = logins.load(Ordering::SeqCst);
        assert!(after_launch > 0);
        let mut second = open_tab(&[], Some(&proxy), [7; 32], &mut true)
            .await
            .unwrap();
        let page = json!({"url": "https://example.com/"});
        cmd(&mut second.ws, "Page.navigate", page).await.unwrap();
        assert!(logins.load(Ordering::SeqCst) > after_launch);
        drop(first);
    }

    #[test]
    fn prompt_text_needle_picks_last_alnum_token() {
        assert_eq!(
            prompt_text_needle("Generate an image from this request:\na red apple"),
            "apple"
        );
        assert_eq!(prompt_text_needle("- list item\n---"), "item");
        assert_eq!(prompt_text_needle("   "), "");
        assert_eq!(prompt_text_needle("?"), "?");
        let long = "a".repeat(50);
        assert_eq!(prompt_text_needle(&long).len(), 32);
    }

    #[test]
    fn transient_cdp_context_errors_are_detected() {
        for message in [
            "Execution context was destroyed.",
            "Cannot find context with specified id",
            "Inspected target navigated or closed",
        ] {
            assert!(is_transient_cdp_context_error(
                &serde_json::json!({"error": {"code": -32000, "message": message}})
            ));
        }
        assert!(!is_transient_cdp_context_error(
            &serde_json::json!({"error": {"code": -32602, "message": "Invalid parameters"}})
        ));
    }

    #[test]
    fn failed_page_reads_keep_their_meaning() {
        assert!(matches!(
            read_error(401, false, None),
            Error::Provider { status: 401, .. }
        ));
        assert!(matches!(
            read_error(404, false, None),
            Error::Provider { status: 404, .. }
        ));
        assert!(matches!(
            read_error(429, false, Some("7")),
            Error::RateLimit { retry_after: Some(d), .. } if d == Duration::from_secs(7)
        ));
        assert!(matches!(read_error(403, true, None), Error::BadResponse(_)));
        assert!(matches!(
            read_error(403, false, None),
            Error::Provider { status: 403, .. }
        ));
    }

    async fn mock_page(
        mut reply: impl FnMut(&Value) -> Value + Send + 'static,
    ) -> (super::Ws, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let req: Value = serde_json::from_str(txt.as_str()).unwrap();
                let mut out = reply(&req);
                out["id"] = req["id"].clone();
                let _ = ws.send(Message::Text(out.to_string().into())).await;
            }
        });
        let ws = super::Ws::connect(&format!("ws://{addr}")).await.unwrap();
        (ws, server)
    }

    #[tokio::test]
    async fn an_error_body_is_not_an_empty_conversation() {
        let cid = "6a7ac323-f374-83eb-b93d-9bd32f32923d";
        for (page, ok) in [
            (
                json!({"status": 429, "body": "{\"detail\":\"Too many requests\"}"}),
                false,
            ),
            (
                json!({"status": 200, "body": "{\"detail\":\"Too many requests\"}"}),
                false,
            ),
            (json!({"status": 200, "body": "{\"mapping\":{}}"}), true),
        ] {
            let (mut ws, _) =
                mock_page(move |_| json!({"result": {"result": {"value": page.to_string()}}}))
                    .await;
            assert_eq!(get_conversation(&mut ws, cid).await.is_ok(), ok);
        }
    }

    #[test]
    fn img_poll_query_round_trips_separators_and_unicode() {
        for query in [
            "A blue square|with text 100% sure",
            "multiline\nprompt: emoji 🖼️",
            "Generate an image from this request:\nplain",
        ] {
            assert_eq!(percent_decode(&percent_encode(query)), query);
        }
        assert!(percent_encode("a|b").find('|').is_none());
    }

    #[test]
    fn img_poll_allows_empty_cid_before_conversation_lists() {
        let query = "Generate an image from this request:\nHOSTED";
        let token = format!("img|poll||{}", percent_encode(query));
        let (cid, got, _) = parse_img_poll(Some(&token)).unwrap().unwrap();
        assert!(cid.is_empty());
        assert_eq!(got, query);
        let cid = "6a7ad1b3-9208-83eb-a59c-a79ff60054d4";
        let token = format!("img|poll|{cid}|{}", percent_encode(query));
        let parsed = parse_img_poll(Some(&token)).unwrap().unwrap();
        assert_eq!(parsed.0, cid);
        assert_eq!(parsed.1, query);
        assert!(parse_img_poll(Some("img|poll|not-a-uuid|q")).is_err());
        assert!(parse_img_poll(Some("dr|poll|abc")).unwrap().is_none());
    }

    #[test]
    fn img_poll_is_foreign_outside_create_image() {
        let poll = Some("img|poll|cid|q");
        assert!(foreign_img_poll(Capability::Search, poll));
        assert!(foreign_img_poll(Capability::DeepResearch, poll));
        assert!(!foreign_img_poll(Capability::Image, poll));
        assert!(!foreign_img_poll(Capability::Search, Some("dr|poll|cid")));
        assert!(!foreign_img_poll(Capability::Search, None));
    }

    #[test]
    fn ax_tool_picker_rejects_sidebar_history() {
        let tree = serde_json::json!({"nodes": [
            {"nodeId":"history","role":{"value":"link"},"name":{"value":"Create image"},"backendDOMNodeId":10},
            {"nodeId":"label","parentId":"row","role":{"value":"generic"},"name":{"value":"Create image"},"backendDOMNodeId":20},
            {"nodeId":"row","parentId":"group","role":{"value":"generic"},"name":{"value":""},"backendDOMNodeId":21,
             "properties":[{"name":"focusable","value":{"value":true}}]},
            {"nodeId":"group","role":{"value":"group"},"name":{"value":""}}
        ]});
        assert_eq!(ax_exact_backend(&tree, &["Create image"]), Some(21));
    }

    #[test]
    fn ax_tree_finds_chatgpt_composer() {
        let tree = serde_json::json!({
            "nodes": [{
                "role": {"value": "textbox"},
                "name": {"value": "chat with chatgpt"},
                "backendDOMNodeId": 42
            }]
        });
        assert_eq!(composer_backend_node(&tree), Some(42));
    }

    #[test]
    fn prefixed_image_prompt_matches_unprefixed_user_turn() {
        assert!(stored_query_matches(
            "orange circle",
            "Generate an image from this request:\norange circle"
        ));
        let conv = serde_json::json!({"mapping": {
            "prompt": {"message": {
                "create_time": 2.0,
                "author": {"role": "user"},
                "content": {"parts": ["orange circle"]}
            }}
        }});
        assert!(conversation_query_time(
            &conv,
            "Generate an image from this request:\norange circle"
        )
        .is_some());
        assert!(!stored_query_matches("orange circle", "circle"));
    }

    #[test]
    fn image_source_must_follow_the_submitted_query() {
        let conv = serde_json::json!({"mapping": {
            "stale": {"message": {
                "create_time": 1.0,
                "author": {"role": "tool"},
                "metadata": {"notification_channel_id": "image_gen"},
                "content": {"parts": [{"asset_pointer": "sediment://file_stale"}]}
            }},
            "prompt": {"message": {
                "create_time": 2.0,
                "author": {"role": "user"},
                "content": {"parts": ["orange circle"]}
            }},
            "fresh": {"message": {
                "create_time": 3.0,
                "author": {"role": "tool"},
                "metadata": {"notification_channel_id": "image_gen"},
                "content": {"parts": [{"asset_pointer": "sediment://file_orange"}]}
            }}
        }});

        assert_eq!(
            conversation_image_source_after_query(&conv, "orange circle", &[]).as_deref(),
            Some("sediment://file_orange")
        );
        assert_eq!(
            conversation_image_source_after_query(&conv, "foreign prompt", &[]),
            None
        );
    }

    #[test]
    fn candidate_baseline_filters_every_preexisting_cid_source() {
        let known = vec!["sidebar-old".into(), "probe-old".into()];
        assert_eq!(
            without_known_cids(
                vec!["SIDEBAR-OLD".into(), "probe-old".into(), "fresh".into()],
                &known,
            ),
            vec!["fresh"]
        );
    }

    #[test]
    fn conversation_list_provides_renderer_independent_candidates() {
        let fresh = "6a7ac323-f374-83eb-b93d-9bd32f32923d";
        let older = "6a7ab8aa-0000-4000-8000-000000000000";
        let list = serde_json::json!({"items": [
            {"id": format!("WEB:{fresh}")},
            {"id": older},
            {"id": "../../malicious"}
        ]});
        assert_eq!(conversation_list_cids(&list), vec![fresh, older]);
    }

    #[test]
    fn conversation_session_accepts_only_a_uuid_with_optional_web_prefix() {
        let cid = "6A7AC323-F374-83EB-B93D-9BD32F32923D";
        assert_eq!(
            normalize_conversation_cid(&format!("WEB:{cid}")).unwrap(),
            cid.to_ascii_lowercase()
        );
        for malicious in [
            "../../api/auth/session",
            "WEB:WEB:6a7ac323-f374-83eb-b93d-9bd32f32923d",
            "6a7ac323-f374-83eb-b93d-9bd32f32923d';alert(1)//",
            "//evil.test/6a7ac323-f374-83eb-b93d-9bd32f32923d",
        ] {
            assert!(normalize_conversation_cid(malicious).is_err());
        }
    }

    #[test]
    fn conversation_image_source_rejects_untrusted_urls() {
        assert!(trusted_estuary_source("/backend-api/estuary/content/file"));
        assert!(trusted_estuary_source(
            "https://chatgpt.com/backend-api/estuary/content/file"
        ));
        for foreign in [
            "https://evil.test/backend-api/estuary/content/file",
            "https://chatgpt.com.evil.test/backend-api/estuary/content/file",
            "//evil.test/backend-api/estuary/content/file",
            "data:text/plain,/backend-api/estuary/content/file",
        ] {
            assert!(!trusted_estuary_source(foreign));
        }

        let conv = serde_json::json!({"parts": [
            "https://evil.test/backend-api/estuary/content/file",
            "//evil.test/backend-api/estuary/content/file",
            "data:text/plain,/backend-api/estuary/content/file",
            "/backend-api/estuary/content/file",
            "https://chatgpt.com/backend-api/estuary/content/file"
        ]});
        assert_eq!(
            conversation_image_sources(&conv),
            vec![
                "/backend-api/estuary/content/file",
                "https://chatgpt.com/backend-api/estuary/content/file"
            ]
        );
    }

    #[test]
    fn sediment_image_source_resolves_to_file_download() {
        let cid = "6a7a71ac-0afc-83eb-ac78-cad9334210e4";
        let source = "sediment://file_00000000119481f4a8f8bdb6105f9dc7";
        let conv = serde_json::json!({
            "mapping": {
                "user-upload": {"message": {
                    "create_time": 1.0,
                    "author": {"role": "user"},
                    "metadata": {"notification_channel_id": "file_upload"},
                    "content": {"parts": [{"asset_pointer": "sediment://file_user"}]}
                }},
                "older-image": {"message": {
                    "create_time": 2.0,
                    "author": {"role": "tool"},
                    "metadata": {"notification_channel_id": "image_gen"},
                    "content": {"parts": [{"asset_pointer": "sediment://file_old"}]}
                }},
                "newer-image": {"message": {
                    "create_time": 3.0,
                    "author": {"role": "tool"},
                    "metadata": {"permissions": [{"notification_channel_id": "image_gen"}]},
                    "content": {"parts": [{"asset_pointer": source}]}
                }},
                "current-image": {"message": {
                    "create_time": 3.5,
                    "author": {"role": "tool"},
                    "metadata": {"image_gen_title": "Apple"},
                    "content": {"parts": [{
                        "asset_pointer": "sediment://file_current",
                        "metadata": {"dalle": {"prompt": "apple"}}
                    }]}
                }},
                "legacy": {"message": {
                    "create_time": 4.0,
                    "author": {"role": "assistant"},
                    "metadata": {},
                    "content": {"parts": ["/backend-api/estuary/content/legacy"]}
                }}
            }
        });

        assert_eq!(
            conversation_image_sources(&conv),
            vec![
                "sediment://file_old",
                source,
                "sediment://file_current",
                "/backend-api/estuary/content/legacy"
            ]
        );
        assert_eq!(
            sediment_download_url(source, cid).as_deref(),
            Some("/backend-api/files/download/file_00000000119481f4a8f8bdb6105f9dc7?conversation_id=6a7a71ac-0afc-83eb-ac78-cad9334210e4&inline=false&download_intent=false")
        );
        assert_eq!(
            sediment_download_url("https://evil.test/image.png", cid),
            None
        );
        assert_eq!(
            sediment_download_url("sediment://file_safe?redirect=evil", cid),
            None
        );
    }

    fn cookie(name: &str, value: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: value.into(),
            domain: "chatgpt.com".into(),
            path: "/".into(),
            expires: 0.0,
            http_only: true,
            secure: true,
            session: false,
        }
    }

    #[test]
    fn account_hash_ignores_cookie_order() {
        let hash = |cookies: &[Cookie]| hash_account(cookies, None);
        let a = hash(&[cookie("a", "1"), cookie("b", "2")]);
        assert_eq!(a, hash(&[cookie("b", "2"), cookie("a", "1")]));
        assert_ne!(a, hash(&[cookie("a", "1"), cookie("b", "3")]));
    }

    #[tokio::test]
    async fn only_an_unsent_prompt_moves_to_a_new_browser() {
        let _pool = POOL.lock().await;
        let provider = |status| Error::Provider {
            provider: "chatgpt_web",
            status,
            body: String::new(),
        };
        let stale = Error::BadResponse("chatgpt_web: warm browser unavailable");
        assert!(!should_retry_fresh(false, &stale));
        let _warm = enable_warm_reuse();
        assert!(should_retry_fresh(false, &stale));
        assert!(should_retry_fresh(false, &provider(401)));
        assert!(!should_retry_fresh(true, &stale));
        assert!(!should_retry_fresh(false, &provider(400)));
        assert!(!should_retry_fresh(false, &Error::rate_limit("429")));
    }

    #[tokio::test]
    async fn a_call_retries_once_and_only_in_time() {
        let _pool = POOL.lock().await;
        let _warm = enable_warm_reuse();
        let stale = || Err::<(Tab, ()), _>(Error::BadResponse("chatgpt_web: warm browser"));
        let start = |wait| Call::start(&[], None, None, wait);
        let mut call = start(Duration::from_secs(9)).await.unwrap();
        assert!(call.settle(stale(), false, true).unwrap().is_none());
        assert!(call.settle(stale(), false, true).is_err());
        drop(call);

        let mut launched = start(Duration::from_secs(9)).await.unwrap();
        launched.may_retry = false;
        assert!(launched.settle(stale(), false, true).is_err());
        drop(launched);

        let mut late = start(Duration::from_millis(50)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(late.settle(stale(), false, true).is_err());
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn a_silent_proxy_ends_a_call_within_its_budget() {
        let _pool = POOL.lock().await;
        let _warm = enable_warm_reuse();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://user:pa55@{}", listener.local_addr().unwrap());
        let started = Instant::now();
        assert!(limits(&[], Some(&proxy)).await.is_err());
        assert!(started.elapsed() < LIMITS_WAIT + Duration::from_secs(1));
    }

    #[test]
    fn same_conversation_url_matches_uuid_and_web_prefix() {
        let cid = "6a7ac323-f374-83eb-b93d-9bd32f32923d";
        assert!(same_conversation_url(
            "https://chatgpt.com/c/6a7ac323-f374-83eb-b93d-9bd32f32923d",
            cid
        ));
        assert!(same_conversation_url(
            "https://chatgpt.com/c/WEB:6A7AC323-F374-83EB-B93D-9BD32F32923D",
            cid
        ));
        assert!(!same_conversation_url("https://chatgpt.com/", cid));
        assert!(!same_conversation_url(
            "https://chatgpt.com/c/00000000-0000-0000-0000-000000000000",
            cid
        ));
    }

    static POOL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[cfg(unix)]
    async fn fake_browser(account: [u8; 32]) -> (Arc<Browser>, PathBuf) {
        let profile =
            std::env::temp_dir().join(format!("{}{:08x}", *PROFILE_PREFIX, rand::random::<u32>()));
        std::fs::create_dir_all(&profile).unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let browser = Arc::new(Browser {
            proc: Mutex::new(Some(Proc {
                child,
                profile: profile.clone(),
                _relay: None,
                _permit: CHROMES.clone().acquire_owned().await.unwrap(),
            })),
            account,
            endpoint: OnceLock::new(),
            broken: AtomicBool::new(false),
        });
        lock(&BROWSERS).push(Arc::downgrade(&browser));
        (browser, profile)
    }

    #[cfg(unix)]
    async fn fake_tab(browser: &Arc<Browser>, session: &str) -> Tab {
        Tab {
            ws: mock_page(|_| json!({"result": {}})).await.0,
            id: session.into(),
            session: Some(session.into()),
            loaded: true,
            asleep: None,
            parked_at: Instant::now(),
            browser: browser.clone(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parked_tabs_serve_their_account_until_they_expire() {
        let _pool = POOL.lock().await;
        let _warm = enable_warm_reuse();
        let idle = Duration::from_millis(400);
        let (account, other) = ([1; 32], [2; 32]);
        let (browser, profile) = fake_browser(account).await;
        park(fake_tab(&browser, "a").await, idle);
        park(fake_tab(&browser, "b").await, idle);
        drop(browser);

        assert!(take_reusable(&other, Some("a")).is_none());
        let tab = take_reusable(&account, Some("b")).unwrap();
        assert_eq!(tab.session.as_deref(), Some("b"));
        drop(tab);
        let tab = take_reusable(&account, Some("unknown")).unwrap();
        assert_eq!(tab.session.as_deref(), Some("a"));
        assert!(take_reusable(&account, None).is_none());
        park(tab, idle);
        assert!(profile.exists());

        let all = CHROMES.available_permits() as u32 + 1;
        let reaped = tokio::time::timeout(Duration::from_secs(5), CHROMES.acquire_many(all));
        drop(reaped.await.unwrap());
        assert!(lock(&PARKED).is_empty());
        assert!(!profile.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_trimmed_tab_makes_way_for_a_launch() {
        let _pool = POOL.lock().await;
        let _warm = enable_warm_reuse();
        let (browser, _) = fake_browser([9; 32]).await;
        let tab = fake_tab(&browser, "a").await;
        let at = tab.parked_at;
        lock(&PARKED).push(tab);
        trim_parked(at).await;
        assert_eq!(lock(&PARKED).len(), 1);
        let _launching = LAUNCH.lock().await;
        drop(browser);
        trim_parked(at).await;
        let freed = CHROMES.acquire_many(tab_limit() as u32);
        let freed = tokio::time::timeout(Duration::from_secs(5), freed).await;
        assert!(freed.is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_closes_a_browser_in_use() {
        let _pool = POOL.lock().await;
        let _warm = enable_warm_reuse();
        let (browser, profile) = fake_browser([3; 32]).await;
        let tab = fake_tab(&browser, "busy").await;
        close_warm().await;
        assert!(!profile.exists());
        assert!(!browser.usable(&[3; 32]));
        drop(tab);
    }

    #[cfg(unix)]
    #[test]
    fn only_profiles_without_an_owner_are_reaped() {
        let dir = std::env::temp_dir().join(format!("fx-reap-{:08x}", rand::random::<u32>()));
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        let profile = |name: String| {
            let path = dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let mine = profile(format!("{}aaaaaaaa", *PROFILE_PREFIX));
        let running = profile(format!(
            "fetchira-chatgpt-p{}-1",
            std::os::unix::process::parent_id()
        ));
        let killed = profile(format!("fetchira-chatgpt-p{}-1", dead.id()));
        let reused_pid = profile(format!("fetchira-chatgpt-p{}-1", std::process::id()));
        let old = profile("fetchira-cgpt-01234567".into());
        let old_in_use = profile("fetchira-cgpt-89abcdef".into());
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
        for path in [&mine, &running, &old, &old_in_use] {
            let handle = std::fs::File::open(path).unwrap();
            handle.set_modified(two_hours_ago).unwrap();
        }
        let browser_on = |profile: &Path| {
            std::process::Command::new("sh")
                .args(["-c", "sleep 30; :"])
                .arg(format!("--user-data-dir={}", profile.display()))
                .spawn()
                .unwrap()
        };
        let mut orphan = browser_on(&killed);
        let mut warm = browser_on(&old_in_use);

        reap_orphans(&dir);

        assert!(!orphan.wait().unwrap().success());
        assert!(warm.try_wait().unwrap().is_none());
        warm.kill().unwrap();
        warm.wait().unwrap();
        for (path, kept) in [
            (&mine, true),
            (&running, true),
            (&old_in_use, true),
            (&killed, false),
            (&reused_pid, false),
            (&old, false),
        ] {
            assert_eq!(path.exists(), kept, "{}", path.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_browser_that_cannot_start_fails_over_quickly() {
        let _pool = POOL.lock().await;
        let started = Instant::now();
        for bin in ["/usr/bin/false", "/nonexistent/chrome"] {
            let res = launch(Path::new(bin), &[], None, [4; 32]).await;
            assert!(matches!(
                res.map(|_| ()),
                Err(Error::Provider { status: 503, .. })
            ));
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn turns_in_one_conversation_share_a_lock() {
        let first = conversation_lock("a");
        assert!(Arc::ptr_eq(&first, &conversation_lock("a")));
        assert!(!Arc::ptr_eq(&first, &conversation_lock("b")));
    }

    #[tokio::test]
    #[ignore = "launches Chrome"]
    async fn tabs_of_one_browser_all_keep_drawing() {
        let _pool = POOL.lock().await;
        let bin = crate::web::detect_chromium().unwrap();
        let first = launch(&bin, &[cookie("sid", "abc")], None, [5; 32])
            .await
            .unwrap();
        let mut tabs = vec![first];
        for _ in 0..2 {
            let mut reused = true;
            let tab = open_tab(&[], None, [5; 32], &mut reused).await.unwrap();
            assert!(reused);
            tabs.push(tab);
        }
        let draws = "new Promise(r=>requestAnimationFrame(()=>r(document.visibilityState)))";
        for tab in &mut tabs {
            assert_eq!(eval(&mut tab.ws, draws).await.unwrap(), "visible");
        }
        let window_id = trim_for_park(&mut tabs[0].ws, false).await;
        assert_eq!(
            eval(&mut tabs[0].ws, "document.visibilityState")
                .await
                .unwrap(),
            "hidden"
        );
        wake_warm(&mut tabs[0].ws, window_id).await.unwrap();
        assert_eq!(eval(&mut tabs[0].ws, draws).await.unwrap(), "visible");
    }

    #[tokio::test]
    async fn trimming_minimizes_and_waking_restores() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let (mut ws, _) = mock_page(move |req| {
            let method = req["method"].as_str().unwrap().to_string();
            let window = method == "Browser.getWindowForTarget";
            lock(&log).push((method, req["params"].clone()));
            json!({"result": if window { json!({"windowId": 42}) } else { json!({}) }})
        })
        .await;
        assert_eq!(trim_for_park(&mut ws, false).await, Some(42));
        let pressure = "Memory.simulatePressureNotification";
        assert!(lock(&seen).iter().all(|(method, _)| method != pressure));
        assert_eq!(trim_for_park(&mut ws, true).await, Some(42));
        assert_eq!(lock(&seen).last().unwrap().0, pressure);

        lock(&seen).clear();
        wake_warm(&mut ws, Some(42)).await.unwrap();
        let seen = lock(&seen);
        assert_eq!(seen[0].1["windowId"], 42);
        assert_eq!(seen[0].1["bounds"]["windowState"], "normal");
        assert_eq!(seen.last().unwrap().1["enabled"], true);
    }

    #[tokio::test]
    async fn wake_warm_fails_when_the_window_stays_minimized() {
        let (mut ws, _) = mock_page(|req| {
            if req["method"] == "Browser.setWindowBounds" {
                json!({"error": {"code": -32000, "message": "no window"}})
            } else {
                json!({"result": {}})
            }
        })
        .await;
        assert!(wake_warm(&mut ws, Some(42)).await.is_err());
    }
}

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Serialize;

use crate::config::{managed_by, resolve_secret, Config, Priority, Reset, Spend};
use crate::error::{Error, Result};
use crate::httptrace;
use crate::mcp::switched_off;
use crate::providers::{
    self, order_for, Capability, FeatureLimit, Input, LiveBalance, LiveLimits, LiveQuota,
    ModelInfo, OutImage, Provider, ProviderKind,
};
use crate::proxy;
use crate::usage::{period_key, DebugLog, LiveRow, RouteLog, RouteRow, Store};
use crate::web;

/// An account's transport; Web keeps the raw cookies for providers that drive a real browser.
pub enum Conn {
    Api(reqwest::Client),
    Web(wreq::Client, Vec<web::Cookie>),
}

pub struct Bucket {
    pub provider: Provider,
    pub conn: Conn,
    pub key: String,
    pub label: String,
    pub quota: i64,
    pub reset: Reset,
    pub dr_quota: i64,
    pub dr_reset: Reset,
    /// The quota came from config, so it caps live limits instead of yielding to them.
    pub pinned: bool,
    pub dr_pinned: bool,
    pub proxy: Option<String>,
}

/// A successful call's answer plus an optional resume token (`provider:<base64-label>:opaque`).
#[derive(Debug)]
pub struct Reply {
    pub text: String,
    pub session: Option<String>,
    pub image: Option<OutImage>,
}

#[derive(Serialize)]
pub struct UsageView {
    pub provider: &'static str,
    pub label: String,
    pub period: String,
    pub quota: i64,
    pub used: i64,
    pub remaining: i64,
    pub exhausted: bool,
    pub proxy: String,
    /// Rolling-window length when the figure comes live from the provider (grok); else `None`.
    pub window_secs: Option<i64>,
    /// Live per-tier tool/model allowances (chatgpt_web), attached to a provider's main view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<LiveLimits>,
    /// Real dollar balance for top-up $ providers (exa/parallel/steel); None for credit providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usd: Option<f64>,
    /// Cached snapshot only: the live figure isn't fetched yet, so the dashboard shows a loader.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// Unix ms when the provider renews the live figure, when it says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    /// Unix ms the live figure was read; our own calls count it down since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
    /// Rate-limited only: no quota to show, so routing uses an effectively unlimited ceiling.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unmetered: bool,
}

type Calls = (i64, Vec<(i64, String, Capability)>);
/// An account the default order places: its rank so far, what is left, its reading and reset.
type Seat<'a> = (&'a Bucket, Rank, i64, Option<LiveRow>, Reset);

pub struct Router {
    buckets: Vec<Bucket>,
    store: Store,
    // User's per-capability provider order (fetchira priority); empty = built-in order.
    priority: Priority,
    // Account label -> default web model from config, applied when a call passes no `model`.
    default_models: HashMap<String, String>,
    // Short-lived provider quota keyed by "{label}|{deep}", so polling doesn't hammer grok.
    live: Mutex<HashMap<String, (Instant, LiveQuota)>>,
    // Per-tier limits by label; HTTP-only misses stay out so a browser snapshot can retry.
    live_limits: Mutex<HashMap<String, (Instant, Option<LiveLimits>)>>,
    // Last balance fetch per label, hit or miss: snapshots re-poll at most every 20s.
    balance: Mutex<HashMap<String, Instant>>,
    // `Some(retention_hours)` records every attempt to the debug log; `None` is disabled.
    debug: Option<i64>,
    spend: Spend,
    // Our calls (unix ms, account, capability) and when counting began, seeded from the route log.
    calls: Mutex<Calls>,
    // Attempt latency per capability and provider: (moving average ms, last sample unix ms).
    latency: Mutex<HashMap<(Capability, ProviderKind), (f64, i64)>>,
    // One exhaustion recheck at a time, so callers don't stampede the balance endpoint.
    recovery_gate: tokio::sync::Mutex<()>,
    // Accounts left out because their proxy couldn't be found just now.
    skipped: usize,
}

// One browser read of the limits serves every caller that waits for it.
static LIMITS_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const LIVE_LIMITS_CACHE: Duration = Duration::from_secs(30);
// A spent reading is trusted this long, so a reset or top-up still gets rechecked.
const SPENT_RECHECK: Duration = Duration::from_secs(3600);
const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
const REJECTED_KEY_COOLDOWN: Duration = Duration::from_secs(300);
// Outlasts the bench, so a dead session or spent balance isn't re-tried first right after it.
const FAILED_DEMOTION: Duration = Duration::from_secs(600);
// A spent one-time grant or a rejected session comes back only with a top-up or a re-login.
const LONG_DEMOTION: Duration = Duration::from_secs(3600);
const HUNG_AGAIN: Duration = Duration::from_secs(15);
// Long enough for the next calls to show whether the page or the provider hung.
const HUNG_DEMOTION: Duration = Duration::from_secs(60);
const LIVE_REFRESH: Duration = Duration::from_secs(60);
// Outlasts the concurrent bounded balance reads plus their writes; also caps a waiter's wait.
const LIVE_READ: Duration = Duration::from_secs(20);
// Long-lived servers re-read API balances this often, so a spent account sees its top-up.
pub const BALANCE_REFRESH: Duration = Duration::from_secs(6 * 3600);
// Older latency samples are dropped, so a slow provider gets retried and measured again.
const LATENCY_WINDOW: i64 = 20 * 60 * 1000;
// The call rate covers the last day, so it follows our use as it changes.
const PACE_WINDOW: i64 = 24 * 3_600_000;
pub const UNMETERED: i64 = 1_000_000_000;

struct ExhaustionRecovery {
    /// A one-shot probe lease is released only after the provider accepts the request.
    probe_until: Option<i64>,
}

/// Frees a `#live` lease whose re-read was dropped mid-flight, so waiters don't sit out its expiry.
struct Lease {
    store: Store,
    label: String,
    until: Option<i64>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let (Some(until), Ok(rt)) = (self.until, tokio::runtime::Handle::try_current()) else {
            return;
        };
        let (store, label) = (self.store.clone(), std::mem::take(&mut self.label));
        rt.spawn(async move {
            let _ = store.release_cooldown(&label, until).await;
        });
    }
}

fn unavailable(cap: Capability, forced: Option<ProviderKind>) -> Error {
    let providers = forced.map_or_else(|| providers::order(cap).to_vec(), |p| vec![p]);
    let names = providers
        .iter()
        .filter(|p| !switched_off(p.as_str()))
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Error::NoCandidate(format!("No provider account is currently available for {}. Supported providers: {}. The owner can add or reconnect a provider in Fetchira settings, or retry after its quota or rate limit resets.", cap.as_str(), names))
}

impl Router {
    pub fn from_parts(buckets: Vec<Bucket>, store: Store) -> Self {
        Self {
            buckets,
            store,
            priority: Priority::default(),
            default_models: HashMap::new(),
            live: Mutex::new(HashMap::new()),
            live_limits: Mutex::new(HashMap::new()),
            balance: Mutex::new(HashMap::new()),
            debug: None,
            spend: Spend::default(),
            calls: Mutex::new((chrono::Utc::now().timestamp_millis(), Vec::new())),
            latency: Mutex::new(HashMap::new()),
            recovery_gate: tokio::sync::Mutex::new(()),
            skipped: 0,
        }
    }

    /// Replace the user priority on a router assembled from parts.
    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    /// Keep the pace and latency the replaced router measured; failures never reach the log.
    pub fn carry_over(&self, old: &Router) {
        if let (Ok(mut mine), Ok(theirs)) = (self.calls.lock(), old.calls.lock()) {
            *mine = theirs.clone();
        }
        if let (Ok(mut mine), Ok(theirs)) = (self.latency.lock(), old.latency.lock()) {
            *mine = theirs.clone();
        }
    }

    /// Accounts a later `build` may bring back.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Web providers with a saved session; `build` skips the session-less accounts.
    pub fn web_providers(&self) -> Vec<ProviderKind> {
        ProviderKind::all()
            .iter()
            .copied()
            .filter(|&k| k.is_web() && self.buckets.iter().any(|b| b.provider.kind == k))
            .collect()
    }

    pub async fn build(mut cfg: Config, store: Store) -> Result<Self> {
        store
            .set_debug_retention(cfg.debug_log.retention_hours)
            .await?;
        cfg.accounts.retain(|a| !switched_off(a.provider.as_str()));
        let debug =
            (cfg.debug_log.enabled && managed_by().is_none() && !crate::config::hosted_worker())
                .then_some(cfg.debug_log.retention_hours);
        let priority = cfg.priority.clone();
        let routes = store.recent_routes(1000).await.unwrap_or_default();
        // The proxy list download blocks the MCP handshake, so only when an assignment is missing.
        let mut needs_pool = false;
        for acc in &cfg.accounts {
            if acc.proxy.as_deref() == Some("pool") && store.proxy_for(&acc.label).await?.is_none()
            {
                needs_pool = true;
                break;
            }
        }
        let pool = if needs_pool {
            // Bounded so a slow/hanging Webshare endpoint can't stall startup.
            let bootstrap = crate::outbound::secure(reqwest::Client::builder())
                .timeout(std::time::Duration::from_secs(8))
                .build()
                .unwrap_or_else(|_| {
                    crate::outbound::secure(reqwest::Client::builder())
                        .build()
                        .expect("HTTP client unavailable")
                });
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                proxy::resolve_pool(&cfg.proxy_pool, &bootstrap),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Above any legit call (exa research is one long POST); only a stalled endpoint trips it.
        let direct = crate::outbound::secure(reqwest::Client::builder())
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| {
                crate::outbound::secure(reqwest::Client::builder())
                    .build()
                    .expect("HTTP client unavailable")
            });
        let mut assigned = store.assignment_count().await? as usize;
        let mut buckets = Vec::with_capacity(cfg.accounts.len());
        let mut default_models = HashMap::new();
        let mut skipped = 0;

        for acc in cfg.accounts {
            let proxy_url = match acc.proxy.as_deref() {
                Some("pool") => {
                    let p = sticky_pool(&store, &acc.label, &pool, &mut assigned).await?;
                    // Going direct would show the account our own address.
                    if p.is_none() && cfg.proxy_pool.webshare_url.is_some() {
                        tracing::warn!(label = %acc.label, "account skipped, the proxy list is unavailable");
                        skipped += 1;
                        continue;
                    }
                    p
                }
                Some(url) => Some(url.to_string()),
                None => None,
            };
            // One unusable proxy must not take every other account down with it.
            let mut skip = |e: Error| {
                tracing::warn!(label = %acc.label, "account skipped, its proxy is unusable: {e}");
                skipped += usize::from(!matches!(e, Error::Config(_)));
            };
            let (conn, key) = if acc.provider.is_web() {
                let Some(raw) = store.load_session(&acc.label).await? else {
                    tracing::warn!(
                        label = %acc.label,
                        "no web session for {}; authenticate this provider account",
                        acc.provider.as_str()
                    );
                    continue;
                };
                let sess = web::parse_session(&raw);
                // A SOCKS host is looked up right here, and that blocks.
                let proxy = proxy_url.clone();
                let built = tokio::task::spawn_blocking(move || {
                    web::build_client(&sess.cookies, &sess.headers, proxy.as_deref())
                        .map(|client| Conn::Web(client, sess.cookies))
                });
                match built.await.map_err(std::io::Error::other)? {
                    Ok(conn) => (conn, String::new()),
                    Err(e) => {
                        skip(e);
                        continue;
                    }
                }
            } else {
                let key = match acc.api_key.as_deref() {
                    Some(s) => resolve_secret(s).ok().filter(|k| !k.trim().is_empty()),
                    None => (!acc.provider.needs_key()).then(String::new),
                };
                let Some(key) = key else {
                    tracing::warn!(
                        label = %acc.label,
                        "no usable API key for {}; add a provider account",
                        acc.provider.as_str()
                    );
                    continue;
                };
                match &proxy_url {
                    None => (Conn::Api(direct.clone()), key),
                    Some(p) => match proxy::build_client(Some(p)) {
                        Ok(client) => (Conn::Api(client), key),
                        Err(e) => {
                            skip(e);
                            continue;
                        }
                    },
                }
            };
            if matches!(
                acc.provider,
                ProviderKind::ChatgptWeb | ProviderKind::GeminiWeb
            ) {
                if let Some(model) = acc
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    // Gemini drops a name it doesn't know, so the default would only cost failover.
                    if acc.provider == ProviderKind::GeminiWeb
                        && providers::gemini_web::model_id(Some(model)).is_none()
                    {
                        tracing::warn!(label = %acc.label, "unknown gemini_web model {model}; ignored");
                    } else {
                        default_models.insert(acc.label.clone(), model.to_string());
                    }
                }
            }
            buckets.push(Bucket {
                quota: acc
                    .quota
                    .unwrap_or_else(|| default_ceiling(acc.provider, !key.is_empty())),
                reset: acc.reset.unwrap_or_else(|| acc.provider.default_reset()),
                dr_quota: acc.dr_quota.unwrap_or_else(|| acc.provider.dr_quota()),
                dr_reset: acc.dr_reset.unwrap_or_else(|| acc.provider.dr_reset()),
                pinned: acc.quota.is_some(),
                dr_pinned: acc.dr_quota.is_some(),
                provider: Provider::new(acc.provider),
                conn,
                key,
                label: acc.label,
                proxy: proxy_url,
            });
        }
        Ok(Self {
            buckets,
            store,
            priority,
            default_models,
            live: Mutex::new(HashMap::new()),
            live_limits: Mutex::new(HashMap::new()),
            balance: Mutex::new(HashMap::new()),
            debug,
            spend: cfg.routing.spend,
            calls: Mutex::new(seed_calls(&routes, chrono::Utc::now().timestamp_millis())),
            latency: Mutex::new(seed_latency(&routes, chrono::Utc::now().timestamp_millis())),
            recovery_gate: tokio::sync::Mutex::new(()),
            skipped,
        })
    }

    /// Route to the most-preferred provider with room and fail over; `forced` pins one provider.
    pub async fn call(
        &self,
        cap: Capability,
        input: &Input,
        forced: Option<ProviderKind>,
    ) -> Result<Reply> {
        if let (Some(kind), Some(session)) = (forced, input.session.as_deref()) {
            if let Some((label, opaque)) = decode_session_affinity(session) {
                if self
                    .buckets
                    .iter()
                    .any(|b| b.provider.kind == kind && b.label == label)
                {
                    let mut pinned = input.clone();
                    pinned.session = Some(opaque);
                    return self
                        .call_with_account(cap, &pinned, forced, Some(&label), false)
                        .await;
                }
                return Err(Error::ProviderForced(format!(
                    "{} account '{}' from session is unavailable",
                    kind.as_str(),
                    label
                )));
            }
        }
        self.call_with_account(cap, input, forced, None, false)
            .await
    }

    /// Call one configured account without changing the normal provider routing API.
    pub async fn call_account(
        &self,
        cap: Capability,
        input: &Input,
        provider: ProviderKind,
        label: &str,
    ) -> Result<Reply> {
        self.call_with_account(cap, input, Some(provider), Some(label), false)
            .await
    }

    pub async fn call_api(
        &self,
        cap: Capability,
        input: &Input,
        forced: Option<ProviderKind>,
    ) -> Result<Reply> {
        self.call_with_account(cap, input, forced, None, true).await
    }

    fn effective_input<'a>(&self, b: &Bucket, input: &'a Input) -> Cow<'a, Input> {
        if input.model.as_deref().is_some_and(|m| !m.trim().is_empty()) {
            return Cow::Borrowed(input);
        }
        let Some(model) = matches!(
            b.provider.kind,
            ProviderKind::ChatgptWeb | ProviderKind::GeminiWeb
        )
        .then(|| self.default_models.get(&b.label).map(String::as_str))
        .flatten() else {
            return Cow::Borrowed(input);
        };
        let mut out = input.clone();
        out.model = Some(model.to_string());
        out.default_model = true;
        Cow::Owned(out)
    }

    async fn call_with_account(
        &self,
        cap: Capability,
        input: &Input,
        forced: Option<ProviderKind>,
        account_label: Option<&str>,
        api_only: bool,
    ) -> Result<Reply> {
        let mut faults = Vec::new();
        self.route(cap, input, forced, account_label, api_only, &mut faults)
            .await
    }

    /// `faults` collects what the failed attempts say about the page, and who says so.
    async fn route(
        &self,
        cap: Capability,
        input: &Input,
        forced: Option<ProviderKind>,
        account_label: Option<&str>,
        api_only: bool,
        faults: &mut Vec<(Fault, &'static str)>,
    ) -> Result<Reply> {
        let mut last_err: Option<Error> = None;
        // The most recent failed attempt in this call, so a later success records the failover hop.
        let mut prev_fail: Option<(String, i64)> = None;
        let url = input.url.as_deref().unwrap_or_default();
        // Benched for long only if someone else reads the page; until then the page may be at fault.
        let mut stalled: Vec<String> = Vec::new();
        let mut ask_browsers = cap == Capability::Read && forced.is_none();
        // A research poll only reads a running job, so a spent budget must not strand its report.
        let polling = cap == Capability::DeepResearch
            && input.session.as_deref().is_some_and(|s| {
                s.strip_prefix("chatgpt_web:")
                    .unwrap_or(s)
                    .starts_with("dr|poll|")
            });

        // A forced provider may serve the cap outside the auto-route order (read via tavily).
        let mut order = match forced {
            Some(f) if !f.supports(cap) => return Err(Error::Unsupported(f.as_str())),
            Some(f) => vec![f],
            None => {
                let mut order = order_for(cap, input.topic.as_deref(), self.priority.for_cap(cap));
                // OpenAlex has no host filter and links through doi.org, so it can't honor domains.
                if input.domains.is_some() {
                    order.retain(|&k| k != ProviderKind::Openalex);
                }
                order
            }
        };
        if api_only {
            order.retain(|kind| !kind.is_web());
        }
        let auto = forced.is_none() && self.priority.for_cap(cap).is_empty();
        let front = providers::niche_front(input.topic.as_deref());
        let filtered = input.domains.is_some() || input.recency.is_some();
        // Accounts that just failed and providers with nothing left go behind the rest: they still
        // serve when nothing else can, and their rechecks stay off the common path.
        let mut down = HashMap::new();
        let mut renewed = HashSet::new();
        let mut seats: Vec<Seat> = Vec::new();
        // A provider ranks by its best account; one without any goes last.
        let mut ranks: HashMap<ProviderKind, Rank> = order
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                let none = Rank {
                    down: true,
                    spent: true,
                    order: i,
                    ..Rank::default()
                };
                (k, none)
            })
            .collect();
        let mine = |b: &Bucket| account_label.is_none_or(|l| b.label == l);
        let now = chrono::Utc::now();
        for b in self.buckets.iter().filter(|b| mine(b)) {
            let kind = b.provider.kind;
            let Some(place) = order.iter().position(|&k| k == kind) else {
                continue;
            };
            let (blabel, bquota, pinned, breset) = budget(b, cap);
            let mut rank = Rank {
                niche: auto && !front.is_empty() && !front.contains(&kind),
                heavy: auto && heavy(kind, cap),
                degraded: auto && !heavy(kind, cap) && self.degraded(cap, kind),
                rewrite: auto
                    && filtered
                    && providers::niche_native(kind, cap, input) != Some(true),
                order: place,
                ..Rank::default()
            };
            if let Some(until) = self.store.cooldown_until(&format!("{blabel}#down")).await? {
                down.insert(b.label.as_str(), until);
                rank.down = true;
                seats.push((b, rank, 0, None, breset));
            } else if b.quota == UNMETERED {
                seats.push((b, rank, UNMETERED, None, breset));
            } else if forced.is_none() {
                let period = period_key(breset);
                let last = self.store.last_live(&blabel).await?;
                // The provider renewed since its last reading: room until a re-read says otherwise.
                let renew = last.as_ref().is_some_and(|s| match s.reset_at {
                    Some(t) => t <= now.timestamp_millis(),
                    None => breset != Reset::Once && s.period != period,
                });
                let live = last.filter(|_| !renew);
                let quota = effective_quota(bquota, pinned, live.as_ref(), &period);
                let mut rem = self.store.remaining(&blabel, quota, &period).await?;
                // A feature the provider last reported spent or locked has no room, whatever we counted.
                if let Some(f) = live_feature(kind, cap) {
                    let estimate = rem == 0 && self.estimated(b, &blabel, pinned, &period).await?;
                    if estimate {
                        self.read_limits_past_estimate(b, &blabel).await?;
                    }
                    let cached = self
                        .live_limits
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&b.label).cloned())
                        .filter(|(t, _)| t.elapsed() < SPENT_RECHECK)
                        .and_then(|(_, l)| l?.remaining(f));
                    if let Some(left) = cached.filter(|&r| r <= 0 || estimate) {
                        rem = left;
                    }
                }
                rank.spent = rem <= 0 && !renew;
                seats.push((b, rank, rem, live, breset));
                if renew {
                    renewed.insert(blabel);
                }
            }
        }
        let surplus = self.surplus(cap, &seats, now);
        for seat in &seats {
            let rank = self.rank_account(cap, seat, surplus, now);
            ranks
                .entry(seat.0.provider.kind)
                .and_modify(|r| *r = (*r).min(rank));
        }
        order.sort_by_key(|k| {
            let r = ranks[k];
            // A custom order is followed as written.
            if auto {
                r
            } else {
                Rank {
                    down: r.down,
                    spent: r.spent,
                    order: r.order,
                    ..Rank::default()
                }
            }
        });
        'order: for &kind in &order {
            let free_poll =
                polling && matches!(kind, ProviderKind::GeminiWeb | ProviderKind::ChatgptWeb);
            let mut cands: Vec<(usize, Rank, String, i64, String, Option<i64>)> = Vec::new();
            let mut spent = Vec::new();
            for (i, b) in self.buckets.iter().enumerate() {
                if b.provider.kind != kind {
                    continue;
                }
                if account_label.is_some_and(|label| b.label != label) {
                    continue;
                }
                let (blabel, bquota, pinned, breset) = budget(b, cap);
                let period = period_key(breset);
                let mut base = Rank {
                    down: down.contains_key(b.label.as_str()),
                    ..Rank::default()
                };
                if let Some(wait) = self
                    .store
                    .cooldown_remaining(&format!("{}#rejected", b.label))
                    .await?
                {
                    // What a reader said about the page matters more than who wasn't asked.
                    if faults.is_empty() {
                        last_err = Some(Error::Provider {
                            provider: kind.as_str(),
                            status: 401,
                            body: format!(
                                "account '{}' has {}; benched for {}",
                                b.label,
                                if kind.is_web() {
                                    "a rejected session"
                                } else {
                                    "a rejected api key"
                                },
                                human_wait(wait)
                            ),
                        });
                    }
                    continue;
                }
                if let Some(wait) = self.store.cooldown_remaining(&blabel).await? {
                    if faults.is_empty() {
                        last_err = Some(cooling(b, wait));
                    }
                    // A sibling may be rechecking it right now, and this call can use the outcome.
                    if self.store.quota_exhausted(&blabel, &period).await? {
                        spent.push((i, blabel, bquota, pinned, period, breset, base));
                    }
                    continue;
                }
                if free_poll {
                    cands.push((i, base, blabel, bquota, period, None));
                    continue;
                }
                // Our own count says nothing about a renewed balance, so re-read it even with room.
                if renewed.contains(&blabel) {
                    self.refresh_live(b, &blabel, bquota, pinned, &period)
                        .await?;
                }
                let live = self.store.load_live(&blabel).await?;
                let mut quota = effective_quota(bquota, pinned, live.as_ref(), &period);
                let mut rem = self.store.remaining(&blabel, quota, &period).await?;
                if rem == 0 && self.estimated(b, &blabel, pinned, &period).await? {
                    base.spent = true;
                    (quota, rem) = self
                        .provider_decides(&blabel, bquota, pinned, &period)
                        .await?;
                } else if rem == 0 {
                    spent.push((i, blabel, bquota, pinned, period, breset, base));
                    continue;
                }
                // Tool-gated caps follow the live allowance; a forced call tries anyway, and a
                // demoted account skips the read until it is actually tried. Never through a
                // browser: a stale figure only costs a failover.
                if forced.is_none() && !down.contains_key(b.label.as_str()) {
                    if let Some(feature) = live_feature(b.provider.kind, cap) {
                        let limits = self.live_limits_for(b, true, false).await;
                        let left = limits.as_ref().and_then(|l| l.remaining(feature));
                        let usable = match (b.provider.kind, &limits) {
                            (ProviderKind::GrokWeb, Some(l)) => {
                                providers::grok_web::research_left(l, input)
                            }
                            _ => left,
                        };
                        if let Some(live) = usable {
                            rem = live;
                            base.spent = false;
                        }
                        if usable == Some(0) && left > Some(0) {
                            last_err = Some(Error::QuotaExceeded(
                                "grok_web has only Heavy runs left; ask for mode=heavy".into(),
                            ));
                        }
                    }
                }
                if rem > 0 {
                    let rank = self.rank_account(cap, &(b, base, rem, live, breset), surplus, now);
                    cands.push((i, rank, blabel, quota, period, None));
                }
            }
            // A balance read can stall for seconds, so a spent account waits until no sibling has
            // room; one the provider has renewed since is re-read right away.
            let alone = cands.is_empty();
            for (i, blabel, bquota, pinned, period, breset, base) in spent {
                if !alone && !renewed.contains(&blabel) {
                    continue;
                }
                let b = &self.buckets[i];
                let probe_until = match self.recover_exhaustion(b, cap, &blabel, &period).await {
                    // Someone else is rechecking it: their outcome sets the mark, not this call.
                    Err(e @ Error::RateLimit { .. }) => {
                        if faults.is_empty() {
                            last_err = Some(e);
                        }
                        continue;
                    }
                    r => r?.and_then(|r| r.probe_until),
                };
                let (mut quota, mut rem) = self.headroom(&blabel, bquota, pinned, &period).await?;
                if rem == 0
                    && (probe_until.is_some()
                        || self.estimated(b, &blabel, pinned, &period).await?)
                {
                    (quota, rem) = self
                        .provider_decides(&blabel, bquota, pinned, &period)
                        .await?;
                } else if rem == 0 {
                    if let Some(landed) = self
                        .refresh_live(b, &blabel, bquota, pinned, &period)
                        .await?
                    {
                        (quota, rem) = self.headroom(&blabel, bquota, pinned, &period).await?;
                        // A zero the provider reported holds; only our own count-down defers to it.
                        if rem == 0
                            && !landed
                            && self.store.load_live(&blabel).await?.is_none_or(|s| {
                                s.remaining > 0 || breset != Reset::Once && s.period != period
                            })
                        {
                            (quota, rem) = self
                                .provider_decides(&blabel, bquota, pinned, &period)
                                .await?;
                        }
                    }
                }
                if rem > 0 {
                    let rank = self.rank_account(cap, &(b, base, rem, None, breset), surplus, now);
                    cands.push((i, rank, blabel, quota, period, probe_until));
                } else {
                    // Still spent or unreadable: the next recheck waits for the next window.
                    let live = self.store.load_live(&blabel).await?;
                    let wait = hours_to_reset(live.and_then(|s| s.reset_at), breset, now)
                        .map_or(SPENT_RECHECK, |h| {
                            SPENT_RECHECK.min(Duration::from_secs_f64(h * 3600.0))
                        });
                    let _ = self
                        .store
                        .set_cooldown(&format!("{blabel}#down"), wait)
                        .await;
                }
            }
            cands.sort_by_key(|a| a.1);

            for (i, _rank, blabel, quota, period, probe_until) in cands {
                let b = &self.buckets[i];
                // Reserve 1 before the call so concurrent callers can't overrun the quota.
                let reservation = if free_poll {
                    None
                } else {
                    let Some(r) = self
                        .store
                        .reserve_provider(kind.as_str(), &blabel, quota, &period, probe_until)
                        .await?
                    else {
                        continue;
                    };
                    Some(r)
                };
                let effective = self.effective_input(b, input);
                // The page that hung one reader likely hangs the next.
                let stall_cap = stall_cap(cap, forced, &effective).map(|cap| {
                    if times(faults, Fault::Hung) > 0 {
                        cap.min(HUNG_AGAIN)
                    } else {
                        cap
                    }
                });
                let t0 = Instant::now();
                let mut http_trace = None;
                let res = match &b.conn {
                    Conn::Api(c) => {
                        let (res, traces) = httptrace::capture(capped(
                            stall_cap,
                            kind,
                            b.provider.call(&b.key, c, cap, &effective),
                        ))
                        .await;
                        if !traces.is_empty() {
                            http_trace = serde_json::to_string(&traces).ok();
                        }
                        res
                    }
                    // OpenAI's anti-bot gate blocks the HTTP turn, and its per-call bearer breaks on
                    // NextAuth rotation mid-poll, so both drive a real browser.
                    Conn::Web(_, cookies) if b.provider.kind == ProviderKind::ChatgptWeb => {
                        providers::chatgpt_browser::run(
                            cookies,
                            b.proxy.as_deref(),
                            cap,
                            &effective,
                        )
                        .await
                    }
                    Conn::Web(c, _) => {
                        capped(stall_cap, kind, b.provider.call_web(c, cap, &effective)).await
                    }
                };
                let cost = match &res {
                    Ok(out)
                        if cap != Capability::Read
                            || !out.text.trim().is_empty()
                            || out.image.is_some() =>
                    {
                        Some(out.cost)
                    }
                    _ => None,
                };
                if cost.is_some_and(|cost| cost > 0) {
                    let _ = crate::usage::HOSTED_CHARGE.try_with(|charged| {
                        charged.store(true, std::sync::atomic::Ordering::Release)
                    });
                }
                if let Some(r) = reservation {
                    // A request cut off by a timeout may still have been billed upstream.
                    if matches!(res, Err(Error::Timeout(_))) {
                        r.keep().await;
                    } else {
                        r.settle(cost).await;
                    }
                }
                // Keep rotated cookies so the next process starts from the freshest token.
                if let Ok(out) = &res {
                    if !out.cookie_updates.is_empty() {
                        self.refresh_session(b, &out.cookie_updates).await;
                    }
                }
                let latency = t0.elapsed().as_millis() as i64;
                let fault = res
                    .as_ref()
                    .err()
                    .filter(|_| matches!(cap, Capability::Read | Capability::Browser))
                    .and_then(|e| page_fault(e, url));
                let stuck = matches!(fault, Some(Fault::Hung | Fault::Unreachable));
                // A special mode's or a dead page's time says nothing about plain calls.
                if let (Some(_), false, Ok(mut m)) = (stall_cap, stuck, self.latency.lock()) {
                    let now = chrono::Utc::now().timestamp_millis();
                    blend(
                        m.entry((cap, kind)).or_insert((latency as f64, now)),
                        latency,
                        now,
                    );
                }
                let acct = strip_budget(&blabel);
                let hosted_request = crate::usage::HOSTED_REQUEST_ID
                    .try_with(|id| id.clone())
                    .ok();
                if let Some(request_id) = hosted_request.as_deref() {
                    let _ = self
                        .store
                        .log_attempt(
                            request_id,
                            kind.as_str(),
                            acct,
                            match &res {
                                Ok(_) => 200,
                                Err(e) => err_code(e),
                            },
                            latency,
                            res.as_ref().err().map(ToString::to_string).as_deref(),
                            res.is_ok(),
                        )
                        .await;
                }
                let mut debug_id = None;
                if let Some(retention) = self
                    .debug
                    .filter(|_| cap != Capability::DeepResearch || hosted_request.is_none())
                {
                    let err = res.as_ref().err().map(|e| e.to_string());
                    let req = describe_input(cap, &effective);
                    debug_id = self
                        .store
                        .log_debug(
                            &DebugLog {
                                capability: cap.as_str(),
                                provider: kind.as_str(),
                                label: acct,
                                status: match &res {
                                    Ok(_) => 200,
                                    Err(e) => err_code(e),
                                },
                                latency_ms: latency,
                                request: &req,
                                response: res.as_ref().ok().map(|o| o.text.as_str()),
                                error: err.as_deref(),
                                http_trace: http_trace.as_deref(),
                            },
                            retention,
                        )
                        .await
                        .ok();
                }
                match res {
                    Ok(o) => {
                        // An empty read isn't an answer: let failover or the browser try.
                        if cap == Capability::Read && o.text.trim().is_empty() && o.image.is_none()
                        {
                            prev_fail = Some((acct.to_string(), 0));
                            last_err = Some(Error::BadResponse(kind.as_str()));
                            continue;
                        }
                        self.bench(&stalled, FAILED_DEMOTION).await;
                        // Only the mark seen at routing time: a sibling's newer failure stands.
                        if let Some(&until) = down.get(b.label.as_str()) {
                            let _ = self
                                .store
                                .release_cooldown(&format!("{blabel}#down"), until)
                                .await;
                        }
                        if let Some(live) = o.live {
                            let _ = self.store.save_reply_live(&blabel, &period, &live).await;
                        }
                        let niche = match providers::niche_native(kind, cap, input) {
                            Some(true) => "native",
                            Some(false) => "rewrite",
                            None => "",
                        };
                        let plain = match cap {
                            Capability::DeepResearch => !free_poll,
                            _ => stall_cap.is_some(),
                        };
                        let _ = self
                            .store
                            .log_route_as(
                                &RouteLog {
                                    capability: cap.as_str(),
                                    provider: kind.as_str(),
                                    label: acct,
                                    status: 200,
                                    latency_ms: latency,
                                    fail_from: prev_fail.as_ref().map(|(l, _)| l.as_str()),
                                    fail_code: prev_fail.as_ref().map(|(_, c)| *c),
                                    niche,
                                    debug_id,
                                },
                                plain,
                            )
                            .await;
                        if let (false, Ok(mut calls)) = (free_poll, self.calls.lock()) {
                            let now = chrono::Utc::now().timestamp_millis();
                            calls.1.retain(|(at, ..)| now - at < PACE_WINDOW);
                            calls.1.push((now, b.label.clone(), cap));
                        }
                        // Deep-research honesty: `deep` on these bills a live $ balance.
                        let mut text = o.text;
                        if cap == Capability::DeepResearch
                            && input.depth.as_deref() == Some("deep")
                            && matches!(
                                kind,
                                ProviderKind::Exa
                                    | ProviderKind::Parallel
                                    | ProviderKind::Linkup
                                    | ProviderKind::You
                            )
                        {
                            text = format!(
                                "⟦deep research via {} — spends live $ balance⟧\n{text}",
                                kind.as_str()
                            );
                        }
                        let session = o.session.map(|s| {
                            format!(
                                "{}:{}:{}",
                                kind.as_str(),
                                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&b.label),
                                s
                            )
                        });
                        return Ok(Reply {
                            text,
                            session,
                            image: o.image,
                        });
                    }
                    Err(e) => {
                        match e {
                            Error::RateLimit {
                                message,
                                retry_after,
                            } => {
                                let delay = retry_after
                                    .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
                                    .max(Duration::from_secs(1));
                                let _ = self.store.set_cooldown(&blabel, delay).await;
                                prev_fail = Some((acct.to_string(), 429));
                                last_err = Some(limited(message, delay));
                            }
                            Error::QuotaExceeded(msg) => {
                                let _ = self
                                    .store
                                    .mark_exhausted(kind.as_str(), &blabel, &period)
                                    .await;
                                let _ = self.store.drain_live(&blabel, &period).await;
                                // The recheck lets a top-up revive even a `Reset::Once` account.
                                let _ = self
                                    .store
                                    .set_cooldown(&blabel, DEFAULT_RATE_LIMIT_COOLDOWN)
                                    .await;
                                prev_fail = Some((acct.to_string(), 402));
                                let hint = self.reset_hint(b, cap).await.or_else(|| {
                                    Some("balance will be rechecked in ~1m".to_string())
                                });
                                last_err = Some(Error::QuotaExceeded(enrich_limit(msg, hint)));
                            }
                            Error::Provider { status, .. } => {
                                // A signed-out Gemini still chats, so it keeps its other tools.
                                let guest = kind == ProviderKind::GeminiWeb && blabel != b.label;
                                // A rejected key or session won't heal on its own; `remove` or a
                                // re-login clears the bench.
                                if status == 401 && !guest && (kind.is_web() || !b.key.is_empty()) {
                                    if !kind.is_web() {
                                        let _ = self
                                            .store
                                            .set_cooldown(&blabel, REJECTED_KEY_COOLDOWN)
                                            .await;
                                    }
                                    let _ = self
                                        .store
                                        .set_cooldown(
                                            &format!("{}#rejected", b.label),
                                            REJECTED_KEY_COOLDOWN,
                                        )
                                        .await;
                                }
                                prev_fail = Some((acct.to_string(), status as i64));
                                last_err = Some(e);
                            }
                            Error::Outbound
                            | Error::Transport(_)
                            | Error::Web(_)
                            | Error::Ws(_)
                            | Error::Json(_)
                            | Error::Timeout(_)
                            | Error::Config(_)
                            | Error::BadResponse(_) => {
                                prev_fail = Some((acct.to_string(), 0));
                                last_err = Some(e);
                            }
                            _ => return Err(e),
                        }
                        // A rate limit has its own cooldown and heals; anything else that is the
                        // account's fault waits behind the healthy accounts.
                        if !last_err.as_ref().is_some_and(|e| blameless(cap, e)) {
                            let wait = match &last_err {
                                Some(Error::QuotaExceeded(_)) if period == "lifetime" => {
                                    LONG_DEMOTION
                                }
                                Some(Error::Provider { status: 401, .. }) if kind.is_web() => {
                                    LONG_DEMOTION
                                }
                                _ => FAILED_DEMOTION,
                            };
                            let down = format!("{blabel}#down");
                            if stuck {
                                // Marked now too: the caller may give up before the end.
                                let _ = self.store.set_cooldown(&down, HUNG_DEMOTION).await;
                                stalled.push(down);
                            } else if fault.is_none() {
                                let _ = self.store.set_cooldown(&down, wait).await;
                            }
                        }
                        if let Some(f) = fault {
                            note(faults, f, kind.as_str(), input).await;
                            // Scripts may fill in a blank 404 page.
                            let doubtful = strikes(faults) > 3
                                || times(faults, Fault::Missing) > 1
                                    && times(faults, Fault::Blank) > 0;
                            if ask_browsers && doubtful && !settled(faults) {
                                ask_browsers = false;
                                if let Some(reply) =
                                    self.render(input, api_only, &stalled, faults).await
                                {
                                    return Ok(reply);
                                }
                            }
                            if settled(faults) {
                                ask_browsers = false;
                                break 'order;
                            }
                        }
                        // An image prompt may already be submitted; fail over only if not.
                        if matches!(cap, Capability::Image)
                            && last_err
                                .as_ref()
                                .is_some_and(|err| !image_error_can_failover(kind, err))
                        {
                            if let Some(err) = last_err {
                                return Err(err);
                            }
                        }
                        // Its other accounts would say the same of the page or the argument.
                        if fault.is_some()
                            || last_err
                                .as_ref()
                                .is_some_and(|e| timed_out(e) || matches!(e, Error::Config(_)))
                        {
                            break;
                        }
                    }
                }
            }
        }

        // Every read failed or came back empty: the page likely needs a real browser.
        if ask_browsers && last_err.is_some() {
            if let Some(reply) = self.render(input, api_only, &stalled, faults).await {
                return Ok(reply);
            }
        }
        self.bench(&stalled, HUNG_DEMOTION).await;
        // What the page did beats another provider's quota.
        if let Some(e) = dead_page(faults) {
            return Err(e);
        }

        // A real attempt error beats the generic "no account" one.
        if let Some(e) = last_err {
            return Err(e);
        }
        if let Some(f) = forced {
            return Err(Error::ProviderForced(f.as_str().to_string()));
        }
        Err(unavailable(cap, forced))
    }

    async fn bench(&self, down: &[String], wait: Duration) {
        for label in down {
            let _ = self.store.set_cooldown(label, wait).await;
        }
    }

    async fn render(
        &self,
        input: &Input,
        api_only: bool,
        stalled: &[String],
        faults: &mut Vec<(Fault, &'static str)>,
    ) -> Option<Reply> {
        let mut seen = Vec::new();
        let browsers = self.route(Capability::Browser, input, None, None, api_only, &mut seen);
        if let Ok(reply) = Box::pin(browsers).await {
            self.bench(stalled, FAILED_DEMOTION).await;
            return Some(reply);
        }
        // Together they are one witness, and not a new one if they already failed as readers.
        seen.retain(|(_, by)| !faults.iter().any(|(_, b)| b == by));
        let told = [
            Fault::NoHost,
            Fault::Missing,
            Fault::Hung,
            Fault::Unreachable,
        ]
        .into_iter()
        .find(|&f| times(&seen, f) > 0);
        if let Some(f) = told {
            note(faults, f, "browser", input).await;
        }
        None
    }

    /// The seat's rank with the account's own place: an allowance inside the `surplus` goes first,
    /// `spend = free` puts paid credits last, and a provider's accounts go soonest reset first.
    fn rank_account(
        &self,
        cap: Capability,
        seat: &Seat,
        surplus: f64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Rank {
        let (b, rank, rem, _, reset) = seat;
        let unmetered = b.quota == UNMETERED;
        let hours = expiring(seat, now).map(|(hours, _)| hours);
        Rank {
            kept: refills(cap, *reset) || hours.is_none_or(|h| h > surplus),
            paid: self.spend == Spend::Free && !unmetered && hours.is_none(),
            resets: match hours {
                _ if unmetered => 0,
                Some(h) => (h * 60.0) as i64,
                None => i64::MAX,
            },
            left: std::cmp::Reverse(*rem),
            ..*rank
        }
    }

    /// Hours to the last reset by which our pace can't use up all that renews until then: whatever
    /// resets within them has leftovers anyway, so each call it serves saves one.
    fn surplus(&self, cap: Capability, seats: &[Seat], now: chrono::DateTime<chrono::Utc>) -> f64 {
        let prior = match cap {
            Capability::Search => 2.0,
            Capability::Read => 1.0,
            _ => 0.2,
        };
        let Ok(calls) = self.calls.lock() else {
            return 0.0;
        };
        let now_ms = now.timestamp_millis();
        let since = calls.0.max(now_ms - PACE_WINDOW);
        let recent = || calls.1.iter().filter(|(at, ..)| *at >= since);
        let mut renewing: Vec<_> = seats
            .iter()
            .filter(|(_, rank, _, _, reset)| !rank.heavy && !refills(cap, *reset))
            .filter_map(|seat| Some((expiring(seat, now)?, seat.0)))
            .collect();
        renewing.sort_by(|a, b| a.0 .0.total_cmp(&b.0 .0));
        let mut used = recent().filter(|(_, _, c)| *c == cap).count() as f64 + prior;
        let (mut left, mut surplus) = (0, 0.0);
        for ((hours, n), b) in renewing {
            left += n;
            // Other capabilities drawing on the same budget use it up too.
            let own = budget(b, cap).0;
            used += recent()
                .filter(|(_, l, c)| *c != cap && *l == b.label && budget(b, *c).0 == own)
                .count() as f64;
            let pace = used / ((now_ms - since) as f64 / 3_600_000.0 + 1.0);
            if left as f64 > pace * hours {
                surplus = hours;
            }
        }
        surplus
    }

    /// Whether `kind`'s recent searches or reads ran slow enough to try the others first.
    fn degraded(&self, cap: Capability, kind: ProviderKind) -> bool {
        let limit = match cap {
            Capability::Search => 6_000.0,
            Capability::Read => 10_000.0,
            _ => return false,
        };
        let now = chrono::Utc::now().timestamp_millis();
        self.latency
            .lock()
            .ok()
            .and_then(|m| m.get(&(cap, kind)).copied())
            .is_some_and(|(ms, at)| ms > limit && now - at < LATENCY_WINDOW)
    }

    /// Recheck legacy 429 marks and quota denials, one probe across processes.
    async fn recover_exhaustion(
        &self,
        b: &Bucket,
        cap: Capability,
        label: &str,
        period: &str,
    ) -> Result<Option<ExhaustionRecovery>> {
        if self.store.legacy_exhausted(label, period).await? {
            return self.recover_legacy_exhaustion(b, label, period).await;
        }
        if !self.store.quota_exhausted(label, period).await? {
            return Ok(None);
        }
        let _gate = self.recovery_gate.lock().await;
        // A sibling may have rechecked it meanwhile, or still be probing it.
        if let Some(wait) = self.store.cooldown_remaining(label).await? {
            return Err(cooling(b, wait));
        }
        if !self.store.quota_exhausted(label, period).await? {
            return Ok(None);
        }
        let Some(probe_until) = self
            .store
            .claim_cooldown(label, DEFAULT_RATE_LIMIT_COOLDOWN)
            .await?
        else {
            return Err(cooling(b, DEFAULT_RATE_LIMIT_COOLDOWN));
        };

        // Web accounts follow a live feature allowance, else probe once.
        if b.provider.kind.is_web() {
            if let Some(feature) = live_feature(b.provider.kind, cap) {
                match self
                    .live_limits_for(b, true, false)
                    .await
                    .and_then(|limits| limits.remaining(feature))
                {
                    Some(remaining) if remaining <= 0 => return Ok(None),
                    Some(_) => {
                        let cleared = self.store.clear_quota_exhausted(label, period).await?;
                        if cleared {
                            let _ = self.store.release_cooldown(label, probe_until).await;
                        }
                        return Ok(cleared.then_some(ExhaustionRecovery { probe_until: None }));
                    }
                    None => {}
                }
            }
            let cleared = self.store.clear_quota_exhausted(label, period).await?;
            return Ok(cleared.then_some(ExhaustionRecovery {
                probe_until: Some(probe_until),
            }));
        }

        // Only a fresh positive balance recovers; without one the claimed probe decides.
        if let Some(balance) = self.fetch_live_balance(b, label).await {
            if balance.remaining <= 0 && !balance.usd.is_some_and(|usd| usd > 0.0) {
                return Ok(None);
            }
            let cleared = self.store.clear_quota_exhausted(label, period).await?;
            if cleared {
                let _ = self.store.release_cooldown(label, probe_until).await;
            }
            return Ok(cleared.then_some(ExhaustionRecovery { probe_until: None }));
        }
        let cleared = self.store.clear_quota_exhausted(label, period).await?;
        if cleared {
            // The 402 drained the cached balance; the probe now decides instead.
            let _ = self.store.clear_live(label).await;
        }
        Ok(cleared.then_some(ExhaustionRecovery {
            probe_until: Some(probe_until),
        }))
    }

    async fn recover_legacy_exhaustion(
        &self,
        b: &Bucket,
        label: &str,
        period: &str,
    ) -> Result<Option<ExhaustionRecovery>> {
        let _gate = self.recovery_gate.lock().await;
        if !self.store.legacy_exhausted(label, period).await? {
            return Ok(None);
        }
        let Some(probe_until) = self
            .store
            .claim_cooldown(label, DEFAULT_RATE_LIMIT_COOLDOWN)
            .await?
        else {
            return Err(cooling(b, DEFAULT_RATE_LIMIT_COOLDOWN));
        };
        // Legacy marks mixed 429s with quota; without a readable balance, probe once.
        if b.provider.kind.is_web() {
            let cleared = self.store.clear_legacy_exhausted(label, period).await?;
            return Ok(cleared.then_some(ExhaustionRecovery {
                probe_until: Some(probe_until),
            }));
        }
        let Some(balance) = self.fetch_live_balance(b, label).await else {
            let cleared = self.store.clear_legacy_exhausted(label, period).await?;
            return Ok(cleared.then_some(ExhaustionRecovery {
                probe_until: Some(probe_until),
            }));
        };
        if balance.remaining <= 0 && !balance.usd.is_some_and(|usd| usd > 0.0) {
            return Ok(None);
        }
        // One commit: a sibling checks the marker before the gate and mustn't see the lease alone.
        let cleared = self
            .store
            .clear_legacy_exhausted_and_release_cooldown(label, period, probe_until)
            .await?;
        Ok(cleared.then_some(ExhaustionRecovery { probe_until: None }))
    }

    pub async fn usage_snapshot_api(&self, api_only: bool) -> Result<Vec<UsageView>> {
        if !api_only {
            return self.usage_snapshot().await;
        }
        let futures = self
            .buckets
            .iter()
            .filter(|b| !b.provider.kind.is_web())
            .map(|b| self.bucket_views(b, true, false));
        let mut out = Vec::new();
        for views in futures_util::future::join_all(futures).await {
            out.extend(views?);
        }
        Ok(out)
    }

    /// One-shot snapshot that fetches missing live figures inline (CLI `list`/`usage`, MCP usage).
    pub async fn usage_snapshot(&self) -> Result<Vec<UsageView>> {
        self.snapshot(true, true).await
    }

    /// Cached-only snapshot that never blocks on a provider; `warm` fills it in.
    pub async fn usage_snapshot_cached(&self) -> Result<Vec<UsageView>> {
        self.snapshot(false, false).await
    }

    async fn snapshot(&self, fetch: bool, browser_fallback: bool) -> Result<Vec<UsageView>> {
        let per = self
            .buckets
            .iter()
            .map(|b| self.bucket_views(b, fetch, browser_fallback));
        let mut out = Vec::with_capacity(self.buckets.len());
        for r in futures_util::future::join_all(per).await {
            out.extend(r?);
        }
        Ok(out)
    }

    /// Refresh every live cache; the browser fallback keeps a 403ing ChatGPT from staying pending.
    pub async fn warm(&self) {
        let _ = self.snapshot(true, true).await;
    }

    /// Re-read API balances that are missing, spent or older than `BALANCE_REFRESH`, never via a
    /// browser; an account with credits again loses its spent mark.
    pub async fn refresh_balances(&self) {
        let now = chrono::Utc::now().timestamp_millis();
        let mut due = Vec::new();
        for b in self
            .buckets
            .iter()
            .filter(|b| matches!(b.conn, Conn::Api(_)))
        {
            if !self.reads_balance(b).await {
                continue;
            }
            let period = period_key(b.reset);
            let spent = self.store.quota_exhausted(&b.label, &period).await;
            let read = self.store.load_live(&b.label).await.ok().flatten();
            if spent.unwrap_or(false)
                || read.is_none_or(|s| now - s.fetched_at > BALANCE_REFRESH.as_millis() as i64)
            {
                due.push((b, period));
            }
        }
        futures_util::future::join_all(due.into_iter().map(|(b, period)| async move {
            let read = self.fetch_live_balance(b, &b.label).await;
            if read.is_some_and(|bal| bal.remaining > 0) {
                let _ = self.store.clear_quota_exhausted(&b.label, &period).await;
            }
        }))
        .await;
    }

    async fn bucket_views(
        &self,
        b: &Bucket,
        fetch: bool,
        browser_fallback: bool,
    ) -> Result<Vec<UsageView>> {
        let proxy = b.proxy.clone().unwrap_or_else(|| "direct".to_string());
        let ll = self.live_limits_for(b, fetch, browser_fallback).await;
        let mut mv = self
            .view(b.provider.kind.as_str(), &b.label, b.quota, b.reset, &proxy)
            .await?;
        mv.unmetered = !b.pinned && b.provider.kind.unmetered(!b.key.is_empty());
        self.patch_live(b, false, &mut mv, fetch).await;
        self.patch_live_balance(b, &mut mv, fetch).await;
        mv.limits = ll.clone();
        let mut split_open = false;
        // Keyless search and fetch spend apart, so each hourly allowance shows on its own.
        if b.provider.kind.split_window(!b.key.is_empty()).is_some() {
            let mut rv = self
                .view(
                    b.provider.kind.as_str(),
                    &format!("{}#read", b.label),
                    b.quota,
                    b.reset,
                    &proxy,
                )
                .await?;
            self.overlay_live(b, &mut rv, b.quota, b.pinned).await;
            split_open = rv.remaining > 0;
            let features: Vec<FeatureLimit> = [("search", &mv), ("read", &rv)]
                .into_iter()
                .filter(|(_, v)| v.fetched_at.is_some())
                .map(|(feature, v)| view_feature(feature, v))
                .collect();
            if !features.is_empty() {
                mv.limits = Some(LiveLimits {
                    features,
                    ..Default::default()
                });
            }
        }
        // Tinyfish search draws on its own pool, apart from the reads this view counts.
        if b.provider.kind == ProviderKind::Tinyfish {
            let (label, quota, _, reset) = budget(b, Capability::Search);
            let mut sv = self
                .view(b.provider.kind.as_str(), &label, quota, reset, &proxy)
                .await?;
            self.overlay_live(b, &mut sv, quota, false).await;
            split_open = sv.remaining > 0;
            mv.limits
                .get_or_insert_with(Default::default)
                .features
                .push(view_feature("search", &sv));
        }
        // Flag accounts whose live figure isn't cached yet so the UI shows a loader.
        if !fetch {
            mv.pending = if b.provider.kind.is_web() {
                !self
                    .live_limits
                    .lock()
                    .map(|m| m.contains_key(&b.label))
                    .unwrap_or(true)
            } else {
                !self
                    .balance
                    .lock()
                    .map(|m| m.contains_key(&b.label))
                    .unwrap_or(true)
            };
        }
        let mut out = vec![mv];
        // Web providers and tinyfish track deep_research against a separate budget.
        if b.provider.kind.dr_budget() {
            let label = format!("{}#dr", b.label);
            let mut dv = self
                .view(
                    b.provider.kind.as_str(),
                    &label,
                    b.dr_quota,
                    b.dr_reset,
                    &proxy,
                )
                .await?;
            self.overlay_live(b, &mut dv, b.dr_quota, b.dr_pinned).await;
            self.patch_live(b, true, &mut dv, fetch).await;
            // A live `total` overrides the ceiling too, so a locked tier reads 0/0.
            if let Some(f) = ll.as_ref().and_then(|l| l.feature("deep_research")) {
                dv.remaining = f.remaining.max(0);
                if let Some(t) = f.total {
                    dv.quota = t;
                }
                dv.used = (dv.quota - dv.remaining).max(0);
                dv.exhausted = dv.remaining == 0 || dv.quota == 0;
                if let Some(w) = f.window_secs {
                    dv.window_secs = Some(w);
                }
            }
            // No live feature carries an API provider's research budget, so the main view does.
            if !b.provider.kind.is_web() {
                out[0]
                    .limits
                    .get_or_insert_with(Default::default)
                    .features
                    .push(view_feature("deep_research", &dv));
            }
            out.push(dv);
        }
        // Exhausted means the router skips it: a spent figure it would still re-read is not.
        for v in &mut out {
            let (quota, pinned) = if v.label.ends_with("#dr") {
                (b.dr_quota, b.dr_pinned)
            } else {
                (b.quota, b.pinned)
            };
            v.exhausted = v.remaining <= 0
                && (v.exhausted || pinned || !b.provider.kind.is_web())
                && !(split_open && v.label == b.label)
                && !self
                    .unconfirmed(b, &v.label, quota, pinned, &v.period)
                    .await?;
            if v.exhausted {
                v.used = v.used.max(v.quota);
            }
        }
        Ok(out)
    }

    /// Overlay a web provider's live quota (grok), cached briefly; a miss keeps the soft view.
    async fn patch_live(&self, b: &Bucket, deep: bool, v: &mut UsageView, fetch: bool) {
        let Conn::Web(c, _) = &b.conn else { return };
        let key = format!("{}|{}", b.label, deep);
        let cached = self.live.lock().ok().and_then(|m| {
            m.get(&key)
                .map(|(t, lq)| (t.elapsed() < Duration::from_secs(20), *lq))
        });
        let lq = match cached {
            Some((true, lq)) => lq,
            Some((false, lq)) if !fetch => lq,
            None if !fetch => return,
            _ => {
                let Some(lq) = bounded(b.provider.live_quota(c, deep)).await else {
                    return;
                };
                if let Ok(mut m) = self.live.lock() {
                    m.insert(key, (Instant::now(), lq));
                }
                lq
            }
        };
        v.quota = lq.total;
        v.remaining = lq.remaining;
        v.used = (lq.total - lq.remaining).max(0);
        v.exhausted = lq.remaining == 0;
        v.window_secs = Some(lq.window_secs);
    }

    /// Overlay an API-key bucket's live balance, re-read at most every 20s when fetching.
    async fn patch_live_balance(&self, b: &Bucket, v: &mut UsageView, fetch: bool) {
        let Conn::Api(_) = &b.conn else { return };
        let recent = self.balance.lock().ok().is_some_and(|m| {
            m.get(&b.label)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
        });
        if fetch && !recent {
            self.fetch_live_balance(b, &b.label).await;
        }
        self.overlay_live(b, v, b.quota, b.pinned).await;
    }

    /// Overlay the cached live reading on a view, counted down by our calls since it was read.
    async fn overlay_live(&self, b: &Bucket, v: &mut UsageView, quota: i64, pinned: bool) {
        let Conn::Api(_) = &b.conn else { return };
        let Ok(Some(snap)) = self.store.load_live(&v.label).await else {
            return;
        };
        let eff = effective_quota(quota, pinned, Some(&snap), &v.period);
        // Top-ups can push the balance past the original grant, so the gauge ceiling follows it.
        let ceiling = snap.total.max(snap.remaining);
        v.quota = if pinned { ceiling.min(quota) } else { ceiling };
        // The router honors an exhausted mark over any reading until recovery re-checks it.
        v.remaining = if v.exhausted {
            0
        } else {
            (eff - v.used).min(v.quota).max(0)
        };
        v.used = (v.quota - v.remaining).max(0);
        v.exhausted = v.remaining <= 0;
        v.usd = snap.usd;
        v.reset_at = snap.reset_at;
        v.fetched_at = Some(snap.fetched_at);
        v.unmetered = false;
        if let Some(w) = b.provider.kind.split_window(!b.key.is_empty()) {
            v.window_secs = Some(w);
        }
    }

    /// The routing ceiling for a budget label and what is left of it.
    async fn headroom(
        &self,
        label: &str,
        quota: i64,
        pinned: bool,
        period: &str,
    ) -> Result<(i64, i64)> {
        let quota = effective_quota(
            quota,
            pinned,
            self.store.load_live(label).await?.as_ref(),
            period,
        );
        Ok((quota, self.store.remaining(label, quota, period).await?))
    }

    /// Whether only the built-in estimate caps `label`: a web plan's real limit is the provider's.
    async fn estimated(&self, b: &Bucket, label: &str, pinned: bool, period: &str) -> Result<bool> {
        Ok(b.provider.kind.is_web()
            && !pinned
            && !self.store.usage_for(label, period).await?.exhausted)
    }

    /// Fill the limits cache for ranking: not for a benched account, and a miss waits a minute.
    async fn read_limits_past_estimate(&self, b: &Bucket, label: &str) -> Result<()> {
        let unread = format!("{label}#unread");
        for mark in [&format!("{}#rejected", b.label), label, &unread] {
            if self.store.cooldown_remaining(mark).await?.is_some() {
                return Ok(());
            }
        }
        if bounded(self.live_limits_for(b, true, false))
            .await
            .is_none()
        {
            self.store.set_cooldown(&unread, LIVE_REFRESH).await?;
        }
        Ok(())
    }

    /// The provider decides a spent ceiling nothing can confirm; a pinned cap still holds.
    async fn provider_decides(
        &self,
        label: &str,
        quota: i64,
        pinned: bool,
        period: &str,
    ) -> Result<(i64, i64)> {
        Ok(if pinned {
            (quota, self.store.remaining(label, quota, period).await?)
        } else {
            (i64::MAX, 1)
        })
    }

    /// Re-read a budget's stale balance, once a minute across processes; `Some(landed)`.
    async fn refresh_live(
        &self,
        b: &Bucket,
        label: &str,
        quota: i64,
        pinned: bool,
        period: &str,
    ) -> Result<Option<bool>> {
        if !self.unconfirmed(b, label, quota, pinned, period).await? {
            return Ok(None);
        }
        // A read that failed within the minute isn't retried yet.
        let unread = format!("{label}#unread");
        if self.store.cooldown_remaining(&unread).await?.is_some() {
            return Ok(Some(false));
        }
        let lock = format!("{label}#live");
        let deadline = Instant::now() + LIVE_READ;
        let until = loop {
            if let Some(until) = self.store.claim_cooldown(&lock, LIVE_READ).await? {
                break until;
            }
            if let Some(landed) = self.await_read(label, &lock, &unread, deadline).await? {
                return Ok(Some(landed));
            }
        };
        let mut lease = Lease {
            store: self.store.clone(),
            label: lock,
            until: Some(until),
        };
        // A sibling's read may have finished between the checks above and the claim.
        if self.store.cooldown_remaining(&unread).await?.is_none()
            && self
                .store
                .load_live(label)
                .await?
                .is_none_or(|s| !fresh(&s))
        {
            self.fetch_live_balance(b, label).await;
        }
        // Only a reading routing can use counts; one already past its reset is no reading.
        let landed = self
            .store
            .load_live(label)
            .await?
            .is_some_and(|s| fresh(&s));
        if !landed {
            self.store.set_cooldown(&unread, LIVE_REFRESH).await?;
        }
        self.store.release_cooldown(&lease.label, until).await?;
        lease.until = None;
        Ok(Some(landed))
    }

    /// Take the outcome of a sibling's in-flight re-read (any process); `None` when it was cancelled.
    async fn await_read(
        &self,
        label: &str,
        lock: &str,
        unread: &str,
        deadline: Instant,
    ) -> Result<Option<bool>> {
        loop {
            // Checked first: a released lock means the reading, if any, is already saved.
            let done = self.store.cooldown_remaining(lock).await?.is_none();
            if self
                .store
                .load_live(label)
                .await?
                .is_some_and(|s| fresh(&s))
            {
                return Ok(Some(true));
            }
            if self.store.cooldown_remaining(unread).await?.is_some() {
                return Ok(Some(false));
            }
            if done {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Ok(Some(false));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether `label` rests on a stale or missing balance reading the router would re-read.
    async fn unconfirmed(
        &self,
        b: &Bucket,
        label: &str,
        quota: i64,
        pinned: bool,
        period: &str,
    ) -> Result<bool> {
        let own = matches!(
            label.strip_prefix(b.label.as_str()),
            Some("" | "#dr" | "#search")
        );
        if !own || !self.reads_balance(b).await {
            return Ok(false);
        }
        // No reading can lift a pinned cap the counter already reached.
        let u = self.store.usage_for(label, period).await?;
        if u.exhausted || (pinned && u.used >= quota) {
            return Ok(false);
        }
        Ok(self
            .store
            .load_live(label)
            .await?
            .is_none_or(|s| !fresh(&s)))
    }

    /// Fetch `label`'s balance past the cache, so a stale reading can't clear a mark.
    async fn fetch_live_balance(&self, b: &Bucket, label: &str) -> Option<LiveBalance> {
        let Conn::Api(c) = &b.conn else { return None };
        let suffix = match label.strip_prefix(b.label.as_str()) {
            Some(suffix @ ("" | "#dr" | "#search")) => suffix,
            _ => return None,
        };
        let period = |suffix: &str| period_key(if suffix == "#dr" { b.dr_reset } else { b.reset });
        // A budget re-read fetches only its own allowance; the account read refreshes all of them.
        if !suffix.is_empty() {
            let read = bounded(b.provider.live_budget_balance(suffix, &b.key, c)).await;
            if let Some(read) = &read {
                let _ = self.store.save_live(label, &period(suffix), read).await;
            }
            return read;
        }
        // Checked first: a 401 below drops the session, yet the dollar figure is stale either way.
        let reads = self.reads_balance(b).await;
        // Dashboard reads may rotate session cookies, so persist the updates.
        let main = bounded(async {
            if !b.provider.kind.balance_session(!b.key.is_empty()) {
                return b.provider.live_balance(&b.key, c).await;
            }
            // Built per read, so a re-login and the rotations `refresh_session` saved take effect.
            let sess = self.session(&b.label).await?;
            let wc = web::build_client(&sess.cookies, &sess.headers, b.proxy.as_deref()).ok()?;
            match b.provider.live_balance_web(&wc, &sess).await {
                Ok((balance, updates)) => {
                    self.refresh_session(b, &updates).await;
                    Some(balance)
                }
                // Dropping the dead session puts the login prompt back on the dashboard.
                Err(Error::Provider { status: 401, .. }) => {
                    tracing::warn!(
                        label = %b.label,
                        "{} dashboard session expired; run `fetchira login {}`",
                        b.provider.kind.as_str(),
                        b.label
                    );
                    let _ = self.store.delete_session(&b.label).await;
                    None
                }
                Err(_) => None,
            }
        });
        let (bal, dr, search) = tokio::join!(
            main,
            bounded(b.provider.live_budget_balance("#dr", &b.key, c)),
            bounded(b.provider.live_budget_balance("#search", &b.key, c))
        );
        if let Ok(mut m) = self.balance.lock() {
            m.insert(b.label.clone(), Instant::now());
        }
        match &bal {
            Some(bal) => {
                let _ = self
                    .store
                    .save_live(&b.label, &period_key(b.reset), bal)
                    .await;
            }
            // Routing keeps counting the reading down, but its dollar figure is no longer current.
            None if reads => {
                let _ = self.store.forget_live_usd(&b.label).await;
            }
            None => {}
        }
        for (suffix, read) in [("#dr", dr), ("#search", search)] {
            if let Some(read) = read {
                let _ = self
                    .store
                    .save_live(&format!("{}{suffix}", b.label), &period(suffix), &read)
                    .await;
            }
        }
        bal
    }

    async fn session(&self, label: &str) -> Option<web::Session> {
        self.store
            .load_session(label)
            .await
            .ok()
            .flatten()
            .map(|raw| web::parse_session(&raw))
    }

    /// Whether `b`'s balance is readable now; a dashboard login counts only while it is stored.
    async fn reads_balance(&self, b: &Bucket) -> bool {
        let keyed = !b.key.is_empty();
        match b.provider.kind.balance_session(keyed) {
            true => matches!(self.store.load_session(&b.label).await, Ok(Some(_))),
            false => matches!(b.conn, Conn::Api(_)) && b.provider.kind.has_live_balance(keyed),
        }
    }

    /// Re-save rotated session cookies and storage entries so polling keeps the session alive.
    async fn refresh_session(&self, b: &Bucket, updates: &[(String, String)]) {
        if updates.is_empty() {
            return;
        }
        let Ok(Some(raw)) = self.store.load_session(&b.label).await else {
            return;
        };
        let mut sess = web::parse_session(&raw);
        let mut changed = false;
        for (name, val) in updates {
            for c in sess.cookies.iter_mut().filter(|c| &c.name == name) {
                if &c.value != val {
                    c.value = val.clone();
                    changed = true;
                }
            }
            if let Some(v) = sess.storage.get_mut(name).filter(|v| *v != val) {
                *v = val.clone();
                changed = true;
            }
        }
        if !changed {
            return;
        }
        if let Ok(json) = serde_json::to_string(&sess) {
            let _ = self
                .store
                .update_session(&b.label, b.provider.kind.as_str(), &json)
                .await;
        }
    }

    /// Live per-tier limits for a web bucket, cached briefly.
    async fn live_limits_for(
        &self,
        b: &Bucket,
        fetch: bool,
        browser_fallback: bool,
    ) -> Option<LiveLimits> {
        let Conn::Web(c, cookies) = &b.conn else {
            return None;
        };
        let cached = self.live_limits.lock().ok().and_then(|m| {
            m.get(&b.label)
                .map(|(t, v)| (t.elapsed() < LIVE_LIMITS_CACHE, v.clone()))
        });
        match cached {
            Some((true, v)) => return v,            // fresh
            Some((false, v)) if !fetch => return v, // stale, but the caller won't wait on a fetch
            None if !fetch => return None,          // nothing cached and we mustn't block
            _ => {}
        }
        let _limits_gate = if browser_fallback && b.provider.kind == ProviderKind::ChatgptWeb {
            bounded_browser(async { Some(LIMITS_GATE.lock().await) }).await
        } else {
            None
        };
        // Another request can fill the cache while this one waits for Chromium.
        if let Some((t, value)) = self
            .live_limits
            .lock()
            .ok()
            .and_then(|m| m.get(&b.label).cloned())
        {
            if t.elapsed() < LIVE_LIMITS_CACHE {
                return value;
            }
        }
        let mut fetched = bounded_browser(b.provider.live_limits_via(
            c,
            &b.label,
            cookies,
            b.proxy.as_deref(),
            browser_fallback,
        ))
        .await;
        // Keep rotated cookies so the next process starts from the freshest token.
        if let Some(ll) = &mut fetched {
            if !ll.cookie_updates.is_empty() {
                self.refresh_session(b, &ll.cookie_updates).await;
            }
            if let Some(id) = ll.identity.as_deref().filter(|s| !s.is_empty()) {
                let _ = self.store.set_identity(&b.label, id).await;
            }
            // Stored for later sessions; a miss never shows them as current.
            if let Some(tier) = ll.tier.as_deref().filter(|t| !t.is_empty()) {
                let _ = self.store.set_plan(&b.label, tier).await;
            }
            if ll.has_quotas() {
                if let Ok(raw) = serde_json::to_string(ll) {
                    let _ = self.store.set_limits(&b.label, &raw).await;
                }
            }
        }
        // An HTTP-only miss stays uncached so a later browser attempt still runs.
        if fetched.is_some() || browser_fallback {
            if let Ok(mut m) = self.live_limits.lock() {
                m.insert(b.label.clone(), (Instant::now(), fetched.clone()));
            }
        }
        fetched
    }

    /// A "resets …" note from the provider's live limit for a rate-limited feature.
    async fn reset_hint(&self, b: &Bucket, cap: Capability) -> Option<String> {
        let feature = live_feature(b.provider.kind, cap)?;
        let ll = self.live_limits_for(b, true, true).await?;
        let f = ll.feature(feature)?;
        if let Some(iso) = f.reset_after.as_deref() {
            return Some(format!("resets at {iso}"));
        }
        f.window_secs
            .map(|w| format!("resets within ~{}", human_dur(w)))
    }

    async fn view(
        &self,
        provider: &'static str,
        label: &str,
        quota: i64,
        reset: Reset,
        proxy: &str,
    ) -> Result<UsageView> {
        let period = period_key(reset);
        let u = self.store.usage_for(label, &period).await?;
        Ok(UsageView {
            provider,
            label: label.to_string(),
            period,
            quota,
            used: u.used,
            remaining: if u.exhausted {
                0
            } else {
                (quota - u.used).max(0)
            },
            exhausted: u.exhausted,
            proxy: proxy.to_string(),
            window_secs: None,
            limits: None,
            usd: None,
            pending: false,
            reset_at: None,
            fetched_at: None,
            unmetered: false,
        })
    }
}

fn view_feature(feature: &str, v: &UsageView) -> FeatureLimit {
    FeatureLimit {
        feature: feature.into(),
        remaining: v.remaining,
        total: Some(v.quota),
        window_secs: v.window_secs,
        reset_after: v
            .reset_at
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|t| t.to_rfc3339()),
    }
}

// Only a plain routed search, read or browser call fails over on a stall; uploads, follow-ups and
// slow modes/models (including an account default model) take their time.
fn stall_cap(cap: Capability, forced: Option<ProviderKind>, input: &Input) -> Option<Duration> {
    let limit = match cap {
        Capability::Search => 20,
        // Healthy page readers answer 99% of pages within 17 s.
        Capability::Read => 20,
        // Browsers give a page as long to load, but Browserless can then hang for 90 s more.
        Capability::Browser => 30,
        _ => return None,
    };
    (forced.is_none()
        && input.session.is_none()
        && input.file.is_empty()
        && input.mode.is_none()
        && input.model.is_none()
        && input.depth.as_deref() != Some("deep"))
    .then_some(Duration::from_secs(limit))
}

/// Cap an attempt, so one stalled provider fails over instead of holding the call.
async fn capped<T>(
    limit: Option<Duration>,
    kind: ProviderKind,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let Some(limit) = limit else {
        return fut.await;
    };
    tokio::time::timeout(limit, fut)
        .await
        .unwrap_or(Err(Error::Timeout(kind.as_str())))
}

/// Bound on a live limit/balance read: one stalled endpoint must never hang the usage fan-out.
async fn bounded<T>(fut: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .ok()
        .flatten()
}

/// Browser-backed ChatGPT limits need extra cold-start time on a small VPS.
async fn bounded_browser<T>(fut: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .ok()
        .flatten()
}

/// Display label for route/debug logs: drop an internal capability-budget suffix.
fn strip_budget(label: &str) -> &str {
    label
        .strip_suffix("#dr")
        .or_else(|| label.strip_suffix("#image"))
        .or_else(|| label.strip_suffix("#search"))
        .or_else(|| label.strip_suffix("#read"))
        .unwrap_or(label)
}

/// Status for the debug log: the provider's code, 429/402 for rate/quota, else 0.
fn err_code(e: &Error) -> i64 {
    match e {
        Error::Provider { status, .. } => *status as i64,
        Error::RateLimit { .. } => 429,
        Error::QuotaExceeded(_) => 402,
        _ => 0,
    }
}

/// The request side of a debug entry: the meaningful inputs, as compact JSON.
fn describe_input(cap: Capability, input: &Input) -> String {
    serde_json::json!({
        "capability": cap.as_str(),
        "query": input.query,
        "url": input.url,
        "model": input.model,
        "mode": input.mode,
        "session": input.session,
        "max_results": input.max_results,
    })
    .to_string()
}

/// The live allowance a tool-gated call follows; gemini reports none and grok only research.
fn live_feature(kind: ProviderKind, cap: Capability) -> Option<&'static str> {
    match (kind, cap) {
        (ProviderKind::GeminiWeb, _) | (ProviderKind::GrokWeb, Capability::Image) => None,
        (_, Capability::DeepResearch) => Some("deep_research"),
        (_, Capability::Image) => Some("image_gen"),
        _ => None,
    }
}

/// Compact usage for the MCP `usage` tool: web sessions with live models + limits, then api keys.
pub fn compact_usage(views: &[UsageView]) -> String {
    let dr: HashMap<&str, &UsageView> = views
        .iter()
        .filter_map(|v| v.label.strip_suffix("#dr").map(|b| (b, v)))
        .collect();
    let mut web = String::new();
    let mut api: Vec<String> = Vec::new();
    for v in views {
        if v.label.ends_with("#dr") {
            continue;
        }
        if v.unmetered || !v.provider.ends_with("_web") {
            let mut line = if v.unmetered {
                format!("{} ∞ (rate-limited)", v.provider)
            } else {
                format!("{} {}", v.provider, v.remaining)
            };
            if let Some(ll) = v.limits.as_ref().filter(|l| !l.features.is_empty()) {
                let feats: Vec<String> = ll.features.iter().map(fmt_feature).collect();
                line.push_str(&format!(" ({})", feats.join(", ")));
            }
            api.push(line);
            continue;
        }
        let tier = v
            .limits
            .as_ref()
            .and_then(|l| l.tier.as_deref())
            .unwrap_or("—");
        web.push_str(&format!("  {}/{} · {tier}\n", v.provider, v.label));
        match v.limits.as_ref().filter(|l| !l.models.is_empty()) {
            Some(ll) => {
                let parts: Vec<String> = ll.models.iter().map(fmt_model).collect();
                web.push_str(&format!("    models: {}\n", parts.join(" · ")));
            }
            None => web.push_str("    models: (none — authenticate this provider account)\n"),
        }
        if let Some(ll) = v.limits.as_ref().filter(|l| !l.features.is_empty()) {
            let feats: Vec<String> = ll.features.iter().map(fmt_feature).collect();
            web.push_str(&format!("    limits: {}\n", feats.join(" · ")));
        } else if let Some(d) = dr.get(v.label.as_str()) {
            web.push_str(&format!(
                "    deep_research (soft): {}/{}\n",
                d.remaining, d.quota
            ));
        }
    }
    let web = if web.is_empty() {
        String::new()
    } else {
        format!("web sessions — live models + limits (pass a model/mode back to search/deep_research):\n{web}\n")
    };
    format!(
        "{web}api keys: {}\n\nextras: {}\n\ntip: an unknown model/mode makes the tool return the live options; the router also auto-fails-over on its own.",
        api.join(" · "),
        extras_index()
    )
}

/// One-line teaser of the non-web escape-hatch modes, pointing at `usage(provider=…)`.
fn extras_index() -> String {
    let mut idx: Vec<String> = ProviderKind::all()
        .iter()
        .filter(|k| !k.is_web())
        .filter_map(|&k| {
            let modes = providers::extras(k).modes;
            if modes.is_empty() {
                return None;
            }
            let names: Vec<&str> = modes.iter().take(2).map(|(n, _)| *n).collect();
            Some(format!("{}({})", k.as_str(), names.join("·")))
        })
        .collect();
    idx.push("→ usage(provider=…) for params & examples".to_string());
    idx.join(" · ")
}

/// The sheet `usage(provider=…)` returns: live limit lines plus the static extras.
pub fn provider_sheet(kind: ProviderKind, views: &[UsageView]) -> String {
    use std::fmt::Write;
    let ex = providers::extras(kind);
    let mut s = format!("{} — {}\n", kind.as_str(), kind.blurb());
    for v in views
        .iter()
        .filter(|v| v.provider == kind.as_str() && !v.label.ends_with("#dr"))
    {
        if v.unmetered {
            let _ = writeln!(s, "  {} — ∞ (rate-limited)", v.label);
        } else {
            let reset = v
                .reset_at
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|t| format!(" · resets {}", t.format("%Y-%m-%d %H:%M UTC")))
                .unwrap_or_default();
            let _ = writeln!(s, "  {} — {}/{} left{reset}", v.label, v.remaining, v.quota);
        }
        if let Some(ll) = &v.limits {
            if let Some(t) = &ll.tier {
                let _ = writeln!(s, "    tier: {t}");
            }
            if !ll.models.is_empty() {
                let parts: Vec<String> = ll.models.iter().map(fmt_model).collect();
                let _ = writeln!(s, "    models: {}", parts.join(" · "));
            }
            if !ll.features.is_empty() {
                let feats: Vec<String> = ll.features.iter().map(fmt_feature).collect();
                let _ = writeln!(s, "    limits: {}", feats.join(" · "));
            }
        }
    }
    if !ex.niches.is_empty() {
        s.push_str("niches:\n");
        for n in ex.niches {
            let _ = writeln!(s, "  {n}");
        }
    }
    if !ex.modes.is_empty() {
        s.push_str("modes (pass as `mode`):\n");
        for (m, desc) in ex.modes {
            if desc.is_empty() {
                let _ = writeln!(s, "  {m}");
            } else {
                let _ = writeln!(s, "  {m} — {desc}");
            }
        }
    }
    s.push_str("examples:\n");
    for e in ex.examples {
        let _ = writeln!(s, "  {e}");
    }
    s
}

fn fmt_feature(f: &FeatureLimit) -> String {
    match f.total {
        Some(t) => format!("{} {}/{}", f.feature, f.remaining, t),
        None => format!("{} {}", f.feature, f.remaining),
    }
}

/// One model/mode as a compact token: `name[levels] value·window`, `LOCKED` when the tier can't use it.
fn fmt_model(m: &ModelInfo) -> String {
    let levels = if m.levels.is_empty() {
        String::new()
    } else {
        format!("[{}]", m.levels.join("/"))
    };
    let val = if m.locked {
        " LOCKED".to_string()
    } else {
        match (m.remaining, m.total) {
            (Some(r), Some(t)) => format!(" {r}/{t}"),
            (Some(r), None) => format!(" {r}"),
            _ => String::new(),
        }
    };
    let win = m
        .window_secs
        .map(|w| format!("·{}h", w / 3600))
        .unwrap_or_default();
    format!("{}{levels}{val}{win}", m.name)
}

/// Append the reset hint and a pick-another nudge to a rate/quota message.
fn enrich_limit(msg: String, hint: Option<String>) -> String {
    match hint {
        Some(h) => format!("{msg} — {h}; try another provider or mode"),
        None => format!("{msg} — try another provider or mode"),
    }
}

fn cooling(b: &Bucket, wait: Duration) -> Error {
    Error::rate_limit_after(
        format!(
            "{}: account '{}' is cooling down; retry after {}",
            b.provider.kind.as_str(),
            b.label,
            human_wait(wait)
        ),
        Some(wait),
    )
}

fn limited(message: String, delay: Duration) -> Error {
    let hint = format!("retry after {}", human_wait(delay));
    Error::rate_limit_after(enrich_limit(message, Some(hint)), Some(delay))
}

/// Coarse human duration for a rolling window: "24h", "2h", "30m".
fn human_dur(secs: i64) -> String {
    if secs <= 0 {
        "now".to_string()
    } else if secs % 86400 == 0 {
        format!("{}d", secs / 86400)
    } else if secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn human_wait(wait: Duration) -> String {
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() != 0));
    human_dur(seconds.min(i64::MAX as u64) as i64)
}

/// (db label, quota, pinned, reset) for a bucket+capability.
fn budget(b: &Bucket, cap: Capability) -> (String, i64, bool, Reset) {
    if b.provider.kind.dr_budget() {
        match cap {
            Capability::DeepResearch => {
                return (
                    format!("{}#dr", b.label),
                    b.dr_quota,
                    b.dr_pinned,
                    b.dr_reset,
                )
            }
            // A spent image allowance must not disable chat/search on the same web account.
            Capability::Image => {
                return (
                    format!("{}#image", b.label),
                    b.quota,
                    b.pinned,
                    Reset::Daily,
                )
            }
            _ => {}
        }
    }
    if cap == Capability::Search {
        if let Some(pool) = b.provider.kind.search_pool() {
            return (format!("{}#search", b.label), pool, false, b.reset);
        }
    }
    // Keyless search and fetch each get their own hourly allowance.
    if cap == Capability::Read && b.provider.kind.split_window(!b.key.is_empty()).is_some() {
        return (format!("{}#read", b.label), b.quota, b.pinned, b.reset);
    }
    (b.label.clone(), b.quota, b.pinned, b.reset)
}

/// One account's place in the default order; fields compare in turn, lower first.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    down: bool,
    spent: bool,
    niche: bool,
    heavy: bool,
    degraded: bool,
    // Not at risk of expiring unused.
    kept: bool,
    paid: bool,
    rewrite: bool,
    order: usize,
    // Minutes to the reset, 0 for rate-limited only and MAX for credits that never come back.
    resets: i64,
    left: std::cmp::Reverse<i64>,
}

/// Hours to an account's reset and what it drops then; top-ups and one-time credits never expire.
fn expiring(
    (b, _, rem, live, reset): &Seat,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(f64, i64)> {
    let left = live.as_ref().map_or(*rem, |s| {
        (*rem).min(s.remaining + s.used_at_fetch - s.used_now - s.paid)
    });
    let hours = hours_to_reset(live.as_ref().and_then(|s| s.reset_at), *reset, now)?;
    (b.quota != UNMETERED && left > 0).then_some((hours, left))
}

/// Free daily searches and reads never run out, so using them up is no goal.
fn refills(cap: Capability, reset: Reset) -> bool {
    reset == Reset::Daily && matches!(cap, Capability::Search | Capability::Read)
}

/// Web chats answer search with a whole chat turn, and chatgpt drives a whole browser.
fn heavy(kind: ProviderKind, cap: Capability) -> bool {
    match cap {
        Capability::Search => kind.is_web(),
        Capability::DeepResearch | Capability::Image => kind == ProviderKind::ChatgptWeb,
        _ => false,
    }
}

/// Our calls in the route log, and when it starts.
fn seed_calls(routes: &[RouteRow], now: i64) -> Calls {
    let calls: Vec<_> = routes
        .iter()
        .filter_map(|r| {
            let at = chrono::DateTime::parse_from_rfc3339(&r.ts).ok()?;
            let cap = Capability::parse(&r.capability)?;
            (r.plain || cap != Capability::DeepResearch)
                .then(|| (at.timestamp_millis(), r.label.clone(), cap))
        })
        .collect();
    (calls.first().map_or(now, |(at, ..)| *at), calls)
}

/// Latency averages from the route log's last minutes, so a restart keeps what it measured.
fn seed_latency(routes: &[RouteRow], now: i64) -> HashMap<(Capability, ProviderKind), (f64, i64)> {
    let mut out = HashMap::new();
    for r in routes.iter().filter(|r| r.plain) {
        let at = chrono::DateTime::parse_from_rfc3339(&r.ts).map(|t| t.timestamp_millis());
        let kind = ProviderKind::all()
            .iter()
            .copied()
            .find(|k| k.as_str() == r.provider);
        let (Some(cap), Some(kind), Ok(at)) = (Capability::parse(&r.capability), kind, at) else {
            continue;
        };
        if now - at < LATENCY_WINDOW {
            let avg = out.entry((cap, kind)).or_insert((r.latency_ms as f64, at));
            blend(avg, r.latency_ms, at);
        }
    }
    out
}

/// Fold one attempt into a latency average; a stale average restarts from it.
fn blend(avg: &mut (f64, i64), ms: i64, at: i64) {
    avg.0 = if at - avg.1 < LATENCY_WINDOW {
        0.7 * avg.0 + 0.3 * ms as f64
    } else {
        ms as f64
    };
    avg.1 = at;
}

/// Hours until `reset` grants a fresh allowance; `None` for credits that never come back.
fn hours_to_reset(
    reset_at: Option<i64>,
    reset: Reset,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<f64> {
    use chrono::Datelike;
    let today = now.date_naive();
    let next = match reset {
        Reset::Once => None,
        Reset::Daily => today.succ_opt(),
        Reset::Monthly => today
            .with_day(1)
            .and_then(|d| d.checked_add_months(chrono::Months::new(1))),
    };
    let at = reset_at
        .filter(|&t| t > now.timestamp_millis())
        .or_else(|| Some(next?.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis()))?;
    Some((at - now.timestamp_millis()) as f64 / 3_600_000.0)
}

/// A reading young enough that routing trusts it without a re-read.
fn fresh(s: &LiveRow) -> bool {
    chrono::Utc::now().timestamp_millis() - s.fetched_at < LIVE_REFRESH.as_millis() as i64
}

/// Routing ceiling for an account without a configured quota.
pub fn default_ceiling(kind: ProviderKind, keyed: bool) -> i64 {
    if kind.unmetered(keyed) {
        UNMETERED
    } else {
        kind.default_quota()
    }
}

/// Routing ceiling: the cached live limit (capped when pinned), else the configured estimate.
pub fn effective_quota(quota: i64, pinned: bool, live: Option<&LiveRow>, period: &str) -> i64 {
    let Some(snap) = live else { return quota };
    // A reading from an earlier local period still owes the calls made after it in that period.
    let base = if snap.period == period {
        snap.used_at_fetch
    } else {
        snap.used_at_fetch - snap.used_now
    };
    let eff = base + snap.remaining;
    if pinned {
        quota.min(eff)
    } else {
        eff
    }
}

/// A failure any account would share: a rate limit, a bad argument, or a page nobody can read.
fn blameless(cap: Capability, err: &Error) -> bool {
    match err {
        Error::RateLimit { .. }
        | Error::Config(_)
        | Error::Provider {
            status: 400 | 404 | 422,
            ..
        } => true,
        // The page took too long, or its anti-bot wall held.
        Error::Provider {
            status: 408 | 423, ..
        }
        | Error::BadResponse(_) => matches!(cap, Capability::Read | Capability::Browser),
        // An image or research refusal is about the account, and those have a mark of their own.
        Error::Provider { status: 0, .. } => {
            !matches!(cap, Capability::Image | Capability::DeepResearch)
        }
        _ => false,
    }
}

/// What a failed read says about the page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    NoHost,
    Missing,
    Hung,
    Unreachable,
    Blank,
}

fn page_fault(err: &Error, url: &str) -> Option<Fault> {
    let body = match err {
        // These two return a 404 page's own content.
        Error::BadResponse("firecrawl" | "scrapingant") => return Some(Fault::Blank),
        // Some repeat the URL, which can hold any of the words below.
        Error::Provider { body, .. } => body.replace(url, ""),
        _ => return timed_out(err).then_some(Fault::Hung),
    };
    let says = |marks: &[&str]| marks.iter().any(|m| body.contains(m));
    if says(&["could not be resolved", "SCRAPE_DNS_RESOLUTION_ERROR", "ERR_NAME_NOT_RESOLVED"])
        // TinyFish's answer to a well-formed URL whose host has no public address.
        || body == "invalid_url"
    {
        Some(Fault::NoHost)
    } else if says(&["page_not_found", "RESP002", "FETCH_TARGET_NOT_FOUND"]) {
        Some(Fault::Missing)
    } else if says(&[
        "target_unreachable",
        "FETCH_TARGET_UNREACHABLE",
        "SCRAPE_SITE_ERROR",
        "SCRAPE_ALL_ENGINES_FAILED",
        "479 Destination Unreachable",
        "site can’t be reached",
        "ERR_CONNECTION_",
        "Chrome error page",
        "page failed to load",
        "Timed out",
    ]) {
        Some(Fault::Unreachable)
    } else {
        None
    }
}

async fn note(
    faults: &mut Vec<(Fault, &'static str)>,
    fault: Fault,
    by: &'static str,
    input: &Input,
) {
    faults.push((fault, by));
    if fault == Fault::NoHost && no_such_host(input).await {
        faults.push((fault, "DNS"));
    }
}

fn times(faults: &[(Fault, &str)], fault: Fault) -> usize {
    faults.iter().filter(|(f, _)| *f == fault).count()
}

/// How sure it is that the page won't answer. A quick "unreachable" may be an anti-bot wall, so it
/// counts half a hang.
fn strikes(faults: &[(Fault, &str)]) -> usize {
    2 * times(faults, Fault::Hung) + times(faults, Fault::Unreachable)
}

/// No other reader is worth the wait.
fn settled(faults: &[(Fault, &str)]) -> bool {
    times(faults, Fault::NoHost) > 1 || strikes(faults) > 5
}

fn dead_page(faults: &[(Fault, &str)]) -> Option<Error> {
    let (reason, by) = [
        (
            &[Fault::NoHost][..],
            "its host does not exist or has no public address",
        ),
        (&[Fault::Missing], "the site says there is no such page"),
        (
            &[Fault::Hung, Fault::Unreachable],
            "the site is down, too slow or blocks readers",
        ),
    ]
    .into_iter()
    .map(|(says, reason)| {
        let by = faults.iter().filter(|(f, _)| says.contains(f));
        (reason, by.map(|(_, by)| *by).collect::<Vec<_>>())
    })
    // A single witness may be broken itself.
    .find(|(_, by)| by.len() > 1)?;
    Some(Error::DeadPage(format!(
        "cannot read this page: {reason}, according to {}",
        by.join(", ")
    )))
}

async fn no_such_host(input: &Input) -> bool {
    // A served user could tell internal names apart by the answer.
    if crate::usage::HOSTED_REQUEST_ID.try_with(|_| ()).is_ok() {
        return false;
    }
    let url = input
        .url
        .as_deref()
        .and_then(|u| reqwest::Url::parse(u).ok());
    match url.as_ref().and_then(|u| u.domain()) {
        Some(host) => crate::outbound::no_such_host(host).await,
        None => false,
    }
}

fn timed_out(err: &Error) -> bool {
    match err {
        Error::Timeout(_) => true,
        Error::Transport(e) => e.is_timeout(),
        Error::Web(e) => e.is_timeout(),
        _ => false,
    }
}

fn image_error_can_failover(kind: ProviderKind, err: &Error) -> bool {
    match err {
        Error::Provider {
            status: 400 | 401 | 403,
            ..
        }
        | Error::Config(_)
        | Error::BadResponse("chatgpt_web: composer not found") => true,
        // Grok answers 0 when only the download of a finished image failed.
        Error::Provider { status: 0, .. } => kind == ProviderKind::GeminiWeb,
        // Gemini answers 503 only while loading its page, before the prompt.
        Error::Provider { status: 503, .. } => kind != ProviderKind::GrokWeb,
        Error::RateLimit { message, .. }
            if message.starts_with(providers::chatgpt_browser::BUSY) =>
        {
            true
        }
        // ChatGPT's limit notice can show up after the prompt went out.
        Error::RateLimit { .. } | Error::QuotaExceeded(_) => kind != ProviderKind::ChatgptWeb,
        _ => false,
    }
}

pub(crate) fn decode_session_affinity(session: &str) -> Option<(String, String)> {
    let (encoded, opaque) = session.split_once(':')?;
    let label = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())?;
    Some((label, opaque.to_string()))
}

async fn sticky_pool(
    store: &Store,
    label: &str,
    pool: &[String],
    assigned: &mut usize,
) -> Result<Option<String>> {
    if let Some(p) = store.proxy_for(label).await? {
        return Ok(Some(p));
    }
    if pool.is_empty() {
        return Ok(None);
    }
    let p = pool[*assigned % pool.len()].clone();
    *assigned += 1;
    store.assign_proxy(label, &p).await?;
    Ok(Some(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mi(
        name: &str,
        levels: &[&str],
        r: Option<i64>,
        t: Option<i64>,
        w: Option<i64>,
        locked: bool,
    ) -> ModelInfo {
        ModelInfo {
            id: name.to_ascii_lowercase(),
            name: name.into(),
            levels: levels.iter().map(|s| s.to_string()).collect(),
            remaining: r,
            total: t,
            window_secs: w,
            reset_after: None,
            locked,
        }
    }

    #[test]
    fn fmt_model_renders_each_shape() {
        assert_eq!(
            fmt_model(&mi("Fast", &[], Some(7), Some(7), Some(86400), false)),
            "Fast 7/7·24h"
        );
        assert_eq!(
            fmt_model(&mi("Heavy", &[], Some(0), Some(0), None, true)),
            "Heavy LOCKED"
        );
        assert_eq!(
            fmt_model(&mi(
                "GPT-5.5",
                &["instant", "medium", "high"],
                None,
                None,
                None,
                false
            )),
            "GPT-5.5[instant/medium/high]"
        );
        assert_eq!(
            fmt_model(&mi(
                "Pro",
                &["standard", "extended"],
                None,
                None,
                None,
                false
            )),
            "Pro[standard/extended]"
        );
    }

    #[test]
    fn provider_sheet_renders_extras_and_live_line() {
        let sheet = provider_sheet(ProviderKind::Serper, &[]);
        assert!(sheet.contains("serper"));
        assert!(sheet.contains("patents"));
        assert!(sheet.contains("examples:"));

        let v = UsageView {
            provider: "serper",
            label: "serper".into(),
            period: "once".into(),
            quota: 2500,
            used: 100,
            remaining: 2400,
            exhausted: false,
            proxy: "direct".into(),
            window_secs: None,
            limits: None,
            usd: None,
            pending: false,
            reset_at: None,
            fetched_at: None,
            unmetered: false,
        };
        let sheet = provider_sheet(ProviderKind::Serper, std::slice::from_ref(&v));
        assert!(sheet.contains("2400/2500 left"));
        let v = UsageView {
            reset_at: Some(1_791_541_677_000),
            ..v
        };
        let sheet = provider_sheet(ProviderKind::Serper, &[v]);
        assert!(sheet.contains("2400/2500 left · resets 2026-10-09 10:27 UTC"));
    }

    #[test]
    fn effective_quota_follows_live_snapshot() {
        let snap = |period: &str, used_at_fetch, remaining| LiveRow {
            period: period.into(),
            used_at_fetch,
            used_now: used_at_fetch,
            remaining,
            total: 0,
            usd: None,
            paid: 0,
            reset_at: None,
            fetched_at: 0,
        };
        assert_eq!(effective_quota(100, false, None, "p"), 100);
        assert_eq!(
            effective_quota(100, false, Some(&snap("p", 90, 910)), "p"),
            1000
        );
        assert_eq!(
            effective_quota(100, false, Some(&snap("p", 90, 0)), "p"),
            90
        );
        assert_eq!(
            effective_quota(100, true, Some(&snap("p", 90, 910)), "p"),
            100
        );
        assert_eq!(
            effective_quota(100, false, Some(&snap("old", 90, 40)), "p"),
            40
        );
        let rolled = LiveRow {
            used_now: 94,
            ..snap("old", 90, 40)
        };
        assert_eq!(effective_quota(100, false, Some(&rolled), "p"), 36);
    }

    #[test]
    fn extras_index_points_at_usage() {
        let idx = extras_index();
        assert!(idx.contains("serper("));
        assert!(idx.contains("usage(provider"));
    }

    #[test]
    fn session_affinity_round_trips_arbitrary_labels() {
        let label = "friends: ChatGPT / main";
        let token = format!(
            "{}:conversation|message",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(label)
        );
        assert_eq!(
            decode_session_affinity(&token),
            Some((label.to_string(), "conversation|message".to_string()))
        );
        assert_eq!(decode_session_affinity("legacy-conversation|message"), None);
    }

    #[test]
    fn image_errors_fail_over_only_before_submit() {
        use ProviderKind::{ChatgptWeb, GeminiWeb, GrokWeb};
        let status = |status| Error::Provider {
            provider: "test",
            status,
            body: String::new(),
        };
        for (kind, err, moves) in [
            (ChatgptWeb, status(401), true),
            (ChatgptWeb, status(503), true),
            (
                ChatgptWeb,
                limited(
                    providers::chatgpt_browser::BUSY.into(),
                    Duration::from_secs(5),
                ),
                true,
            ),
            (
                ChatgptWeb,
                Error::BadResponse("chatgpt_web: composer not found"),
                true,
            ),
            (
                ChatgptWeb,
                Error::Timeout("chatgpt_web: browser drive"),
                false,
            ),
            (
                ChatgptWeb,
                Error::rate_limit("chatgpt_web: wait before retrying"),
                false,
            ),
            (GeminiWeb, Error::Config("unknown model".into()), true),
            (GrokWeb, status(403), true),
            (GrokWeb, Error::rate_limit("grok_web: rate limited"), true),
            (GrokWeb, status(0), false),
            (GrokWeb, status(200), false),
            (GeminiWeb, status(0), true),
            (GeminiWeb, status(503), true),
            (GrokWeb, status(503), false),
            (GeminiWeb, Error::rate_limit("gemini_web"), true),
            (GeminiWeb, Error::QuotaExceeded(String::new()), true),
            (GeminiWeb, Error::Timeout("gemini_web"), false),
        ] {
            assert_eq!(
                image_error_can_failover(kind, &err),
                moves,
                "{kind:?} {err}"
            );
        }
    }

    #[tokio::test]
    async fn refused_image_moves_to_the_next_account() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for status in [403, 429] {
            let (first, next) = (MockServer::start().await, MockServer::start().await);
            for server in [&first, &next] {
                Mock::given(wiremock::matchers::any())
                    .respond_with(ResponseTemplate::new(status))
                    .mount(server)
                    .await;
            }
            let router = Router::from_parts(
                vec![
                    web_bucket(ProviderKind::GrokWeb, "grok-1", first.uri()),
                    web_bucket(ProviderKind::GrokWeb, "grok-2", next.uri()),
                ],
                rank_store("image_refusal").await,
            );
            assert!(router.call(Capability::Image, &q(), None).await.is_err());
            for server in [&first, &next] {
                assert!(posts(server).await > 0, "{status}");
            }
        }
    }

    #[tokio::test]
    async fn hosted_research_never_captures_payloads() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"output":{"content":"private report"}})),
            )
            .mount(&server)
            .await;
        let path = std::env::temp_dir().join(format!(
            "fetchira_research_capture_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let mut router = Router::from_parts(
            vec![Bucket {
                provider: Provider::with_base(ProviderKind::Exa, server.uri()),
                conn: Conn::Api(reqwest::Client::new()),
                key: "test".into(),
                label: "exa".into(),
                quota: 100,
                reset: Reset::Monthly,
                dr_quota: 100,
                dr_reset: Reset::Monthly,
                pinned: true,
                dr_pinned: true,
                proxy: None,
            }],
            store.clone(),
        );
        router.debug = Some(24);
        let input = Input {
            query: Some("private question".into()),
            ..Default::default()
        };
        let reply = crate::usage::HOSTED_REQUEST_ID
            .scope(
                "request".into(),
                router.call(Capability::DeepResearch, &input, Some(ProviderKind::Exa)),
            )
            .await
            .unwrap();
        assert_eq!(reply.text, "private report");
        assert!(store.recent_debug(10).await.unwrap().is_empty());
        router
            .call(Capability::DeepResearch, &input, Some(ProviderKind::Exa))
            .await
            .unwrap();
        assert_eq!(store.recent_debug(10).await.unwrap().len(), 1);
        store.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn web_image_budget_is_separate_and_daily() {
        let bucket = Bucket {
            provider: Provider::new(ProviderKind::GeminiWeb),
            conn: Conn::Web(wreq::Client::new(), Vec::new()),
            key: String::new(),
            label: "gemini-1".into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 10,
            dr_reset: Reset::Daily,
            pinned: false,
            dr_pinned: false,
            proxy: None,
        };
        assert_eq!(
            budget(&bucket, Capability::Image),
            ("gemini-1#image".into(), 100, false, Reset::Daily)
        );
        assert_eq!(
            budget(&bucket, Capability::Search),
            ("gemini-1".into(), 100, false, Reset::Monthly)
        );
    }

    #[test]
    fn unavailable_calls_explain_provider_setup() {
        for cap in [
            Capability::Search,
            Capability::Read,
            Capability::Browser,
            Capability::DeepResearch,
        ] {
            let text = unavailable(cap, None).to_string();
            assert!(text.contains("Fetchira settings"));
            assert!(text.contains(providers::order(cap)[0].as_str()));
            assert!(!text.contains("upgrade") && !text.contains("https://"));
        }
        assert!(unavailable(Capability::Read, Some(ProviderKind::Exa))
            .to_string()
            .contains("exa"));
    }

    #[tokio::test]
    async fn cancelling_provider_call_refunds_its_reservation() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(serde_json::json!({"results":[]})),
            )
            .mount(&server)
            .await;
        let path = std::env::temp_dir().join(format!(
            "fetchira_cancelled_provider_{}.db",
            rand::random::<u64>()
        ));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let bucket = Bucket {
            provider: Provider::with_base(ProviderKind::Tavily, server.uri()),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: "cancelled".into(),
            quota: 1,
            reset: Reset::Daily,
            dr_quota: 0,
            dr_reset: Reset::Daily,
            pinned: true,
            dr_pinned: true,
            proxy: None,
        };
        let router = std::sync::Arc::new(Router::from_parts(vec![bucket], store.clone()));
        let task = tokio::spawn(async move {
            router
                .call(
                    Capability::Search,
                    &Input {
                        query: Some("test".into()),
                        ..Default::default()
                    },
                    Some(ProviderKind::Tavily),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let period = period_key(Reset::Daily);
        assert_eq!(store.usage_for("cancelled", &period).await.unwrap().used, 1);
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while store.usage_for("cancelled", &period).await.unwrap().used != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(store
            .reserve("tavily", "cancelled", 1, &period, 1, None)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn api_provider_poll_session_keeps_its_budget() {
        use wiremock::MockServer;
        let server = MockServer::start().await;
        let path =
            std::env::temp_dir().join(format!("fetchira_spent_poll_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let period = period_key(Reset::Daily);
        store.record("tavily", "spent", &period, 1).await.unwrap();
        store
            .record("tavily", "spent#dr", &period, 1)
            .await
            .unwrap();
        let bucket = Bucket {
            provider: Provider::with_base(ProviderKind::Tavily, server.uri()),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: "spent".into(),
            quota: 1,
            reset: Reset::Daily,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: true,
            dr_pinned: true,
            proxy: None,
        };
        let router = Router::from_parts(vec![bucket], store);
        let input = Input {
            query: Some("test".into()),
            session: Some("dr|poll|x".into()),
            ..Default::default()
        };
        for cap in [Capability::Search, Capability::DeepResearch] {
            let _ = router.call(cap, &input, Some(ProviderKind::Tavily)).await;
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_account_waits_behind_healthy_ones() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let (bad, good) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&bad)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"title": "t", "url": "https://a.test", "content": "c"}]
            })))
            .mount(&good)
            .await;
        let path =
            std::env::temp_dir().join(format!("fetchira_demote_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let bucket = |label: &str, base: String, quota| Bucket {
            provider: Provider::with_base(ProviderKind::Tavily, base),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota,
            reset: Reset::Daily,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: true,
            dr_pinned: true,
            proxy: None,
        };
        let router = Router::from_parts(
            vec![
                bucket("bad", bad.uri(), 100),
                bucket("good", good.uri(), 10),
            ],
            store.clone(),
        );
        let input = Input {
            query: Some("q".into()),
            ..Default::default()
        };
        for _ in 0..2 {
            router.call(Capability::Search, &input, None).await.unwrap();
        }
        assert_eq!(bad.received_requests().await.unwrap().len(), 1);
        assert_eq!(good.received_requests().await.unwrap().len(), 2);

        store
            .set_cooldown("good#down", FAILED_DEMOTION)
            .await
            .unwrap();
        router.call(Capability::Search, &input, None).await.unwrap();
        assert_eq!(bad.received_requests().await.unwrap().len(), 2);
        assert!(store
            .cooldown_remaining("good#down")
            .await
            .unwrap()
            .is_none());
    }

    async fn gemini_mock() -> wiremock::MockServer {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let page = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1","FdrFJe":"fs1","TuX5cc":"en"};</script>"#;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(page))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn guest_gemini_loses_only_the_refused_tool() {
        let server = gemini_mock().await;
        let store = rank_store("guest").await;
        let router = Router::from_parts(
            vec![web_bucket(
                ProviderKind::GeminiWeb,
                "gemini-1",
                server.uri(),
            )],
            store.clone(),
        );
        for (cap, tool) in [
            (Capability::Image, "gemini-1#image#down"),
            (Capability::DeepResearch, "gemini-1#dr#down"),
        ] {
            assert!(router.call(cap, &q(), None).await.is_err());
            assert!(store.cooldown_until(tool).await.unwrap().is_some());
        }
        for label in ["gemini-1#rejected", "gemini-1#down"] {
            assert!(store.cooldown_until(label).await.unwrap().is_none());
        }
        assert!(router.call(Capability::Search, &q(), None).await.is_err());
        let rejected = store.cooldown_until("gemini-1#rejected").await.unwrap();
        assert!(rejected.is_some());
    }

    #[tokio::test]
    async fn refused_argument_moves_to_the_next_provider() {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let (gemini, sibling, exa) = (
            gemini_mock().await,
            gemini_mock().await,
            MockServer::start().await,
        );
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"output": {"content": "report"}})),
            )
            .mount(&exa)
            .await;
        let store = rank_store("refused").await;
        let web = |label: &str, uri| web_bucket(ProviderKind::GeminiWeb, label, uri);
        let router = Router::from_parts(
            vec![
                web("gemini-1", gemini.uri()),
                web("gemini-2", sibling.uri()),
            ],
            store.clone(),
        );
        let input = Input {
            session: Some("dr|poll|bad".into()),
            ..q()
        };
        let refusal = router.call(Capability::DeepResearch, &input, None).await;
        assert!(matches!(refusal, Err(Error::Config(m)) if m.contains("invalid session")));
        assert!(sibling.received_requests().await.unwrap().is_empty());
        let down = store.cooldown_until("gemini-1#dr#down").await.unwrap();
        assert!(down.is_none());

        let router = Router::from_parts(
            vec![
                web("gemini-1", gemini.uri()),
                api_bucket(ProviderKind::Exa, "exa-1", exa.uri(), 100),
            ],
            store,
        );
        let reply = router.call(Capability::DeepResearch, &input, None).await;
        assert_eq!(reply.unwrap().text, "report");
    }

    #[tokio::test]
    async fn stalled_provider_skips_its_other_accounts() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let (slow, healthy) = (MockServer::start().await, search_mock().await);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&slow)
            .await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let stalled = |label: &str| Bucket {
            conn: Conn::Api(client.clone()),
            ..api_bucket(ProviderKind::Tavily, label, slow.uri(), 100)
        };
        let router = Router::from_parts(
            vec![
                stalled("tavily-1"),
                stalled("tavily-2"),
                api_bucket(ProviderKind::Serper, "serper-1", healthy.uri(), 100),
            ],
            rank_store("stalled").await,
        )
        .with_priority(Priority {
            search: vec![ProviderKind::Tavily, ProviderKind::Serper],
            ..Default::default()
        });
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!(posts(&slow).await, 1);

        let cut = capped::<()>(
            Some(Duration::from_millis(1)),
            ProviderKind::Tavily,
            std::future::pending(),
        )
        .await;
        assert!(timed_out(&cut.unwrap_err()));
        let cap = |mode: Option<&str>| {
            let page = Input {
                mode: mode.map(str::to_string),
                ..Default::default()
            };
            stall_cap(Capability::Read, None, &page)
        };
        assert_eq!(cap(None), Some(Duration::from_secs(20)));
        assert_eq!(cap(Some("extract")), None);
    }

    #[tokio::test]
    async fn dead_page_leaves_the_account_healthy() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let store = rank_store("dead_page").await;
        let bucket = |kind, label: &str| api_bucket(kind, label, server.uri(), 100);
        let router = Router::from_parts(
            vec![
                bucket(ProviderKind::Firecrawl, "firecrawl-1"),
                bucket(ProviderKind::Tavily, "tavily-1"),
            ],
            store.clone(),
        );
        let page = |mode: Option<&str>| Input {
            url: Some("https://a.test".into()),
            mode: mode.map(str::to_string),
            ..Default::default()
        };
        let down = || async {
            let mut out = Vec::new();
            for label in ["firecrawl-1#down", "tavily-1#down"] {
                out.push(store.cooldown_until(label).await.unwrap().is_some());
            }
            out
        };
        for (status, mode, benched) in [
            (200, None, false),
            (404, None, false),
            (422, None, false),
            (408, None, false),
            (423, None, false),
            (200, Some("screenshot"), false),
            (500, None, true),
        ] {
            server.reset().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({})))
                .mount(&server)
                .await;
            let res = router.call(Capability::Read, &page(mode), None).await;
            assert!(res.is_err());
            assert_eq!(down().await, [benched; 2], "{status} {mode:?}");
        }
    }

    async fn reader(status: u16, body: serde_json::Value) -> wiremock::MockServer {
        use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    async fn read_through(
        name: &str,
        readers: &[(ProviderKind, &wiremock::MockServer)],
        hanging: &[&wiremock::MockServer],
    ) -> (Result<Reply>, Vec<usize>, Vec<bool>) {
        let store = rank_store(name).await;
        let impatient = reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let buckets = readers
            .iter()
            .map(|(kind, server)| {
                let mut b = api_bucket(*kind, kind.as_str(), server.uri(), 100);
                if hanging.iter().any(|h| std::ptr::eq(*h, *server)) {
                    b.conn = Conn::Api(impatient.clone());
                }
                b
            })
            .collect();
        let router = Router::from_parts(buckets, store.clone()).with_priority(Priority {
            read: readers
                .iter()
                .map(|(kind, _)| *kind)
                .filter(|kind| !kind.supports(Capability::Browser))
                .collect(),
            ..Default::default()
        });
        let page = Input {
            url: Some("http://localhost/page".into()),
            ..Default::default()
        };
        let reply = router.call(Capability::Read, &page, None).await;
        let (mut asked, mut down) = (Vec::new(), Vec::new());
        for (kind, server) in readers {
            asked.push(server.received_requests().await.unwrap().len());
            let label = format!("{}#down", kind.as_str());
            let until = store.cooldown_until(&label).await.unwrap().unwrap_or(0);
            let short = HUNG_DEMOTION.as_millis() as i64;
            down.push(until > chrono::Utc::now().timestamp_millis() + short);
        }
        (reply, asked, down)
    }

    #[tokio::test]
    async fn a_dead_url_ends_the_read_once_confirmed() {
        use serde_json::json;
        use ProviderKind::*;
        let no_dns = reader(
            200,
            json!({"success": false, "code": "SCRAPE_DNS_RESOLUTION_ERROR", "error": "DNS"}),
        )
        .await;
        let no_host = reader(
            200,
            json!({"results": [], "errors": [{"error": "invalid_url"}]}),
        )
        .await;
        let page = reader(200, json!({"data": {"content": "the page"}})).await;
        let browser = reader(200, json!({"content": {"markdown": "rendered"}})).await;
        let (reply, asked, down) = read_through(
            "no_host",
            &[
                (Firecrawl, &no_dns),
                (Tinyfish, &no_host),
                (Jina, &page),
                (Steel, &browser),
            ],
            &[],
        )
        .await;
        let e = reply.unwrap_err();
        assert!(
            matches!(&e, Error::DeadPage(m) if m.contains("firecrawl, tinyfish")),
            "{e}"
        );
        assert_eq!((asked, down), (vec![1, 1, 0, 0], vec![false; 4]));

        let missing = reader(410, json!({"code": "RESP002"})).await;
        let also_missing = reader(
            200,
            json!({"errors": [{"error": "page_not_found", "status": 404}]}),
        )
        .await;
        let blank = reader(200, json!({"data": {"markdown": ""}})).await;
        let failing = reader(500, json!({})).await;
        for (name, browser, text) in [
            ("scripted", Some(&browser), "rendered"),
            ("broken_browser", Some(&failing), "the page"),
            ("no_browser", None, "the page"),
        ] {
            let mut readers = vec![
                (Zenrows, &missing),
                (Firecrawl, &blank),
                (Tinyfish, &also_missing),
                (Jina, &page),
            ];
            readers.extend(browser.map(|b| (Steel, b)));
            let (reply, ..) = read_through(name, &readers, &[]).await;
            assert_eq!(reply.unwrap().text, text, "{name}");
            readers.retain(|(kind, _)| *kind != Jina);
            if name != "scripted" {
                let (reply, ..) = read_through(name, &readers, &[]).await;
                assert!(
                    matches!(reply, Err(Error::DeadPage(m)) if m.contains("zenrows, tinyfish")),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_dead_url_still_fails_over() {
        use serde_json::json;
        use ProviderKind::*;
        let page = reader(200, json!({"data": {"content": "the page"}})).await;
        let no_host = reader(422, json!({"message": "'a.test' could not be resolved"})).await;
        let missing = reader(404, json!({"code": "RESP002"})).await;
        let also_missing = reader(400, json!({"code": "FETCH_TARGET_NOT_FOUND"})).await;
        let refused = reader(502, json!({"code": "target_unreachable"})).await;
        let unreachable = reader(
            200,
            json!({"markdown": "# 479 Destination Unreachable\n\n"}),
        )
        .await;
        for (name, readers) in [
            ("one_claim", vec![(Zenrows, &no_host), (Jina, &page)]),
            (
                "unreachable",
                vec![
                    (Scrapingant, &unreachable),
                    (Keenable, &refused),
                    (Jina, &page),
                ],
            ),
            (
                "two_kinds",
                vec![(Zenrows, &no_host), (Linkup, &missing), (Jina, &page)],
            ),
            (
                "soft_404",
                vec![(Zenrows, &missing), (Linkup, &also_missing), (Jina, &page)],
            ),
        ] {
            let (reply, ..) = read_through(name, &readers, &[]).await;
            assert_eq!(reply.unwrap().text, "the page", "{name}");
        }
        let agreed = reader(500, json!({"message": "net::ERR_NAME_NOT_RESOLVED"})).await;
        let (reply, ..) = read_through(
            "with_browser",
            &[(Zenrows, &no_host), (Steel, &agreed)],
            &[],
        )
        .await;
        assert!(matches!(reply, Err(Error::DeadPage(m)) if m.contains("zenrows, browser")));
        let busy = reader(429, json!({})).await;
        for claim in [&no_host, &missing] {
            let (reply, ..) =
                read_through("one_witness", &[(Zenrows, claim), (Jina, &busy)], &[]).await;
            assert!(matches!(reply, Err(Error::RateLimit { .. })));
        }

        let url = "https://a.test/ERR_NAME_NOT_RESOLVED";
        let echo = Error::Provider {
            provider: "jina",
            status: 422,
            body: format!("{url} took too long"),
        };
        assert!(page_fault(&echo, url).is_none());
        assert!(page_fault(&echo, "").is_some());
        for body in [
            "net::ERR_CONNECTION_REFUSED",
            "Navigation failed: Chrome error page",
            "page failed to load",
            "Timed out",
        ] {
            let refused = Error::Provider {
                provider: "browserless",
                status: 0,
                body: body.into(),
            };
            assert!(
                page_fault(&refused, url) == Some(Fault::Unreachable),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn a_hosted_read_never_tells_what_local_dns_knows() {
        let claim = reader(422, serde_json::json!({"message": "could not be resolved"})).await;
        let router = Router::from_parts(
            vec![api_bucket(
                ProviderKind::Zenrows,
                "zenrows-1",
                claim.uri(),
                100,
            )],
            rank_store("hosted_dns").await,
        );
        let page = Input {
            url: Some("http://intranet.invalid/".into()),
            ..Default::default()
        };
        let reply = crate::usage::HOSTED_REQUEST_ID
            .scope("test".into(), router.call(Capability::Read, &page, None))
            .await;
        assert!(matches!(reply, Err(Error::Provider { status: 422, .. })));
    }

    #[tokio::test]
    async fn a_hanging_page_goes_to_the_browser_and_benches_only_with_proof() {
        use serde_json::json;
        use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
        use ProviderKind::*;
        let hang = || async {
            let server = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
                .mount(&server)
                .await;
            server
        };
        let (one, two, stuck) = (hang().await, hang().await, hang().await);
        let hanging = [&one, &two, &stuck];
        let page = reader(200, json!({"data": {"content": "the page"}})).await;
        let browser = reader(200, json!({"content": {"markdown": "rendered"}})).await;
        for (name, browser, benched) in [("rendered", &browser, true), ("dead", &stuck, false)] {
            let (reply, asked, down) = read_through(
                name,
                &[
                    (Keenable, &one),
                    (Linkup, &two),
                    (Jina, &page),
                    (Steel, browser),
                ],
                &hanging,
            )
            .await;
            assert_eq!(asked[2..], [0, 1], "{name}");
            assert_eq!(down, [benched, benched, false, false], "{name}");
            match reply {
                Ok(reply) => assert_eq!(reply.text, "rendered"),
                Err(e) => assert!(e.to_string().contains("keenable, linkup"), "{e}"),
            }
        }
        let broken = [(Keenable, &one), (Linkup, &two), (Jina, &page)];
        let (reply, _, down) = read_through("no_browser", &broken, &hanging).await;
        assert_eq!(reply.unwrap().text, "the page");
        assert_eq!(down, [true, true, false]);
        let broken_browser = reader(500, json!({})).await;
        let (reply, ..) = read_through(
            "third_hang",
            &[
                (Keenable, &one),
                (Linkup, &two),
                (Exa, &stuck),
                (Jina, &page),
                (Steel, &broken_browser),
            ],
            &hanging,
        )
        .await;
        let e = reply.unwrap_err();
        assert!(
            matches!(&e, Error::DeadPage(m) if m.contains("keenable, linkup, exa")),
            "{e}"
        );
        let reset = reader(500, json!({"error": "net::ERR_CONNECTION_RESET"})).await;
        let unloaded = reader(500, json!({"error": "page failed to load"})).await;
        let refused = [
            (Keenable, &one),
            (Linkup, &two),
            (Jina, &page),
            (Hyperbrowser, &reset),
            (Browserless, &unloaded),
        ];
        let (reply, ..) = read_through("quick_browsers", &refused, &hanging).await;
        assert_eq!(reply.unwrap().text, "the page");
        let hung = [
            (Keenable, &one),
            (Hyperbrowser, &stuck),
            (Steel, &broken_browser),
        ];
        let (reply, ..) = read_through("hung_browser", &hung, &hanging).await;
        assert!(matches!(reply, Err(Error::DeadPage(m)) if m.contains("keenable, browser")));
        let missing = reader(410, json!({"code": "RESP002"})).await;
        let also_missing = reader(400, json!({"code": "FETCH_TARGET_NOT_FOUND"})).await;
        let blank = reader(200, json!({"data": {"markdown": ""}})).await;
        let readers = [
            (Zenrows, &missing),
            (Firecrawl, &blank),
            (Linkup, &also_missing),
            (Jina, &page),
            (Steel, &stuck),
        ];
        let (reply, ..) = read_through("stuck_browser", &readers, &hanging).await;
        assert_eq!(reply.unwrap().text, "the page");
        let spent = reader(402, json!({"error": "no credits"})).await;
        let (reply, ..) =
            read_through("one_hung", &[(Keenable, &one), (Exa, &spent)], &hanging).await;
        assert!(matches!(reply, Err(Error::QuotaExceeded(_))));
    }

    #[tokio::test]
    async fn an_abandoned_read_marks_the_stall_and_a_forced_one_spares_the_reader() {
        use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
        use ProviderKind::*;
        let hang = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&hang)
            .await;
        let gone = reader(410, serde_json::json!({"code": "RESP002"})).await;
        let store = rank_store("abandoned").await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let router = Router::from_parts(
            vec![
                Bucket {
                    conn: Conn::Api(client),
                    ..api_bucket(Keenable, "keenable-1", hang.uri(), 100)
                },
                api_bucket(Jina, "jina-1", hang.uri(), 100),
                api_bucket(Zenrows, "zenrows-1", gone.uri(), 100),
            ],
            store.clone(),
        )
        .with_priority(Priority {
            read: vec![Keenable, Jina],
            ..Default::default()
        });
        let page = Input {
            url: Some("http://localhost/page".into()),
            ..Default::default()
        };
        let read = router.call(Capability::Read, &page, None);
        let cut = tokio::time::timeout(Duration::from_secs(2), read).await;
        assert!(cut.is_err());
        let forced = router.call(Capability::Read, &page, Some(Zenrows)).await;
        assert!(matches!(forced, Err(Error::Provider { status: 410, .. })));
        for (label, marked) in [("keenable-1#down", true), ("zenrows-1#down", false)] {
            let until = store.cooldown_until(label).await.unwrap();
            assert_eq!(until.is_some(), marked, "{label}");
        }

        let period = period_key(Reset::Monthly);
        for (label, spent) in [
            ("jina-1", false),
            ("jina-1", true),
            ("jina-1#rejected", false),
        ] {
            store.set_cooldown(label, FAILED_DEMOTION).await.unwrap();
            if spent {
                store.mark_exhausted("jina", label, &period).await.unwrap();
            }
            let router = Router::from_parts(
                vec![
                    api_bucket(Zenrows, "zenrows-1", gone.uri(), 100),
                    api_bucket(Jina, "jina-1", hang.uri(), 100),
                ],
                store.clone(),
            )
            .with_priority(Priority {
                read: vec![Zenrows, Jina],
                ..Default::default()
            });
            let reply = router.call(Capability::Read, &page, None).await;
            assert!(
                matches!(reply, Err(Error::Provider { status: 410, .. })),
                "{label} {spent}"
            );
        }
    }

    async fn search_mock() -> wiremock::MockServer {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"title": "t", "url": "https://a.test", "content": "c"}],
                "organic": [{"title": "t", "link": "https://a.test", "snippet": "c"}]
            })))
            .mount(&server)
            .await;
        server
    }

    async fn posts(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count()
    }

    async fn rank_store(name: &str) -> Store {
        let path =
            std::env::temp_dir().join(format!("fetchira_rank_{name}_{}.db", rand::random::<u64>()));
        Store::open(path.to_str().unwrap()).await.unwrap()
    }

    async fn reading(store: &Store, label: &str, remaining: i64, paid: i64, hours: i64) {
        let bal = LiveBalance {
            remaining,
            total: remaining,
            usd: None,
            paid,
            reset_at: Some(chrono::Utc::now().timestamp_millis() + hours * 3_600_000),
        };
        store
            .save_live(label, &period_key(Reset::Monthly), &bal)
            .await
            .unwrap();
    }

    fn web_bucket(kind: ProviderKind, label: &str, base: String) -> Bucket {
        Bucket {
            conn: Conn::Web(wreq::Client::new(), Vec::new()),
            key: String::new(),
            ..api_bucket(kind, label, base, 100)
        }
    }

    fn api_bucket(kind: ProviderKind, label: &str, base: String, quota: i64) -> Bucket {
        Bucket {
            provider: Provider::with_base(kind, base),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota,
            reset: Reset::Monthly,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: true,
            dr_pinned: true,
            proxy: None,
        }
    }

    fn q() -> Input {
        Input {
            query: Some("q".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn soonest_expiring_account_of_a_provider_goes_first() {
        let (small, big) = (search_mock().await, search_mock().await);
        let store = rank_store("inversion").await;
        reading(&store, "small", 50, 0, 4).await;
        reading(&store, "big", 1000, 0, 600).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "big", big.uri(), 1000),
                api_bucket(ProviderKind::Tavily, "small", small.uri(), 100),
            ],
            store,
        );
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&small).await, posts(&big).await), (1, 0));
    }

    fn seat(b: &Bucket, rem: i64, mins: i64) -> Seat<'_> {
        let now = chrono::Utc::now().timestamp_millis();
        let live = LiveRow {
            period: period_key(b.reset),
            used_at_fetch: 0,
            used_now: 0,
            remaining: rem,
            total: rem,
            usd: None,
            paid: 0,
            reset_at: Some(now + mins * 60_000),
            fetched_at: now,
        };
        (b, Rank::default(), rem, Some(live), b.reset)
    }

    #[tokio::test]
    async fn accounts_of_a_provider_rank_by_the_minute() {
        let router = Router::from_parts(Vec::new(), rank_store("minutes").await);
        let b = api_bucket(ProviderKind::Tavily, "tavily-1", String::new(), 1000);
        let now = chrono::Utc::now();
        let rank = |mins| router.rank_account(Capability::Search, &seat(&b, 1000, mins), 0.0, now);
        assert!(rank(61) < rank(119));
    }

    #[tokio::test]
    async fn surplus_covers_everything_our_pace_cannot_use_up() {
        let router = Router::from_parts(Vec::new(), rank_store("surplus").await);
        let monthly = api_bucket(ProviderKind::Firecrawl, "firecrawl-1", String::new(), 1000);
        let daily = Bucket {
            reset: Reset::Daily,
            ..api_bucket(ProviderKind::Tinyfish, "tinyfish-1", String::new(), 12_000)
        };
        let now = chrono::Utc::now();
        let hours = |cap, seats: &[Seat]| router.surplus(cap, seats, now).round();
        let (early, late) = (seat(&monthly, 15, 600), seat(&monthly, 30, 1200));
        assert_eq!(hours(Capability::Search, &[seat(&monthly, 15, 600)]), 0.0);
        assert_eq!(hours(Capability::Search, &[seat(&monthly, 30, 1200)]), 0.0);
        assert_eq!(hours(Capability::Search, &[late, early]), 20.0);

        let refill = [seat(&daily, 12_000, 600)];
        assert_eq!(hours(Capability::Search, &refill), 0.0);
        assert_eq!(hours(Capability::DeepResearch, &refill), 10.0);
        let kept = |cap| router.rank_account(cap, &refill[0], 10.5, now).kept;
        assert!(kept(Capability::Search) && !kept(Capability::DeepResearch));
    }

    #[tokio::test]
    async fn same_horizon_providers_keep_the_benchmark_order() {
        let (tavily, serper) = (search_mock().await, search_mock().await);
        let store = rank_store("horizon").await;
        reading(&store, "tavily-1", 50, 0, 600).await;
        reading(&store, "serper-1", 100, 0, 600).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
            ],
            store,
        );
        for _ in 0..3 {
            router.call(Capability::Search, &q(), None).await.unwrap();
        }
        assert_eq!((posts(&tavily).await, posts(&serper).await), (3, 0));
    }

    #[tokio::test]
    async fn expiring_allowances_keep_the_benchmark_order() {
        let (tavily, serper) = (search_mock().await, search_mock().await);
        let store = rank_store("benchmark").await;
        reading(&store, "tavily-1", 5000, 0, 600).await;
        reading(&store, "serper-1", 5000, 0, 2).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 5000),
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 5000),
            ],
            store,
        );
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 0));
    }

    #[tokio::test]
    async fn healthy_sibling_answers_before_a_spent_account_is_read() {
        let (spent, funded) = (search_mock().await, search_mock().await);
        let store = rank_store("sibling").await;
        let period = period_key(Reset::Monthly);
        store
            .mark_exhausted("tavily", "tavily-1", &period)
            .await
            .unwrap();
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "tavily-1", spent.uri(), 100),
                api_bucket(ProviderKind::Tavily, "tavily-2", funded.uri(), 100),
            ],
            store,
        );
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert!(spent.received_requests().await.unwrap().is_empty());
        assert_eq!(posts(&funded).await, 1);
    }

    #[tokio::test]
    async fn wasting_allowance_beats_quality_unless_priority_is_set() {
        let (tavily, serper) = (search_mock().await, search_mock().await);
        let store = rank_store("waste").await;
        reading(&store, "tavily-1", 100, 0, 600).await;
        reading(&store, "serper-1", 100, 0, 2).await;
        let buckets = || {
            vec![
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
            ]
        };
        Router::from_parts(buckets(), store.clone())
            .call(Capability::Search, &q(), None)
            .await
            .unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (0, 1));

        Router::from_parts(buckets(), store)
            .with_priority(Priority {
                search: vec![ProviderKind::Tavily],
                ..Default::default()
            })
            .call(Capability::Search, &q(), None)
            .await
            .unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 1));
    }

    #[tokio::test]
    async fn free_spending_puts_paid_credits_last() {
        let (tavily, serper) = (search_mock().await, search_mock().await);
        let store = rank_store("spend").await;
        reading(&store, "serper-1", 100, 0, 600).await;
        let once = || Bucket {
            reset: Reset::Once,
            ..api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100)
        };
        let serper_bucket = || api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100);
        let router = Router::from_parts(vec![once(), serper_bucket()], store.clone());
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 0));

        let mut router = Router::from_parts(vec![once(), serper_bucket()], store.clone());
        router.spend = Spend::Free;
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 1));

        reading(&store, "tavily-2", 75, 75, 600).await;
        let payg = api_bucket(ProviderKind::Tavily, "tavily-2", tavily.uri(), 1000);
        let mut router = Router::from_parts(vec![payg, serper_bucket()], store);
        router.spend = Spend::Free;
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 2));
    }

    #[tokio::test]
    async fn free_spending_outranks_native_filters() {
        let (tavily, firecrawl) = (search_mock().await, search_mock().await);
        let store = rank_store("free_native").await;
        reading(&store, "firecrawl-1", 100, 0, 600).await;
        let once = Bucket {
            reset: Reset::Once,
            ..api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100)
        };
        let monthly = api_bucket(ProviderKind::Firecrawl, "firecrawl-1", firecrawl.uri(), 100);
        let mut router = Router::from_parts(vec![once, monthly], store);
        router.spend = Spend::Free;
        let scoped = Input {
            domains: Some(vec!["a.test".into()]),
            ..q()
        };
        router
            .call(Capability::Search, &scoped, None)
            .await
            .unwrap();
        assert_eq!((posts(&tavily).await, posts(&firecrawl).await), (0, 1));
    }

    #[tokio::test]
    async fn niche_topic_ranks_inside_its_block() {
        let (tavily, serper, firecrawl) = (
            search_mock().await,
            search_mock().await,
            search_mock().await,
        );
        let store = rank_store("niche").await;
        reading(&store, "tavily-1", 100, 0, 2).await;
        reading(&store, "serper-1", 100, 0, 600).await;
        reading(&store, "firecrawl-1", 100, 0, 1).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Firecrawl, "firecrawl-1", firecrawl.uri(), 100),
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
            ],
            store,
        );
        let news = Input {
            topic: Some("news".into()),
            ..q()
        };
        router.call(Capability::Search, &news, None).await.unwrap();
        assert_eq!(
            (
                posts(&tavily).await,
                posts(&serper).await,
                posts(&firecrawl).await
            ),
            (1, 0, 0)
        );
    }

    #[tokio::test]
    async fn slow_provider_waits_until_its_latency_ages_out() {
        let (tavily, serper) = (search_mock().await, search_mock().await);
        let store = rank_store("latency").await;
        reading(&store, "tavily-1", 100, 0, 600).await;
        reading(&store, "serper-1", 100, 0, 600).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
            ],
            store,
        );
        let now = chrono::Utc::now().timestamp_millis();
        let slow = |at| {
            router
                .latency
                .lock()
                .unwrap()
                .insert((Capability::Search, ProviderKind::Tavily), (8_000.0, at));
        };
        slow(now);
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (0, 1));
        assert!(!router.degraded(Capability::Read, ProviderKind::Tavily));

        slow(now - LATENCY_WINDOW - 1);
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 1));
        assert!(!router.degraded(Capability::Search, ProviderKind::Tavily));
    }

    #[tokio::test]
    async fn only_plain_calls_count_towards_latency() {
        let server = search_mock().await;
        let router = Router::from_parts(
            vec![api_bucket(
                ProviderKind::Firecrawl,
                "firecrawl-1",
                server.uri(),
                100,
            )],
            rank_store("plain_latency").await,
        );
        for (mode, samples) in [(Some("extract"), 0), (None, 1)] {
            let page = Input {
                url: Some("https://a.test".into()),
                mode: mode.map(str::to_string),
                ..Default::default()
            };
            let _ = router.call(Capability::Read, &page, None).await;
            assert_eq!(router.latency.lock().unwrap().len(), samples, "{mode:?}");
        }
    }

    #[test]
    fn latency_seeds_from_recent_routes_only() {
        let now = chrono::Utc::now();
        let row = |provider: &str, mins: i64, latency_ms| RouteRow {
            id: 0,
            ts: (now - chrono::Duration::minutes(mins)).to_rfc3339(),
            capability: "search".into(),
            provider: provider.into(),
            label: String::new(),
            status: 200,
            latency_ms,
            fail_from: None,
            fail_code: None,
            niche: String::new(),
            debug_id: None,
            plain: true,
        };
        let routes = [
            row("serper", 30, 9_000),
            row("tavily", 30, 100),
            row("tavily", 5, 9_000),
            row("tavily", 1, 9_000),
        ];
        let seeded = seed_latency(&routes, now.timestamp_millis());
        assert!(!seeded.contains_key(&(Capability::Search, ProviderKind::Serper)));
        let (ms, _) = seeded[&(Capability::Search, ProviderKind::Tavily)];
        assert_eq!(ms, 9_000.0);
        let (since, calls) = seed_calls(&routes, now.timestamp_millis());
        assert_eq!(calls.len(), 4);
        assert!(now.timestamp_millis() - since >= 30 * 60_000);
    }

    #[tokio::test]
    async fn reads_on_a_shared_budget_slow_the_search_pace() {
        let b = api_bucket(ProviderKind::Firecrawl, "firecrawl-1", String::new(), 100);
        let router = Router::from_parts(Vec::new(), rank_store("shared").await);
        let now = chrono::Utc::now();
        let seats = [seat(&b, 100, 600)];
        let surplus = || router.surplus(Capability::Search, &seats, now);
        let read = |label: &str| {
            let call = (now.timestamp_millis(), label.to_string(), Capability::Read);
            router.calls.lock().unwrap().1.extend(vec![call; 50]);
        };
        assert!(surplus() > 0.0);
        read("firecrawl-2");
        assert!(surplus() > 0.0);
        read("firecrawl-1");
        assert_eq!(surplus(), 0.0);
    }

    #[tokio::test]
    async fn an_old_burst_leaves_the_pace() {
        let b = api_bucket(ProviderKind::Tavily, "tavily-1", String::new(), 1000);
        let router = Router::from_parts(Vec::new(), rank_store("burst").await);
        let now = chrono::Utc::now();
        let burst = |days: i64| {
            let at = now.timestamp_millis() - days * PACE_WINDOW;
            let call = (at, "tavily-1".to_string(), Capability::Search);
            *router.calls.lock().unwrap() = (at, vec![call; 3000]);
            router.surplus(Capability::Search, &[seat(&b, 1000, 6000)], now)
        };
        assert_eq!(burst(1), 0.0);
        assert!(burst(9) > 0.0);
    }

    #[tokio::test]
    async fn rebuilt_router_keeps_pace_and_latency() {
        let old = Router::from_parts(Vec::new(), rank_store("carry").await);
        let call = (1, "tavily-1".to_string(), Capability::Search);
        old.calls.lock().unwrap().1.push(call.clone());
        let slow = (Capability::Search, ProviderKind::Tavily);
        old.latency.lock().unwrap().insert(slow, (8_000.0, 1));
        let new = Router::from_parts(Vec::new(), old.store.clone());
        new.carry_over(&old);
        assert_eq!(new.calls.lock().unwrap().1, [call]);
        assert!(new.latency.lock().unwrap().contains_key(&slow));
    }

    #[tokio::test]
    async fn filters_prefer_native_providers() {
        let (tavily, firecrawl) = (search_mock().await, search_mock().await);
        let store = rank_store("native").await;
        reading(&store, "tavily-1", 100, 0, 600).await;
        reading(&store, "firecrawl-1", 100, 0, 600).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
                api_bucket(ProviderKind::Firecrawl, "firecrawl-1", firecrawl.uri(), 100),
            ],
            store,
        );
        let scoped = Input {
            domains: Some(vec!["a.test".into()]),
            ..q()
        };
        router
            .call(Capability::Search, &scoped, None)
            .await
            .unwrap();
        assert_eq!((posts(&tavily).await, posts(&firecrawl).await), (1, 0));
        let _ = router.call(Capability::Search, &q(), None).await;
        assert_eq!(posts(&firecrawl).await, 1);
    }

    #[tokio::test]
    async fn spent_provider_waits_even_in_a_custom_order() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let (spent, funded) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "organic": [{"title": "t", "link": "https://a.test", "snippet": "c"}]
            })))
            .mount(&funded)
            .await;
        let path =
            std::env::temp_dir().join(format!("fetchira_spent_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let period = period_key(Reset::Monthly);
        store
            .record("tavily", "tavily-1", &period, 100)
            .await
            .unwrap();
        let bucket = |kind, label: &str, base: String| Bucket {
            provider: Provider::with_base(kind, base),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: false,
            dr_pinned: true,
            proxy: None,
        };
        let router = Router::from_parts(
            vec![
                bucket(ProviderKind::Tavily, "tavily-1", spent.uri()),
                bucket(ProviderKind::Serper, "serper-1", funded.uri()),
            ],
            store,
        )
        .with_priority(Priority {
            search: vec![ProviderKind::Tavily, ProviderKind::Serper],
            ..Default::default()
        });
        let input = Input {
            query: Some("q".into()),
            ..Default::default()
        };
        router.call(Capability::Search, &input, None).await.unwrap();
        assert!(spent.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_spent_reading_waits_for_its_reset() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let (spent, funded) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "organic": [{"title": "t", "link": "https://a.test", "snippet": "c"}]
            })))
            .mount(&funded)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&spent)
            .await;
        let path =
            std::env::temp_dir().join(format!("fetchira_stale_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let period = period_key(Reset::Monthly);
        let bal = LiveBalance {
            remaining: 50,
            total: 100,
            usd: None,
            paid: 0,
            reset_at: None,
        };
        store.save_live("tavily-1", &period, &bal).await.unwrap();
        store
            .record("tavily", "tavily-1", &period, 50)
            .await
            .unwrap();
        let bucket = |kind, label: &str, base: String| Bucket {
            provider: Provider::with_base(kind, base),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: false,
            dr_pinned: true,
            proxy: None,
        };
        let router = Router::from_parts(
            vec![
                bucket(ProviderKind::Tavily, "tavily-1", spent.uri()),
                bucket(ProviderKind::Serper, "serper-1", funded.uri()),
            ],
            store,
        )
        .with_priority(Priority {
            search: vec![ProviderKind::Tavily, ProviderKind::Serper],
            ..Default::default()
        });
        let input = Input {
            query: Some("q".into()),
            ..Default::default()
        };
        router.call(Capability::Search, &input, None).await.unwrap();
        assert!(spent.received_requests().await.unwrap().is_empty());

        let db = sqlx::SqlitePool::connect(path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("UPDATE live_quota SET fetched_at = 0")
            .execute(&db)
            .await
            .unwrap();
        router.call(Capability::Search, &input, None).await.unwrap();
        assert!(spent.received_requests().await.unwrap().is_empty());

        sqlx::query("UPDATE live_quota SET reset_at = 1")
            .execute(&db)
            .await
            .unwrap();
        router.call(Capability::Search, &input, None).await.unwrap();
        assert!(!spent.received_requests().await.unwrap().is_empty());
        assert!(router
            .store
            .cooldown_until("tavily-1#down")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn renewed_account_is_reread_and_served() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (renewed, other) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": {"usage": 0},
                "account": {"plan_usage": 0, "plan_limit": 1000}
            })))
            .mount(&renewed)
            .await;
        for server in [&renewed, &other] {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"title": "t", "url": "https://a.test", "content": "c"}],
                    "organic": [{"title": "t", "link": "https://a.test", "snippet": "c"}]
                })))
                .mount(server)
                .await;
        }
        let path =
            std::env::temp_dir().join(format!("fetchira_renewed_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        let period = period_key(Reset::Monthly);
        let bal = LiveBalance {
            remaining: 0,
            total: 1000,
            usd: None,
            paid: 0,
            reset_at: Some(chrono::Utc::now().timestamp_millis() - 3_600_000),
        };
        store.save_live("tavily-1", &period, &bal).await.unwrap();
        store
            .record("tavily", "tavily-1", &period, 100)
            .await
            .unwrap();
        let bucket = |kind, label: &str, base: String| Bucket {
            provider: Provider::with_base(kind, base),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 1,
            dr_reset: Reset::Daily,
            pinned: false,
            dr_pinned: true,
            proxy: None,
        };
        let router = Router::from_parts(
            vec![
                bucket(ProviderKind::Tavily, "tavily-1", renewed.uri()),
                bucket(ProviderKind::Serper, "serper-1", other.uri()),
            ],
            store,
        )
        .with_priority(Priority {
            search: vec![ProviderKind::Tavily, ProviderKind::Serper],
            ..Default::default()
        });
        let input = Input {
            query: Some("q".into()),
            ..Default::default()
        };
        router.call(Capability::Search, &input, None).await.unwrap();
        let posts = |reqs: Vec<wiremock::Request>| {
            reqs.iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .count()
        };
        assert_eq!(posts(renewed.received_requests().await.unwrap()), 1);
        assert_eq!(posts(other.received_requests().await.unwrap()), 0);
        let live = router.store.load_live("tavily-1").await.unwrap().unwrap();
        assert_eq!(live.reset_at, None);
    }

    #[tokio::test]
    async fn renewed_account_with_room_is_reread_once() {
        use wiremock::{
            matchers::{method, path},
            Mock, ResponseTemplate,
        };
        let (tavily, serper) = (search_mock().await, search_mock().await);
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": {"usage": 0},
                "account": {"plan_usage": 1000, "plan_limit": 1000}
            })))
            .mount(&tavily)
            .await;
        let store = rank_store("renewed_room").await;
        let period = period_key(Reset::Monthly);
        let bal = LiveBalance {
            remaining: 900,
            total: 1000,
            usd: None,
            paid: 0,
            reset_at: Some(chrono::Utc::now().timestamp_millis() - 3_600_000),
        };
        store.save_live("tavily-1", &period, &bal).await.unwrap();
        store
            .record("tavily", "tavily-1", &period, 50)
            .await
            .unwrap();
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
            ],
            store,
        )
        .with_priority(Priority {
            search: vec![ProviderKind::Tavily, ProviderKind::Serper],
            ..Default::default()
        });
        let input = q();
        let calls = (0..4).map(|_| router.call(Capability::Search, &input, None));
        for reply in futures_util::future::join_all(calls).await {
            reply.unwrap();
        }
        assert_eq!(tavily.received_requests().await.unwrap().len(), 1);
        assert_eq!(posts(&serper).await, 4);
    }

    #[tokio::test]
    async fn last_months_reading_counts_as_renewed() {
        use wiremock::{matchers::method, Mock, ResponseTemplate};
        for balance in [200, 500] {
            let (tavily, serper) = (search_mock().await, search_mock().await);
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(balance).set_body_json(serde_json::json!({
                        "account": {"plan_usage": 0, "plan_limit": 1000}
                    })),
                )
                .mount(&tavily)
                .await;
            let store = rank_store("last_month").await;
            let spent = LiveBalance {
                remaining: 0,
                total: 1000,
                usd: None,
                paid: 0,
                reset_at: None,
            };
            store
                .save_live("tavily-1", "2000-01", &spent)
                .await
                .unwrap();
            sqlx::query("UPDATE live_quota SET fetched_at = 0")
                .execute(store.pool())
                .await
                .unwrap();
            reading(&store, "serper-1", 100, 0, 600).await;
            let router = Router::from_parts(
                vec![
                    api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 100),
                    api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 100),
                ],
                store,
            );
            router.call(Capability::Search, &q(), None).await.unwrap();
            assert_eq!(
                (posts(&tavily).await, posts(&serper).await),
                (1, 0),
                "{balance}"
            );
        }
    }

    #[test]
    fn a_quota_cap_does_not_shrink_what_expires() {
        let b = api_bucket(ProviderKind::Tavily, "tavily-1", String::new(), 100);
        let mut seat = seat(&b, 1000, 600);
        seat.2 = 100;
        for (paid, used, left) in [(0, 0, 100), (950, 0, 50), (950, 20, 30)] {
            let live = seat.3.as_mut().unwrap();
            (live.paid, live.used_now) = (paid, used);
            let expires = expiring(&seat, chrono::Utc::now()).map(|(_, n)| n);
            assert_eq!(expires, Some(left));
        }
    }

    async fn grok_mock(research_left: i64) -> wiremock::MockServer {
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        for (at, body) in [
            (
                "/rest/subscriptions",
                serde_json::json!({"subscriptions": [{
                    "status": "SUBSCRIPTION_STATUS_ACTIVE",
                    "tier": "SUBSCRIPTION_TIER_SUPER_GROK_PRO"
                }]}),
            ),
            (
                "/rest/rate-limits",
                serde_json::json!({"remainingQueries": research_left, "totalQueries": 20}),
            ),
            (
                "/rest/app-chat/conversations/new",
                serde_json::json!({"result": {"response": {"modelResponse": {"message": "hi"}}}}),
            ),
        ] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_string(body.to_string()))
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn used_up_web_estimate_only_ranks() {
        let store = rank_store("estimate").await;
        let (month, day) = (period_key(Reset::Monthly), period_key(Reset::Daily));
        for (label, period) in [("grok-1", &month), ("grok-1#dr", &day)] {
            store.record("grok_web", label, period, 100).await.unwrap();
        }
        let grok = |label: &str, server: &wiremock::MockServer, pinned| Bucket {
            pinned,
            dr_pinned: pinned,
            ..web_bucket(ProviderKind::GrokWeb, label, server.uri())
        };
        for (cap, left, pinned, served) in [
            (Capability::Search, 0, false, true),
            (Capability::Search, 0, true, false),
            (Capability::DeepResearch, 5, false, true),
            (Capability::DeepResearch, 5, true, false),
            (Capability::DeepResearch, 0, false, false),
        ] {
            let server = grok_mock(left).await;
            let router = Router::from_parts(vec![grok("grok-1", &server, pinned)], store.clone());
            let reply = router.call(cap, &q(), None).await;
            assert_eq!(reply.is_ok(), served, "{cap:?} {left} {pinned}");
            store.clear_credential_cooldowns("grok-1").await.unwrap();
        }

        let (used, fresh) = (grok_mock(0).await, grok_mock(0).await);
        let router = Router::from_parts(
            vec![grok("grok-1", &used, false), grok("grok-2", &fresh, false)],
            store,
        );
        let views = router.usage_snapshot_cached().await.unwrap();
        assert!(views.iter().all(|v| !v.exhausted));
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert!(used.received_requests().await.unwrap().is_empty());
        assert_eq!(posts(&fresh).await, 1);
    }

    #[tokio::test]
    async fn unreadable_limits_are_not_asked_on_every_call() {
        use wiremock::{matchers::any, matchers::path, Mock, MockServer, ResponseTemplate};
        let (grok, exa) = (MockServer::start().await, MockServer::start().await);
        Mock::given(any())
            .respond_with(ResponseTemplate::new(403))
            .mount(&grok)
            .await;
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"output": {"content": "report"}})),
            )
            .mount(&exa)
            .await;
        for benched in [false, true] {
            let store = rank_store("unreadable_limits").await;
            let day = period_key(Reset::Daily);
            store
                .record("grok_web", "grok-1#dr", &day, 100)
                .await
                .unwrap();
            if benched {
                let hour = Duration::from_secs(3600);
                store.set_cooldown("grok-1#rejected", hour).await.unwrap();
            }
            let used = Bucket {
                dr_pinned: false,
                ..web_bucket(ProviderKind::GrokWeb, "grok-1", grok.uri())
            };
            let spare = api_bucket(ProviderKind::Exa, "exa-1", exa.uri(), 100);
            let router = Router::from_parts(vec![used, spare], store);
            let before = grok.received_requests().await.unwrap().len();
            let mut asked = Vec::new();
            for _ in 0..2 {
                router
                    .call(Capability::DeepResearch, &q(), None)
                    .await
                    .unwrap();
                asked.push(grok.received_requests().await.unwrap().len() - before);
            }
            assert_eq!(asked[0], asked[1]);
            assert_eq!(asked[0] == 0, benched);
        }
    }

    #[tokio::test]
    async fn heavy_only_research_says_how_to_use_it() {
        use wiremock::{matchers::body_string_contains, matchers::path, Mock, ResponseTemplate};
        let server = grok_mock(0).await;
        let tier = serde_json::json!({"subscriptions": [{
            "status": "SUBSCRIPTION_STATUS_ACTIVE",
            "tier": "SUBSCRIPTION_TIER_SUPER_GROK_HEAVY"
        }]});
        for (mock, body) in [
            (Mock::given(path("/rest/subscriptions")), tier),
            (
                Mock::given(path("/rest/rate-limits")).and(body_string_contains("heavy")),
                serde_json::json!({"remainingQueries": 7, "totalQueries": 20}),
            ),
        ] {
            mock.respond_with(ResponseTemplate::new(200).set_body_string(body.to_string()))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let router = Router::from_parts(
            vec![web_bucket(ProviderKind::GrokWeb, "grok-1", server.uri())],
            rank_store("heavy_only").await,
        );
        let ask = |mode: &str| Input {
            mode: Some(mode.into()),
            depth: Some("deep".into()),
            ..q()
        };
        let expert = router
            .call(Capability::DeepResearch, &ask("expert"), None)
            .await;
        assert!(expert.unwrap_err().to_string().contains("mode=heavy"));
        let heavy = router
            .call(Capability::DeepResearch, &ask("heavy"), None)
            .await;
        assert!(heavy.is_ok());
    }

    #[tokio::test]
    async fn parallel_calls_share_one_recovery() {
        use wiremock::{matchers::method, Mock, ResponseTemplate};
        for (balance, served) in [(200, 2), (500, 1)] {
            let server = search_mock().await;
            let body = serde_json::json!({"account": {"plan_usage": 0, "plan_limit": 1000}});
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(balance)
                        .set_delay(Duration::from_millis(300))
                        .set_body_json(body),
                )
                .mount(&server)
                .await;
            let store = rank_store("recovery").await;
            let period = period_key(Reset::Monthly);
            store
                .mark_exhausted("tavily", "tavily-1", &period)
                .await
                .unwrap();
            let bucket = api_bucket(ProviderKind::Tavily, "tavily-1", server.uri(), 100);
            let router = Router::from_parts(vec![bucket], store.clone());
            let input = q();
            let call = || router.call(Capability::Search, &input, None);
            let (a, b) = tokio::join!(call(), call());
            assert!([&a, &b].iter().filter(|r| r.is_ok()).count() >= served);
            for refused in [a, b].into_iter().filter_map(Result::err) {
                assert!(matches!(refused, Error::RateLimit { .. }), "{refused}");
            }
            let down = store.cooldown_until("tavily-1#down").await.unwrap();
            assert!(down.is_none());
        }
    }

    #[tokio::test]
    async fn spent_mark_ends_with_the_reset() {
        let server = search_mock().await;
        let store = rank_store("mark").await;
        let reset_at = chrono::Utc::now().timestamp_millis() + 300_000;
        let spent = LiveBalance {
            remaining: 0,
            total: 100,
            usd: None,
            paid: 0,
            reset_at: Some(reset_at),
        };
        store
            .save_live("tavily-1", &period_key(Reset::Monthly), &spent)
            .await
            .unwrap();
        let bucket = api_bucket(ProviderKind::Tavily, "tavily-1", server.uri(), 100);
        let router = Router::from_parts(vec![bucket], store.clone());
        assert!(router.call(Capability::Search, &q(), None).await.is_err());
        let down = store.cooldown_until("tavily-1#down").await.unwrap();
        assert!(down.is_some_and(|until| until < reset_at + 5_000));
    }

    #[tokio::test]
    async fn research_polls_stay_out_of_the_pace() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let page = r#"<script>window.WIZ_global_data={"SNlM0e":"at1","cfb2h":"bl1"};</script>"#;
        let mut cand = vec![serde_json::Value::Null; 31];
        cand[30] = serde_json::json!([["im_1", null, "T", "task", "# Report"]]);
        let read = serde_json::json!([[[["c_1", "r_1"], null, null, [[cand]]]]]).to_string();
        let turn = serde_json::json!([["wrb.fr", "hNvQHb", read]]);
        for (verb, body) in [
            ("GET", page.to_string()),
            ("POST", format!(")]}}'\n{turn}\n")),
        ] {
            Mock::given(method(verb))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        let store = rank_store("poll_pace").await;
        let bucket = web_bucket(ProviderKind::GeminiWeb, "gemini-1", server.uri());
        let router = Router::from_parts(vec![bucket], store.clone());
        let poll = Input {
            session: Some("dr|poll|c_1,r_1".into()),
            ..q()
        };
        let reply = router.call(Capability::DeepResearch, &poll, None).await;
        assert_eq!(reply.unwrap().text, "# Report");
        assert!(router.calls.lock().unwrap().1.is_empty());
        let routes = store.recent_routes(10).await.unwrap();
        assert_eq!(routes.len(), 1);
        assert!(seed_calls(&routes, 0).1.is_empty());
    }

    #[tokio::test]
    async fn slow_modes_do_not_seed_the_latency() {
        let server = search_mock().await;
        let bucket = api_bucket(ProviderKind::Tavily, "tavily-1", server.uri(), 100);
        let router = Router::from_parts(vec![bucket], rank_store("seed").await);
        for (depth, samples) in [(Some("deep"), 0), (None, 1)] {
            let input = Input {
                depth: depth.map(str::to_string),
                ..q()
            };
            router.call(Capability::Search, &input, None).await.unwrap();
            let routes = router.store.recent_routes(10).await.unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            assert_eq!(seed_latency(&routes, now).len(), samples, "{depth:?}");
            assert_eq!(router.latency.lock().unwrap().len(), samples, "{depth:?}");
        }
    }

    #[test]
    fn hours_to_reset_prefers_the_reported_reset() {
        let now = chrono::Utc::now();
        let soon = now.timestamp_millis() + 2 * 3_600_000;
        assert_eq!(hours_to_reset(Some(soon), Reset::Monthly, now), Some(2.0));
        assert!(hours_to_reset(None, Reset::Daily, now).unwrap() <= 24.0);
        assert!(hours_to_reset(None, Reset::Monthly, now).unwrap() <= 31.0 * 24.0);
        assert!(hours_to_reset(None, Reset::Once, now).is_none());
        assert!(hours_to_reset(Some(1), Reset::Once, now).is_none());
    }

    #[tokio::test]
    async fn missing_session_account_returns_affinity_error() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_affinity_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        let router = Router::from_parts(vec![], store);
        let label = "missing-account";
        let input = Input {
            session: Some(format!(
                "{}:opaque",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(label)
            )),
            ..Default::default()
        };
        let err = router
            .call(Capability::Search, &input, Some(ProviderKind::ChatgptWeb))
            .await
            .expect_err("missing affinity account must fail");
        assert!(matches!(
            err,
            Error::ProviderForced(message)
                if message.contains("chatgpt_web") && message.contains(label)
        ));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn refresh_session_saves_storage_updates() {
        let _guard = crate::secrets::env_lock();
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_storage_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        store
            .save_session(
                "keenable-1",
                "keenable",
                r#"{"cookies":[],"storage":{"k":"old"}}"#,
            )
            .await
            .expect("save session");
        let bucket = Bucket {
            provider: Provider::new(ProviderKind::Keenable),
            conn: Conn::Api(reqwest::Client::new()),
            key: "k".into(),
            label: "keenable-1".into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 0,
            dr_reset: Reset::Monthly,
            pinned: false,
            dr_pinned: false,
            proxy: None,
        };
        let router = Router::from_parts(vec![bucket], store);
        router
            .refresh_session(
                &router.buckets[0],
                &[("k".into(), "new".into()), ("sso".into(), "x".into())],
            )
            .await;
        let raw = router
            .store
            .load_session("keenable-1")
            .await
            .expect("load session")
            .expect("stored session");
        let sess = web::parse_session(&raw);
        assert_eq!(sess.storage.len(), 1);
        assert_eq!(sess.storage["k"], "new");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn rejected_dashboard_session_is_dropped() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::secrets::env_lock();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bff/organization/balance"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bff/organization/balance"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_dead_session_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        let sess = web::Session {
            storage: [(
                providers::keenable::STORAGE_KEY.to_string(),
                serde_json::json!({"access_token": "a", "expires_at": 9_999_999_999i64})
                    .to_string(),
            )]
            .into(),
            ..Default::default()
        };
        store
            .save_session(
                "keenable-1",
                "keenable",
                &serde_json::to_string(&sess).expect("session json"),
            )
            .await
            .expect("save session");
        let bucket = Bucket {
            provider: Provider::with_base(ProviderKind::Keenable, server.uri()),
            conn: Conn::Api(reqwest::Client::new()),
            key: "k".into(),
            label: "keenable-1".into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 0,
            dr_reset: Reset::Monthly,
            pinned: false,
            dr_pinned: false,
            proxy: None,
        };
        let router = Router::from_parts(vec![bucket], store);
        let stored = || async { router.store.load_session("keenable-1").await.expect("load") };
        assert!(router
            .fetch_live_balance(&router.buckets[0], "keenable-1")
            .await
            .is_none());
        assert!(stored().await.is_some());
        assert!(router
            .fetch_live_balance(&router.buckets[0], "keenable-1")
            .await
            .is_none());
        assert!(stored().await.is_none());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn relogin_after_a_dropped_session_reads_with_its_cookies() {
        use wiremock::matchers::{header_regex, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::secrets::env_lock();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/credit/balance"))
            .and(header_regex("cookie", "x_apt_session_code_v2=new"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"data": {"credit_balance": "4.97"}, "code": 0}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/credit/balance"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_relogin_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        let session = |code: &str| {
            serde_json::json!({"cookies": [
                {"name": "x_apt_session_code_v2", "value": code, "domain": "127.0.0.1"},
                {"name": "x_apt_csrf_token_v2", "value": "t", "domain": "127.0.0.1"}
            ]})
            .to_string()
        };
        store
            .save_session("octen-1", "octen", &session("old"))
            .await
            .expect("save session");
        let bucket = Bucket {
            provider: Provider::with_base(ProviderKind::Octen, server.uri()),
            conn: Conn::Api(reqwest::Client::new()),
            key: "k".into(),
            label: "octen-1".into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 0,
            dr_reset: Reset::Monthly,
            pinned: false,
            dr_pinned: false,
            proxy: None,
        };
        let router = Router::from_parts(vec![bucket], store);
        let read = || router.fetch_live_balance(&router.buckets[0], "octen-1");
        assert!(read().await.is_none());
        assert!(router
            .store
            .load_session("octen-1")
            .await
            .expect("load")
            .is_none());
        router
            .store
            .save_session("octen-1", "octen", &session("new"))
            .await
            .expect("save session");
        assert_eq!(read().await.and_then(|b| b.usd), Some(4.97));
    }

    #[tokio::test]
    async fn http_only_limit_miss_stays_uncached_for_browser_fallback() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_limits_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        let bucket = Bucket {
            provider: Provider::new(ProviderKind::Tavily),
            conn: Conn::Web(wreq::Client::new(), Vec::new()),
            key: String::new(),
            label: "limits-account".into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 100,
            dr_reset: Reset::Monthly,
            pinned: false,
            dr_pinned: false,
            proxy: None,
        };
        let router = Router::from_parts(vec![bucket], store);
        assert!(router
            .live_limits_for(&router.buckets[0], true, false)
            .await
            .is_none());
        assert!(!router
            .live_limits
            .lock()
            .expect("limits lock")
            .contains_key("limits-account"));
        assert!(router
            .live_limits_for(&router.buckets[0], true, true)
            .await
            .is_none());
        assert!(router
            .live_limits
            .lock()
            .expect("limits lock")
            .contains_key("limits-account"));
    }

    #[tokio::test]
    async fn routing_reads_limits_without_the_browser() {
        let store = rank_store("no_browser").await;
        let bucket = Bucket {
            conn: Conn::Web(wreq::Client::new(), Vec::new()),
            key: String::new(),
            ..api_bucket(
                ProviderKind::Tavily,
                "limits-account",
                "http://127.0.0.1:9".into(),
                100,
            )
        };
        let router = Router::from_parts(vec![bucket], store);
        let _ = router.call(Capability::DeepResearch, &q(), None).await;
        assert!(!router
            .live_limits
            .lock()
            .unwrap()
            .contains_key("limits-account"));
    }

    #[tokio::test]
    async fn background_refresh_reads_only_missing_or_old_balances() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (fresh, old, missing) = (
            MockServer::start().await,
            MockServer::start().await,
            MockServer::start().await,
        );
        for server in [&fresh, &old, &missing] {
            Mock::given(method("GET"))
                .and(path("/usage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": {"usage": 0},
                    "account": {"plan_usage": 0, "plan_limit": 1000}
                })))
                .mount(server)
                .await;
        }
        let path =
            std::env::temp_dir().join(format!("fetchira_refresh_{}.db", rand::random::<u64>()));
        let store = Store::open(path.to_str().unwrap()).await.unwrap();
        reading(&store, "fresh", 100, 0, 600).await;
        reading(&store, "old", 100, 0, 600).await;
        let db = sqlx::SqlitePool::connect(path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("UPDATE live_quota SET fetched_at = 0 WHERE label = 'old'")
            .execute(&db)
            .await
            .unwrap();
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Tavily, "fresh", fresh.uri(), 100),
                api_bucket(ProviderKind::Tavily, "old", old.uri(), 100),
                api_bucket(ProviderKind::Tavily, "missing", missing.uri(), 100),
            ],
            store,
        );
        router.refresh_balances().await;
        assert_eq!(fresh.received_requests().await.unwrap().len(), 0);
        assert_eq!(old.received_requests().await.unwrap().len(), 1);
        assert_eq!(missing.received_requests().await.unwrap().len(), 1);
        assert!(router.store.load_live("missing").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn background_refresh_revives_a_renewed_account() {
        use wiremock::{matchers::method, Mock, ResponseTemplate};
        let (tavily, serper) = (search_mock().await, search_mock().await);
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "account": {"plan_usage": 0, "plan_limit": 1000}
            })))
            .mount(&tavily)
            .await;
        let store = rank_store("revive").await;
        let period = period_key(Reset::Monthly);
        store
            .mark_exhausted("tavily", "tavily-1", &period)
            .await
            .unwrap();
        reading(&store, "tavily-1", 1000, 0, 600).await;
        reading(&store, "serper-1", 1000, 0, 600).await;
        let router = Router::from_parts(
            vec![
                api_bucket(ProviderKind::Serper, "serper-1", serper.uri(), 1000),
                api_bucket(ProviderKind::Tavily, "tavily-1", tavily.uri(), 1000),
            ],
            store,
        );
        router.refresh_balances().await;
        router.call(Capability::Search, &q(), None).await.unwrap();
        assert_eq!((posts(&tavily).await, posts(&serper).await), (1, 0));
    }

    #[tokio::test]
    async fn an_account_never_goes_around_its_proxy() {
        use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
        let lists = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&lists)
            .await;
        let store = rank_store("proxy_skip").await;
        let sess = serde_json::to_string(&web::Session {
            cookies: Vec::new(),
            headers: Default::default(),
            storage: Default::default(),
        })
        .unwrap();
        store
            .save_session("grok-1", "grok_web", &sess)
            .await
            .unwrap();
        for (proxy, list, kept, skipped) in [
            ("socks5://nowhere.invalid:1080", None, 1, 1),
            ("socks4://1.2.3.4:1080", None, 1, 0),
            ("pool", Some(lists.uri()), 1, 1),
            ("pool", None, 2, 0),
        ] {
            let account = |provider, label: &str, proxy: Option<&str>| crate::config::Account {
                provider,
                label: label.into(),
                api_key: Some("test".into()),
                proxy: proxy.map(str::to_string),
                quota: None,
                reset: None,
                dr_quota: None,
                dr_reset: None,
                model: None,
            };
            let mut cfg = Config {
                accounts: vec![
                    account(ProviderKind::GrokWeb, "grok-1", Some(proxy)),
                    account(ProviderKind::Tavily, "tavily-1", None),
                ],
                ..Config::default()
            };
            cfg.proxy_pool.webshare_url = list;
            let router = Router::build(cfg, store.clone()).await.unwrap();
            assert_eq!(router.buckets.len(), kept, "{proxy}");
            assert_eq!(router.skipped(), skipped, "{proxy}");
        }
    }

    #[tokio::test]
    async fn account_default_model_applies_only_when_omitted_and_disables_stall_cap() {
        let path = std::env::temp_dir().join(format!(
            "fetchira_router_model_{}_{}.db",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let store = Store::open(path.to_str().expect("temp path"))
            .await
            .expect("open store");
        let sess = serde_json::to_string(&web::Session {
            cookies: Vec::new(),
            headers: Default::default(),
            storage: Default::default(),
        })
        .unwrap();
        for (label, provider) in [
            ("chatgpt-1", "chatgpt_web"),
            ("chatgpt-2", "chatgpt_web"),
            ("gemini-1", "gemini_web"),
            ("gemini-2", "gemini_web"),
            ("grok-1", "grok_web"),
        ] {
            store.save_session(label, provider, &sess).await.unwrap();
        }
        let account = |provider, label: &str, model: Option<&str>| crate::config::Account {
            provider,
            label: label.into(),
            api_key: None,
            proxy: None,
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: model.map(str::to_string),
        };
        let cfg = Config {
            accounts: vec![
                account(
                    ProviderKind::ChatgptWeb,
                    "chatgpt-1",
                    Some(" gpt-5.4 high "),
                ),
                account(ProviderKind::ChatgptWeb, "chatgpt-2", Some("   ")),
                account(ProviderKind::GeminiWeb, "gemini-1", Some("pro")),
                account(ProviderKind::GeminiWeb, "gemini-2", Some("bogus")),
                account(ProviderKind::GrokWeb, "grok-1", Some("ignored")),
            ],
            ..Config::default()
        };
        let router = Router::build(cfg, store).await.unwrap();
        let bucket = |label: &str| router.buckets.iter().find(|b| b.label == label).unwrap();

        let plain = Input {
            query: Some("test".into()),
            ..Default::default()
        };
        let cg1 = router.effective_input(bucket("chatgpt-1"), &plain);
        assert_eq!(cg1.model.as_deref(), Some("gpt-5.4 high"));
        assert!(cg1.default_model);
        assert!(stall_cap(Capability::Search, None, &cg1).is_none());

        let cg2 = router.effective_input(bucket("chatgpt-2"), &plain);
        assert_eq!(cg2.model, None);
        assert!(stall_cap(Capability::Search, None, &cg2).is_some());

        let gem = router.effective_input(bucket("gemini-1"), &plain);
        assert_eq!(gem.model.as_deref(), Some("pro"));
        assert!(stall_cap(Capability::Search, None, &gem).is_none());

        let gem2 = router.effective_input(bucket("gemini-2"), &plain);
        assert_eq!(gem2.model, None);
        assert!(stall_cap(Capability::Search, None, &gem2).is_some());

        let grok = router.effective_input(bucket("grok-1"), &plain);
        assert_eq!(grok.model, None);
        assert!(stall_cap(Capability::Search, None, &grok).is_some());

        let explicit = Input {
            query: Some("test".into()),
            model: Some("instant".into()),
            ..Default::default()
        };
        let overridden = router.effective_input(bucket("chatgpt-1"), &explicit);
        assert!(!overridden.default_model);
        assert_eq!(overridden.model.as_deref(), Some("instant"));
        assert!(stall_cap(Capability::Search, None, &overridden).is_none());
        let _ = std::fs::remove_file(&path);
    }
}

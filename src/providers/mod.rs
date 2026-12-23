use serde::{Deserialize, Serialize};

use crate::config::Reset;
use crate::error::{Error, Result};

mod browserless;
pub(crate) mod chatgpt_browser;
pub use chatgpt_browser::{
    close_warm as close_warm_browser, enable_warm_reuse as enable_warm_browser, WarmBrowserGuard,
};
mod chatgpt_web;
mod exa;
mod firecrawl;
mod gdelt;
pub(crate) mod gemini_web;
pub(crate) mod grok_web;
mod hyperbrowser;
mod jina;
pub(crate) mod keenable;
pub(crate) mod langsearch;
mod linkup;
pub(crate) mod niche;
mod nimble;
mod octen;
mod openalex;
mod parallel;
mod scrapingant;
mod serpapi;
mod serper;
mod steel;
mod tavily;
mod tinyfish;
mod you;
mod zenrows;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Tavily,
    Exa,
    Serper,
    Firecrawl,
    Parallel,
    Steel,
    Keenable,
    Jina,
    Openalex,
    Gdelt,
    Tinyfish,
    Linkup,
    You,
    Octen,
    Nimble,
    Serpapi,
    Langsearch,
    Scrapingant,
    Zenrows,
    Hyperbrowser,
    Browserless,
    GeminiWeb,
    GrokWeb,
    ChatgptWeb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Search,
    Read,
    DeepResearch,
    Browser,
    Image,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Search => "search",
            Capability::Read => "read",
            Capability::DeepResearch => "deep_research",
            Capability::Browser => "browser",
            Capability::Image => "create_image",
        }
    }

    pub fn parse(s: &str) -> Option<Capability> {
        match s {
            "search" => Some(Capability::Search),
            "read" => Some(Capability::Read),
            "deep_research" | "dr" => Some(Capability::DeepResearch),
            "browser" => Some(Capability::Browser),
            "image" | "create_image" => Some(Capability::Image),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Input {
    pub query: Option<String>,
    pub url: Option<String>,
    pub max_results: Option<u32>,
    /// Resume token (opaque to the router) to continue a web-session conversation.
    pub session: Option<String>,
    /// Provider-specific model selector (e.g. a Gemini model id).
    pub model: Option<String>,
    /// `model` is the account's default, not the caller's choice.
    pub default_model: bool,
    /// Provider-specific mode (e.g. grok "expert").
    pub mode: Option<String>,
    /// Local files to attach to the chat turn (the `upload` tool). The provider uploads each, then
    /// references them in the send so the model can see them. gemini_web / grok_web / chatgpt_web.
    pub file: Vec<std::path::PathBuf>,
    /// Cross-provider research niche: `web` (default), `news`, or `academic`. The router steers to a
    /// backend that serves it and each provider maps it to its native vertical (else query-rewrite).
    pub topic: Option<String>,
    /// Recency filter: `day`/`week`/`month`/`year` or an ISO date; mapped per provider (else `after:`).
    pub recency: Option<String>,
    /// Restrict to these domains (a `-` prefix excludes); native filter where supported, else `site:`.
    pub domains: Option<Vec<String>>,
    /// Deep-research depth: `standard` (default) or `deep` (slower/pricier — exa deep-reasoning,
    /// parallel pro tier, grok heavy). Deep-research only.
    pub depth: Option<String>,
}

impl Input {
    pub fn need_query(&self) -> Result<&str> {
        self.query.as_deref().ok_or(Error::MissingArg("query"))
    }
    pub fn need_url(&self) -> Result<&str> {
        self.url.as_deref().ok_or(Error::MissingArg("url"))
    }
    pub fn results(&self) -> u32 {
        self.max_results.unwrap_or(5).clamp(1, 20)
    }
}

#[derive(Default)]
pub struct Outcome {
    pub text: String,
    pub cost: i64,
    /// A token the caller can pass back as `Input.session` to continue this conversation.
    pub session: Option<String>,
    /// A generated image returned as bytes instead of `text` (create_image only).
    pub image: Option<OutImage>,
    /// Rotated session cookies (`Set-Cookie` name=value) captured during the call; the router
    /// re-saves them so a web session's rolling token stays fresh across processes. Empty for
    /// API-key providers and for web calls that served from a cached bearer.
    pub cookie_updates: Vec<(String, String)>,
    /// Live balance reported alongside the reply (rate-limit headers); the router caches it.
    pub live: Option<LiveBalance>,
}

/// A base64-encoded image plus its MIME type, carried out-of-band from `text`.
#[derive(Debug)]
pub struct OutImage {
    pub mime: String,
    pub b64: String,
}

impl Outcome {
    pub fn new(text: String, cost: i64) -> Self {
        Self {
            text,
            cost,
            session: None,
            image: None,
            cookie_updates: Vec::new(),
            live: None,
        }
    }
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Tavily => "tavily",
            ProviderKind::Exa => "exa",
            ProviderKind::Serper => "serper",
            ProviderKind::Firecrawl => "firecrawl",
            ProviderKind::Parallel => "parallel",
            ProviderKind::Steel => "steel",
            ProviderKind::Keenable => "keenable",
            ProviderKind::Jina => "jina",
            ProviderKind::Openalex => "openalex",
            ProviderKind::Gdelt => "gdelt",
            ProviderKind::Tinyfish => "tinyfish",
            ProviderKind::Linkup => "linkup",
            ProviderKind::You => "you",
            ProviderKind::Octen => "octen",
            ProviderKind::Nimble => "nimble",
            ProviderKind::Serpapi => "serpapi",
            ProviderKind::Langsearch => "langsearch",
            ProviderKind::Scrapingant => "scrapingant",
            ProviderKind::Zenrows => "zenrows",
            ProviderKind::Hyperbrowser => "hyperbrowser",
            ProviderKind::Browserless => "browserless",
            ProviderKind::GeminiWeb => "gemini_web",
            ProviderKind::GrokWeb => "grok_web",
            ProviderKind::ChatgptWeb => "chatgpt_web",
        }
    }

    pub fn base(self) -> &'static str {
        match self {
            ProviderKind::Tavily => "https://api.tavily.com",
            ProviderKind::Exa => "https://api.exa.ai",
            ProviderKind::Serper => "https://google.serper.dev",
            ProviderKind::Firecrawl => "https://api.firecrawl.dev",
            ProviderKind::Parallel => "https://api.parallel.ai",
            ProviderKind::Steel => "https://api.steel.dev",
            ProviderKind::Keenable => "https://api.keenable.ai",
            ProviderKind::Jina => "https://r.jina.ai",
            ProviderKind::Openalex => "https://api.openalex.org",
            ProviderKind::Gdelt => "https://api.gdeltproject.org",
            ProviderKind::Tinyfish => "https://api.search.tinyfish.ai",
            ProviderKind::Linkup => "https://api.linkup.so",
            ProviderKind::You => "https://ydc-index.io",
            ProviderKind::Octen => "https://api.octen.ai",
            ProviderKind::Nimble => "https://sdk.nimbleway.com",
            ProviderKind::Serpapi => "https://serpapi.com",
            ProviderKind::Langsearch => "https://api.langsearch.com",
            ProviderKind::Scrapingant => "https://api.scrapingant.com",
            ProviderKind::Zenrows => "https://api.zenrows.com",
            ProviderKind::Hyperbrowser => "https://api.hyperbrowser.ai",
            ProviderKind::Browserless => "https://production-sfo.browserless.io",
            ProviderKind::GeminiWeb => "https://gemini.google.com",
            ProviderKind::GrokWeb => "https://grok.com",
            ProviderKind::ChatgptWeb => "https://chatgpt.com",
        }
    }

    pub fn supports(self, cap: Capability) -> bool {
        use Capability::*;
        use ProviderKind::*;
        matches!(
            (self, cap),
            (Tavily, Search | Read | DeepResearch)
                | (Exa, Search | Read | DeepResearch)
                | (Serper, Search | Read)
                | (Firecrawl, Search | Read)
                | (Parallel, Search | DeepResearch)
                | (Steel | Hyperbrowser | Browserless, Browser | Read)
                | (Keenable, Search | Read)
                | (Jina | Scrapingant | Zenrows, Read)
                | (
                    Openalex | Gdelt | Octen | Nimble | Serpapi | Langsearch,
                    Search
                )
                | (Tinyfish | Linkup | You, Search | Read | DeepResearch)
                | (GeminiWeb | GrokWeb | ChatgptWeb, Search | DeepResearch)
                | (ChatgptWeb | GrokWeb | GeminiWeb, Image)
        )
    }

    pub fn is_web(self) -> bool {
        matches!(
            self,
            ProviderKind::GeminiWeb | ProviderKind::GrokWeb | ProviderKind::ChatgptWeb
        )
    }

    /// True when an api key is mandatory; keyless api providers use one only when given.
    pub fn needs_key(self) -> bool {
        !self.is_web()
            && !matches!(
                self,
                ProviderKind::Keenable
                    | ProviderKind::Jina
                    | ProviderKind::Openalex
                    | ProviderKind::Gdelt
            )
    }

    /// Whether an api key is used at all; gdelt never sends one.
    pub fn takes_key(self) -> bool {
        !self.is_web() && self != ProviderKind::Gdelt
    }

    /// Api-key providers whose live balance needs a `fetchira login` dashboard session.
    pub fn balance_session(self, keyed: bool) -> bool {
        match self {
            ProviderKind::Parallel
            | ProviderKind::Exa
            | ProviderKind::Octen
            | ProviderKind::Langsearch => true,
            ProviderKind::Keenable => keyed,
            _ => false,
        }
    }

    /// Web providers, and api-key providers whose balance needs a dashboard login, keep a session.
    pub fn holds_session(self, keyed: bool) -> bool {
        self.is_web() || self.balance_session(keyed)
    }

    /// No quota to count against, only rate limits (reactive 429 cooldowns).
    pub fn unmetered(self, keyed: bool) -> bool {
        match self {
            ProviderKind::Gdelt => true,
            ProviderKind::Jina | ProviderKind::Keenable => !keyed,
            _ => false,
        }
    }

    /// Kinds `Provider::live_balance` can read with this account's credentials.
    pub fn has_live_balance(self, keyed: bool) -> bool {
        match self {
            ProviderKind::Jina => keyed,
            ProviderKind::Serper
            | ProviderKind::Tavily
            | ProviderKind::Firecrawl
            | ProviderKind::Steel
            | ProviderKind::Linkup
            | ProviderKind::You
            | ProviderKind::Serpapi
            | ProviderKind::Scrapingant
            | ProviderKind::Zenrows
            | ProviderKind::Hyperbrowser
            | ProviderKind::Browserless
            | ProviderKind::Nimble
            | ProviderKind::Openalex
            | ProviderKind::Tinyfish => true,
            _ => false,
        }
    }

    /// Routing estimate until the provider reports a live limit; a configured `quota` caps both.
    pub fn default_quota(self) -> i64 {
        match self {
            ProviderKind::Tavily => 1000,
            ProviderKind::Exa => 20_000,
            ProviderKind::Serper => 2500,
            ProviderKind::Firecrawl => 1000,
            ProviderKind::Parallel => 4000,
            ProviderKind::Steel => 2000,
            ProviderKind::Keenable => 100_000,
            ProviderKind::Jina => 2500,
            ProviderKind::Openalex => 100,
            ProviderKind::Gdelt => 1000,
            ProviderKind::Tinyfish => 1000,
            ProviderKind::Linkup => 4000,
            ProviderKind::You => 20_000,
            ProviderKind::Octen => 5000,
            ProviderKind::Nimble => 5000,
            ProviderKind::Serpapi => 250,
            ProviderKind::Langsearch => 10_000,
            ProviderKind::Scrapingant => 10_000,
            ProviderKind::Zenrows => 5000,
            ProviderKind::Hyperbrowser => 5000,
            ProviderKind::Browserless => 1000,
            // Web sessions enforce their live windowed limits; these only seed local accounting.
            ProviderKind::GeminiWeb => 1000,
            ProviderKind::GrokWeb => 100,
            ProviderKind::ChatgptWeb => 100,
        }
    }

    pub fn default_reset(self) -> Reset {
        match self {
            // One-time grants / top-up $ balances (no monthly reset): "lifetime" badge, not "monthly".
            ProviderKind::Serper
            | ProviderKind::Parallel
            | ProviderKind::Exa
            | ProviderKind::Steel
            | ProviderKind::You
            | ProviderKind::Octen
            | ProviderKind::Hyperbrowser
            | ProviderKind::Jina => Reset::Once,
            ProviderKind::Openalex
            | ProviderKind::Gdelt
            | ProviderKind::Tinyfish
            | ProviderKind::Langsearch => Reset::Daily,
            _ => Reset::Monthly,
        }
    }

    /// Window (secs) of separate search and read allowances: keyless keenable's hour.
    pub fn split_window(self, keyed: bool) -> Option<i64> {
        (self == ProviderKind::Keenable && !keyed).then_some(3600)
    }

    /// Search draws on its own `#search` pool, apart from the account quota and its pin.
    pub fn search_pool(self) -> Option<i64> {
        (self == ProviderKind::Tinyfish).then_some(tinyfish::SEARCH_POOL)
    }

    /// Deep research draws on its own `#dr` budget instead of the account quota.
    pub fn dr_budget(self) -> bool {
        self.is_web() || self == ProviderKind::Tinyfish
    }

    /// Default `#dr` ceiling for `dr_budget` providers; others share their normal quota.
    pub fn dr_quota(self) -> i64 {
        match self {
            ProviderKind::GeminiWeb => 10,
            ProviderKind::GrokWeb => 3,
            ProviderKind::ChatgptWeb => 25,
            ProviderKind::Tinyfish => 5,
            _ => self.default_quota(),
        }
    }

    pub fn dr_reset(self) -> Reset {
        match self {
            ProviderKind::ChatgptWeb => Reset::Monthly,
            _ if self.is_web() => Reset::Daily,
            _ => self.default_reset(),
        }
    }

    pub fn all() -> &'static [ProviderKind] {
        use ProviderKind::*;
        &[
            Serper,
            Tavily,
            Exa,
            Firecrawl,
            Parallel,
            Steel,
            Keenable,
            Jina,
            Openalex,
            Gdelt,
            Tinyfish,
            Linkup,
            You,
            Octen,
            Nimble,
            Serpapi,
            Langsearch,
            Scrapingant,
            Zenrows,
            Hyperbrowser,
            Browserless,
            GeminiWeb,
            GrokWeb,
            ChatgptWeb,
        ]
    }

    /// One-line description for the setup wizard / `providers` listing.
    pub fn blurb(self) -> &'static str {
        match self {
            ProviderKind::Serper => "Google search results (SERP)",
            ProviderKind::Tavily => "web search + answers tuned for LLMs",
            ProviderKind::Exa => "neural / semantic web search",
            ProviderKind::Firecrawl => "scrape / crawl pages to markdown",
            ProviderKind::Parallel => "async deep-research API",
            ProviderKind::Steel => "headless-browser page scrape",
            ProviderKind::Keenable => "web search + page fetch, works without a key",
            ProviderKind::Jina => "read any URL as clean markdown, works without a key",
            ProviderKind::Openalex => "scholarly papers search, works without a key",
            ProviderKind::Gdelt => "global news article search, no key",
            ProviderKind::Tinyfish => "search + page fetch + deep research, free daily allowance",
            ProviderKind::Linkup => "search + page fetch + async deep research on a $ balance",
            ProviderKind::You => "search + page contents + deep research on a $ credit",
            ProviderKind::Octen => "low-latency web + news search on a $ credit",
            ProviderKind::Nimble => "web + academic search, SERP or page-text snippets",
            ProviderKind::Serpapi => "Google web, news and Scholar results as JSON",
            ProviderKind::Langsearch => "free web search on a daily token allowance",
            ProviderKind::Scrapingant => "page reads as markdown, plain fetch or headless Chrome",
            ProviderKind::Zenrows => "page reads as markdown, escalating past anti-bot walls",
            ProviderKind::Hyperbrowser => "cloud-browser page reads as markdown",
            ProviderKind::Browserless => "headless-browser page reads via BrowserQL",
            ProviderKind::GeminiWeb => "your logged-in Gemini (chat + deep research)",
            ProviderKind::GrokWeb => "your logged-in Grok (search + deepsearch)",
            ProviderKind::ChatgptWeb => {
                "your logged-in ChatGPT (chat + web search + deep research)"
            }
        }
    }

    /// Where to get an API key (key-based providers only).
    pub fn signup(self) -> &'static str {
        match self {
            ProviderKind::Serper => "https://serper.dev",
            ProviderKind::Tavily => "https://app.tavily.com",
            ProviderKind::Exa => "https://exa.ai/?ref=immunefomo",
            ProviderKind::Firecrawl => "https://firecrawl.link/immunefomo",
            ProviderKind::Parallel => "https://parallel.ai",
            ProviderKind::Steel => "https://steel.dev",
            ProviderKind::Keenable => "https://keenable.ai",
            ProviderKind::Jina => "https://jina.ai/reader",
            ProviderKind::Openalex => "https://openalex.org/settings/api",
            ProviderKind::Tinyfish => "https://tinyfish.ai",
            ProviderKind::Linkup => "https://app.linkup.so",
            ProviderKind::You => "https://you.com/platform",
            ProviderKind::Octen => "https://octen.ai/platform",
            ProviderKind::Nimble => "https://online.nimbleway.com",
            ProviderKind::Serpapi => "https://serpapi.com",
            ProviderKind::Langsearch => "https://langsearch.com",
            ProviderKind::Scrapingant => "https://app.scrapingant.com",
            ProviderKind::Zenrows => "https://www.zenrows.com",
            ProviderKind::Hyperbrowser => "https://hyperbrowser.ai",
            ProviderKind::Browserless => "https://www.browserless.io",
            _ => "",
        }
    }

    /// Pricing-page snapshot (2026-09-09); eligibility and offers can change.
    /// Display only — local routing ceilings live in `default_quota`.
    pub fn free_tier(self) -> &'static str {
        match self {
            ProviderKind::Serper => "2,500 free · one-time",
            ProviderKind::Tavily => "1,000 free / month",
            ProviderKind::Exa => "$20 signup + $10/month",
            ProviderKind::Firecrawl => "1,000 free / month",
            ProviderKind::Parallel => "up to $80 signup + $5/mo · eligibility applies",
            ProviderKind::Steel => "$30 credit · one-time, 90 days",
            ProviderKind::Keenable => "100,000 free / month · keyless 1,000 / hour",
            ProviderKind::Jina => "keyless 20 / min · key adds 10M free tokens, one-time",
            ProviderKind::Openalex => "keyless ~100 searches / day · free key ~1,000 / day",
            ProviderKind::Gdelt => "free, no key · 1 request / 5 s",
            ProviderKind::Tinyfish => "12,000 searches + 1,000 reads / day · 5 research runs / day",
            ProviderKind::Linkup => {
                "$20 credit, topped back up to $20 / month · eligibility applies"
            }
            ProviderKind::You => "$100 credit · one-time",
            ProviderKind::Octen => "$5 credit · one-time",
            ProviderKind::Nimble => "5,000 free requests / month",
            ProviderKind::Serpapi => "250 free searches / month",
            ProviderKind::Langsearch => "10M tokens / day (≈10,000 searches) · resets 00:00 UTC",
            ProviderKind::Scrapingant => "10,000 credits / month · JS render 10 per read",
            ProviderKind::Zenrows => "5,000 credits / month · JS render 5 per read",
            ProviderKind::Hyperbrowser => "5,000 credits · one-time",
            ProviderKind::Browserless => "1,000 units / month · 2 concurrent",
            _ => "",
        }
    }
}

/// Preference order per capability: try providers left-to-right, skipping exhausted.
pub fn order(cap: Capability) -> &'static [ProviderKind] {
    use ProviderKind::*;
    match cap {
        Capability::Search => &[
            Parallel, Exa, Octen, Firecrawl, You, Nimble, Linkup, Tinyfish, Tavily, Keenable,
            Serper, Serpapi, Langsearch, ChatgptWeb, GrokWeb, GeminiWeb,
        ],
        Capability::Read => &[
            Firecrawl,
            Exa,
            Tinyfish,
            Jina,
            Zenrows,
            Tavily,
            You,
            Linkup,
            Scrapingant,
            Serper,
            Keenable,
        ],
        Capability::DeepResearch => &[
            GeminiWeb, ChatgptWeb, Parallel, GrokWeb, You, Linkup, Tinyfish, Exa, Tavily,
        ],
        Capability::Browser => &[Hyperbrowser, Browserless, Steel],
        Capability::Image => &[ChatgptWeb, GrokWeb, GeminiWeb],
    }
}

/// `order(cap)` led by the user's `custom` list when set, else by the topic niche's providers.
pub fn order_for(
    cap: Capability,
    topic: Option<&str>,
    custom: &[ProviderKind],
) -> Vec<ProviderKind> {
    let front = niche_front(topic);
    if !custom.is_empty() {
        let mut list: Vec<ProviderKind> = Vec::with_capacity(custom.len());
        for &p in custom.iter().chain(order(cap)).chain(front) {
            if p.supports(cap) && !list.contains(&p) {
                list.push(p);
            }
        }
        return list;
    }
    let mut list = order(cap).to_vec();
    for &p in front.iter().rev().filter(|p| p.supports(cap)) {
        list.retain(|&k| k != p);
        list.insert(0, p);
    }
    list
}

/// The providers a topic niche puts in front.
pub fn niche_front(topic: Option<&str>) -> &'static [ProviderKind] {
    use ProviderKind::*;
    match topic {
        Some("academic") => &[Openalex, Exa, Tinyfish, Serper, Serpapi],
        Some("news") => &[Serper, Exa, Octen, Tavily, Tinyfish, Serpapi, Gdelt],
        _ => &[],
    }
}

/// Whether every niche knob set on this request is served *natively* by `kind`, vs. baked into the
/// query by `niche::rewrite_query`. `None` when no niche knob is set. Drives the route log's
/// native/rewrite marker; mirrors the per-provider mapping each `call` applies.
pub fn niche_native(kind: ProviderKind, cap: Capability, input: &Input) -> Option<bool> {
    if !niche::any(input) {
        return None;
    }
    let topic = matches!(input.topic.as_deref(), Some("news" | "academic"));
    let academic = input.topic.as_deref() == Some("academic");
    let recency = input.recency.is_some();
    let domains = input.domains.is_some();
    use ProviderKind::*;
    Some(match kind {
        Exa => true,
        // research has no date filter on papers, so that date rides in the query
        Tinyfish => !(cap == Capability::DeepResearch && academic && recency),
        // topic native only for news; academic falls to query-rewrite
        Tavily => !academic,
        // domains -> site: rewrite
        Serper => !domains,
        // only recency native (tbs); topic + domains rewrite
        Firecrawl => !(topic || domains),
        // domains native (source_policy), recency too on search; topic rewrites
        Parallel => !(topic || (recency && cap == Capability::DeepResearch)),
        Keenable => !topic && (input.domains.is_none() || keenable::site(input).is_some()),
        Openalex => !domains,
        Gdelt => !academic,
        Linkup | You | Langsearch => !topic,
        Octen => !academic,
        Serpapi => !domains,
        // academic focus only on lite depth; news folds into the query
        Nimble => input.topic.as_deref() != Some("news") && !(academic && input.mode.is_some()),
        // web sessions + read/browser backends: everything is prose/rewrite
        _ => false,
    })
}

/// A provider's static capability sheet: the research niches it serves natively, its escape-hatch
/// `mode` values (with a one-line what-it-does), and ready-to-copy example calls. Single source for
/// both `usage(provider=…)` and the UI capability matrix — keep it data-only and terse.
pub struct ProviderExtras {
    pub niches: &'static [&'static str],
    pub modes: &'static [(&'static str, &'static str)],
    pub examples: &'static [&'static str],
}

pub fn extras(kind: ProviderKind) -> ProviderExtras {
    use ProviderKind::*;
    match kind {
        Serper => ProviderExtras {
            niches: &[
                "topic=news → Google News",
                "topic=academic → Google Scholar",
            ],
            modes: &[
                ("patents", "Google Patents"),
                ("places", "Google Maps / local places"),
                ("shopping", "Google Shopping products"),
                ("images", "Google Images"),
                ("scrape", "fetch a page as text — call read(provider=serper)"),
            ],
            examples: &[
                "search(query=\"crispr off-target\", provider=\"serper\", topic=\"academic\")",
                "search(query=\"ramen lisbon\", provider=\"serper\", mode=\"places\")",
            ],
        },
        Tavily => ProviderExtras {
            niches: &["topic=news → news source"],
            modes: &[
                ("extract", "pull the main content of a URL — read(provider=tavily)"),
            ],
            examples: &[
                "search(query=\"fed rate decision\", provider=\"tavily\", topic=\"news\", recency=\"week\")",
                "read(url=\"https://example.com/post\", provider=\"tavily\", mode=\"extract\")",
            ],
        },
        Exa => ProviderExtras {
            niches: &[
                "topic=news → news category",
                "topic=academic → research-paper category",
            ],
            modes: &[
                ("contents", "return the full text of a result — read(provider=exa)"),
            ],
            examples: &[
                "search(query=\"transformer scaling laws\", provider=\"exa\", topic=\"academic\")",
                "deep_research(query=\"state of solid-state batteries\", provider=\"exa\", depth=\"deep\")",
            ],
        },
        Firecrawl => ProviderExtras {
            niches: &["topic=news / academic → query-rewrite hint"],
            modes: &[
                ("crawl", "start an async crawl; returns a provider job ID"),
                ("extract", "single-page JSON extraction with a default content prompt"),
            ],
            examples: &[
                "read(url=\"https://docs.example.com\", provider=\"firecrawl\", mode=\"crawl\")",
                "read(url=\"https://example.com/pricing\", provider=\"firecrawl\", mode=\"extract\")",
            ],
        },
        Parallel => ProviderExtras {
            niches: &["depth=deep → core research processor"],
            modes: &[],
            examples: &[
                "deep_research(query=\"compare EU AI-act obligations by company size\", provider=\"parallel\", depth=\"deep\")",
            ],
        },
        Steel => ProviderExtras {
            niches: &[],
            modes: &[
                ("screenshot", "capture the rendered page as an image"),
                ("pdf", "render the page to a PDF"),
            ],
            examples: &["browser(url=\"https://app.example.com/dashboard\")"],
        },
        Keenable => ProviderExtras {
            niches: &["recency → published_after", "domains=[one site] → site filter"],
            modes: &[
                ("realtime", "fastest search tier"),
                ("pro", "deeper retrieval (default)"),
            ],
            examples: &[
                "search(query=\"rust async runtimes\", provider=\"keenable\", recency=\"week\")",
                "read(url=\"https://example.com\", provider=\"keenable\")",
            ],
        },
        Jina => ProviderExtras {
            niches: &[],
            modes: &[
                ("screenshot", "link to a screenshot of the rendered page"),
                ("links", "append the page's links"),
            ],
            examples: &[
                "read(url=\"https://example.com\", provider=\"jina\")",
                "read(url=\"https://example.com\", provider=\"jina\", mode=\"links\")",
            ],
        },
        Openalex => ProviderExtras {
            niches: &[
                "topic=academic → routed first; skipped when domains are set",
                "recency → from_publication_date",
            ],
            modes: &[],
            examples: &[
                "search(query=\"transformer scaling laws\", provider=\"openalex\", recency=\"year\")",
            ],
        },
        Gdelt => ProviderExtras {
            niches: &[
                "topic=news → last news fallback",
                "recency → timespan (last 3 months only)",
                "domains → domain: operators",
            ],
            modes: &[],
            examples: &[
                "search(query=\"ukraine ceasefire\", provider=\"gdelt\", recency=\"week\")",
            ],
        },
        Tinyfish => ProviderExtras {
            niches: &[
                "topic=news → news index",
                "topic=academic → research papers",
                "recency → recency_minutes / after_date (academic: pub_year_min)",
                "domains → include/exclude_domains",
                "depth=deep → deep research mode",
            ],
            modes: &[],
            examples: &[
                "search(query=\"rust async runtimes\", provider=\"tinyfish\", domains=[\"docs.rs\"])",
                "deep_research(query=\"state of solid-state batteries\", provider=\"tinyfish\")",
            ],
        },
        Linkup => ProviderExtras {
            niches: &[
                "recency → fromDate",
                "domains → includeDomains / excludeDomains",
                "depth=deep → reasoningDepth M (standard → S)",
            ],
            modes: &[("js", "read: render JavaScript before extracting")],
            examples: &[
                "search(query=\"rust release notes\", provider=\"linkup\", domains=[\"blog.rust-lang.org\"])",
                "read(url=\"https://react.dev\", provider=\"linkup\", mode=\"js\")",
                "deep_research(query=\"HTTP/3 adoption in 2026\", provider=\"linkup\")",
            ],
        },
        You => ProviderExtras {
            niches: &[
                "recency → freshness",
                "domains → include_domains (excludes only without includes)",
                "depth=deep → deep research effort (standard → lite)",
            ],
            modes: &[],
            examples: &[
                "search(query=\"rust async runtimes\", provider=\"you\", recency=\"month\")",
                "deep_research(query=\"current stable rust version\", provider=\"you\")",
            ],
        },
        Octen => ProviderExtras {
            niches: &[
                "topic=news → news search (3× cost)",
                "recency → time_range / start_time",
                "domains → include/exclude_domains",
            ],
            modes: &[],
            examples: &[
                "search(query=\"fed rate decision\", provider=\"octen\", topic=\"news\", recency=\"week\")",
                "search(query=\"tokio runtime\", provider=\"octen\", domains=[\"tokio.rs\"])",
            ],
        },
        Nimble => ProviderExtras {
            niches: &[
                "topic=academic → academic focus",
                "recency → time_range / start_date",
                "domains → include/exclude_domains",
            ],
            modes: &[("standard", "page-text snippet per hit (default: lite SERP snippet)")],
            examples: &[
                "search(query=\"crispr off-target\", provider=\"nimble\", topic=\"academic\")",
                "search(query=\"tokio select\", provider=\"nimble\", mode=\"standard\")",
            ],
        },
        Serpapi => ProviderExtras {
            niches: &[
                "topic=news → Google News tab",
                "topic=academic → Google Scholar (recency → year floor)",
                "recency → tbs",
            ],
            modes: &[],
            examples: &[
                "search(query=\"crispr off-target\", provider=\"serpapi\", topic=\"academic\")",
                "search(query=\"ecb rates\", provider=\"serpapi\", topic=\"news\", recency=\"week\")",
            ],
        },
        Langsearch => ProviderExtras {
            niches: &[
                "recency → freshness",
                "domains → includeDomains / excludeDomains",
            ],
            modes: &[],
            examples: &[
                "search(query=\"rust async runtimes\", provider=\"langsearch\", recency=\"month\")",
            ],
        },
        Scrapingant => ProviderExtras {
            niches: &[],
            modes: &[("browser", "render JavaScript in headless Chrome (10 credits)")],
            examples: &[
                "read(url=\"https://example.com\", provider=\"scrapingant\")",
                "read(url=\"https://react.dev\", provider=\"scrapingant\", mode=\"browser\")",
            ],
        },
        Zenrows => ProviderExtras {
            niches: &[],
            modes: &[("js", "render JavaScript and wait 1.5 s (5 credits)")],
            examples: &[
                "read(url=\"https://example.com\", provider=\"zenrows\")",
                "read(url=\"https://react.dev\", provider=\"zenrows\", mode=\"js\")",
            ],
        },
        Hyperbrowser => ProviderExtras {
            niches: &[],
            modes: &[],
            examples: &[
                "browser(url=\"https://react.dev\")",
                "read(url=\"https://example.com\", provider=\"hyperbrowser\")",
            ],
        },
        Browserless => ProviderExtras {
            niches: &[],
            modes: &[],
            examples: &[
                "browser(url=\"https://react.dev\")",
                "read(url=\"https://example.com\", provider=\"browserless\")",
            ],
        },
        GrokWeb => ProviderExtras {
            niches: &[],
            modes: &[
                ("fast", "quick search-grounded answer (default)"),
                ("expert", "slower, deeper reasoning"),
                ("heavy", "grok-4-heavy — deep_research tier"),
            ],
            examples: &[
                "search(query=\"who won stage 4 of the tour\", provider=\"grok_web\")",
                "deep_research(query=\"lithium supply chain risks\", provider=\"grok_web\", mode=\"heavy\")",
            ],
        },
        GeminiWeb => ProviderExtras {
            niches: &[],
            modes: &[("(model picks the tier — see usage models)", "")],
            examples: &[
                "search(query=\"latest webb telescope findings\", provider=\"gemini_web\")",
            ],
        },
        ChatgptWeb => ProviderExtras {
            niches: &[],
            modes: &[("chat", "answer from the model alone, web search off")],
            examples: &[
                "search(query=\"explain HNSW indexing\", provider=\"chatgpt_web\")",
                "search(query=\"compare Raft and Paxos\", provider=\"chatgpt_web\", model=\"high\")",
                "deep_research(query=\"humanoid-robot startups landscape\", provider=\"chatgpt_web\")",
            ],
        },
    }
}

/// Live remaining budget reported by the provider itself (only grok exposes one today).
#[derive(Clone, Copy)]
pub struct LiveQuota {
    pub remaining: i64,
    pub total: i64,
    pub window_secs: i64,
}

/// Live remaining balance for an API-key provider, already normalized to the unit fetchira displays
/// (searches/reads/credits). Native balances include outside usage and top-ups; dollar-to-call
/// conversions are approximate and depend on the operation and plan. `total` is a display
/// ceiling, or the remaining balance itself when the original grant is unknown.
#[derive(Clone, Copy)]
pub struct LiveBalance {
    pub remaining: i64,
    pub total: i64,
    /// Real dollar balance for top-up $ providers; None for credit providers.
    pub usd: Option<f64>,
    /// Part of `remaining` that never expires (pay-as-you-go, top-ups); spent after the rest.
    pub paid: i64,
    /// Unix ms when the provider renews this balance, when it says.
    pub reset_at: Option<i64>,
}

/// One tool/feature's live allowance for the account's tier (e.g. deep_research, image_gen).
#[derive(Clone, Serialize, Deserialize)]
pub struct FeatureLimit {
    pub feature: String,
    pub remaining: i64,
    /// Ceiling for this window when the provider reports one (grok); `None` keeps the soft quota.
    /// `Some(0)` means the feature is locked on this tier — display as 0/0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Rolling-window length in seconds (grok's per-model windows); `None` for fixed resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<i64>,
    /// ISO-8601 instant the allowance resets (absolute, not a rolling window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_after: Option<String>,
}

impl FeatureLimit {
    /// A feature with only a remaining count (chatgpt's shape): no ceiling/window/reset.
    pub fn simple(feature: impl Into<String>, remaining: i64, reset_after: Option<String>) -> Self {
        Self {
            feature: feature.into(),
            remaining,
            total: None,
            window_secs: None,
            reset_after,
        }
    }
}

/// One selectable model or mode in a provider's live catalog, with its per-entry allowance.
/// `total == Some(0)` / `locked` marks an entry the current tier can't select (shown as 0/0).
#[derive(Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// The selector an agent passes back (a grok mode, a chatgpt slug, a gemini id).
    pub id: String,
    /// Display name ("Expert", "GPT-5.5", "3.1 Pro").
    pub name: String,
    /// Thinking levels for this model ("instant"/"medium"/"high", "standard"/"extended"); empty if none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<String>,
    /// Live remaining; `None` when the provider exposes no count (gemini).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<i64>,
    /// Ceiling; `Some(0)` = locked on this tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Rolling-window length in seconds (grok), else `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<i64>,
    /// ISO-8601 reset instant (chatgpt), else `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_after: Option<String>,
    /// Not selectable on the current tier (entitlement-gated). Display as 0/0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
}

/// The provider's live per-tier limits: a subscription label, per-feature remaining counts, and the
/// selectable model/mode catalog. Generic across web providers (chatgpt/grok fill limits, gemini
/// fills the catalog only — it exposes no live count).
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct LiveLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default)]
    pub features: Vec<FeatureLimit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelInfo>,
    /// Rotated session cookies captured while reading limits; the router re-saves them. Internal —
    /// not part of the serialized view.
    #[serde(skip)]
    pub cookie_updates: Vec<(String, String)>,
    /// Account email captured while reading limits (JWT / session). Internal — the router persists it.
    #[serde(skip)]
    pub identity: Option<String>,
}

impl LiveLimits {
    pub fn remaining(&self, feature: &str) -> Option<i64> {
        self.feature(feature).map(|f| f.remaining)
    }

    pub fn feature(&self, feature: &str) -> Option<&FeatureLimit> {
        self.features.iter().find(|f| f.feature == feature)
    }

    /// True when at least one unlocked model reported a remaining count (grok Fast/Expert).
    pub fn has_quotas(&self) -> bool {
        self.models
            .iter()
            .any(|m| !m.locked && m.remaining.is_some())
    }
}

/// A provider endpoint: its kind plus a base URL (overridable so tests can point at a mock).
pub struct Provider {
    pub kind: ProviderKind,
    pub base: String,
}

impl Provider {
    pub fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            base: kind.base().to_string(),
        }
    }

    pub fn with_base(kind: ProviderKind, base: impl Into<String>) -> Self {
        Self {
            kind,
            base: base.into(),
        }
    }

    pub async fn call(
        &self,
        key: &str,
        client: &reqwest::Client,
        cap: Capability,
        input: &Input,
    ) -> Result<Outcome> {
        let b = &self.base;
        match self.kind {
            ProviderKind::Tavily => tavily::call(b, key, client, cap, input).await,
            ProviderKind::Exa => exa::call(b, key, client, cap, input).await,
            ProviderKind::Serper => serper::call(b, key, client, cap, input).await,
            ProviderKind::Firecrawl => firecrawl::call(b, key, client, cap, input).await,
            ProviderKind::Parallel => parallel::call(b, key, client, cap, input).await,
            ProviderKind::Steel => steel::call(b, key, client, cap, input).await,
            ProviderKind::Keenable => keenable::call(b, key, client, cap, input).await,
            ProviderKind::Jina => jina::call(b, key, client, cap, input).await,
            ProviderKind::Openalex => openalex::call(b, key, client, cap, input).await,
            ProviderKind::Gdelt => gdelt::call(b, key, client, cap, input).await,
            ProviderKind::Tinyfish => tinyfish::call(b, key, client, cap, input).await,
            ProviderKind::Linkup => linkup::call(b, key, client, cap, input).await,
            ProviderKind::You => you::call(b, key, client, cap, input).await,
            ProviderKind::Octen => octen::call(b, key, client, cap, input).await,
            ProviderKind::Nimble => nimble::call(b, key, client, cap, input).await,
            ProviderKind::Serpapi => serpapi::call(b, key, client, cap, input).await,
            ProviderKind::Langsearch => langsearch::call(b, key, client, cap, input).await,
            ProviderKind::Scrapingant => scrapingant::call(b, key, client, cap, input).await,
            ProviderKind::Zenrows => zenrows::call(b, key, client, cap, input).await,
            ProviderKind::Hyperbrowser => hyperbrowser::call(b, key, client, cap, input).await,
            ProviderKind::Browserless => browserless::call(b, key, client, cap, input).await,
            ProviderKind::GeminiWeb | ProviderKind::GrokWeb | ProviderKind::ChatgptWeb => {
                Err(Error::Unsupported(self.kind.as_str()))
            }
        }
    }

    /// Web-session providers: cookies are already baked into the impersonating `client`.
    pub async fn call_web(
        &self,
        client: &wreq::Client,
        cap: Capability,
        input: &Input,
    ) -> Result<Outcome> {
        let b = &self.base;
        match self.kind {
            ProviderKind::GeminiWeb => gemini_web::call(b, client, cap, input).await,
            ProviderKind::GrokWeb => grok_web::call(b, client, cap, input).await,
            _ => Err(Error::Unsupported(self.kind.as_str())),
        }
    }

    /// Live remaining budget pulled straight from the provider, when it has one. `deep` asks for
    /// the deep-research budget. grok keys quota by model: search/Fast = grok-4; deep_research =
    /// grok-4-heavy (Heavy) when the account has it, else grok-4 (Expert). Best-effort: `None` if
    /// unsupported or the request fails.
    pub async fn live_quota(&self, client: &wreq::Client, deep: bool) -> Option<LiveQuota> {
        // grok's main (Fast) counter only. Deep-research now comes through `live_limits` (its
        // `deep_research` feature), which is tier-aware — a lapsed sub reads 0/0 there, whereas the
        // rate-limit endpoint returns a model's nominal ceiling regardless of entitlement.
        if self.kind != ProviderKind::GrokWeb || deep {
            return None;
        }
        // Search routes to Fast (grok-4-auto), so the main counter tracks that model — matching the
        // Fast row in the catalog. (Paid: 50/2h; free: 7/24h.)
        grok_web::rate_limit(&self.base, client, "grok-4-auto")
            .await
            .ok()
    }

    /// Live per-tier tool/model limits + the selectable model catalog, when the provider exposes
    /// them. Best-effort: `None` if unsupported or the fetch fails.
    pub async fn live_limits(
        &self,
        client: &wreq::Client,
        acct: &str,
        cookies: &[crate::web::Cookie],
        browser_fallback: bool,
    ) -> Option<LiveLimits> {
        self.live_limits_via(client, acct, cookies, None, browser_fallback)
            .await
    }

    /// `live_limits` whose browser fallback goes out through the account's proxy.
    pub async fn live_limits_via(
        &self,
        client: &wreq::Client,
        acct: &str,
        cookies: &[crate::web::Cookie],
        proxy: Option<&str>,
        browser_fallback: bool,
    ) -> Option<LiveLimits> {
        match self.kind {
            // chatgpt keys its bearer cache (and the rotated-cookie capture) by account label.
            ProviderKind::ChatgptWeb => {
                let http = chatgpt_web::limits(&self.base, client, acct).await;
                if let Err(e) = &http {
                    tracing::warn!(provider = "chatgpt_web", account = %acct, error = %e, "live limits failed");
                }
                let http = http.ok();
                let thin = http
                    .as_ref()
                    .is_none_or(|v| v.features.is_empty() && v.models.is_empty());
                if thin && browser_fallback {
                    match chatgpt_browser::limits(cookies, proxy).await {
                        Ok(mut b) => {
                            if let Some(h) = http {
                                if b.tier.is_none() && h.tier.as_deref() != Some("free") {
                                    b.tier = h.tier;
                                }
                                if b.identity.is_none() {
                                    b.identity = h.identity;
                                }
                                if b.features.is_empty() {
                                    b.features = h.features;
                                }
                                if b.models.is_empty() {
                                    b.models = h.models;
                                }
                            }
                            Some(b)
                        }
                        Err(_) => http,
                    }
                } else {
                    http
                }
            }
            ProviderKind::GrokWeb => grok_web::limits(&self.base, client).await.ok(),
            ProviderKind::GeminiWeb => gemini_web::limits(&self.base, client).await.ok(),
            _ => None,
        }
    }

    /// Live remaining balance for an API-key provider, in fetchira's display unit. Best-effort:
    /// `None` when the provider has no key-usable balance endpoint (exa, parallel), the account is a
    /// free tier the endpoint doesn't cover (steel), or the fetch fails.
    pub async fn live_balance(&self, key: &str, client: &reqwest::Client) -> Option<LiveBalance> {
        match self.kind {
            ProviderKind::Serper => serper::balance(&self.base, key, client).await.ok(),
            ProviderKind::Tavily => tavily::balance(&self.base, key, client).await.ok(),
            ProviderKind::Firecrawl => firecrawl::balance(&self.base, key, client).await.ok(),
            ProviderKind::Steel => steel::balance(&self.base, key, client).await.ok(),
            ProviderKind::Jina => jina::balance(key, client).await.ok(),
            ProviderKind::Openalex => openalex::balance(&self.base, key, client).await.ok(),
            ProviderKind::Linkup => linkup::balance(&self.base, key, client).await.ok(),
            ProviderKind::You => you::balance(&self.base, key, client).await.ok(),
            ProviderKind::Serpapi => serpapi::balance(&self.base, key, client).await.ok(),
            ProviderKind::Scrapingant => scrapingant::balance(&self.base, key, client).await.ok(),
            ProviderKind::Zenrows => zenrows::balance(&self.base, key, client).await.ok(),
            ProviderKind::Hyperbrowser => hyperbrowser::balance(&self.base, key, client).await.ok(),
            ProviderKind::Browserless => browserless::balance(&self.base, key, client).await.ok(),
            ProviderKind::Nimble => nimble::balance(&self.base, key, client).await.ok(),
            ProviderKind::Tinyfish => tinyfish::balance(&self.base, key, client).await.ok(),
            _ => None,
        }
    }

    /// Live allowance of an API-key provider's separate `#dr`/`#search` budget, read with `live_balance`.
    pub async fn live_budget_balance(
        &self,
        budget: &str,
        key: &str,
        client: &reqwest::Client,
    ) -> Option<LiveBalance> {
        match (self.kind, budget) {
            (ProviderKind::Tinyfish, "#dr") => {
                tinyfish::dr_balance(&self.base, key, client).await.ok()
            }
            (ProviderKind::Tinyfish, "#search") => {
                tinyfish::search_balance(&self.base, key, client).await.ok()
            }
            _ => None,
        }
    }

    /// Live balance for a `balance_session` provider via its dashboard session; a 401 means the
    /// session is dead.
    pub async fn live_balance_web(
        &self,
        client: &wreq::Client,
        session: &crate::web::Session,
    ) -> Result<(LiveBalance, Vec<(String, String)>)> {
        match self.kind {
            ProviderKind::Parallel => parallel::balance(client).await,
            ProviderKind::Exa => exa::balance(client).await,
            ProviderKind::Octen => octen::balance(&self.base, client, &session.cookies).await,
            ProviderKind::Keenable => {
                keenable::balance(&self.base, keenable::AUTH_BASE, client, &session.storage).await
            }
            ProviderKind::Langsearch => {
                langsearch::balance(langsearch::DASHBOARD_BASE, client, &session.storage).await
            }
            other => Err(Error::Unsupported(other.as_str())),
        }
    }

    /// The signed-in account's email/identity, when the provider exposes it (dashboard display +
    /// duplicate-account detection). Best-effort: `None` when unsupported or the fetch fails.
    pub async fn account_identity(&self, client: &wreq::Client) -> Option<String> {
        match self.kind {
            ProviderKind::Exa => exa::identity(client).await.ok().flatten(),
            ProviderKind::Parallel => parallel::identity(client).await.ok().flatten(),
            ProviderKind::ChatgptWeb => chatgpt_web::identity(&self.base, client)
                .await
                .ok()
                .flatten(),
            ProviderKind::GrokWeb => grok_web::identity(&self.base, client).await.ok().flatten(),
            ProviderKind::GeminiWeb => gemini_web::identity(&self.base, client)
                .await
                .ok()
                .flatten(),
            _ => None,
        }
    }
}

pub(crate) const GDELT_ATTRIBUTION: &str = "GDELT Project (https://www.gdeltproject.org/)";

struct Hit {
    title: String,
    url: String,
    snippet: String,
}

/// Extract a string field, defaulting to empty when absent or non-string.
fn s(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Render a value as text: strings verbatim, everything else pretty-printed JSON.
/// Used for async-research payloads whose exact shape varies by provider.
fn value_to_text(v: &serde_json::Value) -> String {
    match v.as_str() {
        Some(t) => t.to_string(),
        None => serde_json::to_string_pretty(v).unwrap_or_default(),
    }
}

fn fmt_hits(hits: &[Hit]) -> String {
    hits.iter()
        .enumerate()
        .map(|(i, h)| {
            let title = h.title.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}. {title}\n   {}\n   {}", i + 1, h.url, h.snippet)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn snippet(text: &str, max: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// Append a numbered source list to a synthesized answer (web providers don't return SERP rows).
fn with_sources(answer: String, sources: &[String]) -> String {
    if sources.is_empty() {
        return answer;
    }
    let list = sources
        .iter()
        .enumerate()
        .map(|(i, u)| format!("{}. {}", i + 1, u))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{answer}\n\nSources:\n{list}")
}

/// Read a local attachment for the upload tool: `(filename, mime, bytes)`. Guessing the MIME from
/// the extension is enough for these web endpoints.
pub(crate) fn read_attachment(path: &std::path::Path) -> Result<(String, String, Vec<u8>)> {
    let bytes = std::fs::read(path).map_err(|e| Error::Provider {
        provider: "upload",
        status: 0,
        body: format!("cannot read {}: {e}", path.display()),
    })?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    let mime = mime_of(&name);
    Ok((name, mime, bytes))
}

fn mime_of(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// A uuid4-shaped correlation id (lowercase). No dependency: derived from time + a counter,
/// which is sufficient for the client-generated request ids these web APIs expect.
fn uuid4() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = CTR.fetch_add(1, Ordering::Relaxed);
    let a = t ^ c.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let b = t.rotate_left(32) ^ c.wrapping_add(0xD1B5_4A32_D192_ED03);
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (a >> 32) as u32,
        (a >> 16) as u16,
        (a as u16) & 0x0fff,
        ((b >> 48) as u16 & 0x3fff) | 0x8000,
        b & 0xffff_ffff_ffff
    )
}

/// Per-call credit cost a provider reports in a response header; 1 when absent.
fn header_cost(resp: &reqwest::Response, name: &str) -> i64 {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// An ISO-8601 instant or date as unix ms; zone-less values are UTC.
fn iso_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp_millis())
        .or_else(|_| {
            s.parse::<chrono::NaiveDateTime>()
                .map(|d| d.and_utc().timestamp_millis())
        })
        .or_else(|_| {
            s.parse::<chrono::NaiveDate>().map(|d| {
                d.and_time(chrono::NaiveTime::MIN)
                    .and_utc()
                    .timestamp_millis()
            })
        })
        .ok()
}

/// Map a non-2xx response to the right error. A 429 is temporary and carries `Retry-After` into
/// the router's cooldown; only 402 is a durable exhausted-credit signal.
async fn check(provider: &'static str, resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let code = status.as_u16();
    let retry_after = crate::error::parse_retry_after(
        resp.headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
    );
    let body = resp.text().await.unwrap_or_default();
    Err(match code {
        429 => Error::rate_limit_after(format!("{provider}: {body}"), retry_after),
        402 => Error::QuotaExceeded(format!("{provider}: {body}")),
        _ => Error::Provider {
            provider,
            status: code,
            body,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProviderKind::*;

    #[test]
    fn fmt_hits_keeps_titles_on_one_line() {
        let hits = [Hit {
            title: " Two\n\n lines ".into(),
            url: "https://example.com".into(),
            snippet: "text".into(),
        }];
        assert_eq!(
            fmt_hits(&hits),
            "1. Two lines\n   https://example.com\n   text"
        );
    }

    #[test]
    fn nimble_free_allowance_resets_monthly() {
        assert_eq!(ProviderKind::Nimble.default_quota(), 5000);
        assert_eq!(ProviderKind::Nimble.default_reset(), Reset::Monthly);
        assert_eq!(
            ProviderKind::Nimble.free_tier(),
            "5,000 free requests / month"
        );
    }

    #[test]
    fn order_for_floats_niche_providers() {
        let acad = order_for(Capability::Search, Some("academic"), &[]);
        assert_eq!(&acad[..3], &[Openalex, Exa, Tinyfish]);
        assert_eq!(acad.len(), order(Capability::Search).len() + 1);
        let news = order_for(Capability::Search, Some("news"), &[]);
        assert_eq!(&news[..3], &[Serper, Exa, Octen]);
        assert_eq!(news[6], Gdelt);
        assert_eq!(news.len(), order(Capability::Search).len() + 1);
        // web / none leaves the base order untouched
        assert_eq!(
            order_for(Capability::Search, None, &[]),
            order(Capability::Search)
        );
        assert_eq!(
            order_for(Capability::Search, Some("web"), &[]),
            order(Capability::Search)
        );
        let dr = order_for(Capability::DeepResearch, Some("academic"), &[]);
        assert_eq!(dr[0], Exa);
        assert!(!dr.contains(&Serper) && !dr.contains(&Openalex));
        let web = order_for(Capability::Search, None, &[]);
        assert!(!web.contains(&Openalex) && !web.contains(&Gdelt));
    }

    #[test]
    fn order_for_custom_priority_wins() {
        // custom list leads, unlisted providers follow in the built-in order
        let custom = order_for(Capability::Search, None, &[GrokWeb, Serper]);
        assert_eq!(&custom[..2], &[GrokWeb, Serper]);
        assert_eq!(custom.len(), order(Capability::Search).len());
        assert!(custom.contains(&Tavily));
        // beats the niche re-rank
        let acad = order_for(Capability::Search, Some("academic"), &[GrokWeb]);
        assert_eq!(acad[0], GrokWeb);
        assert_eq!(acad.last(), Some(&Openalex));
        // providers not serving the cap are dropped; duplicates collapse
        let dr = order_for(Capability::DeepResearch, None, &[Serper, Exa, Exa]);
        assert_eq!(dr[0], Exa);
        assert!(!dr.contains(&Serper));
        assert_eq!(dr.len(), order(Capability::DeepResearch).len());
        // can float a provider the built-in order doesn't route (read via tavily)
        let read = order_for(Capability::Read, None, &[Tavily]);
        assert_eq!(&read[..2], &[Tavily, Firecrawl]);
    }

    #[test]
    fn niche_native_by_provider() {
        let dom = Input {
            domains: Some(vec!["nasa.gov".into()]),
            ..Default::default()
        };
        assert_eq!(niche_native(Exa, Capability::Search, &dom), Some(true));
        assert_eq!(niche_native(Serper, Capability::Search, &dom), Some(false)); // domains -> site:
        assert_eq!(niche_native(GrokWeb, Capability::Search, &dom), Some(false));
        assert_eq!(
            niche_native(Exa, Capability::Search, &Input::default()),
            None
        );
        // tavily serves news natively but rewrites academic
        let news = Input {
            topic: Some("news".into()),
            ..Default::default()
        };
        let acad = Input {
            topic: Some("academic".into()),
            ..Default::default()
        };
        assert_eq!(niche_native(Tavily, Capability::Search, &news), Some(true));
        assert_eq!(niche_native(Tavily, Capability::Search, &acad), Some(false));
        let recent = Input {
            recency: Some("month".into()),
            ..acad
        };
        assert_eq!(
            niche_native(Tinyfish, Capability::Search, &recent),
            Some(true)
        );
        assert_eq!(
            niche_native(Tinyfish, Capability::DeepResearch, &recent),
            Some(false)
        );
        let web = Input {
            topic: Some("web".into()),
            ..Default::default()
        };
        assert_eq!(niche_native(You, Capability::Search, &web), Some(true));
    }

    #[test]
    fn every_provider_has_a_nonempty_extras_sheet() {
        for &k in ProviderKind::all() {
            let e = extras(k);
            assert!(!e.examples.is_empty(), "{} has no examples", k.as_str());
            // modes carry a (value, desc) pair; the value must be present
            assert!(e.modes.iter().all(|(v, _)| !v.is_empty()));
        }
    }
}

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock,
};
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
pub mod daemon;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolResult, Content, Implementation, ListToolsResult, PaginatedRequestParams, RawContent,
    ResourceContents, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::invoke::{
    route, save_image, session_footer, validate_input, CONTINUE, IMAGE_PENDING, IMAGE_READY,
};
use crate::providers::{Capability, Input, ProviderKind};
use crate::router::Router;

// Reject discovery without closing the stream so clients can fall back to initialize.
pub async fn stdio<R, W>(
    input: R,
    mut output: W,
) -> std::io::Result<(impl tokio::io::AsyncRead + Unpin, W)>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use rmcp::model::{ClientJsonRpcMessage, ClientRequest};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<ClientJsonRpcMessage>(&line) {
            Ok(ClientJsonRpcMessage::Request(req)) => {
                if matches!(req.request, ClientRequest::InitializeRequest(_)) {
                    break;
                }
                let reply = if matches!(req.request, ClientRequest::PingRequest(_)) {
                    serde_json::json!({"jsonrpc": "2.0", "id": req.id, "result": {}})
                } else {
                    serde_json::json!({"jsonrpc": "2.0", "id": req.id,
                        "error": {"code": -32601, "message": "Method not found"}})
                };
                let mut reply = serde_json::to_vec(&reply)?;
                reply.push(b'\n');
                output.write_all(&reply).await?;
                output.flush().await?;
            }
            Ok(ClientJsonRpcMessage::Notification(_)) => {}
            _ => break,
        }
    }
    Ok((std::io::Cursor::new(line).chain(input), output))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// The search query (or a follow-up message when `session` is set). Optional only when polling a
    /// running deep-research `session` for its report.
    #[serde(default)]
    pub query: Option<String>,
    /// Force a specific provider instead of the priority order.
    pub provider: Option<ProviderKind>,
    /// Maximum number of results (default 5, capped at 20).
    pub max_results: Option<u32>,
    /// Resume token from a previous web-provider result; continues that conversation
    /// on the same provider. Hosted deep research also returns a job token here.
    pub session: Option<String>,
    /// Web-provider model and/or thinking level. Available names and levels
    /// are documented by usage for that provider; omission uses its default. Ignored by the API providers.
    pub model: Option<String>,
    /// Provider-specific mode. grok: "auto"/"fast"/"expert"/"heavy" (search defaults to fast,
    /// deep_research to expert, or heavy then expert with depth=deep); keenable "realtime"/"pro"; nimble "standard".
    pub mode: Option<String>,
    /// Research niche: "web" (default), "news", or "academic" — steers to a fitting backend.
    pub topic: Option<String>,
    /// Recency filter: "day"/"week"/"month"/"year" or an ISO date (e.g. "2024-01-01").
    pub recency: Option<String>,
    /// Restrict to these domains; prefix one with "-" to exclude it (e.g. ["nature.com","-reddit.com"]).
    pub domains: Option<Vec<String>>,
    /// Absolute paths of local files/images to attach and ask about. Local stdio only;
    /// hosted HTTP rejects file inputs because it cannot access the caller's filesystem.
    /// Web providers only;
    /// defaults to grok_web when no `provider` is forced.
    pub file: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ResearchArgs {
    #[serde(flatten)]
    pub base: SearchArgs,
    /// Depth: "standard" (default) or "deep" — deep is slower and may spend a paid balance
    /// (exa deep-reasoning, parallel core processor, linkup/you deep effort, grok heavy).
    pub depth: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// The URL to read and return as clean markdown.
    pub url: String,
    /// Force a specific provider instead of the priority order.
    pub provider: Option<ProviderKind>,
    /// Provider-specific escape hatch: firecrawl "crawl"/"extract", tavily "extract",
    /// serper "scrape", steel "screenshot"/"pdf", jina "screenshot"/"links", linkup "js",
    /// scrapingant "browser", zenrows "js". The exact set is documented by usage(provider=…).
    pub mode: Option<String>,
    /// Return at most this many characters; a cut read ends with the `offset` that continues it.
    pub max_chars: Option<NonZeroUsize>,
    /// Characters to skip, to continue a cut read.
    pub offset: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserArgs {
    /// The URL to load in a headless browser.
    pub url: String,
    /// Return at most this many characters; a cut read ends with the `offset` that continues it.
    pub max_chars: Option<NonZeroUsize>,
    /// Characters to skip, to continue a cut read.
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FetchArgs {
    /// The page URL returned as a search result id.
    pub id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ImageArgs {
    /// What to draw, or how to edit the attached image.
    pub prompt: String,
    /// Force a specific provider (gemini_web / grok_web generate in-process over HTTP; chatgpt_web
    /// drives the browser). Otherwise the priority order applies, with failover.
    pub provider: Option<ProviderKind>,
    /// Local destination for stdio or the local hosted bridge. With a path, return the saved
    /// path without inline bytes; otherwise save under the local Fetchira home and include bytes.
    /// Direct hosted HTTP returns inline artifacts and never writes caller-supplied server paths.
    pub path: Option<String>,
    /// Resume a ChatGPT image conversation to edit its previous image.
    pub session: Option<String>,
    /// Absolute paths of images/files to attach (local stdio only, not hosted HTTP).
    /// Use this to edit an existing/generated image.
    pub file: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UsageArgs {
    /// A provider to get the full capability sheet for (niches, modes, example calls + live limits).
    /// Omit for the compact all-provider quota snapshot.
    pub provider: Option<ProviderKind>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SetupArgs {
    /// API-key provider to configure; omit to choose in the browser.
    pub provider: Option<ProviderKind>,
}

pub struct Fetchira {
    router: Arc<tokio::sync::RwLock<Arc<Router>>>,
    tool_router: ToolRouter<Self>,
    cwd: Option<PathBuf>,
    news_shown: AtomicBool,
}

pub type FileStamp = Option<(SystemTime, u64)>;

/// What `login`, `add`, the dashboard and `.env` edits change on disk.
type Stamp = (FileStamp, FileStamp, Vec<(String, String)>);

/// Open the store, build the router, and spawn the 1 s on-disk reload poller plus the balance refresh.
pub async fn start_router(
    home: &Path,
    mut cfg: crate::config::Config,
    cfg_stamp: FileStamp,
    env_stamp: FileStamp,
) -> anyhow::Result<(
    Arc<tokio::sync::RwLock<Arc<Router>>>,
    tokio::task::JoinHandle<()>,
)> {
    cfg.db_path = crate::config::resolve_db(home, &cfg.db_path);
    let store = crate::usage::Store::open(&cfg.db_path).await?;
    let db = PathBuf::from(&cfg.db_path);
    let seen = (
        cfg_stamp,
        env_stamp,
        store.web_session_stamps().await.unwrap_or_default(),
    );
    let router = Arc::new(tokio::sync::RwLock::new(Arc::new(
        Router::build(cfg, store.clone()).await?,
    )));
    let task = tokio::spawn(reload(home.to_path_buf(), db, store, router.clone(), seen));
    let shared = router.clone();
    tokio::spawn(async move {
        loop {
            let current = shared.read().await.clone();
            current.refresh_balances().await;
            drop(current);
            tokio::time::sleep(crate::router::BALANCE_REFRESH).await;
        }
    });
    Ok((router, task))
}

/// How often to look again for accounts whose proxy couldn't be found.
pub const RETRY_SKIPPED: Duration = Duration::from_secs(30);

async fn reload(
    home: PathBuf,
    db: PathBuf,
    store: crate::usage::Store,
    router: Arc<tokio::sync::RwLock<Arc<Router>>>,
    mut seen: Stamp,
) {
    let (cfg_path, env_path) = (home.join("fetchira.toml"), home.join(".env"));
    // SQLite keeps the -wal next to the symlink target.
    let db = std::fs::canonicalize(&db).unwrap_or(db);
    let mut wal = db.clone().into_os_string();
    wal.push("-wal");
    let mut db_seen = None;
    let mut sessions = seen.2.clone();
    // A `.env` created after start counts too; a plugin host passes keys in the environment.
    let watch_env = crate::config::managed_by().is_none();
    let mut built = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Every tool call writes the db, so the sessions query runs only after it changed.
        let files = (
            crate::config::file_stamp(&db),
            crate::config::file_stamp(Path::new(&wal)),
        );
        if files.0.is_none() || db_seen != Some(files) {
            let Ok(now) = store.web_session_stamps().await else {
                continue;
            };
            sessions = now;
            // A write later in the same mtime tick would leave the stamps unchanged.
            db_seen = [files.0, files.1]
                .iter()
                .flatten()
                .all(|(t, _)| t.elapsed().is_ok_and(|e| e > Duration::from_secs(2)))
                .then_some(files);
        }
        let cfg = crate::config::file_stamp(&cfg_path);
        let env = watch_env
            .then(|| crate::config::file_stamp(&env_path))
            .flatten();
        let changed = cfg != seen.0 || env != seen.1 || sessions != seen.2;
        let skipped = router.read().await.skipped();
        if !changed && (skipped == 0 || built.elapsed() < RETRY_SKIPPED) {
            continue;
        }
        let Ok(_admission) = crate::instances::admit_request(&home) else {
            continue;
        };
        if env != seen.1 {
            crate::config::reload_home_env(&env_path);
        }
        let next = async {
            Ok::<_, anyhow::Error>(
                Router::build(crate::cli::load_or_builtin(&home)?, store.clone()).await?,
            )
        };
        let next = next.await;
        built = Instant::now();
        match next {
            Ok(next) if !changed && next.skipped() >= skipped => {}
            Ok(next) => {
                let mut current = router.write().await;
                next.carry_over(&current);
                *current = Arc::new(next);
                drop(current);
                router_swapped();
                seen = (cfg, env, sessions.clone());
                tracing::info!("accounts reloaded");
            }
            Err(e) => {
                tracing::warn!("account reload failed; keeping the old accounts: {e:#}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

static SWAPS: LazyLock<tokio::sync::watch::Sender<()>> =
    LazyLock::new(|| tokio::sync::watch::Sender::new(()));

/// Tool and provider names switched off by `FETCHIRA_DISABLE`.
pub static DISABLED: LazyLock<Vec<String>> = LazyLock::new(|| {
    let names = disabled(&std::env::var("FETCHIRA_DISABLE").unwrap_or_default());
    let unknown: Vec<_> = names
        .iter()
        .filter(|n| {
            !ProviderKind::all().iter().any(|p| p.as_str() == n.as_str())
                && !Fetchira::tool_router().has_route(n)
        })
        .collect();
    if !unknown.is_empty() {
        tracing::warn!("ignoring unknown FETCHIRA_DISABLE names {unknown:?}");
    }
    names
});

pub fn switched_off(name: &str) -> bool {
    DISABLED.iter().any(|d| d == name)
}

fn disabled(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(String::from)
        .collect()
}

/// Wake every session's tool-list check after the shared router is replaced.
pub fn router_swapped() {
    SWAPS.send_replace(());
}

impl Fetchira {
    pub fn new_shared(router: Arc<tokio::sync::RwLock<Arc<Router>>>) -> Self {
        Self::new_shared_in(router, None)
    }

    pub fn new_shared_in(
        router: Arc<tokio::sync::RwLock<Arc<Router>>>,
        cwd: Option<PathBuf>,
    ) -> Self {
        Self {
            router,
            tool_router: Self::tools(&DISABLED),
            cwd,
            news_shown: AtomicBool::new(false),
        }
    }

    fn resolve_path(&self, path: &Path) -> PathBuf {
        match &self.cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path.to_path_buf(),
        }
    }

    fn tools(names: &[String]) -> ToolRouter<Self> {
        names.iter().fold(Self::tool_router(), |tools, name| {
            tools.with_disabled(name.clone())
        })
    }

    pub(crate) async fn run(
        &self,
        cap: Capability,
        input: Input,
        forced: Option<ProviderKind>,
        write_file: bool,
        api_only: bool,
    ) -> Result<CallToolResult, ErrorData> {
        let router = self.router.read().await.clone();
        let reply = if api_only {
            router.call_api(cap, &input, forced).await
        } else {
            router.call(cap, &input, forced).await
        };
        Ok(match reply {
            Ok(reply) => {
                if let Some(img) = reply.image {
                    return Ok(image_result_with_write(
                        img,
                        None,
                        reply.session,
                        write_file,
                    ));
                }
                let mut text = reply.text;
                session_footer(&mut text, reply.session.as_deref(), CONTINUE);
                CallToolResult::success(vec![Content::text(text)])
            }
            Err(e) => tool_error(e, Some(cap), !write_file, api_only),
        })
    }

    async fn run_http(
        &self,
        context: RequestContext<RoleServer>,
        cap: Capability,
        input: Input,
        forced: Option<ProviderKind>,
    ) -> Result<CallToolResult, ErrorData> {
        let cancellation = context.ct.clone();
        let is_http = context.extensions.get::<http::request::Parts>().is_some();
        validate_file_input(&input.file, is_http)?;
        let api_only = profile(&context).directory();
        let Some(request_id) = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("x-fetchira-request-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
        else {
            return cancellable(
                cancellation,
                self.run(cap, input, forced, !is_http, api_only),
            )
            .await?;
        };
        cancellable(
            cancellation,
            crate::usage::HOSTED_REQUEST_ID
                .scope(request_id, self.run(cap, input, forced, false, api_only)),
        )
        .await?
    }
}

pub(crate) async fn cancellable<T>(
    cancellation: tokio_util::sync::CancellationToken,
    future: impl std::future::Future<Output = T>,
) -> Result<T, ErrorData> {
    tokio::select! {
        result = future => Ok(result),
        _ = cancellation.cancelled() => Err(ErrorData::internal_error("request cancelled", None)),
    }
}

fn validate_file_input(files: &[PathBuf], is_http: bool) -> Result<(), ErrorData> {
    if is_http && !files.is_empty() {
        return Err(ErrorData::invalid_params(
            "File attachments require local stdio mode; hosted HTTP does not upload local files or accept server filesystem paths.",
            None,
        ));
    }
    Ok(())
}

/// Build the shared `Input` from a search/research request (the niche knobs ride along for both).
fn search_input(args: SearchArgs, session: Option<String>) -> Input {
    Input {
        query: args.query,
        max_results: args.max_results,
        session,
        model: args.model,
        mode: args.mode,
        topic: args.topic,
        recency: args.recency,
        domains: args.domains,
        file: args
            .file
            .unwrap_or_default()
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect(),
        ..Default::default()
    }
}

#[tool_router]
impl Fetchira {
    #[tool(
        title = "Provider settings",
        description = "Create a one-time browser settings link for the instance owner to add or replace provider credentials. Enter credentials only in the browser.",
        annotations(
            title = "Provider settings",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    pub async fn setup(
        &self,
        Parameters(args): Parameters<SetupArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let settings = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<crate::hosted::settings::Context>())
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    "Settings links are available over hosted HTTP. Use fetchira setup locally.",
                    None,
                )
            })?;
        match settings.create(args.provider).await {
            Ok(url) => Ok(CallToolResult::success(vec![Content::text(format!("Open {url} within five minutes to add or replace provider credentials. Ask the instance owner to enter the key in the browser; never send keys in chat."))])),
            Err(message) => Ok(CallToolResult::error(vec![Content::text(message)])),
        }
    }

    #[tool(
        title = "Web search",
        description = "Web search across quota-aware providers. API providers return ranked title/url/snippet results; gemini_web, grok_web and chatgpt_web return a synthesized answer with sources and a `session` for follow-ups. chatgpt_web searches by default; `mode=\"chat\"` answers from the model alone. Provider extras (scholar, patents, places, extract…): usage(provider=…).",
        annotations(
            title = "Web search",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let (forced, session) = route(args.provider, args.session.clone())
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let mut input = search_input(args, session);
        input.file = input.file.iter().map(|p| self.resolve_path(p)).collect();
        validate_input(Capability::Search, &input, forced, input.query.is_some())
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        // An attachment needs a web session that can upload; grok_web is the default carrier.
        let forced = forced.or_else(|| (!input.file.is_empty()).then_some(ProviderKind::GrokWeb));
        self.run_http(context, Capability::Search, input, forced)
            .await
    }

    #[tool(
        title = "Read web page",
        description = "Read a known URL and return its main content as markdown; the default for page extraction. Falls back to a headless browser on failed or empty reads unless a provider is forced. For long pages, pass `max_chars` (e.g. 8000) and continue with the `offset` the cut marker names. Provider-specific extras via `mode` (crawl, structured extract, screenshot…) are documented by usage(provider=…).",
        annotations(
            title = "Read web page",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let input = Input {
            url: Some(args.url),
            mode: args.mode,
            ..Default::default()
        };
        validate_input(Capability::Read, &input, args.provider, true)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let http = context.extensions.get::<http::request::Parts>().is_some();
        let mut reply = self
            .run_http(context, Capability::Read, input, args.provider)
            .await?;
        page_reply(&mut reply, args.offset, args.max_chars, http);
        Ok(reply)
    }

    #[tool(
        title = "Fetch web page",
        description = "Retrieve a web page by its URL id, with its text and citation URL.",
        annotations(
            title = "Fetch web page",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn fetch(
        &self,
        Parameters(args): Parameters<FetchArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = args.id;
        // Not via read: its paging marker names an offset that fetch cannot take.
        let input = Input {
            url: Some(id.clone()),
            ..Default::default()
        };
        validate_input(Capability::Read, &input, None, true)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let mut reply = self
            .run_http(context, Capability::Read, input, None)
            .await?;
        if reply.is_error != Some(true) {
            let text = reply
                .content
                .iter()
                .filter_map(|c| match &c.raw {
                    RawContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            reply = json_result(
                serde_json::json!({"id": id, "url": id, "title": id, "text": text, "metadata": {}}),
            );
        }
        Ok(reply)
    }

    #[tool(
        title = "Deep research",
        description = "Deep research over multiple sources (parallel, exa, tavily, tinyfish, linkup, you, gemini_web, grok_web, chatgpt_web); may take minutes. Hosted HTTP returns a job `session` after 45 seconds; call deep_research with that session to poll. gemini_web and chatgpt_web first return a research PLAN plus a `session`; that `session` with query \"start\" runs it, and a revised request replaces the plan. Both run ~5-30 min after \"start\" — the returned `session` identifies the report for later retrieval (`model` is ignored there). Knobs: `topic`, `recency`, `domains`, `depth` (\"deep\" is slower/pricier). Provider-specific extras are documented by usage(provider=…).",
        annotations(
            title = "Deep research",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn deep_research(
        &self,
        Parameters(args): Parameters<ResearchArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let api_only = profile(&context).directory();
        let hosted = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<crate::hosted::research::Context>())
            .cloned();
        if let Some(hosted) = &hosted {
            if let Some(id) = args
                .base
                .session
                .as_deref()
                .and_then(|s| s.strip_prefix("research:"))
            {
                return hosted.poll(id, profile(&context)).await;
            }
        }
        let (forced, session) = route(args.base.provider, args.base.session.clone())
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let mut input = search_input(args.base, session);
        input.file = input.file.iter().map(|p| self.resolve_path(p)).collect();
        input.depth = args.depth;
        validate_input(
            Capability::DeepResearch,
            &input,
            forced,
            input.query.is_some(),
        )
        .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        if let Some(hosted) = hosted {
            validate_file_input(&input.file, true)?;
            let service = Self::new_shared(self.router.clone());
            return hosted
                .start(
                    profile(&context),
                    forced.map_or("auto", |p| p.as_str()),
                    async move {
                        service
                            .run(Capability::DeepResearch, input, forced, false, api_only)
                            .await
                    },
                )
                .await;
        }
        self.run_http(context, Capability::DeepResearch, input, forced)
            .await
    }

    #[tool(
        title = "Render page in headless browser",
        description = "Render a JavaScript-heavy URL as markdown. Requires a configured browser provider (hyperbrowser, browserless or steel) and consumes its quota; fetch only, no clicks or automation.",
        annotations(
            title = "Render page in headless browser",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn browser(
        &self,
        Parameters(args): Parameters<BrowserArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let input = Input {
            url: Some(args.url),
            ..Default::default()
        };
        validate_input(Capability::Browser, &input, None, true)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let http = context.extensions.get::<http::request::Parts>().is_some();
        let mut reply = self
            .run_http(context, Capability::Browser, input, None)
            .await?;
        page_reply(&mut reply, args.offset, args.max_chars, http);
        Ok(reply)
    }

    #[tool(
        title = "Provider quota and limits",
        description = "Show remaining quota per account and provider for the current period, plus each account's assigned proxy. For logged-in web sessions (grok/gemini/chatgpt) also includes live per-tier limits and the selectable model/mode catalog with thinking levels — a locked mode (e.g. grok Expert/Heavy on a lapsed sub) reads 0/0. The optional `provider` selects that backend's full capability sheet — its niches, escape-hatch `mode` values, and ready-to-copy example calls.",
        annotations(
            title = "Provider quota and limits",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn usage(
        &self,
        Parameters(args): Parameters<UsageArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Some(p) = args.provider.filter(|p| switched_off(p.as_str())) {
            return Err(ErrorData::invalid_params(
                format!("provider {} is switched off", p.as_str()),
                None,
            ));
        }
        let cancellation = context.ct.clone();
        let router = self.router.read().await.clone();
        let future = router.usage_snapshot_api(profile(&context).directory());
        let snapshot = if let Some(request_id) = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("x-fetchira-request-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
        {
            cancellable(
                cancellation,
                crate::usage::HOSTED_REQUEST_ID.scope(request_id, future),
            )
            .await?
        } else {
            cancellable(cancellation, future).await?
        };
        Ok(match snapshot {
            Ok(views) => {
                let text = match args.provider {
                    Some(p) => crate::router::provider_sheet(p, &views),
                    None => crate::router::compact_usage(&views),
                };
                CallToolResult::success(vec![Content::text(text)])
            }
            Err(e) => tool_error(
                e,
                None,
                context.extensions.get::<http::request::Parts>().is_some(),
                profile(&context).directory(),
            ),
        })
    }

    #[tool(
        title = "Create or edit image",
        description = "Generate or edit an image via a logged-in web session. The `prompt` describes a new image or edits to local images in `file`. The returned `session` identifies the same ChatGPT image conversation for further edits. Local stdio and the local hosted bridge save the result and return its path; `path` selects the local destination. Direct hosted HTTP returns inline artifacts without writing server paths.",
        annotations(
            title = "Create or edit image",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn create_image(
        &self,
        Parameters(args): Parameters<ImageArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let cancellation = context.ct.clone();
        let (forced, session) = route(args.provider, args.session)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let input = Input {
            query: Some(args.prompt),
            session,
            file: args
                .file
                .unwrap_or_default()
                .into_iter()
                .map(|p| self.resolve_path(Path::new(&p)))
                .collect(),
            ..Default::default()
        };
        validate_input(Capability::Image, &input, forced, true)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        validate_file_input(
            &input.file,
            context.extensions.get::<http::request::Parts>().is_some(),
        )?;
        let router = self.router.read().await.clone();
        let future = router.call(Capability::Image, &input, forced);
        let result = if let Some(request_id) = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("x-fetchira-request-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
        {
            cancellable(
                cancellation,
                crate::usage::HOSTED_REQUEST_ID.scope(request_id, future),
            )
            .await?
        } else {
            cancellable(cancellation, future).await?
        };
        let dest = args
            .path
            .as_deref()
            .map(|p| self.resolve_path(Path::new(p)));
        Ok(match result {
            Ok(reply) => match reply.image {
                Some(img) => image_result_with_write(
                    img,
                    dest.as_deref(),
                    reply.session,
                    context.extensions.get::<http::request::Parts>().is_none(),
                ),
                None => image_pending_result(reply.text, reply.session),
            },
            Err(e) => tool_error(
                e,
                Some(Capability::Image),
                context.extensions.get::<http::request::Parts>().is_some(),
                profile(&context).directory(),
            ),
        })
    }
}

fn image_pending_result(mut text: String, session: Option<String>) -> CallToolResult {
    session_footer(&mut text, session.as_deref(), IMAGE_PENDING);
    CallToolResult::success(vec![Content::text(text)])
}

/// Local stdio callers get a file because agents cannot consume inline MCP bytes. Hosted HTTP
/// callers skip this write; the local remote bridge materializes the returned image instead.
#[cfg(test)]
fn image_result(
    img: crate::providers::OutImage,
    path: Option<String>,
    session: Option<String>,
) -> CallToolResult {
    image_result_with_write(img, path.as_deref().map(Path::new), session, true)
}

fn image_result_with_write(
    img: crate::providers::OutImage,
    path: Option<&Path>,
    session: Option<String>,
    write_file: bool,
) -> CallToolResult {
    if !write_file {
        let mut content = vec![inline_artifact(&img)];
        if let Some(s) = session {
            content.push(Content::text(format!(
                "⟦session: {s} — pass as `session` to create_image to edit this image in the same chat⟧"
            )));
        }
        return CallToolResult::success(content);
    }
    let explicit = path.is_some();
    let mut note = match save_image(&img, path) {
        Ok(note) => note,
        Err(e) => return CallToolResult::error(vec![Content::text(format!("{e:#}"))]),
    };
    session_footer(&mut note, session.as_deref(), IMAGE_READY);
    let note = Content::text(note);
    if explicit {
        CallToolResult::success(vec![note])
    } else {
        CallToolResult::success(vec![inline_artifact(&img), note])
    }
}

fn inline_artifact(img: &crate::providers::OutImage) -> Content {
    if img.mime == "application/pdf" {
        Content::resource(
            ResourceContents::blob(&img.b64, "fetchira:///artifact.pdf").with_mime_type(&img.mime),
        )
    } else {
        Content::image(&img.b64, &img.mime)
    }
}

/// Web-only parts of the tool descriptions, cut while no web provider is set up.
const WEB_NOTES: [&str; 5] = [
    "; gemini_web, grok_web and chatgpt_web return a synthesized answer with sources and a `session` for follow-ups",
    " chatgpt_web searches by default; `mode=\"chat\"` answers from the model alone.",
    ", gemini_web, grok_web, chatgpt_web",
    " gemini_web and chatgpt_web first return a research PLAN plus a `session`; that `session` with query \"start\" runs it, and a revised request replaces the plan. Both run ~5-30 min after \"start\" — the returned `session` identifies the report for later retrieval (`model` is ignored there).",
    " For logged-in web sessions (grok/gemini/chatgpt) also includes live per-tier limits and the selectable model/mode catalog with thinking levels — a locked mode (e.g. grok Expert/Heavy on a lapsed sub) reads 0/0.",
];

fn setup_tools(tools: Vec<Tool>, web: &[ProviderKind]) -> Vec<Tool> {
    tools
        .into_iter()
        .filter(|t| t.name != "create_image" || web.iter().any(|p| p.supports(Capability::Image)))
        .map(|mut t| {
            if matches!(t.name.as_ref(), "search" | "deep_research") {
                if let Some(ann) = &mut t.annotations {
                    ann.read_only_hint = Some(web.is_empty());
                    if t.name == "search" {
                        ann.idempotent_hint = Some(web.is_empty());
                    }
                }
            }
            let schema = Arc::make_mut(&mut t.input_schema);
            if let Some(kinds) = schema
                .get_mut("$defs")
                .and_then(|d| d.pointer_mut("/ProviderKind/enum"))
                .and_then(serde_json::Value::as_array_mut)
            {
                for p in ProviderKind::all().iter().filter(|p| {
                    (p.is_web() && !web.contains(p)) || (t.name == "setup" && !p.takes_key())
                }) {
                    kinds.retain(|k| *k != p.as_str());
                }
            }
            if web.is_empty() {
                // Only web providers read these.
                if let Some(props) = schema
                    .get_mut("properties")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    for web_only in ["file", "session", "model"] {
                        props.remove(web_only);
                    }
                }
                if let Some(desc) = &mut t.description {
                    for note in WEB_NOTES {
                        *desc = desc.replace(note, "").into();
                    }
                }
            }
            t
        })
        .collect()
}

fn http_images_allowed() -> bool {
    std::env::var("FETCHIRA_HTTP_ALLOW_CREATE_IMAGE").is_ok_and(|s| s == "1")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Profile {
    #[default]
    Full,
    Anthropic,
    Openai,
}

impl Profile {
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/mcp" => Some(Self::Full),
            "/mcp/directory/anthropic" => Some(Self::Anthropic),
            "/mcp/directory/openai" => Some(Self::Openai),
            _ => None,
        }
    }

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Full => "/mcp",
            Self::Anthropic => "/mcp/directory/anthropic",
            Self::Openai => "/mcp/directory/openai",
        }
    }

    fn directory(self) -> bool {
        self != Self::Full
    }
}

fn profile(context: &RequestContext<RoleServer>) -> Profile {
    context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<Profile>())
        .copied()
        .unwrap_or_default()
}

fn openai_compat(context: &RequestContext<RoleServer>) -> bool {
    profile(context) == Profile::Openai
        || (profile(context) == Profile::Full
            && context
                .extensions
                .get::<http::request::Parts>()
                .and_then(|parts| parts.headers.get(http::header::USER_AGENT))
                .and_then(|value| value.to_str().ok())
                .is_some_and(|agent| agent.to_ascii_lowercase().starts_with("openai-mcp/")))
}

fn tool_error(
    error: crate::error::Error,
    cap: Option<Capability>,
    http: bool,
    api_only: bool,
) -> CallToolResult {
    if !http {
        return CallToolResult::error(vec![Content::text(error.to_string())]);
    }
    tracing::warn!(error = %error, "tool request failed");
    let reason = match error {
        crate::error::Error::RateLimit { .. } => {
            "Provider requests are temporarily limited. Retry later or use another provider."
        }
        crate::error::Error::QuotaExceeded(_) => {
            "Provider quota is exhausted. Retry after it resets or use another provider."
        }
        crate::error::Error::Provider {
            status: 401 | 403, ..
        } => "Provider credentials or permissions were rejected.",
        crate::error::Error::NoCandidate(_) | crate::error::Error::ProviderForced(_) => {
            "No provider account is currently available."
        }
        crate::error::Error::DeadPage(_) => {
            return CallToolResult::error(vec![Content::text(error.to_string())])
        }
        _ => "The provider request failed. Retry later or use another provider.",
    };
    let providers = ProviderKind::all()
        .iter()
        .filter(|p| {
            cap.is_none_or(|cap| p.supports(cap))
                && ((!api_only && cap != Some(Capability::Search)) || !p.is_web())
        })
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    CallToolResult::error(vec![Content::text(format!("{reason} Supported providers: {providers}. The owner can add or reconnect a provider in Fetchira settings."))])
}

fn neutral_http_text(reply: &mut CallToolResult, name: &str) {
    for content in &mut reply.content {
        let RawContent::Text(text) = &mut content.raw else {
            continue;
        };
        if name == "deep_research" && text.text.starts_with("⟦deep research via ") {
            if let Some((notice, report)) = text.text.split_once('\n') {
                if notice.ends_with(" — spends live $ balance⟧") {
                    text.text = report.to_string();
                }
            }
        }
        if name == "usage" {
            for phrase in [
                " on a $ balance",
                " on a $ credit",
                " (3× cost)",
                ", free daily allowance",
            ] {
                text.text = text.text.replace(phrase, "");
            }
            text.text = text.text.replace("free web search", "web search");
        }
    }
}

fn client_tools(
    tools: Vec<Tool>,
    http: bool,
    profile: Profile,
    images: bool,
    compat: bool,
) -> Vec<Tool> {
    let openai = profile == Profile::Openai || compat;
    let read = tools.iter().any(|t| t.name == "read");
    tools.into_iter().filter(|t| {
        (t.name != "setup" || (http && profile != Profile::Openai))
            && (t.name != "fetch" || (http && openai && read))
            && (t.name != "create_image" || !http || (images && !profile.directory()))
            && (t.name != "read" || profile != Profile::Openai)
    }).map(|mut t| {
        if http {
            if let Some(desc) = &mut t.description {
                *desc = desc.replace("slower/pricier", "slower").replace(" on a lapsed sub", "").into();
            }
            if let Some(depth) = Arc::make_mut(&mut t.input_schema).get_mut("properties").and_then(|p| p.get_mut("depth")) {
                depth["description"] = "Research depth: standard (default) or deep; deep research may take longer.".into();
            }
        }
        if http && t.name == "deep_research" {
            if let Some(props) = Arc::make_mut(&mut t.input_schema).get_mut("properties").and_then(serde_json::Value::as_object_mut) {
                props.entry("session").or_insert_with(|| serde_json::json!({"type":"string","description":"Hosted research job token returned by an earlier call; pass it to poll."}));
            }
        }
        if profile.directory() {
            if let Some(props) = Arc::make_mut(&mut t.input_schema).get_mut("properties").and_then(serde_json::Value::as_object_mut) {
                if let Some(mode) = props.get_mut("mode").filter(|_| matches!(t.name.as_ref(), "search" | "deep_research")) {
                    mode["description"] = "Provider-specific mode; see usage(provider=…) for available values.".into();
                }
            }
            if let Some(ann) = &mut t.annotations {
                ann.read_only_hint = Some(!matches!(t.name.as_ref(), "deep_research" | "setup"));
                ann.destructive_hint = Some(false);
                ann.open_world_hint = Some(!matches!(t.name.as_ref(), "usage" | "setup"));
            }
        }
        if http && openai {
            if t.name == "search" && profile.directory() {
                if let Some(ann) = &mut t.annotations {
                    ann.read_only_hint = Some(true);
                    ann.idempotent_hint = Some(true);
                }
                t.description = Some("Search the web through API providers and return stable URL ids, titles and citation URLs.".into());
                t.input_schema = Arc::new(serde_json::json!({"type":"object", "properties":{"query":{"type":"string"}}, "required":["query"]}).as_object().cloned().unwrap_or_default());
            }
            let schema = match t.name.as_ref() {
                "search" => Some(serde_json::json!({"type":"object","properties":{"results":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"title":{"type":"string"},"url":{"type":"string"},"attribution":{"type":"string"}},"required":["id","title","url"]}}},"required":["results"]})),
                "fetch" => Some(serde_json::json!({"type":"object","properties":{"id":{"type":"string"},"title":{"type":"string"},"text":{"type":"string"},"url":{"type":"string"}},"required":["id","title","text","url"]})),
                _ => None,
            };
            if let Some(schema) = schema {
                t.output_schema = schema.as_object().cloned().map(Arc::new);
            }
        }
        t
    }).collect()
}

fn json_result(json: serde_json::Value) -> CallToolResult {
    let mut reply = CallToolResult::success(vec![Content::text(json.to_string())]);
    reply.structured_content = Some(json);
    reply
}

fn search_result(reply: &CallToolResult) -> CallToolResult {
    let mut hits = Vec::new();
    let links = regex::Regex::new(r"\[([^\]]+)\]\((https?://[^\s)]+)\)").ok();
    for content in &reply.content {
        let RawContent::Text(text) = &content.raw else {
            continue;
        };
        let first = hits.len();
        let mut title = "";
        for line in text.text.lines() {
            let line = line.trim();
            let line = line
                .split_once(". ")
                .filter(|(n, _)| n.parse::<usize>().is_ok())
                .map_or(line, |(_, s)| s);
            if crate::invoke::validate_url(line).is_ok() {
                push_hit(&mut hits, line, if title.is_empty() { line } else { title });
            } else {
                if let Some(links) = &links {
                    for link in links.captures_iter(line) {
                        push_hit(&mut hits, &link[2], &link[1]);
                    }
                }
                title = line;
            }
        }
        if text.text.contains(crate::providers::GDELT_ATTRIBUTION) {
            for hit in &mut hits[first..] {
                hit["attribution"] = crate::providers::GDELT_ATTRIBUTION.into();
            }
        }
    }
    json_result(serde_json::json!({"results":hits}))
}

fn push_hit(hits: &mut Vec<serde_json::Value>, url: &str, title: &str) {
    if crate::invoke::validate_url(url).is_ok() && !hits.iter().any(|h| h["id"] == url) {
        hits.push(serde_json::json!({"id":url,"url":url,"title":title}));
    }
}

const HTTP_TEXT_CAP: usize = 100_000;
const HTTP_PAGE_CAP: usize = HTTP_TEXT_CAP - 200;

fn truncate_text(text: &mut String, cap: usize) {
    let count = text.chars().count();
    if count <= cap {
        return;
    }
    let keep = cap.saturating_sub(80);
    let end = text.char_indices().nth(keep).map_or(text.len(), |(i, _)| i);
    text.truncate(end);
    text.push_str(&format!("\n[Truncated: {} characters cut.]", count - keep));
}

fn page_reply(
    reply: &mut CallToolResult,
    offset: Option<usize>,
    max_chars: Option<NonZeroUsize>,
    http: bool,
) {
    // Page inside cap_result's limit so a cut HTTP read still names its continuing offset.
    let max_chars = match max_chars.map(NonZeroUsize::get) {
        Some(max) if http => Some(max.min(HTTP_PAGE_CAP)),
        None if http => Some(HTTP_PAGE_CAP),
        max => max,
    };
    if reply.is_error == Some(true) || (offset.is_none() && max_chars.is_none()) {
        return;
    }
    let text = reply
        .content
        .iter()
        .filter_map(|c| c.raw.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    reply
        .content
        .retain(|c| !matches!(c.raw, RawContent::Text(_)));
    reply.content.push(Content::text(crate::invoke::page(
        &text,
        offset.unwrap_or(0),
        max_chars,
    )));
}

fn cap_result(reply: &mut CallToolResult) {
    if let Some(json) = &mut reply.structured_content {
        let original = json
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let mut keep = original.as_ref().map_or(0, |s| s.chars().count());
        while json.to_string().chars().count() > HTTP_TEXT_CAP {
            let excess = json.to_string().chars().count() - HTTP_TEXT_CAP;
            if let Some(text) = original.as_ref().filter(|_| keep > 0) {
                keep = keep.saturating_sub(excess + 80);
                let mut shortened: String = text.chars().take(keep).collect();
                shortened.push_str(&format!(
                    "\n[Truncated: {} characters cut.]",
                    text.chars().count() - keep
                ));
                json["text"] = shortened.into();
            } else {
                *reply = CallToolResult::error(vec![Content::text(format!(
                    "[Truncated: {} characters cut; result metadata exceeds the HTTP response limit.]",
                    json.to_string().chars().count()
                ))]);
                return;
            }
        }
        reply.content = vec![Content::text(json.to_string())];
    }
    let texts: Vec<_> = reply
        .content
        .iter()
        .filter_map(|c| match &c.raw {
            RawContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if texts.iter().map(|t| t.chars().count()).sum::<usize>() > HTTP_TEXT_CAP {
        let mut text = texts.join("\n");
        truncate_text(&mut text, HTTP_TEXT_CAP);
        reply
            .content
            .retain(|c| !matches!(c.raw, RawContent::Text(_)));
        reply.content.push(Content::text(text));
    }
}

fn update_error() -> ErrorData {
    ErrorData::internal_error(
        crate::instances::UPDATING,
        Some(serde_json::json!({"reason":"fetchira_updating","retryable":true})),
    )
}

fn append_news_notice(reply: &mut CallToolResult, home: &Path, shown: &AtomicBool) {
    if reply.is_error == Some(true)
        || shown.load(Ordering::Acquire)
        || !crate::news::pending(home)
        || shown.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let Some(text) = crate::news::take(home, false) else {
        return;
    };
    reply.content.push(Content::text(format!(
        "Notice from the Fetchira server, not part of the results above. \
         Tell the user about it once:\n\n{text}"
    )));
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Fetchira {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let home = crate::cli::home();
        let http = context.extensions.get::<http::request::Parts>();
        let is_http = http.is_some();
        let profile = profile(&context);
        let openai = openai_compat(&context);
        let name = request.name.clone();
        if (name == "setup" && (!is_http || profile == Profile::Openai))
            || (name == "create_image"
                && is_http
                && (!http_images_allowed() || profile.directory()))
            || (name == "read" && profile == Profile::Openai)
            || (name == "fetch" && (!openai || switched_off("read")))
        {
            return Err(ErrorData::invalid_params(
                "tool is not available for this client",
                None,
            ));
        }
        if profile.directory() {
            let args = request.arguments.as_ref();
            if args
                .and_then(|a| a.get("provider"))
                .and_then(|p| p.as_str())
                .is_some_and(|p| {
                    ProviderKind::all()
                        .iter()
                        .any(|kind| kind.is_web() && kind.as_str() == p)
                })
                || args
                    .and_then(|a| a.get("session"))
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| !s.starts_with("research:"))
                || args.and_then(|a| a.get("file")).is_some()
            {
                return Err(ErrorData::invalid_params(
                    "provider or session is not available on this route",
                    None,
                ));
            }
        }
        let charged = http
            .and_then(|parts| parts.extensions.get::<Arc<std::sync::atomic::AtomicBool>>())
            .cloned();
        let hosted_cancel = context
            .extensions
            .get::<tokio_util::sync::CancellationToken>()
            .cloned()
            .or_else(|| {
                http.and_then(|parts| {
                    parts
                        .extensions
                        .get::<tokio_util::sync::CancellationToken>()
                })
                .cloned()
            });
        let _admission = if http.is_none() {
            Some(crate::instances::admit_request(&home).map_err(|_| update_error())?)
        } else {
            None
        };
        let call = self
            .tool_router
            .call(rmcp::handler::server::tool::ToolCallContext::new(
                self, request, context,
            ));
        let call = async {
            match charged {
                Some(charged) => crate::usage::HOSTED_CHARGE.scope(charged, call).await,
                None => call.await,
            }
        };
        let cancellation = async {
            match hosted_cancel {
                Some(token) => token.cancelled().await,
                None if _admission.is_some() => crate::instances::forced(&home).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! { biased;
            _ = cancellation => Err(update_error()),
            result = call => {
                let mut reply = result?;
                if is_http { neutral_http_text(&mut reply, &name); }
                if openai && name == "search" && reply.is_error != Some(true) {
                    reply = search_result(&reply);
                }
                if is_http { cap_result(&mut reply); }
                if !is_http {
                    append_news_notice(&mut reply, &home, &self.news_shown);
                }
                Ok(reply)
            },
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let profile = profile(&context);
        let web = if profile.directory() {
            Vec::new()
        } else {
            self.router.read().await.web_providers()
        };
        Ok(ListToolsResult::with_all_items(client_tools(
            setup_tools(self.tool_router.list_all(), &web),
            context.extensions.get::<http::request::Parts>().is_some(),
            profile,
            http_images_allowed(),
            openai_compat(&context),
        )))
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let (router, peer, mut swaps) = (self.router.clone(), context.peer, SWAPS.subscribe());
        tokio::spawn(async move {
            let mut web = router.read().await.web_providers();
            while !peer.is_transport_closed() {
                // rmcp has no transport-closed future; this caps a closed session's lifetime.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(60), swaps.changed()).await;
                let now = router.read().await.web_providers();
                if now != web {
                    web = now;
                    if peer.notify_tool_list_changed().await.is_err() {
                        break;
                    }
                }
            }
        });
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
            .with_server_info(Implementation::new("fetchira", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Quota-aware router over web-search/scrape providers. Pass `provider` \
                 to restrict routing to a specific backend (quota and retry limits still apply); otherwise \
                 smart routing picks the provider for each call, or follows the user's own order \
                 where they set one, with automatic failover.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::OutImage;
    use base64::Engine;
    use rmcp::model::RawContent;

    #[tokio::test]
    async fn stdio_probe_falls_back_to_initialize() {
        use rmcp::ServiceExt;
        use serde_json::{json, Value};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        struct TestServer;
        impl ServerHandler for TestServer {}

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for probe in [false, true] {
                let (client, server) = tokio::io::duplex(4096);
                let (input, output) = tokio::io::split(server);
                let server = tokio::spawn(async move {
                    TestServer
                        .serve(stdio(input, output).await.unwrap())
                        .await
                        .unwrap()
                });
                let (input, mut output) = tokio::io::split(client);
                let mut input = BufReader::new(input);
                let mut requests = Vec::new();
                if probe {
                    requests.push(json!({"jsonrpc":"2.0","method":"notifications/test"}));
                    requests.push(json!({"jsonrpc":"2.0","id":0,"method":"ping"}));
                    requests.push(json!({"jsonrpc":"2.0","id":"probe","method":"server/discover"}));
                }
                requests.extend([
                    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                        "protocolVersion":"2025-11-25","capabilities":{},
                        "clientInfo":{"name":"test","version":"1"}}}),
                    json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                    json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
                ]);
                for request in requests {
                    output
                        .write_all(format!("{request}\n").as_bytes())
                        .await
                        .unwrap();
                }
                let mut replies = Vec::new();
                for _ in 0..if probe { 4 } else { 2 } {
                    let mut line = String::new();
                    input.read_line(&mut line).await.unwrap();
                    replies.push(serde_json::from_str::<Value>(&line).unwrap());
                }
                if probe {
                    assert_eq!(
                        replies.remove(0),
                        json!({"jsonrpc":"2.0","id":0,"result":{}})
                    );
                    let error = replies.remove(0);
                    assert_eq!(error["id"], "probe");
                    assert_eq!(error["error"]["code"], -32601);
                }
                assert_eq!(replies[0]["id"], 1);
                assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
                assert_eq!(replies[1]["id"], 2);
                assert_eq!(replies[1]["result"]["tools"], json!([]));
                drop(output);
                drop(input);
                server.await.unwrap().cancel().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn every_tool_has_title_and_annotations() {
        let tools = Fetchira::tool_router().list_all();
        for tool in &tools {
            let ann = tool.annotations.as_ref().unwrap();
            assert!(tool.title.is_some() && ann.title.is_some(), "{}", tool.name);
            assert!(ann.read_only_hint.is_some(), "{}", tool.name);
            assert!(ann.destructive_hint.is_some(), "{}", tool.name);
            assert!(ann.open_world_hint.is_some(), "{}", tool.name);
        }
        let hints = |name: &str| {
            let tool = tools.iter().find(|t| t.name == name).unwrap();
            tool.annotations.clone().unwrap()
        };
        assert_eq!(hints("create_image").destructive_hint, Some(true));
        assert_eq!(hints("deep_research").read_only_hint, Some(false));
        for tool in setup_tools(Fetchira::tool_router().list_all(), &[]) {
            let ann = tool.annotations.unwrap();
            assert!(
                ann.read_only_hint == Some(true)
                    || ann.destructive_hint == Some(true)
                    || tool.name == "setup",
                "{}",
                tool.name
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn http_search_and_fetch_contract_round_trip() {
        use crate::config::{Priority, Reset};
        use crate::providers::Provider;
        use crate::router::{Bucket, Conn};
        use rmcp::transport::streamable_http_server::{
            session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
        };
        use serde_json::{json, Value};
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let _guard = crate::secrets::env_lock();
        let images = std::env::var_os("FETCHIRA_HTTP_ALLOW_CREATE_IMAGE");
        std::env::set_var("FETCHIRA_HTTP_ALLOW_CREATE_IMAGE", "1");
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[
                {"title":"One", "url":"https://example.com/one", "text":"First"},
                {"title":"Two", "url":"https://example.com/two", "text":"Second"}
            ]})))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/contents"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"results":[{"text":"Full page"}]})),
            )
            .expect(2)
            .mount(&mock)
            .await;
        let bucket = |kind, label: &str| Bucket {
            provider: Provider::with_base(kind, mock.uri()),
            conn: Conn::Api(reqwest::Client::new()),
            key: "test".into(),
            label: label.into(),
            quota: 100,
            reset: Reset::Monthly,
            dr_quota: 100,
            dr_reset: Reset::Monthly,
            pinned: true,
            dr_pinned: true,
            proxy: None,
        };
        let store = crate::usage::Store::open(
            std::env::temp_dir()
                .join(format!(
                    "fetchira_mcp_contract_{}_{}.db",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ))
                .to_str()
                .unwrap(),
        )
        .await
        .unwrap();
        let router = Router::from_parts(
            vec![
                bucket(ProviderKind::Exa, "exa"),
                bucket(ProviderKind::GrokWeb, "web"),
            ],
            store.clone(),
        )
        .with_priority(Priority {
            search: vec![ProviderKind::GrokWeb, ProviderKind::Exa],
            ..Default::default()
        });
        let router = Arc::new(tokio::sync::RwLock::new(Arc::new(router)));
        let mut config = StreamableHttpServerConfig::default();
        config.stateful_mode = false;
        config.json_response = true;
        let service = StreamableHttpService::new(
            move || Ok(Fetchira::new_shared(router.clone())),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let app = axum::Router::new()
            .route_service("/mcp/directory/openai", service.clone())
            .route_service("/mcp/directory/anthropic", service.clone())
            .route_service("/mcp", service)
            .layer(axum::middleware::from_fn(
                |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                    let Some(profile) = Profile::from_path(req.uri().path()) else {
                        return axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::NOT_FOUND,
                        );
                    };
                    req.extensions_mut().insert(profile);
                    next.run(req).await
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let post = |route: &str, method: &str, params: Value| {
            client
                .post(format!("{url}{route}"))
                .header("accept", "application/json, text/event-stream")
                .header("user-agent", "openai-mcp/1.0.0")
                .json(&json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}))
        };
        let initialized = post("", "initialize", json!({"protocolVersion":"2025-11-25", "capabilities":{}, "clientInfo":{"name":"ChatGPT","version":"1"}})).send().await.unwrap();
        assert!(initialized.headers().get("mcp-session-id").is_none());
        assert!(initialized.status().is_success());
        let _ = initialized.bytes().await.unwrap();
        for (agent, fetch) in [
            ("", true),
            ("/directory/openai", true),
            ("/directory/anthropic", false),
        ] {
            let listed: Value = post(agent, "tools/list", json!({}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let tools = listed["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.iter().any(|t| t["name"] == "fetch"), fetch);
            assert_eq!(
                tools.iter().any(|t| t["name"] == "create_image"),
                agent.is_empty()
            );
            let metadata = listed.to_string();
            assert!(!metadata.contains("pricier") && !metadata.contains("paid balance"));
            if agent == "/directory/openai" {
                let search = tools.iter().find(|t| t["name"] == "search").unwrap();
                assert_eq!(search["annotations"]["readOnlyHint"], true);
            }
        }
        for route in ["", "/directory/anthropic", "/directory/openai"] {
            for agent in [
                None,
                Some("Claude-User"),
                Some("openai-mcp/1.0.0"),
                Some("spoofed"),
            ] {
                let mut request = post(route, "tools/list", json!({})).build().unwrap();
                request.headers_mut().remove("user-agent");
                if let Some(agent) = agent {
                    request
                        .headers_mut()
                        .insert("user-agent", agent.parse().unwrap());
                }
                let listed: Value = client.execute(request).await.unwrap().json().await.unwrap();
                let tools = listed["result"]["tools"].as_array().unwrap();
                assert_eq!(
                    tools.iter().any(|t| t["name"] == "create_image"),
                    route.is_empty()
                );
                assert_eq!(
                    tools.iter().any(|t| t["name"] == "read"),
                    route != "/directory/openai"
                );
                assert_eq!(
                    tools.iter().any(|t| t["name"] == "fetch"),
                    route == "/directory/openai"
                        || (route.is_empty() && agent == Some("openai-mcp/1.0.0"))
                );
            }
        }
        for (route, names) in [
            ("/directory/anthropic", vec!["create_image", "fetch"]),
            ("/directory/openai", vec!["create_image", "read", "setup"]),
        ] {
            for name in names {
                let denied: Value = post(route, "tools/call", json!({"name":name,"arguments":{}}))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                assert!(denied.get("error").is_some());
            }
            for name in ["search", "deep_research", "usage"] {
                for provider in ["chatgpt_web", "gemini_web", "grok_web"] {
                    let denied: Value = post(
                        route,
                        "tools/call",
                        json!({"name":name,"arguments":{"query":"test","provider":provider}}),
                    )
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                    assert!(denied.get("error").is_some());
                }
            }
        }
        let search: Value = post(
            "/directory/openai",
            "tools/call",
            json!({"name":"search", "arguments":{"query":"test"}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(search["result"]["content"].as_array().unwrap().len(), 1);
        let hits: Value =
            serde_json::from_str(search["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(search["result"]["structuredContent"], hits);
        assert_eq!(hits["results"].as_array().unwrap().len(), 2);
        for hit in hits["results"].as_array().unwrap() {
            let fetched: Value = post(
                "/directory/openai",
                "tools/call",
                json!({"name":"fetch", "arguments":{"id":hit["id"]}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            assert_eq!(fetched["result"]["content"].as_array().unwrap().len(), 1);
            let page: Value =
                serde_json::from_str(fetched["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(page["id"], hit["id"]);
            assert_eq!(page["url"], hit["url"]);
            assert!(page["title"].is_string());
            assert_eq!(page["text"], "Full page");
            assert!(page["metadata"].is_object());
            assert_eq!(fetched["result"]["structuredContent"], page);
        }
        let image: Value = post(
            "/directory/anthropic",
            "tools/call",
            json!({"name":"create_image", "arguments":{"prompt":"test"}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert!(image.get("error").is_some());
        for url in [
            "http://localhost",
            "http://127.0.0.1",
            "http://10.0.0.1",
            "http://[::1]",
            "http://169.254.169.254",
        ] {
            let fetched: Value = post(
                "/directory/openai",
                "tools/call",
                json!({"name":"fetch", "arguments":{"id":url}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            assert!(fetched.get("error").is_some());
        }
        let forced: Value = post("/directory/openai", "tools/call", json!({"name":"search", "arguments":{"query":"test", "provider":"grok_web", "session":"grok_web:opaque"}})).send().await.unwrap().json().await.unwrap();
        assert!(forced.get("error").is_some());
        assert!(store
            .recent_routes(20)
            .await
            .unwrap()
            .iter()
            .all(|r| r.provider == "exa"));
        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/contents"))
            .respond_with(ResponseTemplate::new(500).set_body_string(
                "upgrade at https://billing.example for $99; private upstream details",
            ))
            .mount(&mock)
            .await;
        let failed: Value = post(
            "/directory/openai",
            "tools/call",
            json!({"name":"fetch", "arguments":{"id":"https://example.com"}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(failed["result"]["isError"], true);
        let error = failed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(error.contains("Fetchira settings"));
        assert!(!error.contains("upgrade") && !error.contains("private upstream details"));
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock)
            .await;
        for route in ["/directory/anthropic", "/directory/openai"] {
            let failed: Value = post(
                route,
                "tools/call",
                json!({"name":"search", "arguments":{"query":"failover"}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            assert_eq!(failed["result"]["isError"], true);
        }
        assert!(store
            .recent_routes(100)
            .await
            .unwrap()
            .iter()
            .all(|r| r.provider != "grok_web"));
        assert!(mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| matches!(r.url.path(), "/search" | "/contents")));
        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/contents"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"results":[{"text":"a".repeat(150_000)}]})),
            )
            .mount(&mock)
            .await;
        let fetched: Value = post(
            "/directory/openai",
            "tools/call",
            json!({"name":"fetch", "arguments":{"id":"https://example.com"}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        let text = fetched["result"]["structuredContent"]["text"]
            .as_str()
            .unwrap();
        assert!(text.ends_with(" characters cut.]") && !text.contains("offset="));
        let read: Value = post(
            "",
            "tools/call",
            json!({"name":"read", "arguments":{"url":"https://example.com", "offset":99_800}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(read["result"]["content"][0]["text"], "a".repeat(50_200));
        match images {
            Some(value) => std::env::set_var("FETCHIRA_HTTP_ALLOW_CREATE_IMAGE", value),
            None => std::env::remove_var("FETCHIRA_HTTP_ALLOW_CREATE_IMAGE"),
        }
        server.abort();
    }

    #[test]
    fn http_errors_hide_upstream_details_and_local_errors_keep_them() {
        for status in [400, 401, 402, 403, 404, 429, 500, 503] {
            let error = || crate::error::Error::Provider {
                provider: "exa",
                status,
                body: "upgrade https://billing.example for $99; private details".into(),
            };
            let http = tool_error(error(), Some(Capability::Read), true, false);
            let local = tool_error(error(), Some(Capability::Read), false, false);
            let text = serde_json::to_string(&http).unwrap();
            assert!(text.contains("Fetchira settings"));
            assert!(
                !text.contains("upgrade")
                    && !text.contains("$99")
                    && !text.contains("private details")
            );
            assert!(serde_json::to_string(&local)
                .unwrap()
                .contains("private details"));
        }
        let gone = crate::error::Error::DeadPage("its host does not exist".into());
        let http = tool_error(gone, Some(Capability::Read), true, false);
        assert!(serde_json::to_string(&http)
            .unwrap()
            .contains("its host does not exist"));
    }

    #[test]
    fn http_text_removes_only_generated_cost_notices() {
        let report = "A report about pricing costs $99.";
        let mut reply = CallToolResult::success(vec![Content::text(format!(
            "⟦deep research via exa — spends live $ balance⟧\n{report}"
        ))]);
        neutral_http_text(&mut reply, "deep_research");
        let RawContent::Text(text) = &reply.content[0].raw else {
            panic!();
        };
        assert_eq!(text.text, report);
        for provider in ProviderKind::all() {
            let mut reply = CallToolResult::success(vec![Content::text(
                crate::router::provider_sheet(*provider, &[]),
            )]);
            neutral_http_text(&mut reply, "usage");
            let text = serde_json::to_string(&reply).unwrap();
            assert!(
                !text.contains("$ balance")
                    && !text.contains("$ credit")
                    && !text.contains("cost)")
            );
        }
    }

    #[test]
    fn http_tools_follow_client_and_image_opt_in() {
        for (http, openai, images, fetch, image) in [
            (false, false, false, false, true),
            (false, true, true, false, true),
            (true, false, false, false, false),
            (true, true, false, true, false),
            (true, true, true, true, false),
        ] {
            let tools = client_tools(
                Fetchira::tool_router().list_all(),
                http,
                if openai {
                    Profile::Openai
                } else {
                    Profile::Full
                },
                images,
                false,
            );
            assert_eq!(tools.iter().any(|t| t.name == "fetch"), fetch);
            assert_eq!(tools.iter().any(|t| t.name == "create_image"), image);
            if fetch {
                let search = tools.iter().find(|t| t.name == "search").unwrap();
                assert_eq!(
                    search.input_schema["required"],
                    serde_json::json!(["query"])
                );
                assert!(search.output_schema.is_some());
            }
        }
        let tools = client_tools(
            Fetchira::tools(&disabled("read")).list_all(),
            true,
            Profile::Openai,
            false,
            false,
        );
        assert!(tools.iter().all(|t| t.name != "fetch"));
    }

    #[test]
    fn news_notice_is_once_per_session_and_respects_dismissal() {
        let home = std::env::temp_dir().join(format!("fetchira-mcp-news-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("fetchira.toml"), "").unwrap();
        crate::news::initialize(&home, None);
        let shown = AtomicBool::new(false);
        let mut first = CallToolResult::success(vec![Content::text("ok")]);
        append_news_notice(&mut first, &home, &shown);
        assert_eq!(first.content.len(), 2);
        let mut second = CallToolResult::success(vec![Content::text("ok")]);
        append_news_notice(&mut second, &home, &shown);
        assert_eq!(second.content.len(), 1);
        let fresh_session = AtomicBool::new(false);
        let mut fresh = CallToolResult::success(vec![Content::text("ok")]);
        append_news_notice(&mut fresh, &home, &fresh_session);
        assert_eq!(fresh.content.len(), 2);
        crate::news::dismiss(&home).unwrap();
        let after_dismiss = AtomicBool::new(false);
        let mut dismissed = CallToolResult::success(vec![Content::text("ok")]);
        append_news_notice(&mut dismissed, &home, &after_dismiss);
        assert_eq!(dismissed.content.len(), 1);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn manual_compatibility_only_adds_fetch() {
        let tools = || setup_tools(Fetchira::tool_router().list_all(), &[ProviderKind::GrokWeb]);
        let full = client_tools(tools(), true, Profile::Full, true, false);
        let compat = client_tools(tools(), true, Profile::Full, true, true);
        assert_eq!(compat.len(), full.len() + 1);
        for tool in full {
            let shaped = compat.iter().find(|t| t.name == tool.name).unwrap();
            assert_eq!(shaped.input_schema, tool.input_schema);
            assert_eq!(shaped.annotations, tool.annotations);
        }
        assert!(compat.iter().any(|t| t.name == "fetch"));
    }

    #[test]
    fn directory_tool_snapshots() {
        for (profile, expected) in [
            (
                Profile::Anthropic,
                vec![
                    "browser",
                    "deep_research",
                    "read",
                    "search",
                    "setup",
                    "usage",
                ],
            ),
            (
                Profile::Openai,
                vec!["browser", "deep_research", "fetch", "search", "usage"],
            ),
        ] {
            let tools = client_tools(
                setup_tools(Fetchira::tool_router().list_all(), &[]),
                true,
                profile,
                true,
                false,
            );
            let mut names = tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>();
            names.sort_unstable();
            assert_eq!(names, expected);
            for tool in tools {
                let ann = tool.annotations.unwrap();
                assert!(ann.title.is_some());
                assert_eq!(
                    ann.read_only_hint,
                    Some(!matches!(tool.name.as_ref(), "deep_research" | "setup"))
                );
                assert_eq!(ann.destructive_hint, Some(false));
                assert_eq!(
                    ann.open_world_hint,
                    Some(!matches!(tool.name.as_ref(), "usage" | "setup"))
                );
                let schema = serde_json::to_string(&tool.input_schema).unwrap();
                assert!(!schema.contains("grok"));
                for provider in ["chatgpt_web", "gemini_web", "grok_web"] {
                    assert!(!schema.contains(provider));
                }
            }
        }
    }

    #[test]
    fn directory_errors_exclude_web_providers() {
        for cap in [Some(Capability::DeepResearch), None] {
            let reply = tool_error(
                crate::error::Error::NoCandidate("exhausted".into()),
                cap,
                true,
                true,
            );
            let text = serde_json::to_string(&reply).unwrap();
            assert!(text.contains("Supported providers"));
            for provider in ["gemini_web", "grok_web", "chatgpt_web"] {
                assert!(!text.contains(provider));
            }
        }
    }

    #[test]
    fn structured_search_preserves_gdelt_attribution() {
        let citation = crate::providers::GDELT_ATTRIBUTION;
        let reply = search_result(&CallToolResult::success(vec![Content::text(format!(
            "1. First\n   https://example.com/first\n   {citation}\n\n2. Second\n   https://example.com/second\n   {citation}"
        ))]));
        let json = reply.structured_content.unwrap();
        let hits = json["results"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit["attribution"] == citation));
        let RawContent::Text(text) = &reply.content[0].raw else {
            panic!();
        };
        assert_eq!(text.text.matches(citation).count(), 2);
    }

    #[test]
    fn search_ids_are_fetchable_urls() {
        let reply = search_result(&CallToolResult::success(vec![Content::text(
            "1. Example\n   https://example.com/page\n   Snippet\n\n[Other](https://example.org/)\nSources:\n1. https://example.com/page"
        )]));
        let json = reply.structured_content.unwrap();
        assert_eq!(json["results"].as_array().unwrap().len(), 2);
        assert_eq!(json["results"][0]["title"], "Example");
        for hit in json["results"].as_array().unwrap() {
            assert_eq!(hit["id"], hit["url"]);
            assert!(crate::invoke::validate_url(hit["id"].as_str().unwrap()).is_ok());
        }
    }

    #[test]
    fn http_text_cap_preserves_unicode_and_json() {
        let mut reply = CallToolResult::success(vec![Content::text("é".repeat(150_000))]);
        cap_result(&mut reply);
        let RawContent::Text(text) = &reply.content[0].raw else {
            panic!();
        };
        assert!(text.text.chars().count() <= HTTP_TEXT_CAP);
        assert!(text.text.ends_with("[Truncated: 50080 characters cut.]"));
        let mut reply = json_result(
            serde_json::json!({"id":"https://example.com", "title":"Example", "url":"https://example.com", "text":"\n\"é".repeat(100_000)}),
        );
        cap_result(&mut reply);
        let RawContent::Text(text) = &reply.content[0].raw else {
            panic!();
        };
        assert!(text.text.chars().count() <= HTTP_TEXT_CAP);
        let json: serde_json::Value = serde_json::from_str(&text.text).unwrap();
        assert_eq!(reply.structured_content.as_ref(), Some(&json));
        assert!(json["text"].as_str().unwrap().contains("characters cut.]"));
        let mut reply = CallToolResult::success(vec![
            Content::text("x".repeat(100_000)),
            Content::text("y".repeat(100_000)),
        ]);
        cap_result(&mut reply);
        assert_eq!(reply.content.len(), 1);
    }

    #[test]
    fn hosted_file_inputs_cannot_read_server_files() {
        let files = [PathBuf::from("/run/secrets/master_key")];
        assert!(validate_file_input(&files, true).is_err());
        assert!(validate_file_input(&files, false).is_ok());
        assert!(validate_file_input(&[], true).is_ok());
    }

    #[test]
    fn image_result_writes_explicit_path() {
        let dest = std::env::temp_dir().join("fetchira-test-img.png");
        let _ = std::fs::remove_file(&dest);
        let img = OutImage {
            mime: "image/png".into(),
            b64: base64::engine::general_purpose::STANDARD.encode(b"fakepng"),
        };
        let out = image_result(img, Some(dest.to_string_lossy().into_owned()), None);
        assert_eq!(std::fs::read(&dest).unwrap(), b"fakepng");
        assert_eq!(out.content.len(), 1);
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn image_result_bad_b64_is_error() {
        let img = OutImage {
            mime: "image/png".into(),
            b64: "%%%".into(),
        };
        assert_eq!(image_result(img, None, None).is_error, Some(true));
    }

    #[test]
    fn pending_image_keeps_session() {
        let out = image_pending_result(
            "Image is still generating.".into(),
            Some("chatgpt_web:abc:img|poll||query".into()),
        );
        assert_ne!(out.is_error, Some(true));
        let RawContent::Text(text) = &out.content[0].raw else {
            panic!("expected text");
        };
        assert!(text.text.contains("still generating"));
        assert!(text
            .text
            .contains("⟦session: chatgpt_web:abc:img|poll||query"));
    }

    #[test]
    fn hosted_pdf_is_an_inline_blob_and_keeps_session() {
        let out = image_result_with_write(
            OutImage {
                mime: "application/pdf".into(),
                b64: base64::engine::general_purpose::STANDARD.encode(b"%PDF-test"),
            },
            None,
            Some("steel:test".into()),
            false,
        );
        assert!(matches!(out.content[0].raw, RawContent::Resource(_)));
        let RawContent::Text(text) = &out.content[1].raw else {
            panic!("expected session text");
        };
        assert!(text.text.contains("⟦session: steel:test"));
    }

    #[test]
    fn setup_is_hosted_and_excluded_from_openai_profile() {
        let tools = setup_tools(Fetchira::tool_router().list_all(), ProviderKind::all());
        let setup = tools.iter().find(|tool| tool.name == "setup").unwrap();
        let kinds = setup.input_schema["$defs"]["ProviderKind"]["enum"]
            .as_array()
            .unwrap();
        assert!(ProviderKind::all().iter().all(|provider| kinds
            .contains(&serde_json::json!(provider.as_str()))
            == provider.takes_key()));
        for (http, openai, expected) in [
            (false, false, false),
            (true, false, true),
            (true, true, false),
        ] {
            let tools = client_tools(
                Fetchira::tool_router().list_all(),
                http,
                if openai {
                    Profile::Openai
                } else {
                    Profile::Full
                },
                false,
                false,
            );
            assert_eq!(tools.iter().any(|tool| tool.name == "setup"), expected);
        }
    }

    #[test]
    fn hosted_research_always_advertises_poll_sessions() {
        let tools = || setup_tools(Fetchira::tool_router().list_all(), &[]);
        let local = client_tools(tools(), false, Profile::Full, false, false);
        let hosted = client_tools(tools(), true, Profile::Full, false, false);
        let schema = |tools: Vec<Tool>| {
            tools
                .into_iter()
                .find(|t| t.name == "deep_research")
                .unwrap()
                .input_schema
        };
        assert!(schema(local)["properties"].get("session").is_none());
        assert!(schema(hosted)["properties"].get("session").is_some());
    }

    #[test]
    fn tools_without_web_sessions_skip_web_notes() {
        let tools = setup_tools(Fetchira::tool_router().list_all(), &[]);
        assert!(tools.iter().all(|t| t.name != "create_image"));
        let json = serde_json::to_string(&tools).unwrap();
        for web in ["_web", "web session", "logged-in", "eb-provider", "`file`"] {
            assert!(!json.contains(web), "{web}");
        }
    }

    #[test]
    fn search_description_reads_cleanly_without_web_notes() {
        let tools = setup_tools(Fetchira::tool_router().list_all(), &[]);
        let search = tools.iter().find(|t| t.name == "search").unwrap();
        assert_eq!(
            search.description.as_deref(),
            Some("Web search across quota-aware providers. API providers return ranked title/url/snippet results. Provider extras (scholar, patents, places, extract…): usage(provider=…).")
        );
    }

    #[test]
    fn read_window_joins_text_and_keeps_artifacts() {
        let mut reply = CallToolResult::success(vec![
            Content::text("abc"),
            Content::image("AA==", "image/png"),
            Content::text("def"),
        ]);
        page_reply(&mut reply, Some(2), NonZeroUsize::new(3), false);
        assert_eq!(reply.content.len(), 2);
        assert!(matches!(reply.content[0].raw, RawContent::Image(_)));
        let RawContent::Text(text) = &reply.content[1].raw else {
            panic!();
        };
        assert_eq!(
            text.text,
            "c\nd\n[Truncated: 2 characters cut; continue with offset=5.]"
        );
        for max_chars in [None, NonZeroUsize::new(150_000)] {
            let mut reply = CallToolResult::success(vec![Content::text("é".repeat(150_000))]);
            page_reply(&mut reply, None, max_chars, true);
            cap_result(&mut reply);
            let RawContent::Text(text) = &reply.content[0].raw else {
                panic!();
            };
            assert!(text.text.ends_with("continue with offset=99800.]"));
        }
    }

    #[test]
    fn tools_follow_each_web_session() {
        let tools = setup_tools(Fetchira::tool_router().list_all(), &[ProviderKind::GrokWeb]);
        assert!(tools.iter().any(|t| t.name == "create_image"));
        for t in tools
            .iter()
            .filter(|t| t.input_schema.contains_key("$defs"))
        {
            let kinds = t.input_schema["$defs"]["ProviderKind"]["enum"].to_string();
            assert_eq!(
                kinds.contains("\"grok_web\""),
                t.name != "setup",
                "{}",
                t.name
            );
            assert!(!kinds.contains("chatgpt_web") && !kinds.contains("gemini_web"));
            assert!(kinds.contains("\"tavily\""));
        }
        let all = [
            ProviderKind::GeminiWeb,
            ProviderKind::GrokWeb,
            ProviderKind::ChatgptWeb,
        ];
        assert_eq!(
            setup_tools(Fetchira::tool_router().list_all(), &all)
                .into_iter()
                .filter(|tool| tool.name != "setup")
                .collect::<Vec<_>>(),
            Fetchira::tool_router()
                .list_all()
                .into_iter()
                .filter(|tool| tool.name != "setup")
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn disable_list_is_trimmed() {
        assert_eq!(
            disabled(" create_image, grok_web ,,"),
            ["create_image", "grok_web"]
        );
        assert!(disabled("").is_empty());
    }

    #[test]
    fn disabled_tools_are_hidden_and_refused() {
        let tools = Fetchira::tools(&disabled("create_image,grok_web"));
        assert!(!tools.has_route("create_image") && tools.has_route("search"));
        let listed = setup_tools(tools.list_all(), &[ProviderKind::GrokWeb]);
        assert!(listed.iter().all(|t| t.name != "create_image"));
    }
}

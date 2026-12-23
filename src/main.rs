use std::path::Path;

use rmcp::transport::stdio;
use rmcp::ServiceExt;
use tracing_subscriber::{prelude::*, EnvFilter};

use fetchira::cli;
use fetchira::config;
use fetchira::mcp::Fetchira;
use fetchira::usage::Store;

fn require_no_args(
    args: &mut impl Iterator<Item = String>,
    usage: &'static str,
) -> anyhow::Result<()> {
    if args.next().is_some() {
        anyhow::bail!(usage);
    }
    Ok(())
}

fn news_suppressed(cmd: Option<&str>) -> bool {
    matches!(
        cmd,
        None | Some(
            "server"
                | "serve-http"
                | "install"
                | "setup"
                | "update"
                | "upgrade"
                | "--finish-upgrade"
                | "news"
                | "help"
                | "-h"
                | "--help"
                | "--version"
                | "-V"
                | "version"
                | "ui"
                | "search"
                | "read"
                | "deep_research"
                | "dr"
                | "browser"
                | "create_image"
                | "usage"
        )
    )
}

// The worker is PID 1 in its sandbox, where SIGTERM without a handler is ignored.
#[cfg(unix)]
extern "C" fn terminate(_: libc::c_int) {
    unsafe { libc::_exit(0) };
}

fn main() -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let cmd = std::env::args().nth(1);
    let serve =
        cmd.as_deref() == Some("serve") || (cmd.is_none() && !std::io::stdin().is_terminal());
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    // Relaying to the daemon needs no worker threads.
    #[cfg(unix)]
    if serve && !fetchira::mcp::daemon::disabled() {
        runtime = tokio::runtime::Builder::new_current_thread();
    }
    runtime.enable_all().build()?.block_on(start())
}

async fn start() -> anyhow::Result<()> {
    if config::hosted_worker() {
        #[cfg(unix)]
        unsafe {
            libc::umask(0o077);
            libc::signal(
                libc::SIGTERM,
                terminate as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
        std::panic::set_hook(Box::new(|_| std::eprintln!("hosted worker failed")));
        if run().await.is_err() {
            std::eprintln!("hosted worker failed");
            std::process::exit(1);
        }
        return Ok(());
    }
    run().await
}

async fn run() -> anyhow::Result<()> {
    if config::hosted_worker() {
        let args: Vec<_> = std::env::args().skip(1).collect();
        anyhow::ensure!(
            matches!(args.as_slice(), [cmd] if cmd == "server" || cmd == "serve-http" || cmd == "serve")
                || matches!(args.as_slice(), [cmd, sub] if cmd == "server" && sub == "healthcheck"),
            "hosted worker failed"
        );
    }
    #[cfg(unix)]
    if std::env::args().nth(1).as_deref() == Some("node-backup") {
        return fetchira::node::backup::command(std::env::args().skip(2).collect())
            .await
            .map_err(|_| anyhow::anyhow!("node backup failed"));
    }
    #[cfg(unix)]
    if std::env::args().nth(1).as_deref() == Some("node-tenant") {
        return fetchira::node::runtime::command(std::env::args().skip(2).collect());
    }
    #[cfg(unix)]
    if std::env::args().nth(1).as_deref() == Some("node-supervise") {
        return fetchira::node::supervisor::command(std::env::args().skip(2).collect()).await;
    }
    if std::env::args().nth(1).as_deref() == Some("node-unlock") {
        return fetchira::node::unlock::command(std::env::args().skip(2).collect()).await;
    }
    if std::env::args().nth(1).as_deref() == Some("reviewer") {
        return fetchira::gateway::reviewer::command(std::env::args().skip(2).collect()).await;
    }
    let home = cli::home();
    std::fs::create_dir_all(&home).ok();
    if fetchira::instances::update_mode(&home).is_none() {
        fetchira::news::initialize(&home, std::env::args().nth(1).as_deref());
    }
    // Only the home .env: agents start fetchira inside projects whose .env is not ours.
    // A plugin host hands keys over in the environment, so no file is read under it.
    let env_stamp = config::managed_by()
        .is_none()
        .then(|| config::load_home_env(&home.join(".env")))
        .flatten();

    // Logs → stderr (stdout is the MCP protocol channel on the serve path). RUST_LOG overrides;
    // default `info`. Initialising here — before the command match — means `ui`/`login` finally
    // surface the browser-capture diagnostics that used to be swallowed.
    tracing_subscriber::registry()
        .with(if config::hosted_worker() {
            EnvFilter::new("off")
        } else {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
        })
        .with(tracing_subscriber::filter::filter_fn(
            fetchira::log_event_enabled,
        ))
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();

    use std::io::IsTerminal;
    let raw_args: Vec<_> = std::env::args().skip(1).collect();
    let cmd = raw_args.first().cloned();
    let mut args = raw_args.into_iter().skip(1);
    let help_arg = args
        .clone()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"));
    // Passive "new version available" nudge — stderr + TTY only (self-silences under MCP
    // stdio). Skip the serve path (explicit `serve`, or bare with piped stdin) and `update`.
    let serving = matches!(cmd.as_deref(), Some("serve" | "mcp-daemon"))
        || (cmd.is_none() && !std::io::stdin().is_terminal());
    // One-shot CLI mutations participate for their whole lifetime; servers use startup and
    // per-request guards so idle processes never block the update drain.
    let _command_admission = if !serving
        && cmd.is_some()
        && !matches!(
            cmd.as_deref(),
            Some(
                "update"
                    | "upgrade"
                    | "--finish-upgrade"
                    | "--version"
                    | "-V"
                    | "ui"
                    | "server"
                    | "serve-http"
            )
        ) {
        Some(fetchira::instances::admit_request(&home)?)
    } else {
        None
    };
    let startup_admission = if serving {
        Some(fetchira::instances::admit_request(&home)?)
    } else {
        None
    };
    if !config::hosted_worker()
        && !serving
        && !matches!(
            cmd.as_deref(),
            Some("update" | "upgrade" | "--finish-upgrade")
        )
    {
        fetchira::update::nudge_if_stale(&home).await;
    }
    if !config::hosted_worker()
        && !matches!(
            cmd.as_deref(),
            Some(
                "install"
                    | "setup"
                    | "server"
                    | "serve-http"
                    | "mcp-daemon"
                    | "update"
                    | "upgrade"
                    | "--finish-upgrade"
                    | "--version"
                    | "-V"
            )
        )
    {
        fetchira::update::finish_upgrade_on_start(&home);
    }
    if !config::hosted_worker() && !serving && !news_suppressed(cmd.as_deref()) && !help_arg {
        fetchira::news::show_terminal_once(&home);
    }
    // A parse error quotes the config line, which can hold a key.
    if !help_arg
        && !matches!(
            cmd.as_deref(),
            Some(
                "update"
                    | "upgrade"
                    | "--finish-upgrade"
                    | "help"
                    | "-h"
                    | "--help"
                    | "--version"
                    | "-V"
                    | "version"
            )
        )
        && cli::keep_proxy_logins(&home).await.is_err()
    {
        tracing::warn!("proxies saved by an older version were left as they are");
    }
    match cmd.as_deref() {
        Some("setup") => {
            require_no_args(&mut args, "usage: fetchira setup")?;
            return cli::setup(&home).await;
        }
        Some("providers") => {
            require_no_args(&mut args, "usage: fetchira providers")?;
            cli::providers();
            return Ok(());
        }
        Some(command @ ("list" | "accounts")) => {
            require_no_args(&mut args, if command == "list" {
                "usage: fetchira list"
            } else {
                "usage: fetchira accounts"
            })?;
            return cli::list(&home).await;
        }
        Some(command @ ("search" | "read" | "deep_research" | "dr" | "browser" | "create_image" | "usage")) => {
            return fetchira::invoke::run(&home, command, args).await;
        }
        Some("install") => {
            let usage = "usage: fetchira install [--refresh | (--mcp | --cli | --both) [--agents detected|all|NAME,...] [--remove-mcp]]";
            let mut skill = None;
            let mut agents = None;
            let mut remove_mcp = false;
            let mut refresh = false;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--mcp" | "--cli" | "--both" if skill.is_none() => {
                        skill = Some(match flag.as_str() {
                            "--mcp" => cli::Integration::Mcp,
                            "--cli" => cli::Integration::Cli,
                            _ => cli::Integration::Both,
                        });
                    }
                    "--agents" if agents.is_none() => {
                        agents = Some(args.next().ok_or_else(|| anyhow::anyhow!(usage))?);
                    }
                    "--remove-mcp" if !remove_mcp => remove_mcp = true,
                    "--refresh" if !refresh => refresh = true,
                    _ => anyhow::bail!(usage),
                }
            }
            if refresh {
                if skill.is_some() || agents.is_some() || remove_mcp {
                    anyhow::bail!(usage);
                }
                return fetchira::update::refresh_skills(&home);
            }
            if let Some(skill) = skill {
                if remove_mcp && !matches!(skill, cli::Integration::Cli) {
                    anyhow::bail!("--remove-mcp requires --cli");
                }
                return cli::install_tools_with_options(
                    &home,
                    skill,
                    agents.as_deref().unwrap_or("detected"),
                    remove_mcp,
                );
            }
            if agents.is_some() || remove_mcp {
                anyhow::bail!(usage);
            }
            return cli::install_tools(&home);
        }
        Some("add") => return cli::add(&home, args).await,
        Some(command @ ("remove" | "rm")) => {
            let label = args.next();
            require_no_args(
                &mut args,
                if command == "rm" {
                    "usage: fetchira rm <label>"
                } else {
                    "usage: fetchira remove <label>"
                },
            )?;
            return cli::remove(&home, label).await;
        }
        Some("login") => {
            let account = args.next();
            require_no_args(&mut args, "usage: fetchira login <provider|label>")?;
            return cli::login(&home, account).await;
        }
        Some("session") => return cli::session(&home, args).await,
        Some("proxy") => return cli::proxy(&home, args).await,
        Some("priority") => return cli::priority(&home, args),
        Some("routing") => return cli::routing(&home, args),
        Some("news") => {
            let sub = args.next();
            require_no_args(&mut args, "usage: fetchira news [dismiss]")?;
            match sub.as_deref() {
                None => {
                    if fetchira::news::pending(&home) {
                        println!("{}", fetchira::news::text(&home));
                    } else {
                        println!("No news.");
                    }
                }
                Some("dismiss") if fetchira::news::pending(&home) => {
                    fetchira::news::dismiss(&home)?;
                    println!("Smart routing notice dismissed.");
                }
                Some("dismiss") => println!("No news."),
                Some(_) => anyhow::bail!("usage: fetchira news [dismiss]"),
            }
            return Ok(());
        }
        Some("ui") => {
            require_no_args(&mut args, "usage: fetchira ui")?;
            return fetchira::ui::run(&home).await;
        }
        Some("server") => {
            let sub = args.next();
            if sub.as_deref() == Some("password") && args.next().as_deref() == Some("hash") {
                if args.next().is_some() {
                    anyhow::bail!("usage: fetchira server password hash (password on stdin)");
                }
                use std::io::{IsTerminal, Read};
                let mut password = String::new();
                if std::io::stdin().is_terminal() {
                    anyhow::bail!("pipe the admin password on stdin; interactive echo is unsafe");
                }
                std::io::stdin().read_to_string(&mut password)?;
                let password = password.trim_end_matches(['\r', '\n']);
                if password.len() < 12 {
                    anyhow::bail!("admin password must be at least 12 characters");
                }
                println!("{}", fetchira::auth::hash_password(password)?);
                return Ok(());
            }
            if sub.as_deref() == Some("healthcheck") {
                if args.next().is_some() {
                    anyhow::bail!("usage: fetchira server healthcheck");
                }
                let bind = std::env::var("FETCHIRA_HEALTH_URL")
                    .unwrap_or_else(|_| "http://127.0.0.1:7879/readyz".into());
                let mut client = reqwest::Client::builder();
                #[cfg(unix)]
                if fetchira::config::hosted_worker() {
                    client = client.unix_socket(std::path::PathBuf::from(std::env::var("FETCHIRA_WORKER_SOCKET")?));
                }
                let response = client.build()?.get(bind).send().await?;
                if !response.status().is_success() {
                    anyhow::bail!("hosted server is not ready: HTTP {}", response.status());
                }
                return Ok(());
            }
            if sub.as_deref() == Some("key") && args.next().as_deref() == Some("create") {
                let id = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing key id"))?;
                let mut name = None;
                let mut accounts_manage = false;
                for arg in args {
                    match arg.as_str() {
                        "--accounts-manage" => accounts_manage = true,
                        _ if !arg.starts_with('-') && name.is_none() => name = Some(arg),
                        _ => anyhow::bail!(
                            "usage: fetchira server key create ID [NAME] [--accounts-manage]"
                        ),
                    }
                }
                if id.starts_with('-') {
                    anyhow::bail!("missing key id before options");
                }
                let name = name.unwrap_or_else(|| id.clone());
                return fetchira::hosted::create_key(&home, id, name, accounts_manage).await;
            }
            if sub.is_some() {
                anyhow::bail!("usage: fetchira server [healthcheck|password hash|key create ID [NAME] [--accounts-manage]]");
            }
            let bind = std::env::var("FETCHIRA_BIND").unwrap_or_else(|_| "127.0.0.1:7879".into());
            return fetchira::hosted::run(&home, &bind).await;
        }
        Some("serve-http") => {
            if args.next().is_some() {
                anyhow::bail!("usage: fetchira serve-http");
            }
            let bind = std::env::var("FETCHIRA_BIND").unwrap_or_else(|_| "127.0.0.1:7879".into());
            return fetchira::hosted::run(&home, &bind).await;
        }
        Some("update" | "upgrade") => return fetchira::update::run(&home, args).await,
        Some("--finish-upgrade") => {
            require_no_args(&mut args, "unexpected upgrade arguments")?;
            let _admission = if fetchira::instances::migration_child(&home) { None } else { Some(fetchira::instances::admit_request(&home)?) };
            let cfg = cli::load_or_builtin(&home)?;
            if cfg.remote.endpoint.is_none() {
                let db_path = config::resolve_db(&home, &cfg.db_path);
                let store = Store::open(&db_path).await?;
                drop(store);
                let opts = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db_path)
                    .read_only(true);
                use sqlx::Connection;
                let mut conn = sqlx::SqliteConnection::connect_with(&opts).await?;
                let version: i64 = sqlx::query_scalar("PRAGMA user_version")
                    .fetch_one(&mut conn)
                    .await?;
                anyhow::ensure!(version == fetchira::usage::SCHEMA, "database migration incomplete: schema v{version}, expected v{}", fetchira::usage::SCHEMA);
                let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
                    .fetch_one(&mut conn)
                    .await?;
                anyhow::ensure!(integrity == "ok", "database integrity check failed: {integrity}");
                sqlx::Connection::close(conn).await?;
            }
            return fetchira::update::finish_upgrade(&home);
        }
        Some("remote") => match args.next().as_deref() {
            Some("set") => {
                let endpoint = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing endpoint"))?;
                let mut api_key = None;
                while let Some(flag) = args.next() {
                    match flag.as_str() {
                        "--key" => {
                            api_key = Some(cli::flag_value(&mut args, &flag)?);
                        }
                        _ => anyhow::bail!("usage: fetchira remote set URL [--key API_KEY]"),
                    }
                }
                return fetchira::remote::set(&home, endpoint, api_key);
            }
            Some("check") => {
                if args.next().is_some() {
                    anyhow::bail!("usage: fetchira remote check");
                }
                return fetchira::remote::check(&home).await;
            }
            Some("login") => {
                let challenge = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing login challenge"))?;
                let mut file = None;
                let mut browser = None;
                while let Some(flag) = args.next() {
                    match flag.as_str() {
                        "--file" | "-f" | "--browser" => {
                            let value = cli::flag_value(&mut args, &flag)?;
                            if flag == "--browser" {
                                browser = Some(value);
                            } else {
                                file = Some(value);
                            }
                        }
                        _ => anyhow::bail!(
                            "usage: fetchira remote login CHALLENGE [--browser chrome|firefox] [--file session.json]"
                        ),
                    }
                }
                if browser
                    .as_deref()
                    .is_some_and(|b| !matches!(b, "chrome" | "chromium" | "firefox" | "ff"))
                {
                    anyhow::bail!("--browser must be chrome or firefox");
                }
                return fetchira::remote::login(
                    &home,
                    &challenge,
                    file.as_deref(),
                    browser.as_deref(),
                )
                .await;
            }
            Some("disconnect") => {
                if args.next().is_some() {
                    anyhow::bail!("usage: fetchira remote disconnect");
                }
                return fetchira::remote::disconnect(&home);
            }
            _ => anyhow::bail!(
                "usage: fetchira remote <set URL [--key API_KEY]|check|login CHALLENGE [--file session.json]|disconnect>"
            ),
        },
        Some("--version") | Some("-V") | Some("version") => {
            require_no_args(&mut args, "usage: fetchira --version")?;
            println!("fetchira {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("help") | Some("-h") | Some("--help") => {
            require_no_args(&mut args, "usage: fetchira help")?;
            cli::help();
            return Ok(());
        }
        Some("serve") => require_no_args(&mut args, "usage: fetchira serve")?,
        #[cfg(unix)]
        Some("mcp-daemon") => {
            let sock = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: fetchira mcp-daemon <socket>"))?;
            require_no_args(&mut args, "usage: fetchira mcp-daemon <socket>")?;
            return fetchira::mcp::daemon::run(&home, Path::new(&sock), env_stamp, startup_admission)
                .await;
        }
        // Bare `fetchira` from an interactive terminal opens the dashboard; piped
        // (an MCP client) it serves stdio. `FETCHIRA_NO_UI=1` forces serve either way.
        None => {
            if std::io::stdin().is_terminal() && std::env::var("FETCHIRA_NO_UI").is_err() {
                return fetchira::ui::run(&home).await;
            }
        }
        Some(other) => anyhow::bail!("unknown command '{other}' (try `fetchira help`)"),
    }

    // Default: serve the MCP server over stdio. Logs go to stderr (stdout is the MCP channel).
    let cfg_stamp = config::file_stamp(&home.join("fetchira.toml"));
    let cfg = cli::load_or_builtin(&home)?;
    if cfg.remote.endpoint.is_some() {
        // The hosted server builds its own tool list, so the switch cannot hold through the bridge.
        anyhow::ensure!(
            fetchira::mcp::DISABLED.is_empty(),
            "FETCHIRA_DISABLE does not apply to a [remote] endpoint"
        );
        let _run = fetchira::instances::register(&home, "mcp");
        drop(startup_admission);
        tracing::info!("{}", fetchira::remote::verify(&cfg).await?);
        fetchira::remote::serve_stdio(&cfg).await?;
        return Ok(());
    }
    #[cfg(unix)]
    if !config::hosted_worker() && !fetchira::mcp::daemon::disabled() {
        if let Some(sock) = fetchira::mcp::daemon::socket_path(&home, &cfg) {
            match fetchira::mcp::daemon::connect_or_spawn(&home, &sock).await {
                Ok(stream) => {
                    let run = fetchira::instances::register(&home, "mcp");
                    drop(startup_admission);
                    tracing::info!(
                        "connected to fetchira daemon (home: {}, socket: {})",
                        home.display(),
                        sock.display()
                    );
                    fetchira::mcp::daemon::proxy_stdio(&home, &sock, stream, run).await;
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!("shared daemon unavailable; serving in-process: {e:#}");
                }
            }
        }
    }
    let (router, _reload) = fetchira::mcp::start_router(&home, cfg, cfg_stamp, env_stamp).await?;
    let server = Fetchira::new_shared(router);
    let _warm = fetchira::providers::enable_warm_browser();
    // Registry entry for the schema-aware updater ("which tools still run an old fetchira").
    let run = fetchira::instances::register(&home, "mcp");
    drop(startup_admission);

    tracing::info!(
        "fetchira ready; serving MCP over stdio (home: {})",
        home.display()
    );
    let (input, output) = stdio();
    let served = async {
        let input = fetchira::mcp::stdio(input, output).await?;
        server.serve(input).await?.waiting().await?;
        anyhow::Ok(())
    };
    #[cfg(unix)]
    let stop = fetchira::mcp::daemon::stop_signal()?;
    #[cfg(not(unix))]
    let stop = std::future::pending();
    let stopped = tokio::select! {
        res = served => {
            res?;
            false
        }
        () = stop => true,
    };
    fetchira::providers::close_warm_browser().await;
    drop(run);
    if stopped {
        // The pending stdin read would stall the runtime's shutdown.
        std::process::exit(0);
    }
    Ok(())
}

//! Shared local MCP daemon over a Unix domain socket, plus the thin stdio proxy client.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rmcp::ServiceExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Stdin, Stdout};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::Notify;

use crate::config::Config;
use crate::instances::RunGuard;
use crate::mcp::{Fetchira, FileStamp};
use crate::providers::ProviderKind;

// macOS sun_path is 104 bytes including NUL; leave slack before bind fails with ENAMETOOLONG.
const MAX_SOCKET_PATH_LEN: usize = 100;
const DEFAULT_IDLE: Duration = Duration::from_secs(300);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HELLO_BYTES: usize = 16 * 1024;
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

#[derive(Debug, Serialize, Deserialize)]
struct Hello {
    version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<PathBuf>,
}

pub fn disabled() -> bool {
    std::env::var("FETCHIRA_NO_DAEMON").is_ok_and(|v| !v.is_empty() && v != "0") || sandboxed()
}

/// A daemon passes the sandbox of its first client, or the lack of one, on to every later client.
#[cfg(target_os = "macos")]
fn sandboxed() -> bool {
    extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            operation: *const libc::c_char,
            filter: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) != 0 }
}

#[cfg(not(target_os = "macos"))]
fn sandboxed() -> bool {
    false
}

pub fn socket_path(home: &Path, cfg: &Config) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let abs_home = crate::cli::absolute_path(home);
    let loaded = crate::config::loaded_home_env_keys();
    // API keys from `.env` live-reload in the daemon; FETCHIRA_ and proxy settings are read once.
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| {
            k.starts_with("FETCHIRA_")
                || PROXY_ENV_VARS.contains(&k.as_str())
                || !loaded.contains(k)
        })
        .collect();
    socket_path_with(&abs_home, env!("CARGO_PKG_VERSION"), &exe, cfg, &env)
}

fn socket_path_with(
    home: &Path,
    version: &str,
    exe: &Path,
    cfg: &Config,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let key = daemon_key(version, exe, cfg, env);
    let path = home.join("run").join(format!("mcp-{key}.sock"));
    (path.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH_LEN).then_some(path)
}

fn daemon_key(version: &str, exe: &Path, cfg: &Config, env: &BTreeMap<String, String>) -> String {
    let mut tracked = BTreeSet::new();
    for var in PROXY_ENV_VARS {
        tracked.insert((*var).to_string());
    }
    for &kind in ProviderKind::all() {
        if kind.needs_key() {
            tracked.insert(format!("{}_API_KEY", kind.as_str().to_uppercase()));
        }
    }
    for acc in &cfg.accounts {
        if let Some(var) = acc.api_key.as_deref().and_then(|s| s.strip_prefix("env:")) {
            tracked.insert(var.to_string());
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(version.as_bytes());
    hasher.update([0]);
    hasher.update(exe.as_os_str().as_bytes());
    hasher.update([0]);
    hasher.update(format!("{:?}", crate::config::file_stamp(exe)));
    hasher.update([0]);
    hasher.update(cfg.db_path.as_bytes());
    hasher.update([0]);
    for (k, v) in env {
        let relevant = (k.starts_with("FETCHIRA_")
            && !matches!(
                k.as_str(),
                "FETCHIRA_HOME" | "FETCHIRA_NO_UI" | "FETCHIRA_NO_DAEMON"
            ))
            || tracked.contains(k);
        if relevant {
            hasher.update(k.as_bytes());
            hasher.update([0]);
            hasher.update(v.as_bytes());
            hasher.update([0]);
        }
    }
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn lock_path(sock: &Path) -> PathBuf {
    let mut path = sock.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

fn try_socket_lock(sock: &Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(sock))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

async fn connect_and_hello(sock: &Path, cwd: Option<PathBuf>) -> anyhow::Result<UnixStream> {
    tokio::time::timeout(HELLO_TIMEOUT, async move {
        let mut stream = UnixStream::connect(sock).await?;
        let mut line = serde_json::to_vec(&Hello {
            version: env!("CARGO_PKG_VERSION").to_string(),
            cwd,
        })?;
        line.push(b'\n');
        stream.write_all(&line).await?;
        stream.flush().await?;

        // Read byte-by-byte so no MCP bytes are buffered out of the raw stream.
        let mut reply = Vec::with_capacity(8);
        let mut byte = [0u8; 1];
        loop {
            let n = stream.read(&mut byte).await?;
            if n == 0 {
                anyhow::bail!("daemon closed connection during hello");
            }
            reply.push(byte[0]);
            if byte[0] == b'\n' || reply.len() >= 64 {
                break;
            }
        }
        anyhow::ensure!(reply == b"ok\n", "unexpected daemon hello reply");
        Ok(stream)
    })
    .await
    .context("daemon hello timed out")?
}

fn open_daemon_log(home: &Path) -> std::io::Result<std::fs::File> {
    let dir = home.join("run");
    create_private_dir(&dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("daemon.log"))?;
    if log.metadata()?.len() > MAX_LOG_BYTES {
        log.set_len(0)?;
    }
    Ok(log)
}

/// The returned child only forks the daemon off and exits. The daemon holds the other end of its
/// stdout until it listens.
fn spawn_daemon(home: &Path, sock: &Path) -> anyhow::Result<Child> {
    let exe = std::env::current_exe().context("resolving current executable")?;
    let abs_home = crate::cli::absolute_path(home);
    let log = open_daemon_log(&abs_home).context("opening daemon log")?;
    // Locks and pipes this process inherited must not stay open for the daemon's lifetime.
    for entry in std::fs::read_dir("/dev/fd").into_iter().flatten().flatten() {
        let fd = entry.file_name().to_str().and_then(|fd| fd.parse().ok());
        if let Some(fd) = fd.filter(|fd| *fd > 2) {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    }
    let mut cmd = Command::new(crate::cli::absolute_path(&exe));
    cmd.arg("mcp-daemon")
        .arg(sock)
        .current_dir("/")
        .env("FETCHIRA_HOME", &abs_home)
        // One client's private temp dir may vanish while the others still need the daemon.
        .env_remove("TMPDIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log));
    if std::env::var_os("RUST_LOG").is_none() {
        // rmcp logs several lines per session at info.
        cmd.env("RUST_LOG", "info,rmcp=warn");
    }
    // Strip vars loaded from <home>/.env so the daemon loads and live-reloads .env itself.
    for key in crate::config::loaded_home_env_keys() {
        cmd.env_remove(key);
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Orphaned right away, so a host that kills this client's children spares the daemon.
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    cmd.spawn().context("spawning fetchira mcp-daemon")
}

/// Connect to the shared daemon, spawning it on demand. On an error the caller serves in-process.
pub async fn connect_or_spawn(home: &Path, sock: &Path) -> anyhow::Result<UnixStream> {
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        let cwd = std::env::current_dir().ok();
        let mut lock = None;
        loop {
            match connect_and_hello(sock, cwd.clone()).await {
                Ok(stream) => return Ok(stream),
                // Something holds the socket without answering; a second daemon could not take it.
                Err(e) if e.is::<tokio::time::error::Elapsed>() => return Err(e),
                Err(_) if lock.is_some() => break,
                Err(_) => {}
            }
            if let Some(dir) = sock.parent() {
                create_private_dir(dir)?;
            }
            lock = try_socket_lock(sock).context("locking daemon socket")?;
            if lock.is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        let mut child = spawn_daemon(home, sock)?;
        let ready = child.stdout.take();
        child.wait().await?;
        // EOF: the daemon listens or died. One that outlasts the timeout is left for later clients.
        if let Some(mut ready) = ready {
            ready.read_to_end(&mut Vec::new()).await?;
        }
        connect_and_hello(sock, cwd)
            .await
            .context("daemon did not start; see run/daemon.log")
    })
    .await
    .context("shared daemon not ready in time")?
}

#[derive(Deserialize)]
struct Envelope {
    id: Option<Value>,
    method: Option<String>,
    params: Option<CancelParams>,
}

#[derive(Deserialize)]
struct CancelParams {
    #[serde(rename = "requestId")]
    request_id: Option<Value>,
}

/// What the host still expects from a daemon that may die, and how to introduce it to the next one.
#[derive(Default)]
struct Session {
    pending: Vec<Value>,
    handshake: Vec<Vec<u8>>,
}

impl Session {
    fn sent(&mut self, line: &[u8]) {
        let Ok(msg) = serde_json::from_slice::<Envelope>(line) else {
            return;
        };
        match (msg.method.as_deref(), msg.id) {
            (Some(method), Some(id)) => {
                if method == "initialize" {
                    self.handshake = vec![line.to_vec()];
                }
                self.pending.push(id);
            }
            (Some("notifications/initialized"), None) => {
                self.handshake.truncate(1);
                self.handshake.push(line.to_vec());
            }
            (Some("notifications/cancelled"), None) => {
                let id = msg.params.and_then(|p| p.request_id);
                self.pending.retain(|p| Some(p) != id.as_ref());
            }
            _ => {}
        }
    }

    fn received(&mut self, line: &[u8]) {
        if let Ok(Envelope {
            id: Some(id),
            method: None,
            ..
        }) = serde_json::from_slice(line)
        {
            self.pending.retain(|p| *p != id);
        }
    }

    async fn fail_pending(&mut self, stdout: &mut Stdout) -> std::io::Result<()> {
        for id in self.pending.drain(..) {
            let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32603,
                "message": "The shared Fetchira server stopped before it answered. Retry the request.",
                "data": {"reason": "fetchira_daemon_stopped", "retryable": true},
            }});
            stdout.write_all(format!("{reply}\n").as_bytes()).await?;
        }
        stdout.flush().await
    }
}

/// Fill `line` with one message; false at EOF. A dropped call keeps what it has read in `line`.
async fn read_message(stdin: &mut BufReader<Stdin>, line: &mut Vec<u8>) -> std::io::Result<bool> {
    while !line.ends_with(b"\n") {
        if stdin.read_until(b'\n', line).await? == 0 {
            if line.is_empty() {
                return Ok(false);
            }
            line.push(b'\n');
        }
    }
    Ok(true)
}

async fn reconnect(home: &Path, sock: &Path, handshake: &[Vec<u8>]) -> anyhow::Result<UnixStream> {
    let mut stream = connect_or_spawn(home, sock).await?;
    if let [initialize, initialized] = handshake {
        tokio::time::timeout(HELLO_TIMEOUT, async {
            stream.write_all(initialize).await?;
            let mut reply = Vec::new();
            BufReader::new(&mut stream)
                .read_until(b'\n', &mut reply)
                .await?;
            anyhow::ensure!(!reply.is_empty(), "daemon closed during the handshake");
            Ok(stream.write_all(initialized).await?)
        })
        .await
        .context("daemon handshake timed out")??;
    }
    Ok(stream)
}

async fn relay(home: &Path, sock: &Path, mut stream: UnixStream) -> anyhow::Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut line = Vec::new();
    let mut session = RefCell::new(Session::default());
    loop {
        let eof = {
            let (sock_r, mut sock_w) = stream.split();
            let c2s = async {
                while read_message(&mut stdin, &mut line).await? {
                    let msg = std::mem::take(&mut line);
                    session.borrow_mut().sent(&msg);
                    sock_w.write_all(&msg).await?;
                }
                let _ = sock_w.shutdown().await;
                std::io::Result::Ok(())
            };
            let s2c = async {
                let mut sock_r = BufReader::new(sock_r);
                let mut msg = Vec::new();
                // A reply cut short by a dying daemon must not reach the host.
                while sock_r.read_until(b'\n', &mut msg).await.is_ok() && msg.ends_with(b"\n") {
                    session.borrow_mut().received(&msg);
                    stdout.write_all(&msg).await?;
                    stdout.flush().await?;
                    msg = Vec::new();
                }
                std::io::Result::Ok(())
            };
            tokio::pin!(s2c);
            tokio::select! {
                res = c2s => {
                    // Outlasts the longest tool call; a stuck session must not pin the client.
                    let _ = tokio::time::timeout(Duration::from_secs(300), &mut s2c).await;
                    res.is_ok()
                }
                res = &mut s2c => {
                    res?;
                    false
                }
            }
        };
        let session = session.get_mut();
        let lost = session.pending.len();
        session.fail_pending(&mut stdout).await?;
        if eof {
            anyhow::ensure!(lost == 0, "daemon stopped with {lost} requests unanswered");
            return Ok(());
        }
        // Only new work brings a daemon back; an update may just have stopped it.
        if !read_message(&mut stdin, &mut line).await? {
            return Ok(());
        }
        match reconnect(home, sock, &session.handshake).await {
            Ok(next) => stream = next,
            Err(e) => {
                session.sent(&line);
                session.fail_pending(&mut stdout).await?;
                return Err(e.context("shared daemon stopped"));
            }
        }
    }
}

/// Relay the host's stdio to the daemon, moving on to a fresh daemon when this one dies.
pub async fn proxy_stdio(home: &Path, sock: &Path, stream: UnixStream, run_guard: RunGuard) {
    let res = relay(home, sock, stream).await;
    drop(run_guard);
    if let Err(e) = res {
        tracing::error!("{e:#}");
        // tokio::io::stdin blocks in the runtime pool and would stall Runtime::drop on exit.
        std::process::exit(1);
    }
}

/// Resolves on SIGTERM or SIGINT, which no longer kill the process once this is called.
pub fn stop_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    })
}

fn idle_timeout() -> Duration {
    std::env::var("FETCHIRA_DAEMON_IDLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_IDLE)
}

fn bind_0600(sock: &Path) -> std::io::Result<UnixListener> {
    // Parent dir is 0700, so setting 0600 immediately after bind leaves no cross-user window.
    let listener = UnixListener::bind(sock)?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn inode(path: &Path) -> std::io::Result<u64> {
    Ok(std::fs::symlink_metadata(path)?.ino())
}

fn unlink_if_same_inode(path: &Path, expected_ino: u64) {
    if inode(path).is_ok_and(|ino| ino == expected_ino) {
        let _ = std::fs::remove_file(path);
    }
}

fn bind_socket(sock: &Path) -> std::io::Result<Option<(UnixListener, u64)>> {
    if let Some(parent) = sock.parent() {
        create_private_dir(parent)?;
    }
    match bind_0600(sock) {
        Ok(listener) => Ok(Some((listener, inode(sock)?))),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if std::os::unix::net::UnixStream::connect(sock).is_ok() {
                return Ok(None);
            }
            let _ = std::fs::remove_file(sock);
            let listener = bind_0600(sock)?;
            Ok(Some((listener, inode(sock)?)))
        }
        Err(e) => Err(e),
    }
}

struct SessionGuard {
    active: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.notify.notify_one();
        }
    }
}

fn spawn_session(
    stream: UnixStream,
    router: &Arc<tokio::sync::RwLock<Arc<crate::router::Router>>>,
    active: &Arc<AtomicUsize>,
    notify: &Arc<Notify>,
) {
    active.fetch_add(1, Ordering::AcqRel);
    let guard = SessionGuard {
        active: active.clone(),
        notify: notify.clone(),
    };
    let router = router.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = Vec::new();
        let read_res =
            tokio::time::timeout(HELLO_TIMEOUT, reader.read_until(b'\n', &mut line)).await;
        let Ok(Ok(n)) = read_res else {
            return;
        };
        if n == 0 || line.len() > MAX_HELLO_BYTES {
            return;
        }
        let Ok(hello) = serde_json::from_slice::<Hello>(&line) else {
            return;
        };
        if hello.version != env!("CARGO_PKG_VERSION") {
            return;
        }
        if write_half.write_all(b"ok\n").await.is_err() || write_half.flush().await.is_err() {
            return;
        }
        let server = Fetchira::new_shared_in(router, hello.cwd);
        let Ok(transport) = crate::mcp::stdio(reader, write_half).await else {
            return;
        };
        if let Ok(running) = server.serve(transport).await {
            let _ = running.waiting().await;
        }
    });
}

pub async fn run(
    home: &Path,
    sock: &Path,
    env_stamp: FileStamp,
    startup_admission: Option<std::fs::File>,
) -> anyhow::Result<()> {
    let cfg_stamp = crate::config::file_stamp(&home.join("fetchira.toml"));
    let cfg = crate::cli::load_or_builtin(home)?;
    anyhow::ensure!(
        cfg.remote.endpoint.is_none(),
        "daemon does not serve [remote] endpoints"
    );
    let (router, reload_task) = crate::mcp::start_router(home, cfg, cfg_stamp, env_stamp).await?;
    // Listening only once the router is built makes a live socket mean a ready daemon.
    let Some((listener, ino)) = bind_socket(sock).context("binding daemon socket")? else {
        reload_task.abort();
        return Ok(());
    };
    let _warm = crate::providers::enable_warm_browser();
    let _run = crate::instances::register(home, "daemon");
    drop(startup_admission);
    let dir = home.to_path_buf();
    tokio::task::spawn_blocking(move || crate::instances::remove_dead(&dir));
    // Tells the client that spawned this daemon to connect.
    let null = std::fs::File::options().write(true).open("/dev/null")?;
    unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };

    let idle = idle_timeout();
    tracing::info!(
        "fetchira daemon ready (home: {}, socket: {}, idle: {:?})",
        home.display(),
        sock.display(),
        idle
    );

    let active = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(Notify::new());
    let stop = stop_signal()?;
    tokio::pin!(stop);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    // Truncates the log in place past its cap; this process appends to it.
                    let _ = open_daemon_log(home);
                    spawn_session(stream, &router, &active, &notify)
                }
                Err(e) => {
                    tracing::warn!("daemon accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = notify.notified() => {}
            _ = tokio::time::sleep(idle), if active.load(Ordering::Acquire) == 0 => break,
            _ = &mut stop => break,
        }
    }

    // Refuse new clients first. Whoever holds the lock starts a successor, which replaces the socket.
    drop(listener);
    if let Ok(Some(_lock)) = try_socket_lock(sock) {
        unlink_if_same_inode(sock, ino);
        let _ = std::fs::remove_file(lock_path(sock));
    }
    reload_task.abort();
    crate::providers::close_warm_browser().await;
    tracing::info!("fetchira daemon exiting");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Account;

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn key_tracks_version_exe_and_serving_env_only() {
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            provider: ProviderKind::Exa,
            label: "exa-1".into(),
            api_key: Some("env:CUSTOM_EXA_TOKEN".into()),
            proxy: None,
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: None,
        });
        let exe = Path::new("/usr/local/bin/fetchira");
        let base_env = env_map(&[("USER", "alice"), ("PATH", "/usr/bin")]);
        let base = daemon_key("0.1.27", exe, &cfg, &base_env);
        assert_eq!(base.len(), 16);

        let same_env = env_map(&[
            ("USER", "bob"),
            ("PATH", "/opt/bin"),
            ("FETCHIRA_HOME", "/tmp/other"),
            ("FETCHIRA_NO_UI", "1"),
            ("RUST_LOG", "debug"),
        ]);
        assert_eq!(base, daemon_key("0.1.27", exe, &cfg, &same_env));

        assert_ne!(base, daemon_key("0.1.28", exe, &cfg, &base_env));
        assert_ne!(
            base,
            daemon_key("0.1.27", Path::new("/opt/bin/fetchira"), &cfg, &base_env)
        );

        for (k, v) in [
            ("FETCHIRA_DISABLE", "grok_web"),
            ("FETCHIRA_MANAGED_BY", "hermes"),
            ("FETCHIRA_BROWSER", "/bin/chrome"),
            ("CUSTOM_EXA_TOKEN", "secret"),
            ("TAVILY_API_KEY", "tvly-key"),
            ("HTTPS_PROXY", "http://127.0.0.1:8080"),
            ("no_proxy", "localhost"),
        ] {
            let mut changed = base_env.clone();
            changed.insert(k.to_string(), v.to_string());
            assert_ne!(
                base,
                daemon_key("0.1.27", exe, &cfg, &changed),
                "{k} must affect daemon key"
            );
        }

        cfg.db_path = "other.db".into();
        assert_ne!(base, daemon_key("0.1.27", exe, &cfg, &base_env));
        cfg.db_path = Config::default().db_path;
        assert_eq!(base, daemon_key("0.1.27", exe, &cfg, &base_env));

        let exe = PathBuf::from(format!("/tmp/ft-x-{}", rand::random::<u32>()));
        std::fs::write(&exe, "old").unwrap();
        let old = daemon_key("0.1.27", &exe, &cfg, &base_env);
        std::fs::write(&exe, "newer").unwrap();
        assert_ne!(old, daemon_key("0.1.27", &exe, &cfg, &base_env));
        std::fs::remove_file(&exe).unwrap();
    }

    #[test]
    fn socket_path_falls_back_when_overlong() {
        let cfg = Config::default();
        let exe = Path::new("/usr/local/bin/fetchira");
        let env = BTreeMap::new();
        let short = socket_path_with(Path::new("/tmp/f"), "0.1.27", exe, &cfg, &env);
        assert!(short.is_some());
        let long_home = PathBuf::from(format!("/tmp/{}", "a".repeat(90)));
        assert!(socket_path_with(&long_home, "0.1.27", exe, &cfg, &env).is_none());
    }

    #[tokio::test]
    async fn bind_socket_sets_0600_and_handles_live_and_stale() {
        let dir = PathBuf::from(format!("/tmp/ft-d-{}", rand::random::<u32>()));
        let run = dir.join("run");
        let sock = run.join("mcp-test.sock");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (listener, ino) = bind_socket(&sock).unwrap().unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&sock)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(run.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(bind_socket(&sock).unwrap().is_none());
        drop(listener);
        let (listener2, ino2) = loop {
            match bind_socket(&sock).unwrap() {
                Some(bound) => break bound,
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        assert_ne!(ino, 0);
        assert_ne!(ino2, 0);
        drop(listener2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hello_rejects_closing_or_mismatched_peer() {
        let dir = PathBuf::from(format!("/tmp/ft-h-{}", rand::random::<u32>()));
        let sock = dir.join("run").join("mcp-hello.sock");
        let (listener, _) = bind_socket(&sock).unwrap().unwrap();

        let peer = tokio::spawn(async move {
            let (s1, _) = listener.accept().await.unwrap();
            drop(s1);
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(&mut s2);
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            let _ = s2.write_all(b"nope\n").await;
        });

        assert!(connect_and_hello(&sock, None).await.is_err());
        assert!(connect_and_hello(&sock, None).await.is_err());
        peer.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn frozen_daemon_or_lock_holder_does_not_block_a_client() {
        let home = PathBuf::from(format!("/tmp/ft-f-{}", rand::random::<u32>()));
        let sock = home.join("run").join("mcp-frozen.sock");
        create_private_dir(sock.parent().unwrap()).unwrap();
        let start = tokio::time::Instant::now();
        let lock = try_socket_lock(&sock).unwrap().unwrap();
        assert!(connect_or_spawn(&home, &sock).await.is_err());
        assert!(start.elapsed() <= STARTUP_TIMEOUT + Duration::from_secs(1));
        drop(lock);

        let start = tokio::time::Instant::now();
        let _listener = bind_socket(&sock).unwrap().unwrap();
        assert!(connect_or_spawn(&home, &sock).await.is_err());
        assert!(start.elapsed() <= HELLO_TIMEOUT + Duration::from_secs(1));
        assert!(!home.join("run").join("daemon.log").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn oversized_log_restarts_without_a_gap() {
        let home = PathBuf::from(format!("/tmp/ft-l-{}", rand::random::<u32>()));
        let mut daemon = open_daemon_log(&home).unwrap();
        daemon.set_len(MAX_LOG_BYTES + 1).unwrap();
        let mut daemon2 = open_daemon_log(&home).unwrap();
        for log in [&mut daemon, &mut daemon2] {
            std::io::Write::write_all(log, b"line\n").unwrap();
        }
        assert_eq!(
            std::fs::read(home.join("run/daemon.log")).unwrap(),
            b"line\nline\n"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

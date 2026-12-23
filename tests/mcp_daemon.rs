#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    seq: u64,
}

impl McpClient {
    fn spawn(home: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fetchira"));
        cmd.arg("serve");
        Self::start(cmd, home, extra_env)
    }

    fn start(mut cmd: Command, home: &Path, extra_env: &[(&str, &str)]) -> Self {
        cmd.env("FETCHIRA_HOME", home)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("RUST_LOG", "off")
            .env_remove("FETCHIRA_NO_DAEMON")
            .env_remove("FETCHIRA_DISABLE")
            .env_remove("FETCHIRA_MANAGED_BY")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn fetchira serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            seq: 0,
        }
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{msg}").expect("write jsonrpc");
        stdin.flush().expect("flush jsonrpc");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.send_request(method, params);
        let msg = self.reply();
        assert!(msg.get("error").is_none(), "rpc error: {msg}");
        msg["result"].clone()
    }

    fn send_request(&mut self, method: &str, params: Value) {
        self.seq += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.seq, "method": method, "params": params}));
    }

    fn reply(&mut self) -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).expect("read jsonrpc");
            assert!(n > 0, "server exited before it answered");
            let msg: Value = serde_json::from_str(&line).expect("parse jsonrpc");
            if msg.get("id").and_then(Value::as_u64) == Some(self.seq) {
                return msg;
            }
        }
    }

    fn initialize(&mut self) {
        self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "daemon-test", "version": "1"}
            }),
        );
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn close(mut self) {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("client did not exit cleanly after stdin EOF");
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.stdin.take();
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn short_temp_home() -> PathBuf {
    let home = PathBuf::from(format!("/tmp/ft-d-{}", rand::random::<u32>()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("fetchira.toml"), "").unwrap();
    home
}

fn socket_files(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(home.join("run"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sock"))
        .collect()
}

fn registered_in_home(home: &Path) -> Vec<fetchira::instances::Instance> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(home.join("run"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.path().extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path()) {
            if let Ok(inst) = serde_json::from_str::<fetchira::instances::Instance>(&text) {
                out.push(inst);
            }
        }
    }
    out
}

fn daemon_pid(home: &Path) -> i32 {
    let peers = registered_in_home(home);
    let daemon = peers.iter().find(|p| p.mode == "daemon").expect("daemon");
    daemon.pid as i32
}

fn signal(pid: i32, signal: i32) {
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn concurrent_clients_share_one_daemon_and_idle_exit() {
    let home = short_temp_home();
    let idle = &[("FETCHIRA_DAEMON_IDLE_MS", "400")];

    let mut c1 = McpClient::spawn(&home, idle);
    let mut c2 = McpClient::spawn(&home, idle);
    let client_pids = [c1.child.id(), c2.child.id()];

    c1.initialize();
    c2.initialize();

    for c in [&mut c1, &mut c2] {
        let tools = c.request("tools/list", json!({}));
        let names: Vec<_> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"search"), "{names:?}");
        assert!(names.contains(&"usage"), "{names:?}");

        let call = c.request("tools/call", json!({"name": "usage", "arguments": {}}));
        assert_ne!(call.get("isError").and_then(Value::as_bool), Some(true));
    }

    let socks = socket_files(&home);
    assert_eq!(socks.len(), 1, "expected 1 shared socket, got {socks:?}");

    let peers = registered_in_home(&home);
    let daemons: Vec<_> = peers.iter().filter(|p| p.mode == "daemon").collect();
    let clients: Vec<_> = peers.iter().filter(|p| p.mode == "mcp").collect();
    assert_eq!(daemons.len(), 1, "expected 1 daemon");
    assert_eq!(clients.len(), 2, "expected 2 thin clients");
    assert!(clients.iter().all(|c| client_pids.contains(&c.pid)));
    assert!(daemons[0].supports_update_control);
    let daemon_pid = daemons[0].pid;

    c1.close();
    std::thread::sleep(Duration::from_millis(600));
    assert!(fetchira::instances::alive(daemon_pid));
    let call = c2.request("tools/call", json!({"name": "usage", "arguments": {}}));
    assert_ne!(call.get("isError").and_then(Value::as_bool), Some(true));

    c2.close();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !fetchira::instances::alive(daemon_pid)
            && socket_files(&home).is_empty()
            && registered_in_home(&home).is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !fetchira::instances::alive(daemon_pid),
        "daemon PID {daemon_pid} did not exit after idle"
    );
    assert!(
        socket_files(&home).is_empty(),
        "daemon did not unlink socket"
    );
    assert!(
        registered_in_home(&home).is_empty(),
        "registry entries remained after exit"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn env_file_settings_reach_new_clients() {
    let home = short_temp_home();
    let idle = &[("FETCHIRA_DAEMON_IDLE_MS", "400")];
    let mut c1 = McpClient::spawn(&home, idle);
    c1.initialize();
    std::fs::write(home.join(".env"), "FETCHIRA_DISABLE=browser\n").unwrap();
    let mut c2 = McpClient::spawn(&home, idle);
    c2.initialize();
    let tools = c2.request("tools/list", json!({})).to_string();
    assert!(!tools.contains(r#""name":"browser""#));
    c1.close();
    c2.close();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn client_survives_a_daemon_crash_and_stops_when_none_can_start() {
    let home = short_temp_home();
    let mut c = McpClient::spawn(&home, &[("FETCHIRA_DAEMON_IDLE_MS", "400")]);
    c.initialize();
    for (method, params) in [
        ("tools/list", json!({})),
        ("tools/call", json!({"name": "usage", "arguments": {}})),
    ] {
        c.request(method, params);
        let daemon = daemon_pid(&home);
        signal(daemon, libc::SIGSTOP);
        wait_until("daemon did not stop", || {
            let ps = Command::new("ps")
                .args(["-o", "stat=", "-p", &daemon.to_string()])
                .output()
                .unwrap();
            ps.stdout.trim_ascii_start().starts_with(b"T")
        });
        c.send_request("tools/list", json!({}));
        std::thread::sleep(Duration::from_millis(500));
        signal(daemon, libc::SIGKILL);
        let msg = c.reply();
        assert_eq!(msg["error"]["data"]["retryable"], true, "{msg}");
        std::fs::remove_file(home.join(format!("run/{daemon}.json"))).unwrap();
    }
    c.request("tools/list", json!({}));

    std::fs::write(home.join("update-recovery.json"), "{}").unwrap();
    signal(daemon_pid(&home), libc::SIGKILL);
    let ping = r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#;
    wait_until("client outlived a failed reconnect", || {
        let _ = writeln!(c.stdin.as_mut().unwrap(), "{ping}");
        matches!(c.child.try_wait(), Ok(Some(status)) if status.code() == Some(1))
    });
    let mut replies = String::new();
    c.stdout.read_to_string(&mut replies).unwrap();
    assert!(replies.contains("fetchira_daemon_stopped"), "{replies}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn daemon_cleans_up_on_sigterm() {
    let home = short_temp_home();
    let mut c = McpClient::spawn(&home, &[]);
    c.initialize();
    signal(daemon_pid(&home), libc::SIGTERM);
    wait_until("daemon left its socket or registry entry", || {
        socket_files(&home).is_empty() && registered_in_home(&home).len() == 1
    });
    c.close();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn in_process_server_cleans_up_on_sigterm() {
    let home = short_temp_home();
    let mut c = McpClient::spawn(&home, &[("FETCHIRA_NO_DAEMON", "1")]);
    c.initialize();
    signal(c.child.id() as i32, libc::SIGTERM);
    assert_eq!(c.child.wait().unwrap().code(), Some(0));
    assert!(registered_in_home(&home).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn daemon_is_detached_from_its_first_client() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let home = short_temp_home();
    let (reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fetchira"));
    cmd.arg("serve");
    unsafe {
        cmd.pre_exec(move || {
            libc::fcntl(fd, libc::F_SETFD, 0);
            Ok(())
        })
    };
    let mut c = McpClient::start(cmd, &home, &[("FETCHIRA_DAEMON_IDLE_MS", "400")]);
    drop(writer);
    c.initialize();
    let daemon = daemon_pid(&home);
    let ppid = Command::new("ps")
        .args(["-o", "ppid=", "-p", &daemon.to_string()])
        .output()
        .unwrap();
    assert_ne!(
        String::from_utf8_lossy(&ppid.stdout).trim(),
        c.child.id().to_string()
    );

    let mut other = McpClient::spawn(&home, &[("FETCHIRA_DAEMON_IDLE_MS", "400")]);
    other.initialize();
    signal(c.child.id() as i32, libc::SIGKILL);
    c.child.wait().unwrap();
    unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    wait_until("daemon kept an inherited descriptor open", || {
        matches!((&reader).read(&mut [0]), Ok(0))
    });
    other.request("tools/list", json!({}));
    assert_eq!(daemon_pid(&home), daemon);
    other.close();
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(target_os = "macos")]
#[test]
fn sandboxed_client_serves_in_process() {
    let home = short_temp_home();
    let mut cmd = Command::new("sandbox-exec");
    cmd.args(["-p", "(version 1)(allow default)"])
        .arg(env!("CARGO_BIN_EXE_fetchira"))
        .arg("serve");
    let mut c = McpClient::start(cmd, &home, &[]);
    c.initialize();
    assert!(socket_files(&home).is_empty());
    c.close();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn fallback_to_in_process_for_overlong_home_and_opt_out() {
    let long_home = PathBuf::from(format!(
        "/tmp/ft-long-{}-{}",
        rand::random::<u32>(),
        "x".repeat(80)
    ));
    std::fs::create_dir_all(&long_home).unwrap();
    std::fs::write(long_home.join("fetchira.toml"), "").unwrap();

    let mut c = McpClient::spawn(&long_home, &[]);
    c.initialize();
    let call = c.request("tools/call", json!({"name": "usage", "arguments": {}}));
    assert_ne!(call.get("isError").and_then(Value::as_bool), Some(true));
    assert!(socket_files(&long_home).is_empty());
    assert!(registered_in_home(&long_home)
        .iter()
        .all(|p| p.mode == "mcp"));
    c.close();
    let _ = std::fs::remove_dir_all(&long_home);

    let short = short_temp_home();
    let mut c = McpClient::spawn(&short, &[("FETCHIRA_NO_DAEMON", "1")]);
    c.initialize();
    let call = c.request("tools/call", json!({"name": "usage", "arguments": {}}));
    assert_ne!(call.get("isError").and_then(Value::as_bool), Some(true));
    assert!(socket_files(&short).is_empty());
    assert!(registered_in_home(&short).iter().all(|p| p.mode == "mcp"));
    c.close();
    let _ = std::fs::remove_dir_all(&short);
}

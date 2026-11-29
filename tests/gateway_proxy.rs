#![cfg(unix)]

use base64::Engine;
use fetchira::{auth, gateway::identity::Identity, usage::Store};
use serde_json::{json, Value};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Fixture {
    root: PathBuf,
    children: Vec<Child>,
    supervisor: Option<tokio::task::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(task) = &self.supervisor {
            task.abort();
        }
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fetchira"));
    command
        .arg("server")
        .env_clear()
        .env("HOME", home)
        .env("FETCHIRA_HOME", home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("FETCHIRA_PUBLIC_URL", "https://gateway.example")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    method: &str,
    params: Value,
) -> Value {
    tokio::time::sleep(Duration::from_secs(1)).await;
    let response = client
        .post(format!("{base}/mcp"))
        .bearer_auth(key)
        .header("accept", "application/json, text/event-stream")
        .header("x-fetchira-context", "forged")
        .header("x-forwarded-host", "attacker.example")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    if let Ok(value) = serde_json::from_str(&text) {
        return value;
    }
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    serde_json::from_str(data).unwrap()
}

#[tokio::test]
async fn binaries_proxy_mcp_and_tenant_settings() {
    let root = PathBuf::from(format!("/tmp/fg-{}", rand::random::<u64>()));
    let gateway_home = root.join("gateway");
    let worker_home = root.join("worker");
    let socket_root = root.join("s");
    let working = root.join("working");
    for path in [
        &gateway_home,
        &worker_home,
        &working,
        &socket_root.join("tenant"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let mut fixture = Fixture {
        root,
        children: vec![],
        supervisor: None,
    };
    let control = tokio::net::UnixListener::bind(socket_root.join("control.sock")).unwrap();
    fixture.supervisor = Some(tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        loop {
            let (mut stream, _) = control.accept().await.unwrap();
            let mut command = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut command)
                .await
                .unwrap();
            assert_eq!(command, "start tenant\n");
            stream.write_all(b"running\n").await.unwrap();
        }
    }));
    let identity = Identity::open(
        &gateway_home.join("identity.db"),
        &"https://gateway.example".parse().unwrap(),
    )
    .await
    .unwrap();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway_home.join("identity.db").display()
    ))
    .await
    .unwrap();
    identity
        .set_entitlement("tenant", "team", false)
        .await
        .unwrap();
    for (id, role) in [("owner", "owner"), ("member", "member")] {
        sqlx::query("INSERT INTO subject(id,tenant,role) VALUES (?,'tenant',?)")
            .bind(id)
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
    }
    let owner_subject = "owner";
    let member_subject = "member";
    let owner_session = "owner-test-session";
    sqlx::query("INSERT INTO session(hash,subject,expires,uv) VALUES (?,'owner',?,?)")
        .bind(auth::hash_key(owner_session))
        .bind(chrono::Utc::now().timestamp() + 3600)
        .bind(chrono::Utc::now().timestamp())
        .execute(&pool)
        .await
        .unwrap();
    let store = Store::open(gateway_home.join("usage.db").to_str().unwrap())
        .await
        .unwrap();
    let owner =
        auth::generate_key("owner", [auth::Scope::Mcp, auth::Scope::AccountsManage]).unwrap();
    let member = auth::generate_key("member", [auth::Scope::Mcp]).unwrap();
    for (key, subject) in [(&owner, owner_subject), (&member, member_subject)] {
        store.save_api_key(key, "test").await.unwrap();
        identity
            .bind_grant(&key.id, subject, "https://gateway.example/mcp", &key.scopes)
            .await
            .unwrap();
    }
    std::fs::write(worker_home.join("master"), "test-only-master").unwrap();
    let socket = socket_root.join("tenant/worker.sock");
    let mut worker_command = command(&worker_home);
    unsafe {
        worker_command.pre_exec(|| {
            libc::umask(0);
            Ok(())
        });
    }
    fixture.children.push(
        worker_command
            .env("FETCHIRA_HOSTED_WORKER", "1")
            .env("FETCHIRA_WORK_DIR", &working)
            .env("FETCHIRA_TENANT_ID", "tenant")
            .env("FETCHIRA_WORKER_SOCKET", &socket)
            .env(
                "FETCHIRA_GATEWAY_UID",
                unsafe { libc::geteuid() }.to_string(),
            )
            .env("FETCHIRA_MASTER_KEY_FILE", worker_home.join("master"))
            .spawn()
            .unwrap(),
    );
    let direct = reqwest::Client::builder()
        .unix_socket(socket.clone())
        .build()
        .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base = format!("http://127.0.0.1:{port}");
    fixture.children.push(
        command(&gateway_home)
            .env("FETCHIRA_GATEWAY", "1")
            .env("FETCHIRA_TENANT_SOCKET_ROOT", &socket_root)
            .env(
                "FETCHIRA_SUPERVISOR_SOCKET",
                socket_root.join("control.sock"),
            )
            .env("FETCHIRA_BIND", format!("127.0.0.1:{port}"))
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::new();
    for (client, base) in [(&direct, "http://worker"), (&client, base.as_str())] {
        let mut ready = false;
        for _ in 0..200 {
            if client.get(format!("{base}/healthz")).send().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready);
    }
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut occupied = command(&worker_home)
        .env("FETCHIRA_HOSTED_WORKER", "1")
        .env("FETCHIRA_WORK_DIR", &working)
        .env("FETCHIRA_TENANT_ID", "tenant")
        .env("FETCHIRA_WORKER_SOCKET", &socket)
        .env(
            "FETCHIRA_GATEWAY_UID",
            unsafe { libc::geteuid() }.to_string(),
        )
        .env("FETCHIRA_MASTER_KEY_FILE", worker_home.join("master"))
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = occupied.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(!status.success());
    assert!(direct
        .get("http://worker/healthz")
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    for path in [
        "/admin/usage",
        "/admin/debug/1",
        "/admin/providers",
        "/admin/providers/key",
        "/admin/account/remove",
        "/admin/login",
        "/admin/setup",
        "/admin/update",
        "/admin/keys",
    ] {
        for response in [
            client
                .get(format!("{base}{path}"))
                .bearer_auth(&owner.plaintext)
                .send()
                .await
                .unwrap(),
            client
                .post(format!("{base}{path}"))
                .header("cookie", format!("__Host-fetchira_session={owner_session}"))
                .json(&json!({}))
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(response.status(), 403);
        }
    }
    for scopes in [
        json!(["mcp"]),
        json!(["accounts:manage"]),
        json!(["internal:status", "mcp"]),
    ] {
        let context = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"tenant":"tenant","subject":"owner","role":"owner","scopes":scopes,"generation":0,"request_id":"a".repeat(32),"expires":chrono::Utc::now().timestamp()+60,"credential":"owner","tenant_concurrency_limit":1})).unwrap());
        assert_eq!(
            direct
                .get("http://worker/internal/status")
                .header("x-fetchira-context", context)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    let mismatch = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"tenant":"sibling","subject":"owner","role":"owner","scopes":["mcp"],"generation":0,"request_id":"a".repeat(32),"expires":chrono::Utc::now().timestamp()+60,"credential":"owner","tenant_concurrency_limit":1})).unwrap());
    assert_eq!(
        direct
            .post("http://worker/mcp")
            .header("x-fetchira-context", mismatch)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        direct
            .get("http://worker/mcp")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let initialized = rpc(&client, &base, &owner.plaintext, "initialize", json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}})).await;
    assert!(initialized["result"]["serverInfo"].is_object());
    let denied = rpc(
        &client,
        &base,
        &member.plaintext,
        "tools/call",
        json!({"name":"setup","arguments":{}}),
    )
    .await;
    assert!(denied["result"]["isError"] == true || denied["error"].is_object());
    let setup = rpc(
        &client,
        &base,
        &owner.plaintext,
        "tools/call",
        json!({"name":"setup","arguments":{"provider":"exa"}}),
    )
    .await;
    let text = setup["result"]["content"][0]["text"].as_str().unwrap();
    let link = text
        .split_whitespace()
        .find(|s| s.contains("/t/tenant/settings#"))
        .unwrap()
        .trim_matches(|c| c == '"' || c == ')' || c == '`');
    let token = link.split_once('#').unwrap().1;
    let browser = |path: &str| {
        client
            .post(format!("{base}/t/tenant/settings/{path}"))
            .header(
                "cookie",
                format!(
                "__Host-fetchira_session={owner_session}; __Host-fetchira_settings_sibling=secret"
            ),
            )
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        browser("exchange")
            .header("origin", "https://wrong.example")
            .json(&json!({"token":token}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let response = browser("exchange")
        .header("origin", "https://gateway.example")
        .json(&json!({"token":token}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("__Host-fetchira_settings_tenant="));
    let csrf = response.json::<Value>().await.unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_string();
    let save = |csrf: &str| {
        client
            .post(format!("{base}/t/tenant/settings/key"))
            .header(
                "cookie",
                format!("__Host-fetchira_session={owner_session}; {cookie}"),
            )
            .header("origin", "https://gateway.example")
            .header("x-csrf-token", csrf)
            .json(&json!({"provider":"exa","key":"test-provider-key","label":"test"}))
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(save("wrong").send().await.unwrap().status(), 403);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(save(&csrf).send().await.unwrap().status(), 200);
    assert!(std::fs::read_to_string(worker_home.join("fetchira.toml"))
        .unwrap()
        .contains("enc:"));
    tokio::time::sleep(Duration::from_secs(1)).await;
    fixture.children[0].kill().unwrap();
    fixture.children[0].wait().unwrap();
    let response = client
        .get(format!("{base}/mcp"))
        .bearer_auth(&owner.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "1");
}

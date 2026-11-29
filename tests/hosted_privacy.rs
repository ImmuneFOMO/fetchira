use fetchira::{
    config::{self, Reset},
    providers::{Capability, Input, Provider, ProviderKind},
    router::{Bucket, Conn, Router},
    usage::{DebugLog, Store},
};
use serde_json::json;
use std::process::{Command, Stdio};

const SENTINELS: &[&str] = &[
    "QUERY_SENTINEL_C3",
    "URL_SENTINEL_C3",
    "KEY_SENTINEL_C3",
    "SUCCESS_SENTINEL_C3",
    "ERROR_SENTINEL_C3",
    "HEADER_SENTINEL_C3",
];

#[test]
fn hosted_privacy() {
    let home = std::path::PathBuf::from("/tmp").join(format!("fp-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "worker_fixture", "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("FETCHIRA_HOME", &home)
        .env("FETCHIRA_HOSTED_WORKER", "1")
        .env("FETCHIRA_MASTER_KEY_FILE", home.join("master"))
        .env("RUST_LOG", "trace")
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for bytes in [&output.stdout, &output.stderr] {
        for sentinel in SENTINELS {
            assert!(!bytes
                .windows(sentinel.len())
                .any(|w| w == sentinel.as_bytes()));
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn worker_fixture() {
    if !config::hosted_worker() {
        return;
    }
    use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
    let home = std::path::PathBuf::from(std::env::var("FETCHIRA_HOME").unwrap());
    std::fs::write(home.join("master"), "test-only-master").unwrap();
    let encrypted = fetchira::secrets::encrypt(SENTINELS[2]).unwrap();
    assert!(encrypted.starts_with("enc:"));
    assert!(!encrypted.contains(SENTINELS[2]));
    std::fs::write(home.join("fetchira.toml"), format!("[debug_log]\nenabled = true\n[[account]]\nprovider = 'tavily'\nlabel = 'account'\napi_key = '{encrypted}'\n")).unwrap();
    assert!(
        !config::load_hosted(&home.join("fetchira.toml"))
            .unwrap()
            .debug_log
            .enabled
    );
    let db = home.join("usage.db");
    let store = Store::open(db.to_str().unwrap()).await.unwrap();
    assert!(store
        .log_debug(
            &DebugLog {
                capability: "search",
                provider: "tavily",
                label: "account",
                status: 200,
                latency_ms: 1,
                request: SENTINELS[0],
                response: Some(SENTINELS[3]),
                error: None,
                http_trace: None
            },
            24
        )
        .await
        .is_err());
    let mock = MockServer::start().await;
    for (status, body) in [
        (
            200,
            json!({"results":[{"title":SENTINELS[3],"url":SENTINELS[1],"content":SENTINELS[3]}]}),
        ),
        (500, json!({"error":SENTINELS[4]})),
    ] {
        mock.reset().await;
        Mock::given(path("/search"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("x-sentinel", SENTINELS[5])
                    .set_body_json(body),
            )
            .mount(&mock)
            .await;
        let router = Router::from_parts(
            vec![Bucket {
                provider: Provider::with_base(ProviderKind::Tavily, mock.uri()),
                conn: Conn::Api(reqwest::Client::new()),
                key: SENTINELS[2].into(),
                label: "account".into(),
                quota: 100,
                reset: Reset::Daily,
                dr_quota: 100,
                dr_reset: Reset::Daily,
                pinned: true,
                dr_pinned: true,
                proxy: None,
            }],
            store.clone(),
        );
        let result = fetchira::usage::HOSTED_REQUEST_ID
            .scope(
                "generated-request".into(),
                router.call(
                    Capability::Search,
                    &Input {
                        query: Some(SENTINELS[0].into()),
                        url: Some(SENTINELS[1].into()),
                        ..Default::default()
                    },
                    None,
                ),
            )
            .await;
        assert_eq!(result.is_ok(), status == 200);
        let requests = mock.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = requests[0].body_json().unwrap();
        assert_eq!(body["query"], SENTINELS[0]);
        assert!(requests[0].headers["authorization"]
            .to_str()
            .unwrap()
            .contains(SENTINELS[2]));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let password = "worker-password-test";
    let password_hash = fetchira::auth::hash_password(password).unwrap();
    std::fs::write(home.join("admin-password"), &password_hash).unwrap();
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let old = (chrono::Utc::now() - chrono::Duration::days(15)).to_rfc3339();
    sqlx::query("INSERT INTO request_log(id,created_at,api_key_id,capability,status,latency_ms) VALUES ('startup-old',?,'startup-key','mcp',200,1)")
        .bind(old).execute(&pool).await.unwrap();
    let stdout_path = home.join("worker.stdout");
    let stderr_path = home.join("worker.stderr");
    let stdout = std::fs::File::create(&stdout_path).unwrap();
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    std::fs::create_dir(home.join("working")).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_fetchira"))
        .arg("server")
        .env("FETCHIRA_BIND", addr.to_string())
        .env("FETCHIRA_WORK_DIR", home.join("working"))
        .env("FETCHIRA_TENANT_ID", "privacy")
        .env("FETCHIRA_WORKER_SOCKET", home.join("worker.sock"))
        .env(
            "FETCHIRA_GATEWAY_UID",
            unsafe { libc::geteuid() }.to_string(),
        )
        .env("FETCHIRA_ADMIN_PASSWORD", &password_hash)
        .env("FETCHIRA_ADMIN_PASSWORD_FILE", home.join("admin-password"))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    let client = reqwest::Client::builder()
        .unix_socket(home.join("worker.sock"))
        .build()
        .unwrap();
    let base = format!("http://{addr}");
    let mut ready = false;
    for _ in 0..200 {
        if client.get(format!("{base}/healthz")).send().await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(ready);
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM request_log WHERE id = 'startup-old'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(
        client
            .post(format!("{base}/admin/login"))
            .json(&json!({"password":password}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    for route in [
        "/admin/setup",
        "/admin/update",
        "/admin/debug",
        "/admin/debug/1",
    ] {
        assert_eq!(
            client
                .get(format!("{base}{route}"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}{route}"))
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
    }
    assert_eq!(
        client
            .post(format!("{base}/admin/keys"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let output = Command::new(env!("CARGO_BIN_EXE_fetchira"))
        .args(["server", "key", "create", "local"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "hosted worker failed"
    );
    let key = fetchira::auth::generate_key("privacy", [fetchira::auth::Scope::Mcp]).unwrap();
    store.save_api_key(&key, "account").await.unwrap();
    for (method, params) in [
        (
            "initialize",
            json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"privacy","version":"1"}}),
        ),
        ("tools/list", json!({})),
        (
            "tools/call",
            json!({"name":"search","arguments":{"query":SENTINELS[0],"provider":"invalid","extra":SENTINELS[1]}}),
        ),
    ] {
        let response = client
            .post(format!("{base}/mcp/directory/anthropic"))
            .header("x-fetchira-context", {
                use base64::Engine;
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({
                    "tenant":"privacy", "subject":"owner", "role":"owner", "scopes":["mcp"], "generation":0,
                    "request_id":format!("{:032x}", rand::random::<u128>()), "expires":chrono::Utc::now().timestamp()+60,
                    "credential":key.id, "tenant_concurrency_limit":2,
                })).unwrap())
            })
            .header("accept", "application/json, text/event-stream")
            .header("x-sentinel", SENTINELS[5])
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let _ = response.text().await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for name in [
        "worker.stdout",
        "worker.stderr",
        "usage.db",
        "usage.db-wal",
        "usage.db-shm",
    ] {
        if let Ok(bytes) = std::fs::read(home.join(name)) {
            for sentinel in SENTINELS {
                assert!(
                    !bytes
                        .windows(sentinel.len())
                        .any(|w| w == sentinel.as_bytes()),
                    "{name}"
                );
            }
        }
    }
    server.kill().unwrap();
    server.wait().unwrap();
    let stdout = std::fs::read(stdout_path).unwrap();
    let stderr = std::fs::read(stderr_path).unwrap();
    for line in String::from_utf8(stderr.clone()).unwrap().lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(event.as_object().unwrap().len(), 10);
        assert!(event["request_id"].as_str().unwrap().len() == 32);
        assert!(matches!(
            event["completion"].as_str(),
            Some("eof" | "error" | "disconnect")
        ));
    }
    for bytes in [&stdout, &stderr] {
        for sentinel in SENTINELS {
            assert!(!bytes
                .windows(sentinel.len())
                .any(|w| w == sentinel.as_bytes()));
        }
    }
    for name in ["usage.db", "usage.db-wal", "usage.db-shm"] {
        if let Ok(bytes) = std::fs::read(home.join(name)) {
            for sentinel in SENTINELS {
                assert!(
                    !bytes
                        .windows(sentinel.len())
                        .any(|w| w == sentinel.as_bytes()),
                    "{name}"
                );
            }
        }
    }
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    assert!(Store::open(db.to_str().unwrap()).await.is_ok());
    for (name, history) in [
        ("deleted", "CREATE TABLE debug_log(request TEXT); INSERT INTO debug_log VALUES ('capture'); DELETE FROM debug_log;"),
        ("dropped", "CREATE TABLE debug_log(request TEXT); INSERT INTO debug_log VALUES ('capture'); DROP TABLE debug_log;"),
        ("history", "CREATE TABLE route_log(label TEXT); INSERT INTO route_log VALUES ('account');"),
        ("empty", ""),
    ] {
        let path = home.join(format!("{name}.db"));
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let other = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::raw_sql(history).execute(&other).await.unwrap();
        assert!(Store::open(path.to_str().unwrap()).await.is_err(), "{name}");
        other.close().await;
    }
    let old = (chrono::Utc::now() - chrono::Duration::days(15)).to_rfc3339();
    sqlx::query("INSERT INTO request_log(id,created_at,api_key_id,capability,status,latency_ms) VALUES ('old',?,'key','mcp',200,1)").bind(&old).execute(&pool).await.unwrap();
    sqlx::query("UPDATE request_attempt SET created_at = ?")
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    store
        .log_route(&fetchira::usage::RouteLog {
            capability: SENTINELS[0],
            provider: SENTINELS[1],
            label: SENTINELS[4],
            status: 200,
            latency_ms: 1,
            fail_from: Some(SENTINELS[5]),
            fail_code: Some(500),
            niche: SENTINELS[3],
            debug_id: Some(1),
        })
        .await
        .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM request_log WHERE id = 'old'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM request_attempt")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM route_log WHERE label != '' OR fail_from IS NOT NULL OR debug_id IS NOT NULL").fetch_one(&pool).await.unwrap();
    assert_eq!(rows, 0);
    if old[..7] == chrono::Utc::now().to_rfc3339()[..7] {
        assert_eq!(
            store
                .count_key_period("key", &format!("{}-01T00:00:00+00:00", &old[..7]))
                .await
                .unwrap(),
            1
        );
    }
    for name in ["usage.db", "usage.db-wal", "usage.db-shm"] {
        if let Ok(bytes) = std::fs::read(home.join(name)) {
            for sentinel in SENTINELS {
                assert!(
                    !bytes
                        .windows(sentinel.len())
                        .any(|w| w == sentinel.as_bytes()),
                    "{name}"
                );
            }
        }
    }
}

#[test]
fn worker_startup_modes_and_commands() {
    let home = std::env::temp_dir().join(format!("fetchira-modes-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&home).unwrap();
    let run = |mode: Option<&str>, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fetchira"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("FETCHIRA_HOME", &home)
            .args(args);
        if let Some(mode) = mode {
            command.env("FETCHIRA_HOSTED_WORKER", mode);
        }
        command.output().unwrap()
    };
    for mode in [None, Some("")] {
        assert!(run(mode, &["--version"]).status.success());
    }
    for mode in ["0", "garbage", "1"] {
        let output = run(Some(mode), &["--version"]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, b"hosted worker failed\n");
    }
    for cmd in ["update", "list", "node-unlock"] {
        let output = run(Some("1"), &[cmd]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, b"hosted worker failed\n");
    }
    for value in ["1", "", "0"] {
        std::fs::write(
            home.join(".env"),
            format!("FETCHIRA_HOSTED_WORKER={value}\n"),
        )
        .unwrap();
        let output = run(None, &["--version"]);
        assert!(!output.status.success());
        assert_eq!(output.stderr, b"hosted worker failed\n");
    }
    std::fs::remove_dir_all(home).unwrap();
}

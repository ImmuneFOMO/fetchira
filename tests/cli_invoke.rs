use std::process::{Command, Output};

#[test]
fn one_shot_contract_without_live_providers() {
    let home = std::env::temp_dir().join(format!(
        "fetchira_invoke_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_fetchira"))
            .args(args)
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env_remove("CODEX_HOME")
            .env("RUST_LOG", "off")
            .current_dir(&home)
            .output()
            .unwrap()
    };
    for args in [
        vec!["search"],
        vec!["search", ""],
        vec!["create_image", "   "],
        vec!["read"],
        vec!["browser", "a", "b"],
        vec!["search", "q", "--max", "bad"],
        vec!["read", "url", "--file", "file"],
        vec!["usage", "no-provider"],
        vec!["dr", "q", "--depth", "bad"],
        vec!["create_image"],
        vec!["search", "q", "--unknown"],
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage: fetchira"),
            "{args:?}"
        );
        assert!(
            !home.join("usage.db").exists(),
            "argument errors must precede router setup"
        );
    }
    for command in [
        "search",
        "read",
        "deep_research",
        "dr",
        "browser",
        "create_image",
        "usage",
    ] {
        let out = run(&[command, "--help"]);
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("usage: fetchira"));
    }
    // Mistyped control commands must fail before starting a server, changing config,
    // contacting an endpoint, or opening the browser login flow.
    for (args, expected) in [
        (vec!["server", "bogus"], "usage: fetchira server"),
        (vec!["server", "password"], "usage: fetchira server"),
        (vec!["server", "key"], "usage: fetchira server"),
        (
            vec!["server", "password", "hash", "extra"],
            "usage: fetchira server password hash",
        ),
        (
            vec!["server", "healthcheck", "extra"],
            "usage: fetchira server healthcheck",
        ),
        (vec!["serve-http", "extra"], "usage: fetchira serve-http"),
        (
            vec!["remote", "set", "https://example.org/mcp", "--key"],
            "missing value for --key",
        ),
        (
            vec!["remote", "login", "challenge", "--file"],
            "missing value for --file",
        ),
        (
            vec!["remote", "login", "challenge", "--browser", "--file", "x"],
            "missing value for --browser",
        ),
        (
            vec!["remote", "check", "extra"],
            "usage: fetchira remote check",
        ),
        (
            vec!["remote", "disconnect", "extra"],
            "usage: fetchira remote disconnect",
        ),
        (vec!["add", "serper", "--key"], "missing value for --key"),
        (
            vec!["add", "serper", "--label", "--key", "x"],
            "missing value for --label",
        ),
        (
            vec!["session", "account", "--file"],
            "missing value for --file",
        ),
        (vec!["setup", "extra"], "usage: fetchira setup"),
        (vec!["providers", "extra"], "usage: fetchira providers"),
        (vec!["list", "extra"], "usage: fetchira list"),
        (vec!["accounts", "extra"], "usage: fetchira accounts"),
        (vec!["install", "extra"], "usage: fetchira install"),
        (vec!["remove", "missing", "extra"], "usage: fetchira remove"),
        (vec!["login", "missing", "extra"], "usage: fetchira login"),
        (
            vec!["proxy", "missing", "direct", "extra"],
            "usage: fetchira proxy",
        ),
        (vec!["ui", "extra"], "usage: fetchira ui"),
        (vec!["serve", "extra"], "usage: fetchira serve"),
        (vec!["version", "extra"], "usage: fetchira --version"),
        (vec!["help", "extra"], "usage: fetchira help"),
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(expected),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!home.join("fetchira.toml").exists());
        assert!(!home.join("usage.db").exists());
    }
    std::fs::write(
        home.join("fetchira.toml"),
        "[remote]\nendpoint = 'http://127.0.0.1:9/mcp'\n",
    )
    .unwrap();
    for args in [
        vec!["search", "q"],
        vec!["read", "https://example.org"],
        vec!["dr", "q"],
        vec!["browser", "https://example.org"],
        vec!["create_image", "q"],
        vec!["usage"],
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("remote API key is not configured"));
        assert!(!home.join("usage.db").exists());
    }
    std::fs::write(home.join("fetchira.toml"), "").unwrap();
    for (args, expected) in [
        (vec!["usage"], fetchira::router::compact_usage(&[])),
        (
            vec!["usage", "serper"],
            fetchira::router::provider_sheet(fetchira::providers::ProviderKind::Serper, &[]),
        ),
    ] {
        let out = run(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{expected}\n")
        );
    }
    for alias in ["list", "accounts"] {
        let out = run(&[alias]);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("No accounts yet"));
    }
    let out = run(&["search", "hello"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn dotenv_is_read_only_from_home() {
    let root = std::env::temp_dir().join(format!(
        "fetchira_dotenv_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = root.join("home");
    let cwd = root.join("project").join("sub");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(root.join(".env"), "FETCHIRA_TEST_PARENT_KEY=leaked\n").unwrap();
    std::fs::write(cwd.join(".env"), "FETCHIRA_TEST_PARENT_KEY=leaked\n").unwrap();
    std::fs::write(home.join(".env"), "FETCHIRA_TEST_HOME_KEY=kept\n").unwrap();
    std::fs::write(
        home.join("fetchira.toml"),
        "[[account]]\nprovider = 'exa'\nlabel = 'exa-home'\napi_key = 'env:FETCHIRA_TEST_HOME_KEY'\n\n\
         [[account]]\nprovider = 'exa'\nlabel = 'exa-parent'\napi_key = 'env:FETCHIRA_TEST_PARENT_KEY'\n",
    )
    .unwrap();
    let list = |host: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_fetchira"))
            .arg("list")
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("FETCHIRA_MANAGED_BY", host)
            .env_remove("CODEX_HOME")
            .env_remove("FETCHIRA_TEST_HOME_KEY")
            .env_remove("FETCHIRA_TEST_PARENT_KEY")
            .env("RUST_LOG", "off")
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let row = |stdout: &str, label: &str| {
        stdout
            .lines()
            .find(|l| l.split_whitespace().nth(1) == Some(label))
            .unwrap_or_default()
            .to_string()
    };
    let stdout = list("");
    assert!(row(&stdout, "exa-home").contains(" key "), "{stdout}");
    assert!(row(&stdout, "exa-parent").contains("NO KEY"), "{stdout}");
    let stdout = list("hermes");
    assert!(row(&stdout, "exa-home").contains("NO KEY"), "{stdout}");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn missing_config_runs_on_builtin_accounts() {
    let home = std::env::temp_dir().join(format!(
        "fetchira_builtin_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str], tavily: Option<&str>, disable: &str, host: &str| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fetchira"));
        cmd.args(args)
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("CODEX_HOME")
            .env_remove("FETCHIRA_MASTER_KEY")
            .env_remove("FETCHIRA_MASTER_KEY_FILE")
            .env_remove("TAVILY_API_KEY")
            .env("FETCHIRA_DISABLE", disable)
            .env("FETCHIRA_MANAGED_BY", host)
            .env("FETCHIRA_NO_DAEMON", "1")
            .env("RUST_LOG", "off")
            .current_dir(&home);
        if let Some(key) = tavily {
            cmd.env("TAVILY_API_KEY", key);
        }
        cmd.output().unwrap()
    };
    let out = run(&["serve"], None, "", "");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("set up"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(home.join("usage.db").exists());
    let out = run(&["list"], None, "", "");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("keenable-1"), "{stdout}");
    assert!(!stdout.contains("tavily"), "{stdout}");
    let out = run(&["list"], Some("tvly-test"), "", "");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("tavily-1"));
    let out = run(&["list"], Some("tvly-test"), "tavily", "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("tavily-1") && l.contains("disabled")),
        "{stdout}"
    );
    let out = run(
        &["search", "q", "--provider", "tavily"],
        Some("tvly-test"),
        "tavily",
        "",
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("has no available account"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let store = fetchira::usage::Store::open(home.join("usage.db").to_str().unwrap())
        .await
        .unwrap();
    let out = run(
        &["search", "q", "--provider", "tavily"],
        Some("tvly-test"),
        "",
        "hermes",
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("api.tavily.com"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(store.max_debug_id().await.unwrap(), 0);
    run(
        &["search", "q", "--provider", "tavily"],
        Some("tvly-test"),
        "",
        "",
    );
    assert!(store.max_debug_id().await.unwrap() > 0);
    drop(store);
    let out = run(&["--finish-upgrade"], None, "", "");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!home.join("fetchira.toml").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn concurrent_commands_keep_each_others_config_edits() {
    let home = std::env::temp_dir().join(format!("fetchira_writers_{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let toml = home.join("fetchira.toml");
    for _ in 0..5 {
        std::fs::write(
            &toml,
            "[priority]\nsearch = [\"exa\"]\nread = [\"jina\"]\nimage = [\"grok_web\"]\n\
             [[account]]\nprovider = \"jina\"\nlabel = \"one\"\n",
        )
        .unwrap();
        let writers: Vec<_> = [
            ["priority", "search", "reset"],
            ["priority", "read", "reset"],
            ["priority", "image", "reset"],
            ["routing", "spend", "free"],
            ["proxy", "one", "pool"],
        ]
        .iter()
        .map(|args| {
            Command::new(env!("CARGO_BIN_EXE_fetchira"))
                .args(args)
                .env("FETCHIRA_HOME", &home)
                .env("HOME", &home)
                .env("RUST_LOG", "off")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
        for mut writer in writers {
            assert!(writer.wait().unwrap().success());
        }
        let saved = std::fs::read_to_string(&toml).unwrap();
        assert!(!saved.contains("[priority]"), "{saved}");
        assert!(saved.contains("spend = \"free\""), "{saved}");
        assert!(saved.contains("proxy = \"pool\""), "{saved}");
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unfinished_update_keeps_the_provider_order() {
    let home = std::env::temp_dir().join(format!("fetchira_recovery_{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let toml = home.join("fetchira.toml");
    let own = "[priority]\nsearch = [\"exa\"]\n";
    std::fs::write(&toml, own).unwrap();
    std::fs::write(home.join("update-recovery.json"), "{}").unwrap();
    for (done, kept) in [(false, true), (true, false)] {
        if done {
            std::fs::remove_file(home.join("update-recovery.json")).unwrap();
        }
        Command::new(env!("CARGO_BIN_EXE_fetchira"))
            .arg("priority")
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env_remove("FETCHIRA_MANAGED_BY")
            .env("RUST_LOG", "off")
            .output()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&toml).unwrap() == own, kept);
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn managed_first_run_leaves_no_upgrade_notice() {
    let home = std::env::temp_dir().join(format!("fetchira_managed_{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let run = |managed: &str, args: &[&str]| -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_fetchira"))
            .args(args)
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env("FETCHIRA_MANAGED_BY", managed)
            .env("RUST_LOG", "off")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run("plugin", &["priority", "search", "exa"]);
    assert_eq!(run("", &["news"]), "No news.\n");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn disable_refuses_a_remote_endpoint() {
    let home = std::env::temp_dir().join(format!(
        "fetchira_remote_off_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("fetchira.toml"),
        "[remote]\nendpoint = 'http://127.0.0.1:9/mcp'\napi_key = 'k'\n",
    )
    .unwrap();
    for args in [vec!["serve"], vec!["search", "q"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_fetchira"))
            .args(&args)
            .env("FETCHIRA_HOME", &home)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("FETCHIRA_DISABLE", "create_image")
            .env_remove("CODEX_HOME")
            .env("RUST_LOG", "off")
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("FETCHIRA_DISABLE does not apply"),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::remove_dir_all(home).unwrap();
}

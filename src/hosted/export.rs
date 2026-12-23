use super::*;
use axum::body::{Body, Bytes};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::io::{self, Write};

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Options {
    #[serde(default)]
    pub(super) include_credentials: bool,
}

struct Snapshot(PathBuf);

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn work_dir(st: &HostedState) -> anyhow::Result<PathBuf> {
    if st.worker.is_some() {
        std::env::var_os("FETCHIRA_WORK_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("export working directory unavailable"))
    } else {
        Ok(st.home.clone())
    }
}

pub(super) fn cleanup(work: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(work)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "export-lock"
            || (name.starts_with("export-")
                && name.len() == 39
                && name[7..].bytes().all(|b| b.is_ascii_hexdigit()))
        {
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

fn source(home: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!relative.as_os_str().is_empty(), "invalid export source");
    let mut path = home.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("invalid export source");
        };
        path.push(name);
        anyhow::ensure!(
            !std::fs::symlink_metadata(&path)?.file_type().is_symlink(),
            "invalid export source"
        );
    }
    anyhow::ensure!(std::fs::metadata(&path)?.is_file(), "invalid export source");
    Ok(path)
}

async fn prepare(
    st: &HostedState,
    options: Options,
) -> anyhow::Result<(Snapshot, PathBuf, String)> {
    let config_path = if st.worker.is_some() {
        source(&st.home, Path::new("fetchira.toml"))?
    } else {
        st.home.join("fetchira.toml")
    };
    let mut cfg = config::load(config_path.to_str().unwrap_or_default())?;
    let database = if st.worker.is_some() {
        let path = source(&st.home, Path::new(&cfg.db_path))?;
        anyhow::ensure!(path == Path::new(&st.db_path), "invalid export source");
        path
    } else {
        PathBuf::from(&st.db_path)
    };
    cfg.db_path = "usage.db".into();
    cfg.remote = config::RemoteConfig::default();
    cfg.debug_log.enabled = false;
    for account in &mut cfg.accounts {
        account.api_key = if options.include_credentials {
            account
                .api_key
                .as_deref()
                .map(config::resolve_secret)
                .transpose()?
        } else {
            None
        };
        if !options.include_credentials {
            account.proxy = None;
        }
    }
    if !options.include_credentials {
        cfg.proxy_pool = config::ProxyPool::default();
    }
    let config = toml::to_string_pretty(&cfg)?;
    let root = work_dir(st)?.join(format!("export-{:032x}", rand::random::<u128>()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&root)?;
    let snapshot = Snapshot(root);
    let path = snapshot.0.join("usage.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Delete),
        )
        .await?;
    let result = async {
        let mut source = reqwest::Url::from_file_path(std::fs::canonicalize(&database)?)
            .map_err(|_| anyhow::anyhow!("invalid export source"))?;
        source.set_query(Some("mode=ro"));
        sqlx::query("ATTACH DATABASE ? AS source")
            .bind(source.as_str())
            .execute(&pool)
            .await?;
        let mut tx = pool.begin().await?;
        for table in ["usage", "provider_cooldown", "live_quota", "research_job"] {
            let schema: Option<String> = sqlx::query_scalar(
                "SELECT sql FROM source.sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(schema) = schema {
                let definition = schema
                    .find('(')
                    .ok_or_else(|| anyhow::anyhow!("invalid table schema"))?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "CREATE TABLE main.{table} {}",
                    &schema[definition..]
                )))
                .execute(&mut *tx)
                .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO main.{table} SELECT * FROM source.{table}"
                )))
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    pool.close().await;
    result?;
    Ok((snapshot, path, config))
}

struct Output {
    sender: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    bytes: u64,
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let size = data.len().min(65536);
        self.sender
            .blocking_send(Ok(Bytes::copy_from_slice(&data[..size])))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        self.bytes += size as u64;
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn archive(output: &mut Output, path: &Path, config: &str, logins_kept: bool) -> io::Result<()> {
    let mut tar = tar::Builder::new(output);
    let mut header = tar::Header::new_gnu();
    header.set_size(config.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    tar.append_data(&mut header, "fetchira.toml", config.as_bytes())?;
    if logins_kept {
        header.set_size(0);
        header.set_cksum();
        tar.append_data(&mut header, crate::cli::PROXY_LOGINS_KEPT, io::empty())?;
    }
    let mut file = std::fs::File::open(path)?;
    let mut header = tar::Header::new_gnu();
    header.set_size(file.metadata()?.len());
    header.set_mode(0o600);
    header.set_cksum();
    tar.append_data(&mut header, "usage.db", &mut file)?;
    tar.finish()
}

pub(super) async fn download(st: HostedState, options: Options) -> Response {
    let work = match work_dir(&st) {
        Ok(work) => work,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to export instance.",
            )
                .into_response()
        }
    };
    let lock = work.join("export-lock");
    if let Err(error) = std::fs::create_dir(&lock) {
        return if error.kind() == io::ErrorKind::AlreadyExists {
            (StatusCode::CONFLICT, "An export is already in progress.").into_response()
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to export instance.",
            )
                .into_response()
        };
    }
    let lock = Snapshot(lock);
    let (snapshot, path, config) = match prepare(&st, options).await {
        Ok(prepared) => prepared,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to export instance.",
            )
                .into_response()
        }
    };
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let activity = st.activity.enter();
    let logins_kept = st.home.join(crate::cli::PROXY_LOGINS_KEPT).exists();
    let task = tokio::task::spawn_blocking(move || {
        let _activity = activity;
        let mut output = Output { sender, bytes: 0 };
        let result = archive(&mut output, &path, &config, logins_kept);
        drop(snapshot);
        drop(lock);
        match result {
            Ok(()) => Some(output.bytes),
            Err(_) => {
                let _ = output
                    .sender
                    .blocking_send(Err(io::Error::other("Export interrupted")));
                None
            }
        }
    });
    tokio::spawn(async move {
        if let Ok(Some(bytes)) = task.await {
            let _ = st
                .store
                .log_audit("", "instance.export", None, Some(&bytes.to_string()))
                .await;
        }
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|chunk| (chunk, receiver))
    });
    (
        [
            ("content-type", "application/x-tar"),
            (
                "content-disposition",
                "attachment; filename=\"fetchira-export.tar\"",
            ),
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::io::Read;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn working_snapshot_is_small_exclusive_and_recovers_leftovers() {
        let _guard = crate::secrets::env_lock();
        let home = std::env::temp_dir().join(format!("export-space-{}", rand::random::<u64>()));
        let work = home.join("working");
        std::fs::create_dir_all(&work).unwrap();
        std::env::set_var("FETCHIRA_WORK_DIR", &work);
        let db = home.join("usage.db");
        let store = Store::open(db.to_str().unwrap()).await.unwrap();
        let mut st = crate::hosted::tests::test_state(store);
        st.home = home.clone();
        st.db_path = db.to_str().unwrap().into();
        st.worker = Some(crate::gateway::proxy::Worker {
            tenant: "tenant".into(),
            socket: home.join("worker.sock"),
            gateway_uid: 0,
        });
        config::save(
            &toml::from_str::<config::Config>("db_path='usage.db'").unwrap(),
            &home.join("fetchira.toml"),
        )
        .unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        sqlx::query("INSERT INTO debug_log (ts,capability,provider,label,status,latency_ms,request) VALUES ('','search','exa','exa',200,0,zeroblob(4000000))").execute(&pool).await.unwrap();
        sqlx::query("WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<4000) INSERT INTO usage(provider,label,period,used) SELECT 'exa',printf('%080d',x),'2026-11',1 FROM n").execute(&pool).await.unwrap();
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&pool)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA max_page_count={pages}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        assert!(sqlx::query("INSERT INTO debug_log (ts,capability,provider,label,status,latency_ms,request) VALUES ('','search','exa','exa',200,0,zeroblob(1000000))").execute(&pool).await.is_err());
        fn size(path: &Path) -> u64 {
            std::fs::read_dir(path)
                .unwrap()
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let metadata = entry.metadata().ok()?;
                    Some(if metadata.is_dir() {
                        size(&entry.path())
                    } else {
                        metadata.len()
                    })
                })
                .sum()
        }
        let prepared = prepare(&st, Options::default());
        tokio::pin!(prepared);
        let mut peak = 0;
        let (snapshot, path, _) = loop {
            tokio::select! {
                result = &mut prepared => break result.unwrap(),
                _ = tokio::time::sleep(Duration::from_millis(1)) => {
                    peak = peak.max(size(&work));
                }
            }
        };
        peak = peak.max(size(&work));
        assert!(peak < (pages as u64 * 4096) / 4);
        assert!(path.starts_with(&work));
        assert!(std::fs::metadata(path).unwrap().len() < (pages as u64 * 4096) / 4);
        drop(snapshot);
        let response = download(st.clone(), Options::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let conflict = download(st.clone(), Options::default()).await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(
            to_bytes(conflict.into_body(), 1024).await.unwrap(),
            "An export is already in progress."
        );
        to_bytes(response.into_body(), 10000000).await.unwrap();
        for _ in 0..100 {
            if !work.join("export-lock").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::create_dir(work.join("export-00000000000000000000000000000000")).unwrap();
        std::fs::write(
            work.join("export-00000000000000000000000000000000/usage.db"),
            b"leftover",
        )
        .unwrap();
        std::fs::create_dir(work.join("export-lock")).unwrap();
        std::fs::write(work.join("keep"), b"keep").unwrap();
        cleanup(&work).unwrap();
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 1);
        pool.close().await;
        std::env::remove_var("FETCHIRA_WORK_DIR");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn sources_reject_absolute_traversal_and_symlinks() {
        let home = std::env::temp_dir().join(format!("export-source-{}", rand::random::<u64>()));
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("usage.db"), b"db").unwrap();
        assert!(source(&home, Path::new("usage.db")).is_ok());
        assert!(source(&home, &home.join("usage.db")).is_err());
        assert!(source(&home, Path::new("../usage.db")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join("usage.db"), home.join("fetchira.toml")).unwrap();
            assert!(source(&home, Path::new("fetchira.toml")).is_err());
            std::os::unix::fs::symlink(&home, home.join("linked")).unwrap();
            assert!(source(&home, Path::new("linked/usage.db")).is_err());
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn portable_archive_sanitizes_secrets_and_removes_snapshot() {
        let _guard = crate::secrets::env_lock();
        std::env::set_var("FETCHIRA_MASTER_KEY", "export-test-master");
        let home = std::env::temp_dir().join(format!("export-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&home).unwrap();
        let db = home.join("usage.db");
        let store = Store::open(db.to_str().unwrap()).await.unwrap();
        let mut st = crate::hosted::tests::test_state(store);
        st.home = home.clone();
        st.db_path = db.to_str().unwrap().into();
        let mut cfg: config::Config = toml::from_str("[[account]]\nprovider='exa'\nlabel='exa'\napi_key='provider-secret'\nproxy='http://user:proxy-secret@example.com'\n[remote]\nendpoint='https://gateway.example'\napi_key='gateway-secret'").unwrap();
        cfg.remote = config::RemoteConfig::default();
        config::protect_hosted_secrets(&mut cfg).unwrap();
        config::save(&cfg, &home.join("fetchira.toml")).unwrap();
        let config_path = home.join("fetchira.toml");
        let text = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "{text}\n[remote]\nendpoint='https://gateway.example'\napi_key='gateway-secret'\n"
            ),
        )
        .unwrap();
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        sqlx::query("INSERT INTO admin_session VALUES ('session-secret', '', '')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO usage (provider,label,period,used) VALUES ('exa','exa','2026-11',7)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO debug_log (ts,capability,provider,label,status,latency_ms,request) VALUES ('','search','exa','exa',200,0,'debug-secret')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO api_key (id,name,secret_hash,created_at) VALUES ('key','key','key-hash-secret','')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO web_session (label,provider,cookies,updated) VALUES ('web','exa','cookie-secret','')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO research_job(id,api_key_id,provider,status,created_at,result) VALUES ('research','key','exa','completed',0,'stored research result')").execute(&pool).await.unwrap();
        let mut expected = vec!["fetchira.toml", "usage.db"];
        for include in [false, true] {
            if include {
                std::fs::write(home.join("proxy-logins-kept"), "").unwrap();
                expected.insert(1, "proxy-logins-kept");
            }
            let response = download(
                st.clone(),
                Options {
                    include_credentials: include,
                },
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["referrer-policy"], "no-referrer");
            assert!(response.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("attachment;"));
            let bytes = to_bytes(response.into_body(), 10000000).await.unwrap();
            assert!(!bytes
                .windows(b"session-secret".len())
                .any(|v| v == b"session-secret"));
            for secret in ["debug-secret", "key-hash-secret", "cookie-secret"] {
                assert!(!bytes.windows(secret.len()).any(|v| v == secret.as_bytes()));
            }
            let mut archive = tar::Archive::new(bytes.as_ref());
            let mut names = Vec::new();
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_str().unwrap().to_string();
                names.push(name.clone());
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                if name == "fetchira.toml" {
                    let text = String::from_utf8(content).unwrap();
                    assert_eq!(text.contains("provider-secret"), include);
                    assert_eq!(text.contains("proxy-secret"), include);
                    assert!(!text.contains("enc:") && !text.contains("gateway-secret"));
                } else if name == "usage.db" {
                    let restored = home.join("restored.db");
                    std::fs::write(&restored, content).unwrap();
                    let restored_pool =
                        sqlx::SqlitePool::connect(&format!("sqlite://{}", restored.display()))
                            .await
                            .unwrap();
                    let count: i64 = sqlx::query_scalar("SELECT used FROM usage")
                        .fetch_one(&restored_pool)
                        .await
                        .unwrap();
                    assert_eq!(count, 7);
                    let result: String =
                        sqlx::query_scalar("SELECT result FROM research_job WHERE id='research'")
                            .fetch_one(&restored_pool)
                            .await
                            .unwrap();
                    assert_eq!(result, "stored research result");
                    for table in [
                        "admin_session",
                        "api_key",
                        "oauth_token",
                        "web_session",
                        "debug_log",
                    ] {
                        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='{table}'"
                        )))
                        .fetch_one(&restored_pool)
                        .await
                        .unwrap();
                        assert_eq!(count, 0);
                    }
                    restored_pool.close().await;
                    std::fs::remove_file(restored).unwrap();
                }
            }
            assert_eq!(names, expected);
            assert!(!std::fs::read_dir(&home).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("export-")));
        }
        let response = download(st.clone(), Options::default()).await;
        drop(response);
        for _ in 0..100 {
            if !std::fs::read_dir(&home).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("export-")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!std::fs::read_dir(&home).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("export-")));
        st.db_path = home.join("missing.db").to_str().unwrap().into();
        assert_eq!(
            download(st, Options::default()).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(!std::fs::read_dir(&home).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("export-")));
        pool.close().await;
        std::fs::remove_dir_all(home).unwrap();
        std::env::remove_var("FETCHIRA_MASTER_KEY");
    }
}

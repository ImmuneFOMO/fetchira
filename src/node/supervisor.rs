use super::runtime::{inactive, Settings};
use anyhow::{ensure, Result};
use std::{
    collections::{HashMap, HashSet},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
struct Active {
    running: HashSet<String>,
    starting: HashSet<String>,
}

impl Active {
    fn reserve(&mut self, settings: &Settings, id: &str, cap: usize) -> Result<bool> {
        settings.record(id)?;
        if !self.running.contains(id) && self.running.union(&self.starting).count() >= cap {
            return Ok(false);
        }
        self.starting.insert(id.to_string());
        self.running.insert(id.to_string());
        Ok(true)
    }
}

pub async fn command(args: Vec<String>) -> Result<()> {
    ensure!(args.len() == 1, "usage: node-supervise CONFIG");
    let settings =
        Arc::new(tokio::task::spawn_blocking(move || Settings::load(Path::new(&args[0]))).await??);
    let socket = std::env::var("FETCHIRA_SUPERVISOR_SOCKET")?;
    use std::os::unix::fs::MetadataExt;
    let parent = std::fs::symlink_metadata(
        Path::new(&socket)
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid socket"))?,
    )?;
    ensure!(
        parent.is_dir() && parent.uid() == 0 && parent.mode() & 0o022 == 0,
        "unsafe control directory"
    );
    let cap = match std::env::var("FETCHIRA_ACTIVE_CAP") {
        Ok(value) => value.parse::<usize>()?.min(20),
        Err(_) => default_cap(&std::fs::read_to_string("/proc/meminfo")?)?,
    };
    if Path::new(&socket).exists() {
        ensure!(
            tokio::net::UnixStream::connect(&socket).await.is_err(),
            "supervisor already running"
        );
        std::fs::remove_file(&socket)?;
    }
    let listener = tokio::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
    let initial = settings.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        for entry in std::fs::read_dir(&initial.data_root)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if crate::gateway::proxy::valid_tenant(&id)
                && entry.path().join("tenant.json").is_file()
            {
                initial.stop(&id)?;
            }
        }
        Ok(())
    })
    .await??;
    let gates = Arc::new(tokio::sync::Mutex::new(HashMap::<
        String,
        Arc<tokio::sync::Mutex<()>>,
    >::new()));
    let active = Arc::new(tokio::sync::Mutex::new(Active::default()));
    {
        let settings = settings.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let policy = settings.clone();
                if !matches!(
                    tokio::task::spawn_blocking(move || policy.ensure_policy()).await,
                    Ok(Ok(()))
                ) {
                    eprintln!("tenant firewall reconciliation failed");
                }
            }
        });
    }
    {
        let (settings, active, gates) = (settings.clone(), active.clone(), gates.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let tenants: Vec<_> = active.lock().await.running.iter().cloned().collect();
                let mut probes = tokio::task::JoinSet::new();
                for id in tenants {
                    let gate = gates.lock().await.entry(id.clone()).or_default().clone();
                    let Ok(gate) = gate.try_lock_owned() else {
                        continue;
                    };
                    let (settings, active) = (settings.clone(), active.clone());
                    probes.spawn(async move {
                        let tenant = id.clone();
                        let result =
                            tokio::task::spawn_blocking(move || settings.reconcile_status(&tenant))
                                .await;
                        if matches!(result, Ok(Ok(ref status)) if inactive(status)) {
                            active.lock().await.running.remove(&id);
                        }
                        drop(gate);
                    });
                }
                while probes.join_next().await.is_some() {}
            }
        });
    }
    let starts = Arc::new(tokio::sync::Semaphore::new(2));
    let clients = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let permit = clients.clone().acquire_owned().await?;
        let (mut stream, _) = listener.accept().await?;
        if stream.peer_cred()?.uid() != settings.gateway_uid {
            continue;
        }
        let (settings, active, starts, gates) = (
            settings.clone(),
            active.clone(),
            starts.clone(),
            gates.clone(),
        );
        tokio::spawn(async move {
            let _permit = permit;
            let result = async {
                let mut input = String::new();
                let mut reader = BufReader::new(&mut stream);
                use tokio::io::AsyncReadExt;
                let mut bounded = (&mut reader).take(128);
                let count =
                    tokio::time::timeout(Duration::from_secs(2), bounded.read_line(&mut input))
                        .await??;
                ensure!(count > 0 && input.ends_with('\n'), "invalid command");
                let words: Vec<_> = input.trim_end_matches('\n').split(' ').collect();
                ensure!(
                    words.len() == 2 && crate::gateway::proxy::valid_tenant(words[1]),
                    "invalid command"
                );
                let (op, id) = (words[0], words[1].to_string());
                ensure!(
                    matches!(
                        op,
                        "start"
                            | "start-export"
                            | "stop"
                            | "status"
                            | "create-personal"
                            | "create-team"
                            | "resume-personal"
                            | "resume-team"
                            | "delete"
                            | "unfence"
                    ),
                    "invalid command"
                );
                let gate = gates.lock().await.entry(id.clone()).or_default().clone();
                let _gate = gate.lock().await;
                if matches!(op, "start" | "start-export" | "stop" | "status") {
                    let (probe, tenant) = (settings.clone(), id.clone());
                    tokio::task::spawn_blocking(move || probe.record(&tenant)).await??;
                }
                let _start = if matches!(op, "start" | "start-export") {
                    Some(starts.acquire().await?)
                } else {
                    None
                };
                if !matches!(op, "start" | "start-export" | "stop" | "status") {
                    ensure!(
                        id.len() == 32
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                        "invalid tenant ID"
                    );
                    let operation = op.to_string();
                    let tenant = id.clone();
                    let reply = tokio::task::spawn_blocking(move || {
                        super::control_runtime::execute(&settings, &operation, &tenant)
                    })
                    .await??;
                    if op == "delete" {
                        active.lock().await.running.remove(&id);
                    }
                    return Ok(reply);
                }
                let probe = settings.clone();
                let tenant = id.clone();
                let status = tokio::task::spawn_blocking(move || probe.status(&tenant)).await?;
                let running = status.as_ref().map_or(true, |s| !inactive(s));
                let mut state = active.lock().await;
                if running {
                    state.running.insert(id.clone());
                } else {
                    state.running.remove(&id);
                }
                if matches!(op, "start" | "start-export") {
                    status?;
                }
                if matches!(op, "start" | "start-export") && !state.reserve(&settings, &id, cap)? {
                    return Ok::<_, anyhow::Error>("capacity".to_string());
                }
                drop(state);
                let operation = op.to_string();
                let tenant = id.clone();
                let probe = settings.clone();
                let result = tokio::task::spawn_blocking(move || match operation.as_str() {
                    "start" | "start-export" => settings
                        .start_mode(&tenant, operation == "start-export")
                        .map(|()| "running".to_string()),
                    "stop" => settings.stop(&tenant).map(|()| "stopped".to_string()),
                    _ => settings.status(&tenant),
                })
                .await?;
                let tenant = id.clone();
                let status = tokio::task::spawn_blocking(move || probe.status(&tenant)).await?;
                let mut state = active.lock().await;
                state.starting.remove(&id);
                if status.is_ok_and(|s| inactive(&s)) {
                    state.running.remove(&id);
                } else {
                    state.running.insert(id.clone());
                }
                let result = result?;
                if matches!(op, "start" | "start-export") {
                    state.running.insert(id);
                } else if op == "stop" {
                    state.running.remove(&id);
                }
                Ok(result)
            }
            .await;
            let reply = match result {
                Ok(reply) => reply,
                _ => "error".to_string(),
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                stream.write_all(format!("{reply}\n").as_bytes()),
            )
            .await;
        });
    }
}

fn default_cap(meminfo: &str) -> Result<usize> {
    let kb: usize = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|s| s.split_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("missing MemTotal"))?
        .parse()?;
    Ok((kb.saturating_sub(3 * 1024 * 1024) / (256 * 1024)).min(20))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unprovisioned_tenants_do_not_reserve_capacity() {
        let root =
            std::env::temp_dir().join(format!("supervisor-capacity-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "data_root": root, "socket_root": "/run/sockets", "key_root": "/run/keys",
            "image": "unused", "resolver": "1.1.1.1", "denylist": [],
            "gateway_uid": 1000, "subuid_start": 1000000, "slots": 50,
            "public_url": "https://mcp.fetchira.dev", "podman_root": "/data/store",
            "podman_runroot": "/run/store"
        }))
        .unwrap();
        let mut active = Active::default();
        for id in ["missing", "deleted", "unknown"] {
            assert!(active.reserve(&settings, id, 1).is_err());
            assert!(settings.status(id).is_err());
            assert!(settings.stop(id).is_err());
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::write(
            root.join(".allocation.json"),
            br#"{"start":1000000,"slot_size":65536,"slots":50}"#,
        )
        .unwrap();
        std::fs::create_dir(root.join("tenant")).unwrap();
        std::fs::write(
            root.join("tenant/tenant.json"),
            br#"{"slot":0,"plan":"personal"}"#,
        )
        .unwrap();
        assert!(active.reserve(&settings, "tenant", 1).unwrap());
        assert_eq!(active.running.len(), 1);
        assert_eq!(active.starting.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn memory_reserve_and_ceiling() {
        assert_eq!(default_cap("MemTotal: 8388608 kB\n").unwrap(), 20);
        assert_eq!(default_cap("MemTotal: 4194304 kB\n").unwrap(), 4);
        assert_eq!(default_cap("MemTotal: 2097152 kB\n").unwrap(), 0);
        assert!(default_cap("MemFree: 1 kB\n").is_err());
    }
}

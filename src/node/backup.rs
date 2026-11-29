use super::{keys, runtime::Settings};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const INTERVAL: u64 = 6 * 3600;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub restic_image: String,
    pub rclone_image: String,
    pub registry: PathBuf,
    pub wrapping_key: PathBuf,
    pub wrapping_version: u32,
    pub repositories: PathBuf,
    pub identity_db: PathBuf,
    pub recovery_directory: PathBuf,
    pub recovery_certificate: PathBuf,
    pub recovery_certificate_sha256: String,
    pub openssl: PathBuf,
    pub openssl_sha256: String,
    #[serde(default)]
    pub remotes: std::collections::BTreeMap<String, Remote>,
    #[serde(default)]
    pub recovery_remote: Option<Remote>,
    #[serde(default)]
    pub remote_template: Option<Remote>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub config: PathBuf,
    pub destination: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Status {
    last_success: u64,
    bytes: u64,
}

fn now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

fn recovery_stale(last: u64, time: u64) -> bool {
    last == 0 || time.saturating_sub(last) > 86400
}

pub fn missed(last: u64, time: u64) -> u64 {
    time.saturating_sub(last) / INTERVAL
}

pub fn budget(plan: super::runtime::Plan) -> u64 {
    match plan {
        super::runtime::Plan::Personal => 2 << 30,
        super::runtime::Plan::Team => 8 << 30,
    }
}

pub fn warning(bytes: u64, limit: u64) -> bool {
    u128::from(bytes) * 5 >= u128::from(limit) * 4
}

pub fn retention() -> Vec<String> {
    [
        "forget",
        "--group-by=",
        "--keep-within=2d",
        "--keep-within-daily=30d",
        "--prune",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn marker(settings: &Settings, id: &str) -> Result<PathBuf> {
    ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant ID");
    Ok(settings.data_root.join(format!(".fenced-{id}")))
}

pub fn ensure_unfenced(settings: &Settings, id: &str) -> Result<()> {
    ensure!(
        !marker(settings, id)?.try_exists()? && !backup_marker(settings, id)?.try_exists()?,
        "tenant fenced"
    );
    Ok(())
}

fn backup_marker(settings: &Settings, id: &str) -> Result<PathBuf> {
    marker(settings, id)?;
    Ok(settings.data_root.join(format!(".backup-fenced-{id}")))
}

fn write_fence(settings: &Settings, path: &Path) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(b"reconciliation required\n")?;
    file.sync_all()?;
    std::fs::File::open(&settings.data_root)?.sync_all()?;
    Ok(())
}

pub fn fence(settings: &Settings, id: &str) -> Result<()> {
    write_fence(settings, &marker(settings, id)?)
}

pub(super) fn backup_fence(settings: &Settings, id: &str) -> Result<()> {
    write_fence(settings, &backup_marker(settings, id)?)
}

fn remove_fence(settings: &Settings, path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => std::fs::File::open(&settings.data_root)?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub(super) fn operation_lock(settings: &Settings, id: &str) -> Result<std::fs::File> {
    marker(settings, id)?;
    file_lock(
        &settings
            .data_root
            .join(format!(".backup-operation-{id}.lock")),
        false,
    )
}

fn file_lock(path: &Path, nonblocking: bool) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(
        unsafe {
            libc::flock(
                file.as_raw_fd(),
                libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 },
            )
        } == 0,
        "backup lock failed"
    );
    Ok(file)
}

fn remove_helper(settings: &Settings, name: &str, label: &str) -> Result<()> {
    let names = run(settings.podman().args([
        "ps",
        "--all",
        "--format={{.Names}}",
        &format!("--filter=name=^{name}$"),
    ]))?;
    if !String::from_utf8(names)?.lines().any(|line| line == name) {
        return Ok(());
    }
    let output = run(settings.podman().args([
        "inspect",
        "--format",
        "{{ index .Config.Labels \"fetchira.backup\" }}",
        name,
    ]))?;
    ensure!(
        String::from_utf8(output)?.trim() == label,
        "unexpected backup helper"
    );
    run(settings.podman().args(["rm", "--force", name]))?;
    Ok(())
}

pub(super) fn reconcile_backup(settings: &Settings, id: &str) -> Result<()> {
    let _tenant = settings.tenant_lock(id)?;
    settings.record(id)?;
    remove_helper(settings, &format!("fetchira.backup-{id}"), id)?;
    let stage = settings.data_root.join(id).join("backup-stage");
    if stage.try_exists()? {
        Config::helper(settings, id, &stage, "clear")?;
        std::fs::remove_dir(&stage)?;
    }
    for name in [format!(".backup-{id}"), format!(".backup-storage-{id}")] {
        match std::fs::remove_file(settings.key_root.join(name)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    remove_fence(settings, &backup_marker(settings, id)?)
}

pub(super) fn reconcile(settings: &Settings, id: &str) -> Result<()> {
    marker(settings, id)?;
    let _operation = file_lock(
        &settings
            .data_root
            .join(format!(".backup-operation-{id}.lock")),
        true,
    )?;
    reconcile_backup(settings, id)
}

pub fn unfence(settings: &Settings, id: &str) -> Result<()> {
    let _operation = operation_lock(settings, id)?;
    reconcile_backup(settings, id)?;
    let _tenant = settings.tenant_lock(id)?;
    let _lock = settings.lock()?;
    settings.record(id)?;
    remove_fence(settings, &marker(settings, id)?)
}

fn private_file(path: &Path) -> Result<()> {
    let m = std::fs::symlink_metadata(path)?;
    ensure!(
        m.is_file() && m.uid() == 0 && m.mode() & 0o077 == 0,
        "unsafe backup configuration"
    );
    Ok(())
}

fn directory(path: &Path) -> Result<()> {
    let m = std::fs::symlink_metadata(path)?;
    ensure!(
        path.is_absolute()
            && path.canonicalize()? == path
            && m.is_dir()
            && m.uid() == 0
            && m.mode() & 0o077 == 0,
        "unsafe backup directory"
    );
    Ok(())
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().context("backup tool unavailable")?;
    let stdout = child.stdout.take().context("backup output unavailable")?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        stdout
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let started = Instant::now();
    let success = loop {
        if let Some(status) = child.try_wait()? {
            break status.success();
        }
        if started.elapsed() > Duration::from_secs(3600) {
            child.kill()?;
            child.wait()?;
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("backup output failed"))??;
    ensure!(success, "backup tool failed");
    Ok(bytes)
}

fn create_directory(path: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    ensure!(
        unsafe { libc::chown(path.as_ptr(), uid, uid) } == 0,
        "backup ownership failed"
    );
    Ok(())
}

pub fn container_args(
    settings: &Settings,
    id: &str,
    slot: u32,
    image: &str,
) -> Result<Vec<String>> {
    ensure!(
        crate::gateway::proxy::valid_tenant(id)
            && slot < settings.slots
            && super::runtime::valid_image(image),
        "invalid backup container"
    );
    let base = settings.subuid_start + slot * 65536;
    Ok(vec![
        "run".into(),
        "--rm".into(),
        format!("--name=fetchira.backup-{id}"),
        format!("--label=fetchira.backup={id}"),
        "--pull=never".into(),
        "--timeout=3500".into(),
        "--stop-timeout=10".into(),
        "--runtime=crun".into(),
        "--network=none".into(),
        "--user=10001:10001".into(),
        format!("--uidmap=0:{base}:65536"),
        format!("--gidmap=0:{base}:65536"),
        "--read-only".into(),
        "--cap-drop=ALL".into(),
        "--security-opt=no-new-privileges".into(),
        format!(
            "--security-opt=seccomp={}",
            settings.seccomp_path().display()
        ),
        "--pids-limit=64".into(),
        "--memory=256m".into(),
        "--cpus=1".into(),
        "--ulimit=core=0:0".into(),
        "--log-driver=none".into(),
        // restic keeps several pack files of up to 24 MiB each in /tmp.
        "--tmpfs=/tmp:rw,size=128m,nosuid,nodev,noexec,mode=1777".into(),
    ])
}

fn mount(command: &mut Command, source: &Path, target: &str, writable: bool) -> Result<()> {
    ensure!(
        !source.to_string_lossy().contains([',', ':', '\n']),
        "invalid backup mount"
    );
    command.arg("--volume").arg(format!(
        "{}:{target}:{},nodev,nosuid,noexec",
        source.display(),
        if writable { "rw" } else { "ro" }
    ));
    Ok(())
}

struct Password(PathBuf);
impl Drop for Password {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn destinations_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|tail| tail.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|tail| tail.starts_with('/'))
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        private_file(path)?;
        let config: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        ensure!(
            super::runtime::valid_image(&config.restic_image)
                && super::runtime::valid_image(&config.rclone_image),
            "backup tools need digest pins"
        );
        for path in [
            &config.registry,
            &config.wrapping_key,
            &config.recovery_certificate,
        ] {
            if path.exists() {
                private_file(path)?;
            }
        }
        for path in [&config.repositories, &config.recovery_directory] {
            directory(path)?;
        }
        config.validate_remotes()?;
        Ok(config)
    }

    fn password(&self, settings: &Settings, id: &str, uid: u32) -> Result<Password> {
        let registry = keys::Registry::load(&self.registry)?;
        let bytes = zeroize::Zeroizing::new(std::fs::read(&self.wrapping_key)?);
        ensure!(bytes.len() == 32, "invalid wrapping key");
        let mut wrapping = keys::random_key();
        wrapping.copy_from_slice(&bytes);
        let record = registry
            .tenants
            .get(id)
            .context("tenant backup key unavailable")?;
        let key =
            record
                .backup
                .unwrap(id, keys::Purpose::Backup, self.wrapping_version, &wrapping)?;
        let path = settings.key_root.join(format!(".backup-{id}"));
        if path.try_exists()? {
            std::fs::remove_file(&path)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o400)
            .open(&path)?;
        let password = Password(path);
        file.write_all(keys::encode_key(&key).as_bytes())?;
        let name = std::ffi::CString::new(password.0.as_os_str().as_encoded_bytes())?;
        ensure!(
            unsafe { libc::chown(name.as_ptr(), uid, uid) } == 0,
            "backup key ownership failed"
        );
        Ok(password)
    }

    fn tool(
        &self,
        settings: &Settings,
        id: &str,
        stage: &Path,
        password: &Password,
    ) -> Result<Command> {
        let tenant = settings.record(id)?;
        let mut command = settings.podman();
        command.args(container_args(
            settings,
            id,
            tenant.slot,
            &self.restic_image,
        )?);
        mount(
            &mut command,
            &self.repositories.join(id),
            "/repository",
            true,
        )?;
        mount(&mut command, stage, "/snapshot", true)?;
        mount(&mut command, &password.0, "/run/password", false)?;
        command
            .args([
                "--env=RESTIC_PASSWORD_FILE=/run/password",
                "--env=RESTIC_REPOSITORY=/repository",
                "--entrypoint=restic",
            ])
            .arg(&self.restic_image)
            .arg("--no-cache");
        Ok(command)
    }

    fn helper(settings: &Settings, id: &str, stage: &Path, action: &str) -> Result<Vec<u8>> {
        let tenant = settings.record(id)?;
        let mut command = settings.podman();
        command.args(container_args(settings, id, tenant.slot, &settings.image)?);
        // Opening a WAL database may create -shm; the worker is already stopped.
        mount(
            &mut command,
            &settings.data_root.join(id).join("live"),
            "/data",
            action == "snapshot",
        )?;
        mount(&mut command, stage, "/stage", true)?;
        command
            .args(["--entrypoint=/usr/local/bin/fetchira"])
            .arg(&settings.image)
            .args(["node-backup", "worker", action]);
        run(&mut command)
    }

    fn status_path(settings: &Settings, id: &str) -> PathBuf {
        settings.data_root.join(format!(".backup-status-{id}.json"))
    }

    pub(super) fn validate_remotes(&self) -> Result<()> {
        let valid = |destination: &str| {
            destination.starts_with("b2:")
                && destination.len() > 3
                && !destination.contains(['\n', '\r'])
                && destination[3..]
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
        };
        if let Some(template) = &self.remote_template {
            ensure!(valid(&template.destination), "invalid backup destination");
            ensure!(
                template.destination.split('/').any(|part| part == "{id}")
                    && template
                        .destination
                        .split('/')
                        .all(|part| !part.contains("{id}") || part == "{id}"),
                "backup template requires a tenant path component"
            );
        }
        for (id, remote) in &self.remotes {
            ensure!(
                crate::gateway::proxy::valid_tenant(id) && valid(&remote.destination),
                "invalid backup destination"
            );
            for (other, destination) in &self.remotes {
                ensure!(
                    id == other
                        || !destinations_overlap(&remote.destination, &destination.destination),
                    "overlapping backup destinations"
                );
            }
            if let Some(template) = &self.remote_template {
                let mut tenant = None;
                let mut overlaps = true;
                for (pattern, part) in template
                    .destination
                    .split('/')
                    .zip(remote.destination.split('/'))
                {
                    if pattern == "{id}" {
                        if !crate::gateway::proxy::valid_tenant(part)
                            || tenant.is_some_and(|id| id != part)
                        {
                            overlaps = false;
                            break;
                        }
                        tenant = Some(part);
                    } else if pattern != part {
                        overlaps = false;
                        break;
                    }
                }
                ensure!(
                    !overlaps || tenant.is_some_and(|id| self.remotes.contains_key(id)),
                    "overlapping backup destinations"
                );
            }
        }
        Ok(())
    }

    fn tenant_remote(&self, id: &str) -> Result<Option<Remote>> {
        self.validate_remotes()?;
        Ok(self.remotes.get(id).cloned().or_else(|| {
            self.remote_template.as_ref().map(|remote| Remote {
                config: remote.config.clone(),
                destination: remote.destination.replace("{id}", id),
            })
        }))
    }

    fn remote(&self, settings: &Settings, id: &str, action: &str) -> Result<()> {
        let Some(remote) = self.tenant_remote(id)? else {
            ensure!(
                matches!(action, "download" | "purge"),
                "tenant backup remote missing"
            );
            return Ok(());
        };
        ensure!(
            remote.destination.starts_with("b2:")
                && !remote.destination.contains(['\n', '\r'])
                && remote.destination.len() > 3,
            "invalid backup destination"
        );
        private_file(&remote.config)?;
        let tenant = settings.record(id)?;
        let uid = settings.subuid_start + tenant.slot * 65536 + 10001;
        let path = settings.key_root.join(format!(".backup-storage-{id}"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&path)?;
        let secret = Password(path);
        file.write_all(&zeroize::Zeroizing::new(std::fs::read(&remote.config)?))?;
        let path = std::ffi::CString::new(secret.0.as_os_str().as_encoded_bytes())?;
        ensure!(
            unsafe { libc::chown(path.as_ptr(), uid, uid) } == 0,
            "storage key ownership failed"
        );
        settings.ensure_network(tenant.slot)?;
        settings.policy()?;
        let invoke = |args: Vec<String>| -> Result<Vec<u8>> {
            let mut command = settings.podman();
            let flags = container_args(settings, id, tenant.slot, &self.rclone_image)?;
            command.args(flags.into_iter().filter(|s| s != "--network=none"));
            command.arg(format!("--network=fetchira-net-{}", tenant.slot));
            mount(&mut command, &secret.0, "/run/rclone.conf", false)?;
            let repository = self.repositories.join(id);
            if repository.exists() {
                mount(&mut command, &repository, "/repository", true)?;
            }
            command
                .arg("--entrypoint=rclone")
                .arg(&self.rclone_image)
                .args(["--config=/run/rclone.conf", "--b2-hard-delete"])
                .args(args);
            run(&mut command)
        };
        match action {
            "check-empty" => {
                let bytes = invoke(vec![
                    "size".into(),
                    "--json".into(),
                    "--b2-versions".into(),
                    remote.destination.clone(),
                ])?;
                let size: serde_json::Value = serde_json::from_slice(&bytes)?;
                ensure!(size["count"].as_u64() == Some(0), "remote backup exists; restore or copy the remote repository before initializing");
            }
            "upload" => {
                invoke(vec![
                    "sync".into(),
                    "/repository".into(),
                    remote.destination.clone(),
                ])?;
                invoke(vec![
                    "backend".into(),
                    "cleanup-hidden".into(),
                    remote.destination.clone(),
                ])?;
            }
            "download" => {
                invoke(vec![
                    "sync".into(),
                    remote.destination.clone(),
                    "/repository".into(),
                ])?;
            }
            "purge" => {
                invoke(vec!["delete".into(), remote.destination.clone()])?;
                invoke(vec![
                    "backend".into(),
                    "cleanup-hidden".into(),
                    remote.destination.clone(),
                ])?;
                invoke(vec![
                    "backend".into(),
                    "cleanup".into(),
                    remote.destination.clone(),
                    "-o=max-age=0s".into(),
                ])?;
                let bytes = invoke(vec![
                    "size".into(),
                    "--json".into(),
                    "--b2-versions".into(),
                    remote.destination.clone(),
                ])?;
                let size: serde_json::Value = serde_json::from_slice(&bytes)?;
                ensure!(size["count"].as_u64() == Some(0), "backup purge incomplete");
            }
            _ => anyhow::bail!("invalid storage action"),
        }
        Ok(())
    }

    pub fn backup(&self, settings: &Settings, id: &str) -> Result<()> {
        let started = Instant::now();
        let _operation = operation_lock(settings, id)?;
        reconcile_backup(settings, id)?;
        ensure!(
            self.tenant_remote(id)?.is_some(),
            "tenant backup remote missing"
        );
        ensure_unfenced(settings, id)?;
        let tenant = settings.record(id)?;
        let uid = settings.subuid_start + tenant.slot * 65536 + 10001;
        let stage = settings.data_root.join(id).join("backup-stage");
        let password = self.password(settings, id, uid)?;
        create_directory(&stage, uid)?;
        let mut fenced = false;
        let result = (|| -> Result<()> {
            super::runtime::quota(&stage, 10001 + tenant.slot * 2, tenant.plan.bytes())?;
            let estimate: (u64, u64) =
                serde_json::from_slice(&Self::helper(settings, id, &stage, "estimate")?)?;
            let available = super::runtime::quota_available(&stage, 10001 + tenant.slot * 2)?;
            ensure!(
                estimate.0 <= available.0 && estimate.1 <= available.1,
                "insufficient working quota for snapshot"
            );
            settings.fence_and_stop(id, &mut fenced)?;
            Self::helper(settings, id, &stage, "snapshot")?;
            Ok(())
        })();
        if result.is_err() {
            reconcile_backup(settings, id)?;
            return result;
        }
        if fenced {
            let _tenant = settings.tenant_lock(id)?;
            remove_fence(settings, &backup_marker(settings, id)?)?;
        }
        let result = (|| -> Result<()> {
            let repository = self.repositories.join(id);
            if !repository.exists() {
                self.remote(settings, id, "check-empty")?;
                create_directory(&repository, uid)?;
                run(self.tool(settings, id, &stage, &password)?.arg("init"))?;
            }
            run(self.tool(settings, id, &stage, &password)?.args([
                "backup",
                "--host=node",
                "/snapshot",
            ]))?;
            run(self
                .tool(settings, id, &stage, &password)?
                .args(retention()))?;
            let mut size = settings.podman();
            size.args(container_args(
                settings,
                id,
                tenant.slot,
                &self.rclone_image,
            )?);
            mount(&mut size, &repository, "/repository", false)?;
            size.arg("--entrypoint=rclone")
                .arg(&self.rclone_image)
                .args(["size", "/repository", "--json"]);
            let stats: serde_json::Value = serde_json::from_slice(&run(&mut size)?)?;
            let bytes = stats["bytes"].as_u64().context("backup size unavailable")?;
            self.remote(settings, id, "upload")?;
            let status = Status {
                last_success: now(),
                bytes,
            };
            crate::config::write_atomic(
                &Self::status_path(settings, id),
                &serde_json::to_string(&status)?,
                true,
            )?;
            println!(
                "{}",
                serde_json::json!({"tenant":id,"action":"backup","status":if warning(bytes,budget(tenant.plan)){"budget_warning"}else{"ok"},"bytes":bytes,"duration_ms":started.elapsed().as_millis()})
            );
            Ok(())
        })();
        let cleanup = Self::helper(settings, id, &stage, "clear");
        cleanup?;
        std::fs::remove_dir(&stage)?;
        result?;
        Ok(())
    }

    pub async fn restore(&self, settings: &Settings, id: &str, snapshot: &str) -> Result<()> {
        ensure!(
            snapshot == "latest"
                || (snapshot.len() == 64 && snapshot.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid snapshot"
        );
        let _operation = operation_lock(settings, id)?;
        reconcile_backup(settings, id)?;
        let tenant = settings.record(id)?;
        let uid = settings.subuid_start + tenant.slot * 65536 + 10001;
        let stage = settings.data_root.join(id).join("restore-stage");
        let repository = self.repositories.join(id);
        if !repository.exists() {
            create_directory(&repository, uid)?;
        }
        self.remote(settings, id, "download")?;
        let password = self.password(settings, id, uid)?;
        {
            let _lock = settings.lock()?;
            fence(settings, id)?;
        }
        if settings.status(id).is_ok_and(|s| s == "running") {
            settings.stop(id)?;
        }
        if stage.try_exists()? {
            Self::helper(settings, id, &stage, "clear")?;
            std::fs::remove_dir(&stage)?;
        }
        create_directory(&stage, uid)?;
        super::runtime::quota(&stage, 10000 + tenant.slot * 2, tenant.plan.bytes())?;
        Self::helper(settings, id, &stage, "empty")?;
        run(self.tool(settings, id, &stage, &password)?.args([
            "restore",
            snapshot,
            "--target=/snapshot",
            "--verify",
        ]))?;
        Self::helper(settings, id, &stage, "validate")?;
        invalidate_identity(&self.identity_db, Some(id)).await?;
        let _lock = settings.lock()?;
        let live = settings.data_root.join(id).join("live");
        let empty = settings.data_root.join(id).join("restore-empty");
        std::fs::rename(&live, &empty)?;
        if let Err(error) = std::fs::rename(&stage, &live) {
            std::fs::rename(&empty, &live)?;
            return Err(error.into());
        }
        std::fs::remove_dir(empty)?;
        std::fs::File::open(settings.data_root.join(id))?.sync_all()?;
        Ok(())
    }

    fn upload_recovery(&self, settings: &Settings, output: Option<&Path>) -> Result<()> {
        let Some(remote) = &self.recovery_remote else {
            return Ok(());
        };
        ensure!(
            remote.destination.starts_with("b2:") && remote.destination.len() > 3,
            "invalid recovery destination"
        );
        private_file(&remote.config)?;
        let uid = settings.subuid_start + 10001;
        let secret = Password(settings.key_root.join(".recovery-storage"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&secret.0)?;
        file.write_all(&zeroize::Zeroizing::new(std::fs::read(&remote.config)?))?;
        let ciphertext = if let Some(output) = output {
            let ciphertext = Password(self.recovery_directory.join(".upload"));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&ciphertext.0)?;
            std::io::copy(&mut std::fs::File::open(output)?, &mut file)?;
            Some(ciphertext)
        } else {
            None
        };
        for path in std::iter::once(&secret.0).chain(ciphertext.as_ref().map(|p| &p.0)) {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
            ensure!(
                unsafe { libc::chown(path.as_ptr(), uid, uid) } == 0,
                "recovery upload ownership failed"
            );
        }
        let invoke = |args: Vec<String>| -> Result<()> {
            let mut command = settings.podman();
            command.args(
                container_args(settings, "recovery", 0, &self.rclone_image)?
                    .into_iter()
                    .filter(|s| {
                        s != "--network=none"
                            && !s.starts_with("--name=")
                            && !s.starts_with("--label=")
                    }),
            );
            command.args([
                "--name=fetchira.recovery",
                "--label=fetchira.backup=recovery",
            ]);
            command.arg("--network=host");
            mount(&mut command, &secret.0, "/run/rclone.conf", false)?;
            if let Some(ciphertext) = &ciphertext {
                mount(&mut command, &ciphertext.0, "/archive", false)?;
            }
            command
                .arg("--entrypoint=rclone")
                .arg(&self.rclone_image)
                .args(["--config=/run/rclone.conf", "--b2-hard-delete"])
                .args(args);
            run(&mut command)?;
            Ok(())
        };
        if let Some(output) = output {
            let name = output
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid archive name")?;
            invoke(vec![
                "copyto".into(),
                "/archive".into(),
                format!("{}/{name}", remote.destination),
            ])?;
        }
        invoke(vec![
            "delete".into(),
            remote.destination.clone(),
            "--min-age=696h".into(),
        ])?;
        invoke(vec![
            "backend".into(),
            "cleanup-hidden".into(),
            remote.destination.clone(),
        ])?;
        Ok(())
    }

    fn expire_archives(&self, settings: &Settings) -> Result<()> {
        for path in [
            settings.key_root.join(".recovery-storage"),
            self.recovery_directory.join(".upload"),
        ] {
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        // One day short of the 30-day promise covers the hourly cadence and upload time.
        let cutoff = now().saturating_sub(29 * 86400);
        for entry in std::fs::read_dir(&self.recovery_directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(time) = name
                .to_str()
                .and_then(|s| s.strip_prefix("recovery-"))
                .and_then(|s| s.strip_suffix(".cms"))
                .and_then(|s| s.parse::<u64>().ok())
            {
                if time <= cutoff {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
        self.upload_recovery(settings, None)?;
        Ok(())
    }

    fn expire(&self, settings: &Settings) -> Result<()> {
        let _operation = file_lock(&settings.data_root.join(".recovery-operation.lock"), false)?;
        remove_helper(settings, "fetchira.recovery", "recovery")?;
        self.expire_archives(settings)
    }

    async fn recovery(&self, settings: &Settings) -> Result<()> {
        let _operation = file_lock(&settings.data_root.join(".recovery-operation.lock"), false)?;
        remove_helper(settings, "fetchira.recovery", "recovery")?;
        self.expire_archives(settings)?;
        use sha2::{Digest, Sha256};
        let executable = std::fs::metadata(&self.openssl)?;
        ensure!(
            executable.is_file() && executable.uid() == 0 && executable.mode() & 0o022 == 0,
            "unsafe recovery encryption tool"
        );
        let digest: String = Sha256::digest(std::fs::read(&self.openssl)?)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        ensure!(
            digest == self.openssl_sha256,
            "recovery encryption tool digest mismatch"
        );
        let stage = settings
            .key_root
            .join(format!(".recovery-{:016x}", rand::random::<u64>()));
        create_directory(&stage, 0)?;
        let result = async {
            let recipient = stage.join("recipient.pem");
            std::fs::write(&recipient, std::fs::read(&self.recovery_certificate)?)?;
            std::fs::set_permissions(&recipient, std::fs::Permissions::from_mode(0o600))?;
            let certificate = run(Command::new(&self.openssl)
                .args(["x509", "-outform", "DER", "-in"])
                .arg(&recipient))?;
            let digest: String = Sha256::digest(&certificate)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            ensure!(
                digest == self.recovery_certificate_sha256,
                "recovery recipient digest mismatch"
            );

            let snapshot = crate::hosted_update::backup_db(
                &stage,
                self.identity_db.to_str().context("invalid identity path")?,
            )
            .await?;
            let archive = stage.join("recovery.tar");
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&archive)?;
            let mut builder = tar::Builder::new(file);
            builder.append_path_with_name(snapshot, "identity.db")?;
            builder.append_path_with_name(&self.registry, "registry.json")?;
            super::control::archive_recovery(&mut builder, &stage, &self.identity_db).await?;
            builder.finish()?;
            drop(builder);
            let output = self
                .recovery_directory
                .join(format!("recovery-{}.cms", now()));
            let mut command = Command::new(&self.openssl);
            command
                .args([
                    "cms",
                    "-encrypt",
                    "-binary",
                    "-aes-256-gcm",
                    "-outform",
                    "DER",
                    "-in",
                ])
                .arg(&archive)
                .arg("-out")
                .arg(&output)
                .arg(&recipient);
            run(&mut command)?;
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600))?;
            std::fs::File::open(&output)?.sync_all()?;
            self.upload_recovery(settings, Some(&output))?;
            crate::config::write_atomic(
                &self.recovery_directory.join(".last-success.json"),
                &serde_json::to_string(&now())?,
                true,
            )?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        std::fs::remove_dir_all(stage)?;
        result
    }

    async fn recover(&self, settings: &Settings, archive: &Path) -> Result<()> {
        private_file(archive)?;
        ensure!(
            !self.identity_db.exists() && !self.registry.exists(),
            "recovery requires empty gateway state"
        );
        for id in tenants(settings)? {
            fence(settings, &id)?;
        }
        let mut archive = tar::Archive::new(std::fs::File::open(archive)?);
        let mut files = std::collections::BTreeMap::new();
        for entry in archive.entries()? {
            use std::io::Read;
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            ensure!(
                matches!(name.as_str(), "identity.db" | "registry.json" | "node.db")
                    && entry.header().entry_type().is_file()
                    && !files.contains_key(&name),
                "invalid recovery archive"
            );
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            files.insert(name, bytes);
        }
        ensure!(
            files.contains_key("identity.db") && files.contains_key("registry.json"),
            "incomplete recovery archive"
        );
        super::control::restore_recovery(files.get("node.db"), &self.identity_db).await?;
        let registry: keys::Registry = serde_json::from_slice(&files["registry.json"])?;
        let bytes = zeroize::Zeroizing::new(std::fs::read(&self.wrapping_key)?);
        ensure!(bytes.len() == 32, "invalid recovery wrapping key");
        let mut wrapping = keys::random_key();
        wrapping.copy_from_slice(&bytes);
        for (id, record) in &registry.tenants {
            ensure!(
                crate::gateway::proxy::valid_tenant(id),
                "invalid recovery tenant"
            );
            record.unwrap(id, self.wrapping_version, &wrapping)?;
        }
        let stage = settings.key_root.join(".recover-identity.db");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage)?;
        file.write_all(&files["identity.db"])?;
        drop(file);
        let result = invalidate_identity(&stage, None).await;
        if let Err(error) = result {
            std::fs::remove_file(stage)?;
            return Err(error);
        }
        let pool = pool(&stage).await?;
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT tenant FROM subject WHERE tenant IS NOT NULL")
                .fetch_all(&pool)
                .await?;
        pool.close().await;
        for id in ids {
            fence(settings, &id)?;
        }
        for (destination, contents) in [
            (&self.registry, files["registry.json"].as_slice()),
            (&self.identity_db, std::fs::read(&stage)?.as_slice()),
        ] {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(destination)?;
            file.write_all(contents)?;
            file.sync_all()?;
        }
        let identity = std::ffi::CString::new(self.identity_db.as_os_str().as_encoded_bytes())?;
        ensure!(
            unsafe {
                libc::chown(
                    identity.as_ptr(),
                    settings.gateway_uid,
                    settings.gateway_uid,
                )
            } == 0,
            "identity ownership failed"
        );
        std::fs::remove_file(stage)?;
        Ok(())
    }

    pub fn purge(&self, settings: &Settings, id: &str) -> Result<()> {
        let tenant = settings.record(id)?;
        self.remote(settings, id, "purge")?;
        let path = self.repositories.join(id);
        if !path.try_exists()? {
            std::fs::File::open(&self.repositories)?.sync_all()?;
            return Ok(());
        }
        let mut command = settings.podman();
        command.args(container_args(
            settings,
            id,
            tenant.slot,
            &self.rclone_image,
        )?);
        mount(&mut command, &path, "/repository", true)?;
        command
            .arg("--entrypoint=rclone")
            .arg(&self.rclone_image)
            .args(["delete", "/repository"]);
        run(&mut command)?;
        let mut command = settings.podman();
        command.args(container_args(
            settings,
            id,
            tenant.slot,
            &self.rclone_image,
        )?);
        mount(&mut command, &path, "/repository", true)?;
        command
            .arg("--entrypoint=rclone")
            .arg(&self.rclone_image)
            .args(["rmdirs", "/repository", "--leave-root"]);
        run(&mut command)?;
        std::fs::remove_dir(path)?;
        std::fs::File::open(&self.repositories)?.sync_all()?;
        Ok(())
    }
}

async fn pool(path: &Path) -> Result<sqlx::SqlitePool> {
    Ok(sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path))
        .await?)
}

async fn integrity(pool: &sqlx::SqlitePool) -> Result<()> {
    let rows: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(pool)
        .await?;
    ensure!(rows == ["ok"], "backup integrity failed");
    Ok(())
}

async fn invalidate_identity(path: &Path, tenant: Option<&str>) -> Result<()> {
    let pool = pool(path).await?;
    integrity(&pool).await?;
    let mut tx = pool.begin().await?;
    for statement in [
        "DELETE FROM session WHERE subject IN (SELECT id FROM subject WHERE tenant=? OR ? IS NULL)",
        "DELETE FROM recovery WHERE subject IN (SELECT id FROM subject WHERE tenant=? OR ? IS NULL)",
        "DELETE FROM invitation WHERE tenant=? OR ? IS NULL",
        "DELETE FROM voucher WHERE tenant=? OR ? IS NULL",
        "UPDATE identity_grant SET revoked=1 WHERE tenant=? OR ? IS NULL",
        "UPDATE subject SET generation=generation+1 WHERE tenant=? OR ? IS NULL",
    ] { sqlx::query(statement).bind(tenant).bind(tenant).execute(&mut *tx).await?; }
    tx.commit().await?;
    pool.close().await;
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        if source == Path::new("/data")
            && matches!(
                entry.file_name().to_str(),
                Some("usage.db" | "usage.db-wal" | "usage.db-shm" | "usage.db-journal")
            )
        {
            continue;
        }
        let kind = entry.file_type()?;
        ensure!(kind.is_file() || kind.is_dir(), "unsupported backup entry");
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn snapshot_size(path: &Path) -> Result<(u64, u64)> {
    let mut size = (4096, 1);
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        ensure!(
            metadata.is_file() || metadata.is_dir(),
            "unsupported backup entry"
        );
        let child = if metadata.is_dir() {
            snapshot_size(&entry.path())?
        } else {
            (metadata.len().div_ceil(4096) * 4096, 1)
        };
        size.0 += child.0;
        size.1 += child.1;
    }
    Ok(size)
}

async fn worker(action: &str) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 10001,
        "backup helper requires tenant mapping"
    );
    let stage = Path::new("/stage");
    match action {
        "empty" => ensure!(
            std::fs::read_dir("/data")?.next().is_none(),
            "restore requires empty volume"
        ),
        "clear" => {
            for entry in std::fs::read_dir(stage)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(entry.path())?;
                } else {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
        "estimate" => {
            let (bytes, inodes) = snapshot_size(Path::new("/data"))?;
            println!(
                "{}",
                serde_json::to_string(&(bytes + (1 << 20), inodes + 16))?
            );
        }
        "snapshot" => {
            let cfg: crate::config::Config =
                toml::from_str(&std::fs::read_to_string("/data/fetchira.toml")?)?;
            ensure!(
                cfg.db_path == "usage.db",
                "backup requires standard database location"
            );
            copy_tree(Path::new("/data"), stage)?;
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename("/data/usage.db")
                        .read_only(true),
                )
                .await?;
            sqlx::query("VACUUM INTO '/stage/usage.db'")
                .execute(&pool)
                .await?;
            pool.close().await;
        }
        "validate" => {
            let restored = stage.join("snapshot");
            ensure!(restored.is_dir(), "invalid restored layout");
            reject_links(&restored)?;
            let pool = pool(&restored.join("usage.db")).await?;
            integrity(&pool).await?;
            let mut tx = pool.begin().await?;
            for statement in [
                "DELETE FROM admin_session",
                "DELETE FROM api_key",
                "DELETE FROM login_challenge",
                "DELETE FROM oauth_pending",
                "DELETE FROM oauth_grant",
                "DELETE FROM oauth_token",
                "DELETE FROM oauth_client",
            ] {
                sqlx::query(statement).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            pool.close().await;
            for entry in std::fs::read_dir(&restored)? {
                let entry = entry?;
                std::fs::rename(entry.path(), stage.join(entry.file_name()))?;
            }
            std::fs::remove_dir(restored)?;
        }
        _ => anyhow::bail!("invalid backup helper action"),
    }
    Ok(())
}

fn reject_links(path: &Path) -> Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let m = entry.metadata()?;
        ensure!(
            !entry.file_type()?.is_symlink() && (m.is_dir() || (m.is_file() && m.nlink() == 1)),
            "invalid archive entry"
        );
        if m.is_dir() {
            reject_links(&entry.path())?;
        }
    }
    Ok(())
}

fn tenants(settings: &Settings) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(&settings.data_root)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if crate::gateway::proxy::valid_tenant(&id) && entry.file_type()?.is_dir() {
            settings.record(&id)?;
            ids.push(id);
        }
    }
    Ok(ids)
}

pub async fn command(args: Vec<String>) -> Result<()> {
    if args.first().is_some_and(|s| s == "worker") {
        ensure!(args.len() == 2, "invalid backup helper");
        return worker(&args[1]).await;
    }
    ensure!(
        args.len() >= 3,
        "usage: node-backup RUNTIME CONFIG run|status|restore|purge|unfence [TENANT] [SNAPSHOT]"
    );
    let settings = Settings::load(Path::new(&args[0]))?;
    let config = Config::load(Path::new(&args[1]))?;
    if args[2] == "expire" && args.len() == 3 {
        return config.expire(&settings);
    }
    use std::os::fd::AsRawFd;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(config.repositories.join(".operations.lock"))?;
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0,
        "backup lock failed"
    );
    match args[2].as_str() {
        "run" if args.len() == 3 => {
            let mut failed = config.recovery(&settings).await.is_err();
            if failed {
                eprintln!("recovery archive failed");
            }
            for id in tenants(&settings)? {
                if config.backup(&settings, &id).is_err() {
                    eprintln!(
                        "{}",
                        serde_json::json!({"tenant":id,"action":"backup","status":"failed"})
                    );
                    failed = true;
                }
            }
            ensure!(!failed, "backup schedule failed");
            Ok(())
        }
        "recovery" if args.len() == 3 => config.recovery(&settings).await,
        "recover" if args.len() == 4 => config.recover(&settings, Path::new(&args[3])).await,
        "run" if args.len() == 4 => config.backup(&settings, &args[3]),
        "restore" if args.len() == 5 => config.restore(&settings, &args[3], &args[4]).await,
        "purge" if args.len() == 4 => config.purge(&settings, &args[3]),
        "unfence" if args.len() == 4 => unfence(&settings, &args[3]),
        "status" if args.len() == 4 => {
            let tenant = settings.record(&args[3])?;
            let status: Status = match std::fs::read(Config::status_path(&settings, &args[3])) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Status::default(),
                Err(e) => return Err(e.into()),
            };
            let recovery_last_success: u64 =
                match std::fs::read(config.recovery_directory.join(".last-success.json")) {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(e) => return Err(e.into()),
                };
            let remote_missing = config.tenant_remote(&args[3])?.is_none();
            println!(
                "{}",
                serde_json::json!({"recovery_last_success":recovery_last_success,"recovery_warning":recovery_stale(recovery_last_success, now()),"tenant":args[3],"action":"status","remote_missing":remote_missing,"status":if remote_missing{"remote_missing"}else if warning(status.bytes,budget(tenant.plan)){"budget_warning"}else if missed(status.last_success,now())>0{"missed"}else{"ok"},"bytes":status.bytes,"last_success":status.last_success,"missed":missed(status.last_success,now())})
            );
            Ok(())
        }
        _ => anyhow::bail!("invalid backup command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let config: Config = serde_json::from_value(serde_json::json!({
            "restic_image":"restic", "rclone_image":"rclone", "registry":"registry",
            "wrapping_key":"key", "wrapping_version":1, "repositories":"repositories",
            "identity_db":"identity", "recovery_directory":"recovery",
            "recovery_certificate":"certificate", "recovery_certificate_sha256":"hash",
            "openssl":"openssl", "openssl_sha256":"hash"
        }))
        .unwrap();
        config
    }

    #[test]
    fn tenant_remotes_use_template_and_allow_overrides() {
        let mut config = config();
        assert!(config.tenant_remote("tenant").unwrap().is_none());
        config.remote_template = Some(Remote {
            config: "/config".into(),
            destination: "b2:bucket/{id}".into(),
        });
        assert_eq!(
            config.tenant_remote("tenant").unwrap().unwrap().destination,
            "b2:bucket/tenant"
        );
        config.remotes.insert(
            "tenant".into(),
            Remote {
                config: "/other".into(),
                destination: "b2:other/tenant".into(),
            },
        );
        assert_eq!(
            config.tenant_remote("tenant").unwrap().unwrap().destination,
            "b2:other/tenant"
        );
        assert_eq!(
            config.tenant_remote("new").unwrap().unwrap().destination,
            "b2:bucket/new"
        );
        for destination in ["b2:bucket/shared", "b2:bucket/prefix-{id}"] {
            config.remote_template.as_mut().unwrap().destination = destination.into();
            assert!(config.validate_remotes().is_err());
            assert!(config.tenant_remote("new").is_err());
        }
        config.remote_template.as_mut().unwrap().destination = "b2:bucket/{id}/repo".into();
        for destination in [
            "b2:bucket/new/repo",
            "b2:bucket/new",
            "b2:bucket/new/repo/nested",
            "b2:bucket",
        ] {
            config.remotes.get_mut("tenant").unwrap().destination = destination.into();
            assert!(config.validate_remotes().is_err());
            assert!(config.tenant_remote("new").is_err());
        }
        config.remotes.get_mut("tenant").unwrap().destination = "b2:other/tenant".into();
        for destination in ["b2:other/tenant", "b2:other", "b2:other/tenant/nested"] {
            config.remotes.insert(
                "new".into(),
                Remote {
                    config: "/config".into(),
                    destination: destination.into(),
                },
            );
            assert!(config.validate_remotes().is_err());
            assert!(config.tenant_remote("new").is_err());
        }
        config.remotes.remove("new");
        config.remotes.get_mut("tenant").unwrap().destination = "b2:bucket/tenant/repo".into();
        assert!(config.validate_remotes().is_ok());
    }

    #[test]
    fn archive_expiry_needs_no_tenant_allocation() {
        let root = std::env::temp_dir().join(format!("archive-expiry-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let mut config = config();
        config.recovery_directory = root.clone();
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "data_root":root.join("absent"), "socket_root":"/run/sockets", "key_root":"/run/keys",
            "image":format!("api@sha256:{}", "a".repeat(64)), "resolver":"1.1.1.1", "denylist":[],
            "gateway_uid":991, "subuid_start":1000000, "slots":2, "public_url":"https://mcp.fetchira.dev",
            "podman_root":"/data/store", "podman_runroot":"/run/store"
        })).unwrap();
        let expired = root.join(format!("recovery-{}.cms", now() - 29 * 86400 - 1));
        let recent = root.join(format!("recovery-{}.cms", now()));
        let upload = root.join(".upload");
        std::fs::write(&expired, b"expired").unwrap();
        std::fs::write(&recent, b"recent").unwrap();
        std::fs::write(&upload, b"abandoned").unwrap();
        config.expire_archives(&settings).unwrap();
        assert!(!expired.exists());
        assert!(!upload.exists());
        assert!(recent.exists());
        assert!(!settings.data_root.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_operation_lock_serializes_uploads() {
        use std::os::fd::AsRawFd;
        let path = std::env::temp_dir().join(format!("recovery-lock-{}", rand::random::<u64>()));
        let first = file_lock(&path, false).unwrap();
        assert!(file_lock(&path, true).is_err());
        let second = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert_ne!(
            unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(first);
        assert_eq!(
            unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(second);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn arguments_are_mapped_and_private() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "data_root":"/data/tenants", "socket_root":"/run/sockets", "key_root":"/run/keys",
            "image":format!("api@sha256:{}", "a".repeat(64)), "resolver":"1.1.1.1", "denylist":[],
            "gateway_uid":991, "subuid_start":1000000, "slots":2, "public_url":"https://mcp.fetchira.dev",
            "podman_root":"/data/store", "podman_runroot":"/run/store"
        })).unwrap();
        let image = format!("restic@sha256:{}", "b".repeat(64));
        let args = container_args(&settings, "tenant", 1, &image).unwrap();
        assert!(args.contains(&"--uidmap=0:1065536:65536".into()));
        assert!(args.contains(&"--network=none".into()));
        assert!(args.contains(&"--name=fetchira.backup-tenant".into()));
        assert!(args.contains(&"--label=fetchira.backup=tenant".into()));
        assert!(!crate::gateway::proxy::valid_tenant(".backup-tenant"));
        assert!(!crate::gateway::proxy::valid_tenant(".recovery"));
        assert!(args.contains(&"--user=10001:10001".into()));
        assert!(args.contains(&"--log-driver=none".into()));
        assert!(container_args(&settings, "../tenant", 0, &image).is_err());
        assert!(container_args(&settings, "tenant", 2, &image).is_err());
        assert!(container_args(&settings, "tenant", 0, "restic:latest").is_err());
        assert!(!args.iter().any(|arg| arg == "sh" || arg == "-c"));
    }

    #[test]
    fn backup_fence_cleanup_preserves_restore_fence() {
        let root = std::env::temp_dir().join(format!("backup-fence-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "data_root":root, "socket_root":"/run/sockets", "key_root":"/run/keys",
            "image":format!("api@sha256:{}", "a".repeat(64)), "resolver":"1.1.1.1", "denylist":[],
            "gateway_uid":991, "subuid_start":1000000, "slots":2, "public_url":"https://mcp.fetchira.dev",
            "podman_root":"/data/store", "podman_runroot":"/run/store"
        })).unwrap();
        backup_fence(&settings, "tenant").unwrap();
        assert!(ensure_unfenced(&settings, "tenant").is_err());
        fence(&settings, "tenant").unwrap();
        remove_fence(&settings, &backup_marker(&settings, "tenant").unwrap()).unwrap();
        assert!(ensure_unfenced(&settings, "tenant").is_err());
        assert!(marker(&settings, "tenant").unwrap().exists());
        remove_fence(&settings, &marker(&settings, "tenant").unwrap()).unwrap();
        assert!(ensure_unfenced(&settings, "tenant").is_ok());
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn identity_recovery_revokes_grants_and_preserves_passkeys() {
        let path =
            std::env::temp_dir().join(format!("backup-identity-{}.db", rand::random::<u64>()));
        let identity = crate::gateway::identity::Identity::open(
            &path,
            &reqwest::Url::parse("https://example.com").unwrap(),
        )
        .await
        .unwrap();
        drop(identity);
        let pool = pool(&path).await.unwrap();
        for statement in [
            "INSERT INTO subject(id,tenant) VALUES('owner','tenant')",
            "INSERT INTO session(hash,subject,expires,uv,kind) VALUES('session','owner',9999999999,1,'passkey')",
            "INSERT INTO credential(id,subject,passkey) VALUES('passkey','owner','preserved')",
            "INSERT INTO voucher VALUES('voucher','tenant',9999999999)",
            "INSERT INTO recovery VALUES('recovery','owner')",
            "INSERT INTO identity_grant VALUES('grant','owner','tenant','resource',0,0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        pool.close().await;
        invalidate_identity(&path, Some("tenant")).await.unwrap();
        let pool = super::pool(&path).await.unwrap();
        let remaining: i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM session)+(SELECT count(*) FROM voucher)+(SELECT count(*) FROM recovery)").fetch_one(&pool).await.unwrap();
        assert_eq!(remaining, 0);
        let revoked: i64 = sqlx::query_scalar("SELECT revoked FROM identity_grant")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(revoked, 1);
        let passkeys: i64 = sqlx::query_scalar("SELECT count(*) FROM credential")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(passkeys, 1);
        pool.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn schedule_budget_and_retention() {
        assert!(!recovery_stale(100, 86500));
        assert!(recovery_stale(100, 86501));
        assert!(recovery_stale(0, 0));
        assert!(!recovery_stale(100, 0));
        assert_eq!(missed(100, 100 + INTERVAL - 1), 0);
        assert_eq!(missed(100, 100 + INTERVAL * 2), 2);
        assert_eq!(missed(100, 0), 0);
        assert_eq!(budget(super::super::runtime::Plan::Personal), 2 << 30);
        assert_eq!(budget(super::super::runtime::Plan::Team), 8 << 30);
        assert!(!warning(799, 1000));
        assert!(warning(800, 1000));
        assert_eq!(
            retention(),
            [
                "forget",
                "--group-by=",
                "--keep-within=2d",
                "--keep-within-daily=30d",
                "--prune"
            ]
        );
    }
}

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Plan {
    Personal,
    Team,
}

impl Plan {
    pub fn bytes(self) -> u64 {
        match self {
            Self::Personal => 512 << 20,
            Self::Team => 2 << 30,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub data_root: PathBuf,
    pub socket_root: PathBuf,
    pub key_root: PathBuf,
    pub image: String,
    pub resolver: Ipv4Addr,
    pub denylist: Vec<std::net::IpAddr>,
    pub gateway_uid: u32,
    pub subuid_start: u32,
    pub slots: u32,
    pub public_url: String,
    pub podman_root: PathBuf,
    pub podman_runroot: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tenant {
    pub(super) slot: u32,
    pub(super) plan: Plan,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Allocation {
    start: u32,
    slot_size: u32,
    slots: u32,
}

fn reserved_ids(subids: &str, ids: &str, start: u32, count: u32, gateway: u32) -> Result<()> {
    let end = u64::from(start) + u64::from(count);
    let mut reserved = false;
    for line in subids.lines().filter(|line| !line.trim().is_empty()) {
        let parts: Vec<_> = line.split(':').collect();
        ensure!(parts.len() == 3, "invalid subordinate ID entry");
        let first: u64 = parts[1].parse()?;
        let length: u64 = parts[2].parse()?;
        let last = first.checked_add(length).context("invalid ID range")?;
        ensure!(
            u64::from(gateway) < first || u64::from(gateway) >= last,
            "gateway ID overlaps subordinate ID reservation"
        );
        if first < end && u64::from(start) < last {
            ensure!(
                !reserved
                    && parts[0] == "fetchira-node"
                    && first == u64::from(start)
                    && length == u64::from(count),
                "tenant range overlaps another subordinate ID reservation"
            );
            reserved = true;
        }
    }
    ensure!(reserved, "missing fetchira-node subordinate ID reservation");
    for line in ids.lines().filter(|line| !line.trim().is_empty()) {
        let id: u64 = line
            .split(':')
            .nth(2)
            .context("invalid host ID entry")?
            .parse()?;
        ensure!(
            id < u64::from(start) || id >= end,
            "host ID overlaps tenant range"
        );
    }
    Ok(())
}

pub fn valid_image(image: &str) -> bool {
    let Some((name, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains('@')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-:".contains(&b))
        && !name.rsplit('/').next().unwrap_or("").contains(':')
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn output(
    command: &mut Command,
    input: &[u8],
    timeout: std::time::Duration,
) -> Result<std::process::Output> {
    use std::{
        io::{Read, Write},
        os::{fd::AsRawFd, unix::process::CommandExt},
        process::Stdio,
        time::Instant,
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().context("cannot execute node tool")?;
    let mut reaped = false;
    let result = (|| {
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take().context("node tool stdout")?;
        let mut stderr = child.stderr.take().context("node tool stderr")?;
        for fd in [
            stdin.as_ref().unwrap().as_raw_fd(),
            stdout.as_raw_fd(),
            stderr.as_raw_fd(),
        ] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            ensure!(
                flags >= 0
                    && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
                "cannot configure node tool pipes"
            );
        }
        let drain = |pipe: &mut dyn Read, bytes: &mut Vec<u8>| -> Result<()> {
            let mut bounded = pipe.take((1048577 - bytes.len()) as u64);
            if let Err(error) = bounded.read_to_end(bytes) {
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(error.into());
                }
            }
            ensure!(bytes.len() <= 1048576, "node tool output exceeded limit");
            Ok(())
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut remaining = input;
        let started = Instant::now();
        loop {
            if remaining.is_empty() {
                stdin.take();
            } else if let Some(pipe) = stdin.as_mut() {
                match pipe.write(remaining) {
                    Ok(count) => remaining = &remaining[count..],
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error.into()),
                }
            }
            drain(&mut stdout, &mut out)?;
            drain(&mut stderr, &mut err)?;
            if let Some(status) = child.try_wait()? {
                reaped = true;
                drain(&mut stdout, &mut out)?;
                drain(&mut stderr, &mut err)?;
                return Ok(std::process::Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            ensure!(started.elapsed() < timeout, "node tool timed out");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    })();
    if result.is_err() && !reaped {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn execute(command: &mut Command) -> Result<String> {
    let output = output(command, &[], std::time::Duration::from_secs(30))?;
    ensure!(
        output.status.success(),
        "node tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "node runtime requires root"
        );
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "configuration must be root-owned and private from writes"
        );
        let settings: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        ensure!(
            execute(
                Command::new("findmnt")
                    .args(["-n", "-o", "FSTYPE", "-T"])
                    .arg(&settings.data_root)
            )? == "ext4",
            "tenant data requires ext4"
        );
        let options = execute(
            Command::new("findmnt")
                .args(["-n", "-o", "OPTIONS", "-T"])
                .arg(&settings.data_root),
        )?;
        ensure!(
            options.split(',').any(|option| option == "prjquota"),
            "tenant data requires enforced project quotas"
        );
        ensure!(
            valid_image(&settings.image),
            "API image must use an untagged sha256 digest"
        );
        ensure!(
            settings.slots > 0
                && settings.slots <= 1000
                && settings.subuid_start >= 65536
                && settings
                    .subuid_start
                    .checked_add(settings.slots * 65536)
                    .is_some(),
            "invalid subordinate ID range"
        );
        ensure!(
            settings.gateway_uid > 0
                && (settings.gateway_uid < settings.subuid_start
                    || settings.gateway_uid >= settings.subuid_start + settings.slots * 65536),
            "gateway UID overlaps tenant mappings"
        );
        let passwd = std::fs::read_to_string("/etc/passwd")?;
        ensure!(
            passwd
                .lines()
                .any(|line| line.starts_with("fetchira-node:")),
            "dedicated fetchira-node runtime user is missing"
        );
        for (subids, ids) in [
            ("/etc/subuid", passwd),
            ("/etc/subgid", std::fs::read_to_string("/etc/group")?),
        ] {
            reserved_ids(
                &std::fs::read_to_string(subids)?,
                &ids,
                settings.subuid_start,
                settings.slots * 65536,
                settings.gateway_uid,
            )?;
        }
        let url = reqwest::Url::parse(&settings.public_url)?;
        ensure!(
            (url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
                && url.host_str().is_some()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "public URL must be HTTPS or a loopback HTTP origin"
        );
        for root in [
            &settings.data_root,
            &settings.socket_root,
            &settings.key_root,
            &settings.podman_root,
            &settings.podman_runroot,
        ] {
            let m = std::fs::symlink_metadata(root)?;
            ensure!(
                root.is_absolute()
                    && root.canonicalize()? == *root
                    && m.is_dir()
                    && m.uid() == 0
                    && m.mode() & 0o022 == 0,
                "runtime roots must be canonical root-owned directories"
            );
            ensure!(
                !root.to_string_lossy().contains([',', ':', '\n']),
                "invalid runtime path"
            );
        }
        ensure!(
            execute(
                Command::new("findmnt")
                    .args(["-n", "-o", "FSTYPE", "-T"])
                    .arg(&settings.key_root)
            )? == "tmpfs",
            "tenant keys require tmpfs"
        );
        super::unlock::ensure_safe_swap()?;
        {
            let _lock = settings.lock()?;
            settings.allocation(false)?;
        }
        crate::config::write_atomic(
            &settings.seccomp_path(),
            include_str!("../../deploy/node-policy/seccomp.json"),
            true,
        )?;
        Ok(settings)
    }

    pub(super) fn tenant_lock(&self, id: &str) -> Result<std::fs::File> {
        ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant ID");
        self.lock_file(&format!(".tenant-{id}.lock"))
    }

    pub(super) fn lock(&self) -> Result<std::fs::File> {
        self.lock_file(".runtime.lock")
    }

    pub(super) fn lock_file(&self, name: &str) -> Result<std::fs::File> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "node runtime requires root"
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.data_root.join(name))?;
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0,
            "cannot lock runtime"
        );
        Ok(lock)
    }

    fn allocation(&self, persist: bool) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let expected = Allocation {
            start: self.subuid_start,
            slot_size: 65536,
            slots: self.slots,
        };
        let path = self.data_root.join(".allocation.json");
        let existing = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice::<Allocation>(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if existing.as_ref() == Some(&expected) {
            return Ok(());
        }
        for entry in std::fs::read_dir(&self.data_root)? {
            ensure!(
                !entry?.path().join("tenant.json").exists(),
                "tenant allocation parameters changed or allocation manifest missing"
            );
        }
        if persist {
            let temporary = self.data_root.join(".allocation.tmp");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(&expected)?)?;
            file.sync_all()?;
            std::fs::rename(temporary, path)?;
            std::fs::File::open(&self.data_root)?.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn podman(&self) -> Command {
        let mut command = Command::new("podman");
        command
            .arg("--remote=false")
            .arg("--network-config-dir")
            .arg(self.podman_root.join("networks"))
            .arg("--root")
            .arg(&self.podman_root)
            .arg("--runroot")
            .arg(&self.podman_runroot);
        command
    }

    pub(super) fn record(&self, id: &str) -> Result<Tenant> {
        self.allocation(false)?;
        ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant ID");
        let tenant: Tenant =
            serde_json::from_slice(&std::fs::read(self.data_root.join(id).join("tenant.json"))?)?;
        ensure!(
            tenant.slot < self.slots,
            "tenant allocation exceeds configured capacity"
        );
        Ok(tenant)
    }

    fn bridge(slot: u32) -> String {
        format!("ft{slot}")
    }
    fn name(id: &str) -> String {
        format!("fetchira-{id}")
    }
    fn network(slot: u32) -> String {
        format!("fetchira-net-{slot}")
    }
    fn subnet(slot: u32) -> String {
        format!("10.200.{}.{}/30", slot / 64, slot % 64 * 4)
    }

    pub fn create(&self, id: &str, plan: Plan) -> Result<()> {
        let _tenant = self.tenant_lock(id)?;
        let lock = self.lock()?;
        ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant ID");
        self.allocation(true)?;
        let directory = self.data_root.join(id);
        let existing = directory.join("tenant.json").try_exists()?;
        let mut used = Vec::new();
        for entry in std::fs::read_dir(&self.data_root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if !entry.path().join("tenant.json").try_exists()? {
                    std::fs::remove_dir(entry.path())?;
                    std::fs::File::open(&self.data_root)?.sync_all()?;
                    continue;
                }
                let record: Tenant =
                    serde_json::from_slice(&std::fs::read(entry.path().join("tenant.json"))?)?;
                ensure!(record.slot < self.slots, "invalid tenant allocation");
                used.push(record.slot);
            }
        }
        let slot = if existing {
            self.record(id)?.slot
        } else {
            (0..self.slots)
                .find(|slot| !used.contains(slot))
                .context("tenant capacity exhausted")?
        };
        private_dir(&directory)?;
        // Persist the allocation first so a failed provision cannot reuse its mappings.
        if !existing {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let mut record = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(directory.join("tenant.json"))?;
            record.write_all(&serde_json::to_vec(&Tenant { slot, plan })?)?;
            record.sync_all()?;
            std::fs::File::open(&directory)?.sync_all()?;
            std::fs::File::open(&self.data_root)?.sync_all()?;
        }
        drop(lock);
        for (offset, name) in ["live", "working"].iter().enumerate() {
            let path = directory.join(name);
            private_dir(&path)?;
            quota(&path, 10000 + slot * 2 + offset as u32, plan.bytes())?;
            chown(&path, self.subuid_start + slot * 65536 + 10001)?;
        }
        let socket_dir = self.socket_root.join(id);
        private_dir(&socket_dir)?;
        chown(&socket_dir, self.gateway_uid)?;
        self.ensure_network(slot)
    }

    pub(super) fn ensure_network(&self, slot: u32) -> Result<()> {
        let exists = output(
            self.podman()
                .args(["network", "exists", &Self::network(slot)]),
            &[],
            std::time::Duration::from_secs(30),
        )?
        .status;
        if exists.code() == Some(1) {
            execute(self.podman().args([
                "network",
                "create",
                "--driver=bridge",
                "--interface-name",
                &Self::bridge(slot),
                "--subnet",
                &Self::subnet(slot),
                "--disable-dns",
                &Self::network(slot),
            ]))?;
        } else {
            ensure!(exists.success(), "cannot inspect tenant network");
        }
        Ok(())
    }

    pub(super) fn seccomp_path(&self) -> PathBuf {
        self.data_root.join(".tenant-seccomp.json")
    }

    pub fn flags(&self, id: &str, slot: u32) -> Result<Vec<String>> {
        ensure!(
            crate::gateway::proxy::valid_tenant(id)
                && slot < self.slots
                && valid_image(&self.image),
            "invalid container identity"
        );
        let base = self.subuid_start + slot * 65536;
        let mut args: Vec<String> = [
            "run",
            "--detach",
            "--pull=never",
            "--runtime=crun",
            "--preserve-fds=1",
            "--user=10001:10001",
            "--pid=private",
            "--sysctl=net.ipv6.conf.all.disable_ipv6=1",
            "--sysctl=net.ipv6.conf.default.disable_ipv6=1",
            "--read-only",
            "--read-only-tmpfs=false",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=64",
            "--ulimit=nofile=1024:1024",
            "--ulimit=core=0:0",
            "--cpus=1",
            "--memory=256m",
            "--memory-swap=256m",
            "--memory-reservation=128m",
            "--tmpfs=/tmp:rw,size=32m,nosuid,nodev,noexec,mode=1777",
            "--log-driver=none",
            "--entrypoint=/usr/local/bin/fetchira",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for (flag, value) in [
            (
                "--security-opt",
                format!("seccomp={}", self.seccomp_path().display()),
            ),
            ("--name", Self::name(id)),
            ("--network", Self::network(slot)),
            ("--uidmap", format!("0:{base}:60000")),
            ("--uidmap", format!("60000:{}:1", self.gateway_uid)),
            ("--uidmap", format!("60001:{}:5535", base + 60001)),
            ("--gidmap", format!("0:{base}:65536")),
            ("--dns", self.resolver.to_string()),
            (
                "--volume",
                format!(
                    "{}:/data:rw,nodev,nosuid,noexec",
                    self.data_root.join(id).join("live").display()
                ),
            ),
            (
                "--volume",
                format!(
                    "{}:/run/secrets/tenant-master-key:ro,nodev,nosuid,noexec",
                    self.key_root.join(id).display()
                ),
            ),
            (
                "--volume",
                format!(
                    "{}:/work:rw,nodev,nosuid,noexec",
                    self.data_root.join(id).join("working").display()
                ),
            ),
            ("--env", "FETCHIRA_HOSTED_WORKER=1".into()),
            ("--env", format!("FETCHIRA_TENANT_ID={id}")),
            ("--env", "FETCHIRA_WORKER_SOCKET=/inherited.sock".into()),
            ("--env", "FETCHIRA_WORKER_LISTEN_FD=3".into()),
            ("--env", "FETCHIRA_GATEWAY_UID=60000".into()),
            ("--env", format!("FETCHIRA_PUBLIC_URL={}", self.public_url)),
            (
                "--env",
                "FETCHIRA_MASTER_KEY_FILE=/run/secrets/tenant-master-key".into(),
            ),
            ("--env", "FETCHIRA_HOME=/data".into()),
            ("--env", "FETCHIRA_WORK_DIR=/work".into()),
            ("--env", "FETCHIRA_SELF_UPDATE=0".into()),
        ] {
            args.extend([flag.into(), value]);
        }
        args.extend([self.image.clone(), "server".into()]);
        Ok(args)
    }

    pub fn start(&self, id: &str) -> Result<()> {
        self.start_mode(id, false)
    }

    pub(super) fn start_mode(&self, id: &str, export: bool) -> Result<()> {
        use std::os::{
            fd::AsRawFd,
            unix::{
                fs::{MetadataExt, PermissionsExt},
                process::CommandExt,
            },
        };
        super::unlock::ensure_safe_swap()?;
        self.record(id)?;
        let _lock = self.tenant_lock(id)?;
        let tenant = self.record(id)?;
        super::backup::ensure_unfenced(self, id)?;
        ensure!(
            execute(self.podman().args([
                "network",
                "inspect",
                "--format={{.NetworkInterface}}",
                &Self::network(tenant.slot)
            ]))? == Self::bridge(tenant.slot),
            "tenant bridge does not match firewall policy"
        );
        self.policy()?;
        let exists = output(
            self.podman().args(["container", "exists", &Self::name(id)]),
            &[],
            std::time::Duration::from_secs(30),
        )?
        .status;
        match exists.code() {
            Some(0) => {
                if execute(self.podman().args([
                    "inspect",
                    "--format={{.State.Running}}",
                    &Self::name(id),
                ]))? == "true"
                {
                    let mode = execute(self.podman().args([
                        "inspect",
                        "--format={{ index .Config.Labels \"fetchira.export\" }}",
                        &Self::name(id),
                    ]))?;
                    if (mode == "true") == export {
                        return Ok(());
                    }
                    self.stop_locked(id)?;
                }
                execute(self.podman().args(["rm", &Self::name(id)]))?;
            }
            Some(1) => {}
            _ => anyhow::bail!("cannot inspect tenant container"),
        }
        let key = self.key_root.join(id);
        let metadata = std::fs::symlink_metadata(&key)?;
        ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.len() > 0
                && metadata.len() <= 4096,
            "missing tenant key"
        );
        chown(&key, self.subuid_start + tenant.slot * 65536 + 10001)?;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o400))?;
        let socket = self.socket_root.join(id).join("worker.sock");
        if socket.exists() {
            std::fs::remove_file(&socket)?;
        }
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let result = (|| -> Result<()> {
            chown(&socket, self.gateway_uid)?;
            let fd = listener.as_raw_fd();
            let mut command = self.podman();
            let mut flags = self.flags(id, tenant.slot)?;
            let position = flags.len() - 2;
            flags.splice(
                position..position,
                [
                    format!("--label=fetchira.export={export}"),
                    format!("--env=FETCHIRA_EXPORT_ONLY={}", u8::from(export)),
                ],
            );
            command.args(flags);
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            execute(&mut command)?;
            Ok(())
        })();
        if result.is_err() && self.container_status(id).is_ok_and(|s| inactive(&s)) {
            std::fs::remove_file(&socket)?;
        }
        result?;
        Ok(())
    }

    fn container_status(&self, id: &str) -> Result<String> {
        let exists = output(
            self.podman().args(["container", "exists", &Self::name(id)]),
            &[],
            std::time::Duration::from_secs(30),
        )?
        .status;
        match exists.code() {
            Some(1) => Ok("stopped".to_string()),
            Some(0) => execute(self.podman().args([
                "inspect",
                "--format={{.State.Status}}",
                &Self::name(id),
            ])),
            _ => anyhow::bail!("cannot inspect tenant container"),
        }
    }

    pub fn stop(&self, id: &str) -> Result<()> {
        self.record(id)?;
        let _lock = self.tenant_lock(id)?;
        self.stop_locked(id)
    }

    fn stop_locked(&self, id: &str) -> Result<()> {
        self.record(id)?;
        if inactive(&self.container_status(id)?) {
            return Ok(());
        }
        let result = execute(self.podman().args(["stop", "--time=10", &Self::name(id)]));
        if self.container_status(id).is_ok_and(|s| inactive(&s)) {
            return Ok(());
        }
        result?;
        anyhow::bail!("tenant stop outcome unknown")
    }

    pub(super) fn fence_and_stop(&self, id: &str, fenced: &mut bool) -> Result<()> {
        let _tenant = self.tenant_lock(id)?;
        {
            let _allocation = self.lock()?;
            self.record(id)?;
            super::backup::ensure_unfenced(self, id)?;
            *fenced = true;
            super::backup::backup_fence(self, id)?;
        }
        self.stop_locked(id)
    }

    pub fn status(&self, id: &str) -> Result<String> {
        self.record(id)?;
        let _lock = self.tenant_lock(id)?;
        self.record(id)?;
        self.container_status(id)
    }

    pub(super) fn reconcile_status(&self, id: &str) -> Result<String> {
        ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant ID");
        let _lock = self.tenant_lock(id)?;
        if !self.data_root.join(id).join("tenant.json").try_exists()? {
            let exists = output(
                self.podman().args(["container", "exists", &Self::name(id)]),
                &[],
                std::time::Duration::from_secs(30),
            )?;
            ensure!(exists.status.code() == Some(1), "tenant state unknown");
            return Ok("stopped".to_string());
        }
        self.record(id)?;
        self.container_status(id)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let _lock = self.tenant_lock(id)?;
        let directory = self.data_root.join(id);
        if !directory.join("tenant.json").try_exists()? {
            let _allocation = self.lock()?;
            match std::fs::remove_dir(&directory) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            std::fs::File::open(&self.data_root)?.sync_all()?;
            return self.policy();
        }
        let tenant = self.record(id)?;
        let exists = output(
            self.podman().args(["container", "exists", &Self::name(id)]),
            &[],
            std::time::Duration::from_secs(30),
        )?
        .status;
        match exists.code() {
            Some(0) => {
                execute(self.podman().args(["rm", "--force", &Self::name(id)]))?;
            }
            Some(1) => {}
            _ => anyhow::bail!("cannot inspect tenant container"),
        }
        let exists = output(
            self.podman()
                .args(["network", "exists", &Self::network(tenant.slot)]),
            &[],
            std::time::Duration::from_secs(30),
        )?
        .status;
        match exists.code() {
            Some(0) => {
                execute(
                    self.podman()
                        .args(["network", "rm", &Self::network(tenant.slot)]),
                )?;
            }
            Some(1) => {}
            _ => anyhow::bail!("cannot inspect tenant network"),
        }
        let stage = self.data_root.join(id).join("backup-stage");
        if stage.try_exists()? {
            execute(
                self.podman()
                    .args(super::backup::container_args(
                        self,
                        id,
                        tenant.slot,
                        &self.image,
                    )?)
                    .arg("--volume")
                    .arg(format!("{}:/stage:rw,nodev,nosuid,noexec", stage.display()))
                    .arg("--entrypoint=/usr/local/bin/fetchira")
                    .arg(&self.image)
                    .args(["node-backup", "worker", "clear"]),
            )?;
            std::fs::remove_dir(stage)?;
        }
        remove_storage(
            &self.data_root.join(id),
            &self.socket_root.join(id),
            &self.key_root.join(id),
        )?;
        {
            let _allocation = self.lock()?;
            let directory = self.data_root.join(id);
            std::fs::remove_file(directory.join("tenant.json"))?;
            std::fs::remove_dir(directory)?;
            std::fs::File::open(&self.data_root)?.sync_all()?;
        }
        self.policy()
    }

    pub(super) fn ensure_policy(&self) -> Result<()> {
        self.policy()
    }

    pub(super) fn policy(&self) -> Result<()> {
        use sha2::{Digest, Sha256};
        let _lock = self.lock_file(".firewall.lock")?;
        let bridges: Vec<String> = (0..self.slots)
            .map(|slot| format!("\"{}\"", Self::bridge(slot)))
            .collect();
        let denied: Vec<String> = self
            .denylist
            .iter()
            .filter(|ip| ip.is_ipv4())
            .map(ToString::to_string)
            .collect();
        let mut rules = include_str!("../../deploy/node-policy/tenant.nft")
            .replace("@BRIDGES@", &bridges.join(", "))
            .replace("@DNS@", &self.resolver.to_string());
        // nft rejects an empty element list.
        if !denied.is_empty() {
            rules += &format!(
                "add element inet fetchira_tenants control4 {{ {} }}\n",
                denied.join(", ")
            );
        }
        // Reinstalling resets the flow meters, so only a changed ruleset replaces the table.
        let fingerprint = format!("{:x}", Sha256::digest(&rules));
        let result = output(
            Command::new("nft").args(["list", "table", "inet", "fetchira_tenants"]),
            &[],
            std::time::Duration::from_secs(2),
        )?;
        if result.status.success() && String::from_utf8_lossy(&result.stdout).contains(&fingerprint)
        {
            return Ok(());
        }
        let mut command = Command::new("nft");
        command.args(["-f", "-"]);
        let result = output(
            &mut command,
            rules.replace("@POLICY@", &fingerprint).as_bytes(),
            std::time::Duration::from_secs(30),
        )?;
        ensure!(result.status.success(), "cannot install tenant firewall");
        Ok(())
    }
}

pub(super) fn inactive(status: &str) -> bool {
    matches!(status, "stopped" | "exited")
}

fn remove_storage(tenant: &Path, socket: &Path, key: &Path) -> Result<()> {
    for directory in [
        tenant.join("live"),
        tenant.join("working"),
        socket.to_path_buf(),
    ] {
        if directory.exists() {
            std::fs::remove_dir_all(directory)?;
        }
    }
    if key.exists() {
        std::fs::remove_file(key)?;
    }
    for entry in std::fs::read_dir(tenant)? {
        ensure!(
            entry?.file_name() == "tenant.json",
            "unexpected tenant data; allocation retained"
        );
    }
    std::fs::File::open(tenant)?.sync_all()?;
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

fn chown(path: &Path, uid: u32) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    ensure!(
        unsafe { libc::lchown(path.as_ptr(), uid, uid) } == 0,
        "cannot set tenant ownership"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn quota(path: &Path, project: u32, bytes: u64) -> Result<()> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    #[derive(Default)]
    struct Attributes {
        flags: u32,
        extent: u32,
        nextents: u32,
        project: u32,
        cow: u32,
        pad: [u8; 8],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Limits {
        hard: u64,
        soft: u64,
        space: u64,
        ihard: u64,
        isoft: u64,
        inodes: u64,
        btime: u64,
        itime: u64,
        valid: u32,
    }
    let file = std::fs::File::open(path)?;
    let mut attrs = Attributes::default();
    ensure!(
        unsafe { libc::ioctl(file.as_raw_fd(), 0x801c581f, &mut attrs) } == 0,
        "cannot read project attributes"
    );
    attrs.project = project;
    attrs.flags |= 0x200;
    ensure!(
        unsafe { libc::ioctl(file.as_raw_fd(), 0x401c5820, &attrs) } == 0,
        "cannot set inherited project ID"
    );
    let device = execute(
        Command::new("findmnt")
            .args(["-n", "-o", "SOURCE", "-T"])
            .arg(path),
    )?;
    let device = std::ffi::CString::new(device)?;
    let limits = Limits {
        hard: bytes / 1024,
        soft: bytes / 1024,
        ihard: 65536,
        isoft: 65536,
        valid: 5,
        ..Default::default()
    };
    ensure!(
        unsafe {
            libc::quotactl(
                (0x800008u32 << 8 | 2) as i32,
                device.as_ptr(),
                project as i32,
                &limits as *const _ as *mut libc::c_char,
            )
        } == 0,
        "cannot set project quota: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn quota(_: &Path, _: u32, _: u64) -> Result<()> {
    anyhow::bail!("tenant quotas require Linux")
}

#[cfg(target_os = "linux")]
pub(super) fn quota_available(path: &Path, project: u32) -> Result<(u64, u64)> {
    let device = execute(
        Command::new("findmnt")
            .args(["-n", "-o", "SOURCE", "-T"])
            .arg(path),
    )?;
    let device = std::ffi::CString::new(device)?;
    let mut limits: libc::dqblk = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe {
            libc::quotactl(
                (0x800007u32 << 8 | 2) as i32,
                device.as_ptr(),
                project as i32,
                &mut limits as *mut _ as *mut libc::c_char,
            )
        } == 0,
        "cannot read working quota"
    );
    Ok((
        limits
            .dqb_bhardlimit
            .saturating_mul(1024)
            .saturating_sub(limits.dqb_curspace),
        limits.dqb_ihardlimit.saturating_sub(limits.dqb_curinodes),
    ))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn quota_available(_: &Path, _: u32) -> Result<(u64, u64)> {
    anyhow::bail!("tenant quotas require Linux")
}

pub fn command(args: Vec<String>) -> Result<()> {
    ensure!(cfg!(target_os = "linux"), "node runtime requires Linux");
    let [config, action, id, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: node-tenant CONFIG create|start|stop|status|delete TENANT [--plan personal|team]");
    };
    let settings = Settings::load(Path::new(config))?;
    match (action.as_str(), rest) {
        ("create", []) => settings.create(id, Plan::Personal),
        ("create", [flag, plan]) if flag == "--plan" => settings.create(
            id,
            match plan.as_str() {
                "personal" => Plan::Personal,
                "team" => Plan::Team,
                _ => anyhow::bail!("unknown plan"),
            },
        ),
        ("start", []) => settings.start(id),
        ("stop", []) => settings.stop(id),
        ("status", []) => {
            println!("{}", settings.status(id)?);
            Ok(())
        }
        ("delete", []) => settings.delete(id),
        _ => anyhow::bail!("invalid tenant operation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings() -> Settings {
        Settings {
            data_root: "/data/tenants".into(),
            socket_root: "/run/sockets".into(),
            key_root: "/run/keys".into(),
            image: format!("api@sha256:{}", "a".repeat(64)),
            resolver: "1.1.1.1".parse().unwrap(),
            denylist: vec![],
            gateway_uid: 1000,
            subuid_start: 1000000,
            slots: 50,
            public_url: "https://mcp.fetchira.dev".into(),
            podman_root: "/data/store".into(),
            podman_runroot: "/run/store".into(),
        }
    }

    #[test]
    fn command_drains_output_while_writing_input() {
        let input = vec![b'x'; 262144];
        let result = output(
            Command::new("/bin/cat").arg("-"),
            &input,
            std::time::Duration::from_secs(3),
        )
        .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, input);
        assert!(result.stderr.is_empty());
    }

    #[test]
    fn stalled_command_is_killed_and_reaped() {
        let root = std::env::temp_dir().join(format!("runtime-command-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let pid = root.join("pid");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "echo $$ > \"$1\"; exec sleep 30", "sh"])
            .arg(&pid);
        let started = std::time::Instant::now();
        let result = output(&mut command, &[], std::time::Duration::from_millis(200));
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let pid: i32 = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn subordinate_reservations() {
        let valid = "fetchira-node:1000000:131072\n";
        let ids = "fetchira-node:x:999:999::/:/usr/sbin/nologin\n";
        assert!(reserved_ids(valid, ids, 1000000, 131072, 1000).is_ok());
        for invalid in [
            "",
            "other:1000000:131072\n",
            "fetchira-node:1000000:65536\n",
        ] {
            assert!(reserved_ids(invalid, ids, 1000000, 131072, 1000).is_err());
        }
        for overlap in [
            "other:999999:2",
            "other:1131071:2",
            "fetchira-node:1000000:131072",
        ] {
            assert!(
                reserved_ids(&format!("{valid}{overlap}\n"), ids, 1000000, 131072, 1000).is_err()
            );
        }
        assert!(reserved_ids(valid, "host:x:1000001:1", 1000000, 131072, 1000).is_err());
        assert!(reserved_ids(valid, ids, 1131072, 131072, 1000).is_err());
    }

    #[test]
    fn gateway_cannot_be_mapped_by_another_user() {
        let valid = "fetchira-node:1000000:131072\n";
        for range in ["other:999:2", "other:1000:1", "other:1:1000"] {
            assert!(reserved_ids(&format!("{valid}{range}\n"), "", 1000000, 131072, 1000).is_err());
        }
        assert!(reserved_ids(
            &format!("{valid}other:1001:10\n"),
            "",
            1000000,
            131072,
            1000
        )
        .is_ok());
    }

    #[test]
    fn allocation_parameters_are_stable() {
        let mut settings = settings();
        settings.data_root =
            std::env::temp_dir().join(format!("tenant-allocation-{}", rand::random::<u64>()));
        std::fs::create_dir(&settings.data_root).unwrap();
        settings.allocation(true).unwrap();
        let tenant = settings.data_root.join("tenant");
        std::fs::create_dir(&tenant).unwrap();
        std::fs::write(
            tenant.join("tenant.json"),
            br#"{"slot":0,"plan":"personal"}"#,
        )
        .unwrap();
        settings.allocation(false).unwrap();
        settings.subuid_start += 65536;
        assert!(settings.allocation(false).is_err());
        settings.subuid_start -= 65536;
        settings.slots -= 1;
        assert!(settings.allocation(false).is_err());
        std::fs::remove_file(settings.data_root.join(".allocation.json")).unwrap();
        assert!(settings.allocation(false).is_err());
        std::fs::remove_dir_all(&settings.data_root).unwrap();
    }

    #[test]
    fn failed_cleanup_retains_allocation() {
        let root = std::env::temp_dir().join(format!("tenant-cleanup-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("tenant.json"), "allocation").unwrap();
        std::fs::write(root.join("unexpected"), "data").unwrap();
        assert!(remove_storage(&root, &root.join("socket"), &root.join("key")).is_err());
        assert!(root.join("tenant.json").exists());
        std::fs::remove_file(root.join("unexpected")).unwrap();
        remove_storage(&root, &root.join("socket"), &root.join("key")).unwrap();
        assert!(root.join("tenant.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_confirmed_inactive_states_release_capacity() {
        for status in ["stopped", "exited"] {
            assert!(inactive(status));
        }
        for status in ["running", "paused", "stopping", "created", "unknown", ""] {
            assert!(!inactive(status));
        }
    }

    #[test]
    fn image_and_limits() {
        assert!(valid_image(&format!(
            "registry:5000/api@sha256:{}",
            "a".repeat(64)
        )));
        for value in [
            "api:latest",
            "api:tag@sha256:",
            "-api@sha256:",
            "api@sha256:ABC",
        ] {
            assert!(!valid_image(value));
        }
        assert!(!valid_image(&format!("api:tag@sha256:{}", "a".repeat(64))));
        assert_eq!(Plan::Personal.bytes(), 536870912);
        assert_eq!(Plan::Team.bytes(), 2147483648);
    }
    #[test]
    fn seccomp_blocks_nested_namespaces_and_keeps_threads() {
        let profile: serde_json::Value =
            serde_json::from_str(include_str!("../../deploy/node-policy/seccomp.json")).unwrap();
        let rules = profile["syscalls"].as_array().unwrap();
        for name in ["unshare", "setns"] {
            for rule in rules.iter().filter(|r| {
                r["names"].as_array().unwrap().iter().any(|n| n == name)
                    && r["action"] == "SCMP_ACT_ALLOW"
            }) {
                assert_eq!(
                    rule["includes"]["caps"],
                    serde_json::json!(["CAP_SYS_ADMIN"])
                );
            }
        }
        for rule in rules
            .iter()
            .filter(|r| r["names"].as_array().unwrap().iter().any(|n| n == "clone"))
        {
            assert_eq!(rule["action"], "SCMP_ACT_ALLOW");
            assert_eq!(rule["args"][0]["op"], "SCMP_CMP_MASKED_EQ");
            assert_eq!(rule["args"][0]["value"], 0x7e020000u32);
            assert_eq!(rule["args"][0]["valueTwo"], 0);
        }
        for name in ["clone3", "keyctl", "add_key", "request_key"] {
            let rules: Vec<_> = rules
                .iter()
                .filter(|r| r["names"].as_array().unwrap().iter().any(|n| n == name))
                .collect();
            assert!(!rules.is_empty());
            for rule in rules {
                assert_eq!(rule["action"], "SCMP_ACT_ERRNO");
                assert_eq!(rule["errnoRet"], if name == "clone3" { 38 } else { 1 });
            }
        }
    }

    #[test]
    fn sandbox_arguments() {
        let settings = settings();
        let args = settings.flags("tenant", 1).unwrap();
        let expected = format!("run --detach --pull=never --runtime=crun --preserve-fds=1 --user=10001:10001 --pid=private --sysctl=net.ipv6.conf.all.disable_ipv6=1 --sysctl=net.ipv6.conf.default.disable_ipv6=1 --read-only --read-only-tmpfs=false --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=64 --ulimit=nofile=1024:1024 --ulimit=core=0:0 --cpus=1 --memory=256m --memory-swap=256m --memory-reservation=128m --tmpfs=/tmp:rw,size=32m,nosuid,nodev,noexec,mode=1777 --log-driver=none --entrypoint=/usr/local/bin/fetchira --security-opt seccomp=/data/tenants/.tenant-seccomp.json --name fetchira-tenant --network fetchira-net-1 --uidmap 0:1065536:60000 --uidmap 60000:1000:1 --uidmap 60001:1125537:5535 --gidmap 0:1065536:65536 --dns 1.1.1.1 --volume /data/tenants/tenant/live:/data:rw,nodev,nosuid,noexec --volume /run/keys/tenant:/run/secrets/tenant-master-key:ro,nodev,nosuid,noexec --volume /data/tenants/tenant/working:/work:rw,nodev,nosuid,noexec --env FETCHIRA_HOSTED_WORKER=1 --env FETCHIRA_TENANT_ID=tenant --env FETCHIRA_WORKER_SOCKET=/inherited.sock --env FETCHIRA_WORKER_LISTEN_FD=3 --env FETCHIRA_GATEWAY_UID=60000 --env FETCHIRA_PUBLIC_URL=https://mcp.fetchira.dev --env FETCHIRA_MASTER_KEY_FILE=/run/secrets/tenant-master-key --env FETCHIRA_HOME=/data --env FETCHIRA_WORK_DIR=/work --env FETCHIRA_SELF_UPDATE=0 {} server", settings.image);
        assert_eq!(args, expected.split_whitespace().collect::<Vec<_>>());
        for flag in [
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=64",
            "--memory=256m",
            "--memory-swap=256m",
            "--memory-reservation=128m",
            "--preserve-fds=1",
            "0:1065536:60000",
            "FETCHIRA_GATEWAY_UID=60000",
            "/data/tenants/tenant/live:/data:rw,nodev,nosuid,noexec",
            "/data/tenants/tenant/working:/work:rw,nodev,nosuid,noexec",
            "FETCHIRA_WORK_DIR=/work",
        ] {
            assert!(args.contains(&flag.to_owned()), "{flag}");
        }
        assert_eq!(
            &args[args.len() - 2..],
            &[settings.image.clone(), "server".into()]
        );
        assert!(!args
            .iter()
            .any(|arg| arg.contains("--publish") || arg.contains("seccomp=unconfined")));
        for id in ["../a", "a b", "a/b", ""] {
            assert!(settings.flags(id, 0).is_err());
        }
        assert!(settings.flags("tenant", 50).is_err());
    }
}

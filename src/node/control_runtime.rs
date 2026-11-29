use super::{
    backup, keys,
    runtime::{Plan, Settings},
};
use anyhow::{ensure, Context, Result};
use std::{
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

fn config() -> Result<backup::Config> {
    let path = std::env::var("FETCHIRA_NODE_BACKUP_CONFIG")?;
    let metadata = std::fs::symlink_metadata(&path)?;
    ensure!(
        metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "unsafe backup configuration"
    );
    let config: backup::Config = serde_json::from_slice(&std::fs::read(path)?)?;
    config.validate_remotes()?;
    Ok(config)
}
fn registry(config: &backup::Config) -> Result<keys::Registry> {
    if config.registry.try_exists()? {
        keys::Registry::load(&config.registry)
    } else {
        Ok(keys::Registry::default())
    }
}
pub(super) fn execute(settings: &Settings, action: &str, id: &str) -> Result<String> {
    if action == "unfence" {
        backup::reconcile(settings, id)?;
        backup::ensure_unfenced(settings, id)?;
        return Ok("unfenced".into());
    }
    let config = config()?;
    if action == "delete" {
        let _operation = backup::operation_lock(settings, id)?;
        let purged = settings.data_root.join(format!(".delete-purged-{id}"));
        if settings
            .data_root
            .join(id)
            .join("tenant.json")
            .try_exists()?
        {
            if !purged.try_exists()? {
                backup::reconcile_backup(settings, id)?;
                backup::fence(settings, id)?;
                settings.stop(id)?;
                config.purge(settings, id)?;
                crate::config::write_atomic(&purged, "purged\n", true)?;
            }
            for name in ["live", "working"] {
                let path = settings.data_root.join(id).join(name);
                if path.try_exists()? {
                    std::fs::remove_dir_all(path)?;
                }
            }
            let key = settings.key_root.join(id);
            if key.try_exists()? {
                std::fs::remove_file(key)?;
            }
        }
        settings.delete(id)?;
        let _lock = settings.lock()?;
        let mut registry = registry(&config)?;
        registry.tenants.remove(id);
        registry.save(&config.registry)?;
        match std::fs::remove_file(purged) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        std::fs::File::open(&settings.data_root)?.sync_all()?;
        return Ok("deleted".into());
    }
    let (create, plan) = match action {
        "create-personal" => (true, Plan::Personal),
        "create-team" => (true, Plan::Team),
        "resume-personal" => (false, Plan::Personal),
        "resume-team" => (false, Plan::Team),
        _ => anyhow::bail!("invalid management command"),
    };
    super::unlock::ensure_safe_swap()?;
    let _admission = settings.lock_file(".admission.lock")?;
    let exists = settings
        .data_root
        .join(id)
        .join("tenant.json")
        .try_exists()?;
    ensure!(create || exists, "tenant missing");
    if !exists || settings.record(id)?.plan.bytes() < plan.bytes() {
        let used = std::fs::read_dir(&settings.data_root)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().join("tenant.json").is_file())
            .count();
        let mut reserved = plan.bytes() * 2;
        for entry in std::fs::read_dir(&settings.data_root)? {
            let entry = entry?;
            if entry.file_name() != id && entry.path().join("tenant.json").is_file() {
                let record = settings.record(&entry.file_name().to_string_lossy())?;
                reserved = reserved
                    .checked_add(record.plan.bytes() * 2)
                    .context("storage reservation overflow")?;
            }
        }
        let path = std::ffi::CString::new(settings.data_root.as_os_str().as_encoded_bytes())?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        ensure!(
            unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } == 0,
            "cannot inspect storage capacity"
        );
        let stats = unsafe { stats.assume_init() };
        if u128::from(stats.f_bavail) * u128::from(stats.f_frsize) < u128::from(reserved) {
            return Ok("capacity".into());
        }
        if !exists && used >= settings.slots.min(50) as usize {
            return Ok("capacity".into());
        }
    }
    if create {
        settings.create(id, plan)?;
    }
    let _lock = settings.lock()?;
    let record = settings.record(id)?;
    for (offset, name) in ["live", "working"].iter().enumerate() {
        super::runtime::quota(
            &settings.data_root.join(id).join(name),
            10000 + record.slot * 2 + offset as u32,
            plan.bytes(),
        )?;
    }
    let record_path = settings.data_root.join(id).join("tenant.json");
    crate::config::write_atomic(
        &record_path,
        &serde_json::to_string(&super::runtime::Tenant {
            slot: record.slot,
            plan,
        })?,
        true,
    )?;
    let mut registry = registry(&config)?;
    let bytes = zeroize::Zeroizing::new(std::fs::read(&config.wrapping_key)?);
    ensure!(bytes.len() == 32, "invalid wrapping key");
    let mut wrapping = keys::random_key();
    wrapping.copy_from_slice(&bytes);
    if !registry.tenants.contains_key(id) {
        registry.create(id, config.wrapping_version, &wrapping, &wrapping)?;
        registry.save(&config.registry)?;
    }
    let credential = registry
        .tenants
        .get(id)
        .context("missing tenant key")?
        .credential
        .unwrap(
            id,
            keys::Purpose::Credential,
            config.wrapping_version,
            &wrapping,
        )?;
    let key_path = settings.key_root.join(id);
    if !Path::new(&key_path).try_exists()? {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(key_path)?;
        file.write_all(keys::encode_key(&credential).as_bytes())?;
        file.sync_all()?;
    }
    Ok("provisioned".into())
}

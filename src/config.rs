use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, PoisonError, RwLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::providers::{Capability, ProviderKind};

#[derive(Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default = "default_db")]
    pub db_path: String,
    #[serde(default)]
    pub debug_log: DebugLog,
    #[serde(default, skip_serializing_if = "ProxyPool::is_empty")]
    pub proxy_pool: ProxyPool,
    #[serde(default, skip_serializing_if = "Priority::is_empty")]
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Routing::is_default")]
    pub routing: Routing,
    #[serde(default, rename = "account")]
    pub accounts: Vec<Account>,
    #[serde(default, skip_serializing_if = "RemoteConfig::is_empty")]
    pub remote: RemoteConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db_path: default_db(),
            debug_log: DebugLog::default(),
            proxy_pool: ProxyPool::default(),
            priority: Priority::default(),
            routing: Routing::default(),
            accounts: Vec::new(),
            remote: RemoteConfig::default(),
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct RemoteConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl RemoteConfig {
    fn is_empty(&self) -> bool {
        self.endpoint.is_none() && self.api_key.is_none()
    }
}

impl std::fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// User override of the per-capability provider order (`fetchira priority`, UI Routing panel).
/// Listed providers are tried first, in this order; unlisted ones follow in the built-in order.
/// Empty: allowances that would expire unused go first, then the benchmark order.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Priority {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub search: Vec<ProviderKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<ProviderKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deep_research: Vec<ProviderKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image: Vec<ProviderKind>,
}

impl Priority {
    pub fn is_empty(&self) -> bool {
        self.search.is_empty()
            && self.read.is_empty()
            && self.deep_research.is_empty()
            && self.image.is_empty()
    }

    pub fn for_cap(&self, cap: Capability) -> &[ProviderKind] {
        match cap {
            Capability::Search => &self.search,
            Capability::Read => &self.read,
            Capability::DeepResearch => &self.deep_research,
            Capability::Image => &self.image,
            Capability::Browser => &[],
        }
    }

    pub fn set(&mut self, cap: Capability, list: Vec<ProviderKind>) {
        match cap {
            Capability::Search => self.search = list,
            Capability::Read => self.read = list,
            Capability::DeepResearch => self.deep_research = list,
            Capability::Image => self.image = list,
            Capability::Browser => {}
        }
    }
}

/// How the default order breaks ties once expiring allowances are placed (`fetchira routing`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Routing {
    #[serde(default)]
    pub spend: Spend,
}

impl Routing {
    fn is_default(&self) -> bool {
        self.spend == Spend::default()
    }
}

/// `quality` follows the benchmark order; `free` spends one-time and paid credits last.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Spend {
    #[default]
    Quality,
    Free,
}

fn default_db() -> String {
    "usage.db".into()
}

/// Full request/response capture for debugging, kept in the `debug_log` table. Bounded by
/// `retention_hours` plus a fixed row + per-entry size cap (see `usage`), so it can't run away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct DebugLog {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_retention")]
    pub retention_hours: i64,
}

impl Default for DebugLog {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_hours: default_retention(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_retention() -> i64 {
    24
}

#[derive(Default, Deserialize, Serialize)]
pub struct ProxyPool {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webshare_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxies: Vec<String>,
}

impl ProxyPool {
    fn is_empty(&self) -> bool {
        self.webshare_url.is_none() && self.proxies.is_empty()
    }
}

impl std::fmt::Debug for ProxyPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyPool")
            .field(
                "webshare_url",
                &self.webshare_url.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "proxies",
                &format_args!("<redacted:{}>", self.proxies.len()),
            )
            .finish()
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Account {
    pub provider: ProviderKind,
    pub label: String,
    /// Absent for web-session providers, whose credential is a captured cookie session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// "pool" | "http://user:pass@host:port" | omitted (direct)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset: Option<Reset>,
    /// Separate budget for deep_research (web providers track it apart from chat, since the
    /// real per-tier limit is much smaller). Defaults per provider; tune to your subscription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dr_quota: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dr_reset: Option<Reset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("provider", &self.provider)
            .field("label", &self.label)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("proxy", &self.proxy.as_ref().map(|_| "<redacted>"))
            .field("quota", &self.quota)
            .field("reset", &self.reset)
            .field("dr_quota", &self.dr_quota)
            .field("dr_reset", &self.dr_reset)
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reset {
    Monthly,
    Once,
    Daily,
}

pub fn load(path: &str) -> Result<Config> {
    let txt =
        std::fs::read_to_string(path).map_err(|e| Error::Config(format!("read {path}: {e}")))?;
    toml::from_str(&txt).map_err(|e| Error::Config(format!("parse {path}: {e}")))
}

/// Config for a home without fetchira.toml. Unset keys get no account, so the router logs no skips.
pub fn builtin() -> Config {
    builtin_with(env_secret)
}

fn builtin_with(env: impl Fn(&str) -> Option<String>) -> Config {
    let mut cfg = Config::default();
    for &kind in ProviderKind::all() {
        let var = format!("{}_API_KEY", kind.as_str().to_uppercase());
        let api_key = (kind.needs_key() && env(&var).is_some_and(|v| !v.trim().is_empty()))
            .then(|| format!("env:{var}"));
        if kind.is_web() || (kind.needs_key() && api_key.is_none()) {
            continue;
        }
        cfg.accounts.push(Account {
            provider: kind,
            label: format!("{}-1", kind.as_str()),
            api_key,
            proxy: None,
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: None,
        });
    }
    cfg
}

/// Replace the config atomically; a failed write must preserve the previous credentials.
pub fn save(cfg: &Config, path: &Path) -> Result<()> {
    if !cfg.remote.is_empty() {
        crate::instances::ensure_remote_config_compatible(path.parent().unwrap_or(Path::new(".")))?;
    }
    let txt = toml::to_string_pretty(cfg).map_err(|e| Error::Config(format!("serialize: {e}")))?;
    write_atomic(path, &txt, true)
}

/// Shared with MCP registration: protect Fetchira secrets, preserve existing client file modes.
pub(crate) fn write_atomic(path: &Path, text: &str, private: bool) -> Result<()> {
    use std::io::Write;
    // Preserve a user's config symlink while replacing its target.
    let target = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => path
            .canonicalize()
            .map_err(|e| Error::Config(format!("resolve {}: {e}", path.display())))?,
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(Error::Config(format!("read {}: {e}", path.display()))),
    };
    let temp = target.with_file_name(format!(".fetchira-{}.tmp", rand::random::<u64>()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| Error::Config(format!("create {}: {e}", temp.display())))?;
    let result = (|| -> std::io::Result<()> {
        if !private {
            match std::fs::metadata(&target) {
                Ok(metadata) => file.set_permissions(metadata.permissions())?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, &target)?;
        #[cfg(unix)]
        std::fs::File::open(
            target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|e| Error::Config(format!("write {}: {e}", path.display())))
}

/// Encrypt literal provider credentials before a config is used by the hosted runtime. Existing
/// `env:` references remain references; encrypted values are idempotent. Local-only configs keep
/// their existing 0600 behavior and do not require a master key.
pub fn protect_hosted_secrets(cfg: &mut Config) -> Result<bool> {
    crate::secrets::require_master_key().map_err(|e| Error::Config(e.to_string()))?;
    protect_secrets_with(cfg, |value| {
        crate::secrets::encrypt(value).map_err(|e| Error::Config(e.to_string()))
    })
}

/// One api key from the hosted API, encrypted as typed so `env:`/`enc:` can't name server secrets.
pub fn protect_hosted_key(value: String) -> Result<String> {
    crate::secrets::encrypt_literal(&value).map_err(|e| Error::Config(e.to_string()))
}

fn protect_secrets_with(
    cfg: &mut Config,
    encrypt: impl Fn(&str) -> Result<String>,
) -> Result<bool> {
    let mut changed = false;
    for account in &mut cfg.accounts {
        let Some(value) = account.api_key.as_mut() else {
            continue;
        };
        if value.starts_with("env:") || value.starts_with("enc:") {
            continue;
        }
        *value = encrypt(value)?;
        changed = true;
    }
    Ok(changed)
}

/// Load a hosted config, require encryption to be configured, and migrate legacy plaintext API
/// keys in place. This is the only config loader a hosted server should use.
pub fn load_hosted(path: &Path) -> Result<Config> {
    if !crate::secrets::configured() {
        return Err(Error::Config(
            "FETCHIRA_MASTER_KEY is required for hosted secrets".into(),
        ));
    }
    let exists = path.exists();
    let mut cfg = if exists {
        let txt = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("read {}: {e}", path.display())))?;
        parse_hosted(&txt)?
    } else {
        parse_hosted("")?
    };
    if !exists || protect_hosted_secrets(&mut cfg)? {
        save(&cfg, path)?;
    }
    Ok(cfg)
}

fn parse_hosted(txt: &str) -> Result<Config> {
    let mut cfg: toml::Value =
        toml::from_str(txt).map_err(|e| Error::Config(format!("parse hosted config: {e}")))?;
    let debug = cfg
        .as_table_mut()
        .ok_or_else(|| Error::Config("hosted config must be a table".into()))?
        .entry("debug_log")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    if let Some(debug) = debug.as_table_mut() {
        if hosted_worker() {
            debug.insert("enabled".into(), toml::Value::Boolean(false));
        } else {
            debug
                .entry("enabled")
                .or_insert(toml::Value::Boolean(false));
        }
    }
    cfg.try_into()
        .map_err(|e| Error::Config(format!("parse hosted config: {e}")))
}

/// Resolve a possibly-relative `db_path` against the fetchira home dir.
pub fn resolve_db(home: &Path, db_path: &str) -> String {
    if Path::new(db_path).is_relative() {
        home.join(db_path).to_string_lossy().into_owned()
    } else {
        db_path.to_string()
    }
}

/// Resolve `"env:VAR"` against the environment; anything else is returned verbatim.
pub fn resolve_secret(s: &str) -> Result<String> {
    match s.strip_prefix("env:") {
        Some(var) => env_secret(var).ok_or_else(|| Error::Config(format!("missing env var {var}"))),
        None => crate::secrets::resolve(s).map_err(|e| Error::Config(e.to_string())),
    }
}

/// The plugin host that runs this install, from `FETCHIRA_MANAGED_BY`.
pub fn managed_by() -> Option<String> {
    std::env::var("FETCHIRA_MANAGED_BY")
        .ok()
        .filter(|host| !host.is_empty())
}

/// Who owns this binary's updates: the plugin host, or npm for a version-pinned launch.
pub fn update_owner() -> Option<String> {
    managed_by().or_else(|| {
        std::env::var("FETCHIRA_PINNED_BY")
            .ok()
            .filter(|owner| !owner.is_empty())
    })
}

pub fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((m.modified().ok()?, m.len()))
}

#[derive(Default)]
struct HomeEnv {
    // Names the startup load copied into the process env, where they keep their old values.
    loaded: HashSet<String>,
    vars: HashMap<String, String>,
}

static HOME_ENV: LazyLock<RwLock<HomeEnv>> = LazyLock::new(Default::default);

impl HomeEnv {
    fn new(vars: HashMap<String, String>, env: impl Fn(&str) -> Option<String>) -> Self {
        let loaded = vars.keys().filter(|k| env(k).is_none()).cloned().collect();
        Self { loaded, vars }
    }

    fn get(&self, name: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
        (!self.loaded.contains(name))
            .then(|| env(name))
            .flatten()
            .or_else(|| self.vars.get(name).cloned())
    }

    fn reload(&mut self, (vars, parsed): (HashMap<String, String>, bool)) -> bool {
        if parsed {
            self.vars = vars;
        }
        parsed
    }
}

/// The `.env` up to its first bad line, and whether it parsed to the end.
fn parse_env(path: &Path) -> (HashMap<String, String>, bool) {
    let _ = hosted_worker();
    let mut vars = HashMap::new();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => return (vars, e.kind() == std::io::ErrorKind::NotFound),
    };
    for item in dotenvy::Iter::new(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)) {
        let Ok((k, v)) = item else {
            return (vars, false);
        };
        if k == "FETCHIRA_HOSTED_WORKER" {
            std::eprintln!("hosted worker failed");
            std::process::exit(1);
        }
        vars.entry(k).or_insert(v);
    }
    (vars, true)
}

/// Load the home `.env` into the process env without overriding it; returns the file's stamp.
pub fn load_home_env(path: &Path) -> Option<(SystemTime, u64)> {
    let stamp = file_stamp(path);
    let env = HomeEnv::new(parse_env(path).0, |name| std::env::var(name).ok());
    for (name, v) in env.vars.iter().filter(|(k, _)| env.loaded.contains(*k)) {
        std::env::set_var(name, v);
    }
    *HOME_ENV.write().unwrap_or_else(PoisonError::into_inner) = env;
    stamp
}

/// Names copied into the process env from the home `.env` at startup.
pub fn loaded_home_env_keys() -> HashSet<String> {
    HOME_ENV
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .loaded
        .clone()
}

/// Re-read the home `.env` for `env_secret`; a file that fails to parse keeps the previous keys.
pub fn reload_home_env(path: &Path) {
    let parsed = parse_env(path);
    if !HOME_ENV
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .reload(parsed)
    {
        tracing::warn!(
            "{} does not parse; keeping its previous keys until it changes",
            path.display()
        );
    }
}

/// A key from the process environment, or from the home `.env` as last read.
fn env_secret(name: &str) -> Option<String> {
    HOME_ENV
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name, |name| std::env::var(name).ok())
}

pub fn gateway_mode() -> bool {
    env_secret("FETCHIRA_GATEWAY").as_deref() == Some("1")
}

pub fn public_url() -> Result<Option<reqwest::Url>> {
    env_secret("FETCHIRA_PUBLIC_URL")
        .map(|url| validate_public_url(&url))
        .transpose()
}

fn validate_public_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| Error::Config("FETCHIRA_PUBLIC_URL must be an HTTPS origin".into()))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(Error::Config(
            "FETCHIRA_PUBLIC_URL must be an HTTPS origin (HTTP is allowed on loopback)".into(),
        ));
    }
    Ok(url)
}

pub(crate) fn export_worker() -> bool {
    hosted_worker() && std::env::var("FETCHIRA_EXPORT_ONLY").as_deref() == Ok("1")
}

pub fn hosted_worker() -> bool {
    static WORKER: LazyLock<bool> =
        LazyLock::new(|| match std::env::var_os("FETCHIRA_HOSTED_WORKER") {
            None => false,
            Some(value) if value.is_empty() => false,
            Some(value) if value == "1" => true,
            Some(_) => {
                std::eprintln!("hosted worker failed");
                std::process::exit(1);
            }
        });
    *WORKER
}

#[cfg(test)]
mod tests {
    #[test]
    fn oauth_public_origin_validation() {
        for url in [
            "https://mcp.example.com",
            "https://mcp.example.com/",
            "http://127.0.0.1:3000",
            "http://localhost:3000",
            "http://[::1]:3000",
        ] {
            assert!(super::validate_public_url(url).is_ok(), "{url}");
        }
        for url in [
            "http://mcp.example.com",
            "https://user:password@mcp.example.com",
            "https://mcp.example.com/path",
            "https://mcp.example.com?query",
            "https://mcp.example.com#fragment",
            "",
        ] {
            assert!(super::validate_public_url(url).is_err(), "{url}");
        }
    }

    use super::*;

    #[test]
    fn save_replaces_privately_without_truncating_previous_file() {
        let home = std::env::temp_dir().join(format!("fetchira-config-{}", rand::random::<u64>()));
        std::fs::create_dir(&home).unwrap();
        let path = home.join("fetchira.toml");
        let previous = home.join("previous.toml");
        std::fs::write(&path, "original credentials").unwrap();
        std::fs::hard_link(&path, &previous).unwrap();
        save(&Config::default(), &path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "original credentials"
        );
        assert!(load(path.to_str().unwrap()).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let link = home.join("linked.toml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            save(&Config::default(), &link).unwrap();
            assert!(std::fs::symlink_metadata(link)
                .unwrap()
                .file_type()
                .is_symlink());
            let dangling = home.join("dangling.toml");
            std::os::unix::fs::symlink(home.join("missing.toml"), &dangling).unwrap();
            assert!(save(&Config::default(), &dangling).is_err());
            assert!(std::fs::symlink_metadata(dangling)
                .unwrap()
                .file_type()
                .is_symlink());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            write_atomic(&path, "client = true", false).unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let blocked = home.join("directory.toml");
        std::fs::create_dir(&blocked).unwrap();
        assert!(save(&Config::default(), &blocked).is_err());
        assert!(blocked.is_dir());
        assert!(!std::fs::read_dir(&home).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn secret_debug_is_redacted() {
        let remote = RemoteConfig {
            endpoint: Some("https://example.test/mcp".into()),
            api_key: Some("fk_live_secret".into()),
        };
        let account = Account {
            provider: ProviderKind::Tavily,
            label: "primary".into(),
            api_key: Some("tvly-secret".into()),
            proxy: Some("http://user:password@proxy.test".into()),
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: None,
        };
        assert!(!format!("{remote:?}").contains("fk_live_secret"));
        assert!(!format!("{account:?}").contains("tvly-secret"));
        assert!(!format!("{account:?}").contains("password"));
    }

    #[test]
    fn hosted_key_references_stay_literal() {
        let _guard = crate::secrets::env_lock();
        std::env::set_var("FETCHIRA_MASTER_KEY", "hosted-key-test");
        for key in ["env:FETCHIRA_MASTER_KEY", "enc:abc"] {
            let sealed = protect_hosted_key(key.into()).unwrap();
            assert_eq!(crate::secrets::decrypt(&sealed).unwrap(), key);
        }
        std::env::remove_var("FETCHIRA_MASTER_KEY");
    }

    #[test]
    fn hosted_protection_migrates_only_literal_keys() {
        let account = |label: &str, key: &str| Account {
            provider: ProviderKind::Tavily,
            label: label.into(),
            api_key: Some(key.into()),
            proxy: None,
            quota: None,
            reset: None,
            dr_quota: None,
            dr_reset: None,
            model: None,
        };
        let mut cfg = Config {
            accounts: vec![
                account("plain", "secret"),
                account("environment", "env:TAVILY_KEY"),
                account("encrypted", "enc:already"),
            ],
            ..Config::default()
        };
        assert!(protect_secrets_with(&mut cfg, |value| Ok(format!("enc:{value}"))).unwrap());
        assert_eq!(cfg.accounts[0].api_key.as_deref(), Some("enc:secret"));
        assert_eq!(cfg.accounts[1].api_key.as_deref(), Some("env:TAVILY_KEY"));
        assert_eq!(cfg.accounts[2].api_key.as_deref(), Some("enc:already"));
    }

    #[test]
    fn builtin_adds_keyless_providers_and_set_env_keys() {
        use ProviderKind::*;
        let kinds = |cfg: &Config| cfg.accounts.iter().map(|a| a.provider).collect::<Vec<_>>();
        let key = |cfg: &Config, kind| {
            let found: Vec<_> = cfg.accounts.iter().filter(|a| a.provider == kind).collect();
            assert_eq!(found.len(), 1);
            found[0].api_key.clone()
        };

        let cfg = builtin_with(|_| None);
        assert_eq!(kinds(&cfg), [Keenable, Jina, Openalex, Gdelt]);
        assert!(cfg.accounts.iter().all(|a| a.api_key.is_none()));
        assert_eq!(cfg.accounts[0].label, "keenable-1");
        assert!(cfg.priority.is_empty());

        let cfg = builtin_with(|var| {
            matches!(
                var,
                "TAVILY_API_KEY" | "GDELT_API_KEY" | "GEMINI_WEB_API_KEY"
            )
            .then(|| "set".into())
        });
        assert_eq!(kinds(&cfg), [Tavily, Keenable, Jina, Openalex, Gdelt]);
        assert_eq!(key(&cfg, Tavily).as_deref(), Some("env:TAVILY_API_KEY"));
        assert_eq!(cfg.accounts[0].label, "tavily-1");
        assert_eq!(key(&cfg, Gdelt), None);

        let cfg = builtin_with(|var| (var == "JINA_API_KEY").then(|| "set".into()));
        assert_eq!(key(&cfg, Jina), None);
        assert_eq!(cfg.accounts.len(), 4);

        let cfg = builtin_with(|var| {
            matches!(var, "TAVILY_API_KEY" | "JINA_API_KEY").then(|| " \t".into())
        });
        assert_eq!(kinds(&cfg), [Keenable, Jina, Openalex, Gdelt]);
        assert_eq!(key(&cfg, Jina), None);
    }

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn home_env_follows_the_file_but_set_variables_win() {
        let parent = |name: &str| matches!(name, "REAL" | "BOTH").then(|| "parent".to_string());
        let process = |name: &str| {
            parent(name).or_else(|| matches!(name, "GONE" | "SAME").then(|| "old".to_string()))
        };
        let mut env = HomeEnv::new(
            vars(&[("BOTH", "old"), ("GONE", "old"), ("SAME", "old")]),
            parent,
        );
        assert_eq!(env.get("REAL", process).as_deref(), Some("parent"));
        assert_eq!(env.get("BOTH", process).as_deref(), Some("parent"));
        assert_eq!(env.get("GONE", process).as_deref(), Some("old"));
        assert_eq!(env.get("ADDED", process), None);

        assert!(env.reload((
            vars(&[("BOTH", "new"), ("SAME", "new"), ("ADDED", "new")]),
            true
        )));
        assert_eq!(env.get("REAL", process).as_deref(), Some("parent"));
        assert_eq!(env.get("BOTH", process).as_deref(), Some("parent"));
        assert_eq!(env.get("GONE", process), None);
        assert_eq!(env.get("SAME", process).as_deref(), Some("new"));
        assert_eq!(env.get("ADDED", process).as_deref(), Some("new"));

        assert!(!env.reload((vars(&[("SAME", "half")]), false)));
        assert_eq!(env.get("SAME", process).as_deref(), Some("new"));
        assert_eq!(env.get("ADDED", process).as_deref(), Some("new"));
    }

    #[test]
    fn hosted_capture_requires_explicit_opt_in() {
        for txt in [
            "",
            "[debug_log]\nretention_hours = 12",
            "[debug_log]\nenabled = false",
        ] {
            assert!(!parse_hosted(txt).unwrap().debug_log.enabled);
        }
        let cfg = parse_hosted("[debug_log]\nenabled = true").unwrap();
        assert!(cfg.debug_log.enabled);
        let saved = toml::to_string(&cfg).unwrap();
        assert!(parse_hosted(&saved).unwrap().debug_log.enabled);
        assert!(toml::from_str::<Config>("").unwrap().debug_log.enabled);
    }

    #[test]
    fn parse_env_reads_up_to_the_first_bad_line() {
        let home = std::env::temp_dir().join(format!("fetchira-env-{}", rand::random::<u64>()));
        std::fs::create_dir(&home).unwrap();
        let path = home.join(".env");
        assert_eq!(parse_env(&path), (HashMap::new(), true));
        std::fs::write(&path, "\u{feff}A=1\n# note\nA=2\nB=\"two\"\n").unwrap();
        assert_eq!(parse_env(&path), (vars(&[("A", "1"), ("B", "two")]), true));
        std::fs::write(&path, "A=1\nB='open\nC=3\n").unwrap();
        assert_eq!(parse_env(&path), (vars(&[("A", "1")]), false));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn account_model_parses_and_omits_when_unset() {
        let cfg: Config = toml::from_str(
            r#"
[[account]]
provider = "chatgpt_web"
label = "chatgpt-1"
model = "gpt-5.4 high"

[[account]]
provider = "gemini_web"
label = "gemini-1"
"#,
        )
        .unwrap();
        assert_eq!(cfg.accounts[0].model.as_deref(), Some("gpt-5.4 high"));
        assert_eq!(cfg.accounts[1].model, None);
        let serialized = toml::to_string(&cfg).unwrap();
        assert!(serialized.contains("model = \"gpt-5.4 high\""));
        assert_eq!(serialized.matches("model =").count(), 1);
    }
}

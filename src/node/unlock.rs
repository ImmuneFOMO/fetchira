use anyhow::{ensure, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::keys::decode_key;
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeKeys {
    pub node: String,
    pub version: u32,
    pub disk: Zeroizing<String>,
    pub wrapping: Zeroizing<String>,
}

impl NodeKeys {
    fn validate(&self, node: &str) -> Result<()> {
        ensure!(
            self.node == node && !node.is_empty() && self.version > 0,
            "node key identity mismatch"
        );
        decode_key(&self.disk)?;
        decode_key(&self.wrapping)?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub listen: SocketAddr,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub client_ca: PathBuf,
    pub allowed_certificate: PathBuf,
    pub allowed_ip: IpAddr,
    pub keys: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    pub address: SocketAddr,
    pub server_name: String,
    pub server_ca: PathBuf,
    pub pinned_certificate: PathBuf,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub node: String,
}

fn certificate(path: &Path) -> Result<CertificateDer<'static>> {
    Ok(CertificateDer::from(std::fs::read(path)?))
}

fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::try_from(std::fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("invalid DER private key"))
}

fn roots(path: &Path) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate(path)?)?;
    Ok(roots)
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

impl Server {
    pub async fn serve(self, listener: TcpListener) -> Result<()> {
        disable_core_dumps()?;
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(&self.client_ca)?),
            provider(),
        )
        .build()?;
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![certificate(&self.certificate)?],
                private_key(&self.private_key)?,
            )?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let allowed = certificate(&self.allowed_certificate)?;
        let bytes = Zeroizing::new(std::fs::read(&self.keys)?);
        let keys = parse_keys(&bytes)?;
        keys.validate(&keys.node)?;
        let payload = Arc::new(Zeroizing::new(serde_json::to_vec(&keys)?));
        loop {
            let (socket, peer) = listener.accept().await?;
            if peer.ip().to_canonical() != self.allowed_ip.to_canonical() {
                continue;
            }
            let acceptor = acceptor.clone();
            let allowed = allowed.clone();
            let payload = payload.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), async move {
                    let mut tls = acceptor.accept(socket).await?;
                    ensure!(
                        tls.get_ref()
                            .1
                            .peer_certificates()
                            .and_then(|certs| certs.first())
                            == Some(&allowed),
                        "client certificate mismatch"
                    );
                    tls.write_all(payload.as_slice()).await?;
                    tls.shutdown().await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            });
        }
    }
}

impl Client {
    pub async fn fetch(&self) -> Result<NodeKeys> {
        disable_core_dumps()?;
        tokio::time::timeout(Duration::from_secs(10), async {
            let config = rustls::ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots(&self.server_ca)?)
                .with_client_auth_cert(
                    vec![certificate(&self.certificate)?],
                    private_key(&self.private_key)?,
                )?;
            let connector = TlsConnector::from(Arc::new(config));
            let socket = TcpStream::connect(self.address).await?;
            let mut tls = connector
                .connect(ServerName::try_from(self.server_name.clone())?, socket)
                .await?;
            ensure!(
                tls.get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|certs| certs.first())
                    == Some(&certificate(&self.pinned_certificate)?),
                "server certificate pin mismatch"
            );
            let mut bytes = Zeroizing::new(Vec::new());
            (&mut tls).take(4097).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() <= 4096, "oversized unlock response");
            let keys = parse_keys(&bytes)?;
            keys.validate(&self.node)?;
            Ok(keys)
        })
        .await
        .context("unlock endpoint timed out")?
    }
}

fn validate_swaps(swaps: &str, mut safe: impl FnMut(&str) -> bool) -> Result<()> {
    let mut lines = swaps.lines();
    ensure!(
        lines
            .next()
            .is_some_and(|line| line.split_whitespace().collect::<Vec<_>>()
                == ["Filename", "Type", "Size", "Used", "Priority"]),
        "invalid swap table"
    );
    for line in lines {
        let fields: Vec<_> = line.split_whitespace().collect();
        ensure!(
            fields.len() == 5 && safe(fields[0]),
            "unencrypted swap is not allowed"
        );
    }
    Ok(())
}

pub(super) fn ensure_safe_swap() -> Result<()> {
    validate_swaps(&std::fs::read_to_string("/proc/swaps")?, |device| {
        let Ok(path) = Path::new(device).canonicalize() else {
            return false;
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        if path.parent() != Some(Path::new("/dev")) {
            return false;
        }
        if name
            .strip_prefix("zram")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        {
            return true;
        }
        name.strip_prefix("dm-")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read_to_string(format!("/sys/block/{name}/dm/uuid"))
                .is_ok_and(|uuid| uuid.starts_with("CRYPT-"))
    })
}

#[cfg(target_os = "linux")]
fn private_tmpfs(parent: &Path) -> Result<()> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
    };
    ensure!(unsafe { libc::geteuid() } == 0, "unlock requires root");
    ensure!(
        parent.is_absolute() && parent.canonicalize()? == parent,
        "tmpfs path must be canonical"
    );
    let metadata = std::fs::metadata(parent)?;
    ensure!(
        metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "tmpfs parent must be root-owned and not writable by others"
    );
    let path = CString::new(parent.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    ensure!(
        unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } == 0,
        "cannot inspect tmpfs"
    );
    ensure!(
        unsafe { stat.assume_init() }.f_type == libc::TMPFS_MAGIC,
        "keys require tmpfs"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn private_tmpfs(_: &Path) -> Result<()> {
    anyhow::bail!("key installation requires Linux tmpfs")
}

pub fn install(keys: &NodeKeys, output: &Path) -> Result<()> {
    keys.validate(&keys.node)?;
    let parent = output.parent().context("output needs a parent")?;
    ensure_safe_swap()?;
    private_tmpfs(parent)?;
    ensure!(
        !output.exists(),
        "unlock output already exists; remove it before a fresh unlock"
    );
    #[cfg(unix)]
    {
        use std::{
            io::Write,
            os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        };
        let staging = parent.join(format!(".unlock-{}.tmp", rand::random::<u64>()));
        std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let result = (|| -> Result<()> {
            for (name, value) in [
                ("disk.key", Zeroizing::new(decode_key(&keys.disk)?.to_vec())),
                (
                    "wrapping.key",
                    Zeroizing::new(decode_key(&keys.wrapping)?.to_vec()),
                ),
                (
                    "version",
                    Zeroizing::new(keys.version.to_string().into_bytes()),
                ),
            ] {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o400)
                    .open(staging.join(name))?;
                file.write_all(&value)?;
                file.sync_all()?;
            }
            std::fs::File::open(&staging)?.sync_all()?;
            publish(&staging, output)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
    }
    Ok(())
}

fn parse_keys(bytes: &[u8]) -> Result<NodeKeys> {
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid node keys JSON"))
}

fn disable_core_dumps() -> Result<()> {
    #[cfg(unix)]
    {
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        ensure!(
            unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } == 0,
            "cannot disable core dumps"
        );
    }
    Ok(())
}

pub async fn command(args: Vec<String>) -> Result<()> {
    disable_core_dumps()?;
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["serve", config] => {
            let server: Server = serde_json::from_slice(&Zeroizing::new(std::fs::read(config)?)).map_err(|_| anyhow::anyhow!("invalid unlock configuration"))?;
            let listener = TcpListener::bind(server.listen).await?;
            server.serve(listener).await
        }
        ["fetch", config, output] => {
            let client: Client = serde_json::from_slice(&Zeroizing::new(std::fs::read(config)?)).map_err(|_| anyhow::anyhow!("invalid unlock configuration"))?;
            install(&client.fetch().await?, Path::new(output))
        }
        ["manual", node, input, output] => {
            let bytes = if *input == "-" {
                let mut bytes = Zeroizing::new(Vec::new());
                tokio::io::stdin().take(4097).read_to_end(&mut bytes).await?;
                bytes
            } else {
                Zeroizing::new(std::fs::read(input)?)
            };
            ensure!(bytes.len() <= 4096, "oversized unlock input");
            let keys = parse_keys(&bytes)?;
            keys.validate(node)?;
            install(&keys, Path::new(output))
        }
        _ => anyhow::bail!("usage: fetchira node-unlock serve CONFIG | fetch CONFIG OUTPUT | manual NODE FILE|- OUTPUT"),
    }
}

#[cfg(target_os = "linux")]
fn publish(staging: &Path, output: &Path) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let staging = CString::new(staging.as_os_str().as_bytes())?;
    let output = CString::new(output.as_os_str().as_bytes())?;
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            staging.as_ptr(),
            libc::AT_FDCWD,
            output.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn publish(_: &Path, _: &Path) -> Result<()> {
    anyhow::bail!("key installation requires Linux tmpfs")
}

#[cfg(test)]
mod swap_tests {
    use super::*;

    #[test]
    fn swap_table_requires_encrypted_or_memory_devices() {
        let header = "Filename\t\tType\tSize\tUsed\tPriority\n";
        assert!(validate_swaps(header, |_| false).is_ok());
        let safe = |device: &str| matches!(device, "/dev/zram0" | "/dev/dm-1");
        assert!(validate_swaps(
            &format!("{header}/dev/zram0 partition 1024 0 100\n/dev/dm-1 partition 1024 0 -2\n"),
            safe
        )
        .is_ok());
        for entry in [
            "/swapfile file 1024 0 -2",
            "/dev/sda2 partition 1024 0 -2",
            "/dev/dm-0 partition 1024 0 -2",
            "broken",
        ] {
            assert!(validate_swaps(&format!("{header}{entry}\n"), safe).is_err());
        }
        assert!(validate_swaps("", safe).is_err());
        assert!(validate_swaps("unexpected header\n", safe).is_err());
    }
}

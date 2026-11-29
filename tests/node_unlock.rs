use fetchira::node::{
    keys::{encode_key, random_key},
    unlock::{Client, NodeKeys, Server},
};
use std::{
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::Command,
};
use tokio::net::TcpListener;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

impl Fixture {
    fn openssl(&self, args: &[&str]) {
        let output = Command::new("openssl")
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn new() -> Self {
        let fixture =
            Self(std::env::temp_dir().join(format!("fetchira-unlock-{}", rand::random::<u64>())));
        std::fs::create_dir(&fixture.0).unwrap();
        fixture.openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "1",
            "-subj",
            "/CN=Test CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
        ]);
        fixture.openssl(&["x509", "-in", "ca.pem", "-outform", "DER", "-out", "ca.der"]);
        for (name, usage) in [
            ("server", "serverAuth"),
            ("client", "clientAuth"),
            ("wrong", "clientAuth"),
        ] {
            fixture.openssl(&[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &format!("{name}.key"),
                "-out",
                &format!("{name}.csr"),
                "-subj",
                "/CN=localhost",
            ]);
            std::fs::write(fixture.path("extensions"), format!("basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:localhost\nextendedKeyUsage={usage}\nkeyUsage=critical,digitalSignature,keyEncipherment\n")).unwrap();
            fixture.openssl(&[
                "x509",
                "-req",
                "-in",
                &format!("{name}.csr"),
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-days",
                "1",
                "-extfile",
                "extensions",
                "-out",
                &format!("{name}.pem"),
            ]);
            fixture.openssl(&[
                "x509",
                "-in",
                &format!("{name}.pem"),
                "-outform",
                "DER",
                "-out",
                &format!("{name}.der"),
            ]);
            fixture.openssl(&[
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                &format!("{name}.key"),
                "-outform",
                "DER",
                "-out",
                &format!("{name}.pk8"),
            ]);
        }
        fixture
    }

    fn server(&self, address: std::net::SocketAddr, allowed_ip: IpAddr) -> Server {
        Server {
            listen: address,
            certificate: self.path("server.der"),
            private_key: self.path("server.pk8"),
            client_ca: self.path("ca.der"),
            allowed_certificate: self.path("client.der"),
            allowed_ip,
            keys: self.path("keys.json"),
        }
    }

    fn client(&self, address: std::net::SocketAddr) -> Client {
        Client {
            address,
            server_name: "localhost".into(),
            server_ca: self.path("ca.der"),
            pinned_certificate: self.path("server.der"),
            certificate: self.path("client.der"),
            private_key: self.path("client.pk8"),
            node: "test-node".into(),
        }
    }
}

#[tokio::test]
async fn mtls_identity_outage_pin_and_restart() {
    let fixture = Fixture::new();
    let keys = NodeKeys {
        node: "test-node".into(),
        version: 1,
        disk: encode_key(&random_key()),
        wrapping: encode_key(&random_key()),
    };
    std::fs::write(
        fixture.path("keys.json"),
        serde_json::to_vec(&keys).unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = fixture.server(address, "::ffff:127.0.0.1".parse().unwrap());
    let task = tokio::spawn(server.serve(listener));
    let mut client = fixture.client(address);
    assert_eq!(client.fetch().await.unwrap().disk, keys.disk);
    assert_eq!(client.fetch().await.unwrap().wrapping, keys.wrapping);
    client.pinned_certificate = fixture.path("wrong.der");
    assert!(client.fetch().await.is_err());
    client.pinned_certificate = fixture.path("server.der");
    client.certificate = fixture.path("wrong.der");
    client.private_key = fixture.path("wrong.pk8");
    assert!(client.fetch().await.is_err());
    client = fixture.client(address);
    client.node = "foreign-node".into();
    assert!(client.fetch().await.is_err());
    task.abort();
    let _ = task.await;
    assert!(fixture.client(address).fetch().await.is_err());
    let listener = TcpListener::bind(address).await.unwrap();
    let server = fixture.server(address, "192.0.2.1".parse().unwrap());
    let task = tokio::spawn(server.serve(listener));
    assert!(fixture.client(address).fetch().await.is_err());
    task.abort();
    let _ = task.await;
    let listener = TcpListener::bind(address).await.unwrap();
    let server = fixture.server(address, IpAddr::V4(Ipv4Addr::LOCALHOST));
    let task = tokio::spawn(server.serve(listener));
    assert_eq!(
        fixture.client(address).fetch().await.unwrap().disk,
        keys.disk
    );
    task.abort();
    let _ = task.await;
    assert!(fetchira::node::unlock::install(&keys, Path::new("/tmp/keys")).is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn installs_only_in_private_tmpfs() {
    use std::os::unix::fs::MetadataExt;
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let output = PathBuf::from(format!("/run/fetchira-unlock-{}", rand::random::<u64>()));
    let keys = NodeKeys {
        node: "test-node".into(),
        version: 3,
        disk: encode_key(&[1; 32]),
        wrapping: encode_key(&[2; 32]),
    };
    let staging = output.with_file_name(format!(".unlock-{}.tmp", rand::random::<u64>()));
    std::fs::create_dir(&staging).unwrap();
    std::fs::write(staging.join("disk.key"), [1; 32]).unwrap();
    fetchira::node::unlock::install(&keys, &output).unwrap();
    assert!(staging.join("disk.key").exists());
    std::fs::remove_dir_all(staging).unwrap();
    assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o777, 0o700);
    for (name, bytes) in [
        ("disk.key", vec![1; 32]),
        ("wrapping.key", vec![2; 32]),
        ("version", b"3".to_vec()),
    ] {
        let path = output.join(name);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::metadata(path).unwrap().mode() & 0o777, 0o400);
    }
    assert!(fetchira::node::unlock::install(&keys, &output).is_err());
    std::fs::remove_dir_all(&output).unwrap();
    let input = output.with_extension("json");
    std::fs::write(&input, serde_json::to_vec(&keys).unwrap()).unwrap();
    let args = vec![
        "manual".into(),
        keys.node.clone(),
        input.to_string_lossy().into_owned(),
        output.to_string_lossy().into_owned(),
    ];
    fetchira::node::unlock::command(args).await.unwrap();
    assert_eq!(std::fs::read(output.join("disk.key")).unwrap(), vec![1; 32]);
    std::fs::remove_file(input).unwrap();
    std::fs::remove_dir_all(&output).unwrap();
}

#[test]
fn malformed_keys_do_not_leak_to_stderr() {
    let home = std::env::temp_dir().join(format!("unlock-errors-{}", rand::random::<u64>()));
    std::fs::create_dir(&home).unwrap();
    let sentinel = "SECRET_SENTINEL_MUST_NOT_LEAK";
    let input = home.join("keys.json");
    std::fs::write(&input, format!(r#"{{"version":"{sentinel}"}}"#)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fetchira"))
        .env("HOME", &home)
        .env("FETCHIRA_HOME", &home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(["node-unlock", "manual", "test-node"])
        .arg(&input)
        .arg(home.join("output"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid node keys JSON"), "{stderr}");
    assert!(!stderr.contains(sentinel));
    std::fs::remove_dir_all(home).unwrap();
}

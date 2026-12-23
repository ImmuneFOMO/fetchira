use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use tokio::io::{
    split, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, Instant};
use tokio_socks::tcp::Socks5Stream;

use crate::config::ProxyPool;
use crate::error::{Error, Result};
use crate::providers::chatgpt_browser::percent_decode;

/// Resolve the proxy pool to a list of `http://user:pass@ip:port` URLs.
/// Explicit `proxies` win; otherwise download the Webshare list.
pub async fn resolve_pool(pool: &ProxyPool, client: &reqwest::Client) -> Result<Vec<String>> {
    if !pool.proxies.is_empty() {
        return Ok(pool.proxies.iter().map(|p| normalize(p)).collect());
    }
    let Some(url) = &pool.webshare_url else {
        return Ok(Vec::new());
    };
    crate::outbound::validate_target(url)?;
    let body = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    Ok(body.lines().filter_map(parse_line).collect())
}

/// Webshare default line: `ip:port:username:password` (password may contain `:`).
fn parse_line(line: &str) -> Option<String> {
    let url = normalize(line);
    url.contains('@').then_some(url)
}

/// `ip:port:user:pass` / `user:pass:ip:port` → proxy URL; URLs and `host:port` pass through.
pub fn normalize(p: &str) -> String {
    let p = p.trim();
    if let Some((scheme, rest)) = p.split_once("://") {
        let rest = rest.trim_end_matches('/');
        return format!("{}://{rest}", scheme.to_ascii_lowercase());
    }
    if p.contains('@') {
        return p.to_string();
    }
    let [ip, port, user, pass] = p.splitn(4, ':').collect::<Vec<_>>()[..] else {
        return p.to_string();
    };
    // `split_auth` decodes the login, and here a % is just a %.
    let esc = |s: &str| s.replace('%', "%25");
    // reversed order needs a literal ip:port tail — hostname:port is ambiguous with ':' in passwords
    if ip.parse::<IpAddr>().is_err() {
        if let [rport, rip, cred] = p.rsplitn(3, ':').collect::<Vec<_>>()[..] {
            if rip.parse::<IpAddr>().is_ok() && rport.parse::<u16>().is_ok() {
                if let Some((u, pw)) = cred.split_once(':') {
                    return format!("http://{}:{}@{rip}:{rport}", esc(u), esc(pw));
                }
            }
        }
    }
    if port.parse::<u16>().is_ok() {
        return format!("http://{}:{}@{ip}:{port}", esc(user), esc(pass));
    }
    p.to_string()
}

/// Reject a specific proxy URL the router couldn't use, so a typo is caught when it's set instead
/// of silently failing every call through that account. `reqwest::Proxy::all` is too lenient on its
/// own (it swallows a bad scheme), so check the shape first: known scheme + `host:port`.
pub fn validate(proxy: &str) -> Result<()> {
    let bad = |msg: &str| {
        Error::Config(format!(
            "{msg} — expected [scheme://][user:pass@]host:port or ip:port:user:pass"
        ))
    };
    let proxy = &normalize(proxy);
    let (scheme, rest) = proxy.split_once("://").unwrap_or(("http", proxy));
    if !matches!(scheme, "http" | "https" | "socks5" | "socks5h") {
        return Err(bad(&format!("unsupported proxy scheme '{scheme}'")));
    }
    let host_port = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) if !p.ends_with(']') => (h, p),
        _ if proxy.starts_with("http://") || proxy.starts_with("https://") => (host_port, "80"),
        _ => return Err(bad("missing port")),
    };
    if host.is_empty() || port.parse::<u16>().is_err() {
        return Err(bad("bad host or port"));
    }
    let (url, login) = split_auth(proxy);
    if scheme.starts_with("socks") && login.is_some_and(|(_, pw)| pw.is_empty()) {
        return Err(bad("a SOCKS login needs a password"));
    }
    reqwest::Proxy::all(&url)?;
    Ok(())
}

/// One reqwest client per account: proxy is a client-level setting. Userinfo in the
/// URL is split out into explicit basic auth, since proxies are HTTP-CONNECT (`http://`).
pub fn build_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    if crate::config::hosted_worker() {
        if let Some(proxy) = proxy {
            crate::outbound::validate_proxy(proxy)?;
        }
    }
    let mut b =
        crate::outbound::secure(reqwest::Client::builder()).timeout(Duration::from_secs(60));
    if let Some(p) = proxy {
        validate(p)?;
        let (url, auth) = split_auth(p);
        let mut px = reqwest::Proxy::all(&url)?;
        if let Some((u, pw)) = auth {
            // reqwest decodes the login once more.
            px = px.basic_auth(&u.replace('%', "%25"), &pw.replace('%', "%25"));
        }
        b = b.proxy(px);
    }
    Ok(b.build()?)
}

pub(crate) fn split_auth(p: &str) -> (String, Option<(String, String)>) {
    // Chrome always looks names up at a SOCKS proxy, and reqwest garbles a local IPv6 answer.
    let p = normalize(p).replacen("socks5://", "socks5h://", 1);
    let (scheme, rest) = p.split_once("://").unwrap_or(("http", &p));
    if let Some((cred, host)) = rest.rsplit_once('@') {
        let (u, pw) = cred.split_once(':').unwrap_or((cred, ""));
        return (
            format!("{scheme}://{host}"),
            Some((percent_decode(u), percent_decode(pw))),
        );
    }
    (p, None)
}

/// v0.1.27's web client sent a URL's login as written, `%41` and all. Returns such a proxy as
/// `ip:port:user:pass`, which every version takes as it is, if it can be written so.
pub(crate) fn keep_login(p: &str) -> Option<String> {
    let (server, login) = split_auth(p);
    // Without an `@` it isn't a URL, and v0.1.27 had no SOCKS.
    if !p.contains('@') || server.starts_with("socks") {
        return None;
    }
    let url = normalize(p);
    let (cred, host) = url
        .split_once("://")
        .map_or(url.as_str(), |(_, rest)| rest)
        .rsplit_once('@')?;
    let (user, pass) = cred.split_once(':')?;
    let sent = Some((user.to_string(), pass.to_string()));
    let raw = format!("{host}:{user}:{pass}");
    (login != sent && split_auth(&raw) == (server, sent)).then_some(raw)
}

const SOCKS_WAIT: Duration = Duration::from_secs(15);

/// A SOCKS proxy that asks for a login.
pub(crate) struct SocksLogin {
    addr: String,
    user: String,
    pass: String,
}

impl SocksLogin {
    pub(crate) fn new(proxy: &str) -> Option<Self> {
        let (url, login) = split_auth(proxy);
        let (user, pass) = login?;
        let addr = url.strip_prefix("socks5h://")?.to_string();
        Some(Self { addr, user, pass })
    }

    /// The proxy looks `host` up, never this machine.
    pub(crate) async fn connect(&self, host: &str, port: u16) -> tokio_socks::Result<TcpStream> {
        let dial = async {
            let sock = TcpStream::connect(&self.addr).await?;
            sock.set_nodelay(true)?;
            let (user, pass) = (&self.user, &self.pass);
            Socks5Stream::connect_with_password_and_socket(sock, (host, port), user, pass).await
        };
        timeout(SOCKS_WAIT, dial)
            .await
            .unwrap_or(Err(tokio_socks::Error::ProxyServerUnreachable))
            .map(Socks5Stream::into_inner)
    }

    pub(crate) async fn relay(self) -> std::io::Result<Relay> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let pass = format!("{:032x}", rand::random::<u128>());
        let auth = format!("Basic {}", BASE64.encode(format!("fetchira:{pass}")));
        let shared = Arc::new((self, auth));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut tunnels = JoinSet::new();
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        let shared = shared.clone();
                        tunnels.spawn(async move { tunnel(client, &shared.0, &shared.1).await });
                    }
                    Err(_) => sleep(Duration::from_millis(100)).await,
                }
                while tunnels.try_join_next().is_some() {}
            }
        });
        Ok(Relay {
            url,
            login: ("fetchira".into(), pass),
            _tasks: tasks,
        })
    }
}

/// An HTTP proxy on loopback for Chrome, which can't log in to a SOCKS one. Dropping it closes the
/// port and every tunnel.
pub(crate) struct Relay {
    pub(crate) url: String,
    pub(crate) login: (String, String),
    _tasks: JoinSet<()>,
}

async fn request_head(client: &mut BufReader<TcpStream>) -> std::io::Result<String> {
    let mut head = String::new();
    let mut lines = client.take(16 * 1024);
    while !head.ends_with("\r\n\r\n") {
        if lines.read_line(&mut head).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(head)
}

/// `copy_bidirectional` would wait for ever on a proxy that ignores the browser's close.
async fn pump(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    closed: &OnceLock<Instant>,
) -> std::io::Result<()> {
    let mut buf = vec![0; 16 * 1024];
    loop {
        match timeout(SOCKS_WAIT, from.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(n) => to.write_all(&buf[..n?]).await?,
            Err(e) if closed.get().is_some_and(|at| at.elapsed() >= SOCKS_WAIT) => {
                return Err(e.into())
            }
            Err(_) => {}
        }
    }
    let _ = closed.set(Instant::now());
    to.shutdown().await
}

async fn tunnel(client: TcpStream, socks: &SocksLogin, auth: &str) -> std::io::Result<()> {
    client.set_nodelay(true)?;
    let mut client = BufReader::new(client);
    let head = timeout(Duration::from_secs(3), request_head(&mut client)).await??;
    // Any local process can reach the port.
    let known = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization")
                && crate::auth::constant_time_eq(value.trim(), auth)
        });
    let target = head
        .strip_prefix("CONNECT ")
        .and_then(|rest| rest.split(' ').next()?.rsplit_once(':'))
        .and_then(|(host, port)| Some((host.trim_matches(['[', ']']), port.parse().ok()?)));
    let refusal = match target {
        _ if !known => {
            "407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\""
        }
        None => "405 Method Not Allowed",
        Some((host, port)) => match socks.connect(host, port).await {
            Ok(site) => {
                client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
                let (from_client, to_client) = split(client);
                let (from_site, to_site) = split(site);
                let closed = OnceLock::new();
                return tokio::try_join!(
                    pump(from_client, to_site, &closed),
                    pump(from_site, to_client, &closed),
                )
                .map(drop);
            }
            Err(e) => {
                tracing::debug!("SOCKS proxy failed: {e}");
                "502 Bad Gateway"
            }
        },
    };
    let reply = format!("HTTP/1.1 {refusal}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    client.write_all(reply.as_bytes()).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn validate_accepts_and_rejects() {
        for ok in [
            "http://1.2.3.4:8080",
            "http://u:p@1.2.3.4:8080",
            "1.2.3.4:3128",
            "socks5://host.example:1080",
            "HTTP://u:p@host.example:8080/",
            "http://host.example",
            "https://[::1]/",
            "216.173.98.240:6242:evwhooua:ev23pxr8vuj6",
        ] {
            assert!(validate(ok).is_ok(), "should accept {ok}");
        }
        for bad in [
            "ht!tp://%%%bad",
            "socks4://u:p@1.2.3.4:1080",
            "1.2.3.4",
            "socks5://host.example",
            "socks5://token@host.example:1080",
            "http://",
            "http://host:notaport",
            "",
        ] {
            assert!(validate(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn split_auth_decodes_the_login() {
        assert_eq!(
            split_auth("http://user:p%40s%3As@h:80"),
            ("http://h:80".into(), Some(("user".into(), "p@s:s".into())))
        );
        assert_eq!(split_auth("socks5://h:1"), ("socks5h://h:1".into(), None));
        for raw in ["1.2.3.4:80:user:p%41", "user:p%41:1.2.3.4:80"] {
            let login = Some(("user".into(), "p%41".into()));
            assert_eq!(split_auth(raw), ("http://1.2.3.4:80".into(), login));
        }
    }

    #[test]
    fn a_login_saved_by_v0_1_27_keeps_its_percent_signs() {
        for (saved, kept) in [
            ("http://user:p%41@1.2.3.4:80", Some("1.2.3.4:80:user:p%41")),
            ("HTTP://user:p%41@h:80/", Some("h:80:user:p%41")),
            ("user:p%41@h:80", Some("h:80:user:p%41")),
            ("https://user:p%41@h:443", None),
            ("http://user:p@%41@h:80", None),
            ("http://user:p%41@[::1]:80", None),
            ("http://user:100%@h:80", None),
            ("http://token%41@h:80", None),
            ("socks5://user:p%41@h:80", None),
            ("1.2.3.4:80:user:p%41", None),
            ("pool", None),
        ] {
            assert_eq!(keep_login(saved).as_deref(), kept, "{saved}");
            if let Some(kept) = kept {
                let pass = split_auth(kept).1.unwrap().1;
                assert!(saved.contains(&format!(":{pass}@")), "{kept}");
                assert_eq!(keep_login(kept), None, "{kept}");
            }
        }
        assert_eq!(split_auth("http://u:%+1@h:80").1.unwrap().1, "%+1");
    }

    pub(crate) async fn socks_handshake(sock: &mut TcpStream) -> Option<String> {
        let mut buf = [0; 512];
        let _ = sock.read(&mut buf).await;
        sock.write_all(&[5, 2]).await.ok()?;
        let n = sock.read(&mut buf).await.ok()?;
        let known = buf[..n] == *b"\x01\x04user\x05p@%41";
        sock.write_all(&[1, u8::from(!known)]).await.ok()?;
        let n = sock.read(&mut buf).await.ok().filter(|_| known)?;
        assert_eq!(buf[..4], [5, 1, 0, 3]);
        sock.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
        Some(String::from_utf8_lossy(&buf[5..n - 2]).into_owned())
    }

    #[tokio::test]
    async fn both_clients_speak_socks5() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!(
            "socks5h://user:p%40%2541@{}",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let host = socks_handshake(&mut sock).await;
                assert_eq!(host.as_deref(), Some("example.invalid"));
                let _ = sock.read(&mut [0; 512]).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        let api = build_client(Some(&proxy)).unwrap();
        let web = crate::web::build_client(&[], &Default::default(), Some(&proxy)).unwrap();
        let url = "http://example.invalid/";
        let text = api.get(url).send().await.unwrap().text().await.unwrap();
        assert_eq!(text, "ok");
        let text = web.get(url).send().await.unwrap().text().await.unwrap();
        assert_eq!(text, "ok");
    }

    /// Echoes a whole upload once the sender has closed its side.
    async fn echo_proxy() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if socks_handshake(&mut sock).await? == "silent.invalid" {
                        std::future::pending::<()>().await;
                    }
                    let mut body = Vec::new();
                    sock.read_to_end(&mut body).await.ok()?;
                    sock.write_all(&body).await.ok()
                });
            }
        });
        addr
    }

    async fn ask(relay: &Relay, request: &str, pass: &str) -> (TcpStream, String) {
        let addr = relay.url.strip_prefix("http://").unwrap();
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let login = BASE64.encode(format!("{}:{pass}", relay.login.0));
        let head = format!("{request} HTTP/1.1\r\nproxy-authorization: Basic {login}\r\n\r\n");
        sock.write_all(head.as_bytes()).await.unwrap();
        let mut reply = [0; 512];
        let n = sock.read(&mut reply).await.unwrap();
        let reply = String::from_utf8_lossy(&reply[9..12]).into_owned();
        assert!(n > 12);
        (sock, reply)
    }

    #[tokio::test]
    async fn a_relay_tunnels_only_for_its_browser() {
        let addr = echo_proxy().await;
        let start = |login: &str, addr: &str| {
            SocksLogin::new(&format!("socks5://{login}@{addr}"))
                .unwrap()
                .relay()
        };
        let relay = start("user:p%40%2541", &addr).await.unwrap();
        let (site, pass) = ("CONNECT example.invalid:443", relay.login.1.clone());
        assert_eq!(ask(&relay, site, "guess").await.1, "407");
        assert_eq!(ask(&relay, "GET http://a.invalid/", &pass).await.1, "405");

        let (sock, reply) = ask(&relay, site, &pass).await;
        assert_eq!(reply, "200");
        let (mut deaf, _) = ask(&relay, "CONNECT silent.invalid:443", &pass).await;
        deaf.shutdown().await.unwrap();
        tokio::time::pause();
        sleep(SOCKS_WAIT * 3).await;
        tokio::time::resume();
        let ended = timeout(Duration::from_secs(1), deaf.read(&mut [0; 1])).await;
        assert_eq!(ended.unwrap().unwrap_or(0), 0);

        let upload = vec![7; 3 << 20];
        let (mut from, mut to) = sock.into_split();
        let sent = upload.clone();
        tokio::spawn(async move {
            to.write_all(&sent).await.unwrap();
            to.shutdown().await.unwrap();
        });
        let mut back = Vec::new();
        from.read_to_end(&mut back).await.unwrap();
        assert!(back == upload);

        let (mut open, _) = ask(&relay, site, &pass).await;
        let port = relay.url.strip_prefix("http://").unwrap().to_string();
        drop(relay);
        assert_eq!(open.read(&mut [0; 1]).await.unwrap_or(0), 0);
        assert!(TcpStream::connect(port).await.is_err());

        let wrong = start("user:guess", &addr).await.unwrap();
        assert_eq!(ask(&wrong, site, &wrong.login.1).await.1, "502");
        let dead = start("user:p", "127.0.0.1:9").await.unwrap();
        assert_eq!(ask(&dead, site, &dead.login.1).await.1, "502");
    }

    #[test]
    fn normalize_webshare_line() {
        assert_eq!(
            normalize("1.2.3.4:6242:user:pa:ss"),
            "http://user:pa:ss@1.2.3.4:6242"
        );
        for reversed in ["user:pa:ss:1.2.3.4:6242", "user:1234:1.2.3.4:6242"] {
            let url = normalize(reversed);
            assert!(url.ends_with("@1.2.3.4:6242"), "{reversed} -> {url}");
            assert!(url.starts_with("http://user:"), "{reversed} -> {url}");
        }
        for unchanged in [
            "http://u:p@h:80",
            "u:p@h:80",
            "host.example:8080",
            "[::1]:8080",
        ] {
            assert_eq!(normalize(unchanged), unchanged);
        }
    }
}

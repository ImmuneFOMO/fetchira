use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const BLOCKED: &str = "outbound target unavailable";

fn filter(addrs: impl Iterator<Item = SocketAddr>) -> std::io::Result<Vec<SocketAddr>> {
    let addrs: Vec<_> = addrs
        .filter(|a| !crate::invoke::blocked_ip(a.ip()))
        .collect();
    if addrs.is_empty() {
        return Err(std::io::Error::other(BLOCKED));
    }
    Ok(addrs)
}

#[derive(Default)]
struct Resolver {
    #[cfg(test)]
    addresses: Option<Vec<SocketAddr>>,
}

async fn resolve(host: String) -> std::io::Result<Vec<SocketAddr>> {
    crate::invoke::validate_url(&format!("http://{host}/"))
        .map_err(|_| std::io::Error::other(BLOCKED))?;
    let addrs = tokio::net::lookup_host((host.as_str(), 0))
        .await
        .map_err(|_| std::io::Error::other(BLOCKED))?;
    filter(addrs)
}

// A hosted worker never looks: the answer would tell internal names apart.
pub(crate) async fn no_such_host(host: &str) -> bool {
    !crate::config::hosted_worker()
        && absent(host, |name| async move {
            tokio::net::lookup_host((name, 0)).await.map(drop)
        })
        .await
}

// macOS says "no such name" when it is offline too, so a known name has to resolve.
async fn absent<F>(host: &str, lookup: impl Fn(String) -> F) -> bool
where
    F: std::future::Future<Output = std::io::Result<()>>,
{
    let check = async {
        lookup(host.into()).await.is_err_and(|e| no_record(&e))
            && lookup("example.com".into()).await.is_ok()
    };
    tokio::time::timeout(Duration::from_secs(2), check)
        .await
        .unwrap_or(false)
}

// The standard library keeps only the resolver's text: macOS, then glibc.
fn no_record(e: &std::io::Error) -> bool {
    let text = e.to_string();
    [
        "nodename nor servname provided",
        "Name or service not known",
        "No address associated with hostname",
    ]
    .iter()
    .any(|m| text.contains(m))
}

impl Resolver {
    fn lookup(&self, host: String) -> reqwest::dns::Resolving {
        #[cfg(test)]
        if let Some(addresses) = self.addresses.clone() {
            return Box::pin(async move {
                Ok(Box::new(filter(addresses.into_iter())?.into_iter()) as reqwest::dns::Addrs)
            });
        }
        Box::pin(
            async move { Ok(Box::new(resolve(host).await?.into_iter()) as reqwest::dns::Addrs) },
        )
    }
}

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.lookup(name.as_str().to_owned())
    }
}

impl wreq::dns::Resolve for Resolver {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        self.lookup(name.as_str().to_owned())
    }
}

pub(crate) fn secure(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if !crate::config::hosted_worker() {
        return builder;
    }
    builder
        .no_proxy()
        .dns_resolver(Arc::new(Resolver::default()))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if crate::invoke::validate_url(attempt.url().as_str()).is_err() {
                attempt.error(BLOCKED)
            } else if attempt.previous().len() >= 10 {
                attempt.error("redirect limit exceeded")
            } else {
                attempt.follow()
            }
        }))
}

pub(crate) fn secure_web(builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
    if !crate::config::hosted_worker() {
        return builder;
    }
    builder
        .no_proxy()
        .dns_resolver(Arc::new(Resolver::default()))
        .redirect(wreq::redirect::Policy::custom(|attempt| {
            if crate::invoke::validate_url(attempt.url().as_str()).is_err() {
                attempt.error(BLOCKED)
            } else if attempt.previous().len() >= 10 {
                attempt.error("redirect limit exceeded")
            } else {
                attempt.follow()
            }
        }))
}

pub(crate) fn validate_target(url: &str) -> crate::Result<()> {
    if crate::config::hosted_worker() {
        crate::invoke::validate_url(url)
            .map_err(|_| crate::Error::Config("outbound target unavailable".into()))?;
    }
    Ok(())
}

pub(crate) fn validate_proxy(proxy: &str) -> crate::Result<()> {
    let (url, _) = crate::proxy::split_auth(proxy);
    let url = if url.contains("://") {
        url
    } else {
        format!("http://{url}")
    };
    crate::invoke::validate_url(&url)
        .map_err(|_| crate::Error::Config("outbound proxy unavailable".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    #[test]
    fn a_socks_proxy_stays_out_of_hosted_workers() {
        assert!(validate_proxy("http://u:p@proxy.example:1080").is_ok());
        for p in ["socks5://proxy.example:1080", "socks5h://u:p@1.2.3.4:1080"] {
            assert!(validate_proxy(p).is_err(), "{p}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_working_resolver_proves_a_host_absent() {
        let gone = Some("failed to lookup address information: Name or service not known");
        let busy =
            Some("failed to lookup address information: Temporary failure in name resolution");
        for (host, known, proof) in [
            (gone, None, true),
            (gone, gone, false),
            (busy, None, false),
            (None, None, false),
        ] {
            let out = absent("gone.test", |name| async move {
                match if name == "gone.test" { host } else { known } {
                    Some(text) => Err(std::io::Error::other(text)),
                    None => Ok(()),
                }
            })
            .await;
            assert_eq!(out, proof, "{host:?} {known:?}");
        }
        assert!(!absent("gone.test", |_| std::future::pending()).await);
    }

    #[tokio::test]
    async fn hosted_guards() {
        let worker = crate::config::hosted_worker();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        if !worker {
            assert!(secure(reqwest::Client::builder())
                .build()
                .unwrap()
                .get(server.uri())
                .send()
                .await
                .is_ok());
            assert!(secure_web(wreq::Client::builder())
                .build()
                .unwrap()
                .get(server.uri())
                .send()
                .await
                .is_ok());
            assert!(crate::proxy::build_client(Some(&server.uri()))
                .unwrap()
                .get("http://public.test/")
                .send()
                .await
                .is_ok());
            let home =
                std::env::temp_dir().join(format!("fetchira-outbound-{}", std::process::id()));
            std::fs::create_dir_all(&home).unwrap();
            let path = std::env::join_paths(
                std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .filter(|p| !p.ends_with(".local/bin")),
            )
            .unwrap();
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["outbound::tests::hosted_guards", "--exact", "--nocapture"])
                .env("FETCHIRA_HOSTED_WORKER", "1")
                .env("FETCHIRA_REQUIRE_BROWSER", "1")
                .env("HOME", &home)
                .env("FETCHIRA_HOME", &home)
                .env("PATH", path)
                .output()
                .await
                .unwrap();
            std::fs::remove_dir_all(home).unwrap();
            assert!(
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        assert!(crate::web::detect_browser().is_none());
        assert!(crate::web::require_browser().is_ok());
        assert!(!no_such_host("gone.invalid").await);
        for target in [
            "http://127.0.0.1/",
            "http://[fd00:ec2::254]/",
            "file:///etc/passwd",
        ] {
            assert!(validate_target(target).is_err());
        }
        assert!(validate_target("https://8.8.8.8/").is_ok());
        assert!(crate::proxy::build_client(Some("http://8.8.8.8:80")).is_ok());
        assert!(crate::proxy::build_client(Some("8.8.8.8:80")).is_ok());
        for proxy in [
            "http://127.0.0.1:80",
            "127.0.0.1:80",
            "http://[fd00:ec2::254]:80",
        ] {
            assert!(crate::proxy::build_client(Some(proxy)).is_err());
            assert!(crate::web::build_client(&[], &Default::default(), Some(proxy)).is_err());
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "::1",
            "::ffff:127.0.0.1",
            "fd00:ec2::254",
        ] {
            let resolver = Arc::new(Resolver {
                addresses: Some(vec![SocketAddr::new(ip.parse().unwrap(), 0)]),
            });
            let client = secure(reqwest::Client::builder())
                .dns_resolver(resolver.clone())
                .build()
                .unwrap();
            let error = client.get("http://public.test/").send().await.unwrap_err();
            assert!(format!("{error:?}").contains(BLOCKED));
            assert_eq!(
                crate::Error::from(error).to_string(),
                "outbound request failed"
            );
            let client = secure_web(wreq::Client::builder())
                .dns_resolver(resolver)
                .build()
                .unwrap();
            let error = client.get("http://public.test/").send().await.unwrap_err();
            assert!(format!("{error:?}").contains(BLOCKED));
        }
        let resolver = Arc::new(Resolver {
            addresses: Some(vec![*server.address()]),
        });
        let proxy = format!("http://private.test:{}", server.address().port());
        let client = secure(reqwest::Client::builder())
            .proxy(reqwest::Proxy::all(&proxy).unwrap())
            .dns_resolver(resolver.clone())
            .build()
            .unwrap();
        assert!(client.get("http://public.test/").send().await.is_err());
        let client = secure_web(wreq::Client::builder())
            .proxy(wreq::Proxy::all(&proxy).unwrap())
            .dns_resolver(resolver)
            .build()
            .unwrap();
        assert!(client.get("http://public.test/").send().await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
        let resolver = Resolver {
            addresses: Some(vec![
                "127.0.0.1:0".parse().unwrap(),
                "8.8.8.8:0".parse().unwrap(),
            ]),
        };
        let addresses: Vec<_> = resolver
            .lookup("public.test".into())
            .await
            .unwrap()
            .collect();
        assert_eq!(addresses, ["8.8.8.8:0".parse::<SocketAddr>().unwrap()]);
        for target in ["http://127.0.0.1/", "http://[fd00:ec2::254]/"] {
            let redirect = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(302).insert_header("Location", target))
                .mount(&redirect)
                .await;
            let addr = redirect.address();
            let url = format!("http://public.test:{}/", addr.port());
            let client = secure(reqwest::Client::builder())
                .resolve("public.test", *addr)
                .build()
                .unwrap();
            let error = client.get(&url).send().await.unwrap_err();
            assert!(format!("{error:?}").contains(BLOCKED));
            let client = secure_web(wreq::Client::builder())
                .resolve("public.test", *addr)
                .build()
                .unwrap();
            let error = client.get(&url).send().await.unwrap_err();
            assert!(format!("{error:?}").contains(BLOCKED));
            assert_eq!(redirect.received_requests().await.unwrap().len(), 2);
        }
    }
}

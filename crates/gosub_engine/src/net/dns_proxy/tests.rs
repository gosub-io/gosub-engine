use super::*;
use crate::net::protocols::socks::testing::{proxy as socks_proxy, Behaviour};
use crate::net::proxy_vars::ProxyVars;
use std::net::IpAddr;
use tokio::net::TcpListener;

/// The proxies of the variables in `set`.
fn dns(set: &[(&str, &str)]) -> Option<Arc<dyn Proxies>> {
    ProxyVars::read(|name| set.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string())).for_dns()
}

const SERVER: &str = "192.0.2.53:853";

/// The host of the proxy that covers `server`, "direct", or the error.
fn covering(proxies: &dyn Proxies, server: &str, name: Option<&str>, https: bool) -> String {
    let server = DnsServer {
        addr: server.parse().unwrap(),
        name,
        https,
    };
    match proxies.covering(&server) {
        Ok(Some(proxy)) => proxy.host().to_string(),
        Ok(None) => "direct".into(),
        Err(why) => why,
    }
}

/// DoH is https; DoT and plain DNS are covered by `ALL_PROXY` only.
#[test]
fn which_variable_covers_a_dns_server() {
    let http = ("HTTP_PROXY", "http://h.test");
    let https = ("HTTPS_PROXY", "http://s.test");
    let all = ("ALL_PROXY", "socks5://a.test");
    for (set, doh, other) in [
        (&[https][..], "s.test", "direct"),
        (&[all], "a.test", "a.test"),
        (&[http, https, all], "s.test", "a.test"),
        (&[http, all], "a.test", "a.test"),
    ] {
        let proxies = dns(set).unwrap();
        assert_eq!(covering(&*proxies, SERVER, Some("dns.test"), true), doh, "{set:?}");
        assert_eq!(covering(&*proxies, SERVER, Some("dns.test"), false), other, "{set:?}");
        assert_eq!(covering(&*proxies, SERVER, None, false), other, "{set:?}");
    }
    assert!(dns(&[]).is_none());
    assert!(dns(&[http, ("NO_PROXY", "*")]).is_none());
}

/// The fallback prompt gets the hosts of the proxies that can cover a DNS server, and no other.
#[test]
fn the_hosts_of_the_proxies_for_dns() {
    let set = [
        ("HTTP_PROXY", "http://h.test"),
        ("HTTPS_PROXY", "s.test:3128"),
        ("ALL_PROXY", "socks5://user:pw@a.test"),
    ];
    let vars = ProxyVars::read(|name| set.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string()));
    assert_eq!(vars.dns_proxy_hosts(), ["s.test", "a.test"]);
    assert!(ProxyVars::default().dns_proxy_hosts().is_empty());
}

#[test]
fn no_proxy_names_the_server_by_address_or_name() {
    for (list, direct) in [
        ("192.0.2.53", true),
        ("192.0.2.0/24", true),
        ("192.0.2.53:853", true),
        ("192.0.2.53:443", false),
        ("dns.test", true),
        (".test", true),
        ("*", true),
        ("other.test,192.0.2.54", false),
        ("53:853", false),
        ("2.53:853", false),
    ] {
        let proxies = dns(&[("ALL_PROXY", "socks5://a.test"), ("NO_PROXY", list)]).unwrap();
        let wanted = if direct { "direct" } else { "a.test" };
        assert_eq!(covering(&*proxies, SERVER, Some("dns.test"), false), wanted, "{list}");
    }
    // Without a name only the address counts.
    let proxies = dns(&[("ALL_PROXY", "socks5://a.test"), ("NO_PROXY", "dns.test")]).unwrap();
    assert_eq!(covering(&*proxies, SERVER, None, false), "a.test");
}

/// A value that names no usable proxy gives the reason, never a direct connection, and without
/// the credentials. One that does not apply changes nothing.
#[test]
fn an_unusable_value_is_no_direct_connection() {
    let bad = "socks://alice:secret@a.test";
    let proxies = dns(&[("ALL_PROXY", bad), ("HTTPS_PROXY", "http://s.test")]).unwrap();
    assert_eq!(covering(&*proxies, SERVER, Some("dns.test"), true), "s.test");
    let why = covering(&*proxies, SERVER, Some("dns.test"), false);
    assert!(
        why.contains("ALL_PROXY") && !why.contains("secret") && !why.contains("alice"),
        "{why}"
    );
    let proxies = dns(&[("HTTPS_PROXY", "http://${PROXY_HOST}:1")]).unwrap();
    let why = covering(&*proxies, SERVER, Some("dns.test"), true);
    assert!(why.contains("HTTPS_PROXY"), "{why}");
    let why = |list| {
        let proxies = dns(&[("ALL_PROXY", bad), ("NO_PROXY", list)]).unwrap();
        covering(&*proxies, SERVER, None, false)
    };
    assert_eq!(why("192.0.2.53"), "direct");
}

/// An IPv6 server's address, however it is spelled.
#[test]
fn no_proxy_names_an_ipv6_server_in_any_spelling() {
    for (list, direct) in [
        ("[2001:db8::1]:853", true),
        ("[2001:DB8:0:0:0:0:0:1]:853", true),
        ("2001:db8:0:0:0:0:0:1", true),
        ("[2001:db8:0:0:0:0:0:1]:443", false),
        ("[2001:db8::2]:853", false),
    ] {
        let proxies = dns(&[("ALL_PROXY", "socks5://a.test"), ("NO_PROXY", list)]).unwrap();
        let through = covering(&*proxies, "[2001:db8::1]:853", None, false);
        assert_eq!(through == "direct", direct, "{list}");
    }
}

/// The proxy of `value`, asked for a tunnel to `SERVER` at loopback.
async fn tunnel(value: &str) -> Result<Tunnel, TunnelError> {
    tunnel_to(value, SERVER).await
}

async fn tunnel_to(value: &str, server: &str) -> Result<Tunnel, TunnelError> {
    let proxies = dns(&[("ALL_PROXY", value)]).unwrap();
    let addr = server.parse().unwrap();
    let server = DnsServer {
        addr,
        name: None,
        https: false,
    };
    let proxy = proxies.covering(&server).unwrap().unwrap();
    proxy.tunnel(vec!["127.0.0.1:0".parse().unwrap()], addr).await
}

/// A server that sends back what it gets, once.
async fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 5];
        stream.read_exact(&mut buf).await.unwrap();
        stream.write_all(&buf).await.unwrap();
    });
    port
}

async fn echoes(mut tunnel: Tunnel) {
    tunnel.write_all(b"hello").await.unwrap();
    let mut buf = [0; 5];
    tunnel.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello");
}

/// A SOCKS proxy is asked for the server by address.
#[tokio::test]
async fn a_tunnel_through_a_socks_proxy() {
    for (scheme, userinfo, behaviour) in [
        ("socks5", "", Behaviour::Open),
        ("socks5h", "user:pass@", Behaviour::Credentials),
        ("socks4", "", Behaviour::Open),
    ] {
        let (port, seen) = socks_proxy(behaviour, Some(echo().await)).await;
        let tunnel = tunnel(&format!("{scheme}://{userinfo}proxy.test:{port}")).await;
        echoes(tunnel.unwrap_or_else(|e| panic!("{scheme}: {e:?}"))).await;
        let seen = seen.await.unwrap().unwrap();
        assert_eq!((seen.kind, seen.host.as_str(), seen.port), (1, "192.0.2.53", 853));
    }
}

/// An http proxy that answers a `CONNECT` with `answer` and then relays to `relay`. Gives its
/// port and what it was sent.
async fn http_proxy(answer: &'static [u8], relay: Option<u16>) -> (u16, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_connect(stream, answer, relay).await
    });
    (port, task)
}

async fn serve_connect(mut stream: impl AsyncRead + AsyncWrite + Unpin, answer: &[u8], relay: Option<u16>) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let _ = stream.write_all(answer).await;
    let _ = stream.flush().await;
    if let Some(port) = relay {
        #[allow(clippy::disallowed_methods)] // an address
        let mut server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut server).await;
    }
    String::from_utf8(head).unwrap()
}

const OK: &[u8] = b"HTTP/1.1 200 Connection established\r\nVia: x\r\n\r\n";

#[tokio::test]
async fn a_tunnel_through_an_http_proxy() {
    for (userinfo, server, authorization) in [
        ("", SERVER, None),
        ("", "[2001:db8::1]:443", None),
        ("user:p%40ss@", SERVER, Some("Basic dXNlcjpwQHNz")),
        ("token@", SERVER, Some("Basic dG9rZW46")),
    ] {
        let (port, seen) = http_proxy(OK, Some(echo().await)).await;
        let tunnel = tunnel_to(&format!("http://{userinfo}proxy.test:{port}"), server).await;
        echoes(tunnel.unwrap_or_else(|e| panic!("{userinfo}: {e:?}"))).await;
        let mut wanted = format!("CONNECT {server} HTTP/1.1\r\nHost: {server}\r\n");
        if let Some(value) = authorization {
            wanted.push_str(&format!("Proxy-Authorization: {value}\r\n"));
        }
        assert_eq!(seen.await.unwrap(), wanted + "\r\n");
    }
}

/// Informational answers come before the one that counts.
#[tokio::test]
async fn an_http_proxy_may_send_informational_answers_first() {
    let answer = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 200 OK\r\n\r\n";
    let (port, _) = http_proxy(answer, Some(echo().await)).await;
    echoes(tunnel(&format!("http://proxy.test:{port}")).await.unwrap()).await;
}

/// What a proxy that was reached can answer besides a tunnel.
#[tokio::test]
async fn a_proxy_that_says_no_refuses_the_tunnel() {
    let long: &'static [u8] = Box::leak(vec![b'x'; MAX_HEAD_BYTES + 1].into_boxed_slice());
    let hints: &'static [u8] = Box::leak(b"HTTP/1.1 103 Early Hints\r\n\r\n".repeat(1000).into_boxed_slice());
    for (answer, why) in [
        (hints, "too long"),
        (b"HTTP/1.1 101 Switching Protocols\r\n\r\n", "status 101"),
        (
            b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 403 Forbidden\r\n\r\n",
            "status 403",
        ),
        (&b"HTTP/1.1 403 Forbidden\r\n\r\n"[..], "status 403"),
        (b"HTTP/1.1 502 Bad Gateway\r\n\r\n", "status 502"),
        (b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n", "status 407"),
        (b"220 smtp.test\r\n\r\n", "other than HTTP"),
        (long, "too long"),
    ] {
        let (port, _) = http_proxy(answer, None).await;
        match tunnel(&format!("http://proxy.test:{port}")).await {
            Err(TunnelError::Refused(told)) => assert!(told.contains(why), "{told}"),
            other => panic!("{why}: {:?}", other.map(|_| ())),
        }
    }
    let (port, _) = socks_proxy(Behaviour::Refuse, None).await;
    match tunnel(&format!("socks5://proxy.test:{port}")).await {
        Err(TunnelError::Refused(told)) => assert!(told.contains("connection refused"), "{told}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    // SOCKS4 has no IPv6.
    let (port, _) = socks_proxy(Behaviour::Open, None).await;
    let six = tunnel_to(&format!("socks4://proxy.test:{port}"), "[2001:db8::1]:443").await;
    assert!(matches!(six, Err(TunnelError::Refused(_))));
}

/// A proxy that is not there, or goes away, is no refusal.
#[tokio::test]
async fn a_proxy_that_is_not_there_is_not_a_refusal() {
    let (_closed, port) = gosub_dns::test_server::closed_port().unwrap();
    for scheme in ["http", "https", "socks5"] {
        match tunnel(&format!("{scheme}://proxy.test:{port}")).await {
            Err(TunnelError::Connection(e)) => assert_eq!(e.kind(), ErrorKind::ConnectionRefused),
            other => panic!("{scheme}: {:?}", other.map(|_| ())),
        }
    }
    let (port, _) = http_proxy(b"HTTP/1.1 20", None).await;
    let cut = tunnel(&format!("http://proxy.test:{port}")).await;
    assert!(matches!(cut, Err(TunnelError::Connection(_))));
}

/// The connection to an `https://` proxy is over TLS, and its certificate is checked.
#[tokio::test]
async fn a_tunnel_through_an_https_proxy() {
    let (ca, server) = gosub_dns::test_server::certificates(&["proxy.test"], false);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(ca)).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let trusting = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    for trusted in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&server));
        let relay = echo().await;
        let seen = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            Some(serve_connect(acceptor.accept(stream).await.ok()?, OK, Some(relay)).await)
        });
        let url = Url::parse(&format!("https://proxy.test:{port}")).unwrap();
        let mut proxy = HttpProxy::new(&url).unwrap();
        if trusted {
            proxy.tls = Some(Arc::new(trusting.clone()));
        }
        let at = vec![SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 0)];
        let tunnel = proxy.tunnel(at, SERVER.parse().unwrap()).await;
        if trusted {
            echoes(tunnel.unwrap_or_else(|e| panic!("{e:?}"))).await;
            assert!(seen.await.unwrap().unwrap().starts_with("CONNECT 192.0.2.53:853 "));
        } else {
            assert!(matches!(tunnel, Err(TunnelError::Connection(_))));
            assert_eq!(seen.await.unwrap(), None);
        }
    }
}

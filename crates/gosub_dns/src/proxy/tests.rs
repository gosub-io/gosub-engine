use super::*;
use crate::build::{build_asking, build_asking_with};
use crate::config::tests::Settings;
use crate::hickory::Hickory;
use crate::secure::{ProxyUse, Secure};
use crate::test_server::{certificates, closed_port, serve_doh};
use crate::testing::{ips, pending, response_to, Fake};
use crate::{AskFallback, Chains, DnsConfig, FallbackQuestion, FallbackReason, FallbackReply};
use hickory_resolver::proto::op::Message;
use hickory_resolver::proto::rr::rdata::A;
use hickory_resolver::proto::rr::{RData, Record, RecordType};
use parking_lot::Mutex;
use std::net::Ipv4Addr;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// Where the DNS servers are said to be. Nothing answers there (RFC 5737), so a query that is
/// answered went through the proxy.
const AWAY: &str = "192.0.2.53";
const AWAY_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53));

/// The address the servers give every name.
const ANSWER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    Connect,
    Refuse,
    Unreachable,
    Hang,
}

/// Where a proxy was said to be itself, and the server it was asked for.
type Tunnelled = (Vec<IpAddr>, SocketAddr);

/// A proxy that connects to a server on this machine, whatever server it is asked for.
struct FakeProxy {
    host: &'static str,
    to: SocketAddr,
    behaviour: Behaviour,
    asked: Arc<Mutex<Vec<Tunnelled>>>,
}

impl Proxy for FakeProxy {
    fn host(&self) -> &str {
        self.host
    }

    fn tunnel(&self, at: Vec<SocketAddr>, server: SocketAddr) -> BoxFuture<'static, Result<Tunnel, TunnelError>> {
        self.asked
            .lock()
            .push((at.iter().map(SocketAddr::ip).collect(), server));
        let (to, behaviour) = (self.to, self.behaviour);
        Box::pin(async move {
            match behaviour {
                Behaviour::Connect => {
                    #[allow(clippy::disallowed_methods)] // an address
                    let stream = TcpStream::connect(to).await.map_err(TunnelError::Connection)?;
                    Ok(Box::new(stream) as Tunnel)
                }
                Behaviour::Refuse => Err(TunnelError::Refused("the proxy says no".into())),
                Behaviour::Unreachable => Err(TunnelError::Connection(ErrorKind::ConnectionRefused.into())),
                Behaviour::Hang => std::future::pending().await,
            }
        })
    }
}

/// Covers every server but `except`.
struct Covering {
    proxy: Arc<FakeProxy>,
    except: Option<IpAddr>,
}

impl Proxies for Covering {
    fn covering(&self, server: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        let covered = self.except != Some(server.addr.ip());
        Ok(covered.then(|| Arc::clone(&self.proxy) as Arc<dyn Proxy>))
    }
}

/// No proxy that can be used.
struct Unusable;

impl Proxies for Unusable {
    fn covering(&self, _: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        Err("ALL_PROXY is no usable proxy".into())
    }
}

fn proxy(host: &'static str, to: SocketAddr, behaviour: Behaviour) -> Arc<FakeProxy> {
    Arc::new(FakeProxy {
        host,
        to,
        behaviour,
        asked: Arc::default(),
    })
}

fn covering(proxy: &Arc<FakeProxy>) -> Option<Arc<dyn Proxies>> {
    Some(Arc::new(Covering {
        proxy: Arc::clone(proxy),
        except: None,
    }))
}

type Asked = Arc<Mutex<Vec<String>>>;

/// The names asked, once each.
fn names(asked: &Asked) -> Vec<String> {
    let mut names = asked.lock().clone();
    names.sort();
    names.dedup();
    names
}

/// `ANSWER` for an A query, no records for any other.
fn reply(query: &[u8], asked: &Asked) -> Option<Vec<u8>> {
    let request = Message::from_vec(query).ok()?;
    let query = request.queries.first()?.clone();
    asked
        .lock()
        .push(query.name().to_ascii().trim_end_matches('.').to_string());
    let mut response = response_to(&request, &query);
    if query.query_type() == RecordType::A {
        let IpAddr::V4(ip) = ANSWER else { return None };
        response.add_answer(Record::from_rdata(query.name().clone(), 60, RData::A(A(ip))));
    }
    response.to_vec().ok()
}

/// Answers the queries on one connection; only the first with `once`.
async fn serve_stream(mut stream: impl AsyncRead + AsyncWrite + Unpin, asked: Asked, once: bool) {
    loop {
        let Ok(len) = stream.read_u16().await else { return };
        let mut query = vec![0; usize::from(len)];
        if stream.read_exact(&mut query).await.is_err() {
            return;
        }
        let Some(reply) = reply(&query, &asked) else { return };
        let mut framed = u16::try_from(reply.len()).unwrap().to_be_bytes().to_vec();
        framed.extend(reply);
        if stream.write_all(&framed).await.is_err() || stream.flush().await.is_err() || once {
            return;
        }
    }
}

/// A nameserver on loopback, TCP only.
async fn nameserver(once: bool) -> (SocketAddr, Asked) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let asked = Asked::default();
    let log = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_stream(stream, Arc::clone(&log), once));
        }
    });
    (addr, asked)
}

/// A DoH or DoT server on loopback for `dns.test`, and the CA to trust.
async fn secure_server(doh: bool) -> (SocketAddr, Vec<u8>, Asked) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ca, tls) = certificates(&["dns.test"], doh);
    let asked = Asked::default();
    let log = Arc::clone(&asked);
    if doh {
        tokio::spawn(serve_doh(listener, tls, move |query| Some((200, reply(query, &log)?))));
    } else {
        let acceptor = tokio_rustls::TlsAcceptor::from(tls);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, log) = (acceptor.clone(), Arc::clone(&log));
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        serve_stream(stream, log, false).await;
                    }
                });
            }
        });
    }
    (addr, ca, asked)
}

fn config(settings: &[(&'static str, &'static str)]) -> DnsConfig {
    let mut all = vec![("dns.remote.use_hosts_file", "false")];
    all.extend(settings);
    let config = Settings::new(&all).config();
    assert!(config.errors().is_empty(), "{:?}", config.errors());
    config
}

/// The settings for the DoH or DoT server at `bootstrap`; the port of DoT is not a setting.
fn secure_config(doh: bool, bootstrap: &'static str, fallback: &'static str, port: u16, ca: Vec<u8>) -> DnsConfig {
    let mode = if doh { "doh" } else { "dot" };
    let mut config = config(&[
        ("dns.mode", mode),
        ("dns.remote.doh.url", "https://dns.test/dns-query"),
        ("dns.remote.dot.server", "dns.test"),
        ("dns.remote.bootstrap", bootstrap),
        ("dns.remote.fallback", fallback),
        ("dns.remote.timeout", "1"),
        ("dns.remote.retries", "0"),
    ]);
    config.remote.server.as_mut().unwrap().port = port;
    config.trust_only(ca);
    config
}

/// DoH and DoT queries go through the proxy, which is asked for the server's address.
#[tokio::test]
async fn doh_and_dot_go_through_the_proxy() {
    for doh in [true, false] {
        let (server, ca, asked) = secure_server(doh).await;
        let proxy = proxy("127.0.0.1", server, Behaviour::Connect);
        let chains = build_asking(&secure_config(doh, AWAY, "off", 4443, ca), None, covering(&proxy));
        let answer = lookup(&*chains.cached, "page.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [ANSWER], "doh: {doh}");
        assert_eq!(names(&asked), ["page.test"]);
        let tunnels = proxy.asked.lock().clone();
        let wanted = (vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], SocketAddr::new(AWAY_IP, 4443));
        assert!(
            !tunnels.is_empty() && tunnels.iter().all(|t| *t == wanted),
            "{tunnels:?}"
        );
    }
}

/// The DoH server's address is on loopback, and still covered: only plain nameservers are
/// asked directly there.
#[tokio::test]
async fn a_doh_server_the_proxy_does_not_cover_is_asked_directly() {
    let (server, ca, asked) = secure_server(true).await;
    let proxy = proxy("127.0.0.1", server, Behaviour::Refuse);
    let config = secure_config(true, "127.0.0.1", "off", server.port(), ca);
    let covered = build_asking(&config, None, covering(&proxy));
    assert!(lookup(&*covered.cached, "page.test", Purpose::Page).await.is_err());
    assert!(asked.lock().is_empty());

    proxy.asked.lock().clear();
    let except = Arc::new(Covering {
        proxy: Arc::clone(&proxy),
        except: Some(server.ip()),
    });
    let direct = build_asking(&config, None, Some(except));
    assert!(lookup(&*direct.cached, "page.test", Purpose::Page).await.is_ok());
    assert!(proxy.asked.lock().is_empty());
}

/// Plain DNS goes over TCP through the proxy, also to a server that ends the connection after
/// each answer.
#[tokio::test]
async fn nameservers_are_asked_over_tcp_through_the_proxy() {
    for once in [false, true] {
        let (server, asked) = nameserver(once).await;
        let proxy = proxy("127.0.0.1", server, Behaviour::Connect);
        let config = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]);
        let chains = build_asking(&config, None, covering(&proxy));
        for name in ["a.test", "b.test", "c.test"] {
            let started = Instant::now();
            let answer = lookup(&*chains.cached, name, Purpose::Page).await;
            assert_eq!(answer.as_ref().map(ips), Ok(vec![ANSWER]), "{name}, once: {once}");
            // Not after a try over UDP timed out.
            assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        }
        assert_eq!(names(&asked), ["a.test", "b.test", "c.test"]);
        assert!(proxy
            .asked
            .lock()
            .iter()
            .all(|(_, to)| *to == SocketAddr::new(AWAY_IP, 53)));
    }
}

/// A nameserver on this machine is asked directly, over UDP.
#[tokio::test]
async fn a_nameserver_on_loopback_is_asked_directly() {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server = udp.local_addr().unwrap();
    let asked = Asked::default();
    let log = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut buf = [0; 4096];
        while let Ok((len, from)) = udp.recv_from(&mut buf).await {
            if let Some(reply) = reply(&buf[..len], &log) {
                let _ = udp.send_to(&reply, from).await;
            }
        }
    });
    let proxy = proxy("127.0.0.1", server, Behaviour::Refuse);
    let nameserver: &'static str = Box::leak(server.to_string().into_boxed_str());
    let config = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", nameserver)]);
    let chains = build_asking(&config, None, covering(&proxy));
    let answer = lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap();
    assert_eq!(ips(&answer), [ANSWER]);
    assert!(proxy.asked.lock().is_empty());
    assert_eq!(names(&asked), ["a.test"]);
}

#[test]
fn the_addresses_of_this_machine_and_link() {
    for (ip, on_link) in [
        ("127.0.0.53", true),
        ("169.254.1.1", true),
        ("0.0.0.0", true),
        ("::1", true),
        ("fe80::1", true),
        ("::ffff:127.0.0.1", true),
        ("192.168.1.1", false),
        ("9.9.9.9", false),
        ("2001:db8::1", false),
        ("fd00::1", false),
    ] {
        assert_eq!(on_this_link(ip.parse().unwrap()), on_link, "{ip}");
    }
}

/// An address of an interface that is not loopback, when there is one.
fn interface_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect((AWAY_IP, 53)).ok()?;
    Some(socket.local_addr().ok()?.ip()).filter(|ip| !on_this_link(*ip))
}

/// A nameserver on another address of this machine than loopback is asked directly too, and
/// one on another machine is not. A DoH or DoT server goes through the proxy either way.
#[test]
fn a_nameserver_on_an_interface_of_this_machine_is_not_covered() {
    let proxy = proxy("127.0.0.1", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Refuse);
    let covers = |name: Option<&str>, ip| {
        let route = Route::new(
            covering(&proxy).unwrap(),
            Fake::new(ANSWER),
            name.map(String::from),
            true,
        );
        route.covering(SocketAddr::new(ip, 53)).unwrap().is_some()
    };
    assert!(covers(None, AWAY_IP));
    let Some(here) = interface_address() else {
        eprintln!("skipped: this machine has only loopback");
        return;
    };
    assert!(!covers(None, here), "{here}");
    let IpAddr::V4(v4) = here else { return };
    assert!(!covers(None, v4.to_ipv6_mapped().into()), "{here}");
    assert!(covers(Some("dns.test"), here), "{here}");
}

/// Covers every server once told to.
struct Moving(std::sync::atomic::AtomicBool, Arc<FakeProxy>);

impl Proxies for Moving {
    fn covering(&self, _: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        let covered = self.0.load(std::sync::atomic::Ordering::SeqCst);
        Ok(covered.then(|| Arc::clone(&self.1) as Arc<dyn Proxy>))
    }
}

/// A nameserver that was on this machine when the resolver was made, and is another machine
/// since: the next lookup goes through the proxy.
#[tokio::test]
async fn a_nameserver_that_leaves_this_machine_is_asked_through_the_proxy() {
    let (server, asked) = nameserver(false).await;
    let proxy = proxy("127.0.0.1", server, Behaviour::Connect);
    let moving = Arc::new(Moving(false.into(), proxy));
    let route = Arc::new(Route::new(moving.clone(), Fake::new(ANSWER), None, false));
    let remote = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]).remote;
    let nameservers = Hickory::new(&remote, Some(route)).unwrap();
    moving.0.store(true, std::sync::atomic::Ordering::SeqCst);
    let answer = lookup(&nameservers, "a.test", Purpose::Page).await;
    assert_eq!(answer.as_ref().map(ips), Ok(vec![ANSWER]));
    assert_eq!(names(&asked), ["a.test"]);
}

/// Covers every server from the call numbered `from` on. The call after that one, which makes the
/// new client, takes a while.
struct SlowlyMoving {
    calls: AtomicUsize,
    from: AtomicUsize,
    renewing: std::sync::atomic::AtomicBool,
    renewed: std::sync::atomic::AtomicBool,
}

impl Proxies for SlowlyMoving {
    fn covering(&self, server: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        let (call, from) = (
            self.calls.fetch_add(1, Ordering::SeqCst),
            self.from.load(Ordering::SeqCst),
        );
        if call == from.saturating_add(1) {
            self.renewing.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            self.renewed.store(true, Ordering::SeqCst);
        }
        Ok((call >= from).then(|| proxy("127.0.0.1", server.addr, Behaviour::Refuse) as Arc<dyn Proxy>))
    }
}

/// A lookup that comes in while another makes the client for the changed network waits for it:
/// the old client would ask past the proxy, and fail.
#[test]
fn a_lookup_waits_for_the_client_that_is_being_renewed() {
    let moving = Arc::new(SlowlyMoving {
        calls: AtomicUsize::new(0),
        from: AtomicUsize::new(usize::MAX),
        renewing: false.into(),
        renewed: false.into(),
    });
    let route = Arc::new(Route::new(moving.clone(), Fake::new(ANSWER), None, false));
    let remote = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]).remote;
    let nameservers = Hickory::new(&remote, Some(route)).unwrap();
    moving.from.store(moving.calls.load(Ordering::SeqCst), Ordering::SeqCst);
    let Ok(crate::Host::Name(name)) = crate::Host::parse("a.test") else {
        panic!("a name");
    };
    std::thread::scope(|threads| {
        // The client is taken in the call; the lookup itself is not run.
        threads.spawn(|| drop(nameservers.resolve(&name, Purpose::Page)));
        while !moving.renewing.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        drop(nameservers.resolve(&name, Purpose::Page));
        assert!(moving.renewed.load(Ordering::SeqCst), "the old client was taken");
    });
}

/// A server that is no longer on this machine gets nothing over UDP, past the proxy.
#[tokio::test]
async fn no_udp_to_a_server_the_proxy_covers() {
    let proxy = proxy("127.0.0.1", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Refuse);
    let route = Route::new(covering(&proxy).unwrap(), Fake::new(ANSWER), None, false);
    let runtime = Runtime::new(Some(Arc::new(route)));
    let local = SocketAddr::from(([0, 0, 0, 0], 0));
    assert!(runtime.bind_udp(local, SocketAddr::new(AWAY_IP, 53)).await.is_err());
    let here = SocketAddr::from(([127, 0, 0, 1], 53));
    assert!(runtime.bind_udp(local, here).await.is_ok());
}

/// A proxy given by name: the name is looked up at the same server, encrypted and not through
/// the proxy, and pages then go through it.
#[tokio::test]
async fn the_proxys_own_name_is_looked_up_directly() {
    for doh in [true, false] {
        let (server, ca, asked) = secure_server(doh).await;
        // The proxy covers the server on loopback too, so a lookup of its name through itself
        // would show up in `asked`, and never end.
        let proxy = proxy("proxy.test", server, Behaviour::Connect);
        let config = secure_config(doh, "127.0.0.1", "off", server.port(), ca);
        let chains = build_asking(&config, None, covering(&proxy));
        let own = lookup(&*chains.cached, "proxy.test", Purpose::Proxy).await.unwrap();
        assert_eq!(ips(&own), [ANSWER]);
        assert!(proxy.asked.lock().is_empty(), "doh: {doh}");

        let page = lookup(&*chains.cached, "page.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&page), [ANSWER]);
        assert_eq!(names(&asked), ["page.test", "proxy.test"]);
        let tunnels = proxy.asked.lock().clone();
        assert!(
            !tunnels.is_empty() && tunnels.iter().all(|(at, _)| *at == [ANSWER]),
            "{tunnels:?}"
        );
    }
}

/// The same in `nameservers` mode, where the name comes from the DNS table: a nameserver that
/// is not on this machine cannot be asked directly in a test.
#[tokio::test]
async fn the_dns_table_answers_the_proxys_own_name() {
    let (server, asked) = nameserver(false).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let config = config(&[
        ("dns.mode", "nameservers"),
        ("dns.remote.nameservers", AWAY),
        ("dns.local.table", "proxy.test=192.0.2.9"),
    ]);
    let chains = build_asking(&config, None, covering(&proxy));
    assert!(lookup(&*chains.cached, "page.test", Purpose::Page).await.is_ok());
    assert_eq!(names(&asked), ["page.test"]);
    let at: Vec<IpAddr> = vec!["192.0.2.9".parse().unwrap()];
    assert!(proxy.asked.lock().iter().all(|(seen, _)| *seen == at));
}

/// Lookups for the proxy go to the resolver without it, all others to the one with it; a flush
/// goes to both.
#[tokio::test]
async fn each_purpose_has_its_resolver() {
    let (through, direct) = (Fake::new(ANSWER), Fake::new(ANSWER));
    let route = Route::new(Arc::new(Unusable), direct.clone(), None, false);
    let both = ByPurpose {
        through: through.clone(),
        direct: direct.clone(),
        route: Arc::new(route),
    };
    lookup(&both, "page.test", Purpose::Page).await.unwrap();
    lookup(&both, "proxy.test", Purpose::Proxy).await.unwrap();
    both.flush();
    assert_eq!(through.asked(), ["page.test"]);
    assert_eq!(direct.asked(), ["proxy.test"]);
    assert_eq!((through.flushed(), direct.flushed()), (1, 1));
}

/// A `dns.test` whose proxy does `behaviour`, looked up twice, and how often the proxy was
/// asked: an outage lets the second lookup fail without a try.
async fn twice(doh: bool, behaviour: Behaviour) -> (Vec<ResolveError>, [usize; 2]) {
    let proxy = proxy("127.0.0.1", SocketAddr::from(([127, 0, 0, 1], 1)), behaviour);
    let chains = build_asking(
        &secure_config(doh, AWAY, "off", 4443, certificates(&["dns.test"], true).0),
        None,
        covering(&proxy),
    );
    let mut errors = Vec::new();
    let mut tunnels = [0; 2];
    for (i, name) in ["a.test", "b.test"].into_iter().enumerate() {
        errors.push(lookup(&*chains.cached, name, Purpose::Page).await.unwrap_err());
        tunnels[i] = proxy.asked.lock().len();
    }
    (errors, tunnels)
}

/// A proxy that cannot be reached is an outage, one that refuses the tunnel an error.
#[tokio::test]
async fn an_unreachable_proxy_is_an_outage_and_a_refusal_is_not() {
    for doh in [true, false] {
        for behaviour in [Behaviour::Unreachable, Behaviour::Hang] {
            let (errors, [first, second]) = twice(doh, behaviour).await;
            assert!(
                first > 0 && second == first,
                "doh {doh}, {behaviour:?}: {first}, {second}"
            );
            if behaviour == Behaviour::Hang {
                assert_eq!(errors, [ResolveError::Timeout, ResolveError::Timeout]);
            }
        }
        let (errors, [first, second]) = twice(doh, Behaviour::Refuse).await;
        assert!(first > 0 && second > first, "doh {doh}: {first}, {second}");
        for error in errors {
            assert!(error.to_string().contains("the proxy says no"), "{error}");
        }
    }
}

/// The resolver without a cache keeps nothing of a proxy's name either.
#[tokio::test]
async fn the_uncached_chain_asks_for_the_proxys_name_each_time() {
    let (server, ca, asked) = secure_server(true).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let config = secure_config(true, "127.0.0.1", "off", server.port(), ca);
    let chains = build_asking(&config, None, covering(&proxy));
    for tries in 1..=2 {
        let answer = lookup(&*chains.uncached, "proxy.test", Purpose::Proxy).await.unwrap();
        assert!(!answer.cached);
        // An A and an AAAA query each time.
        assert_eq!(asked.lock().len(), 2 * tries);
    }
}

/// A nameserver behind a proxy that says nothing: the lookup ends at `dns.remote.timeout`.
#[tokio::test]
async fn a_silent_proxy_times_out_in_nameservers_mode() {
    let proxy = proxy("127.0.0.1", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Hang);
    let config = config(&[
        ("dns.mode", "nameservers"),
        ("dns.remote.nameservers", AWAY),
        ("dns.remote.timeout", "1"),
        ("dns.remote.retries", "0"),
    ]);
    let chains = build_asking(&config, None, covering(&proxy));
    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        lookup(&*chains.cached, "a.test", Purpose::Page),
    );
    let started = Instant::now();
    assert_eq!(answer.await.unwrap().map(|a| ips(&a)), Err(ResolveError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
}

/// Of two nameservers the proxy covers one: with the proxy's name not resolving, the other
/// still answers.
#[tokio::test]
async fn a_nameserver_without_the_proxy_answers_when_the_proxys_name_does_not_resolve() {
    let own = Fake::new(ANSWER);
    own.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let proxy = proxy("proxy.test", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Connect);
    let route = Route::new(covering(&proxy).unwrap(), own.clone(), None, false);
    let away: SocketAddr = format!("{AWAY}:53").parse().unwrap();
    let here = SocketAddr::from(([127, 0, 0, 1], 53));
    assert_eq!(route.proxies_resolve(&[away, here]).await, Ok(()));
    assert!(route.proxies_resolve(&[away, away]).await.is_err());
    // Not asked at all when a server can do without, and once whatever the number behind it.
    assert_eq!(own.asked().len(), 1);
}

/// The proxy's name is looked up once for a query, before it: the connection takes the
/// addresses found then, also when nothing is cached.
#[tokio::test]
async fn a_query_looks_the_proxys_name_up_once() {
    let (server, asked) = nameserver(false).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let own = Fake::new(ANSWER);
    let route = Route::new(covering(&proxy).unwrap(), own.clone(), None, false);
    let remote = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]).remote;
    let nameservers = Hickory::new(&remote, Some(Arc::new(route))).unwrap();
    assert!(lookup(&nameservers, "a.test", Purpose::Page).await.is_ok());
    assert_eq!(names(&asked), ["a.test"]);
    assert_eq!(own.asked(), ["proxy.test"]);
}

/// Answers until `error` is set.
#[derive(Default)]
struct Until {
    error: Mutex<Option<ResolveError>>,
    asked: Mutex<usize>,
}

impl Resolver for Until {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        *self.asked.lock() += 1;
        let result = match self.error.lock().clone() {
            Some(error) => Err(error),
            None => Ok(crate::fixed(vec![ANSWER], crate::Source::System)),
        };
        Box::pin(async move { result })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// The DNS server can no longer be reached but through the proxy: the lookup of the proxy's
/// name gets no answer, and its last addresses are used on. Not when the answer is that the
/// name is gone, and not for a proxy never found.
#[tokio::test]
async fn a_proxy_found_before_is_used_on_when_its_name_gets_no_answer() {
    let away = SocketAddr::new(AWAY_IP, 53);
    for (error, kept) in [
        (ResolveError::Timeout, true),
        (ResolveError::Upstream("unreachable".into()), true),
        (pending(FallbackReason::Unreachable), true),
        (ResolveError::NotFound, false),
        (ResolveError::NoAddresses, false),
        (ResolveError::Blocked, false),
    ] {
        for mode in ["nameservers", "doh", "dot"] {
            let own = Arc::new(Until::default());
            let (route, resolver, asked) = behind_a_proxy(mode, own.clone()).await;
            *own.error.lock() = Some(error.clone());
            assert!(route.proxies_resolve(&[away]).await.is_err(), "{error:?}: never found");
            *own.error.lock() = None;
            assert!(lookup(&*resolver, "a.test", Purpose::Page).await.is_ok(), "{mode}");

            *own.error.lock() = Some(error.clone());
            let before = *own.asked.lock();
            for name in ["b.test", "c.test"] {
                let page = lookup(&*resolver, name, Purpose::Page).await;
                assert_eq!(page.is_ok(), kept, "{mode}, {error:?}: {page:?}");
            }
            // The second query does not wait for the lookup to fail again.
            let lookups = *own.asked.lock() - before;
            assert_eq!(lookups, if kept { 1 } else { 2 }, "{mode}, {error:?}");
            assert_eq!(names(&asked).len(), if kept { 3 } else { 1 }, "{mode}, {error:?}");

            // Once the answer was that the name is gone, no later failure brings it back.
            *own.error.lock() = Some(ResolveError::Timeout);
            let later = lookup(&*resolver, "d.test", Purpose::Page).await;
            assert_eq!(later.is_ok(), kept, "{mode}, {error:?}: {later:?}");
        }
    }
}

/// A resolver of `mode` behind the proxy `proxy.test`, whose name `own` looks up; its route,
/// and the names its server is asked.
async fn behind_a_proxy(mode: &str, own: Arc<dyn Resolver>) -> (Arc<Route>, Arc<dyn Resolver>, Asked) {
    if mode == "nameservers" {
        let (server, asked) = nameserver(false).await;
        let proxies = covering(&proxy("proxy.test", server, Behaviour::Connect)).unwrap();
        let route = Arc::new(Route::new(proxies, own, None, false));
        let remote = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]).remote;
        let resolver = Hickory::new(&remote, Some(Arc::clone(&route))).unwrap();
        return (route, Arc::new(resolver), asked);
    }
    let doh = mode == "doh";
    let (server, ca, asked) = secure_server(doh).await;
    let proxies = covering(&proxy("proxy.test", server, Behaviour::Connect)).unwrap();
    let route = Arc::new(Route::new(proxies, own, Some("dns.test".into()), doh));
    let in_use = ProxyUse {
        in_use: true,
        route: Some(Arc::clone(&route)),
        ..ProxyUse::default()
    };
    let remote = secure_config(doh, AWAY, "off", 4443, ca).remote;
    let resolver = Secure::new(&remote, doh, None, in_use, Fake::new(ANSWER)).unwrap();
    (route, Arc::new(resolver), asked)
}

/// The last addresses are used on for a while only: then the name is looked up again, and a
/// new address is taken.
#[tokio::test]
async fn a_proxy_that_is_used_on_is_looked_up_again_later() {
    let proxy = proxy("proxy.test", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Hang);
    let own = Arc::new(Until::default());
    let mut route = Route::new(covering(&proxy).unwrap(), own.clone(), None, false);
    route.lookup_again = Duration::ZERO;
    let away = SocketAddr::new(AWAY_IP, 53);
    for (error, lookups) in [(None, 1), (Some(ResolveError::Timeout), 2), (None, 3)] {
        *own.error.lock() = error.clone();
        assert_eq!(route.proxies_resolve(&[away]).await, Ok(()));
        assert_eq!(*own.asked.lock(), lookups);
        assert_eq!(route.found.lock()["proxy.test"].unanswered, error.is_some());
    }
}

/// The answers of `route` were a while ago.
fn age(route: &Route) {
    for found in route.found.lock().values_mut() {
        found.at -= JUST_LOOKED_UP;
    }
}

/// With a nameserver that is asked directly in the list, the proxy's name is looked up for the
/// connection. Those addresses are used on too when a later lookup gets no answer.
#[tokio::test]
async fn a_connection_keeps_the_proxys_addresses_too() {
    let (server, _) = nameserver(false).await;
    let away = SocketAddr::new(AWAY_IP, 53);
    let here = SocketAddr::from(([127, 0, 0, 1], 53));
    for (error, kept) in [
        (ResolveError::Timeout, true),
        (pending(FallbackReason::Unreachable), true),
        (ResolveError::NotFound, false),
    ] {
        let proxy = proxy("proxy.test", server, Behaviour::Connect);
        let own = Arc::new(Until::default());
        let route = Route::new(covering(&proxy).unwrap(), own.clone(), None, false);
        assert_eq!(route.proxies_resolve(&[away, here]).await, Ok(()));
        let connects = async || route.tunnel(&*proxy, away, CONNECT_TIMEOUT).await.is_ok();
        // Looked up again after a while, and not before.
        for lookups in [1, 1, 2] {
            if lookups == 2 {
                age(&route);
            }
            assert!(connects().await);
            assert_eq!(*own.asked.lock(), lookups);
        }

        age(&route);
        *own.error.lock() = Some(error.clone());
        for _ in 0..2 {
            assert_eq!(connects().await, kept, "{error:?}");
        }
        assert_eq!(*own.asked.lock(), if kept { 3 } else { 4 }, "{error:?}");
        assert!(proxy.asked.lock().iter().all(|(at, _)| *at == [ANSWER]));
    }
}

/// Answers once. After that it says nothing for longer than a query may take.
#[derive(Default)]
struct ThenSlow(Mutex<usize>);

impl Resolver for ThenSlow {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let mut asked = self.0.lock();
        *asked += 1;
        if *asked > 1 {
            return Slow(Duration::from_millis(1500)).resolve(name, purpose);
        }
        Box::pin(async { Ok(crate::fixed(vec![ANSWER], crate::Source::System)) })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// The same for a lookup that takes longer than the connection may: the query still goes through
/// the proxy, in time, and the next one does not wait for a lookup.
#[tokio::test]
async fn a_connection_does_not_wait_out_a_slow_lookup_of_the_proxys_name() {
    // One answer for each connection, so every query makes a new one.
    let (server, asked) = nameserver(true).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let own = Arc::new(ThenSlow::default());
    let route = Arc::new(Route::new(covering(&proxy).unwrap(), own.clone(), None, false));
    // Nothing answers at the one that is asked directly.
    let (_closed, port) = closed_port().unwrap();
    let nameservers: &'static str = Box::leak(format!("{AWAY},127.0.0.1:{port}").into_boxed_str());
    let remote = config(&[
        ("dns.mode", "nameservers"),
        ("dns.remote.nameservers", nameservers),
        ("dns.remote.timeout", "1"),
        ("dns.remote.retries", "0"),
    ])
    .remote;
    let nameservers = Hickory::new(&remote, Some(Arc::clone(&route))).unwrap();
    assert!(lookup(&nameservers, "a.test", Purpose::Page).await.is_ok());
    age(&route);
    for name in ["b.test", "c.test"] {
        let answer = lookup(&nameservers, name, Purpose::Page).await;
        assert_eq!(answer.as_ref().map(ips), Ok(vec![ANSWER]), "{name}");
    }
    assert_eq!(names(&asked), ["a.test", "b.test", "c.test"]);
    // One for the A and one for the AAAA query of b.test at most.
    assert!(*own.0.lock() <= 3, "{}", own.0.lock());
}

/// Each proxy keeps its own addresses.
#[tokio::test]
async fn two_proxies_keep_their_addresses_apart() {
    let own = Arc::new(Until::default());
    let route = Route::new(Arc::new(Each), own.clone(), None, false);
    let servers = [1, 2].map(|port| SocketAddr::new(AWAY_IP, port));
    for error in [None, Some(ResolveError::Timeout)] {
        *own.error.lock() = error.clone();
        for server in servers {
            assert_eq!(route.proxies_resolve(&[server]).await, Ok(()), "{server}, {error:?}");
        }
    }
}

/// A flush forgets the proxy's addresses, also those a lookup from before it finds later.
#[tokio::test]
async fn a_flush_forgets_the_proxys_addresses() {
    let proxy = proxy(
        "proxy.test",
        SocketAddr::from(([127, 0, 0, 1], 1)),
        Behaviour::Unreachable,
    );
    let go = Arc::new(tokio::sync::Notify::new());
    let own = Fake::waiting(ANSWER, go.clone());
    let route = Arc::new(Route::new(covering(&proxy).unwrap(), own.clone(), None, false));
    let away = SocketAddr::new(AWAY_IP, 53);
    let found = || route.found.lock().get("proxy.test").map(|found| found.addrs.clone());

    for flushed in [false, true] {
        let running = tokio::spawn({
            let route = Arc::clone(&route);
            async move { route.proxies_resolve(&[away]).await }
        });
        let before = own.asked().len();
        while own.asked().len() == before {
            tokio::task::yield_now().await;
        }
        if flushed {
            route.flush();
        }
        go.notify_one();
        assert_eq!(running.await.unwrap(), Ok(()));
        assert_eq!(found().is_some(), !flushed);
        route.flush();
        assert!(found().is_none());
    }
}

/// The first lookup fails with what the test sends, once it does; the others are answered.
struct FirstFails(Mutex<Option<tokio::sync::oneshot::Receiver<ResolveError>>>);

impl Resolver for FirstFails {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        let first = self.0.lock().take();
        Box::pin(async move {
            match first {
                Some(error) => Err(error.await.unwrap()),
                None => Ok(crate::fixed(vec![ANSWER], crate::Source::System)),
            }
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// A lookup from before a flush that fails late leaves the addresses found since alone, and its
/// query uses them.
#[tokio::test]
async fn a_failure_from_before_a_flush_does_not_count() {
    let away = SocketAddr::new(AWAY_IP, 53);
    for error in [ResolveError::NotFound, ResolveError::Timeout] {
        let proxy = proxy("proxy.test", away, Behaviour::Hang);
        let (fail, first) = tokio::sync::oneshot::channel();
        let own = Arc::new(FirstFails(Mutex::new(Some(first))));
        let route = Arc::new(Route::new(covering(&proxy).unwrap(), own.clone(), None, false));
        let running = tokio::spawn({
            let route = Arc::clone(&route);
            async move { route.proxies_resolve(&[away]).await }
        });
        while own.0.lock().is_some() {
            tokio::task::yield_now().await;
        }
        route.flush();
        assert_eq!(route.proxies_resolve(&[away]).await, Ok(()));
        fail.send(error.clone()).unwrap();
        assert_eq!(running.await.unwrap(), Ok(()), "{error:?}");
        let found = route.found.lock();
        assert!(
            found.get("proxy.test").is_some_and(|found| !found.unanswered),
            "{error:?}"
        );
    }
}

/// The proxy of each server is named after it; the lookup of one name waits for the user.
struct Each;

impl Proxies for Each {
    fn covering(&self, server: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        let host: &'static str = if server.addr.port() == 1 {
            "gone.test"
        } else {
            "waits.test"
        };
        Ok(Some(proxy(host, server.addr, Behaviour::Hang)))
    }
}

struct Waits;

impl Resolver for Waits {
    fn resolve(&self, name: &Name, _purpose: Purpose) -> Resolving {
        let waits = name.as_str() == "waits.test";
        Box::pin(async move {
            Err(if waits {
                pending(FallbackReason::Unreachable)
            } else {
                ResolveError::Timeout
            })
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// Of two proxies the name of one waits for the user's answer: so does the page.
#[tokio::test]
async fn a_proxys_name_that_waits_for_the_user_is_not_a_failure() {
    let route = Route::new(Arc::new(Each), Arc::new(Waits), None, false);
    let [gone, waits] = [1, 2].map(|port| SocketAddr::new(AWAY_IP, port));
    for servers in [[gone, waits], [waits, gone]] {
        assert_eq!(
            route.proxies_resolve(&servers).await,
            Err(pending(FallbackReason::Unreachable))
        );
    }
    assert!(matches!(
        route.proxies_resolve(&[gone]).await,
        Err(ResolveError::Upstream(_))
    ));
}

/// What a page's lookup of the proxy's name found, through the proxy, is not the answer for
/// the proxy itself.
#[tokio::test]
async fn an_answer_that_came_through_the_proxy_is_not_the_proxys_address() {
    let (server, ca, asked) = secure_server(true).await;
    let proxy = proxy("127.0.0.1", server, Behaviour::Connect);
    let config = secure_config(true, "127.0.0.1", "off", server.port(), ca);
    let chains = build_asking(&config, None, covering(&proxy));
    for purpose in [Purpose::Page, Purpose::Proxy] {
        for cached in [false, true] {
            let answer = lookup(&*chains.cached, "proxy.test", purpose).await.unwrap();
            assert_eq!(answer.cached, cached, "{purpose:?}");
        }
    }
    assert_eq!(asked.lock().len(), 4);
}

/// A proxy whose name does not resolve fails the lookup, in every mode, without a word to the
/// proxy. It is no outage of the DNS server: once the name resolves, the next lookup goes
/// through.
#[tokio::test]
async fn a_proxy_that_does_not_resolve_is_an_error() {
    let (server, ca, _) = secure_server(true).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let own = Fake::new(ANSWER);
    own.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let route = Arc::new(Route::new(
        covering(&proxy).unwrap(),
        own.clone(),
        Some("dns.test".into()),
        true,
    ));
    let system = Fake::new(ANSWER);
    let in_use = ProxyUse {
        in_use: true,
        route: Some(Arc::clone(&route)),
        ..ProxyUse::default()
    };
    let remote = secure_config(true, AWAY, "off", 4443, ca).remote;
    let secure = Secure::new(&remote, true, None, in_use, system.clone()).unwrap();
    let error = lookup(&secure, "a.test", Purpose::Page).await.unwrap_err();
    assert!(
        error.to_string().contains("the proxy proxy.test did not resolve"),
        "{error}"
    );
    let plain = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]).remote;
    let nameservers = Hickory::new(&plain, Some(route)).unwrap();
    let error = lookup(&nameservers, "a.test", Purpose::Page).await.unwrap_err();
    assert!(
        error.to_string().contains("the proxy proxy.test did not resolve"),
        "{error}"
    );
    assert!(proxy.asked.lock().is_empty());

    own.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(lookup(&secure, "a.test", Purpose::Page).await.is_ok());
    assert!(system.asked().is_empty());
}

/// Answers nothing, and says so after a while.
struct Slow(Duration);

impl Resolver for Slow {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        let after = self.0;
        Box::pin(async move {
            tokio::time::sleep(after).await;
            Err(ResolveError::Timeout)
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// In nameservers mode too the error names the proxy when the lookup of its name takes longer
/// than a query may.
#[tokio::test]
async fn a_slow_lookup_of_the_proxys_name_is_told_as_that() {
    let proxy = proxy("proxy.test", SocketAddr::from(([127, 0, 0, 1], 1)), Behaviour::Connect);
    let route = Route::new(
        covering(&proxy).unwrap(),
        Arc::new(Slow(Duration::from_millis(1500))),
        None,
        false,
    );
    let remote = config(&[
        ("dns.mode", "nameservers"),
        ("dns.remote.nameservers", AWAY),
        ("dns.remote.timeout", "1"),
        ("dns.remote.retries", "0"),
    ])
    .remote;
    let nameservers = Hickory::new(&remote, Some(Arc::new(route))).unwrap();
    let error = lookup(&nameservers, "a.test", Purpose::Page).await.unwrap_err();
    assert!(
        error.to_string().contains("the proxy proxy.test did not resolve"),
        "{error}"
    );
}

/// Keeps the questions until the test answers them.
#[derive(Default)]
struct Later(Mutex<Vec<(String, FallbackReply)>>);

impl AskFallback for Later {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
        self.0.lock().push((question.host, reply));
    }

    fn withdrawn(&self) {}
}

/// With `ask`, a DNS server that cannot be reached directly and a proxy given by name: the user
/// is asked about the proxy's name only. Allowed, the page's name goes through the proxy, not
/// to the system's resolver; denied, the lookup fails and nothing more is asked. Also when the
/// direct way does not answer at all, and so fails no sooner than a try at the server would.
#[tokio::test]
async fn ask_is_about_the_proxys_name_only() {
    use crate::FallbackAnswer::{Deny, ThisName, UntilRecovered};
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_closed, closed) = closed_port().unwrap();
    for direct in [closed, silent.local_addr().unwrap().port()] {
        for answer in [UntilRecovered, ThisName, Deny] {
            let (server, ca, asked) = secure_server(true).await;
            let proxy = proxy("proxy.test", server, Behaviour::Connect);
            let mut config = secure_config(true, "127.0.0.1", "ask", direct, ca);
            config.prompt = true;
            let (system, later) = (Fake::new(ANSWER), Arc::new(Later::default()));
            let ask = Some(later.clone() as Arc<dyn AskFallback>);
            let chains = build_asking_with(&config, ask, covering(&proxy), system.clone());

            let first = lookup(&*chains.cached, "page.test", Purpose::Page).await;
            assert_eq!(first.map(|a| ips(&a)), Err(pending(FallbackReason::Unreachable)));
            let mut questions = std::mem::take(&mut *later.0.lock());
            assert_eq!(questions.len(), 1);
            let (host, reply) = questions.remove(0);
            assert_eq!(host, "proxy.test");
            reply.answer(answer);

            let page = lookup(&*chains.cached, "page.test", Purpose::Page).await;
            if answer == Deny {
                let error = page.unwrap_err();
                assert!(
                    error.to_string().contains("the proxy proxy.test did not resolve"),
                    "{error}"
                );
                assert!(system.asked().is_empty());
            } else {
                assert_eq!(page.unwrap().source, crate::Source::Doh, "{answer:?}");
                assert_eq!(names(&asked), ["page.test"]);
                assert!(system.asked().iter().all(|name| name == "proxy.test"));
            }
            assert!(later.0.lock().is_empty(), "{answer:?}: asked again");
        }
    }
}

/// The question about a proxy's name is taken back too once the chains are gone.
#[tokio::test]
async fn dropped_chains_take_the_question_about_the_proxys_name_back() {
    #[derive(Default)]
    struct Counting(Later, std::sync::atomic::AtomicUsize);
    impl AskFallback for Counting {
        fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
            self.0.ask(question, reply);
        }

        fn withdrawn(&self) {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let (_closed, closed) = closed_port().unwrap();
    let (server, ca, _asked) = secure_server(true).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let mut config = secure_config(true, "127.0.0.1", "ask", closed, ca);
    config.prompt = true;
    let asker = Arc::new(Counting::default());
    let chains = build_asking_with(&config, Some(asker.clone()), covering(&proxy), Fake::new(ANSWER));
    let page = lookup(&*chains.cached, "page.test", Purpose::Page).await;
    assert_eq!(page.map(|a| ips(&a)), Err(pending(FallbackReason::Unreachable)));
    assert_eq!(asker.0 .0.lock().len(), 1);
    drop(chains);
    assert_eq!(asker.1.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!asker.0 .0.lock()[0].1.wanted());
}

/// The same with an address of the DNS server the proxy does not cover, which gives no answer:
/// that the proxy's name waits for the user is found out while connecting. The user is asked
/// about that name only, whatever they say, also when the lookup of it takes longer than the
/// connection may, and when the answer is there before the page's lookup failed. With more
/// threads, as the address may be found just before the page's lookup fails or just after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_is_about_the_proxys_name_next_to_a_direct_address_too() {
    use crate::FallbackAnswer::{Deny, ThisName, UntilRecovered};
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = silent.local_addr().map(|addr| (addr.port(), silent)).unwrap();
    let (_closed, closed) = closed_port().unwrap();
    // Its certificate is not from the CA the settings trust.
    let (untrusted, _, _) = secure_server(true).await;
    let mut cases = tokio::task::JoinSet::new();
    for (doh, direct, reason) in [
        (true, closed, FallbackReason::Unreachable),
        (true, silent.0, FallbackReason::Unreachable),
        (true, untrusted.port(), FallbackReason::CertificateRejected),
        (false, closed, FallbackReason::Unreachable),
        (false, silent.0, FallbackReason::Unreachable),
    ] {
        for answer in [UntilRecovered, ThisName, Deny] {
            for at_once in [false, true] {
                cases.spawn(asked_next_to(doh, direct, reason, answer, at_once));
            }
        }
    }
    while let Some(case) = cases.join_next().await {
        case.unwrap();
    }
}

/// One case of the test above: `direct` is the port of the address that is asked directly, and
/// `reason` why it cannot be used.
async fn asked_next_to(doh: bool, direct: u16, reason: FallbackReason, answer: crate::FallbackAnswer, at_once: bool) {
    let what = format!("doh: {doh}, {direct}, {answer:?}, at once: {at_once}");
    let (server, ca, asked) = secure_server(doh).await;
    let proxy = proxy("proxy.test", server, Behaviour::Connect);
    let mut config = secure_config(doh, "127.0.0.1,192.0.2.53", "ask", direct, ca);
    config.prompt = true;
    let proxies = Arc::new(Covering {
        proxy,
        except: Some(Ipv4Addr::LOCALHOST.into()),
    });
    let (system, later) = (Fake::new(ANSWER), Arc::new(Later::default()));
    let prompt = Arc::new(AtOnce(answer, Mutex::default()));
    let ask: Arc<dyn AskFallback> = if at_once { prompt.clone() } else { later.clone() };
    let chains = build_asking_with(&config, Some(ask), Some(proxies), system.clone());

    let mut page = lookup(&*chains.cached, "page.test", Purpose::Page).await;
    if !at_once {
        assert_eq!(page.map(|a| ips(&a)), Err(pending(reason)), "{what}");
        let mut questions = std::mem::take(&mut *later.0.lock());
        assert_eq!(questions.len(), 1, "{what}");
        let (host, reply) = questions.remove(0);
        assert_eq!(host, "proxy.test", "{what}");
        reply.answer(answer);
        page = lookup(&*chains.cached, "page.test", Purpose::Page).await;
    }
    if answer == crate::FallbackAnswer::Deny {
        // Nor does the next page ask.
        for page in [page, lookup(&*chains.cached, "next.test", Purpose::Page).await] {
            assert!(
                !matches!(page, Ok(_) | Err(ResolveError::FallbackPending { .. })),
                "{what}: {page:?}"
            );
        }
        assert!(asked.lock().is_empty(), "{what}");
        assert!(system.asked().is_empty(), "{what}");
    } else {
        let source = if doh { crate::Source::Doh } else { crate::Source::Dot };
        assert_eq!(page.map(|a| a.source), Ok(source), "{what}");
        assert_eq!(names(&asked), ["page.test"], "{what}");
        assert!(system.asked().iter().all(|name| name == "proxy.test"), "{what}");
    }
    if at_once {
        assert_eq!(*prompt.1.lock(), ["proxy.test"], "{what}");
    }
    assert!(later.0.lock().is_empty(), "{what}: asked again");
}

/// Answers each question before `ask` returns, and keeps the names.
struct AtOnce(crate::FallbackAnswer, Mutex<Vec<String>>);

impl AskFallback for AtOnce {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
        self.1.lock().push(question.host);
        reply.answer(self.0);
    }

    fn withdrawn(&self) {}
}

/// Answers once the test says so.
struct Held(tokio::sync::watch::Receiver<bool>);

impl Resolver for Held {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        let mut go = self.0.clone();
        Box::pin(async move {
            let _ = go.wait_for(|go| *go).await;
            Ok(crate::fixed(vec![ANSWER], crate::Source::System))
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// A name the server is slow on, tried again as the proxy's address was found meanwhile: the
/// answer another name got during the first try still shows the server is there. The proxy's
/// address is held back until that answer is in, so the second try comes after it.
#[tokio::test]
async fn a_slow_name_that_is_tried_again_is_not_an_outage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (ca, tls) = certificates(&["dns.test"], true);
    let asked = Asked::default();
    let log = Arc::clone(&asked);
    tokio::spawn(serve_doh(listener, tls, move |query| {
        let reply = reply(query, &log)?;
        let slow = log.lock().last().is_some_and(|name| name == "slow.test");
        (!slow).then_some((200, reply))
    }));
    let proxies = Arc::new(Covering {
        proxy: proxy(
            "proxy.test",
            SocketAddr::from(([127, 0, 0, 1], port)),
            Behaviour::Unreachable,
        ),
        except: Some(Ipv4Addr::LOCALHOST.into()),
    });
    let config = secure_config(true, "127.0.0.1,192.0.2.53", "off", port, ca);
    let (go, held) = tokio::sync::watch::channel(false);
    let chains = build_asking_with(&config, None, Some(proxies), Arc::new(Held(held)));
    let tries = || asked.lock().iter().filter(|name| *name == "slow.test").count();

    let slow = lookup(&*chains.cached, "slow.test", Purpose::Page);
    let other = async {
        while tries() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let answer = lookup(&*chains.cached, "a.test", Purpose::Page).await;
        let first = tries();
        go.send(true).unwrap();
        (answer.map(|a| a.source), first)
    };
    let (slow, (other, first)) = tokio::join!(slow, other);
    assert_eq!(other, Ok(crate::Source::Doh));
    assert!(slow.is_err());
    assert!(first > 0 && tries() > first, "not tried again: {first}, {}", tries());
    let next = lookup(&*chains.cached, "next.test", Purpose::Page).await;
    assert_eq!(next.map(|a| a.source), Ok(crate::Source::Doh));
}

/// With a proxy variable that names no usable proxy nothing is asked, and the reason is given.
#[tokio::test]
async fn an_unusable_proxy_fails_the_lookup() {
    let (server, ca, asked) = secure_server(true).await;
    let plain = config(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", AWAY)]);
    let doh = secure_config(true, "127.0.0.1", "off", server.port(), ca);
    for config in [plain, doh] {
        let chains = build_asking(&config, None, Some(Arc::new(Unusable)));
        let error = lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap_err();
        assert!(error.to_string().contains("ALL_PROXY is no usable proxy"), "{error}");
    }
    assert!(asked.lock().is_empty());
}

/// Says yes to every question, and whether it said a proxy is in use.
#[derive(Default)]
struct Yes(Mutex<Vec<bool>>);

impl AskFallback for Yes {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
        self.0.lock().push(question.proxy);
        reply.answer(crate::FallbackAnswer::UntilRecovered);
    }

    fn withdrawn(&self) {}
}

/// While a proxy is in use `silent` acts as `off`, whether the proxy covers the server or not
/// and whether the lookup is its own. `ask` still asks.
#[tokio::test]
async fn silent_does_not_fall_back_past_a_proxy() {
    let (_closed, port) = closed_port().unwrap();
    let at = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let chains = |fallback, in_use: bool, proxies, ask: Option<Arc<Yes>>| -> (Chains, Arc<Fake>) {
        let system = Fake::new(ANSWER);
        let mut config = secure_config(true, "127.0.0.1", fallback, port, certificates(&["dns.test"], true).0);
        config.proxy = in_use;
        config.prompt = true;
        let ask = ask.map(|ask| ask as Arc<dyn AskFallback>);
        (build_asking_with(&config, ask, proxies, system.clone()), system)
    };
    let unreachable = proxy("127.0.0.1", at(port), Behaviour::Unreachable);
    for (in_use, proxies) in [
        (true, None),
        (false, covering(&unreachable)),
        (true, covering(&unreachable)),
    ] {
        for purpose in [Purpose::Page, Purpose::Proxy] {
            let (chains, system) = chains("silent", in_use, proxies.clone(), None);
            assert!(lookup(&*chains.cached, "a.test", purpose).await.is_err());
            assert!(system.asked().is_empty(), "{purpose:?}");
        }
    }
    // The system's resolver answers without a proxy, and with `ask` once the user allows it.
    let (without, _) = chains("silent", false, None, None);
    assert!(lookup(&*without.cached, "a.test", Purpose::Page).await.is_ok());
    let yes = Arc::new(Yes::default());
    let (asking, _) = chains("ask", true, covering(&unreachable), Some(yes.clone()));
    assert!(lookup(&*asking.cached, "a.test", Purpose::Page).await.is_ok());
    assert_eq!(*yes.0.lock(), [true]);
}

//! Nameservers asked directly, with hickory: `nameservers` mode, and the pieces `doh` and
//! `dot` share with it.

use crate::config::Remote;
use crate::hosts::Hosts;
use crate::proxy::{Route, Runtime};
use crate::{Answer, Name, Purpose, ResolveError, Resolver, Resolving, Source};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};
use hickory_resolver::config::{ConnectionConfig, NameServerConfig, ProtocolConfig, ResolverOpts};
use hickory_resolver::net::xfer::{DnsExchange, DnsHandle, RetryDnsHandle};
use hickory_resolver::net::{DnsError, NetError, NoRecords};
use hickory_resolver::proto::op::{DnsRequest, DnsRequestOptions, DnsResponse, Edns, Query, ResponseCode};
use hickory_resolver::proto::rr::rdata::opt::{EdnsCode, EdnsOption};
use hickory_resolver::proto::rr::{RData, RecordType};
use hickory_resolver::{ConnectionProvider, NameServerPool, PoolContext, TlsConfig};
use parking_lot::Mutex;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) type Client = RetryDnsHandle<NameServerPool<Heard>>;

/// Called for each reply a server sends, before hickory picks the error it returns.
pub(crate) type OnReply = Arc<dyn Fn() + Send + Sync>;

/// hickory's own connections, with each reply reported to `on_reply`: the pool and the
/// retries keep one error of several, and rank a timeout above an error answer. Queries over
/// TLS and HTTPS are padded.
#[derive(Clone)]
pub(crate) struct Heard {
    runtime: Runtime,
    on_reply: OnReply,
}

impl ConnectionProvider for Heard {
    type Conn = HeardConn;
    type FutureConn = BoxFuture<'static, Result<HeardConn, NetError>>;
    type RuntimeProvider = Runtime;

    fn new_connection(
        &self,
        ip: IpAddr,
        config: &ConnectionConfig,
        cx: &PoolContext,
    ) -> Result<Self::FutureConn, NetError> {
        let connecting = self.runtime.new_connection(ip, config, cx)?;
        let on_reply = Arc::clone(&self.on_reply);
        // Not on an unencrypted transport (RFC 7830 section 6).
        let pad = matches!(
            config.protocol,
            ProtocolConfig::Tls { .. } | ProtocolConfig::Https { .. }
        );
        Ok(async move {
            let conn = connecting.await?;
            Ok(HeardConn { conn, on_reply, pad })
        }
        .boxed())
    }

    fn runtime_provider(&self) -> &Runtime {
        &self.runtime
    }
}

#[derive(Clone)]
pub(crate) struct HeardConn {
    conn: DnsExchange<Runtime>,
    on_reply: OnReply,
    /// Pads each query, so its size does not give the name away.
    pad: bool,
}

impl DnsHandle for HeardConn {
    type Response = BoxStream<'static, Result<DnsResponse, NetError>>;
    type Runtime = Runtime;

    fn send(&self, mut request: DnsRequest) -> Self::Response {
        if self.pad {
            pad(&mut request);
        }
        let on_reply = Arc::clone(&self.on_reply);
        self.conn
            .send(request)
            .inspect(move |result| {
                if matches!(result, Ok(_) | Err(NetError::Dns(_) | NetError::Http { .. })) {
                    on_reply();
                }
            })
            .boxed()
    }
}

/// The block size a padded query is a multiple of (RFC 8467 section 4.1).
const PADDING_BLOCK: usize = 128;

/// Adds the EDNS(0) padding option (RFC 7830), filled with zeros up to the next multiple of
/// `PADDING_BLOCK` bytes. The ids hickory sets later do not change the length.
fn pad(request: &mut DnsRequest) {
    let padding = |len: usize| EdnsOption::Unknown(EdnsCode::Padding.into(), vec![0; len]);
    let options = request.edns.get_or_insert_with(Edns::new).options_mut();
    options.remove(EdnsCode::Padding);
    // Measured with the option in, empty: its own 4 bytes count too.
    options.insert(padding(0));
    let Ok(len) = request.to_vec().map(|bytes| bytes.len()) else {
        return;
    };
    let fill = (PADDING_BLOCK - len % PADDING_BLOCK) % PADDING_BLOCK;
    if let Some(edns) = request.edns.as_mut() {
        edns.options_mut().remove(EdnsCode::Padding);
        edns.options_mut().insert(padding(fill));
    }
}

/// Asks the nameservers itself, over UDP with TCP when an answer is truncated, or over TCP
/// only when a proxy covers the server: no proxy the engine speaks to carries UDP. hickory's
/// resolver is not used: it keeps a cache, and reads the hosts file from disk. Caching is a
/// layer of its own, and the hosts file comes from the broker.
pub(crate) struct Hickory {
    client: Mutex<Client>,
    /// Which nameservers a proxy covered when the client was made.
    covered: Mutex<Vec<bool>>,
    /// Makes a client for the same nameservers.
    renew: Box<dyn Fn() -> Client + Send + Sync>,
    hosts: Option<Arc<Hosts>>,
    /// The nameservers, and the proxies that may cover them.
    route: Option<(Arc<Route>, Vec<SocketAddr>)>,
    /// Query tasks that ran to the end.
    #[cfg(test)]
    finished: Arc<std::sync::atomic::AtomicUsize>,
}

impl Hickory {
    /// With `route`, through the proxy that covers each server.
    pub(crate) fn new(remote: &Remote, route: Option<Arc<Route>>) -> Result<Hickory, String> {
        let server = |addr: &SocketAddr, route: Option<&Route>| {
            let mut tcp = ConnectionConfig::tcp();
            tcp.port = addr.port();
            if route.is_some_and(|route| covered(route, *addr)) {
                return NameServerConfig::new(addr.ip(), true, vec![tcp]);
            }
            let mut udp = ConnectionConfig::udp();
            udp.port = addr.port();
            NameServerConfig::new(addr.ip(), true, vec![udp, tcp])
        };
        // No TLS here: an empty root store, so the system's is not read (and not needed).
        let config =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
        let nameservers = remote.nameservers.clone();
        let (timeout, retries) = (remote.timeout, remote.retries);
        let covering = route.clone().map(|route| (route, nameservers.clone()));
        let renew = Box::new(move || {
            let tls = TlsConfig { config: config.clone() };
            let servers = nameservers.iter().map(|addr| server(addr, route.as_deref()));
            client(servers, timeout, retries, tls, Arc::new(|| {}), route.clone())
        });
        Ok(Hickory {
            covered: Mutex::new(all_covered(covering.as_ref())),
            client: Mutex::new(renew()),
            renew,
            hosts: hosts(remote),
            route: covering,
            #[cfg(test)]
            finished: Arc::default(),
        })
    }
}

/// Also when the covering proxy cannot be used: the connection then fails with why.
fn covered(route: &Route, addr: SocketAddr) -> bool {
    !matches!(route.covering(addr), Ok(None))
}

fn all_covered(route: Option<&(Arc<Route>, Vec<SocketAddr>)>) -> Vec<bool> {
    route.map_or_else(Vec::new, |(route, servers)| {
        servers.iter().map(|addr| covered(route, *addr)).collect()
    })
}

/// A client for `servers`, through the proxies of `route`; `retries` are the tries after the first.
pub(crate) fn client(
    servers: impl IntoIterator<Item = NameServerConfig>,
    timeout: Duration,
    retries: usize,
    tls: TlsConfig,
    on_reply: OnReply,
    route: Option<Arc<Route>>,
) -> Client {
    // The other pool options keep hickory's defaults: two servers asked at once, the fastest
    // first (so the list's order does not count), random source ports. Retries are
    // `RetryDnsHandle`'s.
    let mut options = ResolverOpts::default();
    options.timeout = timeout;
    let context = Arc::new(PoolContext::new(options, tls));
    let heard = Heard {
        runtime: Runtime::new(route),
        on_reply,
    };
    let pool = NameServerPool::from_config(servers, context, heard);
    RetryDnsHandle::new(pool, retries)
}

/// The hosts file the broker read, when it is used.
pub(crate) fn hosts(remote: &Remote) -> Option<Arc<Hosts>> {
    remote.hosts.as_ref().map(|contents| Arc::new(Hosts::parse(contents)))
}

impl Resolver for Hickory {
    fn resolve(&self, name: &Name, _purpose: Purpose) -> Resolving {
        // An address is this machine's until the network changes: then the server is behind the
        // proxy, or no longer, which takes another client.
        // Under the lock until that is there: another lookup must not take the old one.
        let mut covered = self.covered.lock();
        let now = all_covered(self.route.as_ref());
        if *covered != now {
            *covered = now;
            self.flush();
        }
        drop(covered);
        let client = self.client.lock().clone();
        let hosts = self.hosts.clone();
        let route = self.route.clone();
        let name = name.as_str().to_string();
        #[cfg(test)]
        let finished = Arc::clone(&self.finished);
        spawned(async move {
            let answer = match query_name(&name) {
                Ok(query_name) => match from_hosts(hosts.as_deref(), &name) {
                    Some(answer) => Ok(answer),
                    None => {
                        let reachable = match &route {
                            Some((route, servers)) => route.proxies_resolve(servers).await,
                            None => Ok(()),
                        };
                        match reachable {
                            Ok(()) => ask(&client, query_name, Source::Nameserver, None)
                                .await
                                .map_err(|failure| failure.error),
                            Err(e) => Err(e),
                        }
                    }
                },
                Err(e) => Err(e),
            };
            #[cfg(test)]
            finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            answer
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    /// Keeps no answers, but hickory joins queries for one name: a new client, so a lookup
    /// after a flush does not get the answer to a query from before it.
    fn flush(&self) {
        *self.client.lock() = (self.renew)();
    }
}

/// Runs `lookup` as a task of its own: a caller that gives up (sonar's connect timeout) does
/// not cancel it.
pub(crate) fn spawned(
    lookup: impl std::future::Future<Output = Result<Answer, ResolveError>> + Send + 'static,
) -> Resolving {
    Box::pin(async move {
        tokio::spawn(lookup)
            .await
            .unwrap_or_else(|e| Err(ResolveError::Upstream(format!("the lookup stopped: {e}"))))
    })
}

/// A lookup that got no addresses, and what that says about the server.
#[derive(Debug, Clone)]
pub(crate) struct Failure {
    pub(crate) error: ResolveError,
    /// The server could not be reached: no answer in time, or no connection. Everything else,
    /// an answer with an error code included, is not.
    pub(crate) outage: bool,
    /// The server answered one of the queries: an error code, a DoH error status, or no
    /// records.
    pub(crate) answered: bool,
    /// The server's certificate was rejected on the way (`Secure` only).
    pub(crate) rejected: bool,
}

impl Failure {
    fn answer(error: ResolveError) -> Failure {
        Failure {
            error,
            outage: false,
            answered: true,
            rejected: false,
        }
    }

    pub(crate) fn outage(error: ResolveError) -> Failure {
        Failure {
            error,
            outage: true,
            answered: false,
            rejected: false,
        }
    }

    pub(crate) fn rejected(error: ResolveError) -> Failure {
        Failure {
            error,
            outage: false,
            answered: false,
            rejected: true,
        }
    }
}

impl From<ResolveError> for Failure {
    fn from(error: ResolveError) -> Failure {
        Failure {
            error,
            outage: false,
            answered: false,
            rejected: false,
        }
    }
}

/// `name` as hickory asks it. From the labels as they are: `from_ascii` is a zone-file
/// parser, with label rules of its own and backslash escapes, and the name is already
/// normalized. Asked as written, with no search list.
pub(crate) fn query_name(name: &str) -> Result<hickory_resolver::proto::rr::Name, ResolveError> {
    let labels = name.split('.').map(str::as_bytes);
    hickory_resolver::proto::rr::Name::from_labels(labels).map_err(|_| ResolveError::InvalidName)
}

/// The hosts file's addresses for `name`, if it has any.
pub(crate) fn from_hosts(hosts: Option<&Hosts>, name: &str) -> Option<Answer> {
    let addrs: Vec<SocketAddr> = hosts?
        .addresses(name)
        .into_iter()
        .map(|ip| SocketAddr::new(ip, 0))
        .collect();
    (!addrs.is_empty()).then_some(Answer {
        addrs,
        valid_until: None,
        source: Source::Hosts,
        cached: false,
    })
}

/// Asks the servers of `client` for the addresses of `name`. `bound` limits each query, the
/// connection to the server included: hickory gives that 5 s of its own.
pub(crate) async fn ask(
    client: &Client,
    name: hickory_resolver::proto::rr::Name,
    source: Source,
    bound: Option<Duration>,
) -> Result<Answer, Failure> {
    let (v6, v4) = futures_util::join!(
        addresses(client, name.clone(), RecordType::AAAA, bound),
        addresses(client, name, RecordType::A, bound)
    );
    // IPv6 first, as getaddrinfo orders them (RFC 6724) and Happy Eyeballs starts (RFC 8305).
    let mut addrs = Vec::new();
    let mut valid_until: Option<Instant> = None;
    let mut failure: Option<Failure> = None;
    // Unreachable only if neither query got an answer: one that did shows the server is there.
    let unreachable = [&v6, &v4].iter().all(|result| matches!(result, Err(f) if f.outage));
    let answer = [&v6, &v4].iter().any(|result| match result {
        Ok(_) => true,
        Err(f) => f.answered,
    });
    for result in [v6, v4] {
        match result {
            Ok((found, until)) => {
                addrs.extend(found.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                if let Some(until) = until {
                    valid_until = Some(valid_until.map_or(until, |t| t.min(until)));
                }
            }
            // One that does not exist outranks one that failed.
            Err(e) if e.error == ResolveError::NotFound => failure = Some(e),
            Err(e) => {
                failure.get_or_insert(e);
            }
        }
    }
    if addrs.is_empty() {
        let mut failure = failure.unwrap_or(Failure::from(ResolveError::NoAddresses));
        failure.outage = unreachable;
        failure.answered = answer;
        return Err(failure);
    }
    // One family failed (a timeout, a server error), so this is half an answer: good for this
    // lookup, but not to keep.
    if failure.is_some_and(|f| f.error != ResolveError::NotFound) {
        valid_until = Some(Instant::now());
    }
    Ok(Answer {
        addrs,
        valid_until,
        source,
        cached: false,
    })
}

/// The most aliases followed for one name. A reply that stops at an alias is asked again for
/// its target, so this also caps the queries per name.
const MAX_ALIASES: usize = 8;

/// The addresses of one record type, and until when they are valid: the shortest TTL of the
/// records used, the aliases on the way included, from when they came in. No records of that
/// type is an empty list, not an error.
async fn addresses(
    client: &Client,
    name: hickory_resolver::proto::rr::Name,
    kind: RecordType,
    bound: Option<Duration>,
) -> Result<(Vec<IpAddr>, Option<Instant>), Failure> {
    let mut asked = name.clone();
    let mut seen = vec![name.clone()];
    let mut valid_until: Option<Instant> = None;
    loop {
        let mut lookup = client.lookup(Query::query(asked.clone(), kind), DnsRequestOptions::default());
        let next = match bound {
            Some(bound) => match tokio::time::timeout(bound, lookup.next()).await {
                Ok(next) => next,
                Err(_) => return Err(Failure::outage(ResolveError::Timeout)),
            },
            None => lookup.next().await,
        };
        let response = match next {
            Some(Ok(response)) => response,
            Some(Err(e)) => return no_records(e),
            None => return Err(ResolveError::Upstream("no answer".to_string()).into()),
        };
        let received = Instant::now();
        let until = |ttl: u32| {
            // A TTL with the top bit set counts as 0 (RFC 2181 section 8).
            let ttl = if ttl > i32::MAX as u32 { 0 } else { ttl };
            received + Duration::from_secs(u64::from(ttl))
        };
        // Follow the aliases in this reply, from the name asked.
        let mut target = asked.clone();
        let mut ttls = Vec::new();
        while let Some(record) = response
            .answers
            .iter()
            .find(|record| record.name.eq_ignore_root(&target) && matches!(record.data, RData::CNAME(_)))
        {
            let RData::CNAME(alias) = &record.data else { break };
            if seen.iter().any(|name| name.eq_ignore_root(&alias.0)) {
                return Err(Failure::answer(ResolveError::Upstream(format!(
                    "the aliases of {name} go round in a circle"
                ))));
            }
            if seen.len() > MAX_ALIASES {
                return Err(Failure::answer(ResolveError::Upstream(format!(
                    "{name} has more than {MAX_ALIASES} aliases"
                ))));
            }
            ttls.push(record.ttl);
            target = alias.0.clone();
            seen.push(target.clone());
        }
        let records: Vec<_> = response
            .answers
            .iter()
            .filter(|record| record.record_type() == kind && record.name.eq_ignore_root(&target))
            .filter_map(|record| ip(&record.data).map(|ip| (ip, record.ttl)))
            .collect();
        if records.is_empty() {
            // hickory only makes an error of an answer section that is empty: an alias to a
            // name that does not exist comes here, with the NXDOMAIN of the end of the chain.
            match response.response_code {
                // The reply stops at an alias: ask for its target.
                ResponseCode::NoError if !target.eq_ignore_root(&asked) => {
                    valid_until = ttls.into_iter().map(until).chain(valid_until).min();
                    asked = target;
                    continue;
                }
                ResponseCode::NoError => return Ok((Vec::new(), None)),
                ResponseCode::NXDomain => return Err(Failure::answer(ResolveError::NotFound)),
                code => {
                    return Err(Failure::answer(ResolveError::Upstream(format!(
                        "the nameserver answered {code}"
                    ))))
                }
            }
        }
        ttls.extend(records.iter().map(|(_, ttl)| *ttl));
        let valid_until = ttls.into_iter().map(until).chain(valid_until).min();
        return Ok((records.into_iter().map(|(ip, _)| ip).collect(), valid_until));
    }
}

/// The longest part of a DoH error body that is kept: it is the server's text.
const MAX_BODY_CHARS: usize = 200;

fn no_records(error: NetError) -> Result<(Vec<IpAddr>, Option<Instant>), Failure> {
    let outage = is_outage(&error);
    let answered = matches!(error, NetError::Dns(_) | NetError::Http { .. });
    let error = match error {
        NetError::Dns(DnsError::NoRecordsFound(NoRecords {
            response_code: ResponseCode::NXDomain,
            ..
        })) => ResolveError::NotFound,
        NetError::Dns(DnsError::NoRecordsFound(_)) => return Ok((Vec::new(), None)),
        NetError::Timeout => ResolveError::Timeout,
        NetError::Http { status, body } => {
            let body: String = body.chars().take(MAX_BODY_CHARS).collect();
            ResolveError::Upstream(format!("the DoH server answered {status}: {body}"))
        }
        other => ResolveError::Upstream(other.to_string()),
    };
    Err(Failure {
        error,
        outage,
        answered,
        rejected: false,
    })
}

/// Whether `error` means the server could not be reached. A list of what is, not of what is
/// not: an error kind a later hickory adds is not an outage until it is put here.
fn is_outage(error: &NetError) -> bool {
    match error {
        NetError::Timeout | NetError::NoConnections => true,
        NetError::Io(e) => matches!(
            e.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
        ),
        _ => false,
    }
}

fn ip(data: &RData) -> Option<IpAddr> {
    match data {
        RData::A(a) => Some(IpAddr::V4(a.0)),
        RData::AAAA(aaaa) => Some(IpAddr::V6(aaaa.0)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup;
    use crate::testing::{ips, padded, response_to};
    use hickory_resolver::proto::op::Message;
    use hickory_resolver::proto::rr::rdata::{A, AAAA};
    use hickory_resolver::proto::rr::Record;
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    /// What the test server knows. A name it does not know is NXDOMAIN.
    #[derive(Default)]
    struct Zone {
        records: HashMap<&'static str, (Vec<IpAddr>, u32)>,
        /// name -> (target, TTL): answered with the CNAME and the target's records.
        cnames: HashMap<&'static str, (&'static str, u32)>,
        /// Answers a name in `cnames` with the CNAME only, as some servers do.
        alias_only: bool,
        /// An address of another name, in every answer.
        stray: Option<(&'static str, Ipv4Addr)>,
        /// Never answers.
        silent: bool,
        /// Waits this long before each answer.
        delay: Option<Duration>,
        /// Waits this long before each AAAA answer.
        delay_aaaa: Option<Duration>,
        /// Answers over UDP truncated and empty, so the client has to ask again over TCP.
        truncate_udp: bool,
    }

    /// (name, type, "udp" or "tcp", padded) of each query the server got.
    type Asked = Mutex<Vec<(String, RecordType, &'static str, bool)>>;

    /// A DNS server on loopback, UDP and TCP on one port.
    struct Server {
        addr: SocketAddr,
        asked: Arc<Asked>,
        answered: Arc<AtomicUsize>,
    }

    impl Server {
        fn asked(&self, kind: RecordType) -> Vec<(String, &'static str)> {
            self.asked
                .lock()
                .iter()
                .filter(|(_, k, _, _)| *k == kind)
                .map(|(name, _, transport, _)| (name.clone(), *transport))
                .collect()
        }
    }

    async fn server(zone: Zone) -> Server {
        // UDP and TCP on the same free port: try again when the TCP one is taken.
        let (udp, tcp) = loop {
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            if let Ok(tcp) = TcpListener::bind(udp.local_addr().unwrap()).await {
                break (Arc::new(udp), tcp);
            }
        };
        let addr = udp.local_addr().unwrap();
        let zone = Arc::new(zone);
        let asked: Arc<Asked> = Arc::default();
        let answered = Arc::new(AtomicUsize::new(0));

        let (z, a, n, socket) = (zone.clone(), asked.clone(), answered.clone(), udp.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok((len, from)) = socket.recv_from(&mut buf).await {
                let request = buf[..len].to_vec();
                let (z, a, n, socket) = (z.clone(), a.clone(), n.clone(), socket.clone());
                tokio::spawn(async move {
                    if let Some(reply) = reply(&z, &a, &request, "udp").await {
                        let _ = socket.send_to(&reply, from).await;
                        n.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        let (z, a, n) = (zone, asked.clone(), answered.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = tcp.accept().await {
                let (z, a, n) = (z.clone(), a.clone(), n.clone());
                tokio::spawn(async move {
                    loop {
                        let mut len = [0u8; 2];
                        if stream.read_exact(&mut len).await.is_err() {
                            return;
                        }
                        let mut request = vec![0u8; usize::from(u16::from_be_bytes(len))];
                        if stream.read_exact(&mut request).await.is_err() {
                            return;
                        }
                        if let Some(reply) = reply(&z, &a, &request, "tcp").await {
                            let len = u16::try_from(reply.len()).unwrap().to_be_bytes();
                            let _ = stream.write_all(&len).await;
                            let _ = stream.write_all(&reply).await;
                            n.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        Server { addr, asked, answered }
    }

    async fn reply(zone: &Zone, asked: &Asked, request: &[u8], transport: &'static str) -> Option<Vec<u8>> {
        let request = Message::from_vec(request).ok()?;
        let query = request.queries.first()?.clone();
        // The labels as sent, not `to_ascii`, which escapes them.
        let name = query
            .name()
            .to_lowercase()
            .iter()
            .map(|label| String::from_utf8_lossy(label).into_owned())
            .collect::<Vec<_>>()
            .join(".");
        let padded = padded(&request);
        asked.lock().push((name.clone(), query.query_type(), transport, padded));
        if zone.silent {
            return None;
        }
        if let Some(delay) = zone.delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(delay) = zone.delay_aaaa.filter(|_| query.query_type() == RecordType::AAAA) {
            tokio::time::sleep(delay).await;
        }
        let mut response = response_to(&request, &query);
        response.metadata.recursion_desired = request.metadata.recursion_desired;
        let mut owner = query.name().clone();
        let mut name = name;
        if let Some((target, ttl)) = zone.cnames.get(name.as_str()) {
            let target_name = hickory_resolver::proto::rr::Name::from_ascii(format!("{target}.")).unwrap();
            let data = RData::CNAME(hickory_resolver::proto::rr::rdata::CNAME(target_name.clone()));
            response.add_answer(Record::from_rdata(owner, *ttl, data));
            if zone.alias_only {
                return response.to_vec().ok();
            }
            owner = target_name;
            name = (*target).to_string();
        }
        if let Some((stray, ip)) = zone.stray {
            let stray = hickory_resolver::proto::rr::Name::from_ascii(format!("{stray}.")).unwrap();
            response.add_answer(Record::from_rdata(stray, 60, RData::A(A(ip))));
        }
        match zone.records.get(name.as_str()) {
            None => response.metadata.response_code = ResponseCode::NXDomain,
            Some(_) if transport == "udp" && zone.truncate_udp => response.metadata.truncation = true,
            Some((ips, ttl)) => {
                for ip in ips {
                    let data = match (ip, query.query_type()) {
                        (IpAddr::V4(v4), RecordType::A) => RData::A(A(*v4)),
                        (IpAddr::V6(v6), RecordType::AAAA) => RData::AAAA(AAAA(*v6)),
                        _ => continue,
                    };
                    response.add_answer(Record::from_rdata(owner.clone(), *ttl, data));
                }
            }
        }
        response.to_vec().ok()
    }

    fn remote(server: &Server) -> Remote {
        Remote {
            nameservers: vec![server.addr],
            ..Remote::default()
        }
    }

    /// Plain DNS opens no TLS connection, so it does not need the system's CA certificates.
    /// Runs this test binary again with none: the paths are read once per process.
    #[test]
    fn nameservers_mode_needs_no_ca_certificates() {
        let dir = std::env::temp_dir().join(format!("gosub-dns-no-ca-{}", std::process::id()));
        let certs = dir.join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        let file = dir.join("ca.pem");
        std::fs::write(&file, "").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "hickory::tests::builds_without_ca_certificates", "--ignored"])
            .env("SSL_CERT_FILE", &file)
            .env("SSL_CERT_DIR", &certs)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    #[ignore = "run by nameservers_mode_needs_no_ca_certificates"]
    fn builds_without_ca_certificates() {
        let remote = Remote {
            nameservers: vec![SocketAddr::from(([127, 0, 0, 1], 53))],
            ..Remote::default()
        };
        if let Err(e) = Hickory::new(&remote, None) {
            panic!("{e}");
        }
    }

    fn zone(records: &[(&'static str, &[&str], u32)]) -> Zone {
        Zone {
            records: records
                .iter()
                .map(|(name, ips, ttl)| (*name, (ips.iter().map(|ip| ip.parse().unwrap()).collect(), *ttl)))
                .collect(),
            ..Zone::default()
        }
    }

    #[tokio::test]
    async fn a_nameserver_answers_with_both_address_families() {
        let server = server(zone(&[("a.test", &["192.0.2.1", "2001:db8::1"], 300)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "A.Test", Purpose::Page).await.unwrap();
        assert_eq!(
            ips(&answer),
            ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()]
        );
        assert_eq!(answer.source, Source::Nameserver);
        assert!(!answer.cached);
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(
            left > Duration::from_secs(290) && left <= Duration::from_secs(300),
            "{left:?}"
        );
    }

    /// The shortest TTL of the records counts.
    #[tokio::test]
    async fn valid_until_comes_from_the_record_ttl() {
        let server = server(zone(&[("short.test", &["192.0.2.1"], 7)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "short.test", Purpose::Page).await.unwrap();
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(
            left > Duration::from_secs(5) && left <= Duration::from_secs(7),
            "{left:?}"
        );
    }

    /// An answer through a CNAME is valid no longer than the CNAME.
    #[tokio::test]
    async fn a_cname_with_a_shorter_ttl_shortens_the_answer() {
        let mut zone = zone(&[("target.test", &["192.0.2.1", "2001:db8::1"], 300)]);
        zone.cnames.insert("c.test", ("target.test", 5));
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "c.test", Purpose::Page).await.unwrap();
        assert_eq!(
            ips(&answer),
            ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()]
        );
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(
            left > Duration::from_secs(3) && left <= Duration::from_secs(5),
            "{left:?}"
        );
    }

    /// The end of the chain decides: a CNAME to a name that does not exist is not found.
    #[tokio::test]
    async fn a_cname_to_a_missing_name_is_not_found() {
        let mut zone = zone(&[]);
        zone.cnames.insert("dangling.test", ("gone.test", 60));
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        assert_eq!(
            lookup(&dns, "dangling.test", Purpose::Page).await,
            Err(ResolveError::NotFound)
        );
    }

    /// A server that answers with the alias only is asked again for its target, and the
    /// answer is valid no longer than the alias.
    #[tokio::test]
    async fn an_alias_without_its_addresses_is_followed() {
        let mut zone = zone(&[("target.test", &["192.0.2.1", "2001:db8::1"], 300)]);
        zone.cnames.insert("c.test", ("b.test", 300));
        zone.cnames.insert("b.test", ("target.test", 5));
        zone.alias_only = true;
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "c.test", Purpose::Page).await.unwrap();
        assert_eq!(
            ips(&answer),
            ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()]
        );
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(
            left > Duration::from_secs(3) && left <= Duration::from_secs(5),
            "{left:?}"
        );
        let names = |kind| server.asked(kind).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(names(RecordType::A), ["c.test", "b.test", "target.test"]);
        assert_eq!(names(RecordType::AAAA), ["c.test", "b.test", "target.test"]);
    }

    /// Aliases that lead back to a name already seen, or more than eight of them, are an
    /// error, and each name is asked once.
    #[tokio::test]
    async fn aliases_in_a_circle_or_too_many_are_an_error() {
        let chain: Vec<&'static str> = (0..=9).map(|i| &*format!("n{i}.test").leak()).collect();
        let mut zone = zone(&[("n9.test", &["192.0.2.1"], 60), ("n8.test", &["192.0.2.2"], 60)]);
        for pair in chain.windows(2) {
            zone.cnames.insert(pair[0], (pair[1], 60));
        }
        zone.cnames.insert("loop1.test", ("loop2.test", 60));
        zone.cnames.insert("loop2.test", ("loop1.test", 60));
        zone.alias_only = true;
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();

        let failed = lookup(&dns, "loop1.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.contains("go round in a circle")),
            "{failed:?}"
        );
        assert_eq!(server.asked(RecordType::A).len(), 2);

        // n1 has eight aliases up to n9; n0 has nine.
        let answer = lookup(&dns, "n1.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        let failed = lookup(&dns, "n0.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.contains("more than 8 aliases")),
            "{failed:?}"
        );
    }

    /// An alias the server answers alone, to a name that does not exist, is not found.
    #[tokio::test]
    async fn an_alias_alone_to_a_missing_name_is_not_found() {
        let mut zone = zone(&[]);
        zone.cnames.insert("dangling.test", ("gone.test", 60));
        zone.alias_only = true;
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        assert_eq!(
            lookup(&dns, "dangling.test", Purpose::Page).await,
            Err(ResolveError::NotFound)
        );
    }

    /// Only the addresses of the name asked, or of the end of its aliases, are used.
    #[tokio::test]
    async fn an_address_of_another_name_in_the_answer_is_not_used() {
        let mut zone = zone(&[("a.test", &["192.0.2.1"], 60), ("target.test", &["192.0.2.2"], 60)]);
        zone.cnames.insert("c.test", ("target.test", 60));
        zone.stray = Some(("other.test", Ipv4Addr::new(203, 0, 113, 9)));
        let server = server(zone).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        let answer = lookup(&dns, "c.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.2".parse::<IpAddr>().unwrap()]);
    }

    /// A TTL with the top bit set is 0, not 68 years.
    #[tokio::test]
    async fn a_ttl_over_the_signed_range_counts_as_zero() {
        let server = server(zone(&[("big.test", &["192.0.2.1"], u32::MAX)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "big.test", Purpose::Page).await.unwrap();
        assert!(
            answer.valid_until.unwrap() <= Instant::now(),
            "{:?}",
            answer.valid_until
        );
    }

    /// Any label the URL parser lets through is asked as it is; only a name DNS cannot carry is
    /// invalid.
    #[tokio::test]
    async fn a_name_is_asked_as_written() {
        let server = server(zone(&[])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        for name in ["-a.test", "a!b.test", "a+b.test", "~user.test", "_dmarc.test"] {
            assert_eq!(
                lookup(&dns, name, Purpose::Page).await,
                Err(ResolveError::NotFound),
                "{name}"
            );
            assert_eq!(server.asked(RecordType::A).last().map(|(n, _)| n.as_str()), Some(name));
        }
        // A backslash is a character, not an escape: the server gets the name given.
        let client = dns.client.lock().clone();
        let _ = ask(&client, query_name("a\\.b.test").unwrap(), Source::Nameserver, None).await;
        let asked = server.asked.lock().last().map(|(n, _, _, _)| n.clone());
        assert_eq!(asked.as_deref(), Some("a\\.b.test"));

        let before = server.asked.lock().len();
        let long = format!("{}.test", "a".repeat(64));
        assert_eq!(lookup(&dns, &long, Purpose::Page).await, Err(ResolveError::InvalidName));
        assert_eq!(server.asked.lock().len(), before);
    }

    /// The TTL counts from when each answer came in: a slow AAAA answer does not stretch the
    /// A record's.
    #[tokio::test]
    async fn valid_until_counts_from_each_answer() {
        let server = server(Zone {
            delay_aaaa: Some(Duration::from_millis(300)),
            ..zone(&[("a.test", &["192.0.2.1", "2001:db8::1"], 1)])
        })
        .await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        // A came in at about 0 s, so about 0.7 s is left; from the end it would be 1 s.
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(left < Duration::from_millis(850), "{left:?}");
    }

    /// An answer with one family missing because its query failed is used, but expires at
    /// once, so the cache asks again next time, also with a TTL override.
    #[tokio::test]
    async fn an_answer_with_one_family_failed_is_not_kept() {
        let server = server(Zone {
            delay_aaaa: Some(Duration::from_secs(2)),
            ..zone(&[("a.test", &["192.0.2.1", "2001:db8::1"], 300)])
        })
        .await;
        let dns = Hickory::new(
            &Remote {
                timeout: Duration::from_millis(300),
                retries: 0,
                ..remote(&server)
            },
            None,
        )
        .unwrap();
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        assert!(answer.valid_until.unwrap() <= Instant::now(), "{answer:?}");

        let dns: Arc<dyn Resolver> = Arc::new(dns);
        for ttl_override in [None, Some(Duration::from_secs(3600))] {
            let before = server.asked(RecordType::A).len();
            let cache = crate::cache::Cache::new(
                Arc::clone(&dns),
                crate::cache::CacheRules {
                    ttl_override,
                    ..Default::default()
                },
            );
            for _ in 0..2 {
                let answer = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
                assert!(!answer.cached, "{ttl_override:?}");
            }
            assert_eq!(server.asked(RecordType::A).len(), before + 2, "{ttl_override:?}");
        }
    }

    /// Both families answered, one with no records: a whole answer, kept for its TTL.
    #[tokio::test]
    async fn an_answer_with_no_records_in_one_family_is_whole() {
        let server = server(zone(&[("a.test", &["192.0.2.1"], 300)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        let left = answer.valid_until.unwrap() - Instant::now();
        assert!(left > Duration::from_secs(290), "{left:?}");
    }

    #[tokio::test]
    async fn a_name_the_server_does_not_know_is_not_found() {
        let server = server(zone(&[])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        assert_eq!(
            lookup(&dns, "missing.test", Purpose::Page).await,
            Err(ResolveError::NotFound)
        );
    }

    #[tokio::test]
    async fn a_name_without_address_records_has_no_addresses() {
        let server = server(zone(&[("empty.test", &[], 300)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        assert_eq!(
            lookup(&dns, "empty.test", Purpose::Page).await,
            Err(ResolveError::NoAddresses)
        );
    }

    /// A server that never answers is asked once and then once per retry. Within a try hickory
    /// may send a UDP query again (after 333 ms at the earliest); a 300 ms timeout leaves no
    /// room for that, so here each try is one query.
    #[tokio::test]
    async fn a_silent_server_times_out_after_the_retries() {
        let server = server(Zone {
            silent: true,
            ..Zone::default()
        })
        .await;
        for retries in [0, 2] {
            server.asked.lock().clear();
            let dns = Hickory::new(
                &Remote {
                    timeout: Duration::from_millis(300),
                    retries,
                    ..remote(&server)
                },
                None,
            )
            .unwrap();
            assert_eq!(
                lookup(&dns, "slow.test", Purpose::Page).await,
                Err(ResolveError::Timeout)
            );
            assert_eq!(
                server.asked(RecordType::A).len(),
                1 + retries,
                "{:?}",
                server.asked(RecordType::A)
            );
        }
    }

    /// A line that is not UTF-8 is one bad line, not the end of the file.
    #[tokio::test]
    async fn a_hosts_line_that_is_not_utf8_skips_only_that_line() {
        let server = server(zone(&[("b.test", &["192.0.2.50"], 300)])).await;
        let hosts = b"192.0.2.1 a.test\n# caf\xe9\n192.0.2.3 caf\xe9.test\n192.0.2.2 b.test\n".to_vec();
        let dns = Hickory::new(
            &Remote {
                hosts: Some(hosts),
                ..remote(&server)
            },
            None,
        )
        .unwrap();
        for (name, ip) in [("a.test", "192.0.2.1"), ("b.test", "192.0.2.2")] {
            let answer = lookup(&dns, name, Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::Hosts, "{name}");
            assert_eq!(ips(&answer), [ip.parse::<IpAddr>().unwrap()], "{name}");
        }
        assert!(server.asked(RecordType::A).is_empty());
    }

    /// A `Hickory` that asks `server`, with `hosts` as its hosts file.
    fn with_hosts(server: &Server, hosts: &[u8]) -> Hickory {
        let remote = Remote {
            hosts: Some(hosts.to_vec()),
            ..remote(server)
        };
        Hickory::new(&remote, None).unwrap()
    }

    /// As hosts(5) has it: an address, its names, comments. A line that does not parse is
    /// skipped, and the rest of the file counts.
    #[tokio::test]
    async fn the_hosts_file_gives_each_name_its_addresses() {
        let server = server(zone(&[])).await;
        let hosts = "\u{feff}192.0.2.1 first.test\r\n\
            \t192.0.2.2\tTabs.Test  alias.test. # comment.test\r\n\
            #192.0.2.3 off.test\n\
            \n\
            192.0.2.4\n\
            192.0.2.5 two.test\n\
            2001:db8::5 two.test v6.test\n\
            192.0.2.6 two.test\n\
            192.0.2.5 TWO.test\n\
            2001:db8::4 two.test\n\
            fe80::1%lo0 scoped.test\n\
            localhost bad.test\n\
            192.0.2.7 a..test b.test.. good.test\n\
            192.0.2.8 b\u{fc}cher.test _x.B\u{dc}cher.test\n\
            192.0.2.10 1a.\u{5d0}.test a\u{3002}c.test\n\
            192.0.2.9 last.test";
        let dns = with_hosts(&server, hosts.as_bytes());
        for (name, addrs) in [
            ("first.test", &["192.0.2.1"][..]),
            ("FIRST.test.", &["192.0.2.1"]),
            ("tabs.test", &["192.0.2.2"]),
            ("alias.test", &["192.0.2.2"]),
            // IPv6 first, each family in the order of the file.
            (
                "two.test",
                &["2001:db8::5", "2001:db8::4", "192.0.2.5", "192.0.2.6", "192.0.2.5"],
            ),
            ("v6.test", &["2001:db8::5"]),
            ("good.test", &["192.0.2.7"]),
            ("xn--bcher-kva.test", &["192.0.2.8"]),
            ("_x.xn--bcher-kva.test", &["192.0.2.8"]),
            // A right-to-left label next to one that starts with a digit.
            ("1a.xn--4db.test", &["192.0.2.10"]),
            ("last.test", &["192.0.2.9"]),
        ] {
            let answer = lookup(&dns, name, Purpose::Page).await.unwrap();
            let addrs: Vec<IpAddr> = addrs.iter().map(|ip| ip.parse().unwrap()).collect();
            assert_eq!((answer.source, ips(&answer)), (Source::Hosts, addrs), "{name}");
            assert_eq!(answer.valid_until, None, "{name}");
        }
        assert!(server.asked(RecordType::A).is_empty());
        for name in [
            "comment.test",
            "off.test",
            "scoped.test",
            "bad.test",
            "b.test",
            "a.c.test",
            "test",
        ] {
            let answer = lookup(&dns, name, Purpose::Page).await;
            assert_eq!(answer, Err(ResolveError::NotFound), "{name}");
        }
        // In the file, but no name DNS can carry.
        let answer = lookup(&dns, "a..test", Purpose::Page).await;
        assert_eq!(answer, Err(ResolveError::InvalidName));
    }

    /// A name on many lines: each address is added, and those before it are not copied.
    #[tokio::test]
    async fn a_hosts_name_repeated_many_times_loads_in_linear_time() {
        let server = server(zone(&[])).await;
        let hosts = b"192.0.2.9 i.test\n".repeat(10_000);
        let started = Instant::now();
        let dns = with_hosts(&server, &hosts);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        let answer = lookup(&dns, "i.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.addrs.len(), 10_000);
    }

    /// An ASCII label is kept as written, as in a query, also next to one that is not ASCII.
    #[tokio::test]
    async fn a_hosts_name_is_taken_as_written() {
        let server = server(zone(&[])).await;
        let names = [
            "-a.test",
            "a!b.test",
            "a+b.test",
            "~user.test",
            "a\\.b.test",
            "_dmarc.test",
        ];
        let dns = with_hosts(
            &server,
            format!("192.0.2.1 {} -a.b\u{fc}cher.test\n", names.join(" ")).as_bytes(),
        );
        for name in names.into_iter().chain(["-a.xn--bcher-kva.test"]) {
            let answer = lookup(&dns, name, Purpose::Page).await;
            assert_eq!(answer.map(|answer| answer.source), Ok(Source::Hosts), "{name}");
        }
    }

    /// The servers are a set, not a list in order: a silent one is passed over, and two are
    /// asked at once.
    #[tokio::test]
    async fn a_silent_server_is_passed_over_and_two_are_asked_at_once() {
        let silent = server(Zone {
            silent: true,
            ..Zone::default()
        })
        .await;
        let alive = server(zone(&[("a.test", &["192.0.2.1"], 300)])).await;
        for order in [[silent.addr, alive.addr], [alive.addr, silent.addr]] {
            silent.asked.lock().clear();
            alive.asked.lock().clear();
            let dns = Hickory::new(
                &Remote {
                    nameservers: order.to_vec(),
                    ..Remote::default()
                },
                None,
            )
            .unwrap();
            let started = Instant::now();
            let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
            assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
            assert_eq!(silent.asked(RecordType::A).len(), 1, "{order:?}");
            assert_eq!(alive.asked(RecordType::A).len(), 1, "{order:?}");
        }
    }

    #[tokio::test]
    async fn the_hosts_file_answers_first_when_it_is_on() {
        let server = server(zone(&[("h.test", &["192.0.2.1"], 300)])).await;
        let hosts = b"# comment\n192.0.2.9 h.test alias.test\n".to_vec();
        let on = Hickory::new(
            &Remote {
                hosts: Some(hosts),
                ..remote(&server)
            },
            None,
        )
        .unwrap();
        let answer = lookup(&on, "h.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.9".parse::<IpAddr>().unwrap()]);
        assert_eq!(answer.source, Source::Hosts);
        assert!(server.asked(RecordType::A).is_empty());

        let off = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&off, "h.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        assert_eq!(answer.source, Source::Nameserver);
    }

    /// hickory keeps nothing: the second lookup of a name goes to the server again.
    #[tokio::test]
    async fn every_lookup_reaches_the_server() {
        let server = server(zone(&[("a.test", &["192.0.2.1"], 300)])).await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(server.asked(RecordType::A).len(), 2);
        assert_eq!(server.asked(RecordType::AAAA).len(), 2);
    }

    /// The caller gives up while the server is still thinking: the query is not cancelled,
    /// the server's answer is taken and the query's task ends.
    #[tokio::test]
    async fn a_dropped_caller_does_not_cancel_the_query() {
        let server = server(Zone {
            delay: Some(Duration::from_millis(300)),
            ..zone(&[("a.test", &["192.0.2.1"], 300)])
        })
        .await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let caller = lookup(&dns, "a.test", Purpose::Page);
        let gave_up = tokio::time::timeout(Duration::from_millis(50), caller).await;
        assert!(gave_up.is_err(), "answered before the caller gave up");
        assert_eq!(dns.finished.load(Ordering::SeqCst), 0);

        let deadline = Instant::now() + Duration::from_secs(5);
        while dns.finished.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(dns.finished.load(Ordering::SeqCst), 1, "the query task did not finish");
        assert_eq!(server.answered.load(Ordering::SeqCst), 2, "A and AAAA answered");
    }

    /// A truncated answer over UDP is asked again over TCP.
    #[tokio::test]
    async fn a_truncated_answer_is_asked_again_over_tcp() {
        let server = server(Zone {
            truncate_udp: true,
            ..zone(&[("big.test", &["192.0.2.1"], 300)])
        })
        .await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        let answer = lookup(&dns, "big.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        assert_eq!(
            server.asked(RecordType::A),
            [("big.test".to_string(), "udp"), ("big.test".to_string(), "tcp")]
        );
    }

    /// A request without EDNS gets it, and a padding option already on the request is
    /// replaced, not added to.
    #[test]
    fn pad_adds_edns_and_replaces_an_earlier_padding_option() {
        let query = Query::query(query_name("a.test").unwrap(), RecordType::A);
        let mut options = DnsRequestOptions::default();
        options.use_edns = false;
        let mut request = DnsRequest::from_query(query.clone(), options);
        assert!(request.edns.is_none());
        pad(&mut request);
        assert!(request.edns.is_some());
        assert_eq!(request.to_vec().unwrap().len() % PADDING_BLOCK, 0);

        let mut request = DnsRequest::from_query(query, DnsRequestOptions::default());
        let options = request.edns.as_mut().unwrap().options_mut();
        options.insert(EdnsOption::Unknown(EdnsCode::Padding.into(), vec![0; 50]));
        options.insert(EdnsOption::Unknown(EdnsCode::Padding.into(), vec![0; 3]));
        options.insert(EdnsOption::Unknown(65001, vec![1, 2]));
        pad(&mut request);
        let edns = request.edns.as_ref().unwrap();
        assert_eq!(edns.options().get_all(EdnsCode::Padding).len(), 1);
        assert!(edns.option(EdnsCode::Unknown(65001)).is_some());
        assert_eq!(request.to_vec().unwrap().len(), PADDING_BLOCK);
    }

    /// Plain UDP and TCP are readable on the wire anyway: their queries are not padded.
    #[tokio::test]
    async fn nameservers_mode_does_not_pad() {
        let server = server(Zone {
            truncate_udp: true,
            ..zone(&[("big.test", &["192.0.2.1"], 300)])
        })
        .await;
        let dns = Hickory::new(&remote(&server), None).unwrap();
        lookup(&dns, "big.test", Purpose::Page).await.unwrap();
        let asked = server.asked.lock().clone();
        assert!(
            asked.iter().any(|(_, _, transport, _)| *transport == "udp"),
            "{asked:?}"
        );
        assert!(
            asked.iter().any(|(_, _, transport, _)| *transport == "tcp"),
            "{asked:?}"
        );
        assert!(asked.iter().all(|(_, _, _, padded)| !padded), "{asked:?}");
    }

    /// A lookup after a flush does not join a query from before it.
    #[tokio::test]
    async fn a_lookup_after_a_flush_asks_again() {
        let zone = Zone {
            records: HashMap::from([("a.test", (vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))], 60))]),
            delay: Some(Duration::from_millis(300)),
            ..Zone::default()
        };
        let server = server(zone).await;
        let dns = Arc::new(Hickory::new(&remote(&server), None).unwrap());
        let first = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { lookup(&*dns, "a.test", Purpose::Page).await }
        });
        while server.asked(RecordType::A).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        dns.flush();
        lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
        first.await.unwrap().unwrap();
        assert_eq!(server.asked(RecordType::A).len(), 2);
    }
}

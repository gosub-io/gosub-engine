//! Connections to a DNS server through the proxy that covers it. hickory knows no proxies: it
//! opens its TCP connections through [`Runtime`], which gets a tunnel from the embedder's
//! [`Proxy`] instead.
//!
//! The proxy's own name cannot be looked up through the proxy. [`ByPurpose`] sends those
//! lookups to a second resolver, which connects directly.

use crate::{lookup, Name, Purpose, ResolveError, Resolver, Resolving};
use futures_util::future::BoxFuture;
use hickory_resolver::net::runtime::iocompat::AsyncIoTokioAsStd;
use hickory_resolver::net::runtime::{RuntimeProvider, TokioHandle, TokioRuntimeProvider, TokioTime};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};

/// How long a tunnel may take when hickory gives no limit; its own for a direct connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the last addresses of a proxy are used after a lookup of its name got no answer,
/// before the next one.
const LOOKUP_AGAIN: Duration = Duration::from_secs(30);

/// How long an answer for a proxy's name is used without a lookup: for the connection right after
/// the lookup, not on the time the DNS server has to answer. `Route::own` keeps it for longer.
const JUST_LOOKED_UP: Duration = Duration::from_secs(5);

/// A DNS server that is about to be connected to.
#[derive(Debug, Clone, Copy)]
pub struct DnsServer<'a> {
    pub addr: SocketAddr,
    /// Its name; `None` in `nameservers` mode, where servers are given by address.
    pub name: Option<&'a str>,
    /// Asked over HTTPS. Otherwise over TLS, or unencrypted.
    pub https: bool,
}

/// The embedder's proxies.
pub trait Proxies: Send + Sync {
    /// The proxy a connection to `server` goes through, `None` for a direct one, or why there
    /// is no connection: the proxy that would carry it cannot be used.
    fn covering(&self, server: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String>;
}

/// One proxy.
pub trait Proxy: Send + Sync {
    /// Its own host: a name, or an address without brackets.
    fn host(&self) -> &str;

    /// A connection to `server` through the proxy, which is at one of `at` (the port is not
    /// set). Dropped when it takes too long.
    fn tunnel(&self, at: Vec<SocketAddr>, server: SocketAddr) -> BoxFuture<'static, Result<Tunnel, TunnelError>>;
}

/// A connection, for hickory to talk over.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Sync {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Stream for T {}

pub type Tunnel = Box<dyn Stream>;

/// Why there is no tunnel.
#[derive(Debug)]
pub enum TunnelError {
    /// The connection to the proxy failed. Counts as the same failure of a direct connection
    /// to the DNS server does.
    Connection(Error),
    /// The proxy answered, and does not connect to the server. Never an outage.
    Refused(String),
}

/// The proxies as one resolver uses them.
pub(crate) struct Route {
    pub(crate) proxies: Arc<dyn Proxies>,
    /// Looks up the proxies' own names, directly.
    pub(crate) own: Arc<dyn Resolver>,
    /// The DoH or DoT server's name.
    pub(crate) name: Option<String>,
    pub(crate) https: bool,
    /// The addresses last found for each proxy, by its host.
    found: Mutex<HashMap<String, Found>>,
    /// Counted under the lock of `found`: a lookup from before a flush leaves nothing there.
    flushes: AtomicUsize,
    /// [`LOOKUP_AGAIN`].
    lookup_again: Duration,
}

struct Found {
    addrs: Vec<SocketAddr>,
    /// When there were none before.
    since: Instant,
    /// When the last lookup ended.
    at: Instant,
    /// The last lookup got no answer; the addresses are from before it.
    unanswered: bool,
}

impl Route {
    pub(crate) fn new(proxies: Arc<dyn Proxies>, own: Arc<dyn Resolver>, name: Option<String>, https: bool) -> Route {
        Route {
            proxies,
            own,
            name,
            https,
            found: Mutex::default(),
            flushes: AtomicUsize::new(0),
            lookup_again: LOOKUP_AGAIN,
        }
    }

    /// The proxy a connection to `addr` goes through. In `nameservers` mode a server on this
    /// machine or link is always asked directly: `127.0.0.53` would be another one behind the
    /// proxy.
    pub(crate) fn covering(&self, addr: SocketAddr) -> Result<Option<Arc<dyn Proxy>>, String> {
        if self.name.is_none() && (on_this_link(addr.ip()) || on_this_machine(addr.ip())) {
            return Ok(None);
        }
        self.proxies.covering(&DnsServer {
            addr,
            name: self.name.as_deref(),
            https: self.https,
        })
    }

    /// Fails when none of `servers` can be asked because the names of the proxies that cover
    /// them do not resolve. Asked before a query: found out while connecting, it would look as
    /// if the DNS server could not be reached, and the names of pages could go to the system's
    /// resolver for it.
    ///
    /// A name that resolved before and now gets no answer keeps its addresses: the DNS server
    /// may be out of reach but for the proxy.
    pub(crate) async fn proxies_resolve(&self, servers: &[SocketAddr]) -> Result<(), ResolveError> {
        let mut hosts: Vec<String> = Vec::new();
        for server in servers {
            match self.covering(*server) {
                Ok(Some(proxy)) if !hosts.iter().any(|host| host == proxy.host()) => hosts.push(proxy.host().into()),
                Ok(Some(_)) => {}
                Ok(None) => return Ok(()),
                // The connection says why.
                Err(_) => {}
            }
        }
        let mut failed = None;
        for host in hosts {
            let waits = |found: &Found| found.unanswered && found.at.elapsed() < self.lookup_again;
            if self.found.lock().get(&host).is_some_and(waits) {
                return Ok(());
            }
            match self.look_up(&host, None).await {
                Ok(_) => return Ok(()),
                // The user is asked about the proxy's name; the page waits for that answer.
                Err(ResolveError::FallbackPending) => failed = Some(ResolveError::FallbackPending),
                Err(e) => {
                    failed.get_or_insert_with(|| {
                        ResolveError::Upstream(format!("the proxy {host} did not resolve: {e}"))
                    });
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether a query sent at `sent` that got no answer is worth another try: the address of a
    /// proxy that covers one of `servers` was not known then, and is now. Looks up those not
    /// known yet; the error is theirs. The connection failed on it, but its own error does not
    /// say so when it ran out of time first.
    pub(crate) async fn found_since(&self, servers: &[SocketAddr], sent: Instant) -> Result<bool, ResolveError> {
        let mut missing = Vec::new();
        for server in servers {
            let Ok(Some(proxy)) = self.covering(*server) else {
                continue;
            };
            match self.found.lock().get(proxy.host()).map(|found| found.since) {
                Some(since) if since >= sent => return Ok(true),
                Some(_) => {}
                None => missing.push(*server),
            }
        }
        if missing.is_empty() {
            return Ok(false);
        }
        self.proxies_resolve(&missing).await.map(|()| true)
    }

    /// Where the proxy `host` is; where it was, when the lookup gets no answer, or none within
    /// `limit`.
    async fn look_up(&self, host: &str, limit: Option<Duration>) -> Result<Vec<SocketAddr>, ResolveError> {
        let flushes = self.flushes.load(Ordering::SeqCst);
        let asked = lookup(&*self.own, host, Purpose::Proxy);
        let result = match limit {
            Some(limit) => tokio::time::timeout(limit, asked)
                .await
                .unwrap_or(Err(ResolveError::Timeout)),
            None => asked.await,
        };
        match result {
            Ok(answer) => {
                let mut found = self.found.lock();
                if self.flushes.load(Ordering::SeqCst) == flushes {
                    let now = Instant::now();
                    let since = found.get(host).map_or(now, |found| found.since);
                    let latest = Found {
                        addrs: answer.addrs.clone(),
                        since,
                        at: now,
                        unanswered: false,
                    };
                    found.insert(host.to_string(), latest);
                }
                Ok(answer.addrs)
            }
            Err(e) => self.last(host, &e, flushes).ok_or(e),
        }
    }

    /// Forgets the proxies' addresses, and what [`Route::own`] keeps.
    pub(crate) fn flush(&self) {
        // First: a lookup counted as one after this flush must not get an answer from before it.
        self.own.flush();
        let mut found = self.found.lock();
        self.flushes.fetch_add(1, Ordering::SeqCst);
        found.clear();
    }

    /// The last addresses of `host`, when they are used on after its lookup failed with `error`.
    /// Not when the answer was that there are none: then they are forgotten. With a flush since
    /// the lookup began (`flushes` was the count), its failure says nothing about addresses
    /// found after that.
    fn last(&self, host: &str, error: &ResolveError, flushes: usize) -> Option<Vec<SocketAddr>> {
        let mut found = self.found.lock();
        let last = found.get_mut(host)?;
        if self.flushes.load(Ordering::SeqCst) != flushes {
            return Some(last.addrs.clone());
        }
        let unanswered = matches!(
            error,
            ResolveError::Timeout | ResolveError::Upstream(_) | ResolveError::FallbackPending
        );
        if !unanswered {
            found.remove(host);
            return None;
        }
        last.at = Instant::now();
        last.unanswered = true;
        Some(last.addrs.clone())
    }

    /// A connection to `server` through `proxy`; the caller gives up after `limit`.
    async fn tunnel(&self, proxy: &dyn Proxy, server: SocketAddr, limit: Duration) -> Result<Tunnel, Error> {
        let host = proxy.host();
        let found = self.found.lock().get(host).map(|found| {
            let good_for = if found.unanswered {
                self.lookup_again
            } else {
                JUST_LOOKED_UP
            };
            (found.addrs.clone(), found.at.elapsed() < good_for)
        });
        // With a server that is asked directly in the list, no lookup went before the query.
        let addrs = match found {
            Some((addrs, true)) => Ok(addrs),
            // The rest of the time is for the connection, to the last addresses if need be.
            Some((_, false)) => self.look_up(host, Some(limit / 2)).await,
            None => self.look_up(host, None).await,
        }
        .map_err(|e| Error::other(format!("the proxy {host} did not resolve: {e}")))?;
        proxy.tunnel(addrs, server).await.map_err(|e| match e {
            TunnelError::Connection(e) => Error::new(e.kind(), format!("the proxy {host}: {e}")),
            TunnelError::Refused(why) => Error::other(why),
        })
    }
}

fn on_this_link(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_link_local() || ip.is_unspecified(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unspecified(),
    }
}

/// Whether `ip` is an address of one of this machine's interfaces: the system then sends from
/// the address it sends to. Connecting a UDP socket sends nothing.
fn on_this_machine(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    UdpSocket::bind((any, 0))
        .and_then(|socket| {
            socket.connect((ip, 53))?;
            socket.local_addr()
        })
        .is_ok_and(|from| from.ip() == ip)
}

/// tokio's runtime, with TCP connections that go through the proxy that covers the server.
#[derive(Clone, Default)]
pub(crate) struct Runtime {
    tokio: TokioRuntimeProvider,
    route: Option<Arc<Route>>,
}

impl Runtime {
    pub(crate) fn new(route: Option<Arc<Route>>) -> Runtime {
        Runtime {
            tokio: TokioRuntimeProvider::default(),
            route,
        }
    }
}

type Connecting<T> = Pin<Box<dyn std::future::Future<Output = Result<T, Error>> + Send>>;

impl RuntimeProvider for Runtime {
    type Handle = TokioHandle;
    type Timer = TokioTime;
    type Udp = tokio::net::UdpSocket;
    type Tcp = AsyncIoTokioAsStd<Tunnel>;

    fn create_handle(&self) -> TokioHandle {
        self.tokio.create_handle()
    }

    fn connect_tcp(
        &self,
        server: SocketAddr,
        bind: Option<SocketAddr>,
        wait_for: Option<Duration>,
    ) -> Connecting<Self::Tcp> {
        let this = self.clone();
        Box::pin(async move {
            let through = match &this.route {
                Some(route) => route
                    .covering(server)
                    .map_err(Error::other)?
                    .map(|proxy| (route, proxy)),
                None => None,
            };
            let Some((route, proxy)) = through else {
                let stream = this.tokio.connect_tcp(server, bind, wait_for).await?;
                return Ok(AsyncIoTokioAsStd(Box::new(stream.0) as Tunnel));
            };
            let limit = wait_for.unwrap_or(CONNECT_TIMEOUT);
            tokio::time::timeout(limit, route.tunnel(&*proxy, server, limit))
                .await
                .map_err(|_| Error::from(ErrorKind::TimedOut))?
                .map(AsyncIoTokioAsStd)
        })
    }

    fn bind_udp(&self, local: SocketAddr, server: SocketAddr) -> Connecting<Self::Udp> {
        // The server was on this machine when the client was made, and is not since the network
        // changed. The next query makes a client that goes through the proxy.
        if let Some(route) = &self.route {
            if !matches!(route.covering(server), Ok(None)) {
                let gone = Error::other("the DNS server is no longer on this machine");
                return Box::pin(async move { Err(gone) });
            }
        }
        self.tokio.bind_udp(local, server)
    }
}

/// Asks `direct` for the proxies' names and `through` for every other.
pub(crate) struct ByPurpose {
    pub(crate) through: Arc<dyn Resolver>,
    pub(crate) direct: Arc<dyn Resolver>,
    /// The route of `through`. [`Route::own`] is over the same upstream as `direct`.
    pub(crate) route: Arc<Route>,
}

impl Resolver for ByPurpose {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        match purpose {
            Purpose::Proxy => self.direct.resolve(name, purpose),
            _ => self.through.resolve(name, purpose),
        }
    }

    fn blocks(&self, name: &Name) -> bool {
        self.through.blocks(name)
    }

    fn flush(&self) {
        // Passed on to the upstream of `direct`.
        self.route.flush();
        self.through.flush();
    }
}

#[cfg(test)]
mod tests;

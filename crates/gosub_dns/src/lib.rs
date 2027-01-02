//! Where a host name points.
//!
//! A [`Resolver`] answers a [`Name`] with the addresses it stands for. What a document may
//! connect to is not decided here: this crate knows no policy and nothing about documents,
//! and the engine judges every answer, whichever resolver gave it.
//!
//! [`lookup`] is the one entry point. It parses the host with [`Host::parse`], answers an
//! IP literal and `localhost` itself, and asks the resolver for anything else. A resolver
//! never sees a literal, `localhost` or a name that was not normalized: only `Host::parse`
//! makes a `Name`.
//!
//! Design: `design/dns-resolver-2026-12-14.md` in the gosub-docs repository.

mod build;
mod cache;
mod config;
mod hickory;
mod host;
mod hosts;
mod overrides;
mod proxy;
mod secure;
mod swappable;
mod system;
#[cfg(any(test, feature = "testing"))]
pub mod test_server;
#[cfg(test)]
mod testing;

pub use build::{build, build_asking, Chains};
#[cfg(any(test, feature = "testing"))]
pub use build::{build_asking_with, build_over};
pub use config::{DnsConfig, Mode, SettingError, SystemFiles};
pub use host::{parse_ip_literal, Host, Name};
pub use overrides::OverrideTable;
pub use proxy::{DnsServer, Proxies, Proxy, Stream, Tunnel, TunnelError};
pub use secure::{AskFallback, FallbackAnswer, FallbackQuestion, FallbackReason, FallbackReply};
pub use swappable::Swappable;
pub use system::System;

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::time::Instant;

/// What [`Resolver::resolve`] returns.
pub type Resolving = Pin<Box<dyn Future<Output = Result<Answer, ResolveError>> + Send>>;

/// Looks names up. A layer that wraps another passes every call on.
pub trait Resolver: Send + Sync {
    /// The addresses `name` stands for. `name` is never an IP literal, never `localhost`
    /// and always normalized.
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving;

    /// Whether the user blocked `name` ([`ResolveError::Blocked`]), without a lookup: for a
    /// request that leaves the lookup to a proxy.
    fn blocks(&self, name: &Name) -> bool;

    /// Drop cached answers: the settings changed, or the user asked.
    fn flush(&self);
}

/// [`Resolver::blocks`] for a host as [`lookup`] takes it. An address and `localhost` never are.
/// A name with more than one dot at the end is no valid name here, but a proxy may take it for
/// the one without them.
pub fn blocks(resolver: &dyn Resolver, host: &str) -> bool {
    match Host::parse(host.trim_end_matches('.')) {
        Ok(Host::Name(name)) => !name.is_localhost() && resolver.blocks(&name),
        _ => false,
    }
}

/// Why a name is looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// A host a page or the user asked for.
    Page,
    /// The proxy's own host. An upstream that goes through the proxy connects directly for
    /// this one: resolving the proxy cannot need the proxy.
    Proxy,
}

/// The addresses a host stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// In the order the source gave them, which is the order to connect in. The port is 0;
    /// a socket address, not an IP address, so a link-local IPv6 answer keeps its scope id
    /// (`fe80::1%eth0`), without which it cannot be connected to.
    pub addrs: Vec<SocketAddr>,
    /// When the answer expires. `None` when the source gives no TTL (getaddrinfo, an
    /// override, a literal); through the cache, when the cache asks again. Now, when one
    /// address family failed or the system's resolver answered in place of the DoH or DoT
    /// server: the answer is used, but not kept.
    pub valid_until: Option<Instant>,
    /// Where the answer came from first.
    pub source: Source,
    /// Answered from a cache, not asked again.
    pub cached: bool,
}

/// Where an answer came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The host was an IP literal.
    Literal,
    /// `localhost` or a name under it (RFC 6761).
    Localhost,
    Override,
    Hosts,
    System,
    Nameserver,
    Doh,
    Dot,
}

/// Why a host has no answer.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// Not a host this crate looks up: empty, not ASCII, holding a `%`, still ending in a dot
    /// after one came off, or an address spelled in a way only a lenient parser reads.
    InvalidName,
    /// The name does not exist.
    NotFound,
    /// The name exists but has no addresses.
    NoAddresses,
    /// The user blocked the name.
    Blocked,
    /// The upstream did not answer in time.
    Timeout,
    /// The DNS settings cannot be built; the reason names the setting.
    Misconfigured(String),
    /// The upstream failed some other way.
    Upstream(String),
    /// The DoH or DoT server cannot be used, and the user has been asked whether the system's
    /// resolver may answer instead (`dns.remote.fallback` is `ask`). Nothing was looked up. The
    /// lookup waits for the [`FallbackQuestion`] with this server and reason.
    FallbackPending { server: String, reason: FallbackReason },
}

/// The text of [`ResolveError::FallbackPending`], whatever the question.
pub const FALLBACK_PENDING: &str = "\
    the DNS server cannot be used, and the lookup waits for your answer on whether the \
    system's resolver may answer instead, unencrypted";

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::InvalidName => f.write_str("not a valid host name"),
            ResolveError::NotFound => f.write_str("no such host"),
            ResolveError::NoAddresses => f.write_str("the host has no addresses"),
            ResolveError::Blocked => f.write_str("the host is blocked"),
            ResolveError::Timeout => f.write_str("the lookup timed out"),
            ResolveError::Misconfigured(reason) => write!(f, "the DNS settings are invalid: {reason}"),
            ResolveError::Upstream(reason) => write!(f, "the lookup failed: {reason}"),
            ResolveError::FallbackPending { .. } => f.write_str(FALLBACK_PENDING),
        }
    }
}

impl std::error::Error for ResolveError {}

/// The addresses `host` stands for: an IP literal and `localhost` answered here, anything
/// else by `resolver`.
pub async fn lookup(resolver: &dyn Resolver, host: &str, purpose: Purpose) -> Result<Answer, ResolveError> {
    let name = match Host::parse(host)? {
        Host::Ip(ip) => return Ok(fixed(vec![ip], Source::Literal)),
        Host::Name(name) => name,
    };
    if name.is_localhost() {
        // Loopback, whatever a lookup would say (RFC 6761 6.3), and nothing leaves the machine.
        return Ok(fixed(
            vec![IpAddr::V6(Ipv6Addr::LOCALHOST), IpAddr::V4(Ipv4Addr::LOCALHOST)],
            Source::Localhost,
        ));
    }
    let answer = resolver.resolve(&name, purpose).await?;
    // Checked here, the one entry point, so no layer can hand on an answer with nothing in it.
    if answer.addrs.is_empty() {
        return Err(ResolveError::NoAddresses);
    }
    Ok(answer)
}

fn fixed(addrs: Vec<IpAddr>, source: Source) -> Answer {
    Answer {
        addrs: addrs.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect(),
        valid_until: None,
        source,
        cached: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Fake;

    #[tokio::test]
    async fn the_resolver_gets_the_normalized_name() {
        let fake = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        lookup(&*fake, "A.Test.", Purpose::Page).await.unwrap();
        lookup(&*fake, "proxy.test", Purpose::Proxy).await.unwrap();
        assert_eq!(
            fake.asked_for(),
            [
                ("a.test".to_string(), Purpose::Page),
                ("proxy.test".to_string(), Purpose::Proxy)
            ]
        );
    }

    #[tokio::test]
    async fn a_literal_is_answered_without_the_resolver() {
        let fake = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        for host in [
            "127.1",
            "2130706433",
            "0x7f000001",
            "017700000001",
            "127.0.0.1.",
            "[::ffff:127.0.0.1]",
        ] {
            let answer = lookup(&*fake, host, Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::Literal, "{host}");
            let ips: Vec<IpAddr> = answer.addrs.iter().map(|addr| addr.ip()).collect();
            let ip = match ips[..] {
                [IpAddr::V6(v6)] => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
                [ip] => ip,
                _ => panic!("{host}: {answer:?}"),
            };
            assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST), "{host}");
        }
        let answer = lookup(&*fake, "::1", Purpose::Page).await.unwrap();
        assert_eq!(answer.addrs, [SocketAddr::from((Ipv6Addr::LOCALHOST, 0))]);
        assert!(fake.asked().is_empty(), "{:?}", fake.asked());
    }

    #[tokio::test]
    async fn localhost_is_loopback_without_the_resolver() {
        let fake = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        for host in ["localhost", "LOCALHOST.", "app.localhost", "a.b.LocalHost"] {
            let answer = lookup(&*fake, host, Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::Localhost, "{host}");
            assert_eq!(
                answer.addrs,
                [
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
                ],
                "{host}"
            );
        }
        // Not under localhost: a name that only ends in the same letters.
        lookup(&*fake, "notlocalhost", Purpose::Page).await.unwrap();
        lookup(&*fake, "localhost.test", Purpose::Page).await.unwrap();
        assert_eq!(
            fake.asked_for(),
            [
                ("notlocalhost".to_string(), Purpose::Page),
                ("localhost.test".to_string(), Purpose::Page)
            ]
        );
    }

    /// Answers every name with no addresses at all.
    struct Empty;

    impl Resolver for Empty {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            Box::pin(async { Ok(fixed(Vec::new(), Source::Override)) })
        }

        fn blocks(&self, _name: &Name) -> bool {
            false
        }

        fn flush(&self) {}
    }

    #[tokio::test]
    async fn an_answer_with_no_addresses_is_an_error() {
        assert_eq!(
            lookup(&Empty, "a.test", Purpose::Page).await,
            Err(ResolveError::NoAddresses)
        );
    }

    #[tokio::test]
    async fn an_invalid_host_goes_to_no_resolver() {
        let fake = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        for host in [
            "",
            ".",
            "localhost..",
            "a.test..",
            "b\u{fc}cher.test",
            "a%2eb.test",
            "a%b",
        ] {
            assert_eq!(
                lookup(&*fake, host, Purpose::Page).await,
                Err(ResolveError::InvalidName),
                "{host:?}"
            );
        }
        assert!(fake.asked().is_empty(), "{:?}", fake.asked());
    }
}

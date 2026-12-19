//! The operating system's resolver.

use crate::{Answer, Name, Purpose, ResolveError, Resolver, Resolving, Source};
use std::net::SocketAddr;

/// `getaddrinfo`, through `tokio::net::lookup_host`. It goes through the system's name
/// services, so mDNS `.local` names and a VPN's split DNS work. It keeps no cache of its own
/// and gives no TTL.
#[derive(Debug, Default, Clone, Copy)]
pub struct System;

impl Resolver for System {
    fn resolve(&self, name: &Name, _purpose: Purpose) -> Resolving {
        let name = query(name);
        Box::pin(async move {
            // getaddrinfo does not say whether a name does not exist or the lookup failed
            // (std gives both as one io::Error), so every failure is `Upstream`.
            #[allow(clippy::disallowed_methods)] // the one lookup the ban leaves: System is getaddrinfo
            let found = tokio::net::lookup_host((name.as_str(), 0)).await;
            // Kept whole: a link-local IPv6 answer carries its scope id (nss-mdns, nss-resolve).
            let addrs: Vec<SocketAddr> = found.map_err(|e| ResolveError::Upstream(e.to_string()))?.collect();
            if addrs.is_empty() {
                return Err(ResolveError::NoAddresses);
            }
            Ok(Answer {
                addrs,
                valid_until: None,
                source: Source::System,
                cached: false,
            })
        })
    }

    fn flush(&self) {}
}

/// What getaddrinfo is asked for `name`: a rooted name keeps its dot, so the search list in
/// resolv.conf is not tried for it.
fn query(name: &Name) -> String {
    if name.is_rooted() {
        format!("{name}.")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Host;

    fn name(host: &str) -> Name {
        match Host::parse(host) {
            Ok(Host::Name(name)) => name,
            other => panic!("{host}: {other:?}"),
        }
    }

    /// `localhost` itself never reaches a resolver, but the system's answer for it is the one
    /// name every machine has.
    #[tokio::test]
    async fn the_system_answers_a_name_it_knows() {
        let answer = System.resolve(&name("localhost"), Purpose::Page).await.unwrap();
        assert!(!answer.addrs.is_empty());
        assert!(answer.addrs.iter().all(|addr| addr.ip().is_loopback()), "{answer:?}");
        assert_eq!(answer.source, Source::System);
        assert_eq!(answer.valid_until, None);
        assert!(!answer.cached);
    }

    #[test]
    fn a_rooted_name_is_asked_with_its_dot() {
        assert_eq!(query(&name("Intranet.")), "intranet.");
        assert_eq!(query(&name("intranet")), "intranet");
    }

    /// `.invalid` never resolves (RFC 6761 6.4).
    #[tokio::test]
    async fn a_name_that_does_not_resolve_is_an_error() {
        let err = System
            .resolve(&name("gosub-dns-test.invalid"), Purpose::Page)
            .await
            .unwrap_err();
        assert!(matches!(err, ResolveError::Upstream(_)), "{err:?}");
    }
}

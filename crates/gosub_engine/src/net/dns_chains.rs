//! The engine's two resolvers: with the DNS cache and without it, over one upstream. A zone
//! looks names up through the one its [`DnsCache`] names.

use crate::zone::DnsCache;
use gosub_dns::{FallbackReason, Name, Purpose, ResolveError, Resolver, Resolving, Swappable};
use std::sync::Arc;

/// Told the name of each lookup that failed with [`ResolveError::FallbackPending`], and the
/// server and reason of the question it waits for.
pub(crate) type NotePending = Arc<dyn Fn(&str, &str, FallbackReason) + Send + Sync>;

/// Both chains of [`gosub_dns::build`], each replaced in place when the DNS configuration
/// changes, so the fetchers built on them follow.
pub(crate) struct DnsChains {
    cached: Arc<Swappable>,
    uncached: Arc<Swappable>,
    note: NotePending,
}

impl DnsChains {
    /// `note` hears every name a lookup through either chain failed on with
    /// `FallbackPending`: the engine reloads a tab whose navigation failed that way once the
    /// user allows the fallback, and only the resolver sees why a lookup failed.
    pub(crate) fn new(chains: gosub_dns::Chains, note: NotePending) -> DnsChains {
        DnsChains {
            cached: Arc::new(Swappable::new(chains.cached)),
            uncached: Arc::new(Swappable::new(chains.uncached)),
            note,
        }
    }

    /// From the next lookup on, `chains` answer.
    pub(crate) fn replace(&self, chains: gosub_dns::Chains) {
        self.cached.replace(chains.cached);
        self.uncached.replace(chains.uncached);
    }

    /// The resolver for a zone with `dns_cache`.
    pub(crate) fn get(&self, dns_cache: DnsCache) -> Arc<dyn Resolver> {
        let chain = match dns_cache {
            DnsCache::Shared => self.cached.clone(),
            DnsCache::Off => self.uncached.clone(),
        };
        Arc::new(Noting {
            chain,
            note: Arc::clone(&self.note),
        })
    }

    /// Drop the cached answers. The cached chain passes the flush on to the upstream the
    /// other one shares, so that one is not flushed again.
    pub(crate) fn flush(&self) {
        self.cached.flush();
    }
}

/// A chain that tells `note` the names it failed on with `FallbackPending`.
struct Noting {
    chain: Arc<Swappable>,
    note: NotePending,
}

impl Resolver for Noting {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let lookup = self.chain.resolve(name, purpose);
        let (note, name) = (Arc::clone(&self.note), name.clone());
        Box::pin(async move {
            let result = lookup.await;
            if let Err(ResolveError::FallbackPending { server, reason }) = &result {
                note(name.as_str(), server, *reason);
            }
            result
        })
    }

    fn blocks(&self, name: &Name) -> bool {
        self.chain.blocks(name)
    }

    fn flush(&self) {
        self.chain.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    /// A lookup that fails with `FallbackPending` is noted with the question it waits for,
    /// through either chain; any other result is not.
    #[tokio::test]
    async fn a_pending_lookup_is_noted() {
        let noted: Arc<Mutex<Vec<(String, String, FallbackReason)>>> = Arc::default();
        let note: NotePending = {
            let noted = Arc::clone(&noted);
            Arc::new(move |name, server, reason| noted.lock().push((name.to_string(), server.to_string(), reason)))
        };
        let waits = ResolveError::FallbackPending {
            server: "dns.test".to_string(),
            reason: FallbackReason::CertificateRejected,
        };
        let pending = crate::net::fake_dns::FakeDns::failing(waits.clone());
        let chains = DnsChains::new(
            gosub_dns::Chains {
                cached: pending.clone(),
                uncached: pending,
            },
            note,
        );
        for dns_cache in [DnsCache::Shared, DnsCache::Off] {
            let failed = gosub_dns::lookup(&*chains.get(dns_cache), "A.Test", Purpose::Page).await;
            assert_eq!(failed, Err(waits.clone()));
        }
        let other = crate::net::fake_dns::FakeDns::failing(ResolveError::NotFound);
        chains.replace(gosub_dns::Chains {
            cached: other.clone(),
            uncached: other,
        });
        let _ = gosub_dns::lookup(&*chains.get(DnsCache::Shared), "b.test", Purpose::Page).await;
        let want = (
            "a.test".to_string(),
            "dns.test".to_string(),
            FallbackReason::CertificateRejected,
        );
        assert_eq!(*noted.lock(), [want.clone(), want]);
    }
}

//! The engine's two resolvers: with the DNS cache and without it, over one upstream. A zone
//! looks names up through the one its [`DnsCache`] names.

use crate::zone::DnsCache;
use gosub_dns::{Resolver, Swappable};
use std::sync::Arc;

/// Both chains of [`gosub_dns::build`], each replaced in place when the DNS configuration
/// changes, so the fetchers built on them follow.
pub(crate) struct DnsChains {
    cached: Arc<Swappable>,
    uncached: Arc<Swappable>,
}

impl DnsChains {
    pub(crate) fn new(chains: gosub_dns::Chains) -> DnsChains {
        DnsChains {
            cached: Arc::new(Swappable::new(chains.cached)),
            uncached: Arc::new(Swappable::new(chains.uncached)),
        }
    }

    /// From the next lookup on, `chains` answer.
    pub(crate) fn replace(&self, chains: gosub_dns::Chains) {
        self.cached.replace(chains.cached);
        self.uncached.replace(chains.uncached);
    }

    /// The resolver for a zone with `dns_cache`.
    pub(crate) fn get(&self, dns_cache: DnsCache) -> Arc<dyn Resolver> {
        match dns_cache {
            DnsCache::Shared => self.cached.clone(),
            DnsCache::Off => self.uncached.clone(),
        }
    }

    /// Drop the cached answers. The cached chain passes the flush on to the upstream the
    /// other one shares, so that one is not flushed again.
    pub(crate) fn flush(&self) {
        self.cached.flush();
    }
}

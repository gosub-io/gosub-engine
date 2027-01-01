//! A resolver that can be replaced while it is in use: the settings changed.

use crate::{Name, Purpose, Resolver, Resolving};
use parking_lot::RwLock;
use std::sync::Arc;

/// Asks whichever resolver it holds now. Everything that looks names up holds one of these,
/// so a new configuration reaches every fetcher and protocol at once, without rebuilding
/// them. A lookup already running finishes on the resolver it started on.
pub struct Swappable {
    current: RwLock<Arc<dyn Resolver>>,
}

impl Swappable {
    pub fn new(resolver: Arc<dyn Resolver>) -> Swappable {
        Swappable {
            current: RwLock::new(resolver),
        }
    }

    /// From the next lookup on, `resolver` answers. The old one is dropped once the lookups
    /// running on it end, and its cache with it.
    pub fn replace(&self, resolver: Arc<dyn Resolver>) {
        let old = std::mem::replace(&mut *self.current.write(), resolver);
        // Not under the lock: the old resolver may take a question back as it goes.
        drop(old);
    }
}

impl Resolver for Swappable {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let current = Arc::clone(&self.current.read());
        let lookup = current.resolve(name, purpose);
        Box::pin(async move {
            // Held until the lookup ends: a swap does not drop the resolver under it.
            let _current = current;
            lookup.await
        })
    }

    fn blocks(&self, name: &Name) -> bool {
        self.current.read().blocks(name)
    }

    fn flush(&self) {
        self.current.read().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup;
    use crate::testing::{ips, Fake};
    use std::net::IpAddr;

    /// Answers every name with 192.0.2.`last`.
    fn one(last: u8) -> Arc<Fake> {
        Fake::new(IpAddr::from([192, 0, 2, last]))
    }

    #[tokio::test]
    async fn the_next_lookup_asks_the_new_resolver() {
        let dns = Swappable::new(one(1));
        assert_eq!(
            ips(&lookup(&dns, "a.test", Purpose::Page).await.unwrap()),
            [IpAddr::from([192, 0, 2, 1])]
        );
        dns.replace(one(2));
        assert_eq!(
            ips(&lookup(&dns, "a.test", Purpose::Page).await.unwrap()),
            [IpAddr::from([192, 0, 2, 2])]
        );
    }

    /// A lookup that started before the swap ends on the old resolver.
    #[tokio::test]
    async fn a_lookup_running_during_a_swap_finishes_on_the_old_resolver() {
        let wait = Arc::new(tokio::sync::Notify::new());
        let old = Fake::waiting(IpAddr::from([192, 0, 2, 1]), Arc::clone(&wait));
        let held = Arc::downgrade(&old);
        let dns = Arc::new(Swappable::new(old));
        let running = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { lookup(&*dns, "a.test", Purpose::Page).await }
        });
        tokio::task::yield_now().await;
        dns.replace(one(2));
        assert_eq!(
            held.strong_count(),
            1,
            "the swap dropped the resolver of a running lookup"
        );
        wait.notify_one();
        assert_eq!(ips(&running.await.unwrap().unwrap()), [IpAddr::from([192, 0, 2, 1])]);
        assert_eq!(held.strong_count(), 0, "the old resolver outlived its last lookup");
        assert_eq!(
            ips(&lookup(&*dns, "a.test", Purpose::Page).await.unwrap()),
            [IpAddr::from([192, 0, 2, 2])]
        );
    }

    /// A resolver that takes a question back as it goes may end up at the same `Swappable`.
    #[test]
    fn the_old_resolver_is_dropped_outside_the_lock() {
        struct Going(std::sync::Weak<Swappable>, Arc<parking_lot::Mutex<Option<bool>>>);
        impl Resolver for Going {
            fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
                Box::pin(async { Err(crate::ResolveError::NotFound) })
            }
            fn blocks(&self, _name: &Name) -> bool {
                false
            }
            fn flush(&self) {}
        }
        impl Drop for Going {
            fn drop(&mut self) {
                let dns = self.0.upgrade();
                *self.1.lock() = dns.map(|dns| dns.current.try_read().is_some());
            }
        }
        let free = Arc::default();
        let dns = Arc::new_cyclic(|dns| Swappable::new(Arc::new(Going(dns.clone(), Arc::clone(&free)))));
        dns.replace(one(2));
        assert_eq!(*free.lock(), Some(true));
    }

    #[test]
    fn flush_reaches_the_current_resolver_only() {
        let (old, new) = (one(1), one(2));
        let dns = Swappable::new(old.clone());
        dns.replace(new.clone());
        dns.flush();
        assert_eq!(old.flushed(), 0);
        assert_eq!(new.flushed(), 1);
    }
}

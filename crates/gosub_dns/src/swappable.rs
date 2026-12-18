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
        *self.current.write() = resolver;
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

    fn flush(&self) {
        self.current.read().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lookup, Answer, ResolveError, Source};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers every name with one address after `wait`, and counts flushes.
    struct One {
        ip: IpAddr,
        wait: Option<Arc<tokio::sync::Notify>>,
        flushed: AtomicUsize,
    }

    impl One {
        fn new(last: u8) -> Arc<One> {
            Arc::new(One {
                ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, last)),
                wait: None,
                flushed: AtomicUsize::new(0),
            })
        }
    }

    impl Resolver for One {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            let (ip, wait) = (self.ip, self.wait.clone());
            Box::pin(async move {
                if let Some(wait) = wait {
                    wait.notified().await;
                }
                Ok::<_, ResolveError>(Answer {
                    addrs: vec![SocketAddr::new(ip, 0)],
                    valid_until: None,
                    source: Source::System,
                    cached: false,
                })
            })
        }

        fn flush(&self) {
            self.flushed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ip(answer: Answer) -> IpAddr {
        answer.addrs[0].ip()
    }

    #[tokio::test]
    async fn the_next_lookup_asks_the_new_resolver() {
        let dns = Swappable::new(One::new(1));
        assert_eq!(
            ip(lookup(&dns, "a.test", Purpose::Page).await.unwrap()),
            IpAddr::from([192, 0, 2, 1])
        );
        dns.replace(One::new(2));
        assert_eq!(
            ip(lookup(&dns, "a.test", Purpose::Page).await.unwrap()),
            IpAddr::from([192, 0, 2, 2])
        );
    }

    /// A lookup that started before the swap ends on the old resolver.
    #[tokio::test]
    async fn a_lookup_running_during_a_swap_finishes_on_the_old_resolver() {
        let wait = Arc::new(tokio::sync::Notify::new());
        let old = Arc::new(One {
            wait: Some(Arc::clone(&wait)),
            ..Arc::into_inner(One::new(1)).unwrap()
        });
        let held = Arc::downgrade(&old);
        let dns = Arc::new(Swappable::new(old));
        let running = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { lookup(&*dns, "a.test", Purpose::Page).await }
        });
        tokio::task::yield_now().await;
        dns.replace(One::new(2));
        assert_eq!(
            held.strong_count(),
            1,
            "the swap dropped the resolver of a running lookup"
        );
        wait.notify_one();
        assert_eq!(ip(running.await.unwrap().unwrap()), IpAddr::from([192, 0, 2, 1]));
        assert_eq!(held.strong_count(), 0, "the old resolver outlived its last lookup");
        assert_eq!(
            ip(lookup(&*dns, "a.test", Purpose::Page).await.unwrap()),
            IpAddr::from([192, 0, 2, 2])
        );
    }

    #[test]
    fn flush_reaches_the_current_resolver_only() {
        let (old, new) = (One::new(1), One::new(2));
        let dns = Swappable::new(old.clone());
        dns.replace(new.clone());
        dns.flush();
        assert_eq!(old.flushed.load(Ordering::SeqCst), 0);
        assert_eq!(new.flushed.load(Ordering::SeqCst), 1);
    }
}

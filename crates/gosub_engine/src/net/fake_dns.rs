//! A [`gosub_dns::Resolver`] for tests: it answers every name the same way and records what it
//! was asked, and why, and how often it was flushed.

use gosub_dns::{Answer, Name, Purpose, ResolveError, Resolver, Resolving, Source};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub(crate) struct FakeDns {
    answer: Result<Vec<SocketAddr>, ResolveError>,
    source: Source,
    asked: Mutex<Vec<(String, Purpose)>>,
    flushed: AtomicUsize,
}

impl FakeDns {
    /// Answers every name with `addrs`, as `source` would.
    pub(crate) fn answering(addrs: Vec<SocketAddr>, source: Source) -> Arc<FakeDns> {
        Arc::new(FakeDns {
            answer: Ok(addrs),
            source,
            asked: Mutex::default(),
            flushed: AtomicUsize::new(0),
        })
    }

    /// Answers every name with `ips` (port 0), as `source` would.
    pub(crate) fn ips(ips: &[&str], source: Source) -> Arc<FakeDns> {
        let addrs = ips.iter().map(|ip| SocketAddr::new(ip.parse().unwrap(), 0)).collect();
        Self::answering(addrs, source)
    }

    /// Answers every name with 127.0.0.1, as `source` would.
    pub(crate) fn loopback(source: Source) -> Arc<FakeDns> {
        Self::ips(&["127.0.0.1"], source)
    }

    /// Fails every lookup with `error`.
    pub(crate) fn failing(error: ResolveError) -> Arc<FakeDns> {
        Arc::new(FakeDns {
            answer: Err(error),
            source: Source::System,
            asked: Mutex::default(),
            flushed: AtomicUsize::new(0),
        })
    }

    /// The names it was asked, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().iter().map(|(name, _)| name.clone()).collect()
    }

    /// How often it was flushed.
    pub(crate) fn flushed(&self) -> usize {
        self.flushed.load(Ordering::SeqCst)
    }

    /// The names it was asked, each with why.
    pub(crate) fn asked_for(&self) -> Vec<(String, Purpose)> {
        self.asked.lock().clone()
    }
}

impl Resolver for FakeDns {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        self.asked.lock().push((name.to_string(), purpose));
        let answer = self.answer.clone().map(|addrs| Answer {
            addrs,
            valid_until: None,
            source: self.source,
            cached: false,
        });
        Box::pin(async move { answer })
    }

    fn blocks(&self, _name: &gosub_dns::Name) -> bool {
        false
    }

    fn flush(&self) {
        self.flushed.fetch_add(1, Ordering::SeqCst);
    }
}

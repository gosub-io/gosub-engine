//! What this crate's tests share.

use crate::{Answer, Host, Name, Purpose, ResolveError, Resolver, Resolving, Source};
use parking_lot::Mutex;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// `host` as a resolver is asked it.
pub(crate) fn name(host: &str) -> Name {
    match Host::parse(host) {
        Ok(Host::Name(name)) => name,
        other => panic!("{host}: {other:?}"),
    }
}

pub(crate) fn ips(answer: &Answer) -> Vec<IpAddr> {
    answer.addrs.iter().map(SocketAddr::ip).collect()
}

/// A port nothing listens on: it refuses connections, and no other test can take it while the
/// socket is held.
pub(crate) fn closed_port() -> (tokio::net::TcpSocket, u16) {
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let port = closed.local_addr().unwrap().port();
    (closed, port)
}

/// A resolver that answers every name with the same addresses, or fails; records what it was
/// asked and counts flushes.
pub(crate) struct Fake {
    pub(crate) ips: Mutex<Vec<IpAddr>>,
    /// Fail every lookup with `NotFound`.
    pub(crate) fail: AtomicBool,
    /// Each lookup answers once this is notified.
    wait: Option<Arc<tokio::sync::Notify>>,
    asked: Mutex<Vec<(String, Purpose)>>,
    flushed: AtomicUsize,
}

impl Fake {
    pub(crate) fn new(ip: IpAddr) -> Arc<Fake> {
        Fake::all(&[ip])
    }

    pub(crate) fn all(ips: &[IpAddr]) -> Arc<Fake> {
        Arc::new(Fake {
            ips: Mutex::new(ips.to_vec()),
            fail: AtomicBool::new(false),
            wait: None,
            asked: Mutex::default(),
            flushed: AtomicUsize::new(0),
        })
    }

    pub(crate) fn waiting(ip: IpAddr, wait: Arc<tokio::sync::Notify>) -> Arc<Fake> {
        let mut fake = Arc::into_inner(Fake::new(ip)).unwrap();
        fake.wait = Some(wait);
        Arc::new(fake)
    }

    /// The names asked, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().iter().map(|(name, _)| name.clone()).collect()
    }

    /// The names asked, with what for.
    pub(crate) fn asked_for(&self) -> Vec<(String, Purpose)> {
        self.asked.lock().clone()
    }

    pub(crate) fn flushed(&self) -> usize {
        self.flushed.load(Ordering::SeqCst)
    }
}

impl Resolver for Fake {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        self.asked.lock().push((name.as_str().to_string(), purpose));
        let answer = if self.fail.load(Ordering::SeqCst) {
            Err(ResolveError::NotFound)
        } else {
            Ok(crate::fixed(self.ips.lock().clone(), Source::System))
        };
        let wait = self.wait.clone();
        Box::pin(async move {
            if let Some(wait) = wait {
                wait.notified().await;
            }
            answer
        })
    }

    fn flush(&self) {
        self.flushed.fetch_add(1, Ordering::SeqCst);
    }
}

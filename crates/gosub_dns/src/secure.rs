//! One server asked over HTTPS or TLS, with hickory: `doh` and `dot` modes.
//!
//! While the server cannot be reached (an outage) lookups do not wait for it: they fail, go
//! to the system's resolver if `dns.remote.fallback` is `silent` and no proxy is in use, or
//! with `ask` fail while the user is asked whether the system's resolver may answer. A
//! query that gets no answer is an outage only if the server answered nothing else since it
//! was sent: one slow name is a timeout for that name, not for every name. Only an outage
//! falls back. An answer with an error, a DoH error status and a rejected certificate do
//! not: a filtering server may block a name that way, and someone in the middle could
//! otherwise turn the encryption off by presenting a certificate of their own. Only `ask`
//! asks then too, with a warning: a captive portal causes the same, and the user is the one
//! who can tell.

mod consent;
#[cfg(test)]
mod tests;
mod verifier;

use crate::config::{Fallback, Remote, Server};
use crate::hickory::{ask, client, from_hosts, hosts, query_name, spawned, Client, Failure, OnReply};
use crate::hosts::Hosts;
use crate::proxy::Route;
use crate::{lookup, Answer, Name, Purpose, ResolveError, Resolver, Resolving, Source, System};
use futures_util::future::{BoxFuture, Shared};
use futures_util::FutureExt;
use hickory_resolver::config::{ConnectionConfig, NameServerConfig};
use hickory_resolver::TlsConfig;
use parking_lot::Mutex;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::CertificateDer;
use rustls::ClientConfig;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use consent::{AskFallback, FallbackAnswer, FallbackQuestion, FallbackReason, FallbackReply};
use consent::{Consent, Question, MOST_WAITING};
use verifier::Recording;

/// How long an outage lasts before the server is tried again.
const PROBE_EVERY: Duration = Duration::from_secs(30);

/// A try at the server that more than one lookup can wait for.
type Attempt = Shared<BoxFuture<'static, Result<Answer, Failure>>>;

/// Asks one DoH or DoT server, and falls back while it cannot be reached.
pub(crate) struct Secure {
    inner: Arc<Inner>,
}

/// A client, and the addresses of the server it asks.
struct Connected {
    client: Client,
    servers: Vec<SocketAddr>,
}

/// What a [`Secure`] knows of the embedder's proxies.
#[derive(Default)]
pub(crate) struct ProxyUse {
    /// A proxy is in use, whether it covers the server or not.
    pub(crate) in_use: bool,
    /// The way to the server; without it the connection is direct.
    pub(crate) route: Option<Arc<Route>>,
    /// What the user said about the proxies' names. Shared by the resolver that looks them up,
    /// which has no route, and the one with the route.
    pub(crate) names: Arc<Mutex<Consent>>,
}

/// A lookup of the server's name that failed.
struct BuildFailure {
    at: Instant,
    /// `Inner::flushes` when it started.
    flushes: usize,
    error: ResolveError,
}

struct Inner {
    server: Server,
    doh: bool,
    timeout: Duration,
    /// Tries after the first.
    retries: usize,
    tls: ClientConfig,
    route: Option<Arc<Route>>,
    verifier: Arc<Recording>,
    hosts: Option<Arc<Hosts>>,
    /// Built from the bootstrap addresses, or once the server's name resolved.
    client: Mutex<Option<Arc<Connected>>>,
    /// Goes up with each flush, under the lock of `client`: a client whose server name lookup
    /// started before it is not kept, and a try from before it starts no outage.
    flushes: AtomicUsize,
    /// Held while the server's name is looked up, so lookups that come in together build one
    /// client. Holds when the last lookup of the name failed, and how.
    building: tokio::sync::Mutex<Option<BuildFailure>>,
    /// The tries running now, by name. A lookup of a name that is being asked waits for that
    /// try and takes its result: hickory sends one query for both, so only the first can see
    /// what happened to it.
    asking: Mutex<HashMap<String, Attempt>>,
    /// When the server last answered anything, an error included.
    answered: Arc<Mutex<Option<Instant>>>,
    /// A probe is running: one at a time, however long it takes.
    probing: AtomicBool,
    outage: Arc<Mutex<Option<Outage>>>,
    /// Answers while the server cannot be reached, with `silent`, or with `ask` once the user
    /// allowed it.
    fallback: Arc<dyn Resolver>,
    /// Puts the question with `ask`; without it `ask` acts as `off`.
    ask: Option<Arc<Question>>,
    consent: Arc<Mutex<Consent>>,
    /// [`ProxyUse::names`].
    proxy_names: Arc<Mutex<Consent>>,
    /// Looks the server's own name up when no bootstrap address is given.
    bootstrap: Arc<dyn Resolver>,
    probe_every: Duration,
    /// Outages logged.
    #[cfg(test)]
    logged: AtomicUsize,
}

/// A replaced resolver goes once its last lookup ends: no one waits for the answer to its
/// question then.
impl Drop for Inner {
    fn drop(&mut self) {
        let withdrawn = {
            let mut consent = self.consent.lock();
            let out = consent.asking.is_some();
            consent.forget();
            out
        };
        if let Some(question) = self.ask.as_ref().filter(|_| withdrawn) {
            question.ask.withdrawn();
        }
    }
}

/// Takes a try off the list when the lookup that started it ends: also when it panics, or
/// when its task is dropped with the runtime.
struct Asking {
    inner: Arc<Inner>,
    key: String,
    attempt: Attempt,
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut asking = self.inner.asking.lock();
        // Not a newer try, started for the name after a flush.
        if asking
            .get(&self.key)
            .is_some_and(|running| running.ptr_eq(&self.attempt))
        {
            asking.remove(&self.key);
        }
    }
}

/// The server answered, or showed a certificate: an outage ends, and a try sent before now
/// that gets no answer does not start one. Both under the outage's lock, as in `started`: an
/// outage that starts after this answer is not ended by it.
fn heard(answered: &Mutex<Option<Instant>>, outage: &Mutex<Option<Outage>>, name: &str) {
    let mut outage = outage.lock();
    *answered.lock() = Some(Instant::now());
    if outage.take().is_some() {
        log::info!("dns: {name} can be reached again");
    }
}

/// Held by the running probe; lets the next one start when it ends, also when it panics.
struct Probing(Arc<Inner>);

impl Drop for Probing {
    fn drop(&mut self) {
        self.0.probing.store(false, Ordering::SeqCst);
    }
}

/// The server could not be reached.
struct Outage {
    /// What the lookup that found it got: what later ones get with `off`.
    error: ResolveError,
    last_try: Instant,
}

impl Secure {
    pub(crate) fn new(
        remote: &Remote,
        doh: bool,
        ask: Option<Arc<dyn AskFallback>>,
        proxy: ProxyUse,
        fallback: Arc<dyn Resolver>,
    ) -> Result<Secure, String> {
        Secure::with(remote, doh, fallback, Arc::new(System), PROBE_EVERY, ask, proxy)
    }

    fn with(
        remote: &Remote,
        doh: bool,
        fallback: Arc<dyn Resolver>,
        bootstrap: Arc<dyn Resolver>,
        probe_every: Duration,
        ask: Option<Arc<dyn AskFallback>>,
        proxy: ProxyUse,
    ) -> Result<Secure, String> {
        let mut server = remote.server.clone().ok_or("no DoH or DoT server is set")?;
        // The system's resolver would go past the proxy, and no one would know.
        if proxy.in_use && server.fallback == Fallback::Silent {
            server.fallback = Fallback::Off;
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let inner: Arc<dyn ServerCertVerifier> = if remote.test_roots.is_empty() {
            let platform = rustls_platform_verifier::Verifier::new(provider.clone())
                .map_err(|e| format!("the trust store cannot be used: {e}"))?;
            Arc::new(platform)
        } else {
            let mut roots = rustls::RootCertStore::empty();
            for der in &remote.test_roots {
                roots
                    .add(CertificateDer::from(der.clone()))
                    .map_err(|e| format!("a test root cannot be used: {e}"))?;
            }
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .map_err(|e| format!("a test root cannot be used: {e}"))?
        };
        let verifier = Arc::new(Recording {
            inner,
            rejected: AtomicUsize::new(0),
            last: Mutex::default(),
        });
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        let ask = ask.map(|ask| {
            Arc::new(Question {
                ask,
                server: server.name.clone(),
                proxy: proxy.in_use,
            })
        });
        let inner = Inner {
            client: Mutex::new(None),
            flushes: AtomicUsize::new(0),
            building: tokio::sync::Mutex::new(None),
            answered: Arc::default(),
            probing: AtomicBool::new(false),
            asking: Mutex::default(),
            hosts: hosts(remote),
            server,
            doh,
            timeout: remote.timeout,
            retries: remote.retries,
            tls,
            consent: match &proxy.route {
                Some(_) => Arc::default(),
                None => Arc::clone(&proxy.names),
            },
            proxy_names: proxy.names,
            route: proxy.route,
            verifier,
            outage: Arc::default(),
            fallback,
            ask,
            bootstrap,
            probe_every,
            #[cfg(test)]
            logged: AtomicUsize::new(0),
        };
        inner.renew_client();
        Ok(Secure { inner: Arc::new(inner) })
    }
}

impl Resolver for Secure {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let inner = Arc::clone(&self.inner);
        let name = name.clone();
        // An outage the lookup runs into is recorded also when its caller gives up.
        spawned(async move { inner.resolve(&name, purpose).await })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    /// Keeps no answers, but a lookup joins a query that runs already: one after a flush asks
    /// again. With a client of its own, as hickory joins queries for one name too, and the
    /// server is tried again in an outage. What the user said about the fallback stays.
    fn flush(&self) {
        self.inner.renew_client();
        // After the count of flushes went up: a try from before cannot start one again.
        *self.inner.outage.lock() = None;
        let running = std::mem::take(&mut *self.inner.asking.lock());
        // Outside the lock.
        drop(running);
    }
}

impl Inner {
    async fn resolve(self: &Arc<Self>, name: &Name, purpose: Purpose) -> Result<Answer, ResolveError> {
        self.resolve_from(Instant::now(), name, purpose).await
    }

    /// `resolve` for a lookup that started at `tried`: a reply from the server since then
    /// ended any outage it finds, and asks nothing.
    async fn resolve_from(
        self: &Arc<Self>,
        tried: Instant,
        name: &Name,
        purpose: Purpose,
    ) -> Result<Answer, ResolveError> {
        let query_name = query_name(name.as_str())?;
        // The hosts file answers whether the server can be reached or not.
        if let Some(answer) = from_hosts(self.hosts.as_deref(), name.as_str()) {
            return Ok(answer);
        }
        let known = {
            let mut outage = self.outage.lock();
            outage.as_mut().map(|outage| {
                let due = outage.last_try.elapsed() >= self.probe_every;
                let probe = due && !self.probing.swap(true, Ordering::SeqCst);
                if probe {
                    outage.last_try = Instant::now();
                }
                (outage.error.clone(), probe)
            })
        };
        if let Some((error, probe)) = known {
            if probe {
                // This name is the probe: any answer ends the outage, an error included, so
                // the next lookup gets what the server says.
                let probing = Probing(Arc::clone(self));
                let query_name = query_name.clone();
                tokio::spawn(async move {
                    let _ = probing.0.ask_once(query_name).await;
                });
            }
            return self
                .fall_back(error, name, purpose, FallbackReason::Unreachable, Some(tried))
                .await;
        }
        // An outage ends when the reply comes in, not here: this result may be read long after.
        match self.ask_once(query_name).await {
            Ok(answer) => Ok(answer),
            Err(Failure {
                error, outage: true, ..
            }) => {
                self.fall_back(error, name, purpose, FallbackReason::Unreachable, Some(tried))
                    .await
            }
            Err(Failure {
                error, rejected: true, ..
            }) if self.server.fallback == Fallback::Ask => {
                self.ask_user(error, name, purpose, FallbackReason::CertificateRejected, None)
                    .await
            }
            Err(failure) => Err(failure.error),
        }
    }

    /// A try at the server for `query_name`, or the one that is already running for it.
    async fn ask_once(self: &Arc<Self>, query_name: hickory_resolver::proto::rr::Name) -> Result<Answer, Failure> {
        let key = query_name.to_ascii();
        let mut started = None;
        let attempt = {
            let mut asking = self.asking.lock();
            match asking.get(&key) {
                Some(attempt) => attempt.clone(),
                None => {
                    let inner = Arc::clone(self);
                    let attempt = async move { inner.ask(query_name).await }.boxed().shared();
                    asking.insert(key.clone(), attempt.clone());
                    started = Some(Asking {
                        inner: Arc::clone(self),
                        key,
                        attempt: attempt.clone(),
                    });
                    attempt
                }
            }
        };
        let result = attempt.await;
        drop(started);
        result
    }

    /// One try at the server, or two when the address of its proxy came too late for the first.
    /// A failure that is not an answer from the server, with a certificate rejected on the way,
    /// is a certificate failure, whatever hickory made of it. An outage it finds is started here.
    async fn ask(&self, query_name: hickory_resolver::proto::rr::Name) -> Result<Answer, Failure> {
        let mut sent = Instant::now();
        let flushes = self.flushes.load(Ordering::SeqCst);
        let client = match self.client().await {
            Ok(client) => client,
            Err(failure) => {
                let outage = self.started(sent, flushes, &failure.error, None);
                return Err(Failure { outage, ..failure });
            }
        };
        if let Some(route) = &self.route {
            route.proxies_resolve(&client.servers).await?;
            // The lookup of a proxy's name is not a try at the server.
            sent = Instant::now();
        }
        let rejected = self.verifier.rejected.load(Ordering::SeqCst);
        let source = if self.doh { Source::Doh } else { Source::Dot };
        // `dns.remote.timeout` is for each try, the connection and the TLS handshake included.
        let tries = u32::try_from(self.retries).unwrap_or(u32::MAX).saturating_add(1);
        let bound = self.timeout.saturating_mul(tries);
        let mut failure = match ask(&client.client, query_name.clone(), source, Some(bound)).await {
            Ok(answer) => return Ok(answer),
            Err(failure) => failure,
        };
        if let Some(route) = self.route.as_ref().filter(|_| !failure.answered) {
            match route.found_since(&client.servers, sent).await {
                // The user is asked about the proxy's name, and not about this one as well.
                Err(e @ ResolveError::FallbackPending { .. }) => return Err(e.into()),
                // `sent` stays: a reply to another name since the first try shows the server is
                // there.
                Ok(true) => {
                    failure = match ask(&client.client, query_name, source, Some(bound)).await {
                        Ok(answer) => return Ok(answer),
                        Err(failure) => failure,
                    };
                }
                Ok(false) => {}
                Err(_) => self.deny_as_for_the_proxy(sent),
            }
        }
        if failure.answered {
            return Err(failure);
        }
        if self.verifier.rejected.load(Ordering::SeqCst) != rejected {
            // The server was reached, so this ends an outage as a reply does: the lookups after
            // it fail on the certificate instead of falling back.
            heard(&self.answered, &self.outage, &self.server.name);
            self.forget_addresses(&client);
            let reason = self.verifier.last.lock().clone();
            return Err(Failure::rejected(ResolveError::Upstream(format!(
                "the certificate of {} was rejected: {reason}",
                self.server.name
            ))));
        }
        if !failure.outage {
            self.forget_addresses(&client);
            return Err(failure);
        }
        let outage = self.started(sent, flushes, &failure.error, Some(&client));
        Err(Failure { outage, ..failure })
    }

    /// The name of the server's proxy did not resolve. When the user said no to the system's
    /// resolver for it, that goes for the pages' names too: they are not asked again. Not after
    /// a reply from the server since `sent`: that forgets what they said.
    fn deny_as_for_the_proxy(&self, sent: Instant) {
        let denied = self.proxy_names.lock().denied.clone();
        let mut consent = self.consent.lock();
        if !self.answered_since(Some(sent)) {
            consent.denied.extend(denied);
        }
    }

    /// The client, built first if the server's name has to be looked up.
    async fn client(&self) -> Result<Arc<Connected>, Failure> {
        if let Some(client) = self.client.lock().clone() {
            return Ok(client);
        }
        let waited = Instant::now();
        let mut building = self.building.lock().await;
        if let Some(client) = self.client.lock().clone() {
            return Ok(client);
        }
        // Offline at start: an outage that ends once the name resolves.
        let failed = Failure::outage;
        let flushes = self.flushes.load(Ordering::SeqCst);
        // The lookup this one waited for failed: that is the answer for this one too, unless it
        // is from before a flush.
        if let Some(last) = building.as_ref() {
            if last.at >= waited && last.flushes == flushes {
                return Err(failed(last.error.clone()));
            }
        }
        // The system resolver does not look at the purpose.
        let answer = match lookup(&*self.bootstrap, &self.server.name, Purpose::Page).await {
            Ok(answer) => answer,
            Err(e) => {
                let error = ResolveError::Upstream(format!("the DNS server {} cannot be found: {e}", self.server.name));
                *building = Some(BuildFailure {
                    at: Instant::now(),
                    flushes,
                    error: error.clone(),
                });
                return Err(failed(error));
            }
        };
        let ips: Vec<IpAddr> = answer.addrs.iter().map(|addr| addr.ip()).collect();
        let client = Arc::new(self.client_for(&ips));
        let mut kept = self.client.lock();
        if self.flushes.load(Ordering::SeqCst) == flushes {
            *kept = Some(client.clone());
        }
        Ok(client)
    }

    /// A new client for the bootstrap addresses; without them the next lookup builds it.
    fn renew_client(&self) {
        let bootstrap = &self.server.bootstrap;
        let new = (!bootstrap.is_empty()).then(|| Arc::new(self.client_for(bootstrap)));
        let mut client = self.client.lock();
        self.flushes.fetch_add(1, Ordering::SeqCst);
        *client = new;
    }

    fn client_for(&self, ips: &[IpAddr]) -> Connected {
        let server_name: Arc<str> = Arc::from(self.server.name.as_str());
        let servers = ips.iter().map(|&ip| {
            let mut connection = if self.doh {
                ConnectionConfig::https(server_name.clone(), self.server.path.as_deref().map(Arc::from))
            } else {
                ConnectionConfig::tls(server_name.clone())
            };
            connection.port = self.server.port;
            NameServerConfig::new(ip, true, vec![connection])
        });
        // Any reply ends an outage, also one hickory then hides behind the timeout of a retry or
        // of another address. What the user said about the fallback goes with it.
        let (answered, outage) = (Arc::clone(&self.answered), Arc::clone(&self.outage));
        let consent = Arc::clone(&self.consent);
        let name = self.server.name.clone();
        let ask = self.ask.clone();
        let on_reply: OnReply = Arc::new(move || {
            let withdrawn = {
                // Held from before the reply counts: a question put after it is not taken away.
                let mut consent = consent.lock();
                heard(&answered, &outage, &name);
                let out = consent.asking.is_some();
                if consent.given() {
                    consent.forget();
                }
                out
            };
            if let Some(question) = ask.as_ref().filter(|_| withdrawn) {
                question.ask.withdrawn();
            }
        });
        let client = client(
            servers,
            self.timeout,
            self.retries,
            TlsConfig {
                config: self.tls.clone(),
            },
            on_reply,
            self.route.clone(),
        );
        Connected {
            client,
            servers: ips.iter().map(|&ip| SocketAddr::new(ip, self.server.port)).collect(),
        }
    }

    /// Starts an outage for a try sent at `sent` through `client` that got no answer, unless
    /// the server answered anything since: then it is there, and slow for that name only.
    /// Decided under the outage's lock, so an answer that ends it is not overtaken by an older
    /// verdict. After a flush since (`flushes` is the count at the start of the try) it is an
    /// outage for that try only.
    fn started(&self, sent: Instant, flushes: usize, error: &ResolveError, client: Option<&Arc<Connected>>) -> bool {
        let mut outage = self.outage.lock();
        if self.answered.lock().is_some_and(|at| at >= sent) {
            return false;
        }
        if outage.is_none() && self.flushes.load(Ordering::SeqCst) == flushes {
            let then = match self.server.fallback {
                Fallback::Off => "lookups fail",
                Fallback::Ask if self.ask.is_none() => "lookups fail, as no one can be asked about the fallback,",
                Fallback::Ask => "lookups fail until the user allows the system resolver to answer, or",
                Fallback::Silent => "the system resolver answers, unencrypted,",
            };
            log::warn!(
                "dns: {} cannot be reached ({error}); {then} until it can again",
                self.server.name
            );
            #[cfg(test)]
            self.logged.fetch_add(1, Ordering::SeqCst);
            *outage = Some(Outage {
                error: error.clone(),
                last_try: Instant::now(),
            });
        }
        drop(outage);
        if let Some(client) = client {
            self.forget_addresses(client);
        }
        true
    }

    /// The server's addresses may be what stopped working, or a captive portal's: without
    /// bootstrap addresses its name is looked up again next time. Only for the client the try
    /// went through: another lookup may have built one for the new addresses since.
    fn forget_addresses(&self, tried: &Arc<Connected>) {
        if !self.server.bootstrap.is_empty() {
            return;
        }
        let mut client = self.client.lock();
        if client.as_ref().is_some_and(|client| Arc::ptr_eq(client, tried)) {
            *client = None;
        }
    }

    async fn fall_back(
        &self,
        error: ResolveError,
        name: &Name,
        purpose: Purpose,
        reason: FallbackReason,
        tried: Option<Instant>,
    ) -> Result<Answer, ResolveError> {
        match self.server.fallback {
            Fallback::Off => Err(error),
            Fallback::Ask => self.ask_user(error, name, purpose, reason, tried).await,
            // The server answered since: the outage is over, and the name stays off the wire.
            Fallback::Silent if self.answered_since(tried) => Err(error),
            Fallback::Silent => self.ask_system(name, purpose).await,
        }
    }

    /// Whether the server answered anything since `tried`.
    fn answered_since(&self, tried: Option<Instant>) -> bool {
        tried.is_some_and(|tried| self.answered.lock().is_some_and(|at| at >= tried))
    }

    /// The system resolver's answer, in place of the server's. Expired on arrival, so the
    /// cache does not keep it past the end of the outage; for the same reason a name without
    /// addresses is `Upstream`, as [`System`] gives most failures.
    async fn ask_system(&self, name: &Name, purpose: Purpose) -> Result<Answer, ResolveError> {
        let not_kept = |e: ResolveError| Err(ResolveError::Upstream(e.to_string()));
        match self.fallback.resolve(name, purpose).await {
            Ok(answer) if answer.addrs.is_empty() => not_kept(ResolveError::NoAddresses),
            Ok(answer) => Ok(Answer {
                valid_until: Some(Instant::now()),
                ..answer
            }),
            Err(e @ (ResolveError::NotFound | ResolveError::NoAddresses)) => not_kept(e),
            Err(e) => Err(e),
        }
    }

    /// `ask`: the system's resolver answers if the user allowed it, `error` if they did not or
    /// no one can be asked. Otherwise the lookup fails with `FallbackPending`, and the user is
    /// asked, unless a question is out already: one at a time, so one per outage unless the
    /// answer was for one name. `tried` is when this lookup tried the server: a reply since
    /// then ended the outage, and its error is the answer.
    async fn ask_user(
        &self,
        error: ResolveError,
        name: &Name,
        purpose: Purpose,
        reason: FallbackReason,
        tried: Option<Instant>,
    ) -> Result<Answer, ResolveError> {
        let Some(question) = &self.ask else {
            return Err(error);
        };
        let pending = || ResolveError::FallbackPending {
            server: question.server.clone(),
            reason,
        };
        let reply = {
            let mut consent = self.consent.lock();
            // Checked under the consent's lock: a reply forgets the consent after it is heard,
            // so a question put after that is not left out with nothing to take it away.
            if self.answered_since(tried) {
                return Err(error);
            }
            let host = name.as_str().to_string();
            // A name allowed on its own stays allowed after a no to the next one.
            if consent.allows(&host, reason) {
                None
            } else if consent.denied.contains(&reason) {
                return Err(error);
            } else if consent.asking.is_none() {
                Some(consent.asked(&self.consent, question, host, reason))
            } else if consent.waiting.iter().any(|(n, r)| *n == host && *r == reason) {
                return Err(pending());
            } else if consent.waiting.len() < MOST_WAITING {
                consent.waiting.push((host, reason));
                return Err(pending());
            } else {
                return Err(error);
            }
        };
        if let Some(reply) = reply {
            question.put(reply);
            // The asker may have answered before `put` returned, or refused at once.
            let consent = self.consent.lock();
            let host = name.as_str().to_string();
            if consent.denied.contains(&reason) && !consent.names.contains(&(host.clone(), reason)) {
                return Err(error);
            }
            if !consent.allows(&host, reason) {
                return Err(pending());
            }
        }
        self.ask_system(name, purpose).await
    }
}

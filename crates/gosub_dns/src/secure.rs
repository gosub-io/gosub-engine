//! One server asked over HTTPS or TLS, with hickory: `doh` and `dot` modes.
//!
//! While the server cannot be reached (an outage) lookups do not wait for it: they fail, go
//! to the system's resolver if `dns.remote.fallback` is `silent`, or with `ask` fail while
//! the user is asked whether the system's resolver may answer. A query that gets no
//! answer is an outage only if the server answered nothing else since it was sent: one slow
//! name is a timeout for that name, not for every name. Only an outage falls back. An answer
//! with an error, a DoH error status and a rejected certificate do not: a filtering server
//! may block a name that way, and someone in the middle could otherwise turn the encryption
//! off by presenting a certificate of their own. Only `ask` asks then too, with a warning:
//! a captive portal causes the same, and the user is the one who can tell.

use crate::config::{Fallback, Remote, Server};
use crate::hickory::{ask, client, from_hosts, hosts, query_name, Client, Failure, OnReply};
use crate::{lookup, Answer, Name, Purpose, ResolveError, Resolver, Resolving, Source, System};
use futures_util::future::{BoxFuture, Shared};
use futures_util::FutureExt;
use hickory_resolver::config::{ConnectionConfig, NameServerConfig};
use hickory_resolver::{Hosts, TlsConfig};
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long an outage lasts before the server is tried again.
const PROBE_EVERY: Duration = Duration::from_secs(30);

/// A try at the server that more than one lookup can wait for.
type Attempt = Shared<BoxFuture<'static, Result<Answer, Failure>>>;

/// Puts the question of `dns.remote.fallback = ask` to the user. The question is out once
/// [`AskFallback::ask`] returns; the answer goes to its [`FallbackReply`], at once or later.
pub trait AskFallback: Send + Sync {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply);

    /// The server answered again while a question was out: its reply is no longer wanted, see
    /// [`FallbackReply::wanted`]. Called after the reply stopped being wanted, under no lock of
    /// the resolver.
    fn withdrawn(&self) {}
}

/// Whether the system's resolver may look names up while the DoH or DoT server cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FallbackQuestion {
    /// The DoH or DoT server's name.
    pub server: String,
    /// The name the lookup that asks is for.
    pub host: String,
    pub reason: FallbackReason,
    /// A proxy is in use: the system's resolver would go past it.
    pub proxy: bool,
}

/// Why the DoH or DoT server cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FallbackReason {
    /// It does not answer, or does not take the connection.
    Unreachable,
    /// Its certificate was rejected: someone may be intercepting the connection, or a captive
    /// portal is.
    CertificateRejected,
}

/// What the user answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FallbackAnswer {
    /// Every name, until the server answers again.
    UntilRecovered,
    /// The name of the question only, until the server answers again. Another name asks again.
    ThisName,
    /// No name, until the server answers again.
    Deny,
}

/// What the user said about the fallback, `ask` only. Forgotten when the server answers again.
/// An answer holds for the reason it was given for: an allow while the server could not be
/// reached does not cover a certificate it then shows and that is rejected.
#[derive(Default)]
struct Consent {
    /// The number of the question that is out.
    asking: Option<u64>,
    /// Questions put so far, to number them.
    questions: u64,
    /// Names whose lookup failed while that question was out, oldest first: after "this name"
    /// the next is asked about.
    waiting: Vec<(String, FallbackReason)>,
    every_name: HashSet<FallbackReason>,
    names: HashSet<(String, FallbackReason)>,
    denied: HashSet<FallbackReason>,
}

/// The most names [`Consent::waiting`] holds. A lookup of a name past it fails as with `off`,
/// so it does not wait for an answer that will not ask about it.
const MOST_WAITING: usize = 64;

impl Consent {
    fn forget(&mut self) {
        *self = Consent {
            questions: self.questions,
            ..Consent::default()
        };
    }

    fn given(&self) -> bool {
        self.asking.is_some() || !self.every_name.is_empty() || !self.denied.is_empty() || !self.names.is_empty()
    }

    /// Whether the user answered about `host` for `reason` already.
    fn answered(&self, host: &str, reason: FallbackReason) -> bool {
        self.every_name.contains(&reason)
            || self.denied.contains(&reason)
            || self.names.contains(&(host.to_string(), reason))
    }

    /// Records that the question about `host` goes out; put it with [`Question::put`] once the
    /// lock is let go, as the asker may answer at once.
    fn asked(
        &mut self,
        shared: &Arc<Mutex<Consent>>,
        question: &Arc<Question>,
        host: String,
        reason: FallbackReason,
    ) -> FallbackReply {
        self.questions += 1;
        self.asking = Some(self.questions);
        FallbackReply {
            consent: Arc::downgrade(shared),
            question: Arc::downgrade(question),
            number: self.questions,
            host,
            reason,
            answered: false,
        }
    }
}

/// What goes into every question of one resolver.
struct Question {
    ask: Arc<dyn AskFallback>,
    server: String,
    proxy: bool,
}

impl Question {
    fn put(&self, reply: FallbackReply) {
        let question = FallbackQuestion {
            server: self.server.clone(),
            host: reply.host.clone(),
            reason: reply.reason,
            proxy: self.proxy,
        };
        self.ask.ask(question, reply);
    }
}

/// Where the answer to one question goes. Taken at once, so a lookup made after
/// [`FallbackReply::answer`] returns sees it. Dropped without an answer, it answers
/// [`FallbackAnswer::Deny`]: nobody is left to ask.
pub struct FallbackReply {
    /// Weak: a resolver that was replaced lets its consent go, and the question with it.
    consent: std::sync::Weak<Mutex<Consent>>,
    /// Weak too: an asker that keeps its replies would keep itself through the question.
    question: std::sync::Weak<Question>,
    /// Which question this answers; see [`Consent::asking`].
    number: u64,
    host: String,
    reason: FallbackReason,
    answered: bool,
}

impl FallbackReply {
    /// Whether the resolver still waits for this answer. It stops when the server answered
    /// again or the resolver was replaced; the question can be taken away then.
    pub fn wanted(&self) -> bool {
        self.consent
            .upgrade()
            .is_some_and(|consent| consent.lock().asking == Some(self.number))
    }

    pub fn answer(mut self, answer: FallbackAnswer) {
        self.answered = true;
        self.take(answer);
    }

    fn take(&self, answer: FallbackAnswer) {
        let Some(shared) = self.consent.upgrade() else { return };
        let next = {
            let mut consent = shared.lock();
            if consent.asking != Some(self.number) {
                return;
            }
            log::info!("dns: the user answered {answer:?} to the fallback for {}", self.host);
            consent.asking = None;
            match answer {
                FallbackAnswer::UntilRecovered => {
                    consent.every_name.insert(self.reason);
                }
                FallbackAnswer::ThisName => {
                    consent.names.insert((self.host.clone(), self.reason));
                }
                FallbackAnswer::Deny => {
                    consent.denied.insert(self.reason);
                }
            }
            let waiting = std::mem::take(&mut consent.waiting);
            consent.waiting = waiting
                .into_iter()
                .filter(|(name, reason)| !consent.answered(name, *reason))
                .collect();
            let question = self.question.upgrade();
            match question {
                Some(question) if !consent.waiting.is_empty() => {
                    let (next, reason) = consent.waiting.remove(0);
                    Some((consent.asked(&shared, &question, next, reason), question))
                }
                _ => None,
            }
        };
        if let Some((reply, question)) = next {
            question.put(reply);
        }
    }
}

impl Drop for FallbackReply {
    fn drop(&mut self) {
        if !self.answered {
            self.take(FallbackAnswer::Deny);
        }
    }
}

impl std::fmt::Debug for FallbackReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackReply")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// Asks one DoH or DoT server, and falls back while it cannot be reached.
pub struct Secure {
    inner: Arc<Inner>,
}

struct Inner {
    server: Server,
    doh: bool,
    timeout: Duration,
    /// Tries after the first.
    retries: usize,
    tls: ClientConfig,
    verifier: Arc<Recording>,
    hosts: Option<Arc<Hosts>>,
    /// Built from the bootstrap addresses, or once the server's name resolved.
    client: Mutex<Option<Client>>,
    /// Held while the server's name is looked up, so lookups that come in together build one
    /// client. Holds when the last lookup of the name failed, and how.
    building: tokio::sync::Mutex<Option<(Instant, ResolveError)>>,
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
    /// Looks the server's own name up when no bootstrap address is given.
    bootstrap: Arc<dyn Resolver>,
    probe_every: Duration,
    /// Outages logged.
    #[cfg(test)]
    logged: AtomicUsize,
}

/// Takes a try off the list when the lookup that started it ends: also when it panics, or
/// when its task is dropped with the runtime.
struct Asking {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.inner.asking.lock().remove(&self.key);
    }
}

/// The server answered, or showed a certificate: an outage ends, and a try sent before now
/// that gets no answer does not start one.
fn heard(answered: &Mutex<Option<Instant>>, outage: &Mutex<Option<Outage>>, name: &str) {
    *answered.lock() = Some(Instant::now());
    if outage.lock().take().is_some() {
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
        proxy: bool,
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
        proxy: bool,
    ) -> Result<Secure, String> {
        let server = remote.server.clone().ok_or("no DoH or DoT server is set")?;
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
                proxy,
            })
        });
        let inner = Inner {
            client: Mutex::new(None),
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
            verifier,
            outage: Arc::default(),
            fallback,
            ask,
            consent: Arc::default(),
            bootstrap,
            probe_every,
            #[cfg(test)]
            logged: AtomicUsize::new(0),
        };
        if !inner.server.bootstrap.is_empty() {
            let client = inner.client_for(&inner.server.bootstrap);
            *inner.client.lock() = Some(client);
        }
        Ok(Secure { inner: Arc::new(inner) })
    }
}

impl Resolver for Secure {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let inner = Arc::clone(&self.inner);
        let name = name.clone();
        Box::pin(async move {
            // A task of its own: a caller that gives up (sonar's connect timeout) does not
            // cancel the query, and an outage it runs into is still recorded.
            let lookup = tokio::spawn(async move { inner.resolve(&name, purpose).await });
            lookup
                .await
                .unwrap_or_else(|e| Err(ResolveError::Upstream(format!("the lookup stopped: {e}"))))
        })
    }

    fn flush(&self) {}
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
        if let Some(answer) = from_hosts(self.hosts.as_deref(), &query_name) {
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
                    });
                    attempt
                }
            }
        };
        let result = attempt.await;
        drop(started);
        result
    }

    /// One try at the server. A failure that is not an answer from the server, with a
    /// certificate rejected on the way, is a certificate failure, whatever hickory made of it.
    /// An outage it finds is started here.
    async fn ask(&self, query_name: hickory_resolver::proto::rr::Name) -> Result<Answer, Failure> {
        let sent = Instant::now();
        let client = match self.client().await {
            Ok(client) => client,
            Err(failure) => {
                let outage = self.started(sent, &failure.error);
                return Err(Failure { outage, ..failure });
            }
        };
        let rejected = self.verifier.rejected.load(Ordering::SeqCst);
        let source = if self.doh { Source::Doh } else { Source::Dot };
        // `dns.remote.timeout` is for each try, the connection and the TLS handshake included.
        let tries = u32::try_from(self.retries).unwrap_or(u32::MAX).saturating_add(1);
        let bound = self.timeout.saturating_mul(tries);
        let failure = match ask(&client, query_name, source, Some(bound)).await {
            Ok(answer) => return Ok(answer),
            Err(failure) => failure,
        };
        if failure.answered {
            return Err(failure);
        }
        if self.verifier.rejected.load(Ordering::SeqCst) != rejected {
            // The server was reached, so this ends an outage as a reply does: the lookups after
            // it fail on the certificate instead of falling back.
            heard(&self.answered, &self.outage, &self.server.name);
            let reason = self.verifier.last.lock().clone();
            return Err(Failure {
                error: ResolveError::Upstream(format!(
                    "the certificate of {} was rejected: {reason}",
                    self.server.name
                )),
                outage: false,
                answered: false,
                rejected: true,
            });
        }
        if !failure.outage {
            return Err(failure);
        }
        let outage = self.started(sent, &failure.error);
        Err(Failure { outage, ..failure })
    }

    /// The client, built first if the server's name has to be looked up.
    async fn client(&self) -> Result<Client, Failure> {
        if let Some(client) = self.client.lock().clone() {
            return Ok(client);
        }
        let waited = Instant::now();
        let mut building = self.building.lock().await;
        if let Some(client) = self.client.lock().clone() {
            return Ok(client);
        }
        // Offline at start: an outage that ends once the name resolves.
        let failed = |error: ResolveError| Failure {
            error,
            outage: true,
            answered: false,
            rejected: false,
        };
        // The lookup this one waited for failed: that is the answer for this one too.
        if let Some((at, error)) = building.as_ref() {
            if *at >= waited {
                return Err(failed(error.clone()));
            }
        }
        // The system resolver does not look at the purpose.
        let answer = match lookup(&*self.bootstrap, &self.server.name, Purpose::Page).await {
            Ok(answer) => answer,
            Err(e) => {
                let error = ResolveError::Upstream(format!("the DNS server {} cannot be found: {e}", self.server.name));
                *building = Some((Instant::now(), error.clone()));
                return Err(failed(error));
            }
        };
        let ips: Vec<IpAddr> = answer.addrs.iter().map(|addr| addr.ip()).collect();
        let client = self.client_for(&ips);
        *self.client.lock() = Some(client.clone());
        Ok(client)
    }

    fn client_for(&self, ips: &[IpAddr]) -> Client {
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
            heard(&answered, &outage, &name);
            let withdrawn = {
                let mut consent = consent.lock();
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
        client(
            servers,
            self.timeout,
            self.retries,
            TlsConfig {
                config: self.tls.clone(),
            },
            on_reply,
        )
    }

    /// Starts an outage for a try sent at `sent` that got no answer, unless the server
    /// answered anything since: then it is there, and slow for that name only. Decided under
    /// the outage's lock, so an answer that ends it is not overtaken by an older verdict.
    fn started(&self, sent: Instant, error: &ResolveError) -> bool {
        let mut outage = self.outage.lock();
        if self.answered.lock().is_some_and(|at| at >= sent) {
            return false;
        }
        if outage.is_none() {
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
        self.forget_addresses();
        true
    }

    /// The server's addresses may be what stopped working: without bootstrap addresses its
    /// name is looked up again next time.
    fn forget_addresses(&self) {
        if self.server.bootstrap.is_empty() {
            *self.client.lock() = None;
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
            Fallback::Silent => self.fallback.resolve(name, purpose).await,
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
        let reply = {
            let mut consent = self.consent.lock();
            // Checked under the consent's lock: a reply forgets the consent after it is heard,
            // so a question put after that is not left out with nothing to take it away.
            if tried.is_some_and(|tried| self.answered.lock().is_some_and(|at| at >= tried)) {
                return Err(error);
            }
            let host = name.as_str().to_string();
            // A name allowed on its own stays allowed after a no to the next one.
            if consent.every_name.contains(&reason) || consent.names.contains(&(host.clone(), reason)) {
                None
            } else if consent.denied.contains(&reason) {
                return Err(error);
            } else if consent.asking.is_none() {
                Some(consent.asked(&self.consent, question, host, reason))
            } else if consent.waiting.iter().any(|(n, r)| *n == host && *r == reason) {
                return Err(ResolveError::FallbackPending);
            } else if consent.waiting.len() < MOST_WAITING {
                consent.waiting.push((host, reason));
                return Err(ResolveError::FallbackPending);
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
            if !consent.every_name.contains(&reason) && !consent.names.contains(&(host, reason)) {
                return Err(ResolveError::FallbackPending);
            }
        }
        self.fallback.resolve(name, purpose).await
    }
}

/// The platform's verifier, counting what it rejects: hickory turns a rejected certificate
/// into an IO error like a refused connection, and loses it next to a timeout from another
/// server.
#[derive(Debug)]
struct Recording {
    inner: Arc<dyn ServerCertVerifier>,
    rejected: AtomicUsize,
    last: Mutex<String>,
}

impl Recording {
    fn record<T>(&self, result: Result<T, rustls::Error>) -> Result<T, rustls::Error> {
        if let Err(e) = &result {
            *self.last.lock() = e.to_string();
            self.rejected.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
}

impl ServerCertVerifier for Recording {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let result = self
            .inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        self.record(result)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.record(self.inner.verify_tls12_signature(message, cert, dss))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.record(self.inner.verify_tls13_signature(message, cert, dss))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn root_hint_subjects(&self) -> Option<&[rustls::DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::proto::op::{Message, ResponseCode};
    use hickory_resolver::proto::rr::rdata::opt::EdnsCode;
    use hickory_resolver::proto::rr::rdata::{A, AAAA};
    use hickory_resolver::proto::rr::{RData, Record, RecordType};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::pki_types::PrivateKeyDer;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// What a test server does with a query.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Behaviour {
        Answer,
        /// Takes the query and never answers.
        Silent,
        /// DoH only: 503 with a long body.
        Unavailable,
    }

    /// A query a test server got.
    #[derive(Debug, Clone)]
    struct Asked {
        name: String,
        /// The size of the DNS message, without the DoT length or the HTTP framing.
        size: usize,
        /// It carries the EDNS padding option.
        padded: bool,
    }

    /// A DoH or DoT server on loopback.
    struct TestServer {
        port: u16,
        /// The CA that signed its certificate, to trust.
        ca: Vec<u8>,
        /// The queries it got.
        asked: Arc<Mutex<Vec<Asked>>>,
        behaviour: Arc<Mutex<Behaviour>>,
    }

    impl TestServer {
        fn asked(&self) -> Vec<String> {
            self.asked.lock().iter().map(|asked| asked.name.clone()).collect()
        }

        fn set(&self, behaviour: Behaviour) {
            *self.behaviour.lock() = behaviour;
        }
    }

    /// A CA, and a server configuration with a certificate it signed for `names`.
    fn certificates(names: &[&str], doh: bool) -> (Vec<u8>, Arc<rustls::ServerConfig>) {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_key = KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let key = KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let cert = CertificateParams::new(names).unwrap().signed_by(&key, &issuer).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        if doh {
            config.alpn_protocols = vec![b"h2".to_vec()];
        }
        (ca.der().to_vec(), Arc::new(config))
    }

    async fn serve(doh: bool, names: &[&str], behaviour: Behaviour) -> TestServer {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        serve_on(listener, doh, names, behaviour)
    }

    fn serve_on(listener: TcpListener, doh: bool, names: &[&str], behaviour: Behaviour) -> TestServer {
        let (ca, config) = certificates(names, doh);
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let server = TestServer {
            port: listener.local_addr().unwrap().port(),
            ca,
            asked: Arc::default(),
            behaviour: Arc::new(Mutex::new(behaviour)),
        };
        let asked = Arc::clone(&server.asked);
        let behaviour = Arc::clone(&server.behaviour);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let asked = Arc::clone(&asked);
                let behaviour = Arc::clone(&behaviour);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else { return };
                    if doh {
                        serve_doh(tls, asked, behaviour).await;
                    } else {
                        serve_dot(tls, asked, behaviour).await;
                    }
                });
            }
        });
        server
    }

    async fn serve_dot(
        tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        asked: Arc<Mutex<Vec<Asked>>>,
        behaviour: Arc<Mutex<Behaviour>>,
    ) {
        // Each query on its own: hickory sends the next before the last is answered.
        let (mut reader, writer) = tokio::io::split(tls);
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        loop {
            let Ok(len) = reader.read_u16().await else { return };
            let mut query = vec![0; usize::from(len)];
            if reader.read_exact(&mut query).await.is_err() {
                return;
            }
            let silent = *behaviour.lock() == Behaviour::Silent;
            let Some(reply) = reply(&query, &asked).filter(|_| !silent) else {
                continue;
            };
            let writer = Arc::clone(&writer);
            tokio::spawn(async move {
                let mut writer = writer.lock().await;
                let len = u16::try_from(reply.len()).unwrap();
                let _ = writer.write_u16(len).await;
                let _ = writer.write_all(&reply).await;
            });
        }
    }

    async fn serve_doh(
        tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        asked: Arc<Mutex<Vec<Asked>>>,
        behaviour: Arc<Mutex<Behaviour>>,
    ) {
        let Ok(mut connection) = h2::server::handshake(tls).await else {
            return;
        };
        while let Some(Ok((request, mut respond))) = connection.accept().await {
            let asked = Arc::clone(&asked);
            let behaviour = *behaviour.lock();
            tokio::spawn(async move {
                let mut body = request.into_body();
                let mut query = Vec::new();
                while let Some(Ok(chunk)) = body.data().await {
                    let _ = body.flow_control().release_capacity(chunk.len());
                    query.extend_from_slice(&chunk);
                }
                let Some(reply) = reply(&query, &asked) else {
                    // Never answered: the stream stays open.
                    std::future::pending::<()>().await;
                    return;
                };
                let (status, body) = match behaviour {
                    Behaviour::Silent => std::future::pending().await,
                    Behaviour::Answer => (200, reply),
                    Behaviour::Unavailable => (503, "x".repeat(300).into_bytes()),
                };
                let response = http::Response::builder()
                    .status(status)
                    .header("content-type", "application/dns-message")
                    .header("content-length", body.len())
                    .body(())
                    .unwrap();
                if let Ok(mut send) = respond.send_response(response, false) {
                    let _ = send.send_data(bytes::Bytes::from(body), true);
                }
            });
        }
    }

    /// a.test has an IPv4 and an IPv6 address, nx.test does not exist, fail.test is a
    /// SERVFAIL, empty.test exists without addresses, garbage.test gets three bytes that are
    /// no DNS message, once.test is a SERVFAIL the first time and then gets no answer; any
    /// other name does not exist either. `None` is no answer at all: for a name
    /// starting with "slow", for the AAAA query of mixed.test (whose A query is a SERVFAIL)
    /// and half.test (whose A query has no records), and for the A query of mixed2.test
    /// (whose AAAA query is a SERVFAIL). alias.test and toslow.test are answered with an alias
    /// only, to a.test and slow.test.
    fn reply(query: &[u8], asked: &Mutex<Vec<Asked>>) -> Option<Vec<u8>> {
        let size = query.len();
        let request = Message::from_vec(query).ok()?;
        let query = request.queries.first()?.clone();
        let name = query.name().to_ascii();
        let name = name.trim_end_matches('.').to_string();
        let padded = request
            .edns
            .as_ref()
            .is_some_and(|edns| edns.option(EdnsCode::Padding).is_some());
        let times = {
            let mut asked = asked.lock();
            asked.push(Asked {
                name: name.clone(),
                size,
                padded,
            });
            asked.iter().filter(|asked| asked.name == name).count()
        };
        let mut response = Message::response(request.metadata.id, request.metadata.op_code);
        response.metadata.recursion_available = true;
        response.add_query(query.clone());
        let kind = query.query_type();
        match (name.as_str(), kind) {
            (slow, _) if slow.starts_with("slow") => return None,
            ("v4.test", RecordType::AAAA) | ("v6.test", RecordType::A) => return None,
            ("v4.test" | "v6.test", _) => {
                let data = match kind {
                    RecordType::A => RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
                    _ => RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
                };
                response.add_answer(Record::from_rdata(query.name().clone(), 60, data));
            }
            ("mixed.test" | "half.test", RecordType::AAAA) | ("mixed2.test", RecordType::A) => return None,
            ("mixed.test" | "mixed2.test", _) => response.metadata.response_code = ResponseCode::ServFail,
            ("half.test" | "empty.test", _) => {}
            ("garbage.test", _) => return Some(vec![1, 2, 3]),
            ("once.test", _) if times > 2 => return None,
            ("once.test", _) => response.metadata.response_code = ResponseCode::ServFail,
            ("a.test", _) => {
                let data = match query.query_type() {
                    RecordType::A => RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
                    RecordType::AAAA => RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
                    _ => return response.to_vec().ok(),
                };
                response.add_answer(Record::from_rdata(query.name().clone(), 60, data));
            }
            ("fail.test", _) => response.metadata.response_code = ResponseCode::ServFail,
            (alias @ ("alias.test" | "toslow.test"), _) => {
                let target = if alias == "alias.test" { "a.test." } else { "slow.test." };
                let target = hickory_resolver::proto::rr::Name::from_ascii(target).unwrap();
                let data = RData::CNAME(hickory_resolver::proto::rr::rdata::CNAME(target));
                response.add_answer(Record::from_rdata(query.name().clone(), 60, data));
            }
            _ => response.metadata.response_code = ResponseCode::NXDomain,
        }
        response.to_vec().ok()
    }

    /// A resolver that answers every name with one address, or fails; records what it was
    /// asked.
    struct Fake {
        ip: Mutex<IpAddr>,
        fail: AtomicBool,
        asked: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(ip: IpAddr) -> Arc<Fake> {
            Arc::new(Fake {
                ip: Mutex::new(ip),
                fail: AtomicBool::new(false),
                asked: Mutex::default(),
            })
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().clone()
        }
    }

    impl Resolver for Fake {
        fn resolve(&self, name: &Name, _purpose: Purpose) -> Resolving {
            self.asked.lock().push(name.as_str().to_string());
            let answer = if self.fail.load(Ordering::SeqCst) {
                Err(ResolveError::NotFound)
            } else {
                Ok(Answer {
                    addrs: vec![SocketAddr::new(*self.ip.lock(), 0)],
                    valid_until: None,
                    source: Source::System,
                    cached: false,
                })
            };
            Box::pin(async move { answer })
        }

        fn flush(&self) {}
    }

    const SYSTEM_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

    /// The settings for `server`, trusting its CA, with a short timeout and no retries.
    fn remote(port: u16, ca: &[u8], doh: bool, bootstrap: &[IpAddr], fallback: Fallback) -> Remote {
        Remote {
            timeout: Duration::from_millis(500),
            retries: 0,
            server: Some(Server {
                name: "dns.test".to_string(),
                port,
                path: doh.then(|| "/dns-query".to_string()),
                bootstrap: bootstrap.to_vec(),
                fallback,
            }),
            test_roots: vec![ca.to_vec()],
            ..Remote::default()
        }
    }

    const LOOPBACK: &[IpAddr] = &[IpAddr::V4(Ipv4Addr::LOCALHOST)];

    /// `remote` with a fake system resolver behind it, and no probe until `probe_every`.
    fn secure(remote: &Remote, doh: bool, probe_every: Duration) -> (Secure, Arc<Fake>) {
        let fallback = Fake::new(SYSTEM_IP);
        let secure = Secure::with(
            remote,
            doh,
            fallback.clone(),
            Fake::new(SYSTEM_IP),
            probe_every,
            None,
            false,
        )
        .unwrap();
        (secure, fallback)
    }

    fn ips(answer: &Answer) -> Vec<IpAddr> {
        answer.addrs.iter().map(SocketAddr::ip).collect()
    }

    #[tokio::test]
    async fn doh_and_dot_answer() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(
                ips(&answer),
                ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()],
                "doh {doh}"
            );
            assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
            assert!(answer.valid_until.is_some());
            assert!(server.asked().iter().any(|name| name == "a.test"));
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
    }

    /// Every query is padded to a multiple of 128 bytes (RFC 8467 section 4.1), so its size
    /// tells the name's length only to the nearest block. The edge name is 128 bytes with an
    /// empty padding option, and one byte more needs the next block; the long one is over 128
    /// bytes unpadded. The alias is asked twice, for itself and for its target.
    #[tokio::test]
    async fn doh_and_dot_queries_are_padded_to_a_multiple_of_128_bytes() {
        let edge = format!("{}.{}.test", "x".repeat(63), "y".repeat(26));
        let over = format!("{}.{}.test", "x".repeat(63), "y".repeat(27));
        let long = format!("{0}.{0}.{0}.test", "z".repeat(63));
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, _) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off),
                doh,
                PROBE_EVERY,
            );
            let names = [
                ("a.test", 128),
                (edge.as_str(), 128),
                (over.as_str(), 256),
                (long.as_str(), 256),
            ];
            for (name, size) in names {
                let _ = lookup(&dns, name, Purpose::Page).await;
                let asked: Vec<Asked> = server.asked.lock().iter().filter(|a| a.name == name).cloned().collect();
                assert_eq!(asked.len(), 2, "doh {doh} {name}: {asked:?}");
                assert!(
                    asked.iter().all(|a| a.padded && a.size == size),
                    "doh {doh} {name}: {asked:?}"
                );
            }
            lookup(&dns, "alias.test", Purpose::Page).await.unwrap();
            let asked = server.asked.lock().clone();
            assert!(asked.iter().any(|a| a.name == "alias.test"), "doh {doh}");
            assert!(
                asked.iter().all(|a| a.padded && a.size % 128 == 0),
                "doh {doh}: {asked:?}"
            );
        }
    }

    /// A server that answers with the alias only is asked for its target over the same
    /// connection. A target that then gets no answer is a timeout, not an outage: the server
    /// answered the alias.
    #[tokio::test]
    async fn an_alias_without_its_addresses_is_followed() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            let answer = lookup(&dns, "alias.test", Purpose::Page).await.unwrap();
            assert_eq!(
                ips(&answer),
                ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()],
                "doh {doh}"
            );
            assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });

            assert_eq!(
                lookup(&dns, "toslow.test", Purpose::Page).await,
                Err(ResolveError::Timeout)
            );
            assert!(dns.inner.outage.lock().is_none(), "doh {doh}");
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
    }

    /// An answer is never an outage, whatever it says: a filtering server may block a name
    /// that way.
    #[tokio::test]
    async fn an_error_answer_does_not_fall_back() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            assert_eq!(
                lookup(&dns, "nx.test", Purpose::Page).await,
                Err(ResolveError::NotFound)
            );
            let failed = lookup(&dns, "fail.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if e.contains("Server Failure")),
                "doh {doh}: {failed:?}"
            );
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            // Not an outage either: the next lookup asks the server again.
            lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        }
    }

    /// A certificate the trust store does not accept, or one for another name: it fails, and
    /// never falls back. The certificate is checked against the server's name, not the
    /// address it is reached at.
    #[tokio::test]
    async fn a_rejected_certificate_does_not_fall_back() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (stranger, _) = certificates(&["dns.test"], doh);
            let for_the_ip = serve(doh, &["127.0.0.1"], Behaviour::Answer).await;
            for (port, ca) in [(server.port, &stranger), (for_the_ip.port, &for_the_ip.ca)] {
                let (dns, fallback) = secure(&remote(port, ca, doh, LOOPBACK, Fallback::Silent), doh, PROBE_EVERY);
                let failed = lookup(&dns, "a.test", Purpose::Page).await;
                assert!(
                    matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
                    "doh {doh}: {failed:?}"
                );
                assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            }
            assert!(server.asked().is_empty() && for_the_ip.asked().is_empty());
        }
    }

    /// A server that takes the query and never answers, and a port nothing listens on: with
    /// `silent` the system resolver answers, with `off` the lookup fails.
    #[tokio::test]
    async fn an_unreachable_server_falls_back_only_with_silent() {
        for doh in [true, false] {
            let silent = serve(doh, &["dns.test"], Behaviour::Silent).await;
            // Bound but not listening: it refuses connections, and no other test can take it.
            let closed = tokio::net::TcpSocket::new_v4().unwrap();
            closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let closed_port = closed.local_addr().unwrap().port();
            for (port, what) in [(silent.port, "silent"), (closed_port, "closed")] {
                let (dns, fallback) = secure(
                    &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Silent),
                    doh,
                    PROBE_EVERY,
                );
                let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
                assert_eq!(answer.source, Source::System, "doh {doh}, {what}");
                assert_eq!(ips(&answer), [SYSTEM_IP]);
                assert_eq!(fallback.asked(), ["a.test"]);

                let (dns, fallback) = secure(
                    &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Off),
                    doh,
                    PROBE_EVERY,
                );
                let failed = lookup(&dns, "a.test", Purpose::Page).await;
                assert!(
                    matches!(failed, Err(ResolveError::Timeout | ResolveError::Upstream(_))),
                    "doh {doh}, {what}: {failed:?}"
                );
                assert!(fallback.asked().is_empty());
            }
        }
    }

    /// A DoH error status is an answer from the server, not an outage. Its body is the
    /// server's text: kept, cut short.
    #[tokio::test]
    async fn a_doh_error_status_does_not_fall_back() {
        let server = serve(true, &["dns.test"], Behaviour::Unavailable).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
            true,
            PROBE_EVERY,
        );
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        let want = format!("the DoH server answered 503 Service Unavailable: {}", "x".repeat(200));
        assert_eq!(failed, Err(ResolveError::Upstream(want)));
        assert!(fallback.asked().is_empty());
    }

    /// Two addresses, a rejected certificate at one and no answer at the other: hickory makes a
    /// timeout of that, but it is a certificate failure, not an outage.
    #[tokio::test]
    async fn a_rejected_certificate_next_to_a_silent_server_is_still_a_certificate_failure() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            let bad = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
            let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            // Only the silent one's CA is trusted.
            let (dns, fallback) = secure(
                &remote(bad.port, &silent.ca, doh, &both, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
                "doh {doh}: {failed:?}"
            );
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
    }

    /// During an outage a lookup does not wait for the server; after `probe_every` one lookup
    /// tries it again, and its answer ends the outage.
    #[tokio::test]
    async fn an_outage_does_not_wait_and_ends_at_the_first_answer() {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let probe_every = Duration::from_millis(800);
        let (dns, _) = secure(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            probe_every,
        );
        let first = lookup(&dns, "a.test", Purpose::Page).await;
        assert_eq!(first, Err(ResolveError::Timeout));
        let asked = server.asked().len();

        let started = Instant::now();
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        // Asking the server would take the 500ms timeout.
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(server.asked().len(), asked, "asked during the outage");

        server.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // This one goes to the fallback, and tries the server on the side.
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        let mut answer = Err(ResolveError::Timeout);
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = lookup(&dns, "a.test", Purpose::Page).await;
            if answer.is_ok() {
                break;
            }
        }
        assert_eq!(answer.map(|a| a.source), Ok(Source::Dot));
    }

    /// No bootstrap address, and the server's name does not resolve when the resolver is
    /// built: it is built anyway, the lookup is an outage, and it works once the name
    /// resolves.
    #[tokio::test]
    async fn a_server_name_that_does_not_resolve_yet_is_an_outage() {
        let server = serve(true, &["dns.test"], Behaviour::Answer).await;
        let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
        bootstrap.fail.store(true, Ordering::SeqCst);
        let fallback = Fake::new(SYSTEM_IP);
        let dns = Secure::with(
            &remote(server.port, &server.ca, true, &[], Fallback::Silent),
            true,
            fallback.clone(),
            bootstrap.clone(),
            Duration::ZERO,
            None,
            false,
        )
        .unwrap();
        assert!(bootstrap.asked().is_empty(), "looked up at build time");
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
        assert_eq!(bootstrap.asked(), ["dns.test"]);

        bootstrap.fail.store(false, Ordering::SeqCst);
        let mut answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        for _ in 0..50 {
            if answer.source == Source::Doh {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        }
        assert_eq!(answer.source, Source::Doh);
        assert!(server.asked().iter().any(|name| name == "a.test"));
    }

    /// The hosts file answers during an outage too.
    #[tokio::test]
    async fn the_hosts_file_answers_during_an_outage() {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let mut remote = remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off);
        remote.hosts = Some(b"192.0.2.50 h.test\n".to_vec());
        let (dns, _) = secure(&remote, false, PROBE_EVERY);
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        let answer = lookup(&dns, "h.test", Purpose::Page).await.unwrap();
        assert_eq!(
            (answer.source, ips(&answer)),
            (Source::Hosts, vec!["192.0.2.50".parse().unwrap()])
        );
    }

    /// Without a bootstrap address the server's name is looked up again after an outage, and
    /// after every probe that finds none: the address it had may be what stopped working.
    #[tokio::test]
    async fn the_server_name_is_looked_up_again_after_an_outage() {
        let server = serve(false, &["dns.test"], Behaviour::Answer).await;
        // Nothing answers DNS there.
        let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        let dns = Secure::with(
            &remote(server.port, &server.ca, false, &[], Fallback::Off),
            false,
            Fake::new(SYSTEM_IP),
            bootstrap.clone(),
            Duration::ZERO,
            None,
            false,
        )
        .unwrap();
        assert!(lookup(&dns, "a.test", Purpose::Page).await.is_err());
        // A probe that still gets nowhere.
        for _ in 0..100 {
            if bootstrap.asked().len() >= 2 {
                break;
            }
            let _ = lookup(&dns, "a.test", Purpose::Page).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        *bootstrap.ip.lock() = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut answer = lookup(&dns, "a.test", Purpose::Page).await;
        for _ in 0..100 {
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = lookup(&dns, "a.test", Purpose::Page).await;
        }
        assert_eq!(answer.map(|a| a.source), Ok(Source::Dot));
        assert!(bootstrap.asked().len() >= 3, "{:?}", bootstrap.asked());
    }

    /// A listener on 127.0.0.1 and one on ::1, on the same port: a server has one port. `None`
    /// without IPv6 loopback.
    async fn both_loopbacks() -> Option<(TcpListener, TcpListener)> {
        for _ in 0..20 {
            let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = v4.local_addr().unwrap().port();
            match TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
                Ok(v6) => return Some((v4, v6)),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(e) => {
                    eprintln!("skipped: no IPv6 loopback ({e})");
                    return None;
                }
            }
        }
        panic!("no port free on both loopback addresses");
    }

    /// A name the server is slow on, while it answers the rest: a timeout for that name, not
    /// an outage for every name.
    #[tokio::test]
    async fn one_slow_name_is_not_an_outage() {
        // Answered with addresses, without, and with one query answered at once and the other
        // never: that one answer counts from when it came in.
        for other in ["a.test", "empty.test", "half.test"] {
            for doh in [true, false] {
                let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
                let (dns, fallback) = secure(
                    &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                    doh,
                    PROBE_EVERY,
                );
                let dns = Arc::new(dns);
                let slow = tokio::spawn({
                    let dns = Arc::clone(&dns);
                    async move { lookup(&*dns, "slow.test", Purpose::Page).await }
                });
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = lookup(&*dns, other, Purpose::Page).await;
                assert_eq!(slow.await.unwrap(), Err(ResolveError::Timeout), "{other}, doh {doh}");
                let answer = lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
                assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
                assert!(fallback.asked().is_empty(), "{other}: {:?}", fallback.asked());
            }
        }
    }

    /// A reply that is no DNS message is no answer: it does not show the server is there for
    /// a name that gets nothing.
    #[tokio::test]
    async fn a_reply_that_is_no_answer_does_not_keep_a_slow_name_from_an_outage() {
        let server = serve(true, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
            true,
            PROBE_EVERY,
        );
        let dns = Arc::new(dns);
        let slow = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { lookup(&*dns, "slow.test", Purpose::Page).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let garbage = lookup(&*dns, "garbage.test", Purpose::Page).await;
        assert!(matches!(garbage, Err(ResolveError::Upstream(_))), "{garbage:?}");
        assert_eq!(slow.await.unwrap().map(|a| a.source), Ok(Source::System));
        assert_eq!(fallback.asked(), ["slow.test"]);
    }

    /// One query of a lookup answered, the other not: the server is there, so it is no
    /// outage, whichever of the two went unanswered.
    #[tokio::test]
    async fn one_query_answered_is_not_an_outage() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            for name in ["mixed.test", "mixed2.test", "half.test"] {
                let failed = lookup(&dns, name, Purpose::Page).await;
                assert!(failed.is_err(), "doh {doh}, {name}: {failed:?}");
            }
            assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
            lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        }
    }

    /// Any answer from the server ends an outage, an error included: the next lookup gets
    /// what the server says.
    #[tokio::test]
    async fn an_error_answer_ends_an_outage() {
        let server = serve(true, &["dns.test"], Behaviour::Silent).await;
        let probe_every = Duration::from_millis(1000);
        let (dns, _) = secure(
            &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Off),
            true,
            probe_every,
        );
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        server.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // The probe, with a name that does not exist.
        assert_eq!(lookup(&dns, "nx.test", Purpose::Page).await, Err(ResolveError::Timeout));
        // Well before the next probe would be due.
        let mut answer = Err(ResolveError::Timeout);
        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = lookup(&dns, "a.test", Purpose::Page).await;
            if answer.is_ok() {
                break;
            }
        }
        assert_eq!(answer.map(|a| a.source), Ok(Source::Doh));
    }

    /// An answer is an answer, even when another address of the server presented a
    /// certificate that was rejected on the way.
    #[tokio::test]
    async fn an_answer_next_to_a_rejected_certificate_is_used() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            let good = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
            // Its CA is not trusted.
            let _bad = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            let (dns, _) = secure(
                &remote(good.port, &good.ca, doh, &both, Fallback::Off),
                doh,
                PROBE_EVERY,
            );
            for _ in 0..6 {
                let answer = lookup(&dns, "a.test", Purpose::Page).await;
                assert!(answer.is_ok(), "doh {doh}: {answer:?}");
            }
        }
    }

    /// An outage is logged when it starts, not for each lookup in it.
    #[tokio::test]
    async fn an_outage_is_logged_once() {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
        );
        // At once, so all five find the server unreachable.
        let dns = Arc::new(dns);
        let lookups: Vec<_> = (0..5)
            .map(|_| {
                let dns = Arc::clone(&dns);
                tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
            })
            .collect();
        for lookup in lookups {
            assert_eq!(lookup.await.unwrap(), Err(ResolveError::Timeout));
        }
        assert_eq!(lookup(&*dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 1);
    }

    /// A system resolver that takes `delay` to say a name does not resolve.
    struct SlowFailing {
        delay: Duration,
        asked: AtomicUsize,
    }

    impl Resolver for SlowFailing {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Err(ResolveError::Timeout)
            })
        }

        fn flush(&self) {}
    }

    /// Lookups that come in together while the server's name does not resolve wait for one
    /// lookup of the name, not each for one of their own.
    #[tokio::test]
    async fn lookups_at_once_share_the_failed_server_name_lookup() {
        for fallback in [Fallback::Off, Fallback::Silent] {
            let bootstrap = Arc::new(SlowFailing {
                delay: Duration::from_millis(300),
                asked: AtomicUsize::new(0),
            });
            let (ca, _) = certificates(&["dns.test"], true);
            let dns = Arc::new(
                Secure::with(
                    &remote(1, &ca, true, &[], fallback),
                    true,
                    Fake::new(SYSTEM_IP),
                    bootstrap.clone(),
                    PROBE_EVERY,
                    None,
                    false,
                )
                .unwrap(),
            );
            let started = Instant::now();
            let lookups: Vec<_> = (0..10)
                .map(|i| {
                    let dns = Arc::clone(&dns);
                    tokio::spawn(async move { lookup(&*dns, &format!("n{i}.test"), Purpose::Page).await })
                })
                .collect();
            for lookup in lookups {
                let answer = lookup.await.unwrap();
                assert_eq!(answer.is_ok(), fallback == Fallback::Silent, "{fallback:?}: {answer:?}");
            }
            assert!(
                started.elapsed() < Duration::from_millis(900),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(bootstrap.asked.load(Ordering::SeqCst), 1, "{fallback:?}");
        }
    }

    /// An error answer is the server's answer, even when another address of the server
    /// presented a certificate that was rejected on the way.
    #[tokio::test]
    async fn an_error_answer_next_to_a_rejected_certificate_is_the_answer() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            let good = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
            // Its CA is not trusted.
            let _bad = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            let (dns, _) = secure(
                &remote(good.port, &good.ca, doh, &both, Fallback::Off),
                doh,
                PROBE_EVERY,
            );
            for _ in 0..3 {
                let missing = lookup(&dns, "nx.test", Purpose::Page).await;
                assert_eq!(missing, Err(ResolveError::NotFound), "doh {doh}");
                let empty = lookup(&dns, "empty.test", Purpose::Page).await;
                assert_eq!(empty, Err(ResolveError::NoAddresses), "doh {doh}");
                let failed = lookup(&dns, "fail.test", Purpose::Page).await;
                assert!(
                    matches!(&failed, Err(ResolveError::Upstream(e)) if !e.contains("certificate")),
                    "doh {doh}: {failed:?}"
                );
            }
        }
    }

    /// The same name asked again while the first lookup of it waits shares its try, and its
    /// verdict: a rejected certificate next to a silent address stays a certificate failure.
    #[tokio::test]
    async fn a_name_asked_again_while_it_is_asked_gets_the_certificate_failure() {
        for doh in [true, false] {
            for fallback_mode in [Fallback::Silent, Fallback::Off] {
                let Some((v4, v6)) = both_loopbacks().await else { return };
                // Its CA is not trusted.
                let bad = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
                let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
                let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
                let (dns, fallback) = secure(
                    &remote(bad.port, &silent.ca, doh, &both, fallback_mode),
                    doh,
                    PROBE_EVERY,
                );
                let dns = Arc::new(dns);
                let first = tokio::spawn({
                    let dns = Arc::clone(&dns);
                    async move { lookup(&*dns, "a.test", Purpose::Page).await }
                });
                tokio::time::sleep(Duration::from_millis(150)).await;
                let second = lookup(&*dns, "a.test", Purpose::Page).await;
                for (which, result) in [("first", first.await.unwrap()), ("second", second)] {
                    assert!(
                        matches!(&result, Err(ResolveError::Upstream(e)) if e.contains("certificate")),
                        "doh {doh}, {fallback_mode:?}, {which}: {result:?}"
                    );
                }
                assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
                assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
            }
        }
    }

    /// A slow name asked again after the server answered another name: the try it joins was
    /// sent before that answer, so it is no outage.
    #[tokio::test]
    async fn a_slow_name_asked_again_after_another_answer_is_not_an_outage() {
        for doh in [true, false] {
            for fallback_mode in [Fallback::Silent, Fallback::Off] {
                let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
                let (dns, fallback) = secure(
                    &remote(server.port, &server.ca, doh, LOOPBACK, fallback_mode),
                    doh,
                    PROBE_EVERY,
                );
                let dns = Arc::new(dns);
                let slow = || {
                    let dns = Arc::clone(&dns);
                    tokio::spawn(async move { lookup(&*dns, "slow.test", Purpose::Page).await })
                };
                let first = slow();
                tokio::time::sleep(Duration::from_millis(100)).await;
                lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                let second = slow();
                for result in [first.await.unwrap(), second.await.unwrap()] {
                    assert_eq!(result, Err(ResolveError::Timeout), "doh {doh}, {fallback_mode:?}");
                }
                let answer = lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
                assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
                assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
                assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
            }
        }
    }

    /// A system resolver that panics the first time it is asked.
    struct PanicsOnce {
        panicked: AtomicBool,
        then: Arc<Fake>,
    }

    impl Resolver for PanicsOnce {
        fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
            if !self.panicked.swap(true, Ordering::SeqCst) {
                panic!("the first lookup panics");
            }
            self.then.resolve(name, purpose)
        }

        fn flush(&self) {}
    }

    /// A lookup that takes the result of a shared try only after a newer outage began does
    /// not end that outage: the reply ended an outage when it came in, not when it is read.
    #[tokio::test]
    async fn an_answer_read_late_does_not_end_a_newer_outage() {
        let server = serve(false, &["dns.test"], Behaviour::Answer).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
        );
        let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
            panic!("a.test is a name")
        };
        // Starts the try, and is not polled again until the end.
        let mut late = Box::pin({
            let inner = Arc::clone(&dns.inner);
            let name = name.clone();
            async move { inner.resolve(&name, Purpose::Page).await }
        });
        assert!((&mut late).now_or_never().is_none());
        // Shares the try and drives it to the answer.
        let inner = Arc::clone(&dns.inner);
        let first = tokio::spawn(async move { inner.resolve(&name, Purpose::Page).await });
        assert_eq!(first.await.unwrap().map(|a| a.source), Ok(Source::Dot));

        server.set(Behaviour::Silent);
        assert_eq!(lookup(&dns, "b.test", Purpose::Page).await, Err(ResolveError::Timeout));
        assert!(dns.inner.outage.lock().is_some());

        assert_eq!(late.await.map(|a| a.source), Ok(Source::Dot));
        assert!(dns.inner.outage.lock().is_some(), "the late reader ended the outage");
    }

    /// A certificate rejected by the probe ends an outage: the lookups after it fail on the
    /// certificate instead of going to the system resolver.
    #[tokio::test]
    async fn a_rejected_certificate_ends_an_outage() {
        for doh in [true, false] {
            // Bound but not listening: connections are refused.
            let closed = tokio::net::TcpSocket::new_v4().unwrap();
            closed.set_reuseaddr(true).unwrap();
            closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let port = closed.local_addr().unwrap().port();
            let (trusted, _) = certificates(&["dns.test"], doh);
            let probe_every = Duration::from_millis(200);
            let (dns, fallback) = secure(
                &remote(port, &trusted, doh, LOOPBACK, Fallback::Silent),
                doh,
                probe_every,
            );
            let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::System, "doh {doh}");
            assert!(dns.inner.outage.lock().is_some());

            // The same port now has a server whose CA is not trusted.
            drop(closed);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
            let _stranger = serve_on(listener, doh, &["dns.test"], Behaviour::Answer);
            tokio::time::sleep(probe_every).await;
            // Falls back, and probes the server on the side.
            assert_eq!(
                lookup(&dns, "a.test", Purpose::Page).await.unwrap().source,
                Source::System
            );
            for _ in 0..50 {
                if dns.inner.outage.lock().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(dns.inner.outage.lock().is_none(), "doh {doh}: the outage did not end");
            let asked = fallback.asked().len();
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
                "doh {doh}: {failed:?}"
            );
            assert_eq!(fallback.asked().len(), asked);
        }
    }

    /// A try that panics costs that lookup, not every later lookup of the name.
    #[tokio::test]
    async fn a_try_that_panics_is_taken_off_the_list() {
        let server = serve(false, &["dns.test"], Behaviour::Answer).await;
        let bootstrap = Arc::new(PanicsOnce {
            panicked: AtomicBool::new(false),
            then: Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        });
        let dns = Secure::with(
            &remote(server.port, &server.ca, false, &[], Fallback::Off),
            false,
            Fake::new(SYSTEM_IP),
            bootstrap,
            PROBE_EVERY,
            None,
            false,
        )
        .unwrap();
        let first = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(
            matches!(&first, Err(ResolveError::Upstream(e)) if e.contains("the lookup stopped")),
            "{first:?}"
        );
        assert!(dns.inner.asking.lock().is_empty());
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::Dot);
    }

    /// A try still running when the runtime stops does not keep the resolver alive.
    #[test]
    fn a_try_cut_short_by_the_runtime_lets_the_resolver_go() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let inner = runtime.block_on(async {
            let server = serve(false, &["dns.test"], Behaviour::Silent).await;
            let (dns, _) = secure(
                &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
                false,
                PROBE_EVERY,
            );
            let inner = Arc::downgrade(&dns.inner);
            tokio::spawn(async move { lookup(&dns, "a.test", Purpose::Page).await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            inner
        });
        drop(runtime);
        assert_eq!(inner.strong_count(), 0);
    }

    /// An error answer that a retry then gets no answer for is still an answer: hickory
    /// returns the last error, a timeout, but the server was there.
    #[tokio::test]
    async fn an_error_answer_before_a_retry_times_out_is_not_an_outage() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent);
            remote.retries = 1;
            let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
            let failed = lookup(&dns, "once.test", Purpose::Page).await;
            assert!(failed.is_err(), "doh {doh}: {failed:?}");
            assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
            assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
        }
    }

    /// A SERVFAIL from one address of the server next to an address that is silent: hickory
    /// ranks the timeout above the SERVFAIL, but the server answered.
    #[tokio::test]
    async fn an_error_answer_next_to_a_silent_address_is_not_an_outage() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            let answering = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
            let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            let mut remote = remote(answering.port, &answering.ca, doh, &both, Fallback::Silent);
            remote.test_roots.push(silent.ca.clone());
            let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
            let failed = lookup(&dns, "fail.test", Purpose::Page).await;
            assert!(failed.is_err(), "doh {doh}: {failed:?}");
            assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
            assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
        }
    }

    /// One probe at a time: a probe that waits for its answer is not joined by another one
    /// for the next name.
    #[tokio::test]
    async fn one_probe_runs_at_a_time() {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            Duration::from_millis(50),
        );
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        for i in 0..6 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = lookup(&dns, &format!("p{i}.test"), Purpose::Page).await;
        }
        let probes: std::collections::BTreeSet<String> = server
            .asked()
            .into_iter()
            .filter(|name| name.starts_with('p'))
            .collect();
        assert_eq!(probes.len(), 1, "{probes:?}");
    }

    /// A probe that gets a reply that is no DNS message does not end the outage.
    #[tokio::test]
    async fn a_probe_with_a_reply_that_is_no_answer_does_not_end_the_outage() {
        let server = serve(true, &["dns.test"], Behaviour::Silent).await;
        let probe_every = Duration::from_millis(300);
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
            true,
            probe_every,
        );
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
        server.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // The probe.
        lookup(&dns, "garbage.test", Purpose::Page).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
        assert_eq!(fallback.asked(), ["a.test", "garbage.test", "a.test"]);
    }

    /// A probe answered with an error, whose retry then gets no answer: hickory returns the
    /// timeout, but the server answered, and that ends the outage.
    #[tokio::test]
    async fn a_probe_answered_with_an_error_before_a_silent_retry_ends_the_outage() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Silent).await;
            let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off);
            remote.retries = 1;
            let probe_every = Duration::from_millis(2500);
            let (dns, _) = secure(&remote, doh, probe_every);
            assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
            assert!(dns.inner.outage.lock().is_some());
            server.set(Behaviour::Answer);
            tokio::time::sleep(probe_every).await;
            // The probe: SERVFAIL for both queries at once, then each retry gets no answer.
            let _ = lookup(&dns, "once.test", Purpose::Page).await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let heard = dns.inner.answered.lock().is_some();
            let outage = dns.inner.outage.lock().is_some();
            assert!(heard, "doh {doh}: the probe was not answered");
            assert!(
                !outage,
                "doh {doh}: the server answered the probe, the outage is still on"
            );
        }
    }

    /// A probe answered with an error by one address while the other stays silent: hickory
    /// returns the timeout, but the server answered, and that ends the outage.
    #[tokio::test]
    async fn a_probe_answered_with_an_error_next_to_a_silent_address_ends_the_outage() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            let back = serve_on(v4, doh, &["dns.test"], Behaviour::Silent);
            let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            let mut remote = remote(back.port, &back.ca, doh, &both, Fallback::Silent);
            remote.test_roots.push(silent.ca.clone());
            let probe_every = Duration::from_millis(1500);
            let (dns, fallback) = secure(&remote, doh, probe_every);
            let first = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(first.source, Source::System);
            back.set(Behaviour::Answer);
            tokio::time::sleep(probe_every).await;
            let _ = lookup(&dns, "fail.test", Purpose::Page).await;
            tokio::time::sleep(Duration::from_millis(900)).await;
            let heard = dns.inner.answered.lock().is_some();
            let outage = dns.inner.outage.lock().is_some();
            let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
            assert_eq!(fallback.asked(), ["a.test", "fail.test"]);
            assert!(heard, "doh {doh}: the probe was not answered");
            assert!(
                !outage,
                "doh {doh}: the server answered the probe, the outage is still on"
            );
        }
    }

    /// A handshake signature that does not verify (the server has the certificate but not its
    /// key) next to a silent address: a certificate failure, not an outage.
    #[tokio::test]
    async fn a_bad_handshake_signature_next_to_a_silent_address_is_a_certificate_failure() {
        for doh in [true, false] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            // A valid chain for dns.test, served with another key.
            let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca_key = KeyPair::generate().unwrap();
            let ca = ca_params.self_signed(&ca_key).unwrap();
            let issuer = Issuer::new(ca_params, ca_key);
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec!["dns.test".to_string()])
                .unwrap()
                .signed_by(&key, &issuer)
                .unwrap();
            let other_key = KeyPair::generate().unwrap();
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let signing = provider
                .key_provider
                .load_private_key(PrivateKeyDer::Pkcs8(other_key.serialize_der().into()))
                .unwrap();
            let certified = rustls::sign::CertifiedKey::new(vec![cert.der().clone()], signing);
            let mut config = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(certified)));
            if doh {
                config.alpn_protocols = vec![b"h2".to_vec()];
            }
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let port = v4.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = v4.accept().await {
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let _ = acceptor.accept(tcp).await;
                    });
                }
            });
            let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
            let both = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
            let mut remote = remote(port, ca.der(), doh, &both, Fallback::Silent);
            remote.test_roots.push(silent.ca.clone());
            let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
                "doh {doh}: {failed:?}"
            );
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
    }

    /// Puts each question on a list and answers it with what the test sends.
    #[derive(Default)]
    struct Asker {
        asked: Mutex<Vec<FallbackQuestion>>,
        answers: Mutex<Vec<FallbackReply>>,
        /// Answers each question before `ask` returns.
        at_once: Mutex<Option<FallbackAnswer>>,
        /// How often the resolver said it stopped waiting.
        withdrawn: std::sync::atomic::AtomicUsize,
    }

    impl Asker {
        fn asked(&self) -> Vec<FallbackQuestion> {
            self.asked.lock().clone()
        }

        /// Answers the oldest question still open.
        fn answer(&self, answer: FallbackAnswer) {
            let reply = self.answers.lock().remove(0);
            reply.answer(answer);
        }

        /// Whether the oldest question still open is still waited for.
        fn wanted(&self) -> bool {
            self.answers.lock().first().is_some_and(FallbackReply::wanted)
        }
    }

    impl AskFallback for Asker {
        fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
            self.asked.lock().push(question);
            let at_once = *self.at_once.lock();
            match at_once {
                Some(answer) => reply.answer(answer),
                None => self.answers.lock().push(reply),
            }
        }

        fn withdrawn(&self) {
            self.withdrawn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `remote` in `ask` mode with `asker`, a fake system resolver behind it, and no probe
    /// until `probe_every`.
    fn asking(remote: &Remote, doh: bool, probe_every: Duration, proxy: bool) -> (Secure, Arc<Fake>, Arc<Asker>) {
        let fallback = Fake::new(SYSTEM_IP);
        let asker = Arc::new(Asker::default());
        let mut remote = remote.clone();
        if let Some(server) = remote.server.as_mut() {
            server.fallback = Fallback::Ask;
        }
        let secure = Secure::with(
            &remote,
            doh,
            fallback.clone(),
            Fake::new(SYSTEM_IP),
            probe_every,
            Some(asker.clone()),
            proxy,
        )
        .unwrap();
        (secure, fallback, asker)
    }

    /// A port nothing listens on: it refuses connections, and no other test can take it.
    fn closed_port() -> (tokio::net::TcpSocket, u16) {
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let port = closed.local_addr().unwrap().port();
        (closed, port)
    }

    /// `ask`, a server that does not answer and one that refuses the connection: the lookup
    /// fails at once with `FallbackPending` and nothing goes to the system resolver. The
    /// lookups that come in while the question is open, of that name or another, fail the same
    /// way and ask nothing new.
    #[tokio::test]
    async fn ask_fails_at_once_and_asks_once_per_outage() {
        for doh in [true, false] {
            let silent = serve(doh, &["dns.test"], Behaviour::Silent).await;
            let (_closed, closed_port) = closed_port();
            for (port, what) in [(silent.port, "silent"), (closed_port, "closed")] {
                let (dns, fallback, asker) = asking(
                    &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Off),
                    doh,
                    PROBE_EVERY,
                    false,
                );
                let first = lookup(&dns, "a.test", Purpose::Page).await;
                assert_eq!(first, Err(ResolveError::FallbackPending), "doh {doh}, {what}");
                let started = Instant::now();
                for host in ["a.test", "b.test"] {
                    assert_eq!(
                        lookup(&dns, host, Purpose::Page).await,
                        Err(ResolveError::FallbackPending),
                        "doh {doh}, {what}, {host}"
                    );
                }
                assert!(
                    started.elapsed() < Duration::from_millis(400),
                    "{:?}",
                    started.elapsed()
                );
                assert_eq!(
                    asker.asked(),
                    [FallbackQuestion {
                        server: "dns.test".to_string(),
                        host: "a.test".to_string(),
                        reason: FallbackReason::Unreachable,
                        proxy: false,
                    }],
                    "doh {doh}, {what}"
                );
                assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            }
        }
    }

    /// Allowed until the server is back: every name goes to the system resolver, without
    /// another question.
    #[tokio::test]
    async fn until_recovered_lets_every_name_go_to_the_system_resolver() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], true);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, true, LOOPBACK, Fallback::Off),
            true,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::UntilRecovered);
        for host in ["a.test", "b.test"] {
            let answer = lookup(&dns, host, Purpose::Page).await.unwrap();
            assert_eq!(
                (answer.source, ips(&answer)),
                (Source::System, vec![SYSTEM_IP]),
                "{host}"
            );
        }
        assert_eq!(fallback.asked(), ["a.test", "b.test"]);
        assert_eq!(asker.asked().len(), 1);
    }

    /// Allowed for one name: that name goes to the system resolver, another asks again, and
    /// fails with `FallbackPending` while that question is open.
    #[tokio::test]
    async fn this_name_lets_that_name_through_and_another_asks_again() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::ThisName);
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
            Ok(Source::System)
        );
        assert_eq!(
            lookup(&dns, "b.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        assert_eq!(
            lookup(&dns, "c.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
        assert_eq!(hosts, ["a.test", "b.test"]);
        assert_eq!(fallback.asked(), ["a.test"]);
        // c.test waited behind b.test: it is asked about next.
        asker.answer(FallbackAnswer::ThisName);
        let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
        assert_eq!(hosts, ["a.test", "b.test", "c.test"]);
        assert!(asker.asked().iter().all(|q| q.reason == FallbackReason::Unreachable));
    }

    /// Denied: the lookups of the outage fail as with `off`, and nothing is asked again.
    #[tokio::test]
    async fn deny_fails_the_rest_of_the_outage_without_asking_again() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], true);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, true, LOOPBACK, Fallback::Off),
            true,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::Deny);
        for host in ["a.test", "b.test"] {
            let failed = lookup(&dns, host, Purpose::Page).await;
            assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{host}: {failed:?}");
        }
        assert_eq!(asker.asked().len(), 1);
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }

    /// Lets `server` answer again and waits until a lookup through `dns` gets its answer.
    async fn recover(server: &TestServer, dns: &Secure, probe_every: Duration) {
        server.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // This one is the probe; the server's answer to it ends the outage.
        let _ = lookup(dns, "a.test", Purpose::Page).await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let answer = lookup(dns, "a.test", Purpose::Page).await;
            if answer.is_ok_and(|answer| answer.source != Source::System) {
                return;
            }
        }
        panic!("the server did not come back");
    }

    /// The server answers again: what the user said is forgotten, a question still open is
    /// dropped, and the next outage asks again.
    #[tokio::test]
    async fn an_answer_from_the_server_forgets_the_consent() {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let probe_every = Duration::from_millis(600);
        let (dns, fallback, asker) = asking(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            probe_every,
            false,
        );
        // Left open: dropped when the server answers.
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        recover(&server, &dns, probe_every).await;
        assert!(!asker.wanted(), "the open question was not dropped");
        // Said once, so the asker can take the question away without waiting for the next.
        assert_eq!(asker.withdrawn.load(std::sync::atomic::Ordering::Relaxed), 1);

        server.set(Behaviour::Silent);
        assert_eq!(
            lookup(&dns, "b.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        assert_eq!(asker.asked().len(), 2);
        asker.answers.lock().remove(0);
        asker.answer(FallbackAnswer::UntilRecovered);
        assert_eq!(
            lookup(&dns, "b.test", Purpose::Page).await.map(|a| a.source),
            Ok(Source::System)
        );
        recover(&server, &dns, probe_every).await;

        server.set(Behaviour::Silent);
        assert_eq!(
            lookup(&dns, "c.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending),
            "the allow outlived the outage"
        );
        assert_eq!(asker.asked().len(), 3);
        let asked = fallback.asked();
        assert_eq!(asked.first().map(String::as_str), Some("b.test"));
        assert!(!asked.iter().any(|name| name == "c.test"), "{asked:?}");
    }

    /// A rejected certificate asks, with its own reason; once allowed, the system resolver
    /// answers.
    #[tokio::test]
    async fn a_rejected_certificate_asks_with_ask() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (stranger, _) = certificates(&["dns.test"], doh);
            let (dns, fallback, asker) = asking(
                &remote(server.port, &stranger, doh, LOOPBACK, Fallback::Off),
                doh,
                PROBE_EVERY,
                false,
            );
            assert_eq!(
                lookup(&dns, "a.test", Purpose::Page).await,
                Err(ResolveError::FallbackPending),
                "doh {doh}"
            );
            let reasons: Vec<FallbackReason> = asker.asked().into_iter().map(|q| q.reason).collect();
            assert_eq!(reasons, [FallbackReason::CertificateRejected], "doh {doh}");
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            asker.answer(FallbackAnswer::UntilRecovered);
            assert_eq!(
                lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
                Ok(Source::System)
            );
            assert!(server.asked().is_empty());
        }
    }

    /// An answer with an error is the answer with `ask` too: nothing is asked.
    #[tokio::test]
    async fn an_error_answer_asks_nothing() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback, asker) = asking(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off),
                doh,
                PROBE_EVERY,
                false,
            );
            assert_eq!(
                lookup(&dns, "nx.test", Purpose::Page).await,
                Err(ResolveError::NotFound)
            );
            let failed = lookup(&dns, "fail.test", Purpose::Page).await;
            assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
            assert!(asker.asked().is_empty(), "{:?}", asker.asked());
            assert!(fallback.asked().is_empty());
        }
    }

    /// `ask` with no one to ask fails as `off` does.
    #[tokio::test]
    async fn ask_without_an_asker_fails_like_off() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], true);
        let fallback = Fake::new(SYSTEM_IP);
        let dns = Secure::with(
            &remote(port, &ca, true, LOOPBACK, Fallback::Ask),
            true,
            fallback.clone(),
            Fake::new(SYSTEM_IP),
            PROBE_EVERY,
            None,
            false,
        )
        .unwrap();
        for _ in 0..2 {
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
        }
        assert!(fallback.asked().is_empty());
    }

    /// One family answers with an address and the other gets no answer: the address is the
    /// answer. The timeout is per query, so the silent one does not take the other with it.
    #[tokio::test]
    async fn one_family_answering_is_the_answer() {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            for retries in [0usize, 1] {
                let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off);
                remote.retries = retries;
                let (dns, _) = secure(&remote, doh, PROBE_EVERY);
                for (name, ip) in [
                    ("v4.test", IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                    ("v6.test", IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
                ] {
                    let got = lookup(&dns, name, Purpose::Page).await;
                    let ips: Vec<IpAddr> = got.iter().flat_map(|a| a.addrs.iter().map(|s| s.ip())).collect();
                    assert_eq!(ips, [ip], "doh {doh} retries {retries} {name}: {got:?}");
                }
            }
        }
    }

    /// A server that takes the connection and never finishes the TLS handshake, and one that
    /// never takes it off the listen queue: the try ends at `timeout`, not at hickory's 5 s
    /// for a connection, and that is an outage that asks. A navigation waits 5 s for its
    /// lookup, so a try that took longer would fail it on that instead.
    #[tokio::test]
    async fn a_server_that_never_finishes_the_handshake_is_an_outage_within_the_timeout() {
        for accepting in [true, false] {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            // Kept open, unaccepted, for the whole test.
            let mut _unaccepted = None;
            if accepting {
                std::thread::spawn(move || {
                    let mut held = Vec::new();
                    for stream in listener.incoming() {
                        let Ok(stream) = stream else { return };
                        held.push(stream);
                    }
                });
            } else {
                _unaccepted = Some(listener);
            }
            let (ca, _) = certificates(&["dns.test"], true);
            let (dns, fallback, asker) = asking(
                &remote(port, &ca, true, LOOPBACK, Fallback::Off),
                true,
                PROBE_EVERY,
                false,
            );
            let started = Instant::now();
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert_eq!(failed, Err(ResolveError::FallbackPending), "accepting {accepting}");
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "accepting {accepting}: {:?}",
                started.elapsed()
            );
            let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
            assert_eq!(hosts, ["a.test"]);
            assert!(fallback.asked().is_empty());
        }
    }

    /// A resolver that was replaced, by a settings change say, no longer waits for its
    /// answer, and an answer that comes anyway changes nothing.
    #[tokio::test]
    async fn a_dropped_resolver_no_longer_wants_its_answer() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], true);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, true, LOOPBACK, Fallback::Off),
            true,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        assert!(asker.wanted());
        drop(dns);
        assert!(!asker.wanted(), "the question of a dropped resolver is still wanted");
        // The reply it keeps does not keep the asker.
        assert_eq!(Arc::strong_count(&asker), 1);
        asker.answer(FallbackAnswer::UntilRecovered);
        assert!(fallback.asked().is_empty());
    }

    /// The answer is taken before `answer` returns: a lookup made right after it goes to the
    /// system's resolver, without waiting for a task to run. The engine loads the tabs that
    /// waited again right after.
    #[tokio::test]
    async fn an_answer_is_taken_at_once() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::ThisName);
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
            Ok(Source::System)
        );
        assert_eq!(fallback.asked(), ["a.test"]);
    }

    /// A question whose reply is dropped unanswered, as when the asker goes away, is a no:
    /// nobody is left to ask.
    #[tokio::test]
    async fn a_reply_dropped_unanswered_is_a_no() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answers.lock().clear();
        let failed = lookup(&dns, "b.test", Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
        assert_eq!(asker.asked().len(), 1);
        assert!(fallback.asked().is_empty());
    }

    /// A lookup whose try found no server, while another lookup heard it since: the outage
    /// is over, so it fails with its error and asks nothing.
    #[tokio::test]
    async fn a_failure_read_after_the_server_answered_asks_nothing() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        let tried = Instant::now();
        *dns.inner.answered.lock() = Some(Instant::now());
        let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
            panic!("a.test is a name")
        };
        let failed = dns
            .inner
            .fall_back(
                ResolveError::Timeout,
                &name,
                Purpose::Page,
                FallbackReason::Unreachable,
                Some(tried),
            )
            .await;
        assert_eq!(failed, Err(ResolveError::Timeout));
        assert!(asker.asked().is_empty());
        assert!(fallback.asked().is_empty());
    }

    /// A question answered before `ask` returns: a no fails the lookup as `off` does, an
    /// allow lets the system resolver answer it. Neither waits for an answer that came.
    #[tokio::test]
    async fn an_answer_given_at_once_is_the_lookups_answer() {
        for answer in [
            FallbackAnswer::Deny,
            FallbackAnswer::UntilRecovered,
            FallbackAnswer::ThisName,
        ] {
            let (_closed, port) = closed_port();
            let (ca, _) = certificates(&["dns.test"], false);
            let (dns, fallback, asker) = asking(
                &remote(port, &ca, false, LOOPBACK, Fallback::Off),
                false,
                PROBE_EVERY,
                false,
            );
            *asker.at_once.lock() = Some(answer);
            let got = lookup(&dns, "a.test", Purpose::Page).await;
            match answer {
                FallbackAnswer::Deny => {
                    assert!(matches!(got, Err(ResolveError::Upstream(_))), "{got:?}");
                    assert!(fallback.asked().is_empty());
                }
                _ => assert_eq!(got.map(|a| a.source), Ok(Source::System), "{answer:?}"),
            }
            assert_eq!(asker.asked().len(), 1, "{answer:?}");
        }
    }

    /// A lookup that finds the outage known, while the server answered since the lookup
    /// started (a probe): the outage is over, so it fails with its error and asks nothing.
    #[tokio::test]
    async fn a_known_outage_read_after_the_server_answered_asks_nothing() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        let tried = Instant::now();
        *dns.inner.outage.lock() = Some(Outage {
            error: ResolveError::Timeout,
            last_try: Instant::now(),
        });
        *dns.inner.answered.lock() = Some(Instant::now());
        let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
            panic!("a.test is a name")
        };
        let failed = dns.inner.resolve_from(tried, &name, Purpose::Page).await;
        assert_eq!(failed, Err(ResolveError::Timeout));
        assert!(asker.asked().is_empty());
        assert!(fallback.asked().is_empty());
    }

    /// A no after "this name" for another name fails the other names for the rest of the
    /// outage; the name allowed before stays allowed.
    #[tokio::test]
    async fn deny_after_this_name_keeps_the_allowed_name() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, _fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::ThisName);
        assert_eq!(
            lookup(&dns, "b.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::Deny);
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
            Ok(Source::System)
        );
        for host in ["b.test", "c.test"] {
            let failed = lookup(&dns, host, Purpose::Page).await;
            assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{host}: {failed:?}");
        }
    }

    /// A name past the names that wait behind the question fails as with `off`: nothing would
    /// ask about it. One already waiting still waits.
    #[tokio::test]
    async fn a_name_past_the_waiting_ones_fails_at_once() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, _fallback, asker) = asking(
            &remote(port, &ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        for n in 0..MOST_WAITING {
            let host = format!("n{n}.test");
            assert_eq!(
                lookup(&dns, &host, Purpose::Page).await,
                Err(ResolveError::FallbackPending),
                "{host}"
            );
        }
        let failed = lookup(&dns, "past.test", Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
        assert_eq!(
            lookup(&dns, "n0.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        assert_eq!(asker.asked().len(), 1);
    }

    /// An allow while the server could not be reached does not cover a certificate it shows
    /// once it can, and that is rejected: that asks again, with its own reason.
    #[tokio::test]
    async fn an_allow_while_unreachable_does_not_cover_a_rejected_certificate() {
        let (closed, port) = closed_port();
        let (stranger, _) = certificates(&["dns.test"], false);
        let (dns, _fallback, asker) = asking(
            &remote(port, &stranger, false, LOOPBACK, Fallback::Off),
            false,
            Duration::ZERO,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(ResolveError::FallbackPending)
        );
        asker.answer(FallbackAnswer::UntilRecovered);
        let _server = serve_on(closed.listen(16).unwrap(), false, &["dns.test"], Behaviour::Answer);
        // The probe meets the certificate and ends the outage; the lookups after it try the
        // server again.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = lookup(&dns, "b.test", Purpose::Page).await;
        while got != Err(ResolveError::FallbackPending) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            got = lookup(&dns, "b.test", Purpose::Page).await;
        }
        assert_eq!(got, Err(ResolveError::FallbackPending));
        let reasons: Vec<FallbackReason> = asker.asked().into_iter().map(|q| q.reason).collect();
        assert_eq!(
            reasons,
            [FallbackReason::Unreachable, FallbackReason::CertificateRejected]
        );
    }

    /// The question says whether a proxy is in use.
    #[tokio::test]
    async fn the_question_says_a_proxy_is_in_use() {
        let (_closed, port) = closed_port();
        let (ca, _) = certificates(&["dns.test"], true);
        for proxy in [true, false] {
            let (dns, _, asker) = asking(
                &remote(port, &ca, true, LOOPBACK, Fallback::Off),
                true,
                PROBE_EVERY,
                proxy,
            );
            let _ = lookup(&dns, "a.test", Purpose::Page).await;
            let flags: Vec<bool> = asker.asked().into_iter().map(|q| q.proxy).collect();
            assert_eq!(flags, [proxy]);
        }
    }
}

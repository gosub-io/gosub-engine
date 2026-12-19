//! One server asked over HTTPS or TLS, with hickory: `doh` and `dot` modes.
//!
//! While the server cannot be reached (an outage) lookups do not wait for it: they fail, or
//! go to the system's resolver if `dns.remote.fallback` is `silent`. A query that gets no
//! answer is an outage only if the server answered nothing else since it was sent: one slow
//! name is a timeout for that name, not for every name. Only an outage falls back. An answer
//! with an error, a DoH error status and a rejected certificate do not: a filtering server
//! may block a name that way, and someone in the middle could otherwise turn the encryption
//! off by presenting a certificate of their own.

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
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long an outage lasts before the server is tried again.
const PROBE_EVERY: Duration = Duration::from_secs(30);

/// A try at the server that more than one lookup can wait for.
type Attempt = Shared<BoxFuture<'static, Result<Answer, Failure>>>;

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
    /// Answers while the server cannot be reached, with `silent`.
    fallback: Arc<dyn Resolver>,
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
    pub(crate) fn new(remote: &Remote, doh: bool) -> Result<Secure, String> {
        Secure::with(remote, doh, Arc::new(System), Arc::new(System), PROBE_EVERY)
    }

    fn with(
        remote: &Remote,
        doh: bool,
        fallback: Arc<dyn Resolver>,
        bootstrap: Arc<dyn Resolver>,
        probe_every: Duration,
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
            return self.fall_back(error, name, purpose).await;
        }
        // An outage ends when the reply comes in, not here: this result may be read long after.
        match self.ask_once(query_name).await {
            Ok(answer) => Ok(answer),
            Err(Failure {
                error, outage: true, ..
            }) => self.fall_back(error, name, purpose).await,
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
        let failure = match ask(&client, query_name, source).await {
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
        // of another address.
        let (answered, outage) = (Arc::clone(&self.answered), Arc::clone(&self.outage));
        let name = self.server.name.clone();
        let on_reply: OnReply = Arc::new(move || heard(&answered, &outage, &name));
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

    async fn fall_back(&self, error: ResolveError, name: &Name, purpose: Purpose) -> Result<Answer, ResolveError> {
        match self.server.fallback {
            Fallback::Off => Err(error),
            Fallback::Silent => self.fallback.resolve(name, purpose).await,
        }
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
        let secure = Secure::with(remote, doh, fallback.clone(), Fake::new(SYSTEM_IP), probe_every).unwrap();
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
}

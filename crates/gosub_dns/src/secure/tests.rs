mod ask;
mod outage;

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

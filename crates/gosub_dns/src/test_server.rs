//! A DoH server and its certificates, and a port that refuses connections, for tests: this
//! crate's, and with the `testing` feature the engine's.

#![allow(clippy::unwrap_used)] // a server that cannot start must fail the test

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::Arc;

/// A CA, and a server configuration with a certificate it signed for `names`; for `doh` with
/// h2 as its protocol.
pub fn certificates(names: &[&str], doh: bool) -> (Vec<u8>, Arc<rustls::ServerConfig>) {
    let (ca, cert, key) = issue(names);
    (ca, server_config(cert, &key, doh))
}

/// A CA, and a certificate it signed for `names` with that certificate's key.
pub(crate) fn issue(names: &[&str]) -> (Vec<u8>, CertificateDer<'static>, KeyPair) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Not rcgen's default name, which the certificate has: Windows takes a certificate with its
    // issuer's name for self-signed, and reports a bad signature, not an unknown issuer.
    ca_params.distinguished_name.push(DnType::CommonName, "gosub test CA");
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let key = KeyPair::generate().unwrap();
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    let cert = CertificateParams::new(names).unwrap().signed_by(&key, &issuer).unwrap();
    (ca.der().to_vec(), cert.der().clone(), key)
}

/// A server configuration that shows `cert` and signs the handshake with `key`, which need not
/// be the certificate's.
pub(crate) fn server_config(cert: CertificateDer<'static>, key: &KeyPair, doh: bool) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let signing = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(key.serialize_der().into()))
        .unwrap();
    let certified = rustls::sign::CertifiedKey::new(vec![cert], signing);
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(certified)));
    if doh {
        config.alpn_protocols = vec![b"h2".to_vec()];
    }
    Arc::new(config)
}

/// Serves DoH on `listener` with `config`. `answer` gets each query and gives the status and
/// body of the response, or `None` to leave the request open and unanswered.
pub async fn serve_doh(
    listener: tokio::net::TcpListener,
    config: Arc<rustls::ServerConfig>,
    answer: impl Fn(&[u8]) -> Option<(u16, Vec<u8>)> + Send + Sync + 'static,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let answer = Arc::new(answer);
    while let Ok((tcp, _)) = listener.accept().await {
        let (acceptor, answer) = (acceptor.clone(), Arc::clone(&answer));
        tokio::spawn(async move {
            let Ok(tls) = acceptor.accept(tcp).await else { return };
            let Ok(mut connection) = h2::server::handshake(tls).await else {
                return;
            };
            while let Some(Ok((request, mut respond))) = connection.accept().await {
                let answer = Arc::clone(&answer);
                tokio::spawn(async move {
                    let mut body = request.into_body();
                    let mut query = Vec::new();
                    while let Some(Ok(chunk)) = body.data().await {
                        let _ = body.flow_control().release_capacity(chunk.len());
                        query.extend_from_slice(&chunk);
                    }
                    let Some((status, body)) = answer(&query) else {
                        // Never answered: the stream stays open.
                        std::future::pending::<()>().await;
                        return;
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
        });
    }
}

/// Holds the port [`closed_port`] gives.
pub struct ClosedPort {
    _client: std::net::TcpStream,
    _server: std::net::TcpStream,
}

/// A loopback port nothing listens on, while the [`ClosedPort`] is held: the local end of a
/// connection of the test's own. A connection to it is refused, and the port is in use, so
/// nothing else is given it. The client binds before it connects: a port a connect picked for
/// itself can be picked again by another connect, which then reaches itself. A socket bound
/// and not listening would hold the port too, but macOS drops a connection to that instead of
/// refusing it, and the connect waits for its timeout. Windows tries a refused connection again
/// for about 2 s before the connect fails: a shorter timeout runs out first.
pub fn closed_port() -> std::io::Result<(ClosedPort, u16)> {
    use socket2::{Domain, Socket, Type};
    let loopback = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
    let listener = std::net::TcpListener::bind(loopback)?;
    let client = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    client.bind(&loopback.into())?;
    client.connect(&listener.local_addr()?.into())?;
    let client = std::net::TcpStream::from(client);
    let (server, _) = listener.accept()?;
    let port = client.local_addr()?.port();
    Ok((
        ClosedPort {
            _client: client,
            _server: server,
        },
        port,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::time::Duration;

    /// The port refuses a connection, and nothing else can bind it while it is held.
    #[test]
    fn a_closed_port_refuses_and_stays_taken() {
        let (_closed, port) = closed_port().unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let err = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
        let other = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        assert!(other.bind(&addr.into()).is_err(), "another socket took the port");
    }
}

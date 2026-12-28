//! The proxies the resolver's connections to its DNS servers go through ([`gosub_dns::Proxies`]):
//! a SOCKS proxy through [`socks`], an http(s) one with a `CONNECT` (RFC 9110 section 9.3.6).
//!
//! DoH is https, so it goes through `HTTPS_PROXY`, else `ALL_PROXY`. DoT and plain DNS are not:
//! only `ALL_PROXY` covers them, as it does the engine's own protocols. `NO_PROXY` is matched
//! against the server's address, and against its name when it has one.
//!
//! [`socks`]: crate::net::protocols::socks

use crate::net::protocols::socket::connect_first;
use crate::net::protocols::socks::{self, NoProxy};
use base64::Engine;
use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use gosub_dns::{DnsServer, Proxies, Proxy, Tunnel, TunnelError};
use percent_encoding::percent_decode_str;
use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

/// Most bytes of a proxy's answer to `CONNECT` that are read, informational ones included.
const MAX_HEAD_BYTES: usize = 16 * 1024;

/// A variable's proxy, or why it cannot be used.
pub(crate) type Named = Result<Arc<dyn Proxy>, String>;

/// The proxies the environment names, for the resolver.
pub(crate) struct DnsProxies {
    pub(crate) https: Option<Named>,
    pub(crate) all: Option<Named>,
    pub(crate) no_proxy: NoProxy,
}

impl Proxies for DnsProxies {
    fn covering(&self, server: &DnsServer<'_>) -> Result<Option<Arc<dyn Proxy>>, String> {
        let https = self.https.as_ref().filter(|_| server.https);
        let Some(named) = https.or(self.all.as_ref()) else {
            return Ok(None);
        };
        let port = server.addr.port();
        let bypassed = self.no_proxy.covers(&server.addr.ip().to_string(), port)
            || server.name.is_some_and(|name| self.no_proxy.covers(name, port));
        if bypassed {
            return Ok(None);
        }
        named.clone().map(Some)
    }
}

/// `addrs` on `port`, keeping the scope id of a link-local address.
fn on_port(mut addrs: Vec<SocketAddr>, port: u16) -> Vec<SocketAddr> {
    addrs.iter_mut().for_each(|addr| addr.set_port(port));
    addrs
}

/// A connection to the proxy itself.
async fn reach(at: &[SocketAddr]) -> Result<TcpStream, TunnelError> {
    let stream = connect_first(at).await.map_err(TunnelError::Connection)?;
    stream.set_nodelay(true).map_err(TunnelError::Connection)?;
    Ok(stream)
}

/// A proxy that was reached and says no, or anything but what it should, refused the tunnel. A
/// connection that breaks is not that.
fn refusal(e: Error) -> TunnelError {
    match e.kind() {
        ErrorKind::ConnectionRefused | ErrorKind::InvalidInput | ErrorKind::InvalidData => {
            TunnelError::Refused(e.to_string())
        }
        _ => TunnelError::Connection(e),
    }
}

impl Proxy for socks::Proxy {
    fn host(&self) -> &str {
        &self.host
    }

    fn tunnel(&self, at: Vec<SocketAddr>, server: SocketAddr) -> BoxFuture<'static, Result<Tunnel, TunnelError>> {
        let proxy = self.clone();
        async move {
            let mut stream = reach(&on_port(at, proxy.port)).await?;
            socks::handshake(&mut stream, &proxy, &server.ip().to_string(), server.port())
                .await
                .map_err(refusal)?;
            Ok(Box::new(stream) as Tunnel)
        }
        .boxed()
    }
}

/// An http(s) proxy.
#[derive(Clone)]
pub(crate) struct HttpProxy {
    /// The connection to the proxy itself is over TLS.
    tls: Option<Arc<rustls::ClientConfig>>,
    host: String,
    port: u16,
    /// The value of `Proxy-Authorization`.
    credentials: Option<String>,
}

impl HttpProxy {
    /// The proxy at `url`, whose scheme is http or https.
    pub(crate) fn new(url: &Url) -> Result<HttpProxy, String> {
        let tls = (url.scheme() == "https").then(platform_tls).transpose()?;
        let host = match url.host() {
            Some(url::Host::Ipv6(ip)) => ip.to_string(),
            Some(host) => host.to_string(),
            None => return Err("no host".into()),
        };
        let credentials = (!url.username().is_empty() || url.password().is_some()).then(|| {
            let mut pair: Vec<u8> = percent_decode_str(url.username()).collect();
            pair.push(b':');
            pair.extend(percent_decode_str(url.password().unwrap_or_default()));
            format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair))
        });
        Ok(HttpProxy {
            tls,
            host,
            port: url.port_or_known_default().unwrap_or(80),
            credentials,
        })
    }
}

/// TLS checked with the platform's trust store, as for https pages.
fn platform_tls() -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
        .map_err(|e| format!("the trust store cannot be used: {e}"))?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

impl Proxy for HttpProxy {
    fn host(&self) -> &str {
        &self.host
    }

    fn tunnel(&self, at: Vec<SocketAddr>, server: SocketAddr) -> BoxFuture<'static, Result<Tunnel, TunnelError>> {
        let proxy = self.clone();
        async move {
            let mut stream = reach(&on_port(at, proxy.port)).await?;
            let Some(tls) = &proxy.tls else {
                connect(&mut stream, &proxy, server).await.map_err(refusal)?;
                return Ok(Box::new(stream) as Tunnel);
            };
            let name = rustls::pki_types::ServerName::try_from(proxy.host.clone())
                .map_err(|e| TunnelError::Refused(format!("the proxy {}: {e}", proxy.host)))?;
            let mut stream = tokio_rustls::TlsConnector::from(Arc::clone(tls))
                .connect(name, stream)
                .await
                .map_err(TunnelError::Connection)?;
            connect(&mut stream, &proxy, server).await.map_err(refusal)?;
            Ok(Box::new(stream) as Tunnel)
        }
        .boxed()
    }
}

/// Asks the http proxy at the other end of `stream` for a connection to `server`.
async fn connect(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    proxy: &HttpProxy,
    server: SocketAddr,
) -> Result<(), Error> {
    let refused = |why: String| Error::new(ErrorKind::InvalidData, format!("the http proxy {} {why}", proxy.host));
    let mut request = format!("CONNECT {server} HTTP/1.1\r\nHost: {server}\r\n");
    if let Some(credentials) = &proxy.credentials {
        request.push_str(&format!("Proxy-Authorization: {credentials}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut read = 0;
    let status = loop {
        // A byte at a time: what comes after the head is the server's.
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            if read == MAX_HEAD_BYTES {
                return Err(refused("sent an answer that is too long".into()));
            }
            head.push(stream.read_u8().await?);
            read += 1;
        }
        // "HTTP/1.1 200 Connection established"
        let status = head
            .strip_prefix(b"HTTP/1.")
            .and_then(|rest| rest.get(2..5))
            .and_then(|code| std::str::from_utf8(code).ok())
            .and_then(|code| code.parse::<u16>().ok());
        // The answer itself comes after these (RFC 9110 section 15.2). Not after a 101: nobody
        // asked for another protocol, so that is the proxy's answer.
        if !matches!(status, Some(100 | 102..=199)) {
            break status;
        }
    };
    match status {
        Some(200..=299) => Ok(()),
        Some(407) => Err(refused(
            "wants a username and password, or other ones (status 407)".into(),
        )),
        Some(status) => Err(refused(format!("did not connect to {server}: status {status}"))),
        None => Err(refused("answered in something other than HTTP".into())),
    }
}

#[cfg(test)]
mod tests;

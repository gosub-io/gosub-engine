//! What the net tests share.

/// A loopback port nothing listens on: bound and not listening, so it refuses connections,
/// and no other test can take it while the socket is held.
pub(crate) fn closed_port() -> (tokio::net::TcpSocket, u16) {
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind((std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let port = closed.local_addr().unwrap().port();
    (closed, port)
}

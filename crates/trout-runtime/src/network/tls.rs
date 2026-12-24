//! Native client and server TLS 1.3 sessions share the TCP reactor and pool cleanup.
mod identity;
mod peer;
mod spiffe;

use super::{Network, Socket, address, check_connected};
use crate::standard_io::Op;
use mio::net::{TcpListener, TcpStream};
use rustls::{
    AlertDescription, CertificateError, ClientConfig, ClientConnection, Connection, RootCertStore,
    ServerConnection,
    crypto::{CryptoProvider, aws_lc_rs},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::SocketAddr,
    sync::Arc,
    time::Instant,
};

fn provider(policy: i64) -> io::Result<Arc<CryptoProvider>> {
    let mut provider = aws_lc_rs::default_provider();
    match policy {
        0 => {}
        1 => provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768],
        _ => return Err(ErrorKind::InvalidInput.into()),
    }
    Ok(Arc::new(provider))
}

#[derive(Debug)]
pub(super) struct PendingClient {
    provider: Arc<CryptoProvider>,
    server_roots: Arc<RootCertStore>,
    chain: Vec<CertificateDer<'static>>,
}

impl PendingClient {
    fn new(provider: Arc<CryptoProvider>, server_roots: RootCertStore) -> Self {
        Self {
            provider,
            server_roots: Arc::new(server_roots),
            chain: Vec::new(),
        }
    }

    fn prepare(op: Op, root: &[u8], provider: Arc<CryptoProvider>) -> io::Result<Socket> {
        let mut roots = RootCertStore::empty();
        match op {
            Op::TlsMutualRoot | Op::TlsMutualRootFile => {
                let anchors = identity::roots(root, op == Op::TlsMutualRootFile)?;
                return Ok(Socket::TlsPendingClient(Self::new(provider, anchors)));
            }
            Op::TlsRoot => roots
                .add(CertificateDer::from(root))
                .map_err(|_| ErrorKind::InvalidInput)?,
            Op::TlsSystem => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                if roots.is_empty() {
                    return Err(ErrorKind::InvalidInput.into());
                }
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        Self::new(provider, roots).finish(None)
    }

    fn finish(&mut self, key: Option<PrivateKeyDer<'static>>) -> io::Result<Socket> {
        let builder = ClientConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| ErrorKind::InvalidInput)?
            .with_root_certificates(Arc::clone(&self.server_roots));
        let mut config = match key {
            Some(key) => builder
                .with_client_auth_cert(std::mem::take(&mut self.chain), key)
                .map_err(|_| ErrorKind::InvalidInput)?,
            None => builder.with_no_client_auth(),
        };
        // Each handle authenticates a fresh session with its own trust configuration.
        config.resumption = rustls::client::Resumption::disabled();
        Ok(Socket::TlsConfig(
            Arc::new(config),
            Arc::clone(&self.server_roots),
        ))
    }
}

pub(crate) fn error_status(op: Op, error: &io::Error) -> i64 {
    match error.kind() {
        ErrorKind::TimedOut => -3,
        ErrorKind::InvalidInput => -5,
        ErrorKind::InvalidData => match error
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>())
        {
            Some(rustls::Error::FailedToGetRandomBytes | rustls::Error::FailedToGetCurrentTime) => {
                -4
            }
            Some(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )) => -8,
            Some(rustls::Error::AlertReceived(AlertDescription::AccessDenied))
                if op != Op::TlsAccept =>
            {
                -8
            }
            Some(rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented) => {
                -6
            }
            // During accept, a peer alert about our server identity is a peer
            // handshake failure. Only local client verification rejects a client.
            Some(rustls::Error::AlertReceived(
                AlertDescription::CertificateRequired
                | AlertDescription::UnknownCA
                | AlertDescription::BadCertificate
                | AlertDescription::UnsupportedCertificate
                | AlertDescription::CertificateExpired
                | AlertDescription::CertificateRevoked
                | AlertDescription::CertificateUnknown,
            )) if op != Op::TlsAccept => -6,
            _ => -7,
        },
        _ => -1,
    }
}

#[derive(Debug)]
pub(super) struct PendingListener {
    addr: SocketAddr,
    provider: Arc<CryptoProvider>,
    chain: Vec<CertificateDer<'static>>,
    client_roots: Option<Arc<RootCertStore>>,
    allowed_spiffe_uris: Option<Arc<spiffe::AllowedUris>>,
}

#[derive(Debug)]
pub(super) struct Session {
    conn: Connection,
    tcp: Option<TcpStream>,
    // A suspended write must flush previously accepted plaintext exactly once.
    accepted: Option<usize>,
    peer: peer::Peer,
}

impl Session {
    fn new(conn: impl Into<Connection>, tcp: Option<TcpStream>, peer: peer::Peer) -> Box<Self> {
        Box::new(Self {
            conn: conn.into(),
            tcp,
            accepted: None,
            peer,
        })
    }

    pub(super) fn socket(&self) -> io::Result<&TcpStream> {
        self.tcp.as_ref().ok_or(ErrorKind::NotConnected.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        let tcp = self.tcp.as_mut().ok_or(ErrorKind::NotConnected)?;
        while self.conn.wants_write() {
            if self.conn.write_tls(tcp)? == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
        }
        Ok(())
    }

    fn read_records(&mut self) -> io::Result<usize> {
        let tcp = self.tcp.as_mut().ok_or(ErrorKind::NotConnected)?;
        let n = self.conn.read_tls(tcp)?;
        if let Err(error) = self.peer.process_packets(&mut self.conn) {
            // rustls queued a fatal alert. Deliver it if the socket is writable.
            let _ = self.flush();
            return Err(io::Error::new(ErrorKind::InvalidData, error));
        }
        Ok(n)
    }

    fn connect(&mut self, endpoint: &[u8], deadline: Instant) -> io::Result<()> {
        if self.tcp.is_none() {
            self.tcp = Some(TcpStream::connect(address(endpoint)?)?);
        }
        check_connected(self.socket()?)?;
        self.handshake(deadline)
    }

    fn handshake(&mut self, deadline: Instant) -> io::Result<()> {
        loop {
            self.flush()?;
            if !self.conn.is_handshaking() {
                self.peer.complete_handshake();
                return Ok(());
            }
            if self.read_records()? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
        }
    }

    fn send(&mut self, buf: &[u8]) -> io::Result<i64> {
        if self.accepted.is_none() {
            // Bound the plaintext retained by a pending write to one TLS record.
            self.flush()?;
            let chunk = &buf[..buf.len().min(16 * 1024)];
            let count = self.conn.writer().write(chunk)?;
            if count == 0 && !chunk.is_empty() {
                return Err(ErrorKind::WriteZero.into());
            }
            self.accepted = Some(count);
        }
        self.flush()?;
        Ok(self.accepted.take().expect("completed write") as i64)
    }

    fn receive(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            self.flush()?;
            match self.conn.reader().read(buf) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            self.read_records()?;
            if Instant::now() >= deadline && self.conn.wants_read() {
                return Err(ErrorKind::TimedOut.into());
            }
        }
    }
}

impl Network {
    pub(crate) fn tls_config(
        &mut self,
        op: Op,
        buf: &[u8],
        policy: i64,
        owner: usize,
        id: i64,
    ) -> io::Result<i64> {
        let socket = if op == Op::TlsPrepareListener {
            Socket::TlsPendingListener(PendingListener {
                addr: address(buf)?,
                provider: provider(policy)?,
                chain: Vec::new(),
                client_roots: None,
                allowed_spiffe_uris: None,
            })
        } else {
            PendingClient::prepare(op, buf, provider(policy)?)?
        };
        Ok(self.insert(id, owner, socket))
    }

    pub(crate) fn tls_accept(&mut self, listener: i64, owner: usize, id: i64) -> io::Result<()> {
        let Socket::TlsListener(listener, config, roots) = &self.entry(listener)?.socket else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let (tcp, _) = listener.accept()?;
        let mut config = Arc::clone(config);
        let peer = if let Some(roots) = roots {
            let config = Arc::make_mut(&mut config);
            peer::Peer::with_trust(
                Arc::clone(roots),
                config.crypto_provider().signature_verification_algorithms,
                &mut config.time_provider,
            )
        } else {
            peer::Peer::default()
        };
        let conn =
            ServerConnection::new(config).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        self.insert(id, owner, Socket::Tls(Session::new(conn, Some(tcp), peer)));
        Ok(())
    }

    pub(crate) fn tls_handshake(&mut self, id: i64, deadline: Instant) -> io::Result<i64> {
        let Socket::Tls(session) = &mut self.entry(id)?.socket else {
            return Err(ErrorKind::InvalidInput.into());
        };
        session.handshake(deadline).map(|()| id)
    }

    pub(crate) fn tls_input(
        &mut self,
        op: Op,
        buf: &[u8],
        id: i64,
        deadline: Instant,
    ) -> io::Result<i64> {
        let entry = self.entry(id)?;
        match (&mut entry.socket, op) {
            (
                Socket::TlsPendingListener(PendingListener { chain, .. })
                | Socket::TlsPendingClient(PendingClient { chain, .. }),
                Op::TlsCert | Op::TlsCertFile,
            ) => {
                *chain = identity::certificates(buf, op == Op::TlsCertFile)?;
                return Ok(0);
            }
            (Socket::TlsPendingListener(pending), Op::TlsClientCa | Op::TlsClientCaFile) => {
                pending.client_roots =
                    Some(Arc::new(identity::roots(buf, op == Op::TlsClientCaFile)?));
                return Ok(0);
            }
            (
                Socket::TlsPendingListener(pending),
                Op::TlsRequireSpiffeUri | Op::TlsAddSpiffeUri,
            ) if pending.client_roots.is_some() => {
                let uri = spiffe::parse_uri(buf)?;
                let allowed =
                    Arc::make_mut(pending.allowed_spiffe_uris.get_or_insert_with(Arc::default));
                if op == Op::TlsRequireSpiffeUri {
                    allowed.clear();
                }
                allowed.insert(uri);
                return Ok(0);
            }
            (Socket::TlsPendingClient(pending), Op::TlsKey | Op::TlsKeyFile) => {
                entry.socket = pending.finish(Some(identity::private_key(op, buf)?))?;
                return Ok(0);
            }
            (Socket::TlsPendingListener(pending), Op::TlsKey | Op::TlsKeyFile) => {
                let config = identity::server_config(pending, identity::private_key(op, buf)?)?;
                // An interrupted bind must not import the identity a second time.
                let listener = loop {
                    match TcpListener::bind(pending.addr) {
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        result => break result?,
                    }
                };
                entry.socket = Socket::TlsListener(listener, config, pending.client_roots.take());
                return Ok(0);
            }
            _ => {}
        }
        if op == Op::TlsName {
            let Socket::TlsConfig(config, roots) = &mut entry.socket else {
                return Err(ErrorKind::InvalidInput.into());
            };
            let name = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
            let name = ServerName::try_from(name)
                .map_err(|_| ErrorKind::InvalidInput)?
                .to_owned();
            let peer = peer::Peer::with_trust(
                Arc::clone(roots),
                config.crypto_provider().signature_verification_algorithms,
                &mut Arc::make_mut(config).time_provider,
            );
            let conn = ClientConnection::new(Arc::clone(config), name)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
            entry.socket = Socket::Tls(Session::new(conn, None, peer));
            return Ok(0);
        }
        let Socket::Tls(session) = &mut entry.socket else {
            return Err(ErrorKind::InvalidInput.into());
        };
        if op != Op::TlsConnect && session.conn.is_handshaking() {
            return Err(ErrorKind::NotConnected.into());
        }
        match op {
            Op::TlsConnect => session.connect(buf, deadline).map(|()| id),
            Op::TlsSend => session.send(buf),
            Op::TlsPeerIdentitySize => Ok(session.peer.encoded(&session.conn)?.len() as i64),
            Op::TlsGroup => session
                .conn
                .negotiated_key_exchange_group()
                .map(|group| i64::from(u16::from(group.name())))
                .ok_or(ErrorKind::NotConnected.into()),
            Op::TlsClose => {
                session.conn.send_close_notify();
                session.flush().map(|()| 0)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    pub(crate) fn tls_receive(
        &mut self,
        id: i64,
        buf: &mut [u8],
        deadline: Instant,
    ) -> io::Result<usize> {
        match &mut self.entry(id)?.socket {
            Socket::Tls(session) if !session.conn.is_handshaking() => {
                session.receive(buf, deadline)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    pub(crate) fn tls_peer_identity(&mut self, id: i64, dest: &mut [u8]) -> io::Result<usize> {
        let Socket::Tls(session) = &mut self.entry(id)?.socket else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let data = session.peer.encoded(&session.conn)?;
        let out = dest.get_mut(..data.len()).ok_or(ErrorKind::InvalidInput)?;
        out.copy_from_slice(data);
        Ok(out.len())
    }

    pub(crate) fn tls_wants_write(&self, id: i64) -> bool {
        matches!(self.entries.get(&id).map(|e| &e.socket), Some(Socket::Tls(session)) if session.conn.wants_write())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_host_entropy_or_time_reports_tls_unavailable() {
        for error in [
            rustls::Error::FailedToGetRandomBytes,
            rustls::Error::FailedToGetCurrentTime,
        ] {
            assert_eq!(
                error_status(
                    Op::TlsConnect,
                    &io::Error::new(ErrorKind::InvalidData, error)
                ),
                -4
            );
        }
    }
}

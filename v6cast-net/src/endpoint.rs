//! QUIC server and client over IPv6 with group-token authentication.
//!
//! Handshake: the client opens one bidirectional stream and sends [`Hello`]
//! with its proof of the group token ([`crate::auth`]). The server checks the
//! proof in constant time and answers [`HelloAck`] with its own proof, or
//! closes the connection at once with [`close_code::AUTH_FAILED`]. The client
//! checks the server's proof before it trusts the session. A client that
//! sends nothing is closed after [`TransportSettings::auth_timeout`]. That
//! stream then stays open as the control channel.
//!
//! Sockets are dual-stack (`IPV6_V6ONLY` off): IPv6 first, and IPv4 as
//! IPv4-mapped addresses, for hosts on an IPv4 VPN or local network (see
//! [`crate::addr`]).

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use quinn::{Connection, Endpoint, EndpointConfig, IdleTimeout, TokioRuntime, VarInt};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use v6cast_protocol::control::MAX_PEER_NAME_LEN;
use v6cast_protocol::{ControlMessage, Hello, HelloAck, CONTROL_VERSION};

use crate::auth::{self, Side};
use crate::error::{close_code, NetError, Result};
use crate::session::{write_message, ControlReader, Session};
use crate::tls::{self, SERVER_NAME};
use crate::token::GroupToken;

/// Timeouts and buffer sizes shared by client and server.
#[derive(Debug, Clone)]
pub struct TransportSettings {
    /// Time a peer has to complete Hello/HelloAck.
    pub auth_timeout: Duration,
    /// Connection is dropped after this long without traffic.
    pub idle_timeout: Duration,
    /// Keep-alive interval; must be below `idle_timeout`.
    pub keep_alive: Duration,
    /// Datagram buffer per direction, in bytes.
    pub datagram_buffer: usize,
    /// UDP socket buffer asked of the system per direction, in bytes; 0
    /// keeps the system's. Windows' default is small enough that a keyframe
    /// arriving at once over a fast path (the same machine, a LAN) overflows
    /// it and is lost.
    pub socket_buffer: usize,
}

/// The UDP socket's buffers, in bytes, as the system reports them: Linux
/// caps a request at `net.core.rmem_max` / `wmem_max` and reports twice what
/// it keeps for data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SocketBuffers {
    pub receive: usize,
    pub send: usize,
}

impl Default for TransportSettings {
    fn default() -> Self {
        Self {
            auth_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(10),
            keep_alive: Duration::from_secs(2),
            datagram_buffer: 4 * 1024 * 1024,
            socket_buffer: 4 * 1024 * 1024,
        }
    }
}

impl TransportSettings {
    /// `peer_bidi_streams` is how many bidirectional streams the peer may open.
    fn quinn(&self, peer_bidi_streams: u32) -> Result<quinn::TransportConfig> {
        if self.keep_alive >= self.idle_timeout {
            return Err(NetError::InvalidConfig(
                "keep_alive must be below idle_timeout",
            ));
        }
        let idle = IdleTimeout::try_from(self.idle_timeout)
            .map_err(|_| NetError::InvalidConfig("idle_timeout too large"))?;
        let mut t = quinn::TransportConfig::default();
        t.max_idle_timeout(Some(idle))
            .keep_alive_interval(Some(self.keep_alive))
            .datagram_receive_buffer_size(Some(self.datagram_buffer))
            .datagram_send_buffer_size(self.datagram_buffer)
            .max_concurrent_bidi_streams(VarInt::from_u32(peer_bidi_streams))
            .max_concurrent_uni_streams(VarInt::from_u32(0));
        Ok(t)
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.len() > MAX_PEER_NAME_LEN {
        return Err(NetError::InvalidConfig("peer name longer than 64 bytes"));
    }
    Ok(())
}

/// Binds the endpoint's UDP socket: dual-stack IPv6, which takes IPv4 as
/// mapped addresses (see [`crate::addr`]); or, where the system has no IPv6
/// (turned off, or a container without it), plain IPv4 when `addr` allows.
/// Asks for `buffer` bytes per direction (0: the system's).
fn bind_socket(addr: SocketAddrV6, buffer: usize) -> Result<(std::net::UdpSocket, SocketBuffers)> {
    let socket = bind_any(addr)?;
    let buffers = size_buffers(&socket, buffer);
    tracing::info!(
        "UDP socket buffers: receive {} KB, send {} KB",
        buffers.receive / 1024,
        buffers.send / 1024
    );
    Ok((socket, buffers))
}

/// Asks for `bytes` per direction (0: none) and reports what the socket has.
/// A refused size leaves the system's.
fn size_buffers(socket: &std::net::UdpSocket, bytes: usize) -> SocketBuffers {
    let socket = socket2::SockRef::from(socket);
    if bytes > 0 {
        if let Err(e) = socket.set_recv_buffer_size(bytes) {
            tracing::debug!("cannot set the UDP receive buffer to {bytes} bytes: {e}");
        }
        if let Err(e) = socket.set_send_buffer_size(bytes) {
            tracing::debug!("cannot set the UDP send buffer to {bytes} bytes: {e}");
        }
    }
    SocketBuffers {
        receive: socket.recv_buffer_size().unwrap_or(0),
        send: socket.send_buffer_size().unwrap_or(0),
    }
}

fn bind_any(addr: SocketAddrV6) -> Result<std::net::UdpSocket> {
    match bind_dual_stack(addr) {
        Err(e) if no_ipv6(&e) => {
            let ip = if addr.ip().is_unspecified() {
                Ipv4Addr::UNSPECIFIED
            } else {
                addr.ip().to_ipv4_mapped().ok_or(e)?
            };
            tracing::info!("this system has no IPv6: IPv4 only");
            Ok(std::net::UdpSocket::bind((ip, addr.port()))?)
        }
        result => Ok(result?),
    }
}

/// A dual-stack socket on the unspecified address or a mapped IPv4 one:
/// `IPV6_V6ONLY` set off explicitly, as systems differ in the default. On a
/// plain IPv6 address IPv4 can't arrive, and Windows then refuses the IPv4
/// socket options, so the socket stays IPv6 only.
fn bind_dual_stack(addr: SocketAddrV6) -> std::io::Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    let ip = addr.ip();
    socket.set_only_v6(!ip.is_unspecified() && ip.to_ipv4_mapped().is_none())?;
    socket.bind(&SocketAddr::V6(addr).into())?;
    Ok(socket.into())
}

/// Whether `error` says the system has no IPv6 (`EAFNOSUPPORT`).
fn no_ipv6(error: &std::io::Error) -> bool {
    const EAFNOSUPPORT: i32 = if cfg!(windows) {
        10047
    } else if cfg!(target_os = "macos") {
        47
    } else {
        97
    };
    error.raw_os_error() == Some(EAFNOSUPPORT)
}

/// The endpoint's address; an IPv4 socket's, mapped.
fn v6_local_addr(endpoint: &Endpoint) -> Result<SocketAddrV6> {
    Ok(crate::addr::to_mapped(endpoint.local_addr()?))
}

fn close(conn: &Connection, code: u32, reason: &[u8]) {
    conn.close(VarInt::from_u32(code), reason);
}

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Usually `[::]:PORT`.
    pub bind: SocketAddrV6,
    pub token: GroupToken,
    /// Name announced in HelloAck.
    pub name: String,
    pub transport: TransportSettings,
}

impl ServerConfig {
    pub fn new(bind: SocketAddrV6, token: GroupToken) -> Self {
        Self {
            bind,
            token,
            name: SERVER_NAME.to_owned(),
            transport: TransportSettings::default(),
        }
    }
}

struct AuthContext {
    token: GroupToken,
    name: String,
    auth_timeout: Duration,
    next_session: AtomicU64,
}

/// Accepts QUIC connections and yields those that authenticated.
#[derive(Debug)]
pub struct Server {
    endpoint: Endpoint,
    sessions: mpsc::Receiver<Session>,
    accept_task: JoinHandle<()>,
    buffers: SocketBuffers,
}

impl Server {
    /// Binds the server and starts accepting. Must run inside a Tokio runtime.
    pub fn bind(config: ServerConfig) -> Result<Self> {
        check_name(&config.name)?;
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(tls::server_crypto()?));
        // The client may open exactly one bidirectional stream: the control stream.
        server_config.transport_config(Arc::new(config.transport.quinn(1)?));
        let (socket, buffers) = bind_socket(config.bind, config.transport.socket_buffer)?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server_config),
            socket,
            Arc::new(TokioRuntime),
        )?;
        let ctx = Arc::new(AuthContext {
            token: config.token,
            name: config.name,
            auth_timeout: config.transport.auth_timeout,
            next_session: AtomicU64::new(1),
        });
        let (tx, sessions) = mpsc::channel(16);
        let accept_task = tokio::spawn(accept_loop(endpoint.clone(), ctx, tx));
        Ok(Self {
            endpoint,
            sessions,
            accept_task,
            buffers,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddrV6> {
        v6_local_addr(&self.endpoint)
    }

    /// The UDP socket's buffers, as bound.
    pub fn socket_buffers(&self) -> SocketBuffers {
        self.buffers
    }

    /// Next authenticated session. `None` once the server is closed.
    pub async fn accept(&mut self) -> Option<Session> {
        self.sessions.recv().await
    }

    /// Closes every connection and stops accepting.
    pub fn close(&self) {
        self.endpoint
            .close(VarInt::from_u32(close_code::NORMAL), b"shutdown");
    }

    /// Waits until every connection of the server has ended, its close
    /// frames sent. After [`Server::close`], this is when the peers have been
    /// told. A connection drains for a few round trips: bound the wait with a
    /// timeout.
    pub async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }
}

/// Dropping the server shuts it down: the endpoint is closed, so sessions
/// accepted from it end and new clients are refused with `CONNECTION_REFUSED`
/// instead of waiting for an accept that never comes. Keep the `Server` alive
/// as long as its sessions.
///
/// quinn refuses new clients while the endpoint driver runs, which is as long
/// as any of its connections still drains. Once everything is gone the UDP
/// socket is closed, and a client that arrives later times out like with any
/// closed UDP port.
impl Drop for Server {
    fn drop(&mut self) {
        self.accept_task.abort();
        self.endpoint
            .close(VarInt::from_u32(close_code::NORMAL), b"server stopped");
    }
}

async fn accept_loop(endpoint: Endpoint, ctx: Arc<AuthContext>, tx: mpsc::Sender<Session>) {
    while let Some(incoming) = endpoint.accept().await {
        let ctx = ctx.clone();
        let tx = tx.clone();
        // Each handshake runs on its own task so a slow peer cannot delay others.
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::debug!("QUIC handshake failed: {e}");
                    return;
                }
            };
            match tokio::time::timeout(ctx.auth_timeout, authenticate(&conn, &ctx)).await {
                Err(_) => close(&conn, close_code::AUTH_TIMEOUT, b"authentication timeout"),
                // `authenticate` has closed the connection already.
                Ok(Err(reject)) => tracing::info!(
                    peer = %conn.remote_address(),
                    code = reject.code,
                    "rejected connection"
                ),
                Ok(Ok(session)) => {
                    if tx.send(session).await.is_err() {
                        close(&conn, close_code::NORMAL, b"server stopped");
                    }
                }
            }
        });
    }
}

struct Reject {
    code: u32,
    reason: &'static [u8],
}

const AUTH_FAILED: Reject = Reject {
    code: close_code::AUTH_FAILED,
    reason: b"authentication failed",
};

const PROTOCOL_VIOLATION: Reject = Reject {
    code: close_code::PROTOCOL_VIOLATION,
    reason: b"protocol violation",
};

/// Closes the connection with the reject's code and passes the reject on.
///
/// The close must come while the control stream is still open: dropping the
/// stream first queues its end, which can reach the client before the close
/// and read as a closed control stream instead of a refused token.
fn refuse(conn: &Connection, reject: Reject) -> Reject {
    close(conn, reject.code, reject.reason);
    reject
}

/// Reads and checks the Hello, and answers with the server's proof. On a
/// reject, the connection is closed before the control stream is dropped (see
/// [`refuse`]).
async fn authenticate(
    conn: &Connection,
    ctx: &AuthContext,
) -> std::result::Result<Session, Reject> {
    let (mut send, recv) = conn
        .accept_bi()
        .await
        .map_err(|_| refuse(conn, PROTOCOL_VIOLATION))?;
    // The reader moves into the Session with any bytes read past the Hello.
    let mut recv = ControlReader::new(recv);
    let hello = match recv.next().await {
        Ok(ControlMessage::Hello(hello)) => hello,
        Ok(_) | Err(NetError::Protocol(_)) => return Err(refuse(conn, PROTOCOL_VIOLATION)),
        // Stream closed early or connection lost: treat as a missing proof.
        Err(_) => return Err(refuse(conn, AUTH_FAILED)),
    };
    // The proof first, so unauthenticated peers learn nothing, not even the
    // version.
    if !matches!(
        auth::verify(conn, &ctx.token, Side::Client, &hello.proof),
        Ok(true)
    ) {
        return Err(refuse(conn, AUTH_FAILED));
    }
    if hello.protocol_version != CONTROL_VERSION {
        return Err(refuse(
            conn,
            Reject {
                code: close_code::VERSION_MISMATCH,
                reason: b"unsupported protocol version",
            },
        ));
    }
    let proof =
        auth::proof(conn, &ctx.token, Side::Server).map_err(|_| refuse(conn, AUTH_FAILED))?;
    let session_id = ctx.next_session.fetch_add(1, Ordering::Relaxed);
    let ack = ControlMessage::HelloAck(HelloAck {
        protocol_version: CONTROL_VERSION,
        session_id,
        proof,
        peer_name: ctx.name.clone(),
    });
    write_message(&mut send, &ack)
        .await
        .map_err(|_| refuse(conn, PROTOCOL_VIOLATION))?;
    Ok(Session::new(
        conn.clone(),
        session_id,
        hello.peer_name,
        send,
        recv,
        None,
    ))
}

/// Client settings.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Local address, usually `[::]:0`.
    pub bind: SocketAddrV6,
    pub token: GroupToken,
    /// Name announced in Hello.
    pub name: String,
    pub transport: TransportSettings,
}

impl ClientConfig {
    pub fn new(token: GroupToken) -> Self {
        Self {
            bind: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            token,
            name: SERVER_NAME.to_owned(),
            transport: TransportSettings::default(),
        }
    }
}

/// Connects to v6cast servers.
#[derive(Debug)]
pub struct Client {
    endpoint: Endpoint,
    token: GroupToken,
    name: String,
    auth_timeout: Duration,
    buffers: SocketBuffers,
}

impl Client {
    /// Binds the local endpoint. Must run inside a Tokio runtime.
    pub fn new(config: ClientConfig) -> Result<Self> {
        check_name(&config.name)?;
        let mut client_config = quinn::ClientConfig::new(Arc::new(tls::client_crypto()?));
        // Servers never open streams towards the client.
        client_config.transport_config(Arc::new(config.transport.quinn(0)?));
        let (socket, buffers) = bind_socket(config.bind, config.transport.socket_buffer)?;
        let mut endpoint = Endpoint::new(
            EndpointConfig::default(),
            None,
            socket,
            Arc::new(TokioRuntime),
        )?;
        endpoint.set_default_client_config(client_config);
        Ok(Self {
            endpoint,
            token: config.token,
            name: config.name,
            auth_timeout: config.transport.auth_timeout,
            buffers,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddrV6> {
        v6_local_addr(&self.endpoint)
    }

    /// The UDP socket's buffers, as bound.
    pub fn socket_buffers(&self) -> SocketBuffers {
        self.buffers
    }

    /// Connects and authenticates.
    ///
    /// Returns [`NetError::AuthRejected`] when the server refuses the token,
    /// [`NetError::ServerAuthFailed`] when the server cannot prove that it
    /// knows the token, and [`NetError::VersionMismatch`] when it runs
    /// another version of v6cast.
    pub async fn connect(&self, server: SocketAddrV6) -> Result<Session> {
        let conn = self.connect_raw(server).await?;
        match tokio::time::timeout(self.auth_timeout, self.handshake(&conn)).await {
            Ok(result) => result,
            Err(_) => {
                close(&conn, close_code::AUTH_TIMEOUT, b"authentication timeout");
                Err(NetError::AuthTimeout)
            }
        }
    }

    pub(crate) async fn connect_raw(&self, server: SocketAddrV6) -> Result<Connection> {
        // An IPv4-only socket takes the plain IPv4 address.
        let server = if self.endpoint.local_addr()?.is_ipv4() {
            crate::addr::unmapped(server)
        } else {
            SocketAddr::V6(server)
        };
        self.endpoint
            .connect(server, SERVER_NAME)?
            .await
            .map_err(NetError::from_connection)
    }

    async fn handshake(&self, conn: &Connection) -> Result<Session> {
        let hello = ControlMessage::Hello(Hello {
            protocol_version: CONTROL_VERSION,
            proof: auth::proof(conn, &self.token, Side::Client)?,
            peer_name: self.name.clone(),
        });
        let (mut send, recv) = conn.open_bi().await.map_err(NetError::from_connection)?;
        write_message(&mut send, &hello).await?;
        let mut recv = ControlReader::new(recv);
        let ack = match recv.next().await? {
            ControlMessage::HelloAck(ack) => ack,
            _ => {
                close(conn, close_code::PROTOCOL_VIOLATION, b"expected HelloAck");
                return Err(NetError::UnexpectedMessage("expected HelloAck"));
            }
        };
        // Nothing the server says counts before it proved the token.
        if !auth::verify(conn, &self.token, Side::Server, &ack.proof)? {
            close(conn, close_code::AUTH_FAILED, b"authentication failed");
            return Err(NetError::ServerAuthFailed);
        }
        if ack.protocol_version != CONTROL_VERSION {
            close(
                conn,
                close_code::VERSION_MISMATCH,
                b"unsupported protocol version",
            );
            return Err(NetError::VersionMismatch);
        }
        Ok(Session::new(
            conn.clone(),
            ack.session_id,
            ack.peer_name,
            send,
            recv,
            Some(self.endpoint.clone()),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Instant;

    use bytes::Bytes;
    use v6cast_protocol::{FrameRate, Preset, PresetRequest};

    use super::*;

    /// `[::1]`, or `127.0.0.1` (mapped) where the system has no IPv6.
    pub(crate) fn loopback() -> SocketAddrV6 {
        if std::net::UdpSocket::bind("[::1]:0").is_ok() {
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0)
        } else {
            crate::addr::to_mapped(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        }
    }

    pub(crate) fn token(s: &str) -> GroupToken {
        GroupToken::new(s).unwrap()
    }

    pub(crate) fn server_with(transport: TransportSettings) -> Server {
        let mut config = ServerConfig::new(loopback(), token("correct horse battery staple"));
        config.transport = transport;
        config.name = "streamer".into();
        Server::bind(config).unwrap()
    }

    pub(crate) fn client(secret: &str) -> Client {
        let mut config = ClientConfig::new(token(secret));
        config.bind = loopback();
        config.name = "viewer".into();
        Client::new(config).unwrap()
    }

    /// Server and an authenticated session on each side.
    pub(crate) async fn pair() -> (Server, Client, Session, Session) {
        let mut server = server_with(TransportSettings::default());
        let client = client("correct horse battery staple");
        let viewer = client.connect(server.local_addr().unwrap()).await.unwrap();
        let streamer = server.accept().await.unwrap();
        (server, client, streamer, viewer)
    }

    async fn close_code_of(conn: &Connection) -> u64 {
        match tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .expect("connection was not closed")
        {
            quinn::ConnectionError::ApplicationClosed(c) => c.error_code.into_inner(),
            other => panic!("unexpected close: {other}"),
        }
    }

    /// Writes raw bytes on a new stream. The caller keeps the returned streams
    /// alive, so only the server can end the exchange.
    async fn send_raw(conn: &Connection, bytes: &[u8]) -> (quinn::SendStream, quinn::RecvStream) {
        let (mut send, recv) = conn.open_bi().await.unwrap();
        send.write_all(bytes).await.unwrap();
        (send, recv)
    }

    #[tokio::test]
    async fn a_viewer_reaches_the_host_over_ipv4() {
        let any = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
        let mut config = ServerConfig::new(any, token("correct horse battery staple"));
        config.name = "streamer".into();
        let mut server = Server::bind(config).unwrap();
        let mut config = ClientConfig::new(token("correct horse battery staple"));
        config.name = "viewer".into();
        let client = Client::new(config).unwrap();
        let port = server.local_addr().unwrap().port();
        let host = crate::addr::to_mapped(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let viewer = client.connect(host).await.unwrap();
        let streamer = server.accept().await.unwrap();
        assert_eq!(viewer.peer_name(), "streamer");
        let peer = crate::addr::unmapped(crate::addr::to_mapped(streamer.remote_address()));
        assert_eq!(peer.ip(), Ipv4Addr::LOCALHOST);
    }

    #[tokio::test]
    async fn after_close_the_server_goes_idle_once_its_peers_are_told() {
        let (server, _client, streamer, viewer) = pair().await;
        server.close();
        tokio::time::timeout(Duration::from_secs(5), server.wait_idle())
            .await
            .expect("the server did not go idle");
        assert!(streamer.connection().close_reason().is_some());
        // The close frame went out before the server went idle.
        assert_eq!(close_code_of(viewer.connection()).await, 0);
    }

    #[tokio::test]
    async fn authenticated_peers_exchange_control_and_datagrams() {
        let (server, _client, streamer, viewer) = pair().await;
        assert_eq!(streamer.session_id(), viewer.session_id());
        assert_eq!(streamer.peer_name(), "viewer");
        assert_eq!(viewer.peer_name(), "streamer");
        assert!(crate::addr::unmapped_ip(*server.local_addr().unwrap().ip()).is_loopback());
        assert!(viewer.remote_address().ip().to_canonical().is_loopback());

        let request = ControlMessage::PresetRequest(PresetRequest {
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
        });
        viewer.send_control(&request).await.unwrap();
        assert_eq!(streamer.recv_control().await.unwrap(), request);

        streamer
            .send_datagram(Bytes::from_static(b"frame fragment"))
            .unwrap();
        assert_eq!(
            &viewer.recv_datagram().await.unwrap()[..],
            b"frame fragment"
        );
        viewer.send_datagram(Bytes::from_static(b"back")).unwrap();
        assert_eq!(&streamer.recv_datagram().await.unwrap()[..], b"back");
        assert!(viewer.max_datagram_size().unwrap() >= v6cast_protocol::IPV6_SAFE_DATAGRAM);
    }

    #[tokio::test]
    async fn wrong_token_is_rejected_immediately() {
        let mut server = server_with(TransportSettings::default());
        let intruder = client("wrong horse battery staple");
        let started = Instant::now();
        let result = intruder.connect(server.local_addr().unwrap()).await;
        assert!(matches!(result, Err(NetError::AuthRejected)), "{result:?}");
        // Closed at once, not after the 5 s authentication timeout.
        assert!(started.elapsed() < Duration::from_secs(2));
        let accepted = tokio::time::timeout(Duration::from_millis(300), server.accept()).await;
        assert!(accepted.is_err(), "rejected peer must not be accepted");
    }

    /// A server endpoint without the v6cast handshake, speaking `alpn`:
    /// impostors and older servers.
    fn bare_server(alpn: &[u8]) -> Endpoint {
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(tls::server_crypto_for(alpn).unwrap()));
        config.transport_config(Arc::new(TransportSettings::default().quinn(1).unwrap()));
        Endpoint::new(
            EndpointConfig::default(),
            Some(config),
            bind_socket(loopback(), 0).unwrap().0,
            Arc::new(TokioRuntime),
        )
        .unwrap()
    }

    /// Accepts one connection and reads its first control frame, raw.
    async fn accept_hello(
        endpoint: &Endpoint,
    ) -> (Connection, quinn::SendStream, quinn::RecvStream, Vec<u8>) {
        let conn = endpoint.accept().await.unwrap().await.unwrap();
        let (send, mut recv) = conn.accept_bi().await.unwrap();
        let mut frame = vec![0u8; v6cast_protocol::control::FRAME_PREFIX_LEN];
        recv.read_exact(&mut frame).await.unwrap();
        let len = ControlMessage::body_len(frame[..].try_into().unwrap()).unwrap();
        frame.resize(frame.len() + len, 0);
        recv.read_exact(&mut frame[v6cast_protocol::control::FRAME_PREFIX_LEN..])
            .await
            .unwrap();
        (conn, send, recv, frame)
    }

    fn contains_part_of(haystack: &[u8], secret: &str) -> bool {
        haystack
            .windows(6)
            .any(|w| secret.as_bytes().windows(6).any(|s| s == w))
    }

    #[tokio::test]
    async fn an_impostor_server_learns_no_token_and_is_refused() {
        let secret = "correct horse battery staple";
        let impostor = bare_server(tls::ALPN);
        let addr = v6_local_addr(&impostor).unwrap();
        // Two impostors: one guesses the token, one echoes the client's proof.
        for echo in [false, true] {
            let viewer = client(secret);
            let connecting = tokio::spawn(async move { viewer.connect(addr).await });
            let (conn, mut send, _recv, frame) = accept_hello(&impostor).await;
            assert!(!contains_part_of(&frame, secret), "the token went out");
            let Some((ControlMessage::Hello(hello), _)) =
                ControlMessage::decode_frame(&frame).unwrap()
            else {
                panic!("expected a Hello");
            };
            let proof = if echo {
                hello.proof
            } else {
                auth::proof(&conn, &token("a guess at the group token"), Side::Server).unwrap()
            };
            let ack = ControlMessage::HelloAck(HelloAck {
                protocol_version: CONTROL_VERSION,
                session_id: 1,
                proof,
                peer_name: "host".into(),
            });
            write_message(&mut send, &ack).await.unwrap();
            let result = connecting.await.unwrap();
            assert!(
                matches!(result, Err(NetError::ServerAuthFailed)),
                "echo {echo}: {result:?}"
            );
            assert_eq!(
                close_code_of(&conn).await,
                u64::from(close_code::AUTH_FAILED)
            );
        }
    }

    #[tokio::test]
    async fn a_hello_relayed_by_a_man_in_the_middle_is_refused() {
        let mut server = server_with(TransportSettings::default());
        let mitm = bare_server(tls::ALPN);
        let addr = v6_local_addr(&mitm).unwrap();
        let viewer = client("correct horse battery staple");
        let connecting = tokio::spawn(async move { viewer.connect(addr).await });
        let (_to_viewer, _send, _recv, frame) = accept_hello(&mitm).await;
        // The viewer's Hello passed on byte for byte, on the relay's own
        // connection to the real server.
        let upstream = client("unused token for raw peers")
            .connect_raw(server.local_addr().unwrap())
            .await
            .unwrap();
        let _streams = send_raw(&upstream, &frame).await;
        assert_eq!(
            close_code_of(&upstream).await,
            u64::from(close_code::AUTH_FAILED)
        );
        let accepted = tokio::time::timeout(Duration::from_millis(300), server.accept()).await;
        assert!(accepted.is_err(), "the relayed peer was accepted");
        connecting.abort();
    }

    #[tokio::test]
    async fn a_server_of_the_previous_version_is_a_version_mismatch() {
        let old = bare_server(b"v6cast/1");
        let addr = v6_local_addr(&old).unwrap();
        let server_side = tokio::spawn(async move {
            let incoming = old.accept().await.unwrap();
            incoming.await.is_err()
        });
        let started = Instant::now();
        let result = client("correct horse battery staple").connect(addr).await;
        assert!(
            matches!(result, Err(NetError::VersionMismatch)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            server_side.await.unwrap(),
            "the old server took the handshake"
        );
    }

    #[tokio::test]
    async fn a_zero_proof_is_rejected() {
        let server = server_with(TransportSettings::default());
        let raw = client("unused token for raw peers")
            .connect_raw(server.local_addr().unwrap())
            .await
            .unwrap();
        let hello = ControlMessage::Hello(Hello {
            protocol_version: CONTROL_VERSION,
            proof: [0; v6cast_protocol::control::PROOF_LEN],
            peer_name: String::new(),
        });
        let _streams = send_raw(&raw, &hello.encode_frame().unwrap()).await;
        assert_eq!(
            close_code_of(&raw).await,
            u64::from(close_code::AUTH_FAILED)
        );
    }

    #[tokio::test]
    async fn silent_peer_is_closed_after_the_auth_timeout() {
        let server = server_with(TransportSettings {
            auth_timeout: Duration::from_millis(200),
            ..TransportSettings::default()
        });
        let raw = client("unused token for raw peers")
            .connect_raw(server.local_addr().unwrap())
            .await
            .unwrap();
        assert_eq!(
            close_code_of(&raw).await,
            u64::from(close_code::AUTH_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn non_hello_first_message_is_a_protocol_violation() {
        let server = server_with(TransportSettings::default());
        let addr = server.local_addr().unwrap();
        let request = ControlMessage::PresetRequest(PresetRequest {
            preset: Preset::P720,
            frame_rate: FrameRate::Fps30,
        });
        let cases: [Vec<u8>; 2] = [
            request.encode_frame().unwrap(),
            vec![0, 0, 0, 3, 0xee, 1, 2],
        ];
        for bytes in cases {
            let raw = client("unused token for raw peers")
                .connect_raw(addr)
                .await
                .unwrap();
            let _streams = send_raw(&raw, &bytes).await;
            assert_eq!(
                close_code_of(&raw).await,
                u64::from(close_code::PROTOCOL_VIOLATION)
            );
        }
    }

    #[tokio::test]
    async fn right_token_with_other_version_is_refused() {
        let server = server_with(TransportSettings::default());
        let raw = client("unused token for raw peers")
            .connect_raw(server.local_addr().unwrap())
            .await
            .unwrap();
        let proof = auth::proof(&raw, &token("correct horse battery staple"), Side::Client);
        let hello = ControlMessage::Hello(Hello {
            protocol_version: CONTROL_VERSION + 1,
            proof: proof.unwrap(),
            peer_name: String::new(),
        });
        let _streams = send_raw(&raw, &hello.encode_frame().unwrap()).await;
        assert_eq!(
            close_code_of(&raw).await,
            u64::from(close_code::VERSION_MISMATCH)
        );
    }

    #[tokio::test]
    async fn every_client_gets_its_own_session() {
        let mut server = server_with(TransportSettings::default());
        let addr = server.local_addr().unwrap();
        let a = client("correct horse battery staple")
            .connect(addr)
            .await
            .unwrap();
        let b = client("correct horse battery staple")
            .connect(addr)
            .await
            .unwrap();
        let s1 = server.accept().await.unwrap();
        let s2 = server.accept().await.unwrap();
        assert_ne!(a.session_id(), b.session_id());
        let mut server_ids = [s1.session_id(), s2.session_id()];
        server_ids.sort_unstable();
        let mut client_ids = [a.session_id(), b.session_id()];
        client_ids.sort_unstable();
        assert_eq!(server_ids, client_ids);
    }

    #[tokio::test]
    async fn dropped_server_refuses_new_clients() {
        let (server, _client, streamer, _viewer) = pair().await;
        let addr = server.local_addr().unwrap();
        drop(server);
        // The accepted session is closed with the server.
        let reason = tokio::time::timeout(Duration::from_secs(2), streamer.closed())
            .await
            .expect("session outlived the server");
        assert!(matches!(
            reason,
            NetError::ClosedByPeer { .. } | NetError::Connection(_)
        ));
        // A new client is refused at once instead of waiting for the idle timeout.
        let started = Instant::now();
        let late = client("correct horse battery staple").connect(addr).await;
        assert!(late.is_err(), "connected to a dropped server");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "refusal took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bigger_socket_buffers_are_asked_for_and_never_shrink() {
        let any = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
        let (_a, system) = bind_socket(any, 0).unwrap();
        let (_b, asked) = bind_socket(any, 4 * 1024 * 1024).unwrap();
        assert!(system.receive > 0 && system.send > 0, "{system:?}");
        assert!(asked.receive >= system.receive, "{asked:?} vs {system:?}");
        assert!(asked.send >= system.send, "{asked:?} vs {system:?}");
        // Windows takes the size as asked; Linux caps it at rmem_max.
        if cfg!(windows) {
            assert!(asked.receive >= 4 * 1024 * 1024, "{asked:?}");
        }
    }

    #[test]
    fn invalid_settings_are_refused() {
        let t = TransportSettings {
            keep_alive: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(5),
            ..TransportSettings::default()
        };
        assert!(t.quinn(1).is_err());
        assert!(check_name(&"x".repeat(65)).is_err());
    }
}

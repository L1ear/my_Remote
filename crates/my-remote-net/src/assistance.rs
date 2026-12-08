use crate::doh::resolve_ipv4_doh;
use crate::nic_filter::{enumerate_nics, select_best_physical_nic};
use crate::quic_transport::{QuicConnection, QuicViewerClient};
use crate::stun_probe::{
    build_stun_binding_request, create_physical_udp_socket, parse_stun_mapped_addr,
    DEFAULT_STUN_HOSTS,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use my_remote_proto::assistance::{
    sanitize_candidates, valid_hex, ClientSignal, ServerSignal, ASSISTANCE_PATH,
    CODE_LIFETIME_SECONDS, MAX_DATAGRAM_SIZE, MAX_MESSAGE_SIZE, PUNCH_NONCE_HEX_LEN,
};
use my_remote_proto::LinkMode;
use rand::{rngs::OsRng, RngCore};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::oneshot,
    task::JoinHandle,
    time::{interval, timeout, Instant},
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};
use url::{Host, Url};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
pub const P2P_GATHER_TIMEOUT: Duration = Duration::from_millis(1000);
pub const P2P_PUNCH_TIMEOUT: Duration = Duration::from_millis(2400);
pub const P2P_QUIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
pub const RELAY_QUIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Byte 0 is 0x00 (QUIC fixed bit 0x40 is 0), so punch probes never collide with QUIC packets.
const PUNCH_MAGIC: [u8; 5] = [0x00, b'L', b'D', b'H', b'P'];
const ROLE_HOST_PROBE: u8 = 0x01;
const ROLE_VIEWER_PROBE: u8 = 0x02;
const ROLE_HOST_ACK: u8 = 0x03;
const ROLE_VIEWER_ACK: u8 = 0x04;
const PUNCH_PACKET_LEN: usize = 5 + 1 + 16;

pub struct AssistanceSocket(WebSocketStream<MaybeTlsStream<TcpStream>>);

pub struct ApprovedAssistance {
    pub socket: AssistanceSocket,
    pub fingerprint: String,
    pub token: String,
    pub peer_candidates: Vec<SocketAddr>,
    pub punch_nonce: Option<String>,
}

pub struct P2pCandidateSocket {
    pub socket: UdpSocket,
    pub candidates: Vec<SocketAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchRole {
    Host,
    Viewer,
}

/// Viewer-side assistance connection: P2P direct (or LAN) when hole punching succeeds,
/// seamlessly falling back to the WebSocket datagram relay otherwise.
pub struct ViewerAssistanceSession {
    pub connection: QuicConnection,
    pub token: String,
    pub link_mode: LinkMode,
    relay_task: Option<JoinHandle<()>>,
}

impl Drop for ViewerAssistanceSession {
    fn drop(&mut self) {
        if let Some(task) = self.relay_task.take() {
            task.abort();
        }
    }
}

pub fn is_loopback_endpoint(server: &str) -> bool {
    let Ok(url) = Url::parse(server.trim()) else {
        return false;
    };
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        _ => false,
    }
}

fn websocket_url(server: &str) -> Result<Url> {
    let mut url = Url::parse(server.trim()).context("请输入协助服务器地址")?;
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        _ => false,
    };
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" if loopback => "ws",
        _ => bail!("协助服务器需要 HTTPS"),
    };
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "请输入协助服务器的根地址"
    );
    url.set_scheme(scheme)
        .map_err(|_| anyhow!("无效的协助服务器地址"))?;
    url.set_path(ASSISTANCE_PATH);
    Ok(url)
}

impl AssistanceSocket {
    pub async fn connect(server: &str) -> Result<Self> {
        let url = websocket_url(server)?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_SIZE))
            .max_frame_size(Some(MAX_MESSAGE_SIZE));
        let (socket, _) = timeout(
            Duration::from_secs(12),
            connect_async_with_config(url.as_str(), Some(config), true),
        )
        .await
        .context("连接协助服务器超时")?
        .context("连接协助服务器失败")?;
        Ok(Self(socket))
    }

    pub async fn send(&mut self, signal: ClientSignal) -> Result<()> {
        let text = serde_json::to_string(&signal)?;
        timeout(IO_TIMEOUT, self.0.send(Message::Text(text.into()))).await??;
        Ok(())
    }

    pub async fn receive(&mut self) -> Result<ServerSignal> {
        while let Some(message) = self.0.next().await {
            match message? {
                Message::Text(text) => {
                    return match serde_json::from_str(text.as_str())? {
                        ServerSignal::Error { message } => bail!("{message}"),
                        signal => Ok(signal),
                    };
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => break,
                _ => bail!("协助服务器发送了无效的信令"),
            }
        }
        bail!("协助连接已结束")
    }

    pub async fn close(mut self) {
        let _ = timeout(Duration::from_millis(300), self.0.send(Message::Close(None))).await;
    }

    /// The connected UDP socket can only send to the local QUIC endpoint.
    pub async fn forward(self, socket: UdpSocket) -> Result<()> {
        self.forward_with_candidates(socket, None).await
    }

    /// Same as `forward`, while also surfacing an optional P2P `PeerCandidates` signal
    /// forwarded by the assistance server during the P2P-vs-relay race.
    pub async fn forward_with_candidates(
        self,
        socket: UdpSocket,
        mut peer_candidates_tx: Option<oneshot::Sender<Vec<SocketAddr>>>,
    ) -> Result<()> {
        let (mut outbound, mut inbound) = self.0.split();
        let send = async {
            let mut datagram = [0; MAX_DATAGRAM_SIZE + 1];
            loop {
                let size = socket.recv(&mut datagram).await?;
                ensure!(size <= MAX_DATAGRAM_SIZE, "协助数据包过大");
                timeout(
                    IO_TIMEOUT,
                    outbound.send(Message::Binary(datagram[..size].to_vec().into())),
                )
                .await??;
            }
        };
        let receive = async {
            while let Some(message) = inbound.next().await {
                match message? {
                    Message::Binary(datagram) if datagram.len() <= MAX_DATAGRAM_SIZE => {
                        socket.send(&datagram).await?;
                    }
                    Message::Text(text) => {
                        if let Ok(ServerSignal::PeerCandidates { candidates }) =
                            serde_json::from_str::<ServerSignal>(text.as_str())
                        {
                            if let Some(tx) = peer_candidates_tx.take() {
                                let _ = tx.send(candidates);
                            }
                        }
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => break,
                    _ => bail!("协助服务器发送了无效的数据包"),
                }
            }
            Ok(())
        };
        tokio::select! {
            result = send => result,
            result = receive => result,
        }
    }
}

/// Request a session using the one-time code (legacy signature preserved).
pub async fn request(
    endpoint: &str,
    code: String,
    name: String,
) -> Result<(AssistanceSocket, String, String)> {
    let approved = request_approval(endpoint, code, name).await?;
    Ok((approved.socket, approved.fingerprint, approved.token))
}

/// Request host approval using the one-time code, returning TLS pin, QUIC token,
/// and optional host P2P UDP candidates + punch nonce.
pub async fn request_approval(
    endpoint: &str,
    code: String,
    name: String,
) -> Result<ApprovedAssistance> {
    let mut relay = AssistanceSocket::connect(endpoint).await?;
    relay.send(ClientSignal::Join { code, name }).await?;
    let response = timeout(Duration::from_secs(CODE_LIFETIME_SECONDS), relay.receive())
        .await
        .context("等待被控端确认超时")??;
    let ServerSignal::Approved {
        fingerprint,
        token,
        candidates,
        punch_nonce,
    } = response
    else {
        bail!("协助申请未获同意");
    };
    let allow_loopback = is_loopback_endpoint(endpoint);
    let peer_candidates = sanitize_candidates(candidates, allow_loopback);
    let punch_nonce = punch_nonce.filter(|n| valid_hex(n, PUNCH_NONCE_HEX_LEN));
    Ok(ApprovedAssistance {
        socket: relay,
        fingerprint,
        token,
        peer_candidates,
        punch_nonce,
    })
}

/// Establish a viewer QUIC connection from an approved assistance invitation:
/// tries direct UDP hole punching first and automatically falls back to the
/// WebSocket relay if NAT traversal or direct QUIC handshake fails.
pub async fn establish_viewer(
    mut approved: ApprovedAssistance,
    endpoint: &str,
) -> Result<ViewerAssistanceSession> {
    let allow_loopback = is_loopback_endpoint(endpoint);
    if let Some(nonce) = approved.punch_nonce.clone() {
        if !approved.peer_candidates.is_empty() {
            match try_viewer_p2p(
                &mut approved.socket,
                &approved.fingerprint,
                &nonce,
                &approved.peer_candidates,
                allow_loopback,
            )
            .await
            {
                Ok((connection, peer_addr)) => {
                    tracing::info!("临时协助 P2P 打洞直连成功: {}", peer_addr);
                    approved.socket.close().await;
                    return Ok(ViewerAssistanceSession {
                        connection,
                        token: approved.token,
                        link_mode: classify_direct_link_mode(peer_addr),
                        relay_task: None,
                    });
                }
                Err(err) => {
                    tracing::info!("临时协助 P2P 直连未通，自动回退 WebSocket 中继: {err:#}");
                }
            }
        }
    }

    let client = QuicViewerClient::new_pinned(&approved.fingerprint)?;
    let client_loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, client.local_addr()?.port()));
    let bridge = bind_bridge(client_loopback).await?;
    let bridge_addr = bridge.local_addr()?;
    let relay_socket = approved.socket;
    let relay_task = tokio::spawn(async move {
        if let Err(err) = relay_socket.forward(bridge).await {
            tracing::debug!("临时协助中继通道结束: {err:#}");
        }
    });
    let connection = match timeout(RELAY_QUIC_CONNECT_TIMEOUT, client.connect(bridge_addr)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            relay_task.abort();
            return Err(err).context("通过协助中继连接电脑失败");
        }
        Err(_) => {
            relay_task.abort();
            bail!("通过协助中继连接电脑超时");
        }
    };
    Ok(ViewerAssistanceSession {
        connection,
        token: approved.token,
        link_mode: LinkMode::CloudRelay {
            endpoint: endpoint.to_owned(),
        },
        relay_task: Some(relay_task),
    })
}

async fn try_viewer_p2p(
    relay: &mut AssistanceSocket,
    fingerprint: &str,
    nonce: &str,
    host_candidates: &[SocketAddr],
    allow_loopback: bool,
) -> Result<(QuicConnection, SocketAddr)> {
    let p2p = prepare_p2p_socket(allow_loopback).await?;
    if p2p.candidates.is_empty() {
        bail!("未采集到本机 UDP 候选地址");
    }
    relay
        .send(ClientSignal::Candidates {
            candidates: p2p.candidates,
        })
        .await?;
    let peer_addr = punch_udp(
        &p2p.socket,
        PunchRole::Viewer,
        nonce,
        host_candidates,
        P2P_PUNCH_TIMEOUT,
    )
    .await?;
    let std_udp = p2p.socket.into_std()?;
    let client = QuicViewerClient::from_udp_socket_pinned(std_udp, fingerprint)?;
    let connection = timeout(P2P_QUIC_CONNECT_TIMEOUT, client.connect(peer_addr))
        .await
        .context("P2P 直连 QUIC 握手超时")??;
    Ok((connection, peer_addr))
}

pub fn generate_punch_nonce() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

pub fn classify_direct_link_mode(peer: SocketAddr) -> LinkMode {
    match peer.ip() {
        IpAddr::V4(v4) if v4.is_private() || v4.is_loopback() => LinkMode::LanDirect,
        IpAddr::V6(v6) if v6.is_loopback() => LinkMode::LanDirect,
        _ => LinkMode::P2pDirect,
    }
}

/// Bind a physical-NIC-preferred IPv4 UDP socket and collect both public STUN
/// mapped candidates and local LAN candidates for hole punching.
pub async fn prepare_p2p_socket(include_loopback: bool) -> Result<P2pCandidateSocket> {
    let (socket, physical_ip) = bind_p2p_udp_socket(include_loopback).await?;
    let local_port = socket.local_addr()?.port();
    let mut candidates = Vec::new();

    if include_loopback {
        candidates.push(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            local_port,
        )));
    } else {
        // Query STUN servers over THIS exact UDP socket so the NAT mapping matches.
        if let Ok(stun_addrs) = timeout(P2P_GATHER_TIMEOUT, query_stun_candidates(&socket)).await {
            candidates.extend(stun_addrs);
        }
        if let Some(ip) = physical_ip {
            candidates.push(SocketAddr::V4(SocketAddrV4::new(ip, local_port)));
        }
        if let Ok(nics) = enumerate_nics() {
            for nic in nics {
                if nic.is_physical && !nic.ipv4.is_loopback() && !nic.ipv4.is_link_local() {
                    candidates.push(SocketAddr::V4(SocketAddrV4::new(nic.ipv4, local_port)));
                }
            }
        }
    }

    let candidates = sanitize_candidates(candidates, include_loopback);
    Ok(P2pCandidateSocket { socket, candidates })
}

async fn bind_p2p_udp_socket(include_loopback: bool) -> Result<(UdpSocket, Option<Ipv4Addr>)> {
    if include_loopback {
        let sock = UdpSocket::bind("127.0.0.1:0").await?;
        return Ok((sock, None));
    }
    if let Ok(nic) = select_best_physical_nic() {
        if let Ok(std_sock) = create_physical_udp_socket(&nic) {
            let _ = std_sock.set_read_timeout(None);
            let _ = std_sock.set_write_timeout(None);
            if std_sock.set_nonblocking(true).is_ok() {
                if let Ok(tokio_sock) = UdpSocket::from_std(std_sock) {
                    return Ok((tokio_sock, Some(nic.ipv4)));
                }
            }
        }
    }
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    Ok((sock, None))
}

async fn query_stun_candidates(socket: &UdpSocket) -> Vec<SocketAddr> {
    let mut stun_targets = Vec::new();
    for &(host, port) in DEFAULT_STUN_HOSTS {
        let resolved = match resolve_ipv4_doh(host).await {
            Ok(ips) if !ips.is_empty() => Some(ips[0]),
            _ => tokio::net::lookup_host((host, port))
                .await
                .ok()
                .and_then(|mut it| {
                    it.find_map(|addr| match addr {
                        SocketAddr::V4(v4) => {
                            let o = v4.ip().octets();
                            let fake_ip = o[0] == 198 && (o[1] == 18 || o[1] == 19);
                            (!fake_ip).then_some(*v4.ip())
                        }
                        SocketAddr::V6(_) => None,
                    })
                }),
        };
        if let Some(ip) = resolved {
            stun_targets.push(SocketAddrV4::new(ip, port));
        }
    }
    if stun_targets.is_empty() {
        return Vec::new();
    }

    let mut pending = Vec::new();
    for target in stun_targets {
        let (req, tx_id) = build_stun_binding_request();
        if socket.send_to(&req, SocketAddr::V4(target)).await.is_ok() {
            pending.push((target, tx_id));
        }
    }
    if pending.is_empty() {
        return Vec::new();
    }

    let mut mapped: Vec<SocketAddrV4> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(650);
    let mut buf = [0u8; 512];
    while mapped.len() < pending.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let Ok(Ok((len, _))) = timeout(remaining, socket.recv_from(&mut buf)).await else {
            break;
        };
        for &(_, ref tx_id) in &pending {
            if let Some(addr) = parse_stun_mapped_addr(&buf[..len], tx_id) {
                if !mapped.contains(&addr) {
                    mapped.push(addr);
                }
                break;
            }
        }
    }

    let mut out: Vec<SocketAddr> = mapped.iter().copied().map(SocketAddr::V4).collect();
    // If two STUN servers observe small sequential port delta (predictable symmetric NAT),
    // add the next two predicted ports to improve cone<->symmetric hit rate.
    if mapped.len() >= 2 && mapped[0].ip() == mapped[1].ip() && mapped[0].port() != mapped[1].port()
    {
        let delta = i32::from(mapped[1].port()) - i32::from(mapped[0].port());
        if (1..=8).contains(&delta.abs()) {
            let base = i32::from(mapped[1].port());
            for step in 1..=2 {
                let predicted = base + delta * step;
                if (1..=65535).contains(&predicted) {
                    out.push(SocketAddr::V4(SocketAddrV4::new(
                        *mapped[1].ip(),
                        predicted as u16,
                    )));
                }
            }
        }
    }
    out
}

fn decode_nonce16(nonce_hex: &str) -> Result<[u8; 16]> {
    ensure!(
        valid_hex(nonce_hex, PUNCH_NONCE_HEX_LEN),
        "无效的 P2P 打洞随机串"
    );
    let mut out = [0u8; 16];
    for (idx, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&nonce_hex[idx * 2..idx * 2 + 2], 16)
            .context("解析 P2P 打洞随机串失败")?;
    }
    Ok(out)
}

fn build_punch_packet(role_byte: u8, nonce: &[u8; 16]) -> [u8; PUNCH_PACKET_LEN] {
    let mut pkt = [0u8; PUNCH_PACKET_LEN];
    pkt[..5].copy_from_slice(&PUNCH_MAGIC);
    pkt[5] = role_byte;
    pkt[6..22].copy_from_slice(nonce);
    pkt
}

/// Simultaneous UDP hole-punching handshake over `socket`.
/// Completes once both sides have confirmed bidirectional reachability (`PROBE` -> `ACK`).
pub async fn punch_udp(
    socket: &UdpSocket,
    role: PunchRole,
    nonce_hex: &str,
    peer_candidates: &[SocketAddr],
    punch_timeout: Duration,
) -> Result<SocketAddr> {
    ensure!(!peer_candidates.is_empty(), "对端未提供 P2P 候选地址");
    let nonce = decode_nonce16(nonce_hex)?;
    let (my_probe, my_ack, expect_probe, expect_ack) = match role {
        PunchRole::Host => (
            build_punch_packet(ROLE_HOST_PROBE, &nonce),
            build_punch_packet(ROLE_HOST_ACK, &nonce),
            ROLE_VIEWER_PROBE,
            ROLE_VIEWER_ACK,
        ),
        PunchRole::Viewer => (
            build_punch_packet(ROLE_VIEWER_PROBE, &nonce),
            build_punch_packet(ROLE_VIEWER_ACK, &nonce),
            ROLE_HOST_PROBE,
            ROLE_HOST_ACK,
        ),
    };

    for &addr in peer_candidates {
        let _ = socket.send_to(&my_probe, addr).await;
    }

    let deadline = Instant::now() + punch_timeout;
    let mut tick = interval(Duration::from_millis(80));
    tick.tick().await;
    let mut confirmed_peer: Option<SocketAddr> = None;
    let mut buf = [0u8; 256];

    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            bail!("UDP P2P 打洞超时");
        };
        tokio::select! {
            biased;
            recv = timeout(remaining, socket.recv_from(&mut buf)) => {
                let Ok(res) = recv else {
                    bail!("UDP P2P 打洞超时");
                };
                let Ok((len, src)) = res else {
                    // On Windows, sending to a closed candidate triggers WSAECONNRESET (10054) on recv_from;
                    // keep probing other candidates until the punch deadline expires.
                    continue;
                };
                if len != PUNCH_PACKET_LEN || buf[..5] != PUNCH_MAGIC || buf[6..22] != nonce {
                    continue;
                }
                let kind = buf[5];
                if kind == expect_probe {
                    confirmed_peer = Some(src);
                    let _ = socket.send_to(&my_ack, src).await;
                } else if kind == expect_ack {
                    // Send a short burst of final ACKs so the peer transitions promptly too.
                    for i in 0..3 {
                        let _ = socket.send_to(&my_ack, src).await;
                        if i < 2 {
                            tokio::time::sleep(Duration::from_millis(15)).await;
                        }
                    }
                    return Ok(src);
                }
            }
            _ = tick.tick() => {
                if let Some(peer) = confirmed_peer {
                    let _ = socket.send_to(&my_ack, peer).await;
                }
                for &addr in peer_candidates {
                    let _ = socket.send_to(&my_probe, addr).await;
                }
            }
        }
    }
}

pub async fn bind_bridge(peer: SocketAddr) -> Result<UdpSocket> {
    ensure!(peer.ip().is_loopback(), "协助桥接目标必须是本机");
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(peer).await?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic_transport::{HostTlsMaterial, QuicHostServer};

    #[test]
    fn assistance_endpoint_requires_tls_except_on_loopback() {
        assert_eq!(
            websocket_url("https://assist.example.test")
                .unwrap()
                .as_str(),
            "wss://assist.example.test/v1/assistance"
        );
        assert!(websocket_url("http://assist.example.test").is_err());
        assert!(websocket_url("https://user:pass@assist.example.test").is_err());
        assert!(websocket_url("http://127.0.0.1:8787").is_ok());
        assert!(is_loopback_endpoint("http://127.0.0.1:8787"));
        assert!(!is_loopback_endpoint("https://assist.example.test"));
    }

    #[test]
    fn legacy_allow_and_approved_signals_deserialize_without_p2p_fields() {
        let allow: ClientSignal =
            serde_json::from_str(r#"{"type":"allow","fingerprint":"aa","token":"bb"}"#).unwrap();
        assert!(matches!(
            allow,
            ClientSignal::Allow {
                candidates,
                punch_nonce: None,
                ..
            } if candidates.is_empty()
        ));

        let approved: ServerSignal =
            serde_json::from_str(r#"{"type":"approved","fingerprint":"aa","token":"bb"}"#)
                .unwrap();
        assert!(matches!(
            approved,
            ServerSignal::Approved {
                candidates,
                punch_nonce: None,
                ..
            } if candidates.is_empty()
        ));
    }

    #[tokio::test]
    async fn simultaneous_udp_punch_upgrades_directly_to_pinned_quic() -> Result<()> {
        let host_p2p = prepare_p2p_socket(true).await?;
        let viewer_p2p = prepare_p2p_socket(true).await?;
        let nonce = generate_punch_nonce();
        let host_cands = host_p2p.candidates.clone();
        let viewer_cands = viewer_p2p.candidates.clone();

        let (host_res, viewer_res) = tokio::join!(
            punch_udp(
                &host_p2p.socket,
                PunchRole::Host,
                &nonce,
                &viewer_cands,
                Duration::from_secs(3),
            ),
            punch_udp(
                &viewer_p2p.socket,
                PunchRole::Viewer,
                &nonce,
                &host_cands,
                Duration::from_secs(3),
            ),
        );
        let viewer_seen_by_host = host_res?;
        let host_seen_by_viewer = viewer_res?;
        assert_eq!(viewer_seen_by_host, viewer_p2p.socket.local_addr()?);
        assert_eq!(host_seen_by_viewer, host_p2p.socket.local_addr()?);

        let material = HostTlsMaterial::generate_self_signed()?;
        let fingerprint = material.certificate_fingerprint().to_owned();
        let server =
            QuicHostServer::from_udp_socket_with_material(host_p2p.socket.into_std()?, &material)?;
        let client =
            QuicViewerClient::from_udp_socket_pinned(viewer_p2p.socket.into_std()?, &fingerprint)?;

        let host_task = async {
            let incoming = server.accept().await.context("server closed")?;
            let conn = incoming.await?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            assert_eq!(rx.read_to_end(32).await?, b"p2p-hi");
            tx.write_all(b"p2p-ok").await?;
            tx.finish()?;
            let _ = conn.closed().await;
            Ok::<_, anyhow::Error>(())
        };
        let viewer_task = async {
            let conn = client.connect(host_seen_by_viewer).await?;
            let (mut tx, mut rx) = conn.open_bi().await?;
            tx.write_all(b"p2p-hi").await?;
            tx.finish()?;
            assert_eq!(rx.read_to_end(32).await?, b"p2p-ok");
            conn.close(0u32.into(), b"done");
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(host_task, viewer_task)
        })
        .await??;
        Ok(())
    }
}

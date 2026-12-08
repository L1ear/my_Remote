use anyhow::Result;
use axum::{
    extract::{
        connect_info::ConnectInfo,
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use my_remote_proto::assistance::{
    sanitize_candidates, valid_code, valid_hex, ClientSignal, ServerSignal, ASSISTANCE_PATH,
    CODE_LIFETIME_SECONDS, MAX_DATAGRAM_SIZE, MAX_MESSAGE_SIZE, PUNCH_NONCE_HEX_LEN,
};
use rand::{rngs::OsRng, Rng};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
    time::{interval, timeout, timeout_at},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const RATE_WINDOW: Duration = Duration::from_secs(60);
const IP_LIMIT: usize = 12;
const TOTAL_LIMIT: usize = 600;

#[derive(Parser)]
#[command(about = "Lucidesk temporary assistance pairing and encrypted datagram relay")]
struct Args {
    /// Private listener address. Terminate HTTPS at a reverse proxy.
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Accept X-Real-IP from a loopback reverse proxy that overwrites the header.
    #[arg(long)]
    trust_local_proxy: bool,
}

#[derive(Clone)]
struct RelayState {
    pending: Arc<Mutex<HashMap<String, Option<oneshot::Sender<JoinRequest>>>>>,
    connections: Arc<Semaphore>,
    rate: Arc<Mutex<RateWindow>>,
    trust_local_proxy: bool,
}

struct RateWindow {
    start: Instant,
    per_ip: HashMap<IpAddr, usize>,
    total: usize,
}

impl RateWindow {
    fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        if now.duration_since(self.start) >= RATE_WINDOW {
            self.start = now;
            self.per_ip.clear();
            self.total = 0;
        }
        if self.total >= TOTAL_LIMIT {
            return false;
        }
        let count = self.per_ip.entry(ip).or_default();
        if *count >= IP_LIMIT {
            return false;
        }
        *count += 1;
        self.total += 1;
        true
    }
}

struct Invitation {
    state: RelayState,
    code: String,
}

impl Drop for Invitation {
    fn drop(&mut self) {
        self.state.pending.lock().unwrap().remove(&self.code);
    }
}

struct JoinRequest {
    socket: WebSocket,
    name: String,
    is_loopback: bool,
    _permit: OwnedSemaphorePermit,
}

impl RelayState {
    fn new(trust_local_proxy: bool) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            connections: Arc::new(Semaphore::new(256)),
            rate: Arc::new(Mutex::new(RateWindow {
                start: Instant::now(),
                per_ip: HashMap::new(),
                total: 0,
            })),
            trust_local_proxy,
        }
    }

    fn invite(&self) -> (Invitation, oneshot::Receiver<JoinRequest>) {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.pending.lock().unwrap();
        let code = loop {
            let code = format!("{:08}", OsRng.gen_range(0..100_000_000));
            if let std::collections::hash_map::Entry::Vacant(entry) = pending.entry(code.clone()) {
                entry.insert(Some(tx));
                break code;
            }
        };
        (
            Invitation {
                state: self.clone(),
                code,
            },
            rx,
        )
    }

    fn claim(&self, code: &str) -> Option<oneshot::Sender<JoinRequest>> {
        self.pending.lock().unwrap().get_mut(code)?.take()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    println!(
        "Lucidesk assistance relay listening on {}",
        listener.local_addr()?
    );
    axum::serve(
        listener,
        router(args.trust_local_proxy).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn router(trust_local_proxy: bool) -> Router {
    Router::new()
        .route(ASSISTANCE_PATH, get(upgrade))
        .with_state(RelayState::new(trust_local_proxy))
}

async fn upgrade(
    State(state): State<RelayState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if headers.contains_key(axum::http::header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let proxy_ip = if state.trust_local_proxy && peer.ip().is_loopback() {
        headers
            .get("x-real-ip")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<IpAddr>().ok())
    } else {
        None
    };
    let ip = proxy_ip.unwrap_or_else(|| peer.ip()).to_canonical();
    if !state.rate.lock().unwrap().allow(ip, Instant::now()) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let Ok(permit) = state.connections.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(MAX_MESSAGE_SIZE)
        .max_frame_size(MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| handle(socket, state, ip.is_loopback(), permit))
        .into_response()
}

async fn handle(
    mut socket: WebSocket,
    state: RelayState,
    is_loopback: bool,
    permit: OwnedSemaphorePermit,
) {
    match timeout(HANDSHAKE_TIMEOUT, read_signal(&mut socket)).await {
        Ok(Some(ClientSignal::Share)) => share(socket, state, is_loopback, permit).await,
        Ok(Some(ClientSignal::Join { code, name })) if valid_code(&code) => {
            if let Some(tx) = state.claim(&code) {
                let name: String = name
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(64)
                    .collect();
                let _ = tx.send(JoinRequest {
                    socket,
                    name,
                    is_loopback,
                    _permit: permit,
                });
            } else {
                send_error(&mut socket, "远控码无效、已使用或已过期").await;
            }
        }
        _ => send_error(&mut socket, "协助请求无效").await,
    }
}

async fn share(
    mut host: WebSocket,
    state: RelayState,
    host_is_loopback: bool,
    _permit: OwnedSemaphorePermit,
) {
    let (invitation, joined) = state.invite();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(CODE_LIFETIME_SECONDS);
    if !send_signal(
        &mut host,
        ServerSignal::Invitation {
            code: invitation.code.clone(),
        },
    )
    .await
    {
        return;
    }

    // Keep the reverse proxy connection alive while the user shares the code.
    let mut heartbeat = interval(Duration::from_secs(15));
    let mut joined = joined;
    let mut request = loop {
        tokio::select! {
            result = &mut joined => match result {
                Ok(request) => break request,
                Err(_) => return,
            },
            _ = read_signal(&mut host) => return,
            _ = tokio::time::sleep_until(deadline) => {
                send_error(&mut host, "远控码已过期").await;
                return;
            }
            _ = heartbeat.tick() => {
                if !send_message(&mut host, Message::Ping(Vec::new().into())).await {
                    return;
                }
            }
        }
    };

    if !send_signal(&mut host, ServerSignal::Request { name: request.name }).await {
        return;
    }

    let decision = timeout_at(
        deadline,
        wait_for_decision(&mut host, &mut request.socket, heartbeat),
    )
    .await;
    let Ok(Some(ClientSignal::Allow {
        fingerprint,
        token,
        candidates,
        punch_nonce,
    })) = decision
    else {
        send_error(&mut request.socket, "被控端拒绝、取消或未及时确认").await;
        return;
    };
    if tokio::time::Instant::now() >= deadline {
        send_error(&mut host, "远控码已过期").await;
        send_error(&mut request.socket, "远控码已过期").await;
        return;
    }
    let valid_nonce = punch_nonce
        .as_deref()
        .map_or(true, |nonce| valid_hex(nonce, PUNCH_NONCE_HEX_LEN));
    if !valid_hex(&fingerprint, 64) || !valid_hex(&token, 32) || !valid_nonce {
        send_error(&mut host, "会话凭据无效").await;
        send_error(&mut request.socket, "会话凭据无效").await;
        return;
    }
    let allow_loopback = host_is_loopback && request.is_loopback;
    let candidates = sanitize_candidates(candidates, allow_loopback);

    // Put the host in relay mode before exposing the certificate pin and token.
    if send_signal(&mut host, ServerSignal::Ready).await
        && send_signal(
            &mut request.socket,
            ServerSignal::Approved {
                fingerprint,
                token,
                candidates,
                punch_nonce,
            },
        )
        .await
    {
        relay(host, request.socket, allow_loopback).await;
    }
}

async fn wait_for_decision(
    host: &mut WebSocket,
    viewer: &mut WebSocket,
    mut heartbeat: tokio::time::Interval,
) -> Option<ClientSignal> {
    loop {
        tokio::select! {
            decision = read_signal(host) => return decision,
            _ = read_signal(viewer) => return None,
            _ = heartbeat.tick() => {
                let ping = Message::Ping(Vec::new().into());
                if !send_message(host, ping.clone()).await || !send_message(viewer, ping).await {
                    return None;
                }
            }
        }
    }
}

async fn read_signal(socket: &mut WebSocket) -> Option<ClientSignal> {
    while let Some(Ok(message)) = socket.next().await {
        match message {
            Message::Text(text) => return serde_json::from_str(text.as_str()).ok(),
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return None,
        }
    }
    None
}

async fn send_message(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn send_signal(socket: &mut WebSocket, signal: ServerSignal) -> bool {
    let Ok(text) = serde_json::to_string(&signal) else {
        return false;
    };
    send_message(socket, Message::Text(text.into())).await
}

async fn send_error(socket: &mut WebSocket, message: &str) {
    send_signal(
        socket,
        ServerSignal::Error {
            message: message.into(),
        },
    )
    .await;
    send_message(socket, Message::Close(None)).await;
}

async fn relay(host: WebSocket, viewer: WebSocket, allow_loopback: bool) {
    let (host_out, host_in) = host.split();
    let (viewer_out, viewer_in) = viewer.split();
    tokio::select! {
        _ = relay_one_way(host_in, viewer_out, allow_loopback) => {}
        _ = relay_one_way(viewer_in, host_out, allow_loopback) => {}
    }
}

async fn relay_one_way(
    mut input: futures_util::stream::SplitStream<WebSocket>,
    mut output: futures_util::stream::SplitSink<WebSocket, Message>,
    allow_loopback: bool,
) {
    let mut heartbeat = interval(Duration::from_secs(15));
    let mut forwarded_candidate_msgs = 0u8;
    loop {
        let message = tokio::select! {
            message = input.next() => match message {
                Some(Ok(Message::Binary(data))) if data.len() <= MAX_DATAGRAM_SIZE => {
                    Message::Binary(data)
                }
                Some(Ok(Message::Text(text))) => {
                    if forwarded_candidate_msgs >= 4 {
                        continue;
                    }
                    let Ok(ClientSignal::Candidates { candidates }) =
                        serde_json::from_str::<ClientSignal>(text.as_str())
                    else {
                        return;
                    };
                    let sanitized = sanitize_candidates(candidates, allow_loopback);
                    if sanitized.is_empty() {
                        continue;
                    }
                    let Ok(encoded) = serde_json::to_string(&ServerSignal::PeerCandidates {
                        candidates: sanitized,
                    }) else {
                        continue;
                    };
                    forwarded_candidate_msgs += 1;
                    Message::Text(encoded.into())
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return,
            },
            _ = heartbeat.tick() => Message::Ping(Vec::new().into()),
        };
        if !matches!(
            timeout(SEND_TIMEOUT, output.send(message)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_accepts_one_request_and_disappears_when_share_ends() {
        let state = RelayState::new(false);
        let (invitation, _joined) = state.invite();
        let code = invitation.code.clone();
        assert!(valid_code(&code));
        assert!(state.claim(&code).is_some());
        assert!(state.claim(&code).is_none());
        drop(invitation);
        assert!(!state.pending.lock().unwrap().contains_key(&code));
    }

    #[tokio::test]
    async fn approved_viewer_exchanges_pinned_quic_through_the_relay() -> Result<()> {
        use my_remote_net::{
            assistance::{bind_bridge, AssistanceSocket},
            quic_transport::{QuicHostServer, QuicViewerClient},
        };

        timeout(Duration::from_secs(20), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("http://{}", listener.local_addr()?);
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    router(false).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });

            let mut host = AssistanceSocket::connect(&endpoint).await?;
            host.send(ClientSignal::Share).await?;
            let ServerSignal::Invitation { code } = host.receive().await? else {
                anyhow::bail!("expected an invitation");
            };

            let mut viewer = AssistanceSocket::connect(&endpoint).await?;
            viewer.send(ClientSignal::Join { code: code.clone(), name: "viewer".into() }).await?;
            assert!(matches!(host.receive().await?, ServerSignal::Request { name } if name == "viewer"));

            let mut duplicate = AssistanceSocket::connect(&endpoint).await?;
            duplicate.send(ClientSignal::Join { code, name: "duplicate".into() }).await?;
            assert!(duplicate.receive().await.is_err());
            assert!(timeout(Duration::from_millis(75), viewer.receive()).await.is_err());

            let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
            let host_bridge = bind_bridge(server.local_addr()).await?;
            host.send(ClientSignal::Allow {
                fingerprint: server.certificate_fingerprint().into(),
                token: "b".repeat(32),
                candidates: Vec::new(),
                punch_nonce: None,
            }).await?;
            assert!(matches!(host.receive().await?, ServerSignal::Ready));
            let ServerSignal::Approved { fingerprint, token, .. } = viewer.receive().await? else {
                anyhow::bail!("expected approval");
            };
            assert_eq!(token, "b".repeat(32));
            let client = QuicViewerClient::new_pinned(&fingerprint)?;
            let client_loopback = SocketAddr::from(([127, 0, 0, 1], client.local_addr()?.port()));
            let viewer_bridge = bind_bridge(client_loopback).await?;
            let viewer_bridge_addr = viewer_bridge.local_addr()?;

            let host_quic = async {
                let incoming = server.accept().await.expect("desktop listener");
                let conn = incoming.await?;
                let (mut send, mut receive) = conn.accept_bi().await?;
                let request = receive.read_to_end(32).await?;
                assert_eq!(request, b"request");
                send.write_all(b"reply").await?;
                send.finish()?;
                // Keep the connection alive until the viewer has received the reply.
                let _ = conn.closed().await;
                Ok::<_, anyhow::Error>(())
            };
            let viewer_quic = async {
                let conn = client.connect(viewer_bridge_addr).await?;
                let (mut send, mut receive) = conn.open_bi().await?;
                send.write_all(b"request").await?;
                send.finish()?;
                assert_eq!(receive.read_to_end(32).await?, b"reply");
                conn.close(0u32.into(), b"done");
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                result = async { tokio::try_join!(host_quic, viewer_quic).map(|_| ()) } => result,
                result = host.forward(host_bridge) => anyhow::bail!("host relay ended: {result:?}"),
                result = viewer.forward(viewer_bridge) => anyhow::bail!("viewer relay ended: {result:?}"),
            }
        })
        .await?
    }

    #[tokio::test]
    async fn assistance_prefers_p2p_punch_and_falls_back_to_relay_when_unreachable() -> Result<()> {
        use my_remote_net::{
            assistance::{
                bind_bridge, establish_viewer, generate_punch_nonce, prepare_p2p_socket, punch_udp,
                request_approval, AssistanceSocket, PunchRole,
            },
            quic_transport::{HostTlsMaterial, QuicHostServer},
        };
        use my_remote_proto::LinkMode;

        timeout(Duration::from_secs(20), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = format!("http://{}", listener.local_addr()?);
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    router(false).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });

            // 1. P2P direct path succeeds over assist-server signaling
            {
                let mut host = AssistanceSocket::connect(&endpoint).await?;
                host.send(ClientSignal::Share).await?;
                let ServerSignal::Invitation { code } = host.receive().await? else {
                    anyhow::bail!("expected invitation");
                };

                let viewer_approval = tokio::spawn({
                    let ep = endpoint.clone();
                    async move { request_approval(&ep, code, "p2p-viewer".into()).await }
                });
                assert!(matches!(
                    host.receive().await?,
                    ServerSignal::Request { name } if name == "p2p-viewer"
                ));

                let material = HostTlsMaterial::generate_self_signed()?;
                let relay_server =
                    QuicHostServer::bind_with_material("127.0.0.1:0".parse()?, &material)?;
                let host_bridge = bind_bridge(relay_server.local_addr()).await?;
                let host_p2p = prepare_p2p_socket(true).await?;
                let nonce = generate_punch_nonce();
                let token = "c".repeat(32);

                host.send(ClientSignal::Allow {
                    fingerprint: material.certificate_fingerprint().into(),
                    token: token.clone(),
                    candidates: host_p2p.candidates.clone(),
                    punch_nonce: Some(nonce.clone()),
                })
                .await?;
                assert!(matches!(host.receive().await?, ServerSignal::Ready));

                let (cand_tx, cand_rx) = oneshot::channel();
                let relay_fwd = tokio::spawn(async move {
                    let _ = host.forward_with_candidates(host_bridge, Some(cand_tx)).await;
                });

                let viewer_fut = async {
                    let approved = viewer_approval.await??;
                    let session = establish_viewer(approved, &endpoint).await?;
                    assert_eq!(session.token, token);
                    assert!(
                        matches!(session.link_mode, LinkMode::LanDirect | LinkMode::P2pDirect),
                        "expected direct link mode, got {:?}",
                        session.link_mode
                    );
                    let (mut tx, mut rx) = session.connection.open_bi().await?;
                    tx.write_all(b"direct-ping").await?;
                    tx.finish()?;
                    assert_eq!(rx.read_to_end(32).await?, b"direct-pong");
                    session.connection.close(0u32.into(), b"done");
                    Ok::<_, anyhow::Error>(())
                };

                let host_fut = async {
                    let peer_cands = cand_rx.await?;
                    let _ = punch_udp(
                        &host_p2p.socket,
                        PunchRole::Host,
                        &nonce,
                        &peer_cands,
                        Duration::from_secs(3),
                    )
                    .await?;
                    let p2p_server = QuicHostServer::from_udp_socket_with_material(
                        host_p2p.socket.into_std()?,
                        &material,
                    )?;
                    let incoming = p2p_server.accept().await.expect("p2p incoming");
                    let conn = incoming.await?;
                    let (mut tx, mut rx) = conn.accept_bi().await?;
                    assert_eq!(rx.read_to_end(32).await?, b"direct-ping");
                    tx.write_all(b"direct-pong").await?;
                    tx.finish()?;
                    let _ = conn.closed().await;
                    Ok::<_, anyhow::Error>(())
                };

                tokio::try_join!(host_fut, viewer_fut)?;
                relay_fwd.abort();
            }

            // 2. Relay fallback succeeds when host provides no reachable P2P candidates
            {
                let mut host = AssistanceSocket::connect(&endpoint).await?;
                host.send(ClientSignal::Share).await?;
                let ServerSignal::Invitation { code } = host.receive().await? else {
                    anyhow::bail!("expected invitation");
                };

                let viewer_approval = tokio::spawn({
                    let ep = endpoint.clone();
                    async move { request_approval(&ep, code, "relay-viewer".into()).await }
                });
                assert!(matches!(
                    host.receive().await?,
                    ServerSignal::Request { name } if name == "relay-viewer"
                ));

                let material = HostTlsMaterial::generate_self_signed()?;
                let relay_server =
                    QuicHostServer::bind_with_material("127.0.0.1:0".parse()?, &material)?;
                let host_bridge = bind_bridge(relay_server.local_addr()).await?;
                let token = "d".repeat(32);

                host.send(ClientSignal::Allow {
                    fingerprint: material.certificate_fingerprint().into(),
                    token: token.clone(),
                    // Unreachable blackhole candidate -> viewer times out punch and falls back to WS relay
                    candidates: vec!["127.0.0.1:1".parse()?],
                    punch_nonce: Some(generate_punch_nonce()),
                })
                .await?;
                assert!(matches!(host.receive().await?, ServerSignal::Ready));

                let relay_fwd = tokio::spawn(async move {
                    let _ = host.forward(host_bridge).await;
                });

                let viewer_fut = async {
                    let approved = viewer_approval.await??;
                    let session = establish_viewer(approved, &endpoint).await?;
                    assert!(matches!(session.link_mode, LinkMode::CloudRelay { .. }));
                    let (mut tx, mut rx) = session.connection.open_bi().await?;
                    tx.write_all(b"relay-ping").await?;
                    tx.finish()?;
                    assert_eq!(rx.read_to_end(32).await?, b"relay-pong");
                    session.connection.close(0u32.into(), b"done");
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Ok::<_, anyhow::Error>(())
                };

                let host_fut = async {
                    let incoming = relay_server.accept().await.expect("relay incoming");
                    let conn = incoming.await?;
                    let (mut tx, mut rx) = conn.accept_bi().await?;
                    assert_eq!(rx.read_to_end(32).await?, b"relay-ping");
                    tx.write_all(b"relay-pong").await?;
                    tx.finish()?;
                    let _ = conn.closed().await;
                    Ok::<_, anyhow::Error>(())
                };

                tokio::try_join!(host_fut, viewer_fut)?;
                relay_fwd.abort();
            }

            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[test]
    fn rate_limit_recovers_after_the_window() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let state = RelayState::new(false);
        let mut rate = state.rate.lock().unwrap();
        let now = rate.start;
        for _ in 0..IP_LIMIT {
            assert!(rate.allow(ip, now));
        }
        assert!(!rate.allow(ip, now));
        assert!(rate.allow(ip, now + RATE_WINDOW));
    }
}

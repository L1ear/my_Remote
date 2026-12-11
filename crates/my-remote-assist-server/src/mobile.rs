use super::{read_json, relay, send_json, send_message, HANDSHAKE_TIMEOUT};
use axum::extract::ws::{Message, WebSocket};
use my_remote_net::mobile::{hex_digest, random_credential, valid_credential};
use my_remote_proto::mobile::{RelayHello, RelaySignal, CREDENTIAL_LEN, MAX_PHONES};
use std::{
    collections::{hash_map::Entry, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{oneshot, OwnedSemaphorePermit},
    time::{interval, timeout},
};

#[derive(Clone, Default)]
pub(super) struct MobileRelay {
    registrations: Arc<Mutex<HashMap<String, Mailbox>>>,
    udp: Option<ProbeServer>,
}

struct Mailbox {
    sender: Option<oneshot::Sender<Viewer>>,
    permits: Vec<String>,
}

fn valid_permits(permits: &[String]) -> bool {
    permits.len() <= MAX_PHONES + 1 && permits.iter().all(|permit| valid_credential(permit))
}

struct Viewer {
    socket: WebSocket,
    _permit: OwnedSemaphorePermit,
}

struct Registration {
    relay: MobileRelay,
    route: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.relay.registrations.lock().unwrap().remove(&self.route);
    }
}

impl MobileRelay {
    pub(super) async fn new(
        listen: Option<SocketAddr>,
        public_port: Option<u16>,
    ) -> std::io::Result<Self> {
        let mut relay = Self::default();
        if let Some(listen) = listen {
            let socket = UdpSocket::bind(listen).await?;
            let server = ProbeServer {
                port: public_port.unwrap_or(socket.local_addr()?.port()),
                pending: Default::default(),
            };
            tokio::spawn(server.clone().run(socket));
            relay.udp = Some(server);
        }
        Ok(relay)
    }

    pub(super) async fn handle(self, mut socket: WebSocket, permit: OwnedSemaphorePermit) {
        match timeout(HANDSHAKE_TIMEOUT, read_json::<RelayHello>(&mut socket)).await {
            Ok(Some(RelayHello::Register { secret, permits }))
                if valid_credential(&secret) && valid_permits(&permits) =>
            {
                self.register(socket, hex_digest(secret.as_bytes()), permits, permit)
                    .await;
            }
            Ok(Some(RelayHello::Join { route, proof }))
                if valid_credential(&route) && valid_credential(&proof) =>
            {
                let permit_hash = hex_digest(proof.as_bytes());
                let sender = self
                    .registrations
                    .lock()
                    .unwrap()
                    .get_mut(&route)
                    .filter(|mailbox| mailbox.permits.contains(&permit_hash))
                    .and_then(|mailbox| mailbox.sender.take());
                if let Some(sender) = sender {
                    let _ = sender.send(Viewer {
                        socket,
                        _permit: permit,
                    });
                } else {
                    send_error(&mut socket, "电脑不在线或正在连接，请稍后重试").await;
                }
            }
            _ => send_error(&mut socket, "手机远控请求无效").await,
        }
    }

    async fn register(
        self,
        mut host: WebSocket,
        route: String,
        permits: Vec<String>,
        _permit: OwnedSemaphorePermit,
    ) {
        let (send, mut joined) = oneshot::channel();
        let registration = {
            let mut registrations = self.registrations.lock().unwrap();
            match registrations.entry(route.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(Mailbox {
                        sender: Some(send),
                        permits,
                    });
                    Some(Registration {
                        relay: self.clone(),
                        route,
                    })
                }
                Entry::Occupied(_) => None,
            }
        };
        let Some(registration) = registration else {
            send_error(&mut host, "电脑已经在线").await;
            return;
        };
        if !send_json(&mut host, &RelaySignal::Registered).await {
            return;
        }
        let mut heartbeat = interval(Duration::from_secs(15));
        let mut viewer = loop {
            tokio::select! {
                result = &mut joined => match result {
                    Ok(viewer) => break viewer,
                    Err(_) => return,
                },
                signal = read_json::<RelayHello>(&mut host) => {
                    match signal {
                        Some(RelayHello::Authorize { permits }) if valid_permits(&permits) => {
                            if let Some(mailbox) = self.registrations.lock().unwrap().get_mut(&registration.route) {
                                mailbox.permits = permits;
                            }
                        }
                        _ => return,
                    }
                }
                _ = heartbeat.tick() => {
                    if !send_message(&mut host, Message::Ping(Vec::new().into())).await {
                        return;
                    }
                }
            }
        };
        let (host_addr, viewer_addr) = if let Some(udp) = &self.udp {
            tokio::join!(udp.probe(&mut host), udp.probe(&mut viewer.socket))
        } else {
            (None, None)
        };
        let (host_peer, viewer_peer) = match (host_addr, viewer_addr) {
            (Some(host_addr), Some(viewer_addr)) => (Some(viewer_addr), Some(host_addr)),
            _ => (None, None),
        };
        let host_signal = RelaySignal::Ready { peer: host_peer };
        let viewer_signal = RelaySignal::Ready { peer: viewer_peer };
        let (host_ready, viewer_ready) = tokio::join!(
            send_json(&mut host, &host_signal),
            send_json(&mut viewer.socket, &viewer_signal),
        );
        if host_ready && viewer_ready {
            relay(host, viewer.socket).await;
        }
    }
}

async fn send_error(socket: &mut WebSocket, message: &str) {
    let _ = send_json(
        socket,
        &RelaySignal::Error {
            message: message.into(),
        },
    )
    .await;
    let _ = send_message(socket, Message::Close(None)).await;
}

#[derive(Clone)]
struct ProbeServer {
    port: u16,
    pending: Arc<Mutex<HashMap<String, ProbeRequest>>>,
}

struct ProbeRequest {
    response: oneshot::Sender<SocketAddr>,
    challenge: String,
}

impl ProbeServer {
    async fn probe(&self, socket: &mut WebSocket) -> Option<SocketAddr> {
        let cookie = random_credential();
        let (response, received) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            cookie.clone(),
            ProbeRequest {
                response,
                challenge: random_credential(),
            },
        );
        let deadline = Duration::from_millis(1400);
        let signal = RelaySignal::Probe {
            server_port: self.port,
            cookie: cookie.clone(),
        };
        let address = timeout(deadline, async {
            if send_json(socket, &signal).await {
                received.await.ok()
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten();
        self.pending.lock().unwrap().remove(&cookie);
        address
    }

    async fn run(self, socket: UdpSocket) {
        let mut data = [0; 2 * CREDENTIAL_LEN + 1];
        while let Ok((len, peer)) = socket.recv_from(&mut data).await {
            if !peer.is_ipv4() || len != CREDENTIAL_LEN && len != 2 * CREDENTIAL_LEN {
                continue;
            }
            let Ok(cookie) = std::str::from_utf8(&data[..CREDENTIAL_LEN]) else {
                continue;
            };
            if len == CREDENTIAL_LEN {
                let challenge = self
                    .pending
                    .lock()
                    .unwrap()
                    .get(cookie)
                    .map(|request| request.challenge.clone());
                if let Some(challenge) = challenge {
                    let _ = socket.send_to(challenge.as_bytes(), peer).await;
                }
            } else {
                let mut pending = self.pending.lock().unwrap();
                if pending.get(cookie).is_some_and(|request| {
                    &data[CREDENTIAL_LEN..len] == request.challenge.as_bytes()
                }) {
                    if let Some(request) = pending.remove(cookie) {
                        let _ = request.response.send(peer);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{relay_router, RelayState};
    use anyhow::Result;
    use my_remote_net::{
        assistance::bind_bridge,
        mobile::{self, loopback},
    };

    #[tokio::test]
    async fn mobile_negotiates_udp_and_retains_the_relay() -> Result<()> {
        exercise_routes(true).await
    }

    #[tokio::test]
    async fn mobile_relay_works_without_udp() -> Result<()> {
        exercise_routes(false).await
    }

    async fn exercise_routes(probe: bool) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            let listener = tokio::net::TcpListener::bind(loopback(0)).await?;
            let endpoint = format!("http://{}", listener.local_addr()?);
            let mut state = RelayState::new(false);
            state.mobile = MobileRelay::new(probe.then_some(loopback(0)), None).await?;
            let server = tokio::spawn(async {
                axum::serve(
                    listener,
                    relay_router(state).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
            });
            let secret = random_credential();
            let route = hex_digest(secret.as_bytes());
            let proof = random_credential();
            let permits = vec![hex_digest(proof.as_bytes())];
            let mut host = mobile::register(&endpoint, &secret, permits.clone()).await?;
            assert!(mobile::register(&endpoint, &secret, permits).await.is_err());
            let mut unrelated = mobile::join(&endpoint, &route, random_credential()).await?;
            assert!(mobile::negotiate(&endpoint, &mut unrelated).await.is_err());

            let mut viewer = mobile::join(&endpoint, &route, proof).await?;
            let (host_direct, viewer_direct) = tokio::try_join!(
                mobile::negotiate(&endpoint, &mut host),
                mobile::negotiate(&endpoint, &mut viewer),
            )?;
            if probe {
                let host_direct = host_direct.expect("host UDP candidate");
                let viewer_direct = viewer_direct.expect("viewer UDP candidate");
                let (host_app, host_bridge) = bridge_pair().await?;
                let (viewer_app, viewer_bridge) = bridge_pair().await?;
                let host_task = tokio::spawn(host_direct.forward(host_bridge));
                let viewer_task = tokio::spawn(viewer_direct.forward(viewer_bridge));
                exchange(&host_app, &viewer_app).await?;
                host_task.abort();
                viewer_task.abort();
            } else {
                assert!(host_direct.is_none() && viewer_direct.is_none());
            }

            let (host_app, host_bridge) = bridge_pair().await?;
            let (viewer_app, viewer_bridge) = bridge_pair().await?;
            let host_relay = tokio::spawn(host.forward(host_bridge));
            let viewer_relay = tokio::spawn(viewer.forward(viewer_bridge));
            exchange(&host_app, &viewer_app).await?;
            host_relay.abort();
            viewer_relay.abort();
            server.abort();
            Ok(())
        })
        .await?
    }

    async fn bridge_pair() -> Result<(UdpSocket, UdpSocket)> {
        let app = UdpSocket::bind(loopback(0)).await?;
        let bridge = bind_bridge(app.local_addr()?).await?;
        app.connect(bridge.local_addr()?).await?;
        Ok((app, bridge))
    }

    async fn exchange(host: &UdpSocket, viewer: &UdpSocket) -> Result<()> {
        let mut packet = [0; 32];
        viewer.send(b"viewer datagram").await?;
        let size = host.recv(&mut packet).await?;
        assert_eq!(&packet[..size], b"viewer datagram");
        host.send(b"host datagram").await?;
        let size = viewer.recv(&mut packet).await?;
        assert_eq!(&packet[..size], b"host datagram");
        Ok(())
    }
}

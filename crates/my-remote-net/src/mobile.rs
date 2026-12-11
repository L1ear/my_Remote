use crate::assistance::{websocket_url, AssistanceSocket};
use anyhow::{bail, ensure, Context, Result};
use my_remote_proto::{
    assistance::{valid_hex, MAX_DATAGRAM_SIZE},
    mobile::{
        Desktop, Invite, RelayHello, RelaySignal, CREDENTIAL_LEN, INVITE_PREFIX, MAX_INVITE_BYTES,
    },
};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{net::UdpSocket, sync::watch, time::timeout};

const PUNCH: &[u8] = b"lucidesk-mobile-punch";
pub const DIRECT_TIMEOUT: Duration = Duration::from_secs(2);

pub fn random_credential() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    hex_digest(&bytes)
}

pub fn hex_digest(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

pub fn valid_credential(value: &str) -> bool {
    valid_hex(value, CREDENTIAL_LEN)
}

pub fn validate_desktop(desktop: &Desktop) -> Result<()> {
    ensure!(valid_credential(&desktop.fingerprint), "电脑指纹无效");
    ensure!(
        desktop.direct.is_some() || desktop.relay.is_some(),
        "没有可用的连接地址"
    );
    if let Some(address) = desktop.direct {
        ensure!(
            address.port() != 0
                && !address.ip().is_unspecified()
                && !address.ip().is_multicast()
                && !address.ip().is_broadcast(),
            "无效的电脑地址"
        );
    }
    if let Some(relay) = &desktop.relay {
        ensure!(valid_credential(&relay.route), "中继路由无效");
        websocket_url(&relay.endpoint)?;
    }
    Ok(())
}

pub fn encode_invite(invite: &Invite) -> Result<String> {
    let value = format!("{INVITE_PREFIX}{}", serde_json::to_string(invite)?);
    ensure!(value.len() <= MAX_INVITE_BYTES, "远控码内容过长");
    Ok(value)
}

pub fn parse_invite(value: &str) -> Result<Invite> {
    ensure!(value.len() <= MAX_INVITE_BYTES, "远控码内容过长");
    let json = value
        .strip_prefix(INVITE_PREFIX)
        .context("远控码格式无效")?;
    let invite: Invite = serde_json::from_str(json).context("远控码内容无效")?;
    ensure!(valid_credential(&invite.code), "远控码凭据无效");
    validate_desktop(&invite.desktop)?;
    Ok(invite)
}

pub async fn register(
    endpoint: &str,
    secret: &str,
    permits: Vec<String>,
) -> Result<AssistanceSocket> {
    let mut socket =
        AssistanceSocket::connect_path(endpoint, my_remote_proto::mobile::RELAY_PATH).await?;
    socket
        .send_json(&RelayHello::Register {
            secret: secret.into(),
            permits,
        })
        .await?;
    let response = timeout(Duration::from_secs(10), socket.receive_json()).await??;
    match response {
        RelaySignal::Registered => Ok(socket),
        RelaySignal::Error { message } => bail!("{message}"),
        _ => bail!("服务器未接受手机远控注册"),
    }
}

pub async fn join(endpoint: &str, route: &str, proof: String) -> Result<AssistanceSocket> {
    let mut socket =
        AssistanceSocket::connect_path(endpoint, my_remote_proto::mobile::RELAY_PATH).await?;
    socket
        .send_json(&RelayHello::Join {
            route: route.into(),
            proof,
        })
        .await?;
    Ok(socket)
}

/// After signaling, this WebSocket carries the fallback QUIC datagrams.
pub async fn negotiate(
    endpoint: &str,
    socket: &mut AssistanceSocket,
) -> Result<Option<DirectDatagrams>> {
    let response = socket.receive_json().await?;
    negotiate_response(endpoint, socket, response).await
}

pub async fn negotiate_incoming(
    endpoint: &str,
    socket: &mut AssistanceSocket,
    permits: &mut watch::Receiver<Vec<String>>,
) -> Result<Option<DirectDatagrams>> {
    let response = loop {
        tokio::select! {
            signal = socket.receive_json() => break signal?,
            change = permits.changed() => {
                change?;
                let permits = permits.borrow_and_update().clone();
                socket.send_json(&RelayHello::Authorize { permits }).await?;
            }
        }
    };
    negotiate_response(endpoint, socket, response).await
}

async fn negotiate_response(
    endpoint: &str,
    socket: &mut AssistanceSocket,
    response: RelaySignal,
) -> Result<Option<DirectDatagrams>> {
    let (udp, response) = match response {
        RelaySignal::Probe {
            server_port,
            cookie,
        } => {
            let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok();
            let probe = async {
                if let Some(udp) = &udp {
                    probe_udp(udp, endpoint, server_port, &cookie).await;
                }
            };
            let response = tokio::select! {
                response = socket.receive_json() => response?,
                _ = probe => socket.receive_json().await?,
            };
            (udp, response)
        }
        other => (None, other),
    };
    match response {
        RelaySignal::Ready { peer } => Ok(udp
            .zip(peer)
            .map(|(udp, peer)| DirectDatagrams { udp, peer })),
        RelaySignal::Error { message } => bail!("{message}"),
        _ => bail!("服务器返回了无效的手机远控信令"),
    }
}

async fn probe_udp(udp: &UdpSocket, endpoint: &str, port: u16, cookie: &str) {
    if !valid_credential(cookie) {
        return;
    }
    let Ok(url) = websocket_url(endpoint) else {
        return;
    };
    let Some(host) = url.host_str() else { return };
    let Ok(addrs) = tokio::net::lookup_host((host, port)).await else {
        return;
    };
    let servers: Vec<_> = addrs.filter(SocketAddr::is_ipv4).take(4).collect();
    let mut response = [0; CREDENTIAL_LEN + 1];
    // Repeat discovery to tolerate a lost datagram within the broker's deadline.
    for _ in 0..3 {
        for server in &servers {
            let _ = udp.send_to(cookie.as_bytes(), server).await;
        }
        if let Ok(Ok((CREDENTIAL_LEN, address))) =
            timeout(Duration::from_millis(350), udp.recv_from(&mut response)).await
        {
            let Ok(challenge) = std::str::from_utf8(&response[..CREDENTIAL_LEN]) else {
                continue;
            };
            if servers.contains(&address) && valid_credential(challenge) {
                let ack = format!("{cookie}{challenge}");
                let _ = udp.send_to(ack.as_bytes(), address).await;
                return;
            }
        }
    }
}

pub struct DirectDatagrams {
    udp: UdpSocket,
    peer: SocketAddr,
}

impl DirectDatagrams {
    pub async fn forward(self, bridge: UdpSocket) -> Result<()> {
        self.udp.connect(self.peer).await?;
        let punch = async {
            for _ in 0..6 {
                let _ = self.udp.send(PUNCH).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            std::future::pending::<Result<()>>().await
        };
        let inbound = async {
            let mut data = [0; MAX_DATAGRAM_SIZE + 1];
            loop {
                let len = self.udp.recv(&mut data).await?;
                if len <= MAX_DATAGRAM_SIZE && &data[..len] != PUNCH {
                    bridge.send(&data[..len]).await?;
                }
            }
        };
        let outbound = async {
            let mut data = [0; MAX_DATAGRAM_SIZE + 1];
            loop {
                let len = bridge.recv(&mut data).await?;
                ensure!(len <= MAX_DATAGRAM_SIZE, "手机远控数据包过大");
                // ICMP from an unopened NAT mapping can arrive during hole punching.
                let _ = self.udp.send(&data[..len]).await;
            }
        };
        tokio::select! {
            result = punch => result,
            result = inbound => result,
            result = outbound => result,
        }
    }
}

pub fn loopback(port: u16) -> SocketAddr {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into()
}

use crate::desktop::{serve_assistance, serve_assistance_dual, HostStatusEvent};
use anyhow::{bail, Context, Result};
use my_remote_net::{
    assistance::{
        bind_bridge, generate_punch_nonce, is_loopback_endpoint, prepare_p2p_socket, punch_udp,
        AssistanceSocket, PunchRole, P2P_PUNCH_TIMEOUT,
    },
    quic_transport::{HostTlsMaterial, QuicHostServer},
};
use my_remote_proto::assistance::{valid_code, ClientSignal, ServerSignal, CODE_LIFETIME_SECONDS};
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

#[derive(Debug, Clone, Serialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ShareStatus {
    #[default]
    Idle,
    Opening,
    Waiting {
        code: String,
        qr: Option<QrGrid>,
    },
    LanWaiting {
        address: String,
        code: String,
        qr: QrGrid,
    },
    Request {
        name: String,
    },
    Connecting,
    Active,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrGrid {
    pub size: usize,
    pub modules: String,
}

impl QrGrid {
    pub fn encode(text: &str) -> Result<Self, qrcode::types::QrError> {
        let qr = qrcode::QrCode::new(text)?;
        Ok(Self {
            size: qr.width(),
            modules: qr
                .to_colors()
                .into_iter()
                .map(|color| if color == qrcode::Color::Dark { '1' } else { '0' })
                .collect(),
        })
    }
}

fn connection_qr(mode: &str, address: &str, code: &str) -> Result<QrGrid> {
    let mut link = reqwest::Url::parse("lucidesk://connect")?;
    link.query_pairs_mut()
        .append_pair("mode", mode)
        .append_pair("address", address)
        .append_pair("code", code);
    Ok(QrGrid::encode(link.as_str())?)
}

/// 生成供手机端「扫码同步电脑私人 P2P 网络」使用的二维码（`lucidesk://mesh?...`）
pub fn mesh_sync_qr(
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
    desktop_port: u16,
    assistance_endpoint: &str,
) -> Option<QrGrid> {
    let name = network_name.trim();
    let secret = network_secret.trim();
    if name.is_empty() || secret.is_empty() {
        return None;
    }
    let mut link = reqwest::Url::parse("lucidesk://mesh").ok()?;
    {
        let mut pairs = link.query_pairs_mut();
        pairs.append_pair("name", name);
        pairs.append_pair("secret", secret);
        let peers: Vec<&str> = bootstrap_peers
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !peers.is_empty() {
            pairs.append_pair("peers", &peers.join(","));
        }
        if desktop_port > 0 {
            pairs.append_pair("port", &desktop_port.to_string());
        }
        let assist = assistance_endpoint.trim();
        if !assist.is_empty() {
            pairs.append_pair("assist", assist);
        }
    }
    QrGrid::encode(link.as_str()).ok()
}

fn random_token() -> String {
    let mut secret = [0; 16];
    OsRng.fill_bytes(&mut secret);
    format!("{:032x}", u128::from_be_bytes(secret))
}

pub async fn share_lan(
    mut stop: watch::Receiver<bool>,
    update: Arc<dyn Fn(ShareStatus) + Send + Sync>,
) -> Result<()> {
    let nic = my_remote_net::nic_filter::select_best_physical_nic()
        .context("未找到可用于局域网配对的网卡")?;
    let server = QuicHostServer::bind(SocketAddr::from((nic.ipv4, 0)))
        .context("无法启动局域网配对")?;
    let token = random_token();
    let address = server.local_addr().to_string();
    let code = format!("{}.{token}", server.certificate_fingerprint());
    let qr = connection_qr("lan", &address, &code)?;
    update(ShareStatus::LanWaiting { address, code, qr });
    let on_event = Arc::new(move |event| {
        if matches!(event, HostStatusEvent::ClientConnected { .. }) {
            update(ShareStatus::Active);
        }
    });
    let session_stop = stop.clone();
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = serve_assistance(&server, token, Duration::from_secs(CODE_LIFETIME_SECONDS), session_stop, on_event) => result,
    };
    server.close();
    result
}

pub async fn share(
    endpoint: &str,
    mut stop: watch::Receiver<bool>,
    mut allow: mpsc::Receiver<()>,
    update: Arc<dyn Fn(ShareStatus) + Send + Sync>,
) -> Result<()> {
    let allow_loopback = is_loopback_endpoint(endpoint);
    let setup = async {
        let mut relay = AssistanceSocket::connect(endpoint).await?;
        relay.send(ClientSignal::Share).await?;
        let ServerSignal::Invitation { code } =
            timeout(Duration::from_secs(10), relay.receive()).await??
        else {
            bail!("协助服务器未返回远控码");
        };
        if !valid_code(&code) {
            bail!("协助服务器返回的远控码无效");
        }
        let qr = reqwest::Url::parse(endpoint.trim())
            .ok()
            .filter(|url| matches!(url.scheme(), "https" | "wss"))
            .and_then(|url| connection_qr("assist", url.as_str(), &code).ok());
        update(ShareStatus::Waiting { code, qr });
        let request = timeout(Duration::from_secs(CODE_LIFETIME_SECONDS), relay.receive())
            .await
            .context("远控码已过期")??;
        let ServerSignal::Request { name } = request else {
            bail!("协助申请无效");
        };
        update(ShareStatus::Request { name });
        tokio::select! {
            command = allow.recv() => {
                if command.is_none() {
                    bail!("协助申请已取消");
                }
            }
            response = relay.receive() => {
                response?;
                bail!("协助申请已结束");
            }
        }
        update(ShareStatus::Connecting);
        let material = HostTlsMaterial::generate_self_signed()?;
        let relay_server =
            QuicHostServer::bind_with_material("127.0.0.1:0".parse()?, &material)?;
        let bridge = bind_bridge(relay_server.local_addr()).await?;
        let token = random_token();

        let p2p_socket = prepare_p2p_socket(allow_loopback).await.ok();
        let (candidates, punch_nonce) = match p2p_socket.as_ref() {
            Some(p2p) if !p2p.candidates.is_empty() => {
                (p2p.candidates.clone(), Some(generate_punch_nonce()))
            }
            _ => (Vec::new(), None),
        };

        relay
            .send(ClientSignal::Allow {
                fingerprint: material.certificate_fingerprint().into(),
                token: token.clone(),
                candidates,
                punch_nonce: punch_nonce.clone(),
            })
            .await?;
        if !matches!(
            timeout(Duration::from_secs(10), relay.receive()).await??,
            ServerSignal::Ready
        ) {
            bail!("协助服务器未准备好中继");
        }
        Ok::<_, anyhow::Error>((
            relay,
            material,
            relay_server,
            bridge,
            token,
            p2p_socket,
            punch_nonce,
        ))
    };

    let (relay, material, relay_server, bridge, token, p2p_socket, punch_nonce) = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = setup => result?,
    };

    let (peer_cand_tx, peer_cand_rx) = oneshot::channel::<Vec<SocketAddr>>();
    let (p2p_server_tx, p2p_server_rx) = oneshot::channel();
    let (relay_stop_tx, mut relay_stop_rx) = oneshot::channel::<()>();

    // Concurrently attempt UDP hole punching once the viewer sends its UDP candidates.
    let punch_task = tokio::spawn(async move {
        let (Some(p2p), Some(nonce)) = (p2p_socket, punch_nonce) else {
            return;
        };
        let Ok(Ok(peer_candidates)) = timeout(Duration::from_secs(6), peer_cand_rx).await else {
            return;
        };
        if peer_candidates.is_empty() {
            return;
        }
        match punch_udp(
            &p2p.socket,
            PunchRole::Host,
            &nonce,
            &peer_candidates,
            P2P_PUNCH_TIMEOUT,
        )
        .await
        {
            Ok(viewer_addr) => {
                tracing::info!("临时协助被控端 UDP P2P 打洞成功，对端={viewer_addr}");
                if let Ok(std_udp) = p2p.socket.into_std() {
                    if let Ok(p2p_server) =
                        QuicHostServer::from_udp_socket_with_material(std_udp, &material)
                    {
                        let _ = p2p_server_tx.send(p2p_server);
                    }
                }
            }
            Err(err) => {
                tracing::info!("临时协助被控端 P2P 打洞未通，保持中继监听: {err:#}");
            }
        }
    });

    let relay_forward = async move {
        tokio::select! {
            biased;
            _ = &mut relay_stop_rx => Ok(()),
            res = relay.forward_with_candidates(bridge, Some(peer_cand_tx)) => res,
        }
    };

    let on_event = Arc::new(move |event| {
        if matches!(event, HostStatusEvent::ClientConnected { .. }) {
            update(ShareStatus::Active);
        }
    });
    let session_stop = stop.clone();
    let mut relay_stop_slot = Some(relay_stop_tx);
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = serve_assistance_dual(
            &relay_server,
            p2p_server_rx,
            token,
            Duration::from_secs(30),
            session_stop,
            on_event,
            || {
                if let Some(tx) = relay_stop_slot.take() {
                    let _ = tx.send(());
                }
            },
        ) => result,
        result = relay_forward => result,
    };
    punch_task.abort();
    relay_server.close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_sync_qr_encodes_credentials_and_peers() {
        assert!(mesh_sync_qr("", "secret", &[], 21180, "").is_none());
        let qr = mesh_sync_qr(
            "my_lan",
            "top_secret",
            &["tcp://node1.test:11010".into(), "udp://node2.test:11010".into()],
            21180,
            "https://assist.lucidesk.app",
        )
        .expect("mesh sync qr");
        assert!(qr.size >= 21);
        assert_eq!(qr.modules.len(), qr.size * qr.size);
    }
}

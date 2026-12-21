use crate::host_session::{
    serve_assistance, serve_assistance_extended_display, HostStatusEvent,
};
use anyhow::{bail, Context, Result};
use my_remote_net::{
    assistance::{bind_bridge, AssistanceSocket},
    quic_transport::QuicHostServer,
};
use my_remote_proto::assistance::{valid_code, ClientSignal, ServerSignal, CODE_LIFETIME_SECONDS};
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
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
    ExtDisplayWaiting {
        address: String,
        code: String,
        qr: QrGrid,
    },
    Request {
        name: String,
    },
    Connecting,
    Active,
    ExtDisplayActive {
        client_name: String,
        resolution: String,
    },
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
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let bridge = bind_bridge(server.local_addr()).await?;
        let token = random_token();
        relay
            .send(ClientSignal::Allow {
                fingerprint: server.certificate_fingerprint().into(),
                token: token.clone(),
            })
            .await?;
        if !matches!(
            timeout(Duration::from_secs(10), relay.receive()).await??,
            ServerSignal::Ready
        ) {
            bail!("协助服务器未准备好中继");
        }
        Ok::<_, anyhow::Error>((relay, server, bridge, token))
    };

    let (relay, server, bridge, token) = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = setup => result?,
    };
    let on_event = Arc::new(move |event| {
        if matches!(event, HostStatusEvent::ClientConnected { .. }) {
            update(ShareStatus::Active);
        }
    });
    let session_stop = stop.clone();
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = serve_assistance(&server, token, Duration::from_secs(30), session_stop, on_event) => result,
        result = relay.forward(bridge) => result,
    };
    server.close();
    result
}

/// 手机局域网无线扩展副屏模式：不改动电脑物理主屏，动态挂载虚拟副屏供手机显示与触控
pub async fn share_lan_extended_display(
    mut stop: watch::Receiver<bool>,
    update: Arc<dyn Fn(ShareStatus) + Send + Sync>,
) -> Result<()> {
    #[cfg(windows)]
    {
        if !my_remote_media::win_vdd::query_driver_status().is_ready() {
            bail!("请先安装 Parsec 虚拟显示器驱动，安装完成后即可将手机作为无线扩展副屏");
        }
    }
    let nic = my_remote_net::nic_filter::select_best_physical_nic()
        .context("未找到可用于局域网配对的网卡")?;
    let server = QuicHostServer::bind(SocketAddr::from((nic.ipv4, 0)))
        .context("无法启动局域网手机副屏服务")?;
    let token = random_token();
    let address = server.local_addr().to_string();
    let code = format!("{}.{token}", server.certificate_fingerprint());
    let qr = connection_qr("ext_display", &address, &code)?;
    update(ShareStatus::ExtDisplayWaiting { address, code, qr });
    let on_event = Arc::new(move |event| {
        if let HostStatusEvent::ClientConnected {
            client_name,
            desktop_size,
            ..
        } = event
        {
            update(ShareStatus::ExtDisplayActive {
                client_name,
                resolution: format!("{}×{}", desktop_size.0, desktop_size.1),
            });
        }
    });
    let session_stop = stop.clone();
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = serve_assistance_extended_display(
            &server,
            token,
            Duration::from_secs(CODE_LIFETIME_SECONDS),
            session_stop,
            on_event,
        ) => result,
    };
    server.close();
    result
}

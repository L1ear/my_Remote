use crate::{
    config::local_hostname,
    desktop::{serve_assistance, HostStatusEvent},
};
use anyhow::{bail, Context, Result};
use my_remote_net::{
    assistance::{bind_bridge, AssistanceSocket},
    quic_transport::QuicHostServer,
};
use my_remote_proto::assistance::{valid_code, ClientSignal, ServerSignal, CODE_LIFETIME_SECONDS};
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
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
    },
    Request {
        name: String,
    },
    Connecting,
    Active,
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
        update(ShareStatus::Waiting { code });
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
        let mut secret = [0; 16];
        OsRng.fill_bytes(&mut secret);
        let token = format!("{:032x}", u128::from_be_bytes(secret));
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
        result = serve_assistance(&server, token, session_stop, on_event) => result,
        result = relay.forward(bridge) => result,
    };
    server.close();
    result
}

pub async fn request(endpoint: &str, code: String) -> Result<(AssistanceSocket, String, String)> {
    let mut relay = AssistanceSocket::connect(endpoint).await?;
    relay
        .send(ClientSignal::Join {
            code,
            name: local_hostname(),
        })
        .await?;
    let response = timeout(Duration::from_secs(CODE_LIFETIME_SECONDS), relay.receive())
        .await
        .context("等待被控端确认超时")??;
    let ServerSignal::Approved { fingerprint, token } = response else {
        bail!("协助申请未获同意");
    };
    Ok((relay, fingerprint, token))
}

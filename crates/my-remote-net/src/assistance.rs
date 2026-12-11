use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use my_remote_proto::assistance::{
    ClientSignal, ServerSignal, ASSISTANCE_PATH, CODE_LIFETIME_SECONDS, MAX_DATAGRAM_SIZE, MAX_MESSAGE_SIZE,
};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::{
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};
use url::{Host, Url};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AssistanceSocket(WebSocketStream<MaybeTlsStream<TcpStream>>);

pub(crate) fn websocket_url(server: &str) -> Result<Url> {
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
        Self::connect_path(server, ASSISTANCE_PATH).await
    }

    pub(crate) async fn connect_path(server: &str, path: &str) -> Result<Self> {
        let mut url = websocket_url(server)?;
        url.set_path(path);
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
        self.send_json(&signal).await
    }

    pub(crate) async fn send_json(&mut self, signal: &impl serde::Serialize) -> Result<()> {
        let text = serde_json::to_string(&signal)?;
        timeout(IO_TIMEOUT, self.0.send(Message::Text(text.into()))).await??;
        Ok(())
    }

    pub async fn receive(&mut self) -> Result<ServerSignal> {
        match self.receive_json().await? {
            ServerSignal::Error { message } => bail!("{message}"),
            signal => Ok(signal),
        }
    }

    pub(crate) async fn receive_json<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        while let Some(message) = self.0.next().await {
            match message? {
                Message::Text(text) => return Ok(serde_json::from_str(text.as_str())?),
                Message::Ping(_) => self.0.flush().await?,
                Message::Pong(_) => {}
                Message::Close(_) => break,
                _ => bail!("协助服务器发送了无效的信令"),
            }
        }
        bail!("协助连接已结束")
    }

    /// The connected UDP socket can only send to the local QUIC endpoint.
    pub async fn forward(self, socket: UdpSocket) -> Result<()> {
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

/// Request a session using the one-time code. The host must approve the viewer
/// before the relay supplies the TLS pin and the QUIC session token.
pub async fn request(
    endpoint: &str,
    code: String,
    name: String,
) -> Result<(AssistanceSocket, String, String)> {
    let mut relay = AssistanceSocket::connect(endpoint).await?;
    relay
        .send(ClientSignal::Join {
            code,
            name,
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

pub async fn bind_bridge(peer: SocketAddr) -> Result<UdpSocket> {
    ensure!(peer.ip().is_loopback(), "协助桥接目标必须是本机");
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(peer).await?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}

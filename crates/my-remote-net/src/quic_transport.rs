//! QUIC 多路复用远程桌面传输层（彻底替代 RustDesk IP 直连的 TCP 21118，消灭 TCP-over-TUN 队头阻塞）
//!
//! 连接通道设计：
//! - Stream 0 (Bi, prio  0) : 握手认证 + 控制指令 + Ping/Pong 实时 RTT + 状态遥测
//! - Stream 1 (Uni, prio +10): 客户端 -> 宿主机高优先级键鼠输入流（永不被 2K/4K 视频帧阻塞）
//! - Stream 2 (Uni, prio  0) : 宿主机 -> 客户端 2K/4K 4:4:4 视频帧与脏矩形无损瓦片流
//! - Stream 3 (Bi, prio -10) : 双向大容量图片/文件剪贴板分块传输流（低优先级后台让路，零阻塞键鼠与视频）
//! - 后续 Bi：按需打开副屏视频、文件浏览和低优先级文件传输

use anyhow::{anyhow, Context, Result};
pub use quinn::{Connection as QuicConnection, RecvStream, SendStream};
use quinn::{ClientConfig, Connection, Endpoint, IdleTimeout, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_QUIC_PORT: u16 = 21180;
pub const ALPN_MY_REMOTE_V1: &[u8] = b"my-remote/1";

/// 构建低延迟、大吞吐（BBR + 16/32MB 流控窗口）、短保活且适配 EasyTier Wintun MTU 的 QUIC 传输配置
fn build_transport_config() -> Result<Arc<TransportConfig>> {
    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(IdleTimeout::try_from(Duration::from_secs(30))?));
    // Control, clipboard, up to 14 secondary displays and two file requests.
    transport.max_concurrent_bidi_streams(18u32.into());
    transport.max_concurrent_uni_streams(32u32.into());
    // 显著扩大流控与发送窗口，避免 2K/4K/5K 高帧率或 4:4:4 锐化突发帧撞流控限速
    transport.stream_receive_window((16 * 1024 * 1024u32).into());
    transport.receive_window((32 * 1024 * 1024u32).into());
    transport.send_window(16 * 1024 * 1024);
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    // 适配 EasyTier Wintun 实际 NlMtu=1360（最大 UDP 载荷 1332 字节），锁定 1280 并关闭 PMTUD 探针，彻底消灭 Windows WSAEMSGSIZE (10040)
    transport.initial_mtu(1280);
    transport.mtu_discovery_config(None);
    Ok(Arc::new(transport))
}

/// 生成宿主机自签名 TLS 证书（运行在 EasyTier 端到端加密网内 + 握手令牌鉴权）
fn generate_self_signed_cert() -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let certified = rcgen::generate_simple_self_signed(vec![
        "my-remote.local".to_string(),
        "localhost".to_string(),
    ])?;
    let cert_der = CertificateDer::from(certified.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.key_pair.serialize_der(),
    ));
    Ok((vec![cert_der], key_der))
}

/// 宿主机 QUIC 服务端
pub struct QuicHostServer {
    endpoint: Endpoint,
    local_addr: SocketAddr,
    fingerprint: String,
}

impl QuicHostServer {
    pub fn bind(bind_addr: SocketAddr) -> Result<Self> {
        let _ = default_provider().install_default();
        let (certs, key) = generate_self_signed_cert()?;
        let fingerprint = format!("{:x}", Sha256::digest(certs[0].as_ref()));

        let mut server_crypto = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        server_crypto.alpn_protocols = vec![ALPN_MY_REMOTE_V1.to_vec()];

        let mut server_cfg = ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)?,
        ));
        server_cfg.transport_config(build_transport_config()?);

        let endpoint = Endpoint::server(server_cfg, bind_addr)?;
        let local_addr = endpoint.local_addr()?;
        Ok(Self {
            endpoint,
            local_addr,
            fingerprint,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn certificate_fingerprint(&self) -> &str { &self.fingerprint }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"session ended");
    }

    pub async fn accept(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }
}

/// 控制端 QUIC 客户端
pub struct QuicViewerClient {
    endpoint: Endpoint,
}

impl QuicViewerClient {
    pub fn new() -> Result<Self> {
        Self::with_verifier(P2pSelfSignedVerifier(None))
    }

    pub fn new_pinned(fingerprint: &str) -> Result<Self> {
        anyhow::ensure!(fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()), "配对码中的证书指纹无效");
        Self::with_verifier(P2pSelfSignedVerifier(Some(fingerprint.to_ascii_lowercase())))
    }

    pub fn from_pairing_code(code: &str) -> Result<(Self, &str)> {
        let (fingerprint, token) = code.trim().split_once('.').context("无效的桌面配对码")?;
        anyhow::ensure!(!token.is_empty(), "无效的桌面配对码");
        Ok((Self::new_pinned(fingerprint)?, token))
    }

    fn with_verifier(verifier: P2pSelfSignedVerifier) -> Result<Self> {
        let _ = default_provider().install_default();
        let mut client_crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        client_crypto.alpn_protocols = vec![ALPN_MY_REMOTE_V1.to_vec()];

        let mut client_cfg = ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
        ));
        client_cfg.transport_config(build_transport_config()?);

        let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
        endpoint.set_default_client_config(client_cfg);
        Ok(Self { endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub async fn connect(&self, remote_addr: SocketAddr) -> Result<Connection> {
        let conn = self
            .endpoint
            .connect(remote_addr, "my-remote.local")?
            .await
            .map_err(|e| anyhow!("QUIC 连接 {} 失败: {}", remote_addr, e))?;
        Ok(conn)
    }
}

/// Desktop sessions pin the certificate from the pairing code. Phase 1 benchmarks use mesh trust.
#[derive(Debug)]
struct P2pSelfSignedVerifier(Option<String>);

impl ServerCertVerifier for P2pSelfSignedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        if let Some(pin) = &self.0 {
            if *pin != format!("{:x}", Sha256::digest(end_entity.as_ref())) {
                return Err(RustlsError::General("桌面主机证书与配对码不匹配".into()));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

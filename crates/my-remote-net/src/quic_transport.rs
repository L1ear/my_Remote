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
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, IdleTimeout, ServerConfig, TransportConfig,
};
use rand::RngCore;
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_QUIC_PORT: u16 = 21180;
pub const ALPN_MY_REMOTE_V1: &[u8] = b"my-remote/1";

/// RFC 8410 Ed25519 PKCS#8 v1 PrivateKeyInfo DER 固定 16 字节头部（后接 32 字节种子）
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

fn ed25519_keypair_from_seed(seed: [u8; 32]) -> Result<(KeyPair, Vec<u8>)> {
    let mut der = Vec::with_capacity(48);
    der.extend_from_slice(&ED25519_PKCS8_PREFIX);
    der.extend_from_slice(&seed);
    let pk = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.clone()));
    let kp = KeyPair::from_der_and_sign_algo(&pk, &rcgen::PKCS_ED25519)
        .context("从 Ed25519 种子构造 TLS 密钥对失败")?;
    Ok((kp, der))
}

/// 从私人网络共享令牌确定性派生专属私人网络根 CA（无需中心 CA 服务器，同网设备推导出完全一致的根证书）
fn derive_mesh_root_ca(network_token: &str) -> Result<(Certificate, KeyPair)> {
    anyhow::ensure!(!network_token.trim().is_empty(), "私人网络令牌不能为空");
    let mut h = Sha256::new();
    h.update(b"lucidesk-mesh-tls-ca-v1:");
    h.update(network_token.trim().as_bytes());
    let seed: [u8; 32] = h.finalize().into();
    let (ca_key, _) = ed25519_keypair_from_seed(seed)?;

    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::CrlSign,
    ];
    params
        .distinguished_name
        .push(DnType::CommonName, "Lucidesk Private Mesh Root CA");
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(2099, 1, 1);
    let mut serial = [0u8; 16];
    serial.copy_from_slice(&seed[..16]);
    serial[0] &= 0x7F;
    if serial.iter().all(|&b| b == 0) {
        serial[15] = 1;
    }
    params.serial_number = Some(SerialNumber::from_slice(&serial));

    let ca_cert = params
        .self_signed(&ca_key)
        .context("生成私人网络根 CA 证书失败")?;
    Ok((ca_cert, ca_key))
}

fn load_or_create_mesh_device_seed(path: Option<&Path>) -> Result<[u8; 32]> {
    if let Some(p) = path {
        if let Ok(bytes) = std::fs::read(p) {
            if bytes.len() == 32 {
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&bytes);
                return Ok(seed);
            }
        }
    }
    let mut seed = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut seed);
    if let Some(p) = path {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Ok(mut f) = opts.open(p) {
            use std::io::Write;
            let _ = f.write_all(&seed);
            let _ = f.flush();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    Ok(seed)
}

/// 生成由私人网络根 CA 签发、绑定目标虚拟 IP SAN 与持久设备密钥的宿主机 TLS 证书
fn generate_mesh_host_cert(
    bind_ip: IpAddr,
    network_token: &str,
    identity_key_path: Option<&Path>,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let (ca_cert, ca_key) = derive_mesh_root_ca(network_token)?;
    let device_seed = load_or_create_mesh_device_seed(identity_key_path)?;
    let (leaf_key, leaf_pkcs8_der) = ed25519_keypair_from_seed(device_seed)?;

    let mut params = CertificateParams::default();
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params
        .distinguished_name
        .push(DnType::CommonName, format!("Lucidesk Mesh Host ({bind_ip})"));
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(2099, 1, 1);

    let mut sans = vec![SanType::DnsName("my-remote.local".try_into()?)];
    if !bind_ip.is_unspecified() {
        sans.push(SanType::IpAddress(bind_ip));
    }
    params.subject_alt_names = sans;

    // 确定性序列号：同一台设备 + 同虚拟 IP + 同私人网络在重启/升级后证书 DER 与指纹完全稳定，支持无感 TOFU 钉扎
    let mut sh = Sha256::new();
    sh.update(b"lucidesk-mesh-leaf-v1:");
    sh.update(leaf_key.public_key_raw());
    sh.update(bind_ip.to_string().as_bytes());
    sh.update(network_token.trim().as_bytes());
    let digest = sh.finalize();
    let mut serial = [0u8; 16];
    serial.copy_from_slice(&digest[..16]);
    serial[0] &= 0x7F;
    if serial.iter().all(|&b| b == 0) {
        serial[15] = 1;
    }
    params.serial_number = Some(SerialNumber::from_slice(&serial));

    let leaf_cert = params
        .signed_by(&leaf_key, &ca_cert, &ca_key)
        .context("签发私人网络主机 TLS 证书失败")?;

    let cert_der = CertificateDer::from(leaf_cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_pkcs8_der));
    Ok((vec![cert_der], key_der))
}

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

/// 可复用的宿主机 TLS 凭据（用于临时协助同时监听 P2P 打洞套接字与 WebSocket 中继回退套接字，保持指纹完全一致）
#[derive(Clone)]
pub struct HostTlsMaterial {
    cert_der: Vec<u8>,
    key_pkcs8_der: Vec<u8>,
    fingerprint: String,
}

impl HostTlsMaterial {
    pub fn generate_self_signed() -> Result<Self> {
        let certified = rcgen::generate_simple_self_signed(vec![
            "my-remote.local".to_string(),
            "localhost".to_string(),
        ])?;
        let cert_der = certified.cert.der().to_vec();
        let key_pkcs8_der = certified.key_pair.serialize_der();
        let fingerprint = format!("{:x}", Sha256::digest(&cert_der));
        Ok(Self {
            cert_der,
            key_pkcs8_der,
            fingerprint,
        })
    }

    pub fn certificate_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn into_rustls(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (
            vec![CertificateDer::from(self.cert_der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone())),
        )
    }
}

/// 生成宿主机自签名 TLS 证书（用于配对码 / 临时协助等由指纹显式钉扎的会话）
fn generate_self_signed_cert() -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    Ok(HostTlsMaterial::generate_self_signed()?.into_rustls())
}

fn build_server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<(ServerConfig, String)> {
    let _ = default_provider().install_default();
    let fingerprint = format!("{:x}", Sha256::digest(certs[0].as_ref()));

    let mut server_crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    server_crypto.alpn_protocols = vec![ALPN_MY_REMOTE_V1.to_vec()];

    let mut server_cfg = ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)?,
    ));
    server_cfg.transport_config(build_transport_config()?);
    Ok((server_cfg, fingerprint))
}

/// 宿主机 QUIC 服务端
pub struct QuicHostServer {
    endpoint: Endpoint,
    local_addr: SocketAddr,
    fingerprint: String,
}

impl QuicHostServer {
    pub fn bind(bind_addr: SocketAddr) -> Result<Self> {
        let (certs, key) = generate_self_signed_cert()?;
        Self::bind_with_cert(bind_addr, certs, key)
    }

    pub fn bind_with_material(bind_addr: SocketAddr, material: &HostTlsMaterial) -> Result<Self> {
        let (certs, key) = material.into_rustls();
        Self::bind_with_cert(bind_addr, certs, key)
    }

    /// 将已完成 UDP 打洞的套接字直接升级为 QUIC 宿主机服务端（零二次封装，复用原 NAT 映射端口）
    pub fn from_udp_socket_with_material(
        socket: std::net::UdpSocket,
        material: &HostTlsMaterial,
    ) -> Result<Self> {
        let (certs, key) = material.into_rustls();
        let (server_cfg, fingerprint) = build_server_config(certs, key)?;
        socket.set_nonblocking(true)?;
        let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("缺少可用的异步 UDP 运行时"))?;
        let endpoint = Endpoint::new(EndpointConfig::default(), Some(server_cfg), socket, runtime)?;
        let local_addr = endpoint.local_addr()?;
        Ok(Self {
            endpoint,
            local_addr,
            fingerprint,
        })
    }

    /// 绑定私人网络桌面宿主机：使用由私人网络共享密钥派生的 CA 签发并绑定目标 IP SAN 的持久设备证书，
    /// 使主控端在发送任何访问密码或会话令牌之前就能通过 TLS 握手完成设备身份密码学校验。
    pub fn bind_mesh(
        bind_addr: SocketAddr,
        network_token: &str,
        identity_key_path: Option<&Path>,
    ) -> Result<Self> {
        let (certs, key) = generate_mesh_host_cert(bind_addr.ip(), network_token, identity_key_path)?;
        Self::bind_with_cert(bind_addr, certs, key)
    }

    fn bind_with_cert(
        bind_addr: SocketAddr,
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        let (server_cfg, fingerprint) = build_server_config(certs, key)?;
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

    pub fn certificate_fingerprint(&self) -> &str {
        &self.fingerprint
    }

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
    use_ip_sni: bool,
    observed_fingerprint: Option<Arc<Mutex<Option<String>>>>,
}

impl QuicViewerClient {
    pub fn new() -> Result<Self> {
        Self::with_custom_verifier(Arc::new(P2pSelfSignedVerifier(None)), false, None)
    }

    pub fn new_pinned(fingerprint: &str) -> Result<Self> {
        anyhow::ensure!(
            fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
            "配对码中的证书指纹无效"
        );
        Self::with_custom_verifier(
            Arc::new(P2pSelfSignedVerifier(Some(fingerprint.to_ascii_lowercase()))),
            false,
            None,
        )
    }

    /// 将已完成 UDP 打洞的套接字直接升级为钉扎证书指纹的 QUIC 客户端
    pub fn from_udp_socket_pinned(socket: std::net::UdpSocket, fingerprint: &str) -> Result<Self> {
        anyhow::ensure!(
            fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
            "配对码中的证书指纹无效"
        );
        Self::with_custom_verifier_and_socket(
            Some(socket),
            Arc::new(P2pSelfSignedVerifier(Some(fingerprint.to_ascii_lowercase()))),
            false,
            None,
        )
    }

    /// 私人网络（Mesh）强身份校验客户端：
    /// 1. 在 TLS 握手阶段校验对端证书必须由同私人网络 CA 签发且 SAN 匹配目标虚拟 IP（发送凭据前即拦截伪造/错网主机）；
    /// 2. 若本地已记录该设备持久证书指纹（TOFU），同时强制校验证书指纹一致，防止同网 IP 复用或中间人冒充。
    pub fn new_mesh_verified(
        network_token: &str,
        expected_peer_fingerprint: Option<&str>,
    ) -> Result<Self> {
        let _ = default_provider().install_default();
        let (ca_cert, _) = derive_mesh_root_ca(network_token)?;
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(ca_cert.der().to_vec()))
            .context("装载私人网络 CA 根证书失败")?;
        let webpki = WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(default_provider()),
        )
        .build()
        .context("构建私人网络 TLS 证书校验器失败")?;

        let expected = match expected_peer_fingerprint {
            Some(fp) => {
                let clean = fp.trim().to_ascii_lowercase();
                anyhow::ensure!(
                    clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()),
                    "已钉扎的设备证书指纹格式无效"
                );
                Some(clean)
            }
            None => None,
        };
        let observed = Arc::new(Mutex::new(None));
        let verifier = Arc::new(MeshServerCertVerifier {
            inner: webpki,
            expected_fingerprint: expected,
            observed_fingerprint: observed.clone(),
        });
        Self::with_custom_verifier(verifier, true, Some(observed))
    }

    pub fn from_pairing_code(code: &str) -> Result<(Self, &str)> {
        let (fingerprint, token) = code.trim().split_once('.').context("无效的桌面配对码")?;
        anyhow::ensure!(!token.is_empty(), "无效的桌面配对码");
        Ok((Self::new_pinned(fingerprint)?, token))
    }

    fn with_custom_verifier(
        verifier: Arc<dyn ServerCertVerifier>,
        use_ip_sni: bool,
        observed_fingerprint: Option<Arc<Mutex<Option<String>>>>,
    ) -> Result<Self> {
        Self::with_custom_verifier_and_socket(None, verifier, use_ip_sni, observed_fingerprint)
    }

    fn with_custom_verifier_and_socket(
        socket: Option<std::net::UdpSocket>,
        verifier: Arc<dyn ServerCertVerifier>,
        use_ip_sni: bool,
        observed_fingerprint: Option<Arc<Mutex<Option<String>>>>,
    ) -> Result<Self> {
        let _ = default_provider().install_default();
        let mut client_crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        client_crypto.alpn_protocols = vec![ALPN_MY_REMOTE_V1.to_vec()];

        let mut client_cfg = ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
        ));
        client_cfg.transport_config(build_transport_config()?);

        let mut endpoint = match socket {
            Some(udp) => {
                udp.set_nonblocking(true)?;
                let runtime =
                    quinn::default_runtime().ok_or_else(|| anyhow!("缺少可用的异步 UDP 运行时"))?;
                Endpoint::new(EndpointConfig::default(), None, udp, runtime)?
            }
            None => Endpoint::client("0.0.0.0:0".parse()?)?,
        };
        endpoint.set_default_client_config(client_cfg);
        Ok(Self {
            endpoint,
            use_ip_sni,
            observed_fingerprint,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// 返回本次已通过私人网络 CA 校验的对端设备持久证书指纹（供首次建连后钉扎到 `SavedPeer`）
    pub fn verified_peer_fingerprint(&self) -> Option<String> {
        self.observed_fingerprint
            .as_ref()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    }

    pub async fn connect(&self, remote_addr: SocketAddr) -> Result<Connection> {
        let sni = if self.use_ip_sni {
            remote_addr.ip().to_string()
        } else {
            "my-remote.local".to_string()
        };
        self.connect_with_sni(remote_addr, &sni).await
    }

    /// 拨号到指定传输地址，但按 `server_name`（如 EasyTier no_tun 本地端口转发时的对端真实虚拟 IP）校验 TLS 证书 SAN
    pub async fn connect_with_sni(
        &self,
        remote_addr: SocketAddr,
        server_name: &str,
    ) -> Result<Connection> {
        let conn = self
            .endpoint
            .connect(remote_addr, server_name)?
            .await
            .map_err(|e| anyhow!("QUIC 连接 {} 失败: {}", remote_addr, e))?;
        Ok(conn)
    }
}

/// 私人网络 TLS 校验器：使用标准 WebPKI 校验私人网络根 CA 链 + 目标 IP SAN，并附加设备持久证书指纹钉扎
#[derive(Debug)]
struct MeshServerCertVerifier {
    inner: Arc<WebPkiServerVerifier>,
    expected_fingerprint: Option<String>,
    observed_fingerprint: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for MeshServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|e| {
                RustlsError::General(format!(
                    "目标设备身份验证失败（请确认对端已升级至 v0.10.5+ 且属于同一私人网络）: {e}"
                ))
            })?;
        let actual_fp = format!("{:x}", Sha256::digest(end_entity.as_ref()));
        if let Some(pin) = &self.expected_fingerprint {
            if *pin != actual_fp {
                return Err(RustlsError::General(
                    "目标设备身份证书指纹已变更（可能已重装系统或 IP 被其他设备占用）；若确认可信，请在设备列表中移除该设备旧记录后重新连接"
                        .into(),
                ));
            }
        }
        if let Ok(mut guard) = self.observed_fingerprint.lock() {
            *guard = Some(actual_fp);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mesh_verified_client_enforces_network_ca_ip_san_and_device_pinning() {
        let key_path = std::env::temp_dir().join(format!(
            "lucidesk_mesh_id_ut_{}_{}.key",
            std::process::id(),
            rand::random::<u32>()
        ));
        let server = QuicHostServer::bind_mesh(
            "127.0.0.1:0".parse().unwrap(),
            "mesh-token-alpha",
            Some(&key_path),
        )
        .unwrap();
        let addr = server.local_addr();
        let expected_fp = server.certificate_fingerprint().to_string();

        // 重启后复用同一持久设备密钥必须产生完全一致的指纹（确保跨重启/升级无感钉扎）
        let server_restarted = QuicHostServer::bind_mesh(
            "127.0.0.1:0".parse().unwrap(),
            "mesh-token-alpha",
            Some(&key_path),
        )
        .unwrap();
        assert_eq!(server_restarted.certificate_fingerprint(), expected_fp);
        server_restarted.close();

        let accept_task = tokio::spawn(async move {
            for _ in 0..4 {
                if let Some(incoming) = server.accept().await {
                    let _ = incoming.await;
                }
            }
        });

        // 1. 同私人网络首次连接：通过私人网络 CA + IP SAN 校验，并返回可钉扎的持久指纹
        let client_ok = QuicViewerClient::new_mesh_verified("mesh-token-alpha", None).unwrap();
        let conn = client_ok.connect(addr).await.expect("same mesh should verify");
        assert_eq!(
            client_ok.verified_peer_fingerprint().as_deref(),
            Some(expected_fp.as_str())
        );
        conn.close(0u32.into(), b"ok");

        // 2. 使用已钉扎指纹二次连接：通过校验
        let client_pinned =
            QuicViewerClient::new_mesh_verified("mesh-token-alpha", Some(&expected_fp)).unwrap();
        let conn2 = client_pinned
            .connect(addr)
            .await
            .expect("pinned mesh peer should verify");
        conn2.close(0u32.into(), b"ok");

        // 3. 错误的私人网络令牌：TLS 握手阶段直接拒绝（绝不发送 ClientHello）
        let client_wrong_net =
            QuicViewerClient::new_mesh_verified("mesh-token-other", None).unwrap();
        assert!(
            client_wrong_net.connect(addr).await.is_err(),
            "mismatched mesh CA must fail TLS verification"
        );

        // 4. 钉扎指纹不匹配（同网 IP 被其他主机冒充）：TLS 握手阶段直接拒绝
        let fake_pin = "0".repeat(64);
        let client_wrong_pin =
            QuicViewerClient::new_mesh_verified("mesh-token-alpha", Some(&fake_pin)).unwrap();
        assert!(
            client_wrong_pin.connect(addr).await.is_err(),
            "mismatched device fingerprint must fail TLS verification"
        );

        accept_task.abort();
        let _ = std::fs::remove_file(&key_path);
    }
}

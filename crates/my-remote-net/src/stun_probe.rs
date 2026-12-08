//! 物理出口硬绑定 STUN 探测与 NAT 步长检测器
//!
//! 关键能力：在 Windows 上通过 IP_UNICAST_IF、macOS 上通过 IP_BOUND_IF、
//! Linux 上通过 SO_BINDTODEVICE 绕过代理 TUN 默认路由，测出物理网关的真实 NAT 类型与端口步长。

use crate::doh::resolve_ipv4_doh;
use crate::nic_filter::NicInfo;
use anyhow::{anyhow, Context, Result};
use my_remote_proto::NatType;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

pub const DEFAULT_STUN_HOSTS: &[(&str, u16)] = &[
    ("stun.miwifi.com", 3478),
    ("stun.chat.bilibili.com", 3478),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StunProbeReport {
    pub physical_nic: String,
    pub physical_ip: Ipv4Addr,
    pub public_ip: Option<Ipv4Addr>,
    pub probe1_mapped: Option<SocketAddrV4>,
    pub probe2_mapped: Option<SocketAddrV4>,
    pub round2_probe1_mapped: Option<SocketAddrV4>,
    pub nat_type: NatType,
}

/// 创建一个强制绑定到指定物理出口网卡的 IPv4 UDP Socket（绕过代理 TUN 路由）
pub fn create_physical_udp_socket(nic: &NicInfo) -> Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .context("创建 UDP socket 失败")?;

    bind_socket_to_nic(&sock, nic)?;

    let local = SocketAddrV4::new(nic.ipv4, 0);
    sock.bind(&local.into())
        .with_context(|| format!("UDP socket 绑定本地地址 {} 失败", local))?;
    sock.set_read_timeout(Some(Duration::from_millis(2500)))?;
    sock.set_write_timeout(Some(Duration::from_millis(2500)))?;

    Ok(sock.into())
}

/// 创建一个强制绑定到指定物理出口网卡的 IPv4 TCP Socket（用于健康检查与直连）
pub fn create_physical_tcp_socket(nic: &NicInfo) -> Result<Socket> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
        .context("创建 TCP socket 失败")?;

    bind_socket_to_nic(&sock, nic)?;

    let local = SocketAddrV4::new(nic.ipv4, 0);
    sock.bind(&local.into())
        .with_context(|| format!("TCP socket 绑定本地地址 {} 失败", local))?;

    Ok(sock)
}

fn bind_socket_to_nic(sock: &Socket, nic: &NicInfo) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_UNICAST_IF};

        // Windows IP_UNICAST_IF 要求网络字节序 (big-endian) 的接口索引
        let if_index_be: u32 = nic.if_index.to_be();
        let ret = unsafe {
            setsockopt(
                sock.as_raw_socket() as _,
                IPPROTO_IP as i32,
                IP_UNICAST_IF as i32,
                (&if_index_be as *const u32) as *const u8,
                std::mem::size_of::<u32>() as i32,
            )
        };
        if ret != 0 {
            return Err(anyhow!(
                "Windows setsockopt(IP_UNICAST_IF, ifIndex={}) 失败: {}",
                nic.if_index,
                std::io::Error::last_os_error()
            ));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(idx) = std::num::NonZeroU32::new(nic.if_index) {
            sock.bind_device_by_index_v4(Some(idx))
                .with_context(|| format!("macOS IP_BOUND_IF({}) 失败", nic.if_index))?;
        }
    }

    #[cfg(target_os = "linux")]
    {
        // Linux SO_BINDTODEVICE 在非 root 下可能返回 EPERM，失败时回退到 bind(local_ip)
        let _ = sock.bind_device(Some(nic.name.as_bytes()));
    }

    Ok(())
}

pub(crate) fn build_stun_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut req = [0u8; 20];
    req[0] = 0x00;
    req[1] = 0x01; // Binding Request
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE);
    let mut tx_id = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut tx_id);
    req[8..20].copy_from_slice(&tx_id);
    (req, tx_id)
}

pub(crate) fn parse_stun_mapped_addr(buf: &[u8], expected_tx: &[u8; 12]) -> Option<SocketAddrV4> {
    if buf.len() < 20 || &buf[8..20] != expected_tx {
        return None;
    }
    let mut pos = 20;
    while pos + 4 <= buf.len() {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > buf.len() {
            break;
        }
        // 0x0020 = XOR-MAPPED-ADDRESS, IPv4 family = 0x01
        if attr_type == 0x0020 && attr_len >= 8 && buf[pos + 1] == 0x01 {
            let xport = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) ^ 0x2112;
            let ip = Ipv4Addr::new(
                buf[pos + 4] ^ STUN_MAGIC_COOKIE[0],
                buf[pos + 5] ^ STUN_MAGIC_COOKIE[1],
                buf[pos + 6] ^ STUN_MAGIC_COOKIE[2],
                buf[pos + 7] ^ STUN_MAGIC_COOKIE[3],
            );
            return Some(SocketAddrV4::new(ip, xport));
        }
        // 0x0001 = MAPPED-ADDRESS fallback
        if attr_type == 0x0001 && attr_len >= 8 && buf[pos + 1] == 0x01 {
            let port = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]);
            let ip = Ipv4Addr::new(buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]);
            return Some(SocketAddrV4::new(ip, port));
        }
        pos += (attr_len + 3) & !3;
    }
    None
}

fn query_stun_once(sock: &UdpSocket, server: SocketAddrV4) -> Result<SocketAddrV4> {
    let (req, tx_id) = build_stun_binding_request();
    sock.send_to(&req, SocketAddr::V4(server))
        .with_context(|| format!("发送 STUN 请求至 {} 失败", server))?;
    let mut buf = [0u8; 512];
    let (n, _) = sock
        .recv_from(&mut buf)
        .with_context(|| format!("等待 STUN {} 响应超时", server))?;
    parse_stun_mapped_addr(&buf[..n], &tx_id)
        .ok_or_else(|| anyhow!("无法解析 STUN {} 返回的公网映射地址", server))
}

/// 通过物理出口网卡执行两轮 STUN 探测，精确判定真实 NAT 类型与端口步长
pub async fn probe_physical_nat(nic: &NicInfo) -> Result<StunProbeReport> {
    let ips1 = resolve_ipv4_doh(DEFAULT_STUN_HOSTS[0].0).await?;
    let ips2 = resolve_ipv4_doh(DEFAULT_STUN_HOSTS[1].0).await?;

    let stun1 = SocketAddrV4::new(ips1[0], DEFAULT_STUN_HOSTS[0].1);
    let stun2 = SocketAddrV4::new(ips2[0], DEFAULT_STUN_HOSTS[1].1);
    let nic_clone = nic.clone();

    tokio::task::spawn_blocking(move || {
        // 第 1 轮：同一本地 UDP Socket 依次探测两个不同 STUN 服务器 -> 判断 Cone vs Symmetric
        let sock1 = create_physical_udp_socket(&nic_clone)?;
        let m1 = query_stun_once(&sock1, stun1)?;
        let m2 = query_stun_once(&sock1, stun2)?;

        // 第 2 轮：新本地 UDP Socket 再测 STUN1 -> 判断对称型 NAT 的端口递增步长 Δ
        let sock2 = create_physical_udp_socket(&nic_clone)?;
        let r2_m1 = query_stun_once(&sock2, stun1).ok();

        let nat_type = if m1.ip() == m2.ip() && m1.port() == m2.port() {
            NatType::Cone
        } else if let Some(m1_next) = r2_m1 {
            let delta = m1_next.port() as i32 - m1.port() as i32;
            if delta.abs() <= 16 && delta != 0 {
                NatType::SymmetricPredictable { delta }
            } else {
                NatType::SymmetricRandom
            }
        } else {
            NatType::SymmetricRandom
        };

        Ok(StunProbeReport {
            physical_nic: nic_clone.name,
            physical_ip: nic_clone.ipv4,
            public_ip: Some(*m1.ip()),
            probe1_mapped: Some(m1),
            probe2_mapped: Some(m2),
            round2_probe1_mapped: r2_m1,
            nat_type,
        })
    })
    .await?
}

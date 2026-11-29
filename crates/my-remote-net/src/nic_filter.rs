//! 智能物理出口网卡识别与虚拟/代理网卡过滤器
//!
//! 解决多网卡环境下 Clash TUN (198.18.x.x)、公司 SSL VPN (Sangfor)、
//! Tailscale、EasyTier TUN、Hyper-V/WSL/Docker 干扰 STUN 与 P2P 打洞的问题。

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NicInfo {
    pub name: String,
    pub description: String,
    pub if_index: u32,
    pub ipv4: Ipv4Addr,
    pub has_gateway: bool,
    pub is_physical: bool,
    pub reject_reason: Option<String>,
    pub priority_score: i32,
}

/// 判断是否为 RFC 2544 / Clash Fake-IP 网段 (198.18.0.0/15)
pub fn is_fake_ip_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

/// 判断是否为 Tailscale / EasyTier 常用 CGNAT 虚拟网段 (100.64.0.0/10)
pub fn is_cgnat_virtual_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

/// 判断网卡名或描述是否属于已知虚拟/代理/VPN 网卡
pub fn detect_virtual_keyword(name: &str, desc: &str) -> Option<&'static str> {
    let combined = format!("{} {}", name.to_lowercase(), desc.to_lowercase());
    const BLOCKLIST: &[&str] = &[
        "meta",
        "clash",
        "mihomo",
        "sing-box",
        "wintun",
        "tailscale",
        "zerotier",
        "easytier",
        "et_",
        "sangfor",
        "vethernet",
        "hyper-v",
        "vmware",
        "vmnet",
        "virtualbox",
        "vbox",
        "docker",
        "wsl",
        "openvpn",
        "tap-windows",
        "wireguard",
        "utun",
        "loopback",
        "virtual",
        "tunnel",
        "vpn",
    ];
    BLOCKLIST
        .iter()
        .copied()
        .find(|kw| combined.contains(kw))
}

pub fn classify_ipv4(ip: Ipv4Addr) -> Option<&'static str> {
    if ip.is_loopback() {
        return Some("loopback");
    }
    if ip.is_link_local() {
        return Some("link-local/APIPA (169.254.x.x)");
    }
    if is_fake_ip_v4(ip) {
        return Some("proxy Fake-IP (198.18.0.0/15)");
    }
    if is_cgnat_virtual_v4(ip) {
        return Some("CGNAT/overlay (100.64.0.0/10)");
    }
    None
}

/// 枚举本机所有已启用的 IPv4 网卡并完成物理/虚拟打分
pub fn enumerate_nics() -> Result<Vec<NicInfo>> {
    let mut nics = enumerate_nics_platform()?;
    nics.sort_by(|a, b| b.priority_score.cmp(&a.priority_score));
    Ok(nics)
}

/// 选出最优的真实物理出口网卡
pub fn select_best_physical_nic() -> Result<NicInfo> {
    let nics = enumerate_nics()?;
    nics.into_iter()
        .find(|n| n.is_physical)
        .ok_or_else(|| anyhow!("未找到可用的真实物理 IPv4 出口网卡"))
}

#[cfg(windows)]
fn enumerate_nics_platform() -> Result<Vec<NicInfo>> {
    use ipconfig::{IfType, OperStatus};
    use std::net::IpAddr;

    let adapters = ipconfig::get_adapters()?;
    let mut result = Vec::new();

    for adapter in adapters {
        if adapter.oper_status() != OperStatus::IfOperStatusUp {
            continue;
        }
        let name = adapter.friendly_name().to_string();
        let desc = adapter.description().to_string();
        let if_index = adapter.ipv6_if_index();
        let has_gateway = adapter
            .gateways()
            .iter()
            .any(|g| matches!(g, IpAddr::V4(_)));
        let if_type = adapter.if_type();

        for ip in adapter.ip_addresses() {
            let IpAddr::V4(v4) = *ip else { continue };

            let mut reject_reason = None;
            if let Some(reason) = classify_ipv4(v4) {
                reject_reason = Some(reason.to_string());
            } else if matches!(if_type, IfType::Tunnel | IfType::SoftwareLoopback) {
                reject_reason = Some(format!("virtual IfType ({:?})", if_type));
            } else if let Some(kw) = detect_virtual_keyword(&name, &desc) {
                reject_reason = Some(format!("matched virtual keyword '{}'", kw));
            }

            let is_physical = reject_reason.is_none() && if_index > 0;
            let mut score = if is_physical { 100 } else { -100 };
            if has_gateway {
                score += 50;
            }
            if matches!(if_type, IfType::EthernetCsmacd) {
                score += 20; // 有线网卡优先于 Wi-Fi
            } else if matches!(if_type, IfType::Ieee80211) {
                score += 10;
            }

            result.push(NicInfo {
                name: name.clone(),
                description: desc.clone(),
                if_index,
                ipv4: v4,
                has_gateway,
                is_physical,
                reject_reason,
                priority_score: score,
            });
        }
    }

    Ok(result)
}

#[cfg(unix)]
fn enumerate_nics_platform() -> Result<Vec<NicInfo>> {
    use std::ffi::CString;
    use std::net::IpAddr;

    let addrs = if_addrs::get_if_addrs()?;
    let mut result = Vec::new();

    for iface in addrs {
        let IpAddr::V4(v4) = iface.addr.ip() else {
            continue;
        };
        let name = iface.name.clone();
        let if_index = CString::new(name.as_str())
            .ok()
            .map(|c| unsafe { libc::if_nametoindex(c.as_ptr()) })
            .unwrap_or(0);

        let mut reject_reason = None;
        if let Some(reason) = classify_ipv4(v4) {
            reject_reason = Some(reason.to_string());
        } else if let Some(kw) = detect_virtual_keyword(&name, "") {
            reject_reason = Some(format!("matched virtual keyword '{}'", kw));
        } else if name.starts_with("lo")
            || name.starts_with("br-")
            || name.starts_with("veth")
            || name.starts_with("virbr")
            || name.starts_with("awdl")
            || name.starts_with("llw")
        {
            reject_reason = Some("system/container virtual interface".to_string());
        }

        let is_physical = reject_reason.is_none() && if_index > 0;
        let mut score = if is_physical { 100 } else { -100 };
        if name.starts_with("en") || name.starts_with("eth") || name.starts_with("enp") {
            score += 20;
        } else if name.starts_with("wl") {
            score += 10;
        }

        result.push(NicInfo {
            name,
            description: String::new(),
            if_index,
            ipv4: v4,
            has_gateway: is_physical,
            is_physical,
            reject_reason,
            priority_score: score,
        });
    }

    Ok(result)
}

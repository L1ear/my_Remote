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

/// 真实物理 IPv4 网络出口指纹（用于判断 OS 网络变更事件是否真的改变了物理网卡/IP/默认网关）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PhysicalNetworkFingerprint {
    /// 已排序去重的物理 IPv4 网卡：(if_index, name, ipv4, has_gateway)
    pub physical_v4_nics: Vec<(u32, String, Ipv4Addr, bool)>,
    /// 已排序去重的物理默认 IPv4 网关：(if_index, gateway_ipv4)
    pub default_v4_gateways: Vec<(u32, Ipv4Addr)>,
}

/// 采样当前真实物理 IPv4 网络出口指纹（忽略虚拟/代理/TUN/Loopback/APIPA 网卡）。
pub fn capture_physical_network_fingerprint() -> PhysicalNetworkFingerprint {
    let mut fp = capture_physical_network_fingerprint_platform();
    fp.physical_v4_nics.sort();
    fp.physical_v4_nics.dedup();
    fp.default_v4_gateways.sort();
    fp.default_v4_gateways.dedup();
    fp
}

#[cfg(windows)]
fn capture_physical_network_fingerprint_platform() -> PhysicalNetworkFingerprint {
    use ipconfig::{IfType, OperStatus};
    use std::net::IpAddr;

    let Ok(adapters) = ipconfig::get_adapters() else {
        return PhysicalNetworkFingerprint::default();
    };
    let ipv4_index_map = windows_ipv4_if_index_map();
    let mut fp = PhysicalNetworkFingerprint::default();

    for adapter in adapters {
        if adapter.oper_status() != OperStatus::IfOperStatusUp {
            continue;
        }
        let if_type = adapter.if_type();
        if matches!(if_type, IfType::Tunnel | IfType::SoftwareLoopback) {
            continue;
        }
        let name = adapter.friendly_name().to_string();
        let desc = adapter.description().to_string();
        if detect_virtual_keyword(&name, &desc).is_some() {
            continue;
        }
        let alias_if_index = windows_resolve_if_index_by_alias(&name);
        let fallback_v6_index = adapter.ipv6_if_index();
        let v4_gateways: Vec<Ipv4Addr> = adapter
            .gateways()
            .iter()
            .filter_map(|g| match *g {
                IpAddr::V4(gw) if !gw.is_unspecified() && classify_ipv4(gw).is_none() => Some(gw),
                _ => None,
            })
            .collect();
        let has_gateway = !v4_gateways.is_empty();

        let mut adapter_if_index = 0u32;
        for ip in adapter.ip_addresses() {
            let IpAddr::V4(v4) = *ip else { continue };
            if classify_ipv4(v4).is_some() {
                continue;
            }
            let if_index = ipv4_index_map
                .get(&v4)
                .copied()
                .filter(|&idx| idx > 0)
                .or(alias_if_index)
                .unwrap_or(fallback_v6_index);
            if if_index == 0 {
                continue;
            }
            adapter_if_index = if_index;
            fp.physical_v4_nics
                .push((if_index, name.clone(), v4, has_gateway));
        }

        if adapter_if_index > 0 {
            for gw in v4_gateways {
                fp.default_v4_gateways.push((adapter_if_index, gw));
            }
        }
    }

    fp
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_default_route_output(text: &str) -> Option<(String, Ipv4Addr)> {
    let mut iface = None;
    let mut gw = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("interface:") {
            let dev = rest.trim();
            if !dev.is_empty() {
                iface = Some(dev.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("gateway:") {
            if let Ok(ip) = rest.trim().parse::<Ipv4Addr>() {
                if !ip.is_unspecified() && classify_ipv4(ip).is_none() {
                    gw = Some(ip);
                }
            }
        }
    }
    let dev = iface?;
    let ip = gw?;
    if is_unix_virtual_iface_name(&dev) {
        return None;
    }
    Some((dev, ip))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_route_default_gateways(text: &str) -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let gw_hex = cols[2];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        // RTF_UP (0x1) | RTF_GATEWAY (0x2)
        if dest != "00000000" || (flags & 0x3) != 0x3 || is_unix_virtual_iface_name(iface) {
            continue;
        }
        if let Ok(raw) = u32::from_str_radix(gw_hex, 16) {
            let ip = Ipv4Addr::from(raw.to_ne_bytes());
            if !ip.is_unspecified() && classify_ipv4(ip).is_none() {
                out.push((iface.to_string(), ip));
            }
        }
    }
    out
}

#[cfg(any(unix, test))]
fn is_unix_virtual_iface_name(name: &str) -> bool {
    if detect_virtual_keyword(name, "").is_some() {
        return true;
    }
    [
        "lo", "tun", "tap", "br-", "bridge", "veth", "virbr", "awdl", "llw", "gif", "stf",
        "anpi", "nan", "wg",
    ]
    .iter()
    .any(|pfx| name.starts_with(pfx))
}

#[cfg(unix)]
fn capture_physical_network_fingerprint_platform() -> PhysicalNetworkFingerprint {
    use std::ffi::CString;
    use std::net::IpAddr;

    let mut fp = PhysicalNetworkFingerprint::default();
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return fp;
    };

    for iface in addrs {
        let IpAddr::V4(v4) = iface.addr.ip() else {
            continue;
        };
        if classify_ipv4(v4).is_some() {
            continue;
        }
        let name = iface.name;
        if is_unix_virtual_iface_name(&name) {
            continue;
        }
        #[cfg(target_os = "linux")]
        if std::path::Path::new(&format!("/sys/class/net/{name}/tun_flags")).exists() {
            continue;
        }
        let if_index = CString::new(name.as_str())
            .ok()
            .map(|c| unsafe { libc::if_nametoindex(c.as_ptr()) })
            .unwrap_or(0);
        if if_index == 0 {
            continue;
        }
        let has_gateway = unix_iface_has_scoped_gateway(&name, if_index, v4);
        fp.physical_v4_nics.push((if_index, name, v4, has_gateway));
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/sbin/route")
            .args(["-n", "get", "default"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some((dev, gw)) = parse_macos_default_route_output(&text) {
                    let idx = CString::new(dev.as_str())
                        .ok()
                        .map(|c| unsafe { libc::if_nametoindex(c.as_ptr()) })
                        .unwrap_or(0);
                    if idx > 0 {
                        fp.default_v4_gateways.push((idx, gw));
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/net/route") {
            for (dev, gw) in parse_linux_proc_route_default_gateways(&text) {
                if std::path::Path::new(&format!("/sys/class/net/{dev}/tun_flags")).exists() {
                    continue;
                }
                let idx = CString::new(dev.as_str())
                    .ok()
                    .map(|c| unsafe { libc::if_nametoindex(c.as_ptr()) })
                    .unwrap_or(0);
                if idx > 0 {
                    fp.default_v4_gateways.push((idx, gw));
                }
            }
        }
    }

    fp
}

#[cfg(not(any(windows, unix)))]
fn capture_physical_network_fingerprint_platform() -> PhysicalNetworkFingerprint {
    PhysicalNetworkFingerprint::default()
}

#[cfg(windows)]
fn windows_ipv4_if_index_map() -> std::collections::HashMap<Ipv4Addr, u32> {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE,
    };

    let mut map = HashMap::new();
    let mut size: u32 = 0;
    let first = unsafe { GetIpAddrTable(std::ptr::null_mut(), &mut size, 0) };
    if first != ERROR_INSUFFICIENT_BUFFER && first != NO_ERROR {
        return map;
    }
    if size < std::mem::size_of::<MIB_IPADDRTABLE>() as u32 {
        return map;
    }

    // 按 u32 对齐分配缓冲区，避免对 MIB_IPADDRTABLE 的未对齐访问
    let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
    let mut buf = vec![0u32; words];
    let ret = unsafe { GetIpAddrTable(buf.as_mut_ptr().cast::<MIB_IPADDRTABLE>(), &mut size, 0) };
    if ret != NO_ERROR {
        return map;
    }

    let table_ptr = buf.as_ptr().cast::<MIB_IPADDRTABLE>();
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    let header_bytes = std::mem::offset_of!(MIB_IPADDRTABLE, table);
    let max_entries = (size as usize)
        .saturating_sub(header_bytes)
        / std::mem::size_of::<MIB_IPADDRROW_XP>();
    let safe_count = count.min(max_entries);

    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_IPADDRROW_XP>() };
    for i in 0..safe_count {
        let row = unsafe { &*rows_ptr.add(i) };
        let ip = Ipv4Addr::from(u32::from_be(row.dwAddr));
        if row.dwIndex > 0 {
            map.insert(ip, row.dwIndex);
        }
    }
    map
}

#[cfg(windows)]
fn windows_resolve_if_index_by_alias(friendly_name: &str) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        ConvertInterfaceAliasToLuid, ConvertInterfaceLuidToIndex,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;

    let wide: Vec<u16> = std::ffi::OsStr::new(friendly_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut luid = NET_LUID_LH { Value: 0 };
    let r1 = unsafe { ConvertInterfaceAliasToLuid(wide.as_ptr(), &mut luid) };
    if r1 != NO_ERROR {
        return None;
    }
    let mut index: u32 = 0;
    let r2 = unsafe { ConvertInterfaceLuidToIndex(&luid, &mut index) };
    if r2 == NO_ERROR && index > 0 {
        Some(index)
    } else {
        None
    }
}

#[cfg(windows)]
fn enumerate_nics_platform() -> Result<Vec<NicInfo>> {
    use ipconfig::{IfType, OperStatus};
    use std::net::IpAddr;

    let adapters = ipconfig::get_adapters()?;
    let ipv4_index_map = windows_ipv4_if_index_map();
    let mut result = Vec::new();

    for adapter in adapters {
        if adapter.oper_status() != OperStatus::IfOperStatusUp {
            continue;
        }
        let name = adapter.friendly_name().to_string();
        let desc = adapter.description().to_string();
        let alias_if_index = windows_resolve_if_index_by_alias(&name);
        let fallback_v6_index = adapter.ipv6_if_index();
        let has_gateway = adapter
            .gateways()
            .iter()
            .any(|g| matches!(g, IpAddr::V4(_)));
        let if_type = adapter.if_type();

        for ip in adapter.ip_addresses() {
            let IpAddr::V4(v4) = *ip else { continue };

            // 优先使用 GetIpAddrTable 返回的真实 IPv4 dwIndex，其次按接口别名经 LUID 转换；
            // 仅在极端回退路径下才参考 ipv6_if_index，彻底修复纯 IPv4 网卡 (ipv6_if_index == 0) 被误判淘汰的问题。
            let if_index = ipv4_index_map
                .get(&v4)
                .copied()
                .filter(|&idx| idx > 0)
                .or(alias_if_index)
                .unwrap_or(fallback_v6_index);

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

#[cfg(target_os = "macos")]
fn unix_iface_has_scoped_gateway(_name: &str, if_index: u32, local_ip: Ipv4Addr) -> bool {
    let Some(nz) = std::num::NonZeroU32::new(if_index) else {
        return false;
    };
    let Ok(sock) = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    ) else {
        return false;
    };
    if sock.bind_device_by_index_v4(Some(nz)).is_err() {
        return false;
    }
    let bind_addr = std::net::SocketAddrV4::new(local_ip, 0);
    if sock.bind(&bind_addr.into()).is_err() {
        return false;
    }
    let probe_dst = std::net::SocketAddrV4::new(Ipv4Addr::new(223, 5, 5, 5), 80);
    sock.connect(&probe_dst.into()).is_ok()
}

#[cfg(target_os = "macos")]
fn unix_physical_service_order() -> Vec<String> {
    let mut ordered = Vec::new();
    if let Ok(out) = std::process::Command::new("/usr/sbin/scutil")
        .arg("--nwi")
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(rest) = line.trim().strip_prefix("Network interfaces:") {
                    for dev in rest.split_whitespace() {
                        let clean = dev.trim_matches(',');
                        if !clean.is_empty()
                            && detect_virtual_keyword(clean, "").is_none()
                            && !ordered.iter().any(|x| x == clean)
                        {
                            ordered.push(clean.to_string());
                        }
                    }
                }
            }
        }
    }
    ordered
}

#[cfg(target_os = "linux")]
fn unix_iface_has_scoped_gateway(name: &str, _if_index: u32, _local_ip: Ipv4Addr) -> bool {
    unix_physical_service_order().iter().any(|x| x == name)
}

#[cfg(target_os = "linux")]
fn unix_physical_service_order() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/proc/net/route") else {
        return Vec::new();
    };
    let mut candidates: Vec<(u32, String)> = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        if dest == "00000000" && (flags & 0x3) == 0x3 && detect_virtual_keyword(iface, "").is_none()
        {
            candidates.push((metric, iface.to_string()));
        }
    }
    candidates.sort_by_key(|(m, _)| *m);
    let mut ordered = Vec::new();
    for (_, iface) in candidates {
        if !ordered.iter().any(|x| x == &iface) {
            ordered.push(iface);
        }
    }
    ordered
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn unix_iface_has_scoped_gateway(_name: &str, _if_index: u32, _local_ip: Ipv4Addr) -> bool {
    true
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn unix_physical_service_order() -> Vec<String> {
    Vec::new()
}

#[cfg(unix)]
fn enumerate_nics_platform() -> Result<Vec<NicInfo>> {
    use std::ffi::CString;
    use std::net::IpAddr;

    let addrs = if_addrs::get_if_addrs()?;
    let service_order = unix_physical_service_order();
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
        } else if [
            "lo", "tun", "tap", "br-", "bridge", "veth", "virbr", "awdl", "llw", "gif", "stf",
            "anpi", "nan", "wg",
        ]
        .iter()
        .any(|pfx| name.starts_with(pfx))
        {
            reject_reason = Some("system/container virtual interface".to_string());
        }
        #[cfg(target_os = "linux")]
        if reject_reason.is_none()
            && std::path::Path::new(&format!("/sys/class/net/{name}/tun_flags")).exists()
        {
            reject_reason = Some("Linux TUN/TAP virtual interface".to_string());
        }

        let is_physical = reject_reason.is_none() && if_index > 0;
        let has_gateway = is_physical && unix_iface_has_scoped_gateway(&name, if_index, v4);
        let mut score = if is_physical { 100 } else { -100 };
        if has_gateway {
            score += 50;
        }
        if let Some(rank) = service_order.iter().position(|d| d == &name) {
            score += (60i32 - (rank as i32) * 10).max(15);
        }
        if name.starts_with("eth")
            || name.starts_with("enp")
            || name.starts_with("eno")
            || name.starts_with("ens")
        {
            score += 25;
        } else if name.starts_with("en") {
            score += 20;
        } else if name.starts_with("wl") {
            score += 10;
        }

        result.push(NicInfo {
            name,
            description: String::new(),
            if_index,
            ipv4: v4,
            has_gateway,
            is_physical,
            reject_reason,
            priority_score: score,
        });
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_classification_blocks_fake_ip_cgnat_loopback_and_link_local() {
        assert!(is_fake_ip_v4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_fake_ip_v4(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!is_fake_ip_v4(Ipv4Addr::new(198, 20, 0, 1)));
        assert!(is_cgnat_virtual_v4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_cgnat_virtual_v4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_cgnat_virtual_v4(Ipv4Addr::new(100, 128, 0, 1)));
        assert!(classify_ipv4(Ipv4Addr::LOCALHOST).is_some());
        assert!(classify_ipv4(Ipv4Addr::new(169, 254, 1, 2)).is_some());
        assert!(classify_ipv4(Ipv4Addr::new(192, 168, 1, 10)).is_none());
        assert!(detect_virtual_keyword("Meta", "Clash TUN").is_some());
        assert!(detect_virtual_keyword("Ethernet", "Realtek PCIe GbE").is_none());
    }

    #[test]
    fn parse_macos_default_route_ignores_virtual_and_extracts_physical_gw() {
        let physical = "\
   route to: default
destination: default
       mask: default
    gateway: 192.168.1.1
  interface: en0
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>
";
        assert_eq!(
            parse_macos_default_route_output(physical),
            Some(("en0".to_string(), Ipv4Addr::new(192, 168, 1, 1)))
        );

        let tun = "\
    gateway: 198.18.0.1
  interface: utun4
";
        assert_eq!(parse_macos_default_route_output(tun), None);
    }

    #[test]
    fn parse_linux_proc_route_extracts_physical_default_gateways() {
        let gw_hex = format!("{:08X}", u32::from_ne_bytes([192, 168, 1, 1]));
        let tun_hex = format!("{:08X}", u32::from_ne_bytes([198, 18, 0, 1]));
        let sample = format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             eth0\t00000000\t{gw_hex}\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             tun0\t00000000\t{tun_hex}\t0003\t0\t0\t50\t00000000\t0\t0\t0\n\
             eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n"
        );
        assert_eq!(
            parse_linux_proc_route_default_gateways(&sample),
            vec![("eth0".to_string(), Ipv4Addr::new(192, 168, 1, 1))]
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_ipv4_if_index_map_populates_positive_indices() {
        let map = windows_ipv4_if_index_map();
        assert!(
            !map.is_empty(),
            "GetIpAddrTable should report at least loopback/active IPv4 interfaces"
        );
        for (&_ip, &idx) in &map {
            assert!(idx > 0);
        }
    }
}

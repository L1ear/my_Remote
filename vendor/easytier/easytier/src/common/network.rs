use std::{
    net::IpAddr,
    ops::Deref,
    sync::{Arc, atomic::Ordering},
};

use atomic_shim::AtomicU64;

#[cfg(target_os = "windows")]
use network_interface::{
    Addr as SystemAddr, NetworkInterface as SystemNetworkInterface, NetworkInterfaceConfig,
};
use pnet::datalink::NetworkInterface;
#[cfg(target_os = "windows")]
use pnet::{ipnetwork::IpNetwork, util::MacAddr};
use tokio::{
    sync::{Mutex, RwLock},
    task::JoinSet,
};

use crate::proto::peer_rpc::GetIpListResponse;

use super::{netns::NetNS, stun::StunInfoCollectorTrait};

pub const CACHED_IP_LIST_TIMEOUT_SEC: u64 = 60;
const IFACE_CHANGE_POLL_INTERVAL_SEC: u64 = 3;

static NETWORK_CHANGE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Monotonic generation counter bumped whenever local physical IPv4 interfaces change
/// (e.g. Wi-Fi <-> Ethernet or SSID switch), so cached STUN/UDP hole-punch sockets
/// and listeners immediately invalidate instead of staying bound to dead IPs.
pub fn network_change_epoch() -> u64 {
    NETWORK_CHANGE_EPOCH.load(Ordering::Acquire)
}

/// Invalidate cached primary physical NIC selection and bump the global network epoch.
pub fn notify_network_changed() -> u64 {
    if let Some(cache) = PRIMARY_PHYS_IFACE_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.0 = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(60))
                .unwrap_or_else(std::time::Instant::now);
            guard.1 = None;
        }
    }
    NETWORK_CHANGE_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
}

fn sorted_ipv4_addrs(addrs: &[crate::proto::common::Ipv4Addr]) -> Vec<u32> {
    let mut v: Vec<u32> = addrs.iter().map(|a| a.addr).collect();
    v.sort_unstable();
    v.dedup();
    v
}

struct InterfaceFilter {
    iface: NetworkInterface,
}

#[cfg(any(
    target_os = "android",
    target_os = "ios",
    all(target_os = "macos", feature = "macos-ne"),
    target_env = "ohos"
))]
impl InterfaceFilter {
    async fn filter_iface(&self) -> bool {
        true
    }
}

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
impl InterfaceFilter {
    async fn is_tun_tap_device(&self) -> bool {
        let path = format!("/sys/class/net/{}/tun_flags", self.iface.name);
        tokio::fs::metadata(&path).await.is_ok()
    }

    async fn has_valid_ip(&self) -> bool {
        self.iface
            .ips
            .iter()
            .map(|ip| ip.ip())
            .any(|ip| match ip {
                IpAddr::V4(v4) => !is_ignored_ipv4(v4),
                IpAddr::V6(v6) => {
                    !v6.is_loopback()
                        && !v6.is_unspecified()
                        && !v6.is_multicast()
                        && !v6.is_unicast_link_local()
                }
            })
    }

    async fn filter_iface(&self) -> bool {
        tracing::trace!(
            "filter linux iface: {:?}, is_point_to_point: {}, is_loopback: {}, is_up: {}, is_lower_up: {}, is_tun: {}, has_valid_ip: {}",
            self.iface,
            self.iface.is_point_to_point(),
            self.iface.is_loopback(),
            self.iface.is_up(),
            self.iface.is_lower_up(),
            self.is_tun_tap_device().await,
            self.has_valid_ip().await
        );

        !self.iface.is_point_to_point()
            && !self.iface.is_loopback()
            && self.iface.is_up()
            && self.iface.is_lower_up()
            && !is_virtual_iface_name(&self.iface.name)
            && !self.is_tun_tap_device().await
            && self.has_valid_ip().await
    }
}

// Cache for networksetup command output
#[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
static NETWORKSETUP_CACHE: std::sync::OnceLock<Mutex<(String, std::time::Instant)>> =
    std::sync::OnceLock::new();

#[cfg(any(
    all(target_os = "macos", not(feature = "macos-ne")),
    target_os = "freebsd"
))]
impl InterfaceFilter {
    #[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
    async fn get_networksetup_output() -> String {
        use anyhow::Context;
        use std::time::{Duration, Instant};
        let cache = NETWORKSETUP_CACHE.get_or_init(|| Mutex::new((String::new(), Instant::now())));
        let mut cache_guard = cache.lock().await;

        // Check if cache is still valid (less than 1 minute old)
        if cache_guard.1.elapsed() < Duration::from_secs(60) && !cache_guard.0.is_empty() {
            return cache_guard.0.clone();
        }

        // Cache is expired or empty, fetch new data
        let stdout = tokio::process::Command::new("networksetup")
            .args(["-listallhardwareports"])
            .output()
            .await
            .with_context(|| "Failed to execute networksetup command")
            .and_then(|output| {
                std::str::from_utf8(&output.stdout)
                    .map(|s| s.to_string())
                    .with_context(|| "Failed to convert networksetup output to string")
            })
            .unwrap_or_else(|e| {
                tracing::error!("Failed to execute networksetup command: {:?}", e);
                String::new()
            });

        // Update cache
        cache_guard.0 = stdout.clone();
        cache_guard.1 = Instant::now();

        stdout
    }

    #[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
    async fn is_interface_physical(&self) -> bool {
        let interface_name = &self.iface.name;
        let stdout = Self::get_networksetup_output().await;

        let lines: Vec<&str> = stdout.lines().collect();

        for i in 0..lines.len() {
            let line = lines[i];

            if line.contains("Device:") && line.contains(interface_name) {
                let next_line = lines[i + 1];
                return !next_line.contains("Virtual Interface");
            }
        }

        false
    }

    #[cfg(target_os = "freebsd")]
    async fn is_interface_physical(&self) -> bool {
        // if mac addr is not zero, then it's physical interface
        self.iface.mac.map(|mac| !mac.is_zero()).unwrap_or(false)
    }

    async fn filter_iface(&self) -> bool {
        let has_valid_ip = self.iface.ips.iter().map(|ip| ip.ip()).any(|ip| match ip {
            IpAddr::V4(v4) => !is_ignored_ipv4(v4),
            IpAddr::V6(v6) => {
                !v6.is_loopback()
                    && !v6.is_unspecified()
                    && !v6.is_multicast()
                    && !v6.is_unicast_link_local()
            }
        });
        !self.iface.is_point_to_point()
            && !self.iface.is_loopback()
            && self.iface.is_up()
            && !is_virtual_iface_name(&self.iface.name)
            && has_valid_ip
            && self.is_interface_physical().await
    }
}

#[cfg(target_os = "windows")]
impl InterfaceFilter {
    async fn filter_iface(&self) -> bool {
        let (_desc, if_type, is_oper_up) = windows_iface_meta(self.iface.index);
        tracing::debug!(
            "iface_name: {:?}, desc: {:?}, if_type: {}, oper_up: {}, p2p: {:?}, is_up: {:?}, iface: {:?}",
            self.iface.name,
            self.iface.description,
            if_type,
            is_oper_up,
            self.iface.is_point_to_point(),
            self.iface.is_up(),
            self.iface
        );
        // 131 = IF_TYPE_TUNNEL, 53 = IF_TYPE_PROP_VIRTUAL, 24 = SOFTWARE_LOOPBACK
        if !is_oper_up || if_type == 131 || if_type == 53 || if_type == 24 {
            return false;
        }
        if is_virtual_iface_name(&self.iface.name) || is_virtual_iface_name(&self.iface.description)
        {
            tracing::debug!(
                "skip virtual/proxy interface: {} ({})",
                self.iface.name,
                self.iface.description
            );
            return false;
        }
        !self.iface.is_point_to_point()
            && !self.iface.is_loopback()
            && self
                .iface
                .ips
                .iter()
                .map(|ip| ip.ip())
                .any(|ip| match ip {
                    IpAddr::V4(v4) => !is_ignored_ipv4(v4),
                    IpAddr::V6(v6) => {
                        !v6.is_loopback()
                            && !v6.is_unspecified()
                            && !v6.is_multicast()
                            && !v6.is_unicast_link_local()
                    }
                })
            && self.iface.mac.map(|mac| !mac.is_zero()).unwrap_or(false)
    }
}

/// my_Remote patch: filter out APIPA (169.254/16), Clash Fake-IP (198.18/15), and CGNAT overlay (100.64/10)
fn is_ignored_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_fake_ip = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    let is_cgnat_overlay = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
    v4.is_loopback()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_link_local()
        || is_fake_ip
        || is_cgnat_overlay
}

#[allow(dead_code)]
fn is_virtual_iface_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    const SUBSTR_BLOCKLIST: &[&str] = &[
        "meta",
        "clash",
        "mihomo",
        "sing-box",
        "tailscale",
        "zerotier",
        "easytier",
        "et_",
        "vethernet",
        "hyper-v",
        "vmware",
        "vmnet",
        "virtualbox",
        "vbox",
        "docker",
        "wsl",
        "sangfor",
        "vnic",
        "wintun",
        "openvpn",
        "wireguard",
        "tunnel",
        "vpn",
        "utun",
    ];
    if SUBSTR_BLOCKLIST.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    const PREFIX_BLOCKLIST: &[&str] = &[
        "lo", "tun", "tap", "awdl", "llw", "bridge", "br-", "virbr", "veth", "gif", "stf",
        "anpi", "nan", "wg",
    ];
    PREFIX_BLOCKLIST.iter().any(|pfx| lower.starts_with(pfx))
}

#[cfg(target_os = "windows")]
fn windows_iface_meta(if_index: u32) -> (String, u32, bool) {
    use windows::Win32::Foundation::NO_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::{GetIfEntry, MIB_IFROW};

    let mut row = MIB_IFROW {
        dwIndex: if_index,
        ..Default::default()
    };
    let ret = unsafe { GetIfEntry(&mut row) };
    if ret != NO_ERROR.0 {
        return (String::new(), 0, false);
    }
    let len = (row.dwDescrLen as usize).min(row.bDescr.len());
    let raw = &row.bDescr[..len];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(len);
    let desc = String::from_utf8_lossy(&raw[..end]).trim().to_string();
    // IF_OPER_STATUS_CONNECTED = 4, IF_OPER_STATUS_OPERATIONAL = 5
    let is_oper_up = row.dwOperStatus.0 == 4 || row.dwOperStatus.0 == 5;
    (desc, row.dwType, is_oper_up)
}

#[cfg(target_os = "windows")]
fn windows_default_gateway_if_indices() -> std::collections::HashSet<u32> {
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetIpForwardTable, MIB_IPFORWARDROW, MIB_IPFORWARDTABLE,
    };

    let mut indices = std::collections::HashSet::new();
    let mut size: u32 = 0;
    let first = unsafe { GetIpForwardTable(None, &mut size, false) };
    if first != ERROR_INSUFFICIENT_BUFFER.0 && first != NO_ERROR.0 {
        return indices;
    }
    if (size as usize) < std::mem::size_of::<MIB_IPFORWARDTABLE>() {
        return indices;
    }

    let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
    let mut buf = vec![0u32; words];
    let ret = unsafe {
        GetIpForwardTable(
            Some(buf.as_mut_ptr().cast::<MIB_IPFORWARDTABLE>()),
            &mut size,
            false,
        )
    };
    if ret != NO_ERROR.0 {
        return indices;
    }

    let table_ptr = buf.as_ptr().cast::<MIB_IPFORWARDTABLE>();
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    let header_bytes = std::mem::offset_of!(MIB_IPFORWARDTABLE, table);
    let max_entries =
        (size as usize).saturating_sub(header_bytes) / std::mem::size_of::<MIB_IPFORWARDROW>();
    let safe_count = count.min(max_entries);
    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_IPFORWARDROW>() };
    for i in 0..safe_count {
        let row = unsafe { &*rows_ptr.add(i) };
        if row.dwForwardDest == 0 && row.dwForwardMask == 0 && row.dwForwardIfIndex > 0 {
            indices.insert(row.dwForwardIfIndex);
        }
    }
    indices
}

#[allow(dead_code)]
static PRIMARY_PHYS_IFACE_CACHE: std::sync::OnceLock<
    std::sync::Mutex<(
        std::time::Instant,
        Option<(String, u32, std::net::Ipv4Addr)>,
    )>,
> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
fn macos_iface_has_scoped_ipv4_gateway(if_index: u32, local_ip: std::net::Ipv4Addr) -> bool {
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
    // 纯内核 XNU rtalloc_scoped_ign 路由表查找（UDP connect 零发包），不受 Clash utun 全局默认路由劫持影响
    let probe_dst = std::net::SocketAddrV4::new(std::net::Ipv4Addr::new(223, 5, 5, 5), 80);
    sock.connect(&probe_dst.into()).is_ok()
}

#[cfg(target_os = "macos")]
fn detect_physical_iface_order_unix() -> Vec<String> {
    let mut ordered = Vec::new();
    // 优先读取 macOS configd 维护的权威物理网络服务优先级（Network interfaces: en5 en0 ...），不受 utun 默认路由覆盖干扰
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
                            && !is_virtual_iface_name(clean)
                            && !ordered.iter().any(|x| x == clean)
                        {
                            ordered.push(clean.to_string());
                        }
                    }
                }
            }
        }
    }
    if ordered.is_empty() {
        if let Ok(out) = std::process::Command::new("/sbin/route")
            .args(["-n", "get", "default"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    if let Some(rest) = line.trim().strip_prefix("interface:") {
                        let dev = rest.trim();
                        if !dev.is_empty() && !is_virtual_iface_name(dev) {
                            ordered.push(dev.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }
    ordered
}

#[cfg(target_os = "linux")]
fn detect_physical_iface_order_unix() -> Vec<String> {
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
        // RTF_UP (0x1) | RTF_GATEWAY (0x2) = 0x3
        if dest == "00000000" && (flags & 0x3) == 0x3 && !is_virtual_iface_name(iface) {
            candidates.push((metric, iface.to_string()));
        }
    }
    candidates.sort_by_key(|(metric, _)| *metric);
    let mut ordered = Vec::new();
    for (_, iface) in candidates {
        if !ordered.iter().any(|x| x == &iface) {
            ordered.push(iface);
        }
    }
    ordered
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn detect_physical_iface_order_unix() -> Vec<String> {
    Vec::new()
}

/// my_Remote patch: cached primary physical IPv4 interface `(name, if_index, ipv4)` across Windows, macOS, and Linux,
/// skipping proxy/VPN virtual NICs (e.g. Clash TUN `utun*` / `Meta` `198.18.0.1`, Tailscale, Sangfor, Wintun).
#[allow(dead_code)]
pub fn primary_physical_ipv4_iface_with_index() -> Option<(String, u32, std::net::Ipv4Addr)> {
    let cache = PRIMARY_PHYS_IFACE_CACHE.get_or_init(|| {
        std::sync::Mutex::new((
            std::time::Instant::now() - std::time::Duration::from_secs(60),
            None,
        ))
    });
    let mut guard = cache.lock().unwrap();
    if guard.0.elapsed() < std::time::Duration::from_secs(3) && guard.1.is_some() {
        return guard.1.clone();
    }

    #[cfg(target_os = "windows")]
    let chosen = {
        let default_gw_indices = windows_default_gateway_if_indices();
        let mut best: Option<(i32, String, u32, std::net::Ipv4Addr)> = None;
        if let Ok(ifaces) = SystemNetworkInterface::show() {
            for iface in ifaces {
                let (desc, if_type, is_oper_up) = windows_iface_meta(iface.index);
                // 131 = IF_TYPE_TUNNEL, 53 = IF_TYPE_PROP_VIRTUAL, 24 = SOFTWARE_LOOPBACK
                if !is_oper_up || if_type == 131 || if_type == 53 || if_type == 24 {
                    continue;
                }
                if is_virtual_iface_name(&iface.name) || is_virtual_iface_name(&desc) {
                    continue;
                }
                let has_nonzero_mac = iface
                    .mac_addr
                    .as_deref()
                    .and_then(|m| m.parse::<MacAddr>().ok())
                    .map(|m| !m.is_zero())
                    .unwrap_or(false);
                if !has_nonzero_mac {
                    continue;
                }
                let has_default_gw = default_gw_indices.contains(&iface.index);
                for addr in iface.addr {
                    let SystemAddr::V4(v4) = addr else { continue };
                    if is_ignored_ipv4(v4.ip) {
                        continue;
                    }
                    // Prefer physical adapters with a default IPv4 gateway (+50),
                    // then wired Ethernet (6) over Wi-Fi (71) over others.
                    let mut score = match if_type {
                        6 => 100,
                        71 => 80,
                        _ => 50,
                    };
                    if has_default_gw {
                        score += 50;
                    }
                    if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                        best = Some((score, iface.name.clone(), iface.index, v4.ip));
                    }
                }
            }
        }
        best.map(|(_, name, idx, ip)| (name, idx, ip))
    };

    #[cfg(unix)]
    let chosen = {
        let gw_order = detect_physical_iface_order_unix();
        let mut best: Option<(i32, String, u32, std::net::Ipv4Addr)> = None;
        for iface in pnet::datalink::interfaces() {
            if !iface.is_up()
                || iface.is_loopback()
                || iface.is_point_to_point()
                || iface.index == 0
                || is_virtual_iface_name(&iface.name)
            {
                continue;
            }
            #[cfg(target_os = "linux")]
            {
                if !iface.is_lower_up()
                    || std::path::Path::new(&format!("/sys/class/net/{}/tun_flags", iface.name))
                        .exists()
                {
                    continue;
                }
            }
            let has_nonzero_mac = iface.mac.map(|m| !m.is_zero()).unwrap_or(false);
            if !has_nonzero_mac {
                continue;
            }
            for net in &iface.ips {
                let IpAddr::V4(v4) = net.ip() else { continue };
                if is_ignored_ipv4(v4) {
                    continue;
                }
                let mut score = 50;
                #[cfg(target_os = "macos")]
                if macos_iface_has_scoped_ipv4_gateway(iface.index, v4) {
                    score += 80;
                }
                if let Some(rank) = gw_order.iter().position(|d| d == &iface.name) {
                    score += (120i32 - (rank as i32) * 15).max(30);
                }
                if iface.name.starts_with("eth")
                    || iface.name.starts_with("enp")
                    || iface.name.starts_with("eno")
                    || iface.name.starts_with("ens")
                {
                    score += 25;
                } else if iface.name.starts_with("en") {
                    score += 20;
                } else if iface.name.starts_with("wl") {
                    score += 10;
                }
                if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                    best = Some((score, iface.name.clone(), iface.index, v4));
                }
            }
        }
        best.map(|(_, name, idx, ip)| (name, idx, ip))
    };

    #[cfg(not(any(target_os = "windows", unix)))]
    let chosen: Option<(String, u32, std::net::Ipv4Addr)> = None;

    guard.0 = std::time::Instant::now();
    guard.1 = chosen.clone();
    chosen
}

#[allow(dead_code)]
pub fn primary_physical_ipv4_iface() -> Option<(String, std::net::Ipv4Addr)> {
    primary_physical_ipv4_iface_with_index().map(|(name, _, ip)| (name, ip))
}

/// my_Remote patch: bind IPv4 UDP socket directly onto the primary physical NIC
/// (via `IP_UNICAST_IF` on Windows, `IP_BOUND_IF` on macOS, `SO_BINDTODEVICE` on Linux)
/// so STUN probes and UDP hole-punching packets completely bypass proxy TUNs (e.g. Clash TUN `198.18.0.1`).
pub async fn bind_udp_v4_physical(port: u16) -> std::io::Result<tokio::net::UdpSocket> {
    #[cfg(all(target_os = "windows", not(test)))]
    {
        if let Some((iface_name, local_ip)) = primary_physical_ipv4_iface() {
            let bind_addr = std::net::SocketAddr::V4(std::net::SocketAddrV4::new(local_ip, port));
            let res: std::io::Result<tokio::net::UdpSocket> = (|| {
                let sock = socket2::Socket::new(
                    socket2::Domain::IPV4,
                    socket2::Type::DGRAM,
                    Some(socket2::Protocol::UDP),
                )?;
                crate::arch::windows::setup_socket_for_win(&sock, &bind_addr, Some(iface_name), true)?;
                sock.set_nonblocking(true)?;
                sock.bind(&bind_addr.into())?;
                let std_sock: std::net::UdpSocket = sock.into();
                tokio::net::UdpSocket::from_std(std_sock)
            })();
            if let Ok(udp) = res {
                return Ok(udp);
            }
        }
    }

    #[cfg(all(target_os = "macos", not(test)))]
    {
        if let Some((_iface_name, if_index, local_ip)) = primary_physical_ipv4_iface_with_index() {
            let bind_addr = std::net::SocketAddr::V4(std::net::SocketAddrV4::new(local_ip, port));
            let res: std::io::Result<tokio::net::UdpSocket> = (|| {
                let sock = socket2::Socket::new(
                    socket2::Domain::IPV4,
                    socket2::Type::DGRAM,
                    Some(socket2::Protocol::UDP),
                )?;
                if let Some(nz) = std::num::NonZeroU32::new(if_index) {
                    sock.bind_device_by_index_v4(Some(nz))?;
                }
                sock.set_reuse_address(true)?;
                sock.set_nonblocking(true)?;
                sock.bind(&bind_addr.into())?;
                let std_sock: std::net::UdpSocket = sock.into();
                tokio::net::UdpSocket::from_std(std_sock)
            })();
            if let Ok(udp) = res {
                return Ok(udp);
            }
        }
    }

    #[cfg(all(target_os = "linux", not(test)))]
    {
        if let Some((iface_name, _if_index, local_ip)) = primary_physical_ipv4_iface_with_index() {
            let bind_addr = std::net::SocketAddr::V4(std::net::SocketAddrV4::new(local_ip, port));
            let res: std::io::Result<tokio::net::UdpSocket> = (|| {
                let sock = socket2::Socket::new(
                    socket2::Domain::IPV4,
                    socket2::Type::DGRAM,
                    Some(socket2::Protocol::UDP),
                )?;
                let _ = sock.bind_device(Some(iface_name.as_bytes()));
                sock.set_reuse_address(true)?;
                sock.set_nonblocking(true)?;
                sock.bind(&bind_addr.into())?;
                let std_sock: std::net::UdpSocket = sock.into();
                tokio::net::UdpSocket::from_std(std_sock)
            })();
            if let Ok(udp) = res {
                return Ok(udp);
            }
        }
    }

    let udp = tokio::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
    #[cfg(target_os = "windows")]
    {
        let _ = crate::arch::windows::disable_connection_reset(&udp);
    }
    Ok(udp)
}

pub async fn local_ipv4() -> std::io::Result<std::net::Ipv4Addr> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    socket.connect("8.8.8.8:80").await?;
    let addr = socket.local_addr()?;
    match addr.ip() {
        std::net::IpAddr::V4(ip) => Ok(ip),
        std::net::IpAddr::V6(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no ipv4 address",
        )),
    }
}

pub async fn local_ipv6() -> std::io::Result<std::net::Ipv6Addr> {
    let socket = tokio::net::UdpSocket::bind("[::]:0").await?;
    socket
        .connect("[2001:4860:4860:0000:0000:0000:0000:8888]:80")
        .await?;
    let addr = socket.local_addr()?;
    match addr.ip() {
        std::net::IpAddr::V6(ip) => Ok(ip),
        std::net::IpAddr::V4(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no ipv4 address",
        )),
    }
}

pub struct IPCollector {
    cached_ip_list: Arc<RwLock<GetIpListResponse>>,
    collect_ip_task: Mutex<JoinSet<()>>,
    net_ns: NetNS,
    stun_info_collector: Arc<Box<dyn StunInfoCollectorTrait>>,
}

impl IPCollector {
    pub fn new<T: StunInfoCollectorTrait + 'static>(net_ns: NetNS, stun_info_collector: T) -> Self {
        Self {
            cached_ip_list: Arc::new(RwLock::new(GetIpListResponse::default())),
            collect_ip_task: Mutex::new(JoinSet::new()),
            net_ns,
            stun_info_collector: Arc::new(Box::new(stun_info_collector)),
        }
    }

    pub async fn collect_ip_addrs(&self) -> GetIpListResponse {
        let mut task = self.collect_ip_task.lock().await;
        if task.is_empty() {
            let cached_ip_list = self.cached_ip_list.clone();
            let initial = Self::do_collect_local_ip_addrs(self.net_ns.clone()).await;
            let mut last_iface_v4s = sorted_ipv4_addrs(&initial.interface_ipv4s);
            let mut last_net_epoch = network_change_epoch();
            *cached_ip_list.write().await = initial;
            let net_ns = self.net_ns.clone();
            let stun_info_collector = self.stun_info_collector.clone();
            let cached_ip_list = self.cached_ip_list.clone();
            task.spawn(async move {
                loop {
                    let latest_local = Self::do_collect_local_ip_addrs(net_ns.clone()).await;
                    let cur_iface_v4s = sorted_ipv4_addrs(&latest_local.interface_ipv4s);
                    let cur_net_epoch = network_change_epoch();
                    let iface_list_changed = cur_iface_v4s != last_iface_v4s;
                    let external_epoch_changed = cur_net_epoch != last_net_epoch;
                    let network_changed = iface_list_changed || external_epoch_changed;

                    if network_changed {
                        let old_ips: Vec<std::net::Ipv4Addr> = last_iface_v4s
                            .iter()
                            .copied()
                            .map(std::net::Ipv4Addr::from)
                            .collect();
                        let new_ips: Vec<std::net::Ipv4Addr> = cur_iface_v4s
                            .iter()
                            .copied()
                            .map(std::net::Ipv4Addr::from)
                            .collect();
                        tracing::warn!(
                            ?old_ips,
                            ?new_ips,
                            external_epoch_changed,
                            "my_Remote Patch 12a/13: physical network changed, invalidating NIC/STUN caches"
                        );
                        last_iface_v4s = cur_iface_v4s;
                        // Avoid double-bumping epoch if an external OS watcher already bumped it.
                        last_net_epoch = if external_epoch_changed {
                            cur_net_epoch
                        } else {
                            notify_network_changed()
                        };
                        stun_info_collector.on_network_changed();
                        // Overwrite cached_ip_list immediately with fresh local NICs and cleared public IPs
                        *cached_ip_list.write().await = latest_local;
                    } else {
                        let stun_info = stun_info_collector.get_stun_info();
                        let mut updated = latest_local;
                        for ip in stun_info.public_ip.iter() {
                            let Ok(ip_addr) = ip.parse::<IpAddr>() else {
                                continue;
                            };

                            match ip_addr {
                                IpAddr::V4(v) => {
                                    updated.public_ipv4.replace(v.into());
                                }
                                IpAddr::V6(v) => {
                                    updated.public_ipv6.replace(v.into());
                                }
                            }
                        }
                        *cached_ip_list.write().await = updated;
                    }

                    let (has_local_v4, has_public_v4) = {
                        let guard = cached_ip_list.read().await;
                        tracing::debug!(
                            "got public ip: {:?}, {:?}",
                            guard.public_ipv4,
                            guard.public_ipv6
                        );
                        (!guard.interface_ipv4s.is_empty(), guard.public_ipv4.is_some())
                    };

                    // Poll fast (1s) right after network transition or while waiting for local/STUN IP,
                    // otherwise check local interfaces every 3s so Wi-Fi/NIC switches recover within seconds.
                    let sleep_sec = if network_changed || !has_local_v4 || !has_public_v4 {
                        1
                    } else {
                        IFACE_CHANGE_POLL_INTERVAL_SEC
                    };
                    tokio::time::sleep(std::time::Duration::from_secs(sleep_sec)).await;
                }
            });
        }

        self.cached_ip_list.read().await.deref().clone()
    }

    pub async fn collect_interfaces(net_ns: NetNS, filter: bool) -> Vec<NetworkInterface> {
        let _g = net_ns.guard();
        #[cfg(target_os = "windows")]
        let ifaces = Self::collect_interfaces_windows();
        #[cfg(not(target_os = "windows"))]
        let ifaces = pnet::datalink::interfaces();
        let mut ret = vec![];
        for iface in ifaces {
            let f = InterfaceFilter {
                iface: iface.clone(),
            };

            if filter && !f.filter_iface().await {
                continue;
            }

            ret.push(iface);
        }

        ret
    }

    #[cfg(target_os = "windows")]
    fn collect_interfaces_windows() -> Vec<NetworkInterface> {
        match SystemNetworkInterface::show() {
            Ok(ifaces) => ifaces
                .into_iter()
                .map(Self::convert_windows_interface)
                .collect(),
            Err(e) => {
                tracing::warn!(
                    ?e,
                    "failed to enumerate interfaces via network-interface, falling back to pnet"
                );
                match std::panic::catch_unwind(pnet::datalink::interfaces) {
                    Ok(ifaces) => ifaces,
                    Err(_) => {
                        tracing::error!(
                            "failed to enumerate interfaces via both network-interface and pnet"
                        );
                        Vec::new()
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn convert_windows_interface(iface: SystemNetworkInterface) -> NetworkInterface {
        let mac = iface.mac_addr.as_deref().and_then(|mac| {
            mac.parse::<MacAddr>()
                .map_err(|e| {
                    tracing::debug!(iface = %iface.name, mac, ?e, "failed to parse interface mac")
                })
                .ok()
        });

        let ips = iface
            .addr
            .into_iter()
            .filter_map(Self::convert_windows_interface_addr)
            .collect();

        let (description, _if_type, _is_oper_up) = windows_iface_meta(iface.index);

        NetworkInterface {
            name: iface.name,
            description,
            index: iface.index,
            mac,
            ips,
            // pnet does not populate Windows flags either, so keep the existing semantics.
            flags: 0,
        }
    }

    #[cfg(target_os = "windows")]
    fn convert_windows_interface_addr(addr: SystemAddr) -> Option<IpNetwork> {
        match addr {
            SystemAddr::V4(addr) => {
                let netmask = addr
                    .netmask
                    .map(IpAddr::V4)
                    .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::new(255, 255, 255, 255)));
                IpNetwork::with_netmask(IpAddr::V4(addr.ip), netmask)
                    .map_err(|e| {
                        tracing::debug!(ip = %addr.ip, ?addr.netmask, ?e, "failed to convert ipv4")
                    })
                    .ok()
            }
            SystemAddr::V6(addr) => {
                let netmask = addr
                    .netmask
                    .map(IpAddr::V6)
                    .unwrap_or(IpAddr::V6(std::net::Ipv6Addr::from(u128::MAX)));
                IpNetwork::with_netmask(IpAddr::V6(addr.ip), netmask)
                    .map_err(|e| {
                        tracing::debug!(ip = %addr.ip, ?addr.netmask, ?e, "failed to convert ipv6")
                    })
                    .ok()
            }
        }
    }

    #[tracing::instrument(skip(net_ns))]
    async fn do_collect_local_ip_addrs(net_ns: NetNS) -> GetIpListResponse {
        let mut ret = GetIpListResponse::default();

        let ifaces = Self::collect_interfaces(net_ns.clone(), true).await;
        let _g = net_ns.guard();
        for iface in ifaces {
            for ip in iface.ips {
                let ip: std::net::IpAddr = ip.ip();
                if let std::net::IpAddr::V4(v4) = ip {
                    if is_ignored_ipv4(v4) {
                        continue;
                    }
                    ret.interface_ipv4s.push(v4.into());
                }
            }
        }

        let ifaces = Self::collect_interfaces(net_ns.clone(), false).await;
        let _g = net_ns.guard();
        for iface in ifaces {
            for ip in iface.ips {
                let ip: std::net::IpAddr = ip.ip();
                if let std::net::IpAddr::V6(v6) = ip {
                    if v6.is_multicast() || v6.is_loopback() || v6.is_unicast_link_local() {
                        continue;
                    }
                    ret.interface_ipv6s.push(v6.into());
                }
            }
        }

        if let Ok(v4_addr) = local_ipv4().await {
            tracing::trace!("got local ipv4: {}", v4_addr);
            if !is_ignored_ipv4(v4_addr) && !ret.interface_ipv4s.contains(&v4_addr.into()) {
                ret.interface_ipv4s.push(v4_addr.into());
            }
        }

        if let Ok(v6_addr) = local_ipv6().await {
            tracing::trace!("got local ipv6: {}", v6_addr);
            if !ret.interface_ipv6s.contains(&v6_addr.into()) {
                ret.interface_ipv6s.push(v6_addr.into());
            }
        }

        ret
    }
}

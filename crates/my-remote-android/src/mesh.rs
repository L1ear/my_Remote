//! Embedded EasyTier `no_tun` private P2P mesh controller for Android.
//!
//! Runs EasyTier purely in user space (`no_tun = true`) so it never requires Android's
//! `VpnService` permission or hijacks an existing VPN/proxy app. Discovers all PCs in the
//! same private network and opens dynamic loopback UDP port forwards (`127.0.0.1:<port> -> <peer_ip>:<port>`)
//! on demand for QUIC remote desktop & file transfer sessions.

use anyhow::{anyhow, Result};
use my_remote_net::doh::resolve_ipv4_doh;
use my_remote_net::mesh::{
    render_easytier_toml_for_uris, MeshLaunchOptions, MeshPeerSnapshot, MeshRuntimeSnapshot,
};
use my_remote_proto::LinkMode;
use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddr};
#[cfg(feature = "embedded-easytier")]
use std::sync::Arc;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::time::timeout;
use url::Url;

#[cfg(feature = "embedded-easytier")]
use my_remote_net::mesh::embedded::EmbeddedEasyTierMesh;

pub(crate) const DEFAULT_BOOTSTRAP_PEERS: &[&str] = &["tcp://dreamlife.indevs.in:11010"];

#[derive(Debug, Clone)]
pub(crate) struct MeshConfig {
    pub network_name: String,
    pub network_secret: String,
    pub hostname: String,
    pub bootstrap_peers: Vec<String>,
    pub virtual_ipv4: Option<String>,
    pub lazy_p2p: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AndroidPeerDto {
    pub peer_id: u32,
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_hint: String,
    pub link_kind: &'static str,
    pub link_label: String,
    pub rtt_ms: Option<f64>,
    pub loss_rate: Option<f64>,
    pub nat_type: String,
    pub protos: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AndroidMeshStatusDto {
    pub has_embedded_easytier: bool,
    pub running: bool,
    pub network_name: String,
    pub my_hostname: String,
    pub my_virtual_ipv4: Option<String>,
    pub my_nat_type: String,
    pub nat_label: String,
    pub bootstrap_total: usize,
    pub bootstrap_reachable: usize,
    pub error_msg: Option<String>,
    pub peers: Vec<AndroidPeerDto>,
}

struct RunningMesh {
    config: MeshConfig,
    bootstrap_total: usize,
    bootstrap_reachable: usize,
    #[cfg(feature = "embedded-easytier")]
    mesh: Arc<EmbeddedEasyTierMesh>,
    last_error: Option<String>,
    last_snapshot: Option<MeshRuntimeSnapshot>,
}

static MESH_RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("lucidesk-mesh")
        .build()
        .expect("create Android mesh Tokio runtime")
});

static ACTIVE_MESH: LazyLock<Mutex<Option<RunningMesh>>> = LazyLock::new(|| Mutex::new(None));

pub(crate) struct MeshForwardGuard {
    pub local_addr: SocketAddr,
    dst_addr: SocketAddr,
    #[cfg(feature = "embedded-easytier")]
    mesh: Arc<EmbeddedEasyTierMesh>,
}

impl Drop for MeshForwardGuard {
    fn drop(&mut self) {
        #[cfg(feature = "embedded-easytier")]
        {
            let mesh = self.mesh.clone();
            let bind_addr = self.local_addr;
            let dst_addr = self.dst_addr;
            MESH_RUNTIME.spawn(async move {
                let _ = mesh.remove_udp_port_forward(bind_addr, dst_addr).await;
            });
        }
        #[cfg(not(feature = "embedded-easytier"))]
        {
            let _ = (self.local_addr, self.dst_addr);
        }
    }
}

pub(crate) fn start_mesh(cfg: MeshConfig) -> Result<()> {
    let network_name = cfg.network_name.trim().to_string();
    let network_secret = cfg.network_secret.trim().to_string();
    if network_name.is_empty() || network_secret.is_empty() {
        stop_mesh();
        return Ok(());
    }

    let raw_peers: Vec<String> = if cfg.bootstrap_peers.is_empty() {
        DEFAULT_BOOTSTRAP_PEERS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        cfg.bootstrap_peers
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let (resolved_peers, reachable_count) = MESH_RUNTIME.block_on(resolve_peer_uris(&raw_peers));

    let opts = MeshLaunchOptions {
        instance_name: "lucidesk_android".to_string(),
        hostname: Some(if cfg.hostname.trim().is_empty() {
            "Lucidesk-Android".to_string()
        } else {
            cfg.hostname.trim().to_string()
        }),
        network_name: network_name.clone(),
        network_secret: network_secret.clone(),
        ipv4_opt: cfg
            .virtual_ipv4
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        p2p_only: false,
        lazy_p2p: cfg.lazy_p2p,
        private_mode: true,
        // Android apps cannot use SO_BINDTODEVICE without root; let OS routing handle Wi-Fi/5G cleanly.
        bind_physical_device: false,
        no_tun: true,
    };
    let toml = render_easytier_toml_for_uris(&opts, &resolved_peers);

    #[cfg(feature = "embedded-easytier")]
    {
        let mesh = EmbeddedEasyTierMesh::start_from_toml(&toml)?;
        let mut guard = ACTIVE_MESH.lock().unwrap();
        *guard = Some(RunningMesh {
            config: cfg,
            bootstrap_total: raw_peers.len(),
            bootstrap_reachable: reachable_count,
            mesh: Arc::new(mesh),
            last_error: None,
            last_snapshot: None,
        });
        Ok(())
    }

    #[cfg(not(feature = "embedded-easytier"))]
    {
        let _ = (toml, reachable_count);
        let mut guard = ACTIVE_MESH.lock().unwrap();
        *guard = Some(RunningMesh {
            config: cfg,
            bootstrap_total: raw_peers.len(),
            bootstrap_reachable: 0,
            last_error: Some("当前构建未启用内嵌 EasyTier（需要 embedded-easytier 特性）".into()),
            last_snapshot: None,
        });
        Ok(())
    }
}

pub(crate) fn stop_mesh() {
    let old = ACTIVE_MESH.lock().unwrap().take();
    drop(old);
}

pub(crate) fn snapshot_status() -> AndroidMeshStatusDto {
    #[cfg(feature = "embedded-easytier")]
    let mesh_handle = {
        let guard = ACTIVE_MESH.lock().unwrap();
        guard.as_ref().map(|r| {
            (
                r.mesh.clone(),
                r.config.network_name.clone(),
                r.config.hostname.clone(),
                r.bootstrap_total,
                r.bootstrap_reachable,
            )
        })
    };

    #[cfg(feature = "embedded-easytier")]
    if let Some((mesh, net_name, fallback_host, bs_total, bs_reach)) = mesh_handle {
        let snap_res = MESH_RUNTIME.block_on(timeout(Duration::from_secs(2), mesh.snapshot()));
        match snap_res {
            Ok(Ok(snap)) => {
                if let Ok(mut guard) = ACTIVE_MESH.lock() {
                    if let Some(running) = guard.as_mut() {
                        running.last_snapshot = Some(snap.clone());
                        running.last_error = snap.error_msg.clone();
                    }
                }
                return format_snapshot(net_name, fallback_host, bs_total, bs_reach, snap);
            }
            Ok(Err(err)) => {
                return AndroidMeshStatusDto {
                    has_embedded_easytier: true,
                    running: mesh.is_running(),
                    network_name: net_name,
                    my_hostname: fallback_host,
                    my_virtual_ipv4: None,
                    my_nat_type: "Unknown".into(),
                    nat_label: "探测中".into(),
                    bootstrap_total: bs_total,
                    bootstrap_reachable: bs_reach,
                    error_msg: Some(format!("{err:#}")),
                    peers: Vec::new(),
                };
            }
            Err(_) => {
                return AndroidMeshStatusDto {
                    has_embedded_easytier: true,
                    running: mesh.is_running(),
                    network_name: net_name,
                    my_hostname: fallback_host,
                    my_virtual_ipv4: None,
                    my_nat_type: "Unknown".into(),
                    nat_label: "探测中".into(),
                    bootstrap_total: bs_total,
                    bootstrap_reachable: bs_reach,
                    error_msg: Some("获取私人网络状态超时".into()),
                    peers: Vec::new(),
                };
            }
        }
    }

    let guard = ACTIVE_MESH.lock().unwrap();
    if let Some(running) = guard.as_ref() {
        return AndroidMeshStatusDto {
            has_embedded_easytier: cfg!(feature = "embedded-easytier"),
            running: false,
            network_name: running.config.network_name.clone(),
            my_hostname: running.config.hostname.clone(),
            my_virtual_ipv4: None,
            my_nat_type: "Unknown".into(),
            nat_label: "未组网".into(),
            bootstrap_total: running.bootstrap_total,
            bootstrap_reachable: running.bootstrap_reachable,
            error_msg: running.last_error.clone(),
            peers: Vec::new(),
        };
    }

    AndroidMeshStatusDto {
        has_embedded_easytier: cfg!(feature = "embedded-easytier"),
        running: false,
        network_name: String::new(),
        my_hostname: "Lucidesk-Android".into(),
        my_virtual_ipv4: None,
        my_nat_type: "Unknown".into(),
        nat_label: "未加入网络".into(),
        bootstrap_total: 0,
        bootstrap_reachable: 0,
        error_msg: None,
        peers: Vec::new(),
    }
}

pub(crate) fn snapshot_json() -> String {
    serde_json::to_string(&snapshot_status()).unwrap_or_else(|_| "{}".to_string())
}

pub(crate) fn lookup_peer_link_mode(ip: Ipv4Addr) -> Option<LinkMode> {
    let target = ip.to_string();
    let guard = ACTIVE_MESH.lock().unwrap();
    let snap = guard.as_ref()?.last_snapshot.as_ref()?;
    snap.peers
        .iter()
        .find(|p| p.virtual_ipv4.as_deref() == Some(target.as_str()))
        .map(|p| p.link_mode.clone())
}

/// Open a dynamic EasyTier `no_tun` loopback UDP forward to reach `dst_addr` (e.g. `10.126.126.2:21180`).
pub(crate) async fn open_udp_forward(dst_addr: SocketAddr) -> Result<MeshForwardGuard> {
    #[cfg(feature = "embedded-easytier")]
    {
        let mesh = {
            let guard = ACTIVE_MESH.lock().unwrap();
            guard
                .as_ref()
                .map(|r| r.mesh.clone())
                .ok_or_else(|| anyhow!("请先在「设置 → 私人 P2P 网络」加入与电脑相同的网络"))?
        };
        // Wait briefly for EasyTier DHCP virtual IPv4 assignment if the mesh just started.
        let mut has_ip = false;
        for _ in 0..25 {
            if let Ok(snap) = mesh.snapshot().await {
                if snap.my_virtual_ipv4.is_some() {
                    has_ip = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        if !has_ip {
            return Err(anyhow!(
                "私人 P2P 网络尚未分配虚拟 IP，请检查引导节点可达性后重试"
            ));
        }
        let local_addr = mesh.add_udp_port_forward(dst_addr).await?;
        Ok(MeshForwardGuard {
            local_addr,
            dst_addr,
            mesh,
        })
    }

    #[cfg(not(feature = "embedded-easytier"))]
    {
        let _ = dst_addr;
        Err(anyhow!("当前构建未启用内嵌 EasyTier"))
    }
}

async fn resolve_peer_uris(uris: &[String]) -> (Vec<String>, usize) {
    let mut out = Vec::with_capacity(uris.len());
    let mut reachable = 0usize;
    for raw in uris {
        let Ok(url) = Url::parse(raw) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        let port = url.port().unwrap_or(11010);
        let scheme = url.scheme();
        if host.parse::<Ipv4Addr>().is_ok() {
            out.push(raw.clone());
            reachable += 1;
            continue;
        }
        match timeout(Duration::from_millis(1500), resolve_ipv4_doh(host)).await {
            Ok(Ok(ips)) if !ips.is_empty() => {
                out.push(format!("{scheme}://{}:{port}", ips[0]));
                reachable += 1;
            }
            _ => {
                out.push(raw.clone());
            }
        }
    }
    if out.is_empty() {
        out.extend(uris.iter().cloned());
    }
    (out, reachable)
}

#[allow(dead_code)]
fn format_snapshot(
    net_name: String,
    fallback_host: String,
    bs_total: usize,
    bs_reach: usize,
    snap: MeshRuntimeSnapshot,
) -> AndroidMeshStatusDto {
    let my_ip = snap.my_virtual_ipv4.clone();
    let mut peers = Vec::new();
    let mut connected_public = 0usize;
    for peer in snap.peers {
        if peer.is_public_server {
            connected_public += 1;
            continue;
        }
        let Some(ip) = peer.virtual_ipv4.clone() else {
            continue;
        };
        if my_ip.as_deref() == Some(ip.as_str()) {
            continue;
        }
        peers.push(peer_to_dto(peer, ip));
    }
    peers.sort_by(|a, b| a.hostname.to_lowercase().cmp(&b.hostname.to_lowercase()));
    let nat_label = compact_nat_label(&snap.my_nat_type);
    AndroidMeshStatusDto {
        has_embedded_easytier: true,
        running: snap.running,
        network_name: net_name,
        my_hostname: if snap.my_hostname.is_empty() {
            fallback_host
        } else {
            snap.my_hostname
        },
        my_virtual_ipv4: my_ip,
        my_nat_type: snap.my_nat_type,
        nat_label,
        bootstrap_total: bs_total,
        bootstrap_reachable: bs_reach.max(connected_public),
        error_msg: snap.error_msg,
        peers,
    }
}

#[allow(dead_code)]
fn peer_to_dto(peer: MeshPeerSnapshot, virtual_ipv4: String) -> AndroidPeerDto {
    let os_hint = guess_os_from_hostname(&peer.hostname).to_string();
    let (link_kind, link_label) = match &peer.link_mode {
        LinkMode::LanDirect => ("lan", "局域网".to_string()),
        LinkMode::P2pDirect => ("p2p", "P2P 直连".to_string()),
        LinkMode::MeshRelay { .. } => ("relay", "节点中继".to_string()),
        LinkMode::CloudRelay { .. } => ("relay", "中继".to_string()),
        LinkMode::Connecting => ("connecting", "连接中".to_string()),
    };
    AndroidPeerDto {
        peer_id: peer.peer_id,
        hostname: if peer.hostname.is_empty() {
            virtual_ipv4.clone()
        } else {
            peer.hostname
        },
        virtual_ipv4,
        os_hint,
        link_kind,
        link_label,
        rtt_ms: peer.rtt_ms,
        loss_rate: peer.loss_rate,
        nat_type: compact_nat_label(&peer.nat_type),
        protos: peer.protos,
    }
}

pub(crate) fn guess_os_from_hostname(hostname: &str) -> &'static str {
    let lower = hostname.to_lowercase();
    if lower.contains("mac") || lower.contains("imac") || lower.contains("mbp") {
        "macOS"
    } else if lower.contains("ubuntu")
        || lower.contains("debian")
        || lower.contains("arch")
        || lower.contains("linux")
    {
        "Linux"
    } else {
        "Windows"
    }
}

pub(crate) fn compact_nat_label(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("open") || lower.contains("no_pat") || lower.contains("nopat") {
        "公网直通".into()
    } else if lower.contains("fullcone") || lower.contains("cone") {
        "全锥形".into()
    } else if lower.contains("restricted") {
        "受限锥形".into()
    } else if lower.contains("sym") {
        "对称型".into()
    } else if raw.is_empty() || lower.contains("unknown") {
        "探测中".into()
    } else {
        raw.to_string()
    }
}

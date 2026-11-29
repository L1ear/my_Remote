//! 内嵌 EasyTier 运行时控制器与实时 Peer/NAT/RTT 遥测封装
//!
//! - 默认构建：提供加固版配置生成 + 统一遥测数据结构（零编译负担，秒级单测）
//! - 开启 `--features embedded-easytier`：源码级直接内嵌 `vendor/easytier`（含我们修好的 3 处物理网卡/Fake-IP 补丁），
//!   支持 VS Code F5 一路单步调试到 EasyTier 打洞状态机，并将实时 Peer/NAT/P2P 状态吐给前端 UI。

use crate::bootstrap_pool::BootstrapNodeStatus;
use my_remote_proto::LinkMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshLaunchOptions {
    pub instance_name: String,
    pub network_name: String,
    pub network_secret: String,
    pub ipv4_opt: Option<String>,
    pub p2p_only: bool,
    /// 按需打洞模式：空闲时仅保活轻量信令查看设备在线，不主动对空闲设备发打洞包，发起远控/有流量时再触发 P2P 打洞
    pub lazy_p2p: bool,
    pub private_mode: bool,
    pub bind_physical_device: bool,
    /// 为未来无 TUN 直连 / 避免与 VPN 冲突预留
    pub no_tun: bool,
}

impl Default for MeshLaunchOptions {
    fn default() -> Self {
        Self {
            instance_name: "my_remote".to_string(),
            network_name: "my_remote_lan".to_string(),
            network_secret: "CHANGE_ME".to_string(),
            ipv4_opt: None,
            p2p_only: false,
            lazy_p2p: true,
            private_mode: true,
            bind_physical_device: true,
            no_tun: false,
        }
    }
}

/// 单个对端设备的实时链路遥测（直接驱动 UI 设备卡片与顶部延迟胶囊）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshPeerSnapshot {
    pub peer_id: u32,
    pub hostname: String,
    pub virtual_ipv4: Option<String>,
    pub is_public_server: bool,
    pub cost: i32,
    pub link_mode: LinkMode,
    pub rtt_ms: Option<f64>,
    pub loss_rate: Option<f64>,
    pub nat_type: String,
    pub protos: Vec<String>,
}

/// 本机内嵌 EasyTier 实例整体遥测快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshRuntimeSnapshot {
    pub running: bool,
    pub dev_name: String,
    pub my_hostname: String,
    pub my_virtual_ipv4: Option<String>,
    pub my_nat_type: String,
    pub my_public_ips: Vec<String>,
    pub error_msg: Option<String>,
    pub peers: Vec<MeshPeerSnapshot>,
}

/// 生成经过加固（DoH 真实 IP、warn 日志防写爆硬盘、强制物理网卡）的 EasyTier TOML 配置
pub fn render_hardened_easytier_toml(
    opts: &MeshLaunchOptions,
    healthy_nodes: &[BootstrapNodeStatus],
) -> String {
    let mut peers_block = String::new();
    for node in healthy_nodes.iter().filter(|n| n.reachable) {
        if let Some(resolved) = &node.resolved_uri {
            peers_block.push_str(&format!(
                "[[peer]]\nuri = \"{}\" # source: {} ({:.1} ms)\n\n",
                resolved,
                node.original_uri,
                node.rtt_ms.unwrap_or(0.0)
            ));
        }
    }

    let ipv4_line = match &opts.ipv4_opt {
        Some(ip) => format!("ipv4 = \"{}\"\ndhcp = false", ip),
        None => "dhcp = true".to_string(),
    };

    format!(
        r#"# Auto-generated hardened EasyTier config by my-remote-net
instance_name = "{instance_name}"
{ipv4_line}
listeners = [
    "tcp://0.0.0.0:11010",
    "udp://0.0.0.0:11010",
    "wg://0.0.0.0:11011",
]
stun_servers = [
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
]
stun_servers_v6 = []

[network_identity]
network_name = "{network_name}"
network_secret = "{network_secret}"

[file_logger]
level = "warn"

{peers_block}[flags]
bind_device = {bind_device}
p2p_only = {p2p_only}
lazy_p2p = {lazy_p2p}
need_p2p = {need_p2p}
private_mode = {private_mode}
no_tun = {no_tun}
multi_thread = true
disable_sym_hole_punching = false
mtu = 1380
"#,
        instance_name = opts.instance_name,
        ipv4_line = ipv4_line,
        network_name = opts.network_name,
        network_secret = opts.network_secret,
        peers_block = peers_block,
        bind_device = opts.bind_physical_device,
        p2p_only = opts.p2p_only,
        lazy_p2p = opts.lazy_p2p,
        need_p2p = !opts.lazy_p2p,
        private_mode = opts.private_mode,
        no_tun = opts.no_tun,
    )
}

#[cfg(feature = "embedded-easytier")]
pub mod embedded {
    use super::*;
    use anyhow::{Context, Result};
    use easytier::common::config::{ConfigFileControl, TomlConfigLoader};
    use easytier::launcher::NetworkInstance;
    use std::net::Ipv4Addr;

    /// 进程内嵌 EasyTier 实例句柄（直接链接本地打过补丁的 vendor/easytier）
    pub struct EmbeddedEasyTierMesh {
        instance: NetworkInstance,
    }

    impl EmbeddedEasyTierMesh {
        pub fn start_from_toml(toml_str: &str) -> Result<Self> {
            let cfg = TomlConfigLoader::new_from_str(toml_str)
                .context("解析加固版 EasyTier TOML 配置失败")?;
            let mut instance = NetworkInstance::new(cfg, ConfigFileControl::STATIC_CONFIG);
            let _events = instance.start().context("启动内嵌 EasyTier 实例失败")?;
            Ok(Self { instance })
        }

        pub fn is_running(&self) -> bool {
            self.instance.is_easytier_running()
        }

        /// 拉取实时 Peer / NAT / RTT / P2P直连状态快照
        pub async fn snapshot(&self) -> Result<MeshRuntimeSnapshot> {
            let info = self.instance.get_running_info().await?;

            let (my_hostname, my_virtual_ipv4, my_nat_type, my_public_ips) =
                match &info.my_node_info {
                    Some(my) => {
                        let v4 = my
                            .virtual_ipv4
                            .as_ref()
                            .and_then(|cidr| cidr.address.as_ref())
                            .map(|a| Ipv4Addr::from(a.addr).to_string());
                        let nat = my
                            .stun_info
                            .as_ref()
                            .and_then(|s| {
                                easytier::proto::common::NatType::try_from(s.udp_nat_type).ok()
                            })
                            .map(|n| format!("{:?}", n))
                            .unwrap_or_else(|| "Unknown".to_string());
                        let pub_ips = my
                            .stun_info
                            .as_ref()
                            .map(|s| s.public_ip.clone())
                            .unwrap_or_default();
                        (my.hostname.clone(), v4, nat, pub_ips)
                    }
                    None => (String::new(), None, "Unknown".to_string(), Vec::new()),
                };

            let mut peers = Vec::new();
            for pair in &info.peer_route_pairs {
                let Some(route) = &pair.route else { continue };
                let is_public_server = route
                    .feature_flag
                    .as_ref()
                    .map(|f| f.is_public_server)
                    .unwrap_or(false);
                let virtual_ipv4 = route
                    .ipv4_addr
                    .as_ref()
                    .and_then(|cidr| cidr.address.as_ref())
                    .map(|a| Ipv4Addr::from(a.addr).to_string());

                let link_mode = if route.cost == 1 {
                    LinkMode::P2pDirect
                } else if route.cost > 1 && !is_public_server {
                    LinkMode::MeshRelay {
                        via_peer: format!("hop-{}", route.next_hop_peer_id),
                    }
                } else if is_public_server {
                    LinkMode::CloudRelay {
                        endpoint: route.hostname.clone(),
                    }
                } else {
                    LinkMode::Connecting
                };

                peers.push(MeshPeerSnapshot {
                    peer_id: route.peer_id,
                    hostname: route.hostname.clone(),
                    virtual_ipv4,
                    is_public_server,
                    cost: route.cost,
                    link_mode,
                    rtt_ms: pair.get_latency_ms(),
                    loss_rate: pair.get_loss_rate(),
                    nat_type: pair.get_udp_nat_type(),
                    protos: pair.get_conn_protos().unwrap_or_default(),
                });
            }

            Ok(MeshRuntimeSnapshot {
                running: info.running,
                dev_name: info.dev_name,
                my_hostname,
                my_virtual_ipv4,
                my_nat_type,
                my_public_ips,
                error_msg: info.error_msg,
                peers,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::bootstrap_pool::BootstrapNodeStatus;
        use easytier::common::config::ConfigLoader;

        #[test]
        fn hardened_toml_parses_cleanly_in_easytier_v2_6() {
            let opts = MeshLaunchOptions {
                instance_name: "my_remote_test".to_string(),
                network_name: "my_lan".to_string(),
                network_secret: "test_secret".to_string(),
                ipv4_opt: Some("10.126.126.2/24".to_string()),
                p2p_only: true,
                lazy_p2p: true,
                private_mode: true,
                bind_physical_device: true,
                no_tun: false,
            };
            let nodes = vec![BootstrapNodeStatus {
                original_uri: "tcp://dreamlife.indevs.in:11010".to_string(),
                resolved_uri: Some("tcp://150.158.142.253:11010".to_string()),
                reachable: true,
                rtt_ms: Some(5.9),
                error: None,
            }];
            let toml = render_hardened_easytier_toml(&opts, &nodes);
            let cfg = TomlConfigLoader::new_from_str(&toml)
                .unwrap_or_else(|e| panic!("EasyTier TOML parse failed: {}\nTOML:\n{}", e, toml));
            assert!(cfg.get_flags().bind_device);
            assert!(cfg.get_flags().p2p_only);
            assert!(cfg.get_flags().lazy_p2p);
            assert!(!cfg.get_flags().need_p2p);
            assert!(cfg.get_flags().private_mode);

            let mut always_on = opts;
            always_on.lazy_p2p = false;
            let cfg_always = TomlConfigLoader::new_from_str(&render_hardened_easytier_toml(&always_on, &nodes)).unwrap();
            assert!(!cfg_always.get_flags().lazy_p2p);
            assert!(cfg_always.get_flags().need_p2p);
            assert_eq!(
                cfg.get_stun_servers().unwrap_or_default(),
                vec![
                    "stun.miwifi.com:3478".to_string(),
                    "stun.chat.bilibili.com:3478".to_string(),
                    "stun.hitv.com:3478".to_string(),
                ]
            );
        }

        #[tokio::test]
        async fn patch5_and_6_exclude_proxy_and_vpn_interfaces() {
            use easytier::common::netns::NetNS;
            use easytier::common::network::{bind_udp_v4_physical, IPCollector};

            let ifaces = IPCollector::collect_interfaces(NetNS::new(None), true).await;
            for iface in &ifaces {
                let desc_lower = iface.description.to_lowercase();
                assert!(
                    !desc_lower.contains("sangfor") && !desc_lower.contains("wintun"),
                    "VPN/TUN interface leaked past Patch 6: {} ({})",
                    iface.name,
                    iface.description
                );
                for ip_net in &iface.ips {
                    if let std::net::IpAddr::V4(v4) = ip_net.ip() {
                        let o = v4.octets();
                        assert!(
                            !(o[0] == 198 && (o[1] == 18 || o[1] == 19)),
                            "Clash Fake-IP 198.18/15 leaked past Patch 1/6: {}",
                            v4
                        );
                        assert!(
                            !v4.is_link_local(),
                            "APIPA 169.254/16 leaked past Patch 1/6: {}",
                            v4
                        );
                    }
                }
            }

            let udp = bind_udp_v4_physical(0)
                .await
                .expect("Patch 5 bind_udp_v4_physical failed");
            let local_addr = udp.local_addr().expect("udp local_addr failed");
            println!(
                "[Patch 5/6 Verified] filtered ifaces={:?}, bound UDP={}",
                ifaces
                    .iter()
                    .map(|i| format!("{} ({})", i.name, i.description))
                    .collect::<Vec<_>>(),
                local_addr
            );
        }
    }
}

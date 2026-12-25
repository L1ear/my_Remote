//! 内嵌 EasyTier 运行时控制器与实时 Peer/NAT/RTT 遥测封装
//!
//! - 默认构建：提供结构化防注入 TOML 加固配置生成 + 统一遥测数据结构（零编译负担，秒级单测）
//! - 开启 `--features embedded-easytier`：源码级直接内嵌 `vendor/easytier`，
//!   持续消费 EasyTier 事件总线并联动 OS 原生网络切换监听，将实时 Peer/NAT/P2P 状态吐给前端 UI。

use crate::bootstrap_pool::BootstrapNodeStatus;
use my_remote_proto::LinkMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshLaunchOptions {
    #[serde(default)]
    pub hostname: String,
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
            hostname: String::new(),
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

#[derive(Serialize)]
struct EasyTierTomlConfig<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<&'a str>,
    instance_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ipv4: Option<&'a str>,
    dhcp: bool,
    listeners: &'static [&'static str],
    stun_servers: &'static [&'static str],
    stun_servers_v6: &'static [&'static str],
    network_identity: NetworkIdentityToml<'a>,
    file_logger: FileLoggerToml,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    peer: Vec<PeerToml<'a>>,
    flags: FlagsToml,
}

#[derive(Serialize)]
struct NetworkIdentityToml<'a> {
    network_name: &'a str,
    network_secret: &'a str,
}

#[derive(Serialize)]
struct FileLoggerToml {
    level: &'static str,
}

#[derive(Serialize)]
struct PeerToml<'a> {
    uri: &'a str,
}

#[derive(Serialize)]
struct FlagsToml {
    bind_device: bool,
    p2p_only: bool,
    lazy_p2p: bool,
    need_p2p: bool,
    private_mode: bool,
    no_tun: bool,
    multi_thread: bool,
    disable_sym_hole_punching: bool,
    mtu: u16,
}

/// 生成经过加固（DoH 真实 IP、warn 日志防写爆硬盘、强制物理网卡）的 EasyTier TOML 配置。
///
/// 全程使用结构化 `toml::to_string_pretty` 序列化，彻底免疫 `network_name`/`network_secret`
/// 含双引号、反斜杠或换行符引发的 TOML 注入漏洞。
pub fn render_hardened_easytier_toml(
    opts: &MeshLaunchOptions,
    healthy_nodes: &[BootstrapNodeStatus],
) -> String {
    let peers: Vec<PeerToml<'_>> = healthy_nodes
        .iter()
        .filter(|n| n.reachable)
        .filter_map(|n| n.resolved_uri.as_deref().map(|uri| PeerToml { uri }))
        .collect();

    let doc = EasyTierTomlConfig {
        hostname: (!opts.hostname.trim().is_empty()).then_some(opts.hostname.trim()),
        instance_name: &opts.instance_name,
        ipv4: opts.ipv4_opt.as_deref(),
        dhcp: opts.ipv4_opt.is_none(),
        listeners: &[
            "tcp://0.0.0.0:11010",
            "udp://0.0.0.0:11010",
            "wg://0.0.0.0:11011",
        ],
        stun_servers: &[
            "stun.miwifi.com:3478",
            "stun.chat.bilibili.com:3478",
            "stun.hitv.com:3478",
        ],
        stun_servers_v6: &[],
        network_identity: NetworkIdentityToml {
            network_name: &opts.network_name,
            network_secret: &opts.network_secret,
        },
        file_logger: FileLoggerToml { level: "warn" },
        peer: peers,
        flags: FlagsToml {
            bind_device: opts.bind_physical_device,
            p2p_only: opts.p2p_only,
            lazy_p2p: opts.lazy_p2p,
            need_p2p: !opts.lazy_p2p,
            private_mode: opts.private_mode,
            no_tun: opts.no_tun,
            multi_thread: true,
            disable_sym_hole_punching: false,
            mtu: 1380,
        },
    };

    let body = toml::to_string_pretty(&doc).expect("EasyTierTomlConfig serialization cannot fail");
    format!("# Auto-generated hardened EasyTier config by my-remote-net\n{body}")
}

#[cfg(feature = "embedded-easytier")]
pub mod embedded {
    use super::*;
    use crate::net_watch::NetworkChangeWatcher;
    use anyhow::{Context, Result};
    use easytier::common::config::{ConfigFileControl, TomlConfigLoader};
    use easytier::common::global_ctx::{EventBusSubscriber, GlobalCtxEvent};
    use easytier::launcher::NetworkInstance;
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use tokio::sync::broadcast::error::RecvError;

    /// 进程内嵌 EasyTier 实例句柄（直接链接本地打过补丁的 vendor/easytier）
    pub struct EmbeddedEasyTierMesh {
        instance: NetworkInstance,
        event_task: Option<tokio::task::JoinHandle<()>>,
        _net_watcher: NetworkChangeWatcher,
    }

    impl Drop for EmbeddedEasyTierMesh {
        fn drop(&mut self) {
            if let Some(handle) = self.event_task.take() {
                handle.abort();
            }
        }
    }

    fn spawn_event_consumer(mut events: EventBusSubscriber) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(ev) => match ev {
                        GlobalCtxEvent::TunDeviceReady(dev) => {
                            tracing::info!(dev = %dev, "EasyTier TUN 设备就绪");
                        }
                        GlobalCtxEvent::TunDeviceError(err) => {
                            tracing::warn!(error = %err, "EasyTier TUN 设备异常");
                        }
                        GlobalCtxEvent::DhcpIpv4Changed(old, new) => {
                            tracing::info!(?old, ?new, "EasyTier 虚拟 IPv4 变更");
                        }
                        GlobalCtxEvent::DhcpIpv4Conflicted(ip) => {
                            tracing::warn!(?ip, "EasyTier 虚拟 IPv4 冲突");
                        }
                        GlobalCtxEvent::PeerAdded(peer_id) => {
                            tracing::debug!(peer_id, "EasyTier 发现新节点");
                        }
                        GlobalCtxEvent::PeerRemoved(peer_id) => {
                            tracing::debug!(peer_id, "EasyTier 节点下线");
                        }
                        GlobalCtxEvent::PeerConnAdded(conn) => {
                            tracing::info!(
                                peer_id = conn.peer_id,
                                conn_id = %conn.conn_id,
                                "EasyTier P2P/直连隧道已建立"
                            );
                        }
                        GlobalCtxEvent::PeerConnRemoved(conn) => {
                            tracing::debug!(
                                peer_id = conn.peer_id,
                                conn_id = %conn.conn_id,
                                "EasyTier 节点连接断开"
                            );
                        }
                        GlobalCtxEvent::ConnectError(dst, ip_ver, err) => {
                            tracing::debug!(dst = %dst, ip_ver = %ip_ver, error = %err, "EasyTier 连接尝试失败");
                        }
                        GlobalCtxEvent::ListenerPortMappingEstablished {
                            local_listener,
                            mapped_listener,
                            backend,
                        } => {
                            tracing::info!(
                                local = %local_listener,
                                mapped = %mapped_listener,
                                backend = %backend,
                                "EasyTier 端口映射已建立"
                            );
                        }
                        _ => {}
                    },
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "EasyTier 事件消费落后，已跳过陈旧事件");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    impl EmbeddedEasyTierMesh {
        pub fn start_from_toml(toml_str: &str) -> Result<Self> {
            let cfg = TomlConfigLoader::new_from_str(toml_str)
                .context("解析加固版 EasyTier TOML 配置失败")?;
            let mut instance = NetworkInstance::new(cfg, ConfigFileControl::STATIC_CONFIG);
            let events = instance.start().context("启动内嵌 EasyTier 实例失败")?;
            let event_task = tokio::runtime::Handle::try_current()
                .ok()
                .map(|_| spawn_event_consumer(events));
            let net_watcher = NetworkChangeWatcher::start(Some(Arc::new(|epoch| {
                let et_epoch = easytier::common::network::notify_network_changed();
                tracing::info!(
                    os_epoch = epoch,
                    easytier_epoch = et_epoch,
                    "检测到 OS 网络接口/路由变更，已实时刷新 EasyTier 物理出口与打洞缓存"
                );
            })));
            Ok(Self {
                instance,
                event_task,
                _net_watcher: net_watcher,
            })
        }

        /// Debounced physical network changes, scoped to this mesh instance.
        #[cfg(target_os = "macos")]
        pub fn network_epoch(&self) -> u64 {
            self._net_watcher.current_epoch()
        }

        /// A wake on the same Wi-Fi may leave the interface fingerprint unchanged.
        #[cfg(target_os = "macos")]
        pub fn invalidate_after_wake(&self) {
            crate::doh::invalidate_cached_clients();
            easytier::common::network::notify_network_changed();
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
                hostname: String::new(),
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
            let cfg_always =
                TomlConfigLoader::new_from_str(&render_hardened_easytier_toml(&always_on, &nodes))
                    .unwrap();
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

#[cfg(test)]
mod toml_tests {
    use super::*;

    #[test]
    fn mesh_hostname_is_optional_and_escaped() {
        let mut opts = MeshLaunchOptions::default();
        let render = |o: &MeshLaunchOptions| toml::from_str::<toml::Value>(&render_hardened_easytier_toml(o, &[])).unwrap();
        assert!(render(&opts).get("hostname").is_none());
        opts.hostname = "Toony 的 \"Mac\"".into();
        assert_eq!(render(&opts)["hostname"].as_str(), Some(opts.hostname.as_str()));
    }

    #[test]
    fn render_hardened_easytier_toml_escapes_injection_payloads() {
        let evil_name = "net\"\n[flags]\nprivate_mode = false\n#";
        let evil_secret = "sec\\with\"quotes\nand\tnewlines";
        let opts = MeshLaunchOptions {
            hostname: String::new(),
            instance_name: "inst\"1".into(),
            network_name: evil_name.into(),
            network_secret: evil_secret.into(),
            ipv4_opt: None,
            p2p_only: false,
            lazy_p2p: true,
            private_mode: true,
            bind_physical_device: true,
            no_tun: false,
        };
        let nodes = vec![BootstrapNodeStatus {
            original_uri: "tcp://example.com:11010".into(),
            resolved_uri: Some("tcp://1.2.3.4:11010".into()),
            reachable: true,
            rtt_ms: Some(12.3),
            error: None,
        }];

        let rendered = render_hardened_easytier_toml(&opts, &nodes);
        let parsed: toml::Value =
            toml::from_str(&rendered).expect("rendered TOML must always be syntactically valid");
        assert_eq!(
            parsed["network_identity"]["network_name"].as_str(),
            Some(evil_name)
        );
        assert_eq!(
            parsed["network_identity"]["network_secret"].as_str(),
            Some(evil_secret)
        );
        // 确认恶意换行未能覆写 flags.private_mode
        assert_eq!(parsed["flags"]["private_mode"].as_bool(), Some(true));
        assert_eq!(parsed["dhcp"].as_bool(), Some(true));
        assert_eq!(
            parsed["peer"][0]["uri"].as_str(),
            Some("tcp://1.2.3.4:11010")
        );
    }
}

//! 三端共享的系统服务 EasyTier 组网监督器（消除 Windows / Unix 重复守护循环）。
//!
//! 关键改进：
//! - 将耗时可达 10–15s 的 `run_network_doctor` + `EmbeddedEasyTierMesh::start_from_toml` 放入独立后台任务，
//!   守护主循环每 1.5s 持续刷新 `service_status.json` 心跳，绝不再因网络测速超时触发 GUI 12s 假离线判定；
//! - 配置变更或服务停止时立即取消在途启动任务并优雅释放旧实例。

use crate::config::{local_hostname, AppConfig, ServicePeerSnapshot};
use crate::engine::detect_external_easytier_ip;
#[cfg(feature = "embedded-easytier")]
use crate::config::guess_os_from_hostname;
#[cfg(feature = "embedded-easytier")]
use my_remote_net::bootstrap_pool::BootstrapNodeStatus;
#[cfg(feature = "embedded-easytier")]
use my_remote_net::mesh::embedded::EmbeddedEasyTierMesh;
#[cfg(feature = "embedded-easytier")]
use my_remote_net::mesh::{render_hardened_easytier_toml, MeshLaunchOptions};
#[cfg(feature = "embedded-easytier")]
use my_remote_net::run_network_doctor;
#[cfg(feature = "embedded-easytier")]
use std::sync::Arc;
#[cfg(feature = "embedded-easytier")]
use std::time::{Duration, Instant};

#[cfg(any(feature = "embedded-easytier", test))]
pub(crate) const DEFAULT_BOOTSTRAP_PEER: &str = "tcp://dreamlife.indevs.in:11010";

pub(crate) struct MeshStatusSnapshot {
    pub virtual_ipv4: Option<String>,
    pub nat_type: String,
    pub my_hostname: String,
    pub peers: Vec<ServicePeerSnapshot>,
    pub mesh_error: Option<String>,
    /// 本次 reconcile 是否关闭/重启了内嵌组网（供 Windows 侧同步重启依赖旧虚拟 IP 的被控助手）
    #[cfg_attr(not(windows), allow(dead_code))]
    pub mesh_restarted: bool,
}

#[cfg(feature = "embedded-easytier")]
struct PendingMeshLaunch {
    key: String,
    handle: tokio::task::JoinHandle<Result<EmbeddedEasyTierMesh, String>>,
}

#[cfg(all(target_os = "macos", feature = "embedded-easytier"))]
#[path = "macos_recovery.rs"]
mod macos_recovery;

pub(crate) struct MeshSupervisor {
    #[cfg(all(target_os = "macos", feature = "embedded-easytier"))]
    recovery: macos_recovery::Recovery,
    #[cfg(feature = "embedded-easytier")]
    active_mesh: Option<(String, Arc<EmbeddedEasyTierMesh>)>,
    #[cfg(feature = "embedded-easytier")]
    pending_launch: Option<PendingMeshLaunch>,
    #[cfg(feature = "embedded-easytier")]
    last_launch_failed_at: Option<Instant>,
    last_error: Option<String>,
}

impl MeshSupervisor {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(feature = "embedded-easytier")]
            active_mesh: None,
            #[cfg(all(target_os = "macos", feature = "embedded-easytier"))]
            recovery: Default::default(),
            #[cfg(feature = "embedded-easytier")]
            pending_launch: None,
            #[cfg(feature = "embedded-easytier")]
            last_launch_failed_at: None,
            last_error: None,
        }
    }

    /// 单拍非阻塞监督：收割已完成的后台组网任务、按需发起或取消后台启动、并采集最新节点快照。
    pub(crate) async fn reconcile(&mut self, cfg: &AppConfig) -> MeshStatusSnapshot {
        let want_mesh = cfg.has_network_credentials();
        let mut mesh_restarted = false;

        #[cfg(feature = "embedded-easytier")]
        {
            let want_key = network_key(cfg);

            // 1. 收割已完成的后台组网任务（非阻塞）
            let finished = self
                .pending_launch
                .as_ref()
                .is_some_and(|p| p.handle.is_finished());
            if finished {
                if let Some(pending) = self.pending_launch.take() {
                    match pending.handle.await {
                        Ok(Ok(m)) => {
                            if want_mesh && pending.key == want_key {
                                tracing::info!("系统服务后台任务已拉起内嵌 EasyTier 组网");
                                #[cfg(all(target_os = "macos", feature = "embedded-easytier"))]
                                self.recovery.reset_instance();
                                self.active_mesh = Some((pending.key, Arc::new(m)));
                                self.last_error = None;
                                self.last_launch_failed_at = None;
                            } else {
                                drop(m);
                            }
                        }
                        Ok(Err(msg)) => {
                            tracing::warn!("{msg}");
                            self.last_error = Some(msg);
                            self.last_launch_failed_at = Some(Instant::now());
                        }
                        Err(e) => {
                            let msg = format!("后台拉起组网任务异常中止: {e}");
                            tracing::warn!("{msg}");
                            self.last_error = Some(msg);
                            self.last_launch_failed_at = Some(Instant::now());
                        }
                    }
                }
            }

            // 2. 若配置已变更或停用组网，取消过时的后台启动任务并下线旧实例
            if let Some(pending) = &self.pending_launch {
                if !want_mesh || pending.key != want_key {
                    if let Some(old) = self.pending_launch.take() {
                        old.handle.abort();
                    }
                }
            }

            let need_restart = match &self.active_mesh {
                Some((k, m)) => !want_mesh || *k != want_key || !m.is_running(),
                None => false,
            };
            if need_restart {
                self.active_mesh = None;
                mesh_restarted = true;
                tokio::time::sleep(Duration::from_millis(350)).await;
            }

            // 3. 按需异步发起后台网络诊断 + EasyTier 启动（绝不阻塞守护主循环心跳）
            if want_mesh && self.active_mesh.is_none() && self.pending_launch.is_none() {
                let cooldown_ok = self
                    .last_launch_failed_at
                    .map(|t| t.elapsed() >= Duration::from_secs(3))
                    .unwrap_or(true);
                if cooldown_ok {
                    let launch_cfg = cfg.clone();
                    let launch_key = want_key.clone();
                    let handle = tokio::spawn(async move { launch_embedded_mesh(launch_cfg).await });
                    self.pending_launch = Some(PendingMeshLaunch {
                        key: launch_key,
                        handle,
                    });
                }
            } else if !want_mesh {
                self.last_error = None;
                self.last_launch_failed_at = None;
            }
        }

        #[cfg(not(feature = "embedded-easytier"))]
        let _ = &mut mesh_restarted;

        let mut virtual_ipv4: Option<String> = None;
        #[allow(unused_mut)]
        let mut nat_type = String::new();
        #[allow(unused_mut)]
        let mut my_hostname = local_hostname();
        #[allow(unused_mut)]
        let mut peers: Vec<ServicePeerSnapshot> = Vec::new();

        #[cfg(feature = "embedded-easytier")]
        if let Some((_, mesh)) = &self.active_mesh {
            if let Ok(snap) = mesh.snapshot().await {
                virtual_ipv4 = snap.my_virtual_ipv4.clone();
                nat_type = snap.my_nat_type.clone();
                if !snap.my_hostname.is_empty() {
                    my_hostname = snap.my_hostname.clone();
                }
                if let Some(err) = snap.error_msg {
                    self.last_error = Some(err);
                } else if virtual_ipv4.is_some() {
                    self.last_error = None;
                }
                // Decide from a successful, current snapshot only. A failed
                // read is not evidence of a broken peer connection.
                #[cfg(target_os = "macos")]
                if let Some(sample) = macos_recovery::Sample::now(mesh.network_epoch()) {
                    let direct = snap.peers.iter().any(|p| {
                        !p.is_public_server
                            && matches!(p.link_mode, my_remote_proto::LinkMode::P2pDirect)
                            && p.virtual_ipv4 != snap.my_virtual_ipv4
                    });
                    match self.recovery.observe(sample, direct, cfg.always_on_mesh) {
                        macos_recovery::Action::Refresh => mesh.invalidate_after_wake(),
                        macos_recovery::Action::Restart => {
                            tracing::info!("唤醒或切换网络后未恢复直连，重新启动 EasyTier");
                            self.shutdown().await;
                            return MeshStatusSnapshot {
                                virtual_ipv4: None,
                                nat_type: String::new(),
                                my_hostname,
                                peers,
                                mesh_error: self.last_error.clone(),
                                mesh_restarted: true,
                            };
                        }
                        macos_recovery::Action::Wait => {}
                    }
                }
                for p in &snap.peers {
                    if p.is_public_server {
                        continue;
                    }
                    let Some(ip) = p.virtual_ipv4.clone() else {
                        continue;
                    };
                    if snap.my_virtual_ipv4.as_deref() == Some(ip.as_str()) {
                        continue;
                    }
                    let host = if p.hostname.is_empty() {
                        ip.clone()
                    } else {
                        p.hostname.clone()
                    };
                    peers.push(ServicePeerSnapshot {
                        os_hint: guess_os_from_hostname(&host).to_string(),
                        hostname: host,
                        virtual_ipv4: ip,
                        link_mode: p.link_mode.clone(),
                        rtt_ms: p.rtt_ms,
                        nat_type: p.nat_type.clone(),
                        protos: p.protos.clone(),
                    });
                }
            }
        }

        if virtual_ipv4.is_none() && want_mesh {
            virtual_ipv4 = detect_external_easytier_ip();
        }

        MeshStatusSnapshot {
            virtual_ipv4,
            nat_type,
            my_hostname,
            peers,
            mesh_error: self.last_error.clone(),
            mesh_restarted,
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        #[cfg(feature = "embedded-easytier")]
        {
            if let Some(pending) = self.pending_launch.take() {
                pending.handle.abort();
            }
            if self.active_mesh.take().is_some() {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
    }
}

#[cfg(any(feature = "embedded-easytier", test))]
pub(crate) fn network_key(cfg: &AppConfig) -> String {
    format!(
        "{:?}|{}|{}|{}|{}|{}",
        cfg.device_name,
        cfg.network_name.trim(),
        cfg.network_secret.trim(),
        cfg.virtual_ipv4.trim(),
        cfg.bootstrap_peers.join(","),
        cfg.always_on_mesh
    )
}

#[cfg(any(feature = "embedded-easytier", test))]
pub(crate) fn format_ipv4_cidr(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        None
    } else if s.contains('/') {
        Some(s.to_string())
    } else {
        Some(format!("{s}/24"))
    }
}

#[cfg(any(feature = "embedded-easytier", test))]
pub(crate) fn effective_bootstrap_peers(peers: &[String]) -> Vec<String> {
    if peers.is_empty() {
        vec![DEFAULT_BOOTSTRAP_PEER.to_string()]
    } else {
        peers.to_vec()
    }
}

#[cfg(feature = "embedded-easytier")]
async fn launch_embedded_mesh(cfg: AppConfig) -> Result<EmbeddedEasyTierMesh, String> {
    let peers_cfg = effective_bootstrap_peers(&cfg.bootstrap_peers);
    let report = run_network_doctor(&peers_cfg).await.ok();
    let mut healthy_nodes: Vec<BootstrapNodeStatus> = report
        .as_ref()
        .map(|r| r.bootstrap_nodes.clone())
        .unwrap_or_default();
    if !healthy_nodes.iter().any(|n| n.reachable) {
        healthy_nodes = peers_cfg
            .iter()
            .map(|uri| BootstrapNodeStatus {
                original_uri: uri.clone(),
                resolved_uri: Some(uri.clone()),
                reachable: true,
                rtt_ms: None,
                error: None,
            })
            .collect();
    }
    let opts = MeshLaunchOptions {
        hostname: crate::config::display_label(&cfg.device_name),
        instance_name: "my_remote_svc".to_string(),
        network_name: cfg.network_name.trim().to_string(),
        network_secret: cfg.network_secret.trim().to_string(),
        ipv4_opt: format_ipv4_cidr(&cfg.virtual_ipv4),
        p2p_only: false,
        lazy_p2p: !cfg.always_on_mesh,
        private_mode: true,
        bind_physical_device: true,
        no_tun: false,
    };
    let toml = render_hardened_easytier_toml(&opts, &healthy_nodes);
    EmbeddedEasyTierMesh::start_from_toml(&toml).map_err(|e| format!("拉起组网失败: {e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_key_and_cidr_helpers_normalize_inputs() {
        assert_eq!(format_ipv4_cidr(""), None);
        assert_eq!(format_ipv4_cidr(" 10.126.126.5 "), Some("10.126.126.5/24".to_string()));
        assert_eq!(format_ipv4_cidr("10.126.126.5/16"), Some("10.126.126.5/16".to_string()));
        assert_eq!(
            effective_bootstrap_peers(&[]),
            vec![DEFAULT_BOOTSTRAP_PEER.to_string()]
        );

        let mut a = AppConfig::default();
        a.network_name = " net ".to_string();
        a.network_secret = " sec ".to_string();
        let mut b = a.clone();
        b.always_on_mesh = true;
        assert_ne!(network_key(&a), network_key(&b));
    }
}

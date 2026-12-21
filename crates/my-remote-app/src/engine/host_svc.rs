//! 引擎侧系统服务状态探测（卸载至 `spawn_blocking`）与本地桌面被控端生命周期管理。

use super::{
    detect_external_easytier_ip, lock_unpoisoned, peer_store, EngineUiSnapshot, GuiWake,
    HostServiceStatus, MeshStatus,
};
use crate::config::{
    derive_mesh_auth_token, local_hostname, AppConfig, ServiceLiveStatus, WorkerLiveStatus,
};
use crate::host_session::{
    create_host_control, run_host_server_with_slot, HostAuthPolicy, HostServerControl,
    HostStatusEvent,
};
use crate::service::{self, WindowsServiceState};
use my_remote_proto::LinkMode;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub(super) struct RunningHost {
    pub bound_addr: SocketAddr,
    pub auth_fingerprint: String,
    pub shutdown_tx: watch::Sender<bool>,
    pub control: HostServerControl,
    pub task: JoinHandle<()>,
}

/// 在本机（被控端）主动断开当前正在控制本机的远端主控会话（兼容进程内监听与系统服务态）
pub(super) async fn disconnect_local_incoming(
    running_host: &Option<RunningHost>,
    config: &AppConfig,
    local_mesh_ip: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(rh) = running_host {
        let kicked = rh
            .control
            .disconnect_active(local_hostname(), "本机用户已主动断开远控连接".to_string())
            .await;
        return Ok(kicked);
    }
    // Windows / macOS / Linux 系统服务态：通过已鉴权的 HostControl 通道通知本机守护进程断开
    let ip_str = local_mesh_ip
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("未检测到本机虚拟网络地址，无法通知系统服务"))?;
    let ip: IpAddr = ip_str.parse()?;
    let addr = SocketAddr::new(ip, config.desktop_port);
    let network_token = derive_mesh_auth_token(&config.network_name, &config.network_secret, "");
    let auth_token = if config.require_access_password && !config.access_password.trim().is_empty() {
        derive_mesh_auth_token(
            &config.network_name,
            &config.network_secret,
            &config.access_password,
        )
    } else {
        network_token.clone()
    };
    let resp = super::preview::send_host_disconnect(addr, &network_token, auth_token, None).await?;
    Ok(resp.disconnected_client)
}

pub(super) struct ServiceProbeSnapshot {
    pub svc_state: WindowsServiceState,
    pub live: Option<ServiceLiveStatus>,
    pub worker: Option<WorkerLiveStatus>,
    pub ext_ip: Option<String>,
}

pub(super) async fn probe_service_snapshot(need_ext_ip_when_active: bool) -> ServiceProbeSnapshot {
    tokio::task::spawn_blocking(move || {
        let svc_state = service::query_service_state();
        if svc_state.is_active() {
            let live = ServiceLiveStatus::load_fresh(12);
            let worker = if service::service_manages_desktop_host() {
                WorkerLiveStatus::load_fresh(12)
            } else {
                None
            };
            let ext_ip = if need_ext_ip_when_active
                && live.as_ref().and_then(|s| s.virtual_ipv4.as_ref()).is_none()
            {
                detect_external_easytier_ip()
            } else {
                None
            };
            ServiceProbeSnapshot {
                svc_state,
                live,
                worker,
                ext_ip,
            }
        } else {
            let ext_ip = detect_external_easytier_ip();
            ServiceProbeSnapshot {
                svc_state,
                live: None,
                worker: None,
                ext_ip,
            }
        }
    })
    .await
    .unwrap_or(ServiceProbeSnapshot {
        svc_state: WindowsServiceState::Stopped,
        live: None,
        worker: None,
        ext_ip: None,
    })
}

pub(super) fn auth_fingerprint(cfg: &AppConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        cfg.network_name.trim(),
        cfg.network_secret.trim(),
        cfg.require_access_password,
        cfg.access_password.trim(),
        cfg.desktop_port,
        cfg.allow_file_transfer
    )
}

pub(super) fn build_host_policy(cfg: &AppConfig) -> HostAuthPolicy {
    let network_token = derive_mesh_auth_token(&cfg.network_name, &cfg.network_secret, "");
    let password_token = if cfg.require_access_password && !cfg.access_password.trim().is_empty() {
        Some(derive_mesh_auth_token(
            &cfg.network_name,
            &cfg.network_secret,
            &cfg.access_password,
        ))
    } else {
        None
    };
    HostAuthPolicy::MeshTrusted {
        network_token,
        password_token,
    }
}

pub(super) async fn stop_host(
    running_host: &mut Option<RunningHost>,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    wake: &Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    if let Some(h) = running_host.take() {
        let _ = h.shutdown_tx.send(true);
        let _ = timeout(Duration::from_millis(3800), h.task).await;
    }
    lock_unpoisoned(state).host_status = HostServiceStatus::Off;
    (wake)(GuiWake::StateChanged);
}

pub(super) fn apply_system_service_probe(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    latest_peer_modes: &Arc<Mutex<HashMap<String, LinkMode>>>,
    wake: &Arc<dyn Fn(GuiWake) + Send + Sync>,
    probe: ServiceProbeSnapshot,
) {
    if let Some(svc) = probe.live {
        let merged = peer_store::merge_service_peers(config, &svc, latest_peer_modes);

        let fallback_ip = if config.has_network_credentials() {
            svc.virtual_ipv4.clone().or(probe.ext_ip)
        } else {
            svc.virtual_ipv4.clone()
        };
        let host_addr = probe
            .worker
            .as_ref()
            .and_then(|w| w.listening_addr.clone())
            .or(svc.host_addr.clone());
        let under_control_client = probe.worker.and_then(|w| w.under_control_client);

        {
            let mut st = lock_unpoisoned(state);
            st.config = config.clone();
            st.mesh_status = if let Some(err) = svc.last_error {
                MeshStatus::Error(err)
            } else if !config.has_network_credentials() && fallback_ip.is_none() {
                MeshStatus::Stopped
            } else {
                MeshStatus::Running {
                    virtual_ipv4: fallback_ip,
                    my_hostname: if svc.my_hostname.is_empty() {
                        local_hostname()
                    } else {
                        svc.my_hostname
                    },
                    nat_type: svc.nat_type,
                    public_ips: Vec::new(),
                    lazy_p2p: svc.lazy_p2p,
                    temporary_for_session: false,
                }
            };
            if service::service_manages_desktop_host() {
                st.host_status = if svc.allow_incoming {
                    HostServiceStatus::SystemServiceManaged {
                        addr: host_addr,
                        under_control_client,
                    }
                } else {
                    HostServiceStatus::Off
                };
            }
            st.peers = merged;
        }
        (wake)(GuiWake::StateChanged);
        return;
    }

    {
        let mut st = lock_unpoisoned(state);
        if let Some(ip) = probe.ext_ip {
            st.mesh_status = MeshStatus::ExternalActive { virtual_ipv4: ip };
        } else {
            st.mesh_status = MeshStatus::Starting("系统服务正在初始化组网...".to_string());
        }
        if service::service_manages_desktop_host() {
            st.host_status = HostServiceStatus::SystemServiceManaged {
                addr: None,
                under_control_client: None,
            };
        }
    }
    (wake)(GuiWake::StateChanged);
}

pub(super) async fn reconcile_host_service(
    config: &AppConfig,
    running_host: &mut Option<RunningHost>,
    last_host_bind_attempt: &mut Instant,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    wake: &Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    if !config.allow_incoming || !config.has_network_credentials() {
        if running_host.is_some() {
            stop_host(running_host, state, wake).await;
        } else {
            let mut st = lock_unpoisoned(state);
            if !matches!(st.host_status, HostServiceStatus::Off) {
                st.host_status = HostServiceStatus::Off;
                drop(st);
                (wake)(GuiWake::StateChanged);
            }
        }
        return;
    }

    let mesh_ip_str = lock_unpoisoned(state)
        .mesh_status
        .virtual_ipv4()
        .map(ToString::to_string);
    let Some(mesh_ip_str) = mesh_ip_str else {
        if running_host.is_some() {
            stop_host(running_host, state, wake).await;
        }
        let mut st = lock_unpoisoned(state);
        if !matches!(st.host_status, HostServiceStatus::WaitingForMesh) {
            st.host_status = HostServiceStatus::WaitingForMesh;
            drop(st);
            (wake)(GuiWake::StateChanged);
        }
        return;
    };

    let Ok(ip) = mesh_ip_str.parse::<IpAddr>() else {
        return;
    };
    let want_addr = SocketAddr::new(ip, config.desktop_port);
    let want_fp = auth_fingerprint(config);

    if let Some(running) = running_host.as_ref() {
        if running.bound_addr == want_addr
            && running.auth_fingerprint == want_fp
            && !running.task.is_finished()
        {
            return;
        }
        stop_host(running_host, state, wake).await;
    }

    if last_host_bind_attempt.elapsed() < Duration::from_secs(2) {
        return;
    }
    *last_host_bind_attempt = Instant::now();

    let policy = build_host_policy(config);
    let require_password =
        config.require_access_password && !config.access_password.trim().is_empty();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let st_cb = state.clone();
    let wake_cb = wake.clone();
    let on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync> = Arc::new(move |ev| {
        {
            let mut st = lock_unpoisoned(&st_cb);
            match ev {
                HostStatusEvent::Listening(addr) => {
                    st.host_status = HostServiceStatus::Listening {
                        addr: addr.to_string(),
                        require_password,
                    };
                }
                HostStatusEvent::ClientConnected {
                    peer_addr,
                    client_name,
                    ..
                } => {
                    st.host_status = HostServiceStatus::UnderControl {
                        client_name,
                        peer_addr: peer_addr.to_string(),
                    };
                }
                HostStatusEvent::ClientDisconnected { peer_addr, .. } => {
                    let is_active_peer = match &st.host_status {
                        HostServiceStatus::UnderControl {
                            peer_addr: cur_peer,
                            ..
                        } => *cur_peer == peer_addr.to_string(),
                        _ => true,
                    };
                    if is_active_peer {
                        st.host_status = HostServiceStatus::Listening {
                            addr: want_addr.to_string(),
                            require_password,
                        };
                    }
                }
                HostStatusEvent::Stopped => {
                    st.host_status = HostServiceStatus::Off;
                }
            }
        }
        (wake_cb)(GuiWake::StateChanged);
    });

    let st_err = state.clone();
    let wake_err = wake.clone();
    let (slot, control) = create_host_control();
    let task = tokio::spawn(async move {
        if let Err(e) =
            run_host_server_with_slot(want_addr, policy, shutdown_rx, Some(on_event), slot).await
        {
            let msg = format!("{e:#}");
            tracing::warn!("集成桌面被控端监听失败 ({want_addr}): {msg}");
            lock_unpoisoned(&st_err).host_status = HostServiceStatus::Error(msg);
            (wake_err)(GuiWake::StateChanged);
        }
    });

    *running_host = Some(RunningHost {
        bound_addr: want_addr,
        auth_fingerprint: want_fp,
        shutdown_tx,
        control,
        task,
    });
}

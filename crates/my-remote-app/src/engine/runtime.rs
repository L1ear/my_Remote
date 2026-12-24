//! 引擎主事件循环与非阻塞后台任务调度（支持同时连接多台远控设备、抢占/断开其他主控端、
//! 手机扩展副屏与双向远程音频，零 UAC 阻塞、带代际号的条件断开）。

use super::audio_client::ViewerAudioCmd;
use super::host_svc::{
    apply_system_service_probe, disconnect_local_incoming, probe_service_snapshot,
    reconcile_host_service, stop_host, RunningHost,
};
use super::viewer_session::{
    fire_udp_wake_probe, run_viewer_session_task, SessionEnd, ViewerSessionParams,
};
use super::{
    detect_external_easytier_ip, lock_unpoisoned, peer_store, updater_svc, write_unpoisoned,
    ConnectStage, EngineCommand, EngineUiSnapshot, GuiWake, MeshStatus, PendingConnectStatus,
    SessionHandles, SessionId,
};
use crate::assistance::{self, ShareStatus};
use crate::config::{
    derive_mesh_auth_token, guess_os_from_hostname, local_hostname, AppConfig, ServiceLiveStatus,
};
use crate::{mobile_remote::MobileHost, service};
use crate::updater::{self, UpdateStatus};
use anyhow::{anyhow, Context};
use my_remote_media::audio::{
    enumerate_capture_devices, enumerate_playback_devices, probe_host_audio_capabilities,
};
use my_remote_media::win_vdd;
use my_remote_net::quic_transport::QuicViewerClient;
use my_remote_net::run_network_doctor;
use my_remote_proto::*;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

struct ActiveSessionTask {
    session_id: SessionId,
    cancel_tx: watch::Sender<bool>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    display_tx: mpsc::UnboundedSender<(u32, Option<u64>)>,
    audio_tx: mpsc::UnboundedSender<ViewerAudioCmd>,
    task: JoinHandle<()>,
}

struct ActiveShare {
    stop: watch::Sender<bool>,
    allow: mpsc::Sender<()>,
    task: JoinHandle<()>,
}

enum ViewerRequest {
    Mesh {
        target_addr: SocketAddr,
        network_token: String,
        expected_fingerprint: Option<String>,
        auth_token: String,
        access_password: Option<String>,
        password_supplied: bool,
        force_takeover: bool,
        wait_service_ip: bool,
    },
    Assistance {
        endpoint: String,
        code: String,
    },
}

#[derive(Clone, Copy)]
enum ShareKind {
    RelayAssistance,
    LanPairing,
    LanExtendedDisplay,
}

struct EngineRuntime {
    config: AppConfig,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    session_handles: Arc<RwLock<HashMap<SessionId, Arc<SessionHandles>>>>,
    focused_session: Arc<RwLock<Option<(SessionId, Arc<SessionHandles>)>>>,
    previews: Arc<super::PreviewHub>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    running_host: Option<RunningHost>,
    active_share: Option<ActiveShare>,
    mobile: Option<MobileHost>,
    /// 所有并发中的远控会话（包含仍在拨号中的待连会话与已连接的多个主机窗口）
    sessions: HashMap<SessionId, ActiveSessionTask>,
    /// 当前正在拨号中的前置会话 ID（取消待连时只取消它，不影响其他已连主机）
    pending_dial_id: Option<SessionId>,
    next_session_id: SessionId,
    latest_peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
    last_host_bind_attempt: Instant,
    synced_user_creds_to_svc: bool,
    service_op_busy: Arc<AtomicBool>,
    bg_tasks: TaskTracker,
}

impl EngineRuntime {
    fn notify(&self, wake: GuiWake) {
        (self.wake)(wake);
    }

    fn set_toast(&self, msg: impl Into<String>, is_error: bool) {
        lock_unpoisoned(&self.state).toast = Some((msg.into(), is_error));
        self.notify(GuiWake::StateChanged);
    }

    fn current_mesh_ip(&self) -> Option<String> {
        lock_unpoisoned(&self.state)
            .mesh_status
            .virtual_ipv4()
            .map(ToString::to_string)
    }

    async fn stop_host(&mut self) {
        stop_host(&mut self.running_host, &self.state, &self.wake).await;
    }

    fn auto_sync_existing_creds_to_service(&mut self) {
        if self.synced_user_creds_to_svc || !self.config.has_network_credentials() {
            return;
        }
        let svc_path = AppConfig::service_config_path();
        if svc_path.exists() {
            let svc_cfg = AppConfig::load_from(&svc_path);
            if !svc_cfg.has_network_credentials() {
                if self.config.save_to(&svc_path).is_ok() {
                    self.synced_user_creds_to_svc = true;
                }
            } else {
                self.synced_user_creds_to_svc = true;
            }
        }
    }

    async fn reconcile_background_services(&mut self) {
        let probe = probe_service_snapshot(self.config.has_network_credentials()).await;
        let svc_state = probe.svc_state;
        {
            let mut st = lock_unpoisoned(&self.state);
            if st.win_service_state != svc_state {
                st.win_service_state = svc_state;
            }
        }
        if svc_state.is_active() {
            self.auto_sync_existing_creds_to_service();
            apply_system_service_probe(
                &mut self.config,
                &self.state,
                &self.latest_peer_modes,
                &self.wake,
                probe,
            );
            if service::service_manages_desktop_host() {
                if self.running_host.is_some() {
                    self.stop_host().await;
                }
            } else {
                reconcile_host_service(
                    &self.config,
                    &mut self.running_host,
                    &mut self.last_host_bind_attempt,
                    &self.state,
                    &self.wake,
                )
                .await;
            }
            return;
        }

        if let Some(ext_ip) = probe.ext_ip {
            let need_notify = {
                let mut st = lock_unpoisoned(&self.state);
                let need_update = !matches!(
                    &st.mesh_status,
                    MeshStatus::ExternalActive { virtual_ipv4 } if virtual_ipv4 == &ext_ip
                );
                if need_update {
                    st.mesh_status = MeshStatus::ExternalActive {
                        virtual_ipv4: ext_ip,
                    };
                }
                need_update
            };
            if need_notify {
                self.notify(GuiWake::StateChanged);
            }
            reconcile_host_service(
                &self.config,
                &mut self.running_host,
                &mut self.last_host_bind_attempt,
                &self.state,
                &self.wake,
            )
            .await;
            return;
        }

        if self.running_host.is_some() {
            self.stop_host().await;
        }
        let mut st = lock_unpoisoned(&self.state);
        let next_status = if !self.config.has_network_credentials() {
            MeshStatus::Stopped
        } else {
            MeshStatus::NeedsAdmin
        };
        let changed = !matches!(
            (&st.mesh_status, &next_status),
            (MeshStatus::Stopped, MeshStatus::Stopped)
                | (MeshStatus::NeedsAdmin, MeshStatus::NeedsAdmin)
        );
        if changed {
            st.mesh_status = next_status;
            drop(st);
            self.notify(GuiWake::StateChanged);
        }
    }

    fn is_connecting(&self) -> bool {
        matches!(
            lock_unpoisoned(&self.state).pending_connect,
            Some(PendingConnectStatus::Connecting {
                assisted: false,
                ..
            })
        )
    }

    fn reap_finished_sessions(&mut self) {
        let finished_ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.task.is_finished())
            .map(|(&id, _)| id)
            .collect();
        for id in finished_ids {
            self.sessions.remove(&id);
            if self.pending_dial_id == Some(id) {
                self.pending_dial_id = None;
            }
        }
    }

    fn has_live_connected_session(&mut self) -> bool {
        self.reap_finished_sessions();
        let st = lock_unpoisoned(&self.state);
        !st.sessions.is_empty()
            && st
                .sessions
                .iter()
                .any(|s| self.sessions.contains_key(&s.session_id))
    }

    async fn refresh_peer_modes_fast(&mut self) {
        let probe = probe_service_snapshot(self.config.has_network_credentials()).await;
        if probe.svc_state.is_active() {
            apply_system_service_probe(
                &mut self.config,
                &self.state,
                &self.latest_peer_modes,
                &self.wake,
                probe,
            );
        }
    }

    async fn handle_connect_peer(
        &mut self,
        target_name: String,
        target_ip: String,
        view_only: bool,
        access_password: Option<String>,
        force_takeover: bool,
    ) {
        self.reap_finished_sessions();
        let target_ip_clean = target_ip.trim().to_string();

        // 若该目标主机当前已存在活跃远控窗口，直接聚焦原窗口而不重复建立连接
        let existing_sid = lock_unpoisoned(&self.state)
            .session_by_ip(&target_ip_clean)
            .map(|s| s.session_id);
        if let Some(sid) = existing_sid {
            if self.sessions.contains_key(&sid) {
                lock_unpoisoned(&self.state).pending_connect = None;
                self.notify(GuiWake::FocusSessionWindow(sid));
                self.notify(GuiWake::StateChanged);
                return;
            }
        }

        // 若从 HostBusy 弹窗点击「断开并接管」，自动沿用先前验证通过的缓存密码，无需重复输入
        let access_password = access_password.or_else(|| {
            let st = lock_unpoisoned(&self.state);
            match &st.pending_connect {
                Some(PendingConnectStatus::HostBusy {
                    target_ip: busy_ip,
                    access_password: cached_pw,
                    ..
                }) if busy_ip == &target_ip_clean => cached_pw.clone(),
                _ => None,
            }
        });

        // 只取消上一次尚未连上的待连拨号，绝不影响其他已连接的远控主机窗口！
        self.cancel_pending_dial().await;

        let Ok(parsed_ip) = target_ip_clean.parse::<IpAddr>() else {
            self.set_toast(format!("无效的目标 IP 地址: {target_ip_clean}"), true);
            return;
        };

        if !self.config.has_network_credentials() {
            self.set_toast("请先在「设置 → 私人网络」填写私人网络名称与密钥", true);
            return;
        }

        let mut wait_service_ip = false;
        if self.current_mesh_ip().is_none() {
            let probe = probe_service_snapshot(true).await;
            let svc_active = probe.svc_state.is_active();
            if !svc_active && probe.ext_ip.is_none() {
                lock_unpoisoned(&self.state).pending_connect = None;
                self.set_toast(
                    format!(
                        "{}未运行，请先点击左下角「安装并启动服务」或在「设置 → 系统服务」开启",
                        service::platform_service_label()
                    ),
                    true,
                );
                return;
            }
            if svc_active {
                self.auto_sync_existing_creds_to_service();
                apply_system_service_probe(
                    &mut self.config,
                    &self.state,
                    &self.latest_peer_modes,
                    &self.wake,
                    probe,
                );
                if self.current_mesh_ip().is_none() {
                    wait_service_ip = true;
                }
            } else {
                self.reconcile_background_services().await;
                if self.current_mesh_ip().is_none() {
                    lock_unpoisoned(&self.state).pending_connect = None;
                    self.set_toast(
                        "暂未分配到虚拟 IP，请检查「设置 → 系统服务」与网络配置",
                        true,
                    );
                    return;
                }
            }
        }

        let initial_stage = if wait_service_ip {
            "正在等待系统服务分配虚拟 IP..."
        } else if force_takeover {
            "正在断开原主控端并接管连接..."
        } else {
            "正在准备 P2P 虚拟组网..."
        };

        if !wait_service_ip {
            fire_udp_wake_probe(parsed_ip);
        }

        let target_addr = SocketAddr::new(parsed_ip, self.config.desktop_port);
        let network_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            "",
        );
        let auth_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            access_password.as_deref().unwrap_or(""),
        );
        let password_supplied = access_password.is_some();
        let os_hint = if target_name.trim() == target_ip_clean {
            ""
        } else {
            guess_os_from_hostname(&target_name)
        };
        self.config
            .upsert_saved_peer(&target_name, &target_ip_clean, os_hint, None);
        let _ = self.config.save();
        let expected_fingerprint = self
            .config
            .find_saved_peer(&target_ip_clean)
            .and_then(|p| p.cert_fingerprint.clone());

        self.start_viewer_task(
            ViewerRequest::Mesh {
                target_addr,
                network_token,
                expected_fingerprint,
                auth_token,
                access_password,
                password_supplied,
                force_takeover,
                wait_service_ip,
            },
            target_name,
            target_ip_clean,
            view_only,
            initial_stage,
            if wait_service_ip {
                ConnectStage::WaitingServiceIp
            } else {
                ConnectStage::PreparingMesh
            },
        );
    }

    /// 独立断开占用目标主机的另一台远控设备（不建立新的自身会话）
    fn handle_disconnect_remote_controller(
        &mut self,
        target_name: String,
        target_ip: String,
        access_password: Option<String>,
    ) {
        let ip_clean = target_ip.trim().to_string();
        let Ok(parsed_ip) = ip_clean.parse::<IpAddr>() else {
            self.set_toast(format!("无效的目标 IP 地址: {ip_clean}"), true);
            return;
        };
        if !self.config.has_network_credentials() {
            self.set_toast("请先配置私人网络凭证", true);
            return;
        }
        let access_password = access_password.or_else(|| {
            let st = lock_unpoisoned(&self.state);
            match &st.pending_connect {
                Some(PendingConnectStatus::HostBusy {
                    target_ip: busy_ip,
                    access_password: cached_pw,
                    ..
                }) if busy_ip == &ip_clean => cached_pw.clone(),
                _ => None,
            }
        });
        fire_udp_wake_probe(parsed_ip);
        let target_addr = SocketAddr::new(parsed_ip, self.config.desktop_port);
        let network_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            "",
        );
        let auth_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            access_password.as_deref().unwrap_or(""),
        );
        let expected_fingerprint = self
            .config
            .find_saved_peer(&ip_clean)
            .and_then(|p| p.cert_fingerprint.clone());

        // 关闭 HostBusy 弹窗（如果当前正好弹着）
        {
            let mut st = lock_unpoisoned(&self.state);
            if matches!(
                st.pending_connect,
                Some(PendingConnectStatus::HostBusy { ref target_ip, .. }) if *target_ip == ip_clean
            ) {
                st.pending_connect = None;
            }
            st.toast = Some((format!("正在断开「{target_name}」上的其他远控连接..."), false));
        }
        self.notify(GuiWake::StateChanged);

        let state = self.state.clone();
        let wake = self.wake.clone();
        let cmd_tx = self.cmd_tx.clone();
        self.bg_tasks.spawn(async move {
            let res = super::preview::send_host_disconnect(
                target_addr,
                &network_token,
                auth_token,
                expected_fingerprint.as_deref(),
            )
            .await;
            match res {
                Ok(resp) => {
                    let (msg, is_err) = match resp.status {
                        HostControlStatus::Ok => {
                            let who = resp
                                .disconnected_client
                                .unwrap_or_else(|| "其他设备".to_string());
                            (format!("已断开「{who}」对「{target_name}」的远控连接"), false)
                        }
                        HostControlStatus::NoActiveSession => {
                            (format!("「{target_name}」当前已空闲，可直接连接"), false)
                        }
                        HostControlStatus::NeedPassword => {
                            (format!("「{target_name}」已开启访问密码，请点击连接并输入密码后再接管"), true)
                        }
                        HostControlStatus::WrongPassword => {
                            ("访问密码不正确，无法断开对方连接".to_string(), true)
                        }
                        HostControlStatus::Unauthorized | HostControlStatus::Unsupported => (
                            resp.message
                                .unwrap_or_else(|| "断开对方远控失败（权限或凭证校验未通过）".into()),
                            true,
                        ),
                    };
                    lock_unpoisoned(&state).toast = Some((msg, is_err));
                    (wake)(GuiWake::StateChanged);
                    if !is_err {
                        // 刷新该设备的壁纸/在线状态预览
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        let _ = cmd_tx.send(EngineCommand::RequestDesktopPreview {
                            target_ip: ip_clean,
                        });
                    }
                }
                Err(e) => {
                    lock_unpoisoned(&state).toast =
                        Some((format!("断开「{target_name}」上的远控失败: {e:#}"), true));
                    (wake)(GuiWake::StateChanged);
                }
            }
        });
    }

    async fn handle_disconnect_local_incoming(&mut self) {
        let local_ip = self.current_mesh_ip();
        let res = disconnect_local_incoming(&self.running_host, &self.config, local_ip.as_deref()).await;
        match res {
            Ok(Some(who)) => {
                self.set_toast(format!("已主动断开「{who}」对本机的远控连接"), false);
                self.reconcile_background_services().await;
            }
            Ok(None) => {
                self.set_toast("本机当前没有正在进行的远控会话", false);
            }
            Err(e) => {
                self.set_toast(format!("断开本机被控会话失败: {e:#}"), true);
            }
        }
    }

    /// 按需拉取目标设备桌面缩略图（纯后台任务，不影响会话状态机；同一 IP 在途期间直接忽略重复请求）
    fn request_desktop_preview(&mut self, target_ip: String) {
        let ip_clean = target_ip.trim().to_string();
        let Ok(parsed_ip) = ip_clean.parse::<IpAddr>() else {
            return;
        };
        let publish_now = |update: super::DesktopPreviewUpdate| {
            self.previews.publish(update);
            (self.wake)(GuiWake::DesktopPreview);
        };
        if !self.config.has_network_credentials() {
            publish_now(super::DesktopPreviewUpdate::failure(
                &ip_clean,
                "error",
                "尚未配置私人网络",
            ));
            return;
        }
        if self.current_mesh_ip().is_none() {
            publish_now(super::DesktopPreviewUpdate::failure(
                &ip_clean,
                "unreachable",
                "本机组网尚未就绪",
            ));
            return;
        }
        if !self.previews.try_begin(&ip_clean) {
            return;
        }
        fire_udp_wake_probe(parsed_ip);
        let target_addr = SocketAddr::new(parsed_ip, self.config.desktop_port);
        let network_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            "",
        );
        let expected_fingerprint = self
            .config
            .find_saved_peer(&ip_clean)
            .and_then(|p| p.cert_fingerprint.clone());
        let hub = self.previews.clone();
        let wake = self.wake.clone();
        self.bg_tasks.spawn(async move {
            super::preview::run_preview_task(
                &hub,
                ip_clean,
                target_addr,
                network_token,
                expected_fingerprint,
            )
            .await;
            (wake)(GuiWake::DesktopPreview);
        });
    }

    async fn connect_assistance(&mut self, code: String) {
        let code: String = code
            .chars()
            .filter(|ch| !matches!(ch, ' ' | '-'))
            .collect();
        if !my_remote_proto::assistance::valid_code(&code) {
            self.set_toast("请输入 8 位数字远控码", true);
            return;
        }
        let endpoint = self.config.assistance_endpoint().to_owned();
        if endpoint.is_empty() {
            self.set_toast("请先在设置里填写临时协助服务器", true);
            return;
        }
        self.cancel_pending_dial().await;
        let name = String::from("临时协助");
        let target = String::from("协助中继");
        self.start_viewer_task(
            ViewerRequest::Assistance { endpoint, code },
            name,
            target,
            false,
            "正在匹配远控码并等待对方确认…",
            ConnectStage::AssistanceWaiting,
        );
    }

    fn start_share(&mut self, kind: ShareKind) {
        match kind {
            ShareKind::RelayAssistance => {
                if !cfg!(any(windows, target_os = "macos")) {
                    self.set_toast("临时协助的被控端支持 Windows 和 macOS", true);
                    return;
                }
            }
            ShareKind::LanPairing => {
                if !self.config.allow_incoming {
                    self.set_toast("开启「允许被控」后可生成局域网配对码", true);
                    return;
                }
            }
            ShareKind::LanExtendedDisplay => {
                #[cfg(windows)]
                if !win_vdd::query_driver_status().is_ready() {
                    self.set_toast(
                        "请先点击「一键安装虚拟显示器驱动」，安装完成后即可把手机变成电脑副屏",
                        true,
                    );
                    return;
                }
            }
        }
        if self
            .active_share
            .as_ref()
            .is_some_and(|share| !share.task.is_finished())
        {
            return;
        }
        let endpoint = self.config.assistance_endpoint().to_owned();
        if matches!(kind, ShareKind::RelayAssistance) && endpoint.is_empty() {
            self.set_toast("请先在设置里填写临时协助服务器", true);
            return;
        }

        let (stop, stop_rx) = watch::channel(false);
        let (allow, allow_rx) = mpsc::channel(1);
        let state = self.state.clone();
        let wake = self.wake.clone();
        {
            let mut snap = lock_unpoisoned(&state);
            snap.share_status = ShareStatus::Opening;
            snap.toast = None;
        }
        self.notify(GuiWake::StateChanged);
        let task = tokio::spawn(async move {
            let state_for_update = state.clone();
            let wake_for_update = wake.clone();
            let update = Arc::new(move |status| {
                lock_unpoisoned(&state_for_update).share_status = status;
                (wake_for_update)(GuiWake::StateChanged);
            });
            let result = match kind {
                ShareKind::LanPairing => assistance::share_lan(stop_rx, update).await,
                ShareKind::LanExtendedDisplay => {
                    assistance::share_lan_extended_display(stop_rx, update).await
                }
                ShareKind::RelayAssistance => {
                    assistance::share(&endpoint, stop_rx, allow_rx, update).await
                }
            };
            {
                let mut snap = lock_unpoisoned(&state);
                snap.share_status = ShareStatus::Idle;
                if let Err(err) = result {
                    let mode = match kind {
                        ShareKind::LanPairing => "局域网配对",
                        ShareKind::LanExtendedDisplay => "手机无线副屏",
                        ShareKind::RelayAssistance => "临时协助",
                    };
                    snap.toast = Some((format!("{mode}结束: {err:#}"), true));
                }
            }
            (wake)(GuiWake::StateChanged);
        });
        self.active_share = Some(ActiveShare { stop, allow, task });
    }

    fn ensure_mobile(&mut self) -> anyhow::Result<&MobileHost> {
        anyhow::ensure!(self.config.allow_incoming, "请先开启「允许被控」");
        if self.mobile.is_none() {
            let state = self.state.clone();
            let wake = self.wake.clone();
            let update = Arc::new(move |mobile| {
                lock_unpoisoned(&state).mobile = mobile;
                wake(GuiWake::StateChanged);
            });
            self.mobile = Some(MobileHost::start(self.config.mobile_relay_endpoint(), update)?);
        }
        self.mobile.as_ref().context("手机远控未启动")
    }

    fn restore_mobile(&mut self) {
        if self.config.allow_incoming && MobileHost::has_store() {
            if let Err(error) = self.ensure_mobile() {
                self.set_toast(format!("手机远控恢复失败: {error:#}"), true);
            }
        }
    }

    async fn stop_mobile(&mut self) {
        if let Some(host) = self.mobile.take() {
            host.stop().await;
            lock_unpoisoned(&self.state).mobile = Default::default();
            self.notify(GuiWake::StateChanged);
        }
    }

    async fn stop_assistance(&mut self) {
        if let Some(active) = self.active_share.take() {
            let _ = active.stop.send(true);
            let _ = active.task.await;
        }
    }

    fn start_viewer_task(
        &mut self,
        request: ViewerRequest,
        target_name: String,
        target_ip_clean: String,
        view_only: bool,
        initial_stage: &str,
        initial_stage_kind: ConnectStage,
    ) {
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        let session_id = self.next_session_id;
        let is_assisted = matches!(request, ViewerRequest::Assistance { .. });

        {
            let mut st = lock_unpoisoned(&self.state);
            st.toast = None;
            st.pending_connect = Some(PendingConnectStatus::Connecting {
                session_id,
                target_name: target_name.clone(),
                target_ip: target_ip_clean.clone(),
                stage: initial_stage.to_string(),
                stage_kind: initial_stage_kind,
                assisted: is_assisted,
            });
        }
        self.notify(GuiWake::StateChanged);

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let cancel_for_relay = cancel_tx.clone();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let (display_tx, display_rx) = mpsc::unbounded_channel();
        let (audio_tx, audio_cmd_rx) = mpsc::unbounded_channel();

        let handles = Arc::new(SessionHandles::new());
        write_unpoisoned(&self.session_handles).insert(session_id, Arc::clone(&handles));

        let state = self.state.clone();
        let handles_map = self.session_handles.clone();
        let focused_slot = self.focused_session.clone();
        let wake = self.wake.clone();
        let peer_modes = self.latest_peer_modes.clone();
        let engine_cmd_tx = self.cmd_tx.clone();
        let ctrl_cmd_tx_for_task = ctrl_cmd_tx.clone();

        let (saved_access_pw, saved_force_takeover) = match &request {
            ViewerRequest::Mesh {
                access_password,
                force_takeover,
                ..
            } => (access_password.clone(), *force_takeover),
            ViewerRequest::Assistance { .. } => (None, false),
        };

        let task = tokio::spawn(async move {
            let outcome = async {
                let (
                    client,
                    target_addr,
                    auth_token,
                    password_supplied,
                    force_takeover,
                    relay_task,
                    peer_modes,
                ) = match request {
                    ViewerRequest::Mesh {
                        target_addr,
                        network_token,
                        expected_fingerprint,
                        auth_token,
                        password_supplied,
                        force_takeover,
                        wait_service_ip,
                        ..
                    } => {
                        if wait_service_ip {
                            let wait_start = Instant::now();
                            let mut got_ip = false;
                            while wait_start.elapsed() < Duration::from_secs(10) {
                                if *cancel_rx.borrow() {
                                    return Ok(SessionEnd::ClosedByUser);
                                }
                                let ready = tokio::task::spawn_blocking(|| {
                                    if let Some(svc) = ServiceLiveStatus::load_fresh(12) {
                                        if svc.virtual_ipv4.is_some() {
                                            return Ok(true);
                                        }
                                        if let Some(err) = svc.last_error {
                                            return Err(anyhow!("系统服务组网异常: {err}"));
                                        }
                                    }
                                    Ok(detect_external_easytier_ip().is_some())
                                })
                                .await
                                .unwrap_or(Ok(false))?;
                                if ready {
                                    got_ip = true;
                                    break;
                                }
                                tokio::select! {
                                    _ = cancel_rx.changed() => {
                                        if *cancel_rx.borrow() {
                                            return Ok(SessionEnd::ClosedByUser);
                                        }
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                                }
                            }
                            if !got_ip {
                                return Err(anyhow!(
                                    "系统守护服务暂未分配到虚拟 IP，请检查「设置 → 系统服务」与网络配置"
                                ));
                            }
                            fire_udp_wake_probe(target_addr.ip());
                        }
                        (
                            Arc::new(QuicViewerClient::new_mesh_verified(
                                &network_token,
                                expected_fingerprint.as_deref(),
                            )?),
                            target_addr,
                            auth_token,
                            password_supplied,
                            force_takeover,
                            None,
                            peer_modes,
                        )
                    }
                    ViewerRequest::Assistance { endpoint, code } => {
                        let (relay, fingerprint, token) = tokio::select! {
                            biased;
                            _ = cancel_rx.changed() => return Ok(SessionEnd::ClosedByUser),
                            result = my_remote_net::assistance::request(&endpoint, code, local_hostname()) => result?,
                        };
                        let client = Arc::new(QuicViewerClient::new_pinned(&fingerprint)?);
                        let client_addr =
                            SocketAddr::from(([127, 0, 0, 1], client.local_addr()?.port()));
                        let bridge = my_remote_net::assistance::bind_bridge(client_addr).await?;
                        let bridge_addr = bridge.local_addr()?;
                        let relay_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                            async move {
                                if let Err(error) = relay.forward(bridge).await {
                                    tracing::debug!("临时协助中继断开: {error:#}");
                                }
                                let _ = cancel_for_relay.send(true);
                            },
                        ));
                        let link = LinkMode::CloudRelay { endpoint };
                        let modes = HashMap::from([(target_ip_clean.clone(), link)]);
                        (
                            client,
                            bridge_addr,
                            token,
                            false,
                            false,
                            Some(relay_task),
                            Arc::new(Mutex::new(modes)),
                        )
                    }
                };
                run_viewer_session_task(ViewerSessionParams {
                    session_id,
                    target_name: target_name.clone(),
                    target_ip: target_ip_clean.clone(),
                    target_addr,
                    client,
                    auth_token,
                    password_supplied,
                    force_takeover,
                    view_only,
                    assisted: relay_task.is_some(),
                    cancel_rx,
                    ctrl_cmd_tx: ctrl_cmd_tx_for_task,
                    ctrl_cmd_rx,
                    display_rx,
                    audio_cmd_rx,
                    state: state.clone(),
                    handles: Arc::clone(&handles),
                    wake: wake.clone(),
                    peer_modes,
                    engine_cmd_tx: Some(engine_cmd_tx),
                })
                .await
            }
            .await;

            // 清理本会话专属句柄与快照条目（完全不影响其他并发远控主机）
            handles.input_gate.set_disconnected();
            *write_unpoisoned(&handles.input_tx) = None;
            let old_clip = lock_unpoisoned(&handles.clipboard_sync).take();
            if let Some(clip) = old_clip {
                clip.shutdown_and_join().await;
            }
            write_unpoisoned(&handles_map).remove(&session_id);
            {
                let mut foc = write_unpoisoned(&focused_slot);
                if foc.as_ref().is_some_and(|(id, _)| *id == session_id) {
                    *foc = None;
                }
            }

            {
                let mut st = lock_unpoisoned(&state);
                st.sessions.retain(|s| s.session_id != session_id);
                let is_my_pending = matches!(
                    st.pending_connect,
                    Some(PendingConnectStatus::Connecting { session_id: sid, .. }) if sid == session_id
                );

                match outcome {
                    Ok(SessionEnd::ClosedByUser) => {
                        if is_my_pending {
                            st.pending_connect = None;
                        }
                    }
                    Ok(SessionEnd::Kicked { by_client, reason }) => {
                        if is_my_pending {
                            st.pending_connect = None;
                        }
                        tracing::info!(
                            "会话 {} ({target_name}) 被「{by_client}」断开: {reason}",
                            session_id
                        );
                        st.toast = Some((format!("已从「{target_name}」断开：{reason}"), false));
                    }
                    Ok(SessionEnd::NeedPassword { wrong }) => {
                        st.pending_connect = Some(PendingConnectStatus::NeedPassword {
                            target_name,
                            target_ip: target_ip_clean,
                            view_only,
                            force_takeover: saved_force_takeover,
                            error: if wrong {
                                Some("访问密码错误，请重新输入".to_string())
                            } else {
                                None
                            },
                        });
                    }
                    Ok(SessionEnd::HostBusy { occupied_by }) => {
                        st.pending_connect = Some(PendingConnectStatus::HostBusy {
                            target_name,
                            target_ip: target_ip_clean,
                            view_only,
                            occupied_by,
                            access_password: saved_access_pw,
                        });
                    }
                    Err(e) => {
                        let err_msg = format!("{e:#}");
                        if !is_assisted
                            && err_msg.contains(
                                my_remote_net::quic_transport::MESH_CERT_FINGERPRINT_CHANGED_MARKER,
                            )
                        {
                            st.pending_connect = Some(PendingConnectStatus::CertChanged {
                                target_name,
                                target_ip: target_ip_clean,
                                view_only,
                            });
                            st.toast = None;
                        } else {
                            if is_my_pending {
                                st.pending_connect = None;
                            }
                            st.toast = Some((format!("「{target_name}」连接中断: {err_msg}"), true));
                        }
                    }
                }
            }
            (wake)(GuiWake::StateChanged);
        });

        self.pending_dial_id = Some(session_id);
        self.sessions.insert(
            session_id,
            ActiveSessionTask {
                session_id,
                cancel_tx,
                ctrl_tx: ctrl_cmd_tx,
                display_tx,
                audio_tx,
                task,
            },
        );
    }

    async fn cancel_pending_dial(&mut self) {
        if let Some(pid) = self.pending_dial_id.take() {
            // 仅当该会话尚未进入 `state.sessions`（即仍在拨号中）时才取消
            let already_connected = lock_unpoisoned(&self.state).session(pid).is_some();
            if !already_connected {
                self.disconnect_session(pid).await;
            }
        }
        let mut st = lock_unpoisoned(&self.state);
        if matches!(
            st.pending_connect,
            Some(PendingConnectStatus::Connecting { .. })
        ) {
            st.pending_connect = None;
        }
        drop(st);
        self.notify(GuiWake::StateChanged);
    }

    async fn disconnect_session(&mut self, session_id: SessionId) {
        if self.pending_dial_id == Some(session_id) {
            self.pending_dial_id = None;
        }
        if let Some(mut sess) = self.sessions.remove(&session_id) {
            let _ = sess.cancel_tx.send(true);
            if timeout(Duration::from_secs(2), &mut sess.task)
                .await
                .is_err()
            {
                sess.task.abort();
                let _ = sess.task.await;
            }
        }
        let removed_handles = write_unpoisoned(&self.session_handles).remove(&session_id);
        if let Some(handles) = removed_handles {
            handles.input_gate.set_disconnected();
            *write_unpoisoned(&handles.input_tx) = None;
            let old_clip = lock_unpoisoned(&handles.clipboard_sync).take();
            if let Some(clip) = old_clip {
                clip.shutdown_and_join().await;
            }
        }
        {
            let mut foc = write_unpoisoned(&self.focused_session);
            if foc.as_ref().is_some_and(|(id, _)| *id == session_id) {
                *foc = None;
            }
        }
        {
            let mut st = lock_unpoisoned(&self.state);
            st.sessions.retain(|s| s.session_id != session_id);
            if matches!(
                st.pending_connect,
                Some(PendingConnectStatus::Connecting { session_id: sid, .. }) if sid == session_id
            ) {
                st.pending_connect = None;
            }
        }
        self.notify(GuiWake::StateChanged);
    }

    async fn disconnect_all_sessions(&mut self) {
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for id in ids {
            self.disconnect_session(id).await;
        }
        lock_unpoisoned(&self.state).pending_connect = None;
        self.notify(GuiWake::StateChanged);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn engine_loop(
    config: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    session_handles: Arc<RwLock<HashMap<SessionId, Arc<SessionHandles>>>>,
    focused_session: Arc<RwLock<Option<(SessionId, Arc<SessionHandles>)>>>,
    previews: Arc<super::PreviewHub>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    let mut rt = EngineRuntime {
        config,
        cmd_tx: cmd_tx.clone(),
        state,
        session_handles,
        focused_session,
        previews,
        wake,
        running_host: None,
        active_share: None,
        mobile: None,
        sessions: HashMap::new(),
        pending_dial_id: None,
        next_session_id: 0,
        latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
        last_host_bind_attempt: Instant::now() - Duration::from_secs(10),
        synced_user_creds_to_svc: false,
        service_op_busy: Arc::new(AtomicBool::new(false)),
        bg_tasks: TaskTracker::new(),
    };

    rt.bg_tasks.spawn_blocking(|| {
        let root = crate::clipboard::resolve_staging_root_dir();
        crate::clipboard::cleanup_stale_staging_dirs(&root);
    });

    rt.reconcile_background_services().await;

    rt.restore_mobile();

    if rt.config.auto_check_updates
        && updater::effective_github_repo(&rt.config.update_repo).is_some()
    {
        let auto_cmd_tx = cmd_tx.clone();
        rt.bg_tasks.spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = auto_cmd_tx.send(EngineCommand::CheckForUpdates { manual: false });
        });
    }

    let mut ticker = tokio::time::interval(Duration::from_millis(1500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fast_connect_ticker = tokio::time::interval(Duration::from_millis(200));
    fast_connect_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        rt.reap_finished_sessions();
        let connecting_now = rt.is_connecting();
        tokio::select! {
            _ = ticker.tick() => {
                rt.reconcile_background_services().await;
            }
            _ = fast_connect_ticker.tick(), if connecting_now => {
                rt.refresh_peer_modes_fast().await;
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    EngineCommand::ApplyConfigDraft { draft, silent } => {
                        let prev_allow_incoming = rt.config.allow_incoming;
                        let prev_mobile_endpoint = rt.config.mobile_relay_endpoint().to_owned();
                        peer_store::apply_config_draft(&mut rt.config, &draft);
                        if prev_allow_incoming && !rt.config.allow_incoming {
                            rt.stop_assistance().await;
                        }
                        if !rt.config.allow_incoming || prev_mobile_endpoint != rt.config.mobile_relay_endpoint() {
                            rt.stop_mobile().await;
                        }
                        if let Err(e) = rt.config.save() {
                            rt.set_toast(format!("保存配置失败: {e:#}"), true);
                        } else {
                            rt.config.sync_to_service_config_if_present();
                            lock_unpoisoned(&rt.state).config = rt.config.clone();
                            if silent {
                                rt.notify(GuiWake::StateChanged);
                            } else {
                                rt.set_toast("配置已保存并同步到系统服务", false);
                            }
                        }
                        rt.restore_mobile();
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::ToggleAlwaysOnMesh(enabled) => {
                        rt.config.always_on_mesh = enabled;
                        let _ = rt.config.save();
                        rt.config.sync_to_service_config_if_present();
                        lock_unpoisoned(&rt.state).config = rt.config.clone();
                        let active = tokio::task::spawn_blocking(|| service::query_service_state().is_active())
                            .await
                            .unwrap_or(false);
                        if active {
                            rt.set_toast(
                                if enabled {
                                    "已同步系统服务切为后台常驻组网模式"
                                } else {
                                    "已同步系统服务切回按需打洞待机模式"
                                },
                                false,
                            );
                        } else if rt.config.has_network_credentials() {
                            rt.set_toast("配置已保存，请启动系统守护服务以应用私人网络设置", true);
                        } else {
                            rt.set_toast("配置已保存", false);
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::ToggleAllowIncoming(enabled) => {
                        if !enabled {
                            rt.stop_assistance().await;
                        }
                        rt.config.allow_incoming = enabled;
                        if enabled {
                            rt.restore_mobile();
                        } else {
                            rt.stop_mobile().await;
                        }
                        let _ = rt.config.save();
                        rt.config.sync_to_service_config_if_present();
                        lock_unpoisoned(&rt.state).config = rt.config.clone();
                        let active = tokio::task::spawn_blocking(|| service::query_service_state().is_active())
                            .await
                            .unwrap_or(false);
                        if active {
                            if service::service_manages_desktop_host() {
                                rt.set_toast(
                                    if enabled {
                                        "已同步系统服务开启允许被控（支持锁屏/UAC）"
                                    } else {
                                        "已同步系统服务暂停被控监听"
                                    },
                                    false,
                                );
                            } else if enabled {
                                reconcile_host_service(
                                    &rt.config,
                                    &mut rt.running_host,
                                    &mut rt.last_host_bind_attempt,
                                    &rt.state,
                                    &rt.wake,
                                )
                                .await;
                                rt.set_toast("已开启允许被控监听", false);
                            } else {
                                rt.stop_host().await;
                                rt.set_toast("已关闭被控监听", false);
                            }
                        } else {
                            if !enabled {
                                rt.stop_host().await;
                            }
                            rt.set_toast("配置已保存，请先启动系统守护服务以生效", true);
                        }
                    }
                    EngineCommand::RunQuickDoctor => {
                        let peers = if rt.config.bootstrap_peers.is_empty() {
                            vec!["tcp://dreamlife.indevs.in:11010".to_string()]
                        } else {
                            rt.config.bootstrap_peers.clone()
                        };
                        let state_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        rt.bg_tasks.spawn(async move {
                            lock_unpoisoned(&state_c).last_doctor_summary =
                                Some("正在检测物理出口、真实 NAT 与引导节点...".to_string());
                            (wake_c)(GuiWake::StateChanged);
                            let summary = match run_network_doctor(&peers).await {
                                Ok(rep) => {
                                    let nic = rep
                                        .selected_physical_nic
                                        .as_ref()
                                        .map(|n| format!("{} ({})", n.name, n.ipv4))
                                        .unwrap_or_else(|| "未识别".to_string());
                                    let nat = rep
                                        .stun_report
                                        .as_ref()
                                        .map(|s| format!("{:?}", s.nat_type))
                                        .unwrap_or_else(|| "未知".to_string());
                                    let ok_nodes = rep
                                        .bootstrap_nodes
                                        .iter()
                                        .filter(|n| n.reachable)
                                        .count();
                                    let min_rtt = rep
                                        .bootstrap_nodes
                                        .iter()
                                        .filter_map(|n| n.rtt_ms)
                                        .fold(f64::INFINITY, f64::min);
                                    let rtt_str = if min_rtt.is_finite() {
                                        format!("{min_rtt:.1}ms")
                                    } else {
                                        "-".to_string()
                                    };
                                    format!(
                                        "物理出口: {nic}  |  真实 NAT: {nat}  |  引导节点: {ok_nodes} 可用 (最快 {rtt_str})"
                                    )
                                }
                                Err(e) => format!("网络诊断失败: {e:#}"),
                            };
                            lock_unpoisoned(&state_c).last_doctor_summary = Some(summary);
                            (wake_c)(GuiWake::StateChanged);
                        });
                    }
                    EngineCommand::ConnectPeer {
                        target_name,
                        target_ip,
                        view_only,
                        access_password,
                        force_takeover,
                    } => {
                        rt.handle_connect_peer(
                            target_name,
                            target_ip,
                            view_only,
                            access_password,
                            force_takeover,
                        )
                        .await;
                    }
                    EngineCommand::DisconnectRemoteController {
                        target_name,
                        target_ip,
                        access_password,
                    } => {
                        rt.handle_disconnect_remote_controller(
                            target_name,
                            target_ip,
                            access_password,
                        );
                    }
                    EngineCommand::DisconnectLocalIncoming => {
                        rt.handle_disconnect_local_incoming().await;
                    }
                    EngineCommand::StartAssistance => rt.start_share(ShareKind::RelayAssistance),
                    EngineCommand::StartLanPairing => rt.start_share(ShareKind::LanPairing),
                    EngineCommand::StartLanExtendedDisplay => {
                        rt.start_share(ShareKind::LanExtendedDisplay)
                    }
                    EngineCommand::AllowAssistance => {
                        if matches!(
                            lock_unpoisoned(&rt.state).share_status,
                            ShareStatus::Request { .. }
                        ) {
                            if let Some(active) = &rt.active_share {
                                let _ = active.allow.try_send(());
                            }
                        }
                    }
                    EngineCommand::StopAssistance => rt.stop_assistance().await,
                    EngineCommand::StartMobilePairing => {
                        if let Err(error) = rt.ensure_mobile().and_then(MobileHost::pair) {
                            rt.set_toast(format!("生成手机远控码失败: {error:#}"), true);
                        }
                    }
                    EngineCommand::ApproveMobile => {
                        if let Some(host) = &rt.mobile {
                            if let Err(error) = host.approve() {
                                rt.set_toast(format!("绑定手机失败: {error:#}"), true);
                            }
                        }
                    }
                    EngineCommand::CancelMobile => {
                        if let Some(host) = &rt.mobile {
                            host.cancel();
                        }
                    }
                    EngineCommand::RevokeMobile { id } => {
                        if let Some(host) = &rt.mobile {
                            if let Err(error) = host.revoke(&id) {
                                rt.set_toast(format!("解除手机绑定失败: {error:#}"), true);
                            }
                        }
                    }
                    EngineCommand::ConnectAssistance(code) => rt.connect_assistance(code).await,
                    EngineCommand::SetViewOnly {
                        session_id,
                        view_only: vo,
                    } => {
                        if let Some(info) = lock_unpoisoned(&rt.state).session_mut(session_id) {
                            info.view_only = vo;
                        }
                        if let Some(h) = super::read_unpoisoned(&rt.session_handles).get(&session_id) {
                            h.input_gate.set_view_only(vo);
                            if let Some(cb) = lock_unpoisoned(&h.clipboard_sync).as_ref() {
                                cb.set_outbound_enabled(!vo);
                            }
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetColorMode { session_id, mode } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetColorMode(mode));
                        }
                        let mut active_mesh_ip = None;
                        if let Some(info) = lock_unpoisoned(&rt.state).session_mut(session_id) {
                            info.color_mode = mode;
                            info.codec_label = match mode {
                                ColorMode::BuildToLossless444 => "H.264 硬解 + 4:4:4".to_string(),
                                ColorMode::Yuv444 => "BGRA 4:4:4 无损".to_string(),
                                ColorMode::Yuv420 => "H.264 极速 4:2:0".to_string(),
                            };
                            if !info.assisted {
                                active_mesh_ip = Some(info.host_ip.clone());
                            }
                        }
                        if let Some(ip) = active_mesh_ip {
                            peer_store::persist_color_mode(&mut rt.config, &rt.state, &ip, mode);
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetStreamQuality {
                        session_id,
                        display_id,
                        bitrate_mbps,
                        max_fps,
                    } => {
                        let Some(session) = rt.sessions.get(&session_id) else {
                            continue;
                        };
                        let mut state = lock_unpoisoned(&rt.state);
                        let Some(info) = state.session_mut(session_id) else {
                            continue;
                        };
                        let Some(qualities) = &mut info.stream_qualities else {
                            continue;
                        };
                        if display_id != 1
                            && !info
                                .display_streams
                                .get(&display_id)
                                .is_some_and(|s| s.frames.is_ok())
                        {
                            continue;
                        }
                        let current = qualities.get(&display_id).copied().unwrap_or_default();
                        let quality = StreamQuality {
                            bitrate_mbps: bitrate_mbps.unwrap_or(current.bitrate_mbps),
                            max_fps: max_fps.unwrap_or(current.max_fps),
                        };
                        let message = ControlMsg::SetStreamQuality {
                            display_id,
                            quality,
                        };
                        if quality == current
                            || !quality.is_supported()
                            || session.ctrl_tx.send(message).is_err()
                        {
                            continue;
                        }
                        qualities.insert(display_id, quality);
                        let peer_ip = (!info.assisted).then(|| info.host_ip.clone());
                        drop(state);
                        if let Some(ip) = peer_ip.as_deref() {
                            if let Err(error) = peer_store::persist_stream_quality(
                                &mut rt.config,
                                &rt.state,
                                ip,
                                display_id,
                                quality,
                            ) {
                                rt.set_toast(format!("保存串流设置失败: {error:#}"), true);
                                continue;
                            }
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetRemoteDisplayOpen {
                        session_id,
                        display_id,
                        request_id,
                    } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.display_tx.send((display_id, request_id));
                        }
                    }
                    EngineCommand::SetRemoteDisplayConfig {
                        session_id,
                        width,
                        height,
                        scale_percent,
                        restore_on_disconnect,
                        drag_wireframe,
                    } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetDisplayConfig {
                                width,
                                height,
                                scale_percent,
                                restore_on_disconnect,
                                drag_wireframe,
                            });
                        }
                        if restore_on_disconnect.is_some() || drag_wireframe.is_some() {
                            let mesh_ip = lock_unpoisoned(&rt.state)
                                .session(session_id)
                                .filter(|info| !info.assisted)
                                .map(|info| info.host_ip.clone());
                            if let Some(ip) = mesh_ip {
                                peer_store::persist_display_prefs(
                                    &mut rt.config,
                                    &rt.state,
                                    &ip,
                                    restore_on_disconnect,
                                    drag_wireframe,
                                );
                            }
                        }
                    }
                    EngineCommand::RestoreRemoteDisplay(session_id) => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.ctrl_tx.send(ControlMsg::RestoreOriginalDisplay);
                        }
                    }
                    EngineCommand::VirtualDisplayCommand { session_id, action } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let supports_sec = lock_unpoisoned(&rt.state)
                                .session(session_id)
                                .is_some_and(|info| info.supports_secondary_resolution);
                            let wire_action = match action {
                                VirtualDisplayAction::AddExtendedDisplayWithSize { .. }
                                    if !supports_sec =>
                                {
                                    VirtualDisplayAction::AddExtendedDisplay
                                }
                                other => other,
                            };
                            let _ = sess
                                .ctrl_tx
                                .send(ControlMsg::VirtualDisplayCommand(wire_action));
                        }
                    }
                    EngineCommand::SetAutoExclusiveVirtualDisplay {
                        session_id,
                        enabled,
                        width,
                        height,
                    } => {
                        let peer_info = {
                            let mut st = lock_unpoisoned(&rt.state);
                            if let Some(info) = st.session_mut(session_id) {
                                if !info.assisted && !info.view_only {
                                    info.auto_exclusive_virtual_display = enabled;
                                    let should_enable_now = enabled
                                        && info.virtual_display_state.as_ref().is_some_and(|v| {
                                            v.supported
                                                && v.driver_ready
                                                && !v.driver_installing
                                                && (v.mode == VirtualDisplayMode::Off
                                                    || (v.mode == VirtualDisplayMode::AutoFallback
                                                        && width
                                                            .zip(height)
                                                            .is_some_and(|sz| sz != info.desktop_size)))
                                        });
                                    Some((
                                        info.host_ip.clone(),
                                        info.host_name.clone(),
                                        info.host_os,
                                        should_enable_now,
                                    ))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some((ip, host_name, host_os, should_enable_now)) = peer_info {
                            peer_store::persist_auto_exclusive_vdd(
                                &mut rt.config,
                                &rt.state,
                                &ip,
                                &host_name,
                                host_os,
                                enabled,
                            );
                            rt.notify(GuiWake::StateChanged);
                            if should_enable_now {
                                if let Some(sess) = rt.sessions.get(&session_id) {
                                    let _ = sess.ctrl_tx.send(ControlMsg::VirtualDisplayCommand(
                                        VirtualDisplayAction::EnableExclusive { width, height },
                                    ));
                                }
                            }
                        }
                    }
                    EngineCommand::SetSecondaryDisplayResolution {
                        session_id,
                        display_id,
                        width,
                        height,
                    } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let supports_sec = lock_unpoisoned(&rt.state)
                                .session(session_id)
                                .is_some_and(|info| info.supports_secondary_resolution);
                            if supports_sec && display_id >= 2 {
                                let _ = sess.ctrl_tx.send(ControlMsg::SetMonitorResolution {
                                    display_id,
                                    width,
                                    height,
                                });
                            }
                        }
                    }
                    EngineCommand::SendSecureAttentionSequence(session_id) => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess
                                .ctrl_tx
                                .send(ControlMsg::SendSecureAttentionSequence);
                        }
                    }
                    EngineCommand::SetRemotePrivacyConfig {
                        session_id,
                        privacy_curtain,
                        auto_lock_on_disconnect,
                    } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetPrivacyConfig {
                                privacy_curtain,
                                auto_lock_on_disconnect,
                            });
                        }
                        let mesh_ip = lock_unpoisoned(&rt.state)
                            .session(session_id)
                            .filter(|info| !info.assisted)
                            .map(|info| info.host_ip.clone());
                        if let Some(ip) = mesh_ip {
                            peer_store::persist_privacy_prefs(
                                &mut rt.config,
                                &rt.state,
                                &ip,
                                privacy_curtain,
                                auto_lock_on_disconnect,
                            );
                        }
                    }
                    EngineCommand::SetSessionAudio {
                        session_id,
                        remote_speaker_enabled,
                        mute_host_speaker,
                        local_speaker_muted,
                        speaker_volume,
                        local_output_device_id,
                        mic_enabled,
                        mic_muted,
                        mic_gain,
                        local_input_device_id,
                        host_mic_device_id,
                    } => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            // 远端被控音频设置（扬声器采集开关 / 被控端静音 / 虚拟麦接收开关与目标设备）
                            if remote_speaker_enabled.is_some()
                                || mute_host_speaker.is_some()
                                || mic_enabled.is_some()
                                || host_mic_device_id.is_some()
                            {
                                let _ = sess.ctrl_tx.send(ControlMsg::SetAudioConfig(
                                    RemoteAudioConfig {
                                        speaker_enabled: remote_speaker_enabled,
                                        mute_host_speaker,
                                        mic_enabled,
                                        host_mic_target_id: host_mic_device_id
                                            .as_ref()
                                            .map(|opt| opt.clone().unwrap_or_default()),
                                    },
                                ));
                            }
                            // 本地主控音频流设置
                            if let Some(m) = local_speaker_muted {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetSpeakerMuted(m));
                            }
                            if let Some(v) = speaker_volume {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetSpeakerVolume(v));
                            }
                            if let Some(dev) = local_output_device_id.clone() {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetOutputDevice(dev));
                            }
                            if let Some(en) = mic_enabled {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetMicEnabled(en));
                            }
                            if let Some(m) = mic_muted {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetMicMuted(m));
                            }
                            if let Some(g) = mic_gain {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetMicGain(g));
                            }
                            if let Some(dev) = local_input_device_id.clone() {
                                let _ = sess.audio_tx.send(ViewerAudioCmd::SetInputDevice(dev));
                            }
                        }

                        let mut mesh_ip = None;
                        {
                            let mut st = lock_unpoisoned(&rt.state);
                            if let Some(info) = st.session_mut(session_id) {
                                if let Some(m) = local_speaker_muted {
                                    info.local_audio.local_speaker_muted = m;
                                }
                                if let Some(v) = speaker_volume {
                                    info.local_audio.speaker_volume = v.min(150);
                                }
                                if let Some(dev) = local_output_device_id {
                                    info.local_audio.output_device_id = dev;
                                }
                                if let Some(en) = mic_enabled {
                                    info.local_audio.mic_enabled = en;
                                }
                                if let Some(m) = mic_muted {
                                    info.local_audio.mic_muted = m;
                                }
                                if let Some(g) = mic_gain {
                                    info.local_audio.mic_gain = g.min(200);
                                }
                                if let Some(dev) = local_input_device_id {
                                    info.local_audio.input_device_id = dev;
                                }
                                if !info.assisted {
                                    mesh_ip = Some(info.host_ip.clone());
                                }
                            }
                        }
                        if let Some(ip) = mesh_ip {
                            if remote_speaker_enabled.is_some()
                                || mute_host_speaker.is_some()
                                || speaker_volume.is_some()
                            {
                                peer_store::persist_audio_prefs(
                                    &mut rt.config,
                                    &rt.state,
                                    &ip,
                                    remote_speaker_enabled,
                                    mute_host_speaker,
                                    speaker_volume,
                                );
                            }
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::InstallHostVirtualMic(session_id) => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let _ = sess.ctrl_tx.send(ControlMsg::InstallVirtualMicDriver);
                        }
                    }
                    EngineCommand::InstallLocalVirtualMic => {
                        let already_busy = lock_unpoisoned(&rt.state).virtual_mic_busy;
                        if !already_busy {
                            {
                                let mut st = lock_unpoisoned(&rt.state);
                                st.virtual_mic_busy = true;
                                st.toast = Some((
                                    "正在下载并安装 VB-Cable 虚拟麦克风驱动（如弹出 UAC 请点「是」）..."
                                        .to_string(),
                                    false,
                                ));
                            }
                            rt.notify(GuiWake::StateChanged);
                            let st_c = rt.state.clone();
                            let wake_c = rt.wake.clone();
                            rt.bg_tasks.spawn(async move {
                                let res =
                                    crate::audio_driver_installer::install_virtual_mic_driver()
                                        .await;
                                let (caps, outs, ins) = tokio::task::spawn_blocking(|| {
                                    (
                                        probe_host_audio_capabilities(),
                                        enumerate_playback_devices(),
                                        enumerate_capture_devices(),
                                    )
                                })
                                .await
                                .unwrap_or_else(|_| {
                                    (
                                        probe_host_audio_capabilities(),
                                        Vec::new(),
                                        Vec::new(),
                                    )
                                });
                                {
                                    let mut st = lock_unpoisoned(&st_c);
                                    st.virtual_mic_busy = false;
                                    st.virtual_mic_ready = caps.virtual_mic_ready;
                                    st.virtual_mic_device_name = caps.virtual_mic_device_name;
                                    st.local_audio_outputs = outs;
                                    st.local_audio_inputs = ins;
                                    match res {
                                        Ok(msg) => st.toast = Some((msg, false)),
                                        Err(e) => {
                                            st.toast = Some((
                                                format!("安装虚拟麦克风驱动失败: {e:#}"),
                                                true,
                                            ))
                                        }
                                    }
                                }
                                (wake_c)(GuiWake::StateChanged);
                            });
                        }
                    }
                    EngineCommand::RefreshLocalAudioDevices => {
                        let st_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        rt.bg_tasks.spawn(async move {
                            let (caps, outs, ins) = tokio::task::spawn_blocking(|| {
                                (
                                    probe_host_audio_capabilities(),
                                    enumerate_playback_devices(),
                                    enumerate_capture_devices(),
                                )
                            })
                            .await
                            .unwrap_or_else(|_| {
                                (probe_host_audio_capabilities(), Vec::new(), Vec::new())
                            });
                            {
                                let mut st = lock_unpoisoned(&st_c);
                                st.virtual_mic_ready = caps.virtual_mic_ready;
                                st.virtual_mic_device_name = caps.virtual_mic_device_name;
                                st.local_audio_outputs = outs;
                                st.local_audio_inputs = ins;
                            }
                            (wake_c)(GuiWake::StateChanged);
                        });
                    }
                    EngineCommand::RememberSessionUiPrefs {
                        host_ip,
                        scale_mode,
                        capture_hotkeys,
                    } => {
                        if peer_store::persist_session_ui_prefs(
                            &mut rt.config,
                            &rt.state,
                            &host_ip,
                            scale_mode,
                            capture_hotkeys,
                        ) {
                            rt.notify(GuiWake::StateChanged);
                        }
                    }
                    EngineCommand::LockAndDisconnectRemote(session_id) => {
                        if let Some(sess) = rt.sessions.get(&session_id) {
                            let target_sid = sess.session_id;
                            let _ = sess.ctrl_tx.send(ControlMsg::EndSessionAndLockNow);
                            let cmd_tx_c = cmd_tx.clone();
                            rt.bg_tasks.spawn(async move {
                                tokio::time::sleep(Duration::from_millis(320)).await;
                                let _ =
                                    cmd_tx_c.send(EngineCommand::CancelSessionIfMatch(target_sid));
                            });
                            rt.set_toast("已通知远端锁定系统屏幕并结束远控", false);
                        }
                    }
                    EngineCommand::CancelSessionIfMatch(sid) => {
                        if rt.sessions.contains_key(&sid) {
                            rt.disconnect_session(sid).await;
                        }
                    }
                    EngineCommand::DisconnectSession(sid) => {
                        rt.disconnect_session(sid).await;
                    }
                    EngineCommand::DisconnectAllSessions => {
                        rt.disconnect_all_sessions().await;
                    }
                    EngineCommand::CancelPendingConnect => {
                        rt.cancel_pending_dial().await;
                    }
                    EngineCommand::InstallWindowsService => {
                        if rt.service_op_busy.swap(true, Ordering::AcqRel) {
                            continue;
                        }
                        rt.stop_host().await;
                        let cfg_clone = rt.config.clone();
                        let busy_flag = rt.service_op_busy.clone();
                        let cmd_tx_c = cmd_tx.clone();
                        rt.bg_tasks.spawn(async move {
                            let res = tokio::task::spawn_blocking(move || {
                                service::install_and_start_service(&cfg_clone)
                            })
                            .await;
                            busy_flag.store(false, Ordering::Release);
                            let (installed_ok, toast) = match res {
                                Ok(Ok(())) => (
                                    Some(true),
                                    (
                                        format!(
                                            "{}已安装并启动！虚拟组网现由系统后台服务自动守护",
                                            service::platform_service_label()
                                        ),
                                        false,
                                    ),
                                ),
                                Ok(Err(e)) => (None, (format!("安装系统服务失败: {e:#}"), true)),
                                Err(e) => (None, (format!("安装系统服务任务异常: {e}"), true)),
                            };
                            let _ = cmd_tx_c.send(EngineCommand::ServiceOpFinished {
                                installed_ok,
                                toast,
                            });
                        });
                    }
                    EngineCommand::UninstallWindowsService => {
                        if rt.service_op_busy.swap(true, Ordering::AcqRel) {
                            continue;
                        }
                        rt.disconnect_all_sessions().await;
                        rt.stop_host().await;
                        let busy_flag = rt.service_op_busy.clone();
                        let cmd_tx_c = cmd_tx.clone();
                        rt.bg_tasks.spawn(async move {
                            let res =
                                tokio::task::spawn_blocking(service::uninstall_service).await;
                            busy_flag.store(false, Ordering::Release);
                            let (installed_ok, toast) = match res {
                                Ok(Ok(())) => (
                                    Some(false),
                                    (
                                        format!("{}已停止并卸载", service::platform_service_label()),
                                        false,
                                    ),
                                ),
                                Ok(Err(e)) => (None, (format!("卸载系统服务失败: {e:#}"), true)),
                                Err(e) => (None, (format!("卸载系统服务任务异常: {e}"), true)),
                            };
                            let _ = cmd_tx_c.send(EngineCommand::ServiceOpFinished {
                                installed_ok,
                                toast,
                            });
                        });
                    }
                    EngineCommand::ServiceOpFinished {
                        installed_ok,
                        toast,
                    } => {
                        if let Some(synced) = installed_ok {
                            rt.synced_user_creds_to_svc = synced;
                        }
                        rt.set_toast(toast.0, toast.1);
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::SetAutostart(enabled) => {
                        let state_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        rt.bg_tasks.spawn(async move {
                            let res = tokio::task::spawn_blocking(move || {
                                let op = crate::autostart::set_enabled(enabled);
                                let actual = crate::autostart::is_enabled();
                                (op, actual)
                            })
                            .await;
                            match res {
                                Ok((Ok(()), actual)) => {
                                    let mut st = lock_unpoisoned(&state_c);
                                    st.autostart_enabled = actual;
                                    st.toast = Some((
                                        if actual {
                                            "已开启开机自动启动（登录系统后静默驻留托盘）"
                                        } else {
                                            "已关闭开机自动启动"
                                        }
                                        .to_string(),
                                        false,
                                    ));
                                }
                                Ok((Err(e), actual)) => {
                                    let mut st = lock_unpoisoned(&state_c);
                                    st.autostart_enabled = actual;
                                    st.toast = Some((format!("设置开机自动启动失败: {e:#}"), true));
                                }
                                Err(e) => {
                                    lock_unpoisoned(&state_c).toast =
                                        Some((format!("设置开机自动启动任务异常: {e}"), true));
                                }
                            }
                            (wake_c)(GuiWake::StateChanged);
                        });
                    }
                    EngineCommand::InstallVirtualDisplayDriver => {
                        let already_busy = lock_unpoisoned(&rt.state).vdd_busy;
                        if !already_busy {
                            {
                                let mut st = lock_unpoisoned(&rt.state);
                                st.vdd_busy = true;
                                st.toast = Some((
                                    "正在下载验签并安装 Parsec 虚拟显示器驱动（如弹出 UAC 请点「是」）...".to_string(),
                                    false,
                                ));
                            }
                            rt.notify(GuiWake::StateChanged);
                            let st_c = rt.state.clone();
                            let wake_c = rt.wake.clone();
                            rt.bg_tasks.spawn(async move {
                                let res = crate::vdd_installer::install_driver().await;
                                let latest =
                                    tokio::task::spawn_blocking(win_vdd::query_driver_status)
                                        .await
                                        .unwrap_or_else(|_| win_vdd::query_driver_status());
                                {
                                    let mut st = lock_unpoisoned(&st_c);
                                    st.vdd_busy = false;
                                    st.vdd_status = latest;
                                    match res {
                                        Ok(minor) => {
                                            st.toast = Some((
                                                format!(
                                                    "Parsec 虚拟显示器驱动 (v0.{minor}) 已就绪！现已支持关屏自动虚拟屏与手机无线扩展副屏"
                                                ),
                                                false,
                                            ));
                                        }
                                        Err(e) => {
                                            st.toast = Some((
                                                format!("安装虚拟显示器驱动失败: {e:#}"),
                                                true,
                                            ));
                                        }
                                    }
                                }
                                (wake_c)(GuiWake::StateChanged);
                            });
                        }
                    }
                    EngineCommand::UninstallVirtualDisplayDriver => {
                        let already_busy = lock_unpoisoned(&rt.state).vdd_busy;
                        if !already_busy {
                            lock_unpoisoned(&rt.state).vdd_busy = true;
                            rt.notify(GuiWake::StateChanged);
                            let st_c = rt.state.clone();
                            let wake_c = rt.wake.clone();
                            rt.bg_tasks.spawn(async move {
                                let res = crate::vdd_installer::uninstall_driver().await;
                                let latest =
                                    tokio::task::spawn_blocking(win_vdd::query_driver_status)
                                        .await
                                        .unwrap_or_else(|_| win_vdd::query_driver_status());
                                {
                                    let mut st = lock_unpoisoned(&st_c);
                                    st.vdd_busy = false;
                                    st.vdd_status = latest;
                                    match res {
                                        Ok(()) => {
                                            st.toast = Some((
                                                "已卸载 Parsec 虚拟显示器驱动".to_string(),
                                                false,
                                            ));
                                        }
                                        Err(e) => {
                                            st.toast = Some((
                                                format!("卸载虚拟显示器驱动失败: {e:#}"),
                                                true,
                                            ));
                                        }
                                    }
                                }
                                (wake_c)(GuiWake::StateChanged);
                            });
                        }
                    }
                    EngineCommand::CheckForUpdates { manual } => {
                        let busy = matches!(
                            lock_unpoisoned(&rt.state).update_status,
                            UpdateStatus::Checking
                                | UpdateStatus::Downloading { .. }
                                | UpdateStatus::Installing { .. }
                        );
                        if busy {
                            continue;
                        }
                        let Some(repo) = updater::effective_github_repo(&rt.config.update_repo)
                        else {
                            if manual {
                                rt.set_toast(
                                    "尚未配置 GitHub 更新仓库，请先在「设置 -> 软件自动更新」填写 用户名/仓库名",
                                    true,
                                );
                            }
                            continue;
                        };
                        updater_svc::spawn_check_for_updates(
                            &rt.bg_tasks,
                            rt.state.clone(),
                            rt.wake.clone(),
                            repo,
                            rt.config.update_mirror_prefix.clone(),
                            manual,
                        );
                    }
                    EngineCommand::InstallAvailableUpdate => {
                        let available = match lock_unpoisoned(&rt.state).update_status.clone() {
                            UpdateStatus::Available(upd) => Some(upd),
                            _ => None,
                        };
                        let Some(upd) = available else {
                            continue;
                        };
                        if lock_unpoisoned(&rt.state).mobile.active {
                            rt.set_toast("请先结束手机远控再安装更新", true);
                            continue;
                        }
                        if matches!(
                            lock_unpoisoned(&rt.state).share_status,
                            ShareStatus::Connecting
                                | ShareStatus::Active
                                | ShareStatus::ExtDisplayActive { .. }
                        ) {
                            rt.set_toast("请先结束共享或手机副屏再安装更新", true);
                            continue;
                        }
                        rt.stop_assistance().await;
                        if rt.has_live_connected_session() {
                            rt.set_toast("请先断开所有远控会话后再执行更新安装", true);
                            continue;
                        }
                        rt.cancel_pending_dial().await;
                        updater_svc::spawn_install_available_update(
                            &rt.bg_tasks,
                            rt.state.clone(),
                            rt.wake.clone(),
                            upd,
                            rt.config.update_mirror_prefix.clone(),
                        );
                    }
                    EngineCommand::DismissPasswordPrompt => {
                        rt.reap_finished_sessions();
                        let mut st = lock_unpoisoned(&rt.state);
                        if matches!(st.pending_connect, Some(PendingConnectStatus::NeedPassword { .. })) {
                            st.pending_connect = None;
                        }
                        drop(st);
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::DismissHostBusy => {
                        rt.reap_finished_sessions();
                        let mut st = lock_unpoisoned(&rt.state);
                        if matches!(st.pending_connect, Some(PendingConnectStatus::HostBusy { .. })) {
                            st.pending_connect = None;
                        }
                        drop(st);
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::TrustPeerAndReconnect {
                        target_name,
                        target_ip,
                        view_only,
                    } => {
                        peer_store::clear_peer_fingerprint(&mut rt.config, &rt.state, &target_ip);
                        rt.handle_connect_peer(target_name, target_ip, view_only, None, false)
                            .await;
                    }
                    EngineCommand::DismissCertChanged => {
                        rt.reap_finished_sessions();
                        let mut st = lock_unpoisoned(&rt.state);
                        if matches!(st.pending_connect, Some(PendingConnectStatus::CertChanged { .. })) {
                            st.pending_connect = None;
                            drop(st);
                            rt.notify(GuiWake::StateChanged);
                        }
                    }
                    EngineCommand::DismissToast => {
                        lock_unpoisoned(&rt.state).toast = None;
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::RenamePeer(ip, alias) => {
                        let mut next = rt.config.clone();
                        if let Some(peer) = next.find_saved_peer_mut(&ip) {
                            peer.alias = crate::config::display_label(&alias);
                            if let Err(e) = next.save() {
                                rt.set_toast(format!("保存设备备注失败: {e:#}"), true);
                            } else {
                                rt.config = next;
                                lock_unpoisoned(&rt.state).config = rt.config.clone();
                                rt.notify(GuiWake::StateChanged);
                            }
                        } else {
                            rt.set_toast("设备已移除，请刷新后重试", true);
                        }
                    }
                    EngineCommand::RemoveSavedPeer(ip) => {
                        peer_store::remove_saved_peer(&mut rt.config, &rt.state, &ip);
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::RequestDesktopPreview { target_ip } => {
                        rt.request_desktop_preview(target_ip);
                    }
                    EngineCommand::PinMeshPeerFingerprint {
                        virtual_ipv4,
                        fingerprint,
                    } => {
                        peer_store::pin_peer_fingerprint(
                            &mut rt.config,
                            &rt.state,
                            &virtual_ipv4,
                            fingerprint,
                        );
                    }
                    EngineCommand::Shutdown => {
                        rt.stop_mobile().await;
                        rt.stop_assistance().await;
                        rt.disconnect_all_sessions().await;
                        rt.stop_host().await;
                        rt.bg_tasks.close();
                        let _ = timeout(Duration::from_millis(600), rt.bg_tasks.wait()).await;
                        break;
                    }
                }
            }
        }
    }

    let (lock, cvar) = &*shutdown_done;
    *lock_unpoisoned(lock) = true;
    cvar.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::viewer_session::{drive_display_windows, restore_stream_qualities};
    use crate::engine::{ConnectedSessionInfo, InputGateState, InputSender, NetworkTelemetry, ViewerAudioUiState};
    use anyhow::Result;
    use my_remote_media::cursor_capture::ResolvedCursor;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn saved_stream_qualities_are_sent_on_reconnect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.json");
        let mut config = AppConfig::default();
        let peer_ip = "10.126.126.2";
        let other_ip = "10.126.126.3";
        config.upsert_saved_peer("dual-display", peer_ip, "Windows", None);
        config.upsert_saved_peer("other", other_ip, "macOS", None);
        let primary = StreamQuality {
            bitrate_mbps: 14,
            max_fps: 60,
        };
        let secondary = StreamQuality {
            bitrate_mbps: 4,
            max_fps: 15,
        };
        let peer = config.find_saved_peer_mut(peer_ip).unwrap();
        let unsupported = StreamQuality {
            max_fps: 255,
            ..primary
        };
        peer.stream_qualities = HashMap::from([
            (1, primary),
            (2, secondary),
            (3, unsupported),
            (MAX_ADDITIONAL_DISPLAYS as u32 + 2, primary),
        ]);
        config.save_to(&path)?;

        let reloaded = AppConfig::try_load_from(&path).unwrap();
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let qualities =
            restore_stream_qualities(&mut tx, true, reloaded.find_saved_peer(peer_ip)).await?;
        drop(tx);

        let expected = HashMap::from([(1, primary), (2, secondary)]);
        assert_eq!(qualities.as_ref(), Some(&expected));
        let mut sent = HashMap::new();
        for _ in 0..expected.len() {
            match read_framed_msg(&mut rx).await? {
                ControlMsg::SetStreamQuality {
                    display_id,
                    quality,
                } => {
                    sent.insert(display_id, quality);
                }
                message => panic!("unexpected control message: {message:?}"),
            }
        }
        assert_eq!(sent, expected);
        let mut remaining = Vec::new();
        rx.read_to_end(&mut remaining).await?;
        assert!(remaining.is_empty());

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        assert_eq!(
            restore_stream_qualities(&mut tx, true, reloaded.find_saved_peer(other_ip)).await?,
            Some(HashMap::new())
        );
        assert_eq!(
            restore_stream_qualities(&mut tx, false, reloaded.find_saved_peer(peer_ip)).await?,
            None
        );
        drop(tx);
        rx.read_to_end(&mut remaining).await?;
        assert!(remaining.is_empty());
        Ok(())
    }

    fn dummy_runtime() -> EngineRuntime {
        let cfg = AppConfig::default();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        EngineRuntime {
            state: Arc::new(Mutex::new(EngineUiSnapshot::new(cfg.clone()))),
            config: cfg,
            cmd_tx,
            session_handles: Arc::new(RwLock::new(HashMap::new())),
            focused_session: Arc::new(RwLock::new(None)),
            previews: Arc::new(super::super::PreviewHub::default()),
            wake: Arc::new(|_| {}),
            running_host: None,
            active_share: None,
            mobile: None,
            sessions: HashMap::new(),
            pending_dial_id: None,
            next_session_id: 0,
            latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
            last_host_bind_attempt: Instant::now(),
            synced_user_creds_to_svc: false,
            service_op_busy: Arc::new(AtomicBool::new(false)),
            bg_tasks: TaskTracker::new(),
        }
    }

    fn connected_info(session_id: SessionId, ip: &str) -> ConnectedSessionInfo {
        ConnectedSessionInfo {
            session_id,
            host_name: format!("peer-{session_id}"),
            host_ip: ip.to_string(),
            host_os: PlatformOs::Windows,
            desktop_size: (1920, 1080),
            view_only: false,
            assisted: false,
            color_mode: ColorMode::BuildToLossless444,
            codec_label: "H.264 硬解 + 4:4:4".to_string(),
            rtt_ms: 10.0,
            fps: 60.0,
            mbps: 5.0,
            link_mode: LinkMode::P2pDirect,
            telemetry: NetworkTelemetry::default(),
            display_state: None,
            privacy_state: None,
            virtual_display_state: None,
            audio_state: None,
            local_audio: ViewerAudioUiState::default(),
            supports_audio: true,
            auto_exclusive_virtual_display: false,
            supports_secondary_resolution: true,
            monitors: Vec::new(),
            display_streams: HashMap::new(),
            stream_qualities: None,
            remote_cursor: ResolvedCursor::default(),
            clipboard_transfer: None,
            file_transfer: None,
        }
    }

    #[tokio::test]
    async fn reopening_a_display_waits_for_the_host_to_close_the_previous_stream() -> Result<()> {
        timeout(Duration::from_secs(10), async {
            let server =
                my_remote_net::quic_transport::QuicHostServer::bind("127.0.0.1:0".parse()?)?;
            let addr = server.local_addr();
            let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
            let host = tokio::spawn(async move {
                let conn = server
                    .accept()
                    .await
                    .ok_or_else(|| anyhow!("listener closed"))?
                    .await?;
                for visit in 0..2 {
                    let (mut tx, mut rx) = conn.accept_bi().await?;
                    assert_eq!(
                        read_framed_msg::<_, BiStreamHeader>(&mut rx).await?,
                        BiStreamHeader::SecondaryDisplay { display_id: 2 }
                    );
                    write_framed_msg(&mut tx, &Ok::<_, String>((320u32, 180u32))).await?;
                    assert!(rx.read(&mut [0u8; 1]).await?.is_none());
                    if visit == 0 {
                        assert!(timeout(Duration::from_millis(75), conn.accept_bi())
                            .await
                            .is_err());
                    }
                    tx.finish()?;
                }
                Ok::<_, anyhow::Error>(())
            });
            let conn = client.connect(addr).await?;
            let mut info = connected_info(1, "10.126.126.2");
            info.monitors.push(RemoteMonitor {
                id: 2,
                width: 320,
                height: 180,
            });
            let state = dummy_runtime().state;
            lock_unpoisoned(&state).sessions.push(info);
            let (requests, request_rx) = mpsc::unbounded_channel();
            let (events, mut events_rx) = mpsc::unbounded_channel();
            let notify = Arc::new(move |event| {
                let _ = events.send(event);
            });
            let driver = tokio::spawn(drive_display_windows(
                conn,
                1,
                request_rx,
                state.clone(),
                notify,
            ));
            for ticket in [1, 2] {
                requests.send((2, Some(ticket)))?;
                while events_rx.recv().await.is_some() {
                    let snapshot = lock_unpoisoned(&state);
                    let info = snapshot
                        .session(1)
                        .expect("session ended while switching displays");
                    if let Some(stream) = info
                        .display_streams
                        .get(&2)
                        .filter(|s| s.request_id == ticket)
                    {
                        assert!(stream.frames.is_ok());
                        break;
                    }
                }
                requests.send((2, None))?;
            }
            host.await??;
            drop(requests);
            driver.await?;
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn multi_host_sessions_disconnect_independently_and_reap_cleanly() {
        let mut rt = dummy_runtime();

        let spawn_dummy = |id: SessionId| {
            let (cancel_tx, mut cancel_rx) = watch::channel(false);
            let task = tokio::spawn(async move {
                let _ = cancel_rx.changed().await;
            });
            ActiveSessionTask {
                session_id: id,
                cancel_tx,
                ctrl_tx: mpsc::unbounded_channel().0,
                display_tx: mpsc::unbounded_channel().0,
                audio_tx: mpsc::unbounded_channel().0,
                task,
            }
        };

        rt.sessions.insert(1, spawn_dummy(1));
        rt.sessions.insert(2, spawn_dummy(2));
        {
            let mut st = lock_unpoisoned(&rt.state);
            st.sessions.push(connected_info(1, "10.126.126.2"));
            st.sessions.push(connected_info(2, "10.126.126.3"));
        }
        assert!(rt.has_live_connected_session());

        // 断开会话 1 不应影响会话 2
        rt.disconnect_session(1).await;
        assert_eq!(rt.sessions.len(), 1);
        assert!(rt.sessions.contains_key(&2));
        assert!(lock_unpoisoned(&rt.state).session(1).is_none());
        assert!(lock_unpoisoned(&rt.state).session(2).is_some());
        assert!(rt.has_live_connected_session());

        // 断开全部后彻底清空
        rt.disconnect_all_sessions().await;
        assert!(rt.sessions.is_empty());
        assert!(lock_unpoisoned(&rt.state).sessions.is_empty());
        assert!(!rt.has_live_connected_session());
    }

    #[test]
    fn input_sender_never_drops_key_or_button_events_under_move_flood() {
        let (sender, mut move_rx, mut reliable_rx) = InputSender::channel(4);
        for i in 0..200 {
            sender.send(InputEvent::MouseMoveAbs { x: i, y: i });
        }
        sender.send(InputEvent::Key {
            key: LogicalKey::ControlLeft,
            pressed: true,
        });
        sender.send(InputEvent::Key {
            key: LogicalKey::ControlLeft,
            pressed: false,
        });
        sender.send(InputEvent::ReleaseAll);

        assert_eq!(
            reliable_rx.try_recv().unwrap(),
            InputEvent::Key {
                key: LogicalKey::ControlLeft,
                pressed: true,
            }
        );
        assert_eq!(
            reliable_rx.try_recv().unwrap(),
            InputEvent::Key {
                key: LogicalKey::ControlLeft,
                pressed: false,
            }
        );
        assert_eq!(reliable_rx.try_recv().unwrap(), InputEvent::ReleaseAll);
        assert!(move_rx.try_recv().is_ok());
    }

    #[test]
    fn input_gate_state_transitions_lock_free() {
        let gate = InputGateState::new();
        assert!(!gate.is_connected());
        assert!(!gate.can_send_input());
        gate.set_connected(false);
        assert!(gate.is_connected());
        assert!(gate.can_send_input());
        gate.set_view_only(true);
        assert!(gate.is_connected());
        assert!(!gate.can_send_input());
        gate.set_disconnected();
        assert!(!gate.is_connected());
        assert!(!gate.can_send_input());
    }
}

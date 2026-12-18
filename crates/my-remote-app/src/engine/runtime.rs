//! 引擎主事件循环与非阻塞后台任务调度（零 10 秒建连阻塞、零 UAC 阻塞、带代际号的条件断开）。

use super::host_svc::{
    apply_system_service_probe, probe_service_snapshot, reconcile_host_service, stop_host,
    RunningHost,
};
use super::viewer_session::{
    fire_udp_wake_probe, run_viewer_session_task, SessionEnd, ViewerSessionParams,
};
use super::{
    detect_external_easytier_ip, lock_unpoisoned, peer_store, updater_svc, write_unpoisoned,
    ConnectStage, EngineCommand, EngineUiSnapshot, FrameBufferState, GuiWake, InputGateState,
    InputSender, MeshStatus, SessionStatus,
};
use crate::assistance::{self, ShareStatus};
use crate::config::{
    derive_mesh_auth_token, guess_os_from_hostname, local_hostname, AppConfig, ServiceLiveStatus,
};
use crate::{mobile_remote::MobileHost, service};
use crate::updater::{self, UpdateStatus};
use anyhow::{anyhow, Context};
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
    session_id: u64,
    cancel_tx: watch::Sender<bool>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    display_tx: mpsc::UnboundedSender<(u32, Option<u64>)>,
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
        password_supplied: bool,
        wait_service_ip: bool,
    },
    Assistance {
        endpoint: String,
        code: String,
    },
}

struct EngineRuntime {
    config: AppConfig,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<RwLock<Option<InputSender>>>,
    input_gate: Arc<InputGateState>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    previews: Arc<super::PreviewHub>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    running_host: Option<RunningHost>,
    active_share: Option<ActiveShare>,
    mobile: Option<MobileHost>,
    active_session: Option<ActiveSessionTask>,
    next_session_id: u64,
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
            lock_unpoisoned(&self.state).session_status,
            SessionStatus::Connecting {
                assisted: false,
                ..
            }
        )
    }

    fn reap_finished_session(&mut self) {
        if self
            .active_session
            .as_ref()
            .is_some_and(|s| s.task.is_finished())
        {
            self.active_session = None;
        }
    }

    fn has_live_connected_session(&mut self) -> bool {
        self.reap_finished_session();
        self.active_session.is_some()
            && matches!(
                lock_unpoisoned(&self.state).session_status,
                SessionStatus::Connected(_)
            )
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
    ) {
        self.cancel_or_disconnect_session().await;

        let target_ip_clean = target_ip.trim().to_string();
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
                lock_unpoisoned(&self.state).session_status = SessionStatus::Idle;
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
                    lock_unpoisoned(&self.state).session_status = SessionStatus::Idle;
                    self.set_toast(
                        "暂未分配到虚拟 IP，请检查「设置 → 系统服务」与网络配置",
                        true,
                    );
                    return;
                }
            }
        }

        {
            let mut st = lock_unpoisoned(&self.state);
            st.toast = None;
            st.session_status = SessionStatus::Connecting {
                target_name: target_name.clone(),
                target_ip: target_ip_clean.clone(),
                stage: if wait_service_ip {
                    "正在等待系统服务分配虚拟 IP...".to_string()
                } else {
                    "正在准备 P2P 虚拟组网...".to_string()
                },
                stage_kind: if wait_service_ip {
                    ConnectStage::WaitingServiceIp
                } else {
                    ConnectStage::PreparingMesh
                },
                assisted: false,
            };
        }
        self.notify(GuiWake::StateChanged);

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
                password_supplied,
                wait_service_ip,
            },
            target_name,
            target_ip_clean,
            view_only,
        );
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
        self.cancel_or_disconnect_session().await;
        let name = String::from("临时协助");
        let target = String::from("协助中继");
        {
            let mut state = lock_unpoisoned(&self.state);
            state.toast = None;
            state.session_status = SessionStatus::Connecting {
                target_name: name.clone(),
                target_ip: target.clone(),
                stage: "正在匹配远控码并等待对方确认…".to_string(),
                stage_kind: ConnectStage::AssistanceWaiting,
                assisted: true,
            };
        }
        self.notify(GuiWake::StateChanged);
        self.start_viewer_task(
            ViewerRequest::Assistance { endpoint, code },
            name,
            target,
            false,
        );
    }

    fn start_assistance(&mut self, lan: bool) {
        if !lan && !cfg!(any(windows, target_os = "macos")) {
            self.set_toast("临时协助的被控端支持 Windows 和 macOS", true);
            return;
        }
        if lan && !self.config.allow_incoming {
            self.set_toast("开启「允许被控」后可生成局域网配对码", true);
            return;
        }
        if self
            .active_share
            .as_ref()
            .is_some_and(|share| !share.task.is_finished())
        {
            return;
        }
        let endpoint = self.config.assistance_endpoint().to_owned();
        if !lan && endpoint.is_empty() {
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
            let result = if lan {
                assistance::share_lan(stop_rx, update).await
            } else {
                assistance::share(&endpoint, stop_rx, allow_rx, update).await
            };
            {
                let mut snap = lock_unpoisoned(&state);
                snap.share_status = ShareStatus::Idle;
                if let Err(err) = result {
                    let mode = if lan { "局域网配对" } else { "临时协助" };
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
    ) {
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        let session_id = self.next_session_id;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let cancel_for_relay = cancel_tx.clone();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let (display_tx, display_rx) = mpsc::unbounded_channel();
        let state = self.state.clone();
        let frames = self.frames.clone();
        let input_slot = self.input_tx.clone();
        let input_gate = self.input_gate.clone();
        let clipboard_slot = self.clipboard_sync.clone();
        let wake = self.wake.clone();
        let peer_modes = self.latest_peer_modes.clone();
        let engine_cmd_tx = self.cmd_tx.clone();

        let ctrl_cmd_tx_for_task = ctrl_cmd_tx.clone();
        let is_assisted = matches!(request, ViewerRequest::Assistance { .. });
        let task = tokio::spawn(async move {
            let outcome = async {
                let (client, target_addr, auth_token, password_supplied, relay_task, peer_modes) =
                    match request {
                        ViewerRequest::Mesh {
                            target_addr,
                            network_token,
                            expected_fingerprint,
                            auth_token,
                            password_supplied,
                            wait_service_ip,
                        } => {
                            // 将最多 10s 的服务虚拟 IP 等待移出 engine_loop，随时响应 CancelOrDisconnect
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
                            let relay_task = tokio_util::task::AbortOnDropHandle::new(
                                tokio::spawn(async move {
                                    if let Err(error) = relay.forward(bridge).await {
                                        tracing::debug!("临时协助中继断开: {error:#}");
                                    }
                                    let _ = cancel_for_relay.send(true);
                                }),
                            );
                            let link = LinkMode::CloudRelay { endpoint };
                            let modes = HashMap::from([(target_ip_clean.clone(), link)]);
                            (
                                client,
                                bridge_addr,
                                token,
                                false,
                                Some(relay_task),
                                Arc::new(Mutex::new(modes)),
                            )
                        }
                    };
                run_viewer_session_task(ViewerSessionParams {
                    target_name: target_name.clone(),
                    target_ip: target_ip_clean.clone(),
                    target_addr,
                    client,
                    auth_token,
                    password_supplied,
                    view_only,
                    assisted: relay_task.is_some(),
                    cancel_rx,
                    ctrl_cmd_tx: ctrl_cmd_tx_for_task,
                    ctrl_cmd_rx,
                    display_rx,
                    state: state.clone(),
                    frames,
                    input_slot: input_slot.clone(),
                    input_gate: input_gate.clone(),
                    clipboard_slot: clipboard_slot.clone(),
                    wake: wake.clone(),
                    peer_modes,
                    engine_cmd_tx: Some(engine_cmd_tx),
                })
                .await
            }
            .await;

            input_gate.set_disconnected();
            *write_unpoisoned(&input_slot) = None;
            let old_clip = lock_unpoisoned(&clipboard_slot).take();
            if let Some(clip) = old_clip {
                clip.shutdown_and_join().await;
            }

            match outcome {
                Ok(SessionEnd::ClosedByUser) => {
                    lock_unpoisoned(&state).session_status = SessionStatus::Idle;
                    (wake)(GuiWake::StateChanged);
                }
                Ok(SessionEnd::NeedPassword { wrong }) => {
                    lock_unpoisoned(&state).session_status = SessionStatus::NeedPassword {
                        target_name,
                        target_ip: target_ip_clean,
                        view_only,
                        error: if wrong {
                            Some("访问密码错误，请重新输入".to_string())
                        } else {
                            None
                        },
                    };
                    (wake)(GuiWake::StateChanged);
                }
                Err(e) => {
                    let err_msg = format!("{e:#}");
                    let mut st = lock_unpoisoned(&state);
                    if !is_assisted
                        && err_msg.contains(
                            my_remote_net::quic_transport::MESH_CERT_FINGERPRINT_CHANGED_MARKER,
                        )
                    {
                        st.session_status = SessionStatus::CertChanged {
                            target_name,
                            target_ip: target_ip_clean,
                            view_only,
                        };
                        st.toast = None;
                    } else {
                        st.session_status = SessionStatus::Idle;
                        st.toast = Some((format!("连接中断: {err_msg}"), true));
                    }
                    drop(st);
                    (wake)(GuiWake::StateChanged);
                }
            }
        });

        self.active_session = Some(ActiveSessionTask {
            session_id,
            cancel_tx,
            ctrl_tx: ctrl_cmd_tx,
            display_tx,
            task,
        });
    }

    async fn cancel_or_disconnect_session(&mut self) {
        if let Some(mut sess) = self.active_session.take() {
            let _ = sess.cancel_tx.send(true);
            if timeout(Duration::from_secs(2), &mut sess.task).await.is_err() {
                sess.task.abort();
                let _ = sess.task.await;
            }
        }
        self.input_gate.set_disconnected();
        *write_unpoisoned(&self.input_tx) = None;
        let old_clip = lock_unpoisoned(&self.clipboard_sync).take();
        if let Some(clip) = old_clip {
            clip.shutdown_and_join().await;
        }
        {
            let mut st = lock_unpoisoned(&self.state);
            if !matches!(
                st.session_status,
                SessionStatus::NeedPassword { .. } | SessionStatus::CertChanged { .. }
            ) {
                st.session_status = SessionStatus::Idle;
            }
        }
        self.notify(GuiWake::StateChanged);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn engine_loop(
    config: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<RwLock<Option<InputSender>>>,
    input_gate: Arc<InputGateState>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    previews: Arc<super::PreviewHub>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    let mut rt = EngineRuntime {
        config,
        cmd_tx: cmd_tx.clone(),
        state,
        frames,
        input_tx,
        input_gate,
        clipboard_sync,
        previews,
        wake,
        running_host: None,
        active_share: None,
        mobile: None,
        active_session: None,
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
        rt.reap_finished_session();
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
                    } => {
                        rt.handle_connect_peer(
                            target_name,
                            target_ip,
                            view_only,
                            access_password,
                        )
                        .await;
                    }
                    EngineCommand::StartAssistance => rt.start_assistance(false),
                    EngineCommand::StartLanPairing => rt.start_assistance(true),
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
                    EngineCommand::SetViewOnly(vo) => {
                        if let SessionStatus::Connected(info) =
                            &mut lock_unpoisoned(&rt.state).session_status
                        {
                            info.view_only = vo;
                            rt.input_gate.set_view_only(vo);
                        }
                        if let Some(cb) = lock_unpoisoned(&rt.clipboard_sync).as_ref() {
                            cb.set_outbound_enabled(!vo);
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetColorMode(mode) => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetColorMode(mode));
                        }
                        let mut active_mesh_ip = None;
                        if let SessionStatus::Connected(info) =
                            &mut lock_unpoisoned(&rt.state).session_status
                        {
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
                        display_id,
                        bitrate_mbps,
                        max_fps,
                    } => {
                        let Some(session) = &rt.active_session else {
                            continue;
                        };
                        let mut state = lock_unpoisoned(&rt.state);
                        let SessionStatus::Connected(info) = &mut state.session_status else {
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
                        display_id,
                        request_id,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.display_tx.send((display_id, request_id));
                        }
                    }
                    EngineCommand::SetRemoteDisplayConfig {
                        width,
                        height,
                        scale_percent,
                        restore_on_disconnect,
                        drag_wireframe,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetDisplayConfig {
                                width,
                                height,
                                scale_percent,
                                restore_on_disconnect,
                                drag_wireframe,
                            });
                        }
                        if restore_on_disconnect.is_some() || drag_wireframe.is_some() {
                            let mesh_ip = match &lock_unpoisoned(&rt.state).session_status {
                                SessionStatus::Connected(info) if !info.assisted => {
                                    Some(info.host_ip.clone())
                                }
                                _ => None,
                            };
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
                    EngineCommand::RestoreRemoteDisplay => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.send(ControlMsg::RestoreOriginalDisplay);
                        }
                    }
                    EngineCommand::VirtualDisplayCommand(action) => {
                        if let Some(sess) = &rt.active_session {
                            let supports_sec = matches!(
                                &lock_unpoisoned(&rt.state).session_status,
                                SessionStatus::Connected(info) if info.supports_secondary_resolution
                            );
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
                        enabled,
                        width,
                        height,
                    } => {
                        let peer_info = {
                            let mut st = lock_unpoisoned(&rt.state);
                            if let SessionStatus::Connected(info) = &mut st.session_status {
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
                                if let Some(sess) = &rt.active_session {
                                    let _ = sess.ctrl_tx.send(ControlMsg::VirtualDisplayCommand(
                                        VirtualDisplayAction::EnableExclusive { width, height },
                                    ));
                                }
                            }
                        }
                    }
                    EngineCommand::SetSecondaryDisplayResolution {
                        display_id,
                        width,
                        height,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let supports_sec = matches!(
                                &lock_unpoisoned(&rt.state).session_status,
                                SessionStatus::Connected(info) if info.supports_secondary_resolution
                            );
                            if supports_sec && display_id >= 2 {
                                let _ = sess.ctrl_tx.send(ControlMsg::SetMonitorResolution {
                                    display_id,
                                    width,
                                    height,
                                });
                            }
                        }
                    }
                    EngineCommand::SendSecureAttentionSequence => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess
                                .ctrl_tx
                                .send(ControlMsg::SendSecureAttentionSequence);
                        }
                    }
                    EngineCommand::SetRemotePrivacyConfig {
                        privacy_curtain,
                        auto_lock_on_disconnect,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.send(ControlMsg::SetPrivacyConfig {
                                privacy_curtain,
                                auto_lock_on_disconnect,
                            });
                        }
                        let mesh_ip = match &lock_unpoisoned(&rt.state).session_status {
                            SessionStatus::Connected(info) if !info.assisted => {
                                Some(info.host_ip.clone())
                            }
                            _ => None,
                        };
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
                    EngineCommand::LockAndDisconnectRemote => {
                        if let Some(sess) = &rt.active_session {
                            let target_sid = sess.session_id;
                            let _ = sess.ctrl_tx.send(ControlMsg::EndSessionAndLockNow);
                            let cmd_tx_c = cmd_tx.clone();
                            rt.bg_tasks.spawn(async move {
                                tokio::time::sleep(Duration::from_millis(320)).await;
                                let _ = cmd_tx_c.send(EngineCommand::CancelSessionIfMatch(target_sid));
                            });
                            rt.set_toast("已通知远端锁定系统屏幕并结束远控", false);
                        }
                    }
                    EngineCommand::CancelSessionIfMatch(sid) => {
                        if rt
                            .active_session
                            .as_ref()
                            .is_some_and(|s| s.session_id == sid)
                        {
                            rt.cancel_or_disconnect_session().await;
                        }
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
                        rt.cancel_or_disconnect_session().await;
                        rt.stop_host().await;
                        let busy_flag = rt.service_op_busy.clone();
                        let cmd_tx_c = cmd_tx.clone();
                        rt.bg_tasks.spawn(async move {
                            let res = tokio::task::spawn_blocking(service::uninstall_service).await;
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
                                                    "Parsec 虚拟显示器驱动 (v0.{minor}) 已就绪！关显示器或无显示器时将自动启用虚拟屏"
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
                            ShareStatus::Connecting | ShareStatus::Active
                        ) {
                            rt.set_toast("请先结束共享再安装更新", true);
                            continue;
                        }
                        rt.stop_assistance().await;
                        if rt.has_live_connected_session() {
                            rt.set_toast("请先断开当前远控会话后再执行更新安装", true);
                            continue;
                        }
                        if rt.active_session.is_some()
                            || !matches!(
                                lock_unpoisoned(&rt.state).session_status,
                                SessionStatus::Idle
                            )
                        {
                            rt.cancel_or_disconnect_session().await;
                            lock_unpoisoned(&rt.state).session_status = SessionStatus::Idle;
                        }
                        updater_svc::spawn_install_available_update(
                            &rt.bg_tasks,
                            rt.state.clone(),
                            rt.wake.clone(),
                            upd,
                            rt.config.update_mirror_prefix.clone(),
                        );
                    }
                    EngineCommand::CancelOrDisconnect => {
                        rt.cancel_or_disconnect_session().await;
                    }
                    EngineCommand::DismissPasswordPrompt => {
                        rt.reap_finished_session();
                        lock_unpoisoned(&rt.state).session_status = SessionStatus::Idle;
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::TrustPeerAndReconnect {
                        target_name,
                        target_ip,
                        view_only,
                    } => {
                        peer_store::clear_peer_fingerprint(&mut rt.config, &rt.state, &target_ip);
                        rt.handle_connect_peer(target_name, target_ip, view_only, None)
                            .await;
                    }
                    EngineCommand::DismissCertChanged => {
                        rt.reap_finished_session();
                        let mut st = lock_unpoisoned(&rt.state);
                        if matches!(st.session_status, SessionStatus::CertChanged { .. }) {
                            st.session_status = SessionStatus::Idle;
                            drop(st);
                            rt.notify(GuiWake::StateChanged);
                        }
                    }
                    EngineCommand::DismissToast => {
                        lock_unpoisoned(&rt.state).toast = None;
                        rt.notify(GuiWake::StateChanged);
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
                        rt.cancel_or_disconnect_session().await;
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
    use crate::engine::{ConnectedSessionInfo, NetworkTelemetry};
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
            frames: Arc::new(Mutex::new(FrameBufferState::default())),
            input_tx: Arc::new(RwLock::new(None)),
            input_gate: Arc::new(InputGateState::new()),
            clipboard_sync: Arc::new(Mutex::new(None)),
            previews: Arc::new(super::super::PreviewHub::default()),
            wake: Arc::new(|_| {}),
            running_host: None,
            active_share: None,
            mobile: None,
            active_session: None,
            next_session_id: 0,
            latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
            last_host_bind_attempt: Instant::now(),
            synced_user_creds_to_svc: false,
            service_op_busy: Arc::new(AtomicBool::new(false)),
            bg_tasks: TaskTracker::new(),
        }
    }

    fn connected_info() -> ConnectedSessionInfo {
        ConnectedSessionInfo {
            host_name: "peer".to_string(),
            host_ip: "10.126.126.2".to_string(),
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
            let mut info = connected_info();
            info.monitors.push(RemoteMonitor {
                id: 2,
                width: 320,
                height: 180,
            });
            let state = dummy_runtime().state;
            lock_unpoisoned(&state).session_status = SessionStatus::Connected(info);
            let (requests, request_rx) = mpsc::unbounded_channel();
            let (events, mut events_rx) = mpsc::unbounded_channel();
            let notify = Arc::new(move |event| {
                let _ = events.send(event);
            });
            let driver = tokio::spawn(drive_display_windows(
                conn,
                request_rx,
                state.clone(),
                notify,
            ));
            for ticket in [1, 2] {
                requests.send((2, Some(ticket)))?;
                while events_rx.recv().await.is_some() {
                    let snapshot = lock_unpoisoned(&state);
                    let SessionStatus::Connected(info) = &snapshot.session_status else {
                        panic!("session ended while switching displays");
                    };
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
    async fn finished_or_non_connected_session_never_blocks_update() {
        let mut rt = dummy_runtime();

        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let (ctrl_tx, _ctrl_rx) = mpsc::unbounded_channel();
        let finished_task = tokio::spawn(async {});
        tokio::task::yield_now().await;
        assert!(finished_task.is_finished());

        rt.active_session = Some(ActiveSessionTask {
            session_id: 1,
            cancel_tx,
            ctrl_tx,
            display_tx: mpsc::unbounded_channel().0,
            task: finished_task,
        });
        assert!(!rt.has_live_connected_session());
        assert!(rt.active_session.is_none());

        let (cancel_tx2, mut cancel_rx2) = watch::channel(false);
        let (ctrl_tx2, _ctrl_rx2) = mpsc::unbounded_channel();
        let pending_task = tokio::spawn(async move {
            let _ = cancel_rx2.changed().await;
        });
        rt.active_session = Some(ActiveSessionTask {
            session_id: 2,
            cancel_tx: cancel_tx2,
            ctrl_tx: ctrl_tx2,
            display_tx: mpsc::unbounded_channel().0,
            task: pending_task,
        });
        lock_unpoisoned(&rt.state).session_status = SessionStatus::Connecting {
            target_name: "peer".to_string(),
            target_ip: "10.126.126.2".to_string(),
            stage: "dialing".to_string(),
            stage_kind: ConnectStage::PunchingP2p,
            assisted: false,
        };
        assert!(!rt.has_live_connected_session());

        lock_unpoisoned(&rt.state).session_status = SessionStatus::Connected(connected_info());
        assert!(rt.has_live_connected_session());

        rt.cancel_or_disconnect_session().await;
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

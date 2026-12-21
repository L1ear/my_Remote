//! Stream 0 双向控制消息路由与显示/虚拟屏/隐私/质量控制执行器。

use super::audio_pipeline::HostAudioController;
use super::lock_unpoisoned;
use super::monitors::{self, DisplayCatalog};
use super::video_pipeline::color_mode_to_u8;
use crate::clipboard::ClipboardSyncHandle;
use crate::now_us;
use crate::privacy::SessionPrivacyController;
use anyhow::Result;
use my_remote_media::display_orchestrator::{EnableExclusiveOutcome, HostDisplayCoordinator};
use my_remote_net::quic_transport::RecvStream;
use my_remote_proto::{
    read_framed_msg_limited, ControlMsg, RemoteVirtualDisplayState, StreamQuality,
    VirtualDisplayAction, VirtualDisplayMode,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(windows)]
use super::should_auto_enable_vdd_for_resolution;

pub(super) fn enrich_vdd_snapshot(
    mut snap: RemoteVirtualDisplayState,
    capture_warn: Option<String>,
) -> RemoteVirtualDisplayState {
    if snap.driver_installing {
        return snap;
    }
    if let Some(warn) = capture_warn {
        snap.last_notice = Some(warn);
        return snap;
    }
    if snap.driver_ready && snap.mode != VirtualDisplayMode::Off {
        let cfg = my_remote_media::win_vdd::inspect_parsec_vdd_config(None);
        if !cfg.is_fully_configured()
            && snap
                .last_notice
                .as_deref()
                .is_none_or(|n| !n.contains("修复/重载驱动"))
        {
            snap.last_notice = Some(
                "提示：虚拟屏尚未完成 2K/4K 预置与物理显卡绑定，请点击「修复/重载驱动」解锁高分辨率与流畅帧率"
                    .to_string(),
            );
        }
    }
    snap
}

pub(super) struct ControlContext {
    pub trusted_session: bool,
    pub cancel: CancellationToken,
    pub workers: TaskTracker,
    pub ctrl_out_tx: mpsc::Sender<ControlMsg>,
    pub mode_atomic: Arc<AtomicU8>,
    pub force_idr: Arc<AtomicBool>,
    pub active_desktop_size: Arc<AtomicU64>,
    pub display_epoch: Arc<AtomicU64>,
    pub quality_by_display: Arc<[watch::Sender<StreamQuality>]>,
    pub display_coord: Arc<HostDisplayCoordinator>,
    pub display_catalog: DisplayCatalog,
    pub privacy_ctrl: Arc<Mutex<SessionPrivacyController>>,
    pub primary_is_hdr: Arc<AtomicBool>,
    pub capture_warning: Arc<watch::Sender<Option<String>>>,
    pub clipboard_sync: Option<Arc<ClipboardSyncHandle>>,
    pub audio_ctrl: Arc<HostAudioController>,
}

impl ControlContext {
    fn current_fallback(&self) -> (u32, u32) {
        let packed = self.active_desktop_size.load(Ordering::Relaxed);
        ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
    }

    fn current_capture_warning(&self) -> Option<String> {
        self.capture_warning.borrow().clone()
    }
}

pub(super) async fn run_control_reader(
    mut ctrl_rx: RecvStream,
    ctx: ControlContext,
) -> Result<()> {
    loop {
        let msg = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(()),
            res = read_framed_msg_limited::<_, ControlMsg>(
                &mut ctrl_rx,
                crate::clipboard::CONTROL_MSG_MAX_BYTES,
            ) => res?,
        };
        match msg {
            ControlMsg::Ping { seq, client_ts_us } => {
                let _ = ctx
                    .ctrl_out_tx
                    .send(ControlMsg::Pong {
                        seq,
                        client_ts_us,
                        host_ts_us: now_us(),
                    })
                    .await;
            }
            ControlMsg::SetColorMode(new_mode) => {
                tracing::info!("主控端切换画质模式 -> {:?}", new_mode);
                ctx.mode_atomic
                    .store(color_mode_to_u8(new_mode), Ordering::Relaxed);
                ctx.force_idr.store(true, Ordering::Relaxed);
            }
            ControlMsg::SetStreamQuality {
                display_id,
                quality,
            } if quality.is_supported() => {
                if let Some(quality_tx) = display_id
                    .checked_sub(1)
                    .and_then(|index| ctx.quality_by_display.get(index as usize))
                {
                    quality_tx.send_replace(quality);
                }
            }
            ControlMsg::RequestKeyFrame => {
                ctx.force_idr.store(true, Ordering::Relaxed);
            }
            ControlMsg::QueryDisplayState => {
                let fb = ctx.current_fallback();
                let coord_ref = ctx.display_coord.clone();
                let snap = ctx
                    .workers
                    .spawn_blocking(move || coord_ref.display_snapshot(fb))
                    .await?;
                let _ = ctx.ctrl_out_tx.send(ControlMsg::DisplayState(snap)).await;
            }
            ControlMsg::SetDisplayConfig {
                width,
                height,
                scale_percent,
                restore_on_disconnect,
                drag_wireframe,
            } if ctx.trusted_session => {
                handle_set_display_config(
                    &ctx,
                    width,
                    height,
                    scale_percent,
                    restore_on_disconnect,
                    drag_wireframe,
                )
                .await?;
            }
            ControlMsg::RestoreOriginalDisplay if ctx.trusted_session => {
                handle_restore_original_display(&ctx).await?;
            }
            ControlMsg::ClipboardText(text) => {
                if let Some(sync) = &ctx.clipboard_sync {
                    sync.apply_remote_text(text);
                }
            }
            ControlMsg::SendSecureAttentionSequence if ctx.trusted_session => {
                tracing::info!("主控端请求发送 Windows Ctrl+Alt+Del (SAS)");
                #[cfg(windows)]
                {
                    let _ = tokio::task::spawn_blocking(|| {
                        if let Err(e) = my_remote_input::win32::send_secure_attention_sequence() {
                            tracing::warn!(
                                "发送 Ctrl+Alt+Del (SAS) 失败（需在 Windows 系统服务模式下运行）: {e:#}"
                            );
                        }
                    })
                    .await;
                }
            }
            ControlMsg::QueryPrivacyState if ctx.trusted_session => {
                let snap = lock_unpoisoned(&ctx.privacy_ctrl).snapshot();
                let _ = ctx.ctrl_out_tx.send(ControlMsg::PrivacyState(snap)).await;
            }
            ControlMsg::SetPrivacyConfig {
                privacy_curtain,
                auto_lock_on_disconnect,
            } if ctx.trusted_session => {
                tracing::info!(
                    "主控端更新隐私安全策略: privacy_curtain={:?}, auto_lock_on_disconnect={:?}",
                    privacy_curtain,
                    auto_lock_on_disconnect
                );
                let p_ref = ctx.privacy_ctrl.clone();
                let snap = ctx
                    .workers
                    .spawn_blocking(move || {
                        let s = lock_unpoisoned(&p_ref)
                            .apply_config(privacy_curtain, auto_lock_on_disconnect);
                        crate::config::AppConfig::persist_host_privacy_prefs(
                            privacy_curtain
                                .filter(|_| s.supports_privacy_curtain)
                                .map(|_| s.privacy_curtain_enabled),
                            auto_lock_on_disconnect
                                .filter(|_| s.supports_auto_lock)
                                .map(|_| s.auto_lock_on_disconnect),
                        );
                        s
                    })
                    .await?;
                let _ = ctx.ctrl_out_tx.send(ControlMsg::PrivacyState(snap)).await;
            }
            ControlMsg::EndSessionAndLockNow if ctx.trusted_session => {
                tracing::info!("主控端请求立即锁屏并结束本次远控会话");
                lock_unpoisoned(&ctx.privacy_ctrl).arm_immediate_lock_on_exit();
                return Ok(());
            }
            ControlMsg::QueryVirtualDisplayState if ctx.trusted_session => {
                let cur_warn = ctx.current_capture_warning();
                let snap = enrich_vdd_snapshot(
                    ctx.display_coord
                        .vdd_snapshot(ctx.primary_is_hdr.load(Ordering::Relaxed)),
                    cur_warn,
                );
                let _ = ctx
                    .ctrl_out_tx
                    .send(ControlMsg::VirtualDisplayState(snap))
                    .await;
            }
            ControlMsg::VirtualDisplayCommand(action) if ctx.trusted_session => {
                handle_virtual_display_command(&ctx, action).await?;
            }
            ControlMsg::SetMonitorResolution {
                display_id,
                width: req_w,
                height: req_h,
            } if ctx.trusted_session && display_id >= 2 => {
                handle_set_monitor_resolution(&ctx, display_id, req_w, req_h).await?;
            }
            ControlMsg::QueryAudioState if ctx.trusted_session => {
                ctx.audio_ctrl.push_state().await;
            }
            ControlMsg::SetAudioConfig(cfg) if ctx.trusted_session => {
                ctx.audio_ctrl.apply_config(cfg).await;
            }
            ControlMsg::InstallVirtualMicDriver if ctx.trusted_session => {
                ctx.audio_ctrl.trigger_install_virtual_mic();
            }
            _ => {}
        }
    }
}

async fn handle_set_display_config(
    ctx: &ControlContext,
    req_w: Option<u32>,
    req_h: Option<u32>,
    scale_percent: Option<u32>,
    restore_on_disconnect: Option<bool>,
    drag_wireframe: Option<bool>,
) -> Result<()> {
    tracing::info!(
        "主控端请求显示配置: res={:?}x{:?}, scale={:?}%, restore_on_disconnect={:?}, drag_wireframe={:?}",
        req_w,
        req_h,
        scale_percent,
        restore_on_disconnect,
        drag_wireframe
    );
    let fb = ctx.current_fallback();
    let coord_ref = ctx.display_coord.clone();
    let need_idr = req_w.is_some() || req_h.is_some() || scale_percent.is_some();

    #[cfg(windows)]
    let (mut snap, auto_vdd_updates) = {
        let cat_ref = ctx.display_catalog.clone();
        let priv_ref = ctx.privacy_ctrl.clone();
        let hdr_ref = ctx.primary_is_hdr.clone();
        let cancel_ref = ctx.cancel.clone();
        let allow_auto_vdd = ctx.trusted_session;
        ctx.workers
            .spawn_blocking(move || {
                if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                    return (coord_ref.display_snapshot(fb), None);
                }
                if allow_auto_vdd {
                    if let Some((tw, th)) = req_w.zip(req_h) {
                        let cur_modes = coord_ref.display_snapshot(fb).available_modes;
                        let vdd_installing = coord_ref.is_installing();
                        let vdd_ready = my_remote_media::win_vdd::query_driver_status().is_ready();
                        if should_auto_enable_vdd_for_resolution(
                            Some((tw, th)),
                            &cur_modes,
                            vdd_ready,
                            vdd_installing,
                        ) {
                            tracing::info!(
                                "远端当前显示器不支持 {tw}×{th} 且虚拟显示器驱动已就绪，自动切入「仅用虚拟屏」精确适配..."
                            );
                            let was_on_vdd = coord_ref.is_exclusive()
                                || coord_ref.is_auto_fallback_active();
                            let (enabled, deferred) =
                                match coord_ref.enable_exclusive(Some((tw, th))) {
                                    Ok(outcome) => {
                                        let is_deferred = outcome
                                            == EnableExclusiveOutcome::DeferredForSecureDesktop;
                                        if !is_deferred {
                                            coord_ref.set_notice(Some(if was_on_vdd {
                                                format!("已自动刷新虚拟屏预置并切换至 {tw}×{th}")
                                            } else {
                                                format!(
                                                    "当前显示器不支持 {tw}×{th}，已自动切换至虚拟屏并适配（断开自动恢复原显示器）"
                                                )
                                            }));
                                        }
                                        (true, is_deferred)
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "自动切入虚拟屏适配 {tw}×{th} 失败，回退至当前显示器: {e:#}"
                                        );
                                        (false, false)
                                    }
                                };
                            if enabled {
                                if deferred {
                                    let mut disp_snap = coord_ref.display_snapshot(fb);
                                    disp_snap.last_notice = Some(format!(
                                        "远端正处于锁屏界面，已暂存 {tw}×{th} 虚拟屏适配，解锁后自动生效"
                                    ));
                                    let vdd_snap = coord_ref
                                        .vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    return (disp_snap, Some((vdd_snap, Vec::new())));
                                }
                                if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                                    return (coord_ref.display_snapshot(fb), None);
                                }
                                lock_unpoisoned(&priv_ref).refresh_curtain_now();
                                let mut disp_snap = coord_ref.apply_display_config(
                                    Some(tw),
                                    Some(th),
                                    scale_percent,
                                    restore_on_disconnect,
                                    drag_wireframe,
                                    fb,
                                );
                                for wait_ms in [220u64, 420u64] {
                                    if (disp_snap.current_width, disp_snap.current_height)
                                        == (tw, th)
                                        || cancel_ref.is_cancelled()
                                        || coord_ref.is_closed()
                                    {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(wait_ms));
                                    if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                                        break;
                                    }
                                    disp_snap = coord_ref.apply_display_config(
                                        Some(tw),
                                        Some(th),
                                        scale_percent,
                                        restore_on_disconnect,
                                        drag_wireframe,
                                        fb,
                                    );
                                }
                                disp_snap.last_notice = Some(
                                    if (disp_snap.current_width, disp_snap.current_height)
                                        == (tw, th)
                                    {
                                        if was_on_vdd {
                                            format!("已自动切换虚拟屏分辨率至 {tw}×{th}")
                                        } else {
                                            format!(
                                                "当前显示器不支持 {tw}×{th}，已自动切换至虚拟屏并适配 {tw}×{th}（断开自动恢复原显示器）"
                                            )
                                        }
                                    } else {
                                        format!(
                                            "当前显示器不支持 {tw}×{th}，已切换至虚拟屏并适配最接近模式 {}×{}",
                                            disp_snap.current_width, disp_snap.current_height
                                        )
                                    },
                                );
                                let mon_list = monitors::refresh_catalog(&cat_ref);
                                let vdd_snap =
                                    coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                return (disp_snap, Some((vdd_snap, mon_list)));
                            }
                        }
                    }
                }
                let disp_snap = coord_ref.apply_display_config(
                    req_w,
                    req_h,
                    scale_percent,
                    restore_on_disconnect,
                    drag_wireframe,
                    fb,
                );
                (disp_snap, None)
            })
            .await?
    };

    #[cfg(not(windows))]
    let snap = ctx
        .workers
        .spawn_blocking(move || {
            coord_ref.apply_display_config(
                req_w,
                req_h,
                scale_percent,
                restore_on_disconnect,
                drag_wireframe,
                fb,
            )
        })
        .await?;

    #[cfg(windows)]
    let pushed_auto_vdd = if let Some((vdd_snap, mon_list)) = auto_vdd_updates {
        let cur_warn = ctx.current_capture_warning();
        let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
        if !mon_list.is_empty() {
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::MonitorList(mon_list))
                .await;
        }
        let _ = ctx
            .ctrl_out_tx
            .send(ControlMsg::VirtualDisplayState(vdd_snap))
            .await;
        true
    } else {
        false
    };

    #[cfg(windows)]
    if !pushed_auto_vdd && ctx.trusted_session {
        if let Some((tw, th)) = req_w.zip(req_h) {
            if (snap.current_width, snap.current_height) != (tw, th)
                && snap
                    .last_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("不支持") || n.contains("最接近"))
                && !ctx.display_coord.is_exclusive()
                && my_remote_media::win_vdd::query_driver_status().is_ready()
            {
                if let Some(ref mut notice) = snap.last_notice {
                    notice.push_str("（若需精确匹配该分辨率，请开启下方「仅用虚拟屏」）");
                }
            }
        }
    }

    if need_idr {
        ctx.force_idr.store(true, Ordering::Relaxed);
        ctx.display_epoch.fetch_add(1, Ordering::Relaxed);
    }
    let _ = ctx.ctrl_out_tx.send(ControlMsg::DisplayState(snap)).await;
    Ok(())
}

async fn handle_restore_original_display(ctx: &ControlContext) -> Result<()> {
    tracing::info!("主控端请求一键恢复原始分辨率与 DPI 缩放");
    let fb = ctx.current_fallback();
    let coord_ref = ctx.display_coord.clone();

    #[cfg(windows)]
    let (snap, restored_vdd_updates) = {
        let cat_ref = ctx.display_catalog.clone();
        let priv_ref = ctx.privacy_ctrl.clone();
        let hdr_ref = ctx.primary_is_hdr.clone();
        let allow_vdd_restore = ctx.trusted_session;
        ctx.workers
            .spawn_blocking(move || {
                let exited_vdd = if allow_vdd_restore && coord_ref.is_exclusive() {
                    if let Err(e) = coord_ref.disable_all(false) {
                        tracing::warn!("恢复原始显示设置时退出独占虚拟屏异常: {e:#}");
                    }
                    lock_unpoisoned(&priv_ref).refresh_curtain_now();
                    true
                } else {
                    false
                };
                let disp_snap = coord_ref.restore_original_display(fb);
                let updates = if exited_vdd {
                    let mon_list = monitors::refresh_catalog(&cat_ref);
                    let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                    Some((vdd_snap, mon_list))
                } else {
                    None
                };
                (disp_snap, updates)
            })
            .await?
    };

    #[cfg(not(windows))]
    let snap = ctx
        .workers
        .spawn_blocking(move || coord_ref.restore_original_display(fb))
        .await?;

    ctx.force_idr.store(true, Ordering::Relaxed);
    ctx.display_epoch.fetch_add(1, Ordering::Relaxed);

    #[cfg(windows)]
    if let Some((vdd_snap, mon_list)) = restored_vdd_updates {
        let cur_warn = ctx.current_capture_warning();
        let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
        if !mon_list.is_empty() {
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::MonitorList(mon_list))
                .await;
        }
        let _ = ctx
            .ctrl_out_tx
            .send(ControlMsg::VirtualDisplayState(vdd_snap))
            .await;
    }

    let _ = ctx.ctrl_out_tx.send(ControlMsg::DisplayState(snap)).await;
    Ok(())
}

async fn handle_virtual_display_command(
    ctx: &ControlContext,
    action: VirtualDisplayAction,
) -> Result<()> {
    tracing::info!("主控端请求虚拟显示器操作: {:?}", action);
    match action {
        VirtualDisplayAction::InstallDriver => {
            handle_install_vdd_driver(ctx).await;
        }
        VirtualDisplayAction::EnableExclusive { width, height } => {
            handle_enable_exclusive_vdd(ctx, width.zip(height)).await?;
        }
        VirtualDisplayAction::AddExtendedDisplay
        | VirtualDisplayAction::AddExtendedDisplayWithSize { .. } => {
            let req_size = match action {
                VirtualDisplayAction::AddExtendedDisplayWithSize {
                    width: Some(w),
                    height: Some(h),
                } if w >= 800 && h >= 600 => Some((w, h)),
                _ => {
                    let fb = ctx.current_fallback();
                    (fb.0 >= 1920 && fb.1 >= 1080).then_some(fb)
                }
            };
            let coord_ref = ctx.display_coord.clone();
            let cat_ref = ctx.display_catalog.clone();
            let priv_ref = ctx.privacy_ctrl.clone();
            let hdr_ref = ctx.primary_is_hdr.clone();
            let fb = ctx.current_fallback();
            let (vdd_snap, disp_snap, mon_list) = ctx
                .workers
                .spawn_blocking(move || {
                    if let Err(e) = coord_ref.add_extended(req_size) {
                        tracing::warn!("新增虚拟扩展副屏失败: {e:#}");
                    }
                    lock_unpoisoned(&priv_ref).refresh_curtain_now();
                    let mon_list = monitors::refresh_catalog(&cat_ref);
                    let disp_snap = coord_ref.display_snapshot(fb);
                    let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                    (vdd_snap, disp_snap, mon_list)
                })
                .await?;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::MonitorList(mon_list))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::DisplayState(disp_snap))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                .await;
        }
        VirtualDisplayAction::RemoveLastExtendedDisplay => {
            let coord_ref = ctx.display_coord.clone();
            let cat_ref = ctx.display_catalog.clone();
            let priv_ref = ctx.privacy_ctrl.clone();
            let hdr_ref = ctx.primary_is_hdr.clone();
            let fb = ctx.current_fallback();
            let (vdd_snap, disp_snap, mon_list) = ctx
                .workers
                .spawn_blocking(move || {
                    let _ = coord_ref.remove_last_extended();
                    lock_unpoisoned(&priv_ref).refresh_curtain_now();
                    let mon_list = monitors::refresh_catalog(&cat_ref);
                    let disp_snap = coord_ref.display_snapshot(fb);
                    let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                    (vdd_snap, disp_snap, mon_list)
                })
                .await?;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::MonitorList(mon_list))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::DisplayState(disp_snap))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                .await;
        }
        VirtualDisplayAction::DisableAll => {
            let coord_ref = ctx.display_coord.clone();
            let cat_ref = ctx.display_catalog.clone();
            let priv_ref = ctx.privacy_ctrl.clone();
            let hdr_ref = ctx.primary_is_hdr.clone();
            let fb = ctx.current_fallback();
            let (vdd_snap, disp_snap, mon_list) = ctx
                .workers
                .spawn_blocking(move || {
                    let _ = coord_ref.disable_all(false);
                    lock_unpoisoned(&priv_ref).refresh_curtain_now();
                    let mon_list = monitors::refresh_catalog(&cat_ref);
                    let disp_snap = coord_ref.display_snapshot(fb);
                    let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                    (vdd_snap, disp_snap, mon_list)
                })
                .await?;
            ctx.force_idr.store(true, Ordering::Relaxed);
            ctx.display_epoch.fetch_add(1, Ordering::Relaxed);
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::MonitorList(mon_list))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::DisplayState(disp_snap))
                .await;
            let _ = ctx
                .ctrl_out_tx
                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                .await;
        }
    }
    Ok(())
}

async fn handle_install_vdd_driver(ctx: &ControlContext) {
    let (already_busy, is_repair) = {
        let cur = ctx
            .display_coord
            .vdd_snapshot(ctx.primary_is_hdr.load(Ordering::Relaxed));
        if cur.driver_installing {
            (true, cur.driver_ready)
        } else {
            let msg = if cur.driver_ready {
                "正在释放虚拟屏并写入 2K/4K 预置、绑定物理显卡，请稍候..."
            } else {
                "正在远端下载、验签并静默安装 Parsec 虚拟显示器驱动，请稍候..."
            };
            ctx.display_coord.set_installing(true, Some(msg.to_string()));
            (false, cur.driver_ready)
        }
    };
    if already_busy {
        return;
    }
    let busy_snap = ctx
        .display_coord
        .vdd_snapshot(ctx.primary_is_hdr.load(Ordering::Relaxed));
    let _ = ctx
        .ctrl_out_tx
        .send(ControlMsg::VirtualDisplayState(busy_snap))
        .await;

    let coord_ref = ctx.display_coord.clone();
    let cat_ref = ctx.display_catalog.clone();
    let priv_ref = ctx.privacy_ctrl.clone();
    let tx_ref = ctx.ctrl_out_tx.clone();
    let hdr_ref = ctx.primary_is_hdr.clone();
    let warn_ref = ctx.capture_warning.clone();
    let size_ref = ctx.active_desktop_size.clone();
    let idr_ref = ctx.force_idr.clone();
    let epoch_ref = ctx.display_epoch.clone();
    let cancel_ref = ctx.cancel.clone();

    tokio::spawn(async move {
        let coord_release = coord_ref.clone();
        let (was_exclusive, remembered_preferred) =
            tokio::task::spawn_blocking(move || coord_release.begin_driver_reload())
                .await
                .unwrap_or((false, None));

        let res = crate::vdd_installer::install_driver_with_preferred(remembered_preferred).await;
        coord_ref.finish_driver_reload();

        if cancel_ref.is_cancelled() || tx_ref.is_closed() || coord_ref.is_closed() {
            coord_ref.set_installing(false, None);
            return;
        }
        match res {
            Ok(minor) => {
                let packed = size_ref.load(Ordering::Relaxed);
                let fb = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                let coord_post = coord_ref.clone();
                let cancel_post = cancel_ref.clone();
                let post_res = tokio::task::spawn_blocking(move || {
                    let mut reenable_err: Option<String> = None;
                    let mut reenabled_exclusive = false;
                    if cancel_post.is_cancelled() || coord_post.is_closed() {
                        return None;
                    }
                    let _ = coord_post.reconcile_live_state();
                    if was_exclusive {
                        match coord_post.enable_exclusive(remembered_preferred) {
                            Ok(_) => reenabled_exclusive = true,
                            Err(e) => {
                                tracing::warn!("驱动重载后自动恢复独占虚拟屏失败: {e:#}");
                                reenable_err = Some(format!("{e:#}"));
                            }
                        }
                    }
                    #[cfg(windows)]
                    {
                        let deadline = Instant::now() + Duration::from_millis(3200);
                        while Instant::now() < deadline
                            && !cancel_post.is_cancelled()
                            && !my_remote_media::dxgi::has_real_attached_primary_output()
                        {
                            std::thread::sleep(Duration::from_millis(120));
                        }
                    }
                    if cancel_post.is_cancelled() {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(220));
                    if cancel_post.is_cancelled() {
                        return None;
                    }
                    lock_unpoisoned(&priv_ref).refresh_curtain_now();
                    let mut disp_snap = if reenabled_exclusive {
                        if let Some((rw, rh)) = remembered_preferred {
                            let first = coord_post.apply_display_config(
                                Some(rw),
                                Some(rh),
                                None,
                                None,
                                None,
                                fb,
                            );
                            if (first.current_width, first.current_height) != (rw, rh) {
                                std::thread::sleep(Duration::from_millis(220));
                                coord_post.apply_display_config(
                                    Some(rw),
                                    Some(rh),
                                    None,
                                    None,
                                    None,
                                    fb,
                                )
                            } else {
                                first
                            }
                        } else {
                            coord_post.display_snapshot(fb)
                        }
                    } else {
                        coord_post.display_snapshot(fb)
                    };
                    let mon_list = monitors::refresh_catalog(&cat_ref);
                    if disp_snap.available_modes.is_empty() {
                        disp_snap = coord_post.display_snapshot(fb);
                    }
                    Some((disp_snap, mon_list, reenable_err))
                })
                .await;

                let Some((disp_snap, mon_list, reenable_err)) = post_res.ok().flatten() else {
                    coord_ref.set_installing(false, None);
                    return;
                };
                if cancel_ref.is_cancelled() || tx_ref.is_closed() {
                    coord_ref.set_installing(false, None);
                    return;
                }
                idr_ref.store(true, Ordering::Relaxed);
                epoch_ref.fetch_add(1, Ordering::Relaxed);
                let cur_warn = warn_ref.borrow().clone();
                let msg = if let Some(err_txt) = reenable_err {
                    format!(
                        "虚拟屏驱动已重载完成 (v0.{minor})，但自动恢复独占虚拟屏失败: {err_txt}"
                    )
                } else if is_repair {
                    format!(
                        "虚拟屏驱动已重载完成 (v0.{minor})，2K/4K 预置与物理显卡绑定已生效"
                    )
                } else {
                    format!("虚拟显示器驱动已就绪 (v0.{minor})，现在可直接启用虚拟屏")
                };
                coord_ref.set_installing(false, Some(msg));
                let done_snap = enrich_vdd_snapshot(
                    coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                    cur_warn,
                );
                if !mon_list.is_empty() {
                    let _ = tx_ref.send(ControlMsg::MonitorList(mon_list)).await;
                }
                let _ = tx_ref.send(ControlMsg::DisplayState(disp_snap)).await;
                let _ = tx_ref
                    .send(ControlMsg::VirtualDisplayState(done_snap))
                    .await;
            }
            Err(e) => {
                let prefix = if is_repair {
                    "修复/重载虚拟显示器驱动失败"
                } else {
                    "安装虚拟显示器驱动失败"
                };
                coord_ref.set_installing(false, Some(format!("{prefix}: {e:#}")));
                let done_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                let _ = tx_ref
                    .send(ControlMsg::VirtualDisplayState(done_snap))
                    .await;
            }
        }
    });
}

async fn handle_enable_exclusive_vdd(
    ctx: &ControlContext,
    req_size: Option<(u32, u32)>,
) -> Result<()> {
    let coord_ref = ctx.display_coord.clone();
    let cat_ref = ctx.display_catalog.clone();
    let priv_ref = ctx.privacy_ctrl.clone();
    let hdr_ref = ctx.primary_is_hdr.clone();
    let cancel_ref = ctx.cancel.clone();
    let fb = ctx.current_fallback();

    let (mut vdd_snap, disp_snap, mon_list, deferred) = ctx
        .workers
        .spawn_blocking(move || {
            if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                return (
                    coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                    coord_ref.display_snapshot(fb),
                    Vec::new(),
                    false,
                );
            }
            let was_on_vdd = coord_ref.is_exclusive() || coord_ref.is_auto_fallback_active();
            let (ok, deferred) = match coord_ref.enable_exclusive(req_size) {
                Ok(outcome) => (
                    true,
                    outcome == EnableExclusiveOutcome::DeferredForSecureDesktop,
                ),
                Err(e) => {
                    tracing::warn!("启用独占虚拟屏失败: {e:#}");
                    (false, false)
                }
            };
            if deferred {
                let disp_snap = coord_ref.display_snapshot(fb);
                let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                return (vdd_snap, disp_snap, Vec::new(), true);
            }
            if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                return (
                    coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                    coord_ref.display_snapshot(fb),
                    Vec::new(),
                    false,
                );
            }
            lock_unpoisoned(&priv_ref).refresh_curtain_now();
            let mut disp_snap = if ok {
                if let Some((tw, th)) = req_size {
                    let mut snap = coord_ref.apply_display_config(
                        Some(tw),
                        Some(th),
                        None,
                        None,
                        None,
                        fb,
                    );
                    for wait_ms in [220u64, 420u64] {
                        if (snap.current_width, snap.current_height) == (tw, th)
                            || cancel_ref.is_cancelled()
                            || coord_ref.is_closed()
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(wait_ms));
                        if cancel_ref.is_cancelled() || coord_ref.is_closed() {
                            break;
                        }
                        snap = coord_ref.apply_display_config(
                            Some(tw),
                            Some(th),
                            None,
                            None,
                            None,
                            fb,
                        );
                    }
                    if (snap.current_width, snap.current_height) == (tw, th) {
                        snap.last_notice = Some(if was_on_vdd {
                            format!("已将虚拟屏分辨率切换至 {tw}×{th}")
                        } else {
                            format!(
                                "已自动切换至虚拟屏并适配 {tw}×{th}（断开自动恢复原显示器）"
                            )
                        });
                    }
                    snap
                } else {
                    coord_ref.display_snapshot(fb)
                }
            } else {
                coord_ref.display_snapshot(fb)
            };
            if disp_snap.available_modes.is_empty() {
                disp_snap = coord_ref.display_snapshot(fb);
            }
            let mon_list = monitors::refresh_catalog(&cat_ref);
            let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
            (vdd_snap, disp_snap, mon_list, false)
        })
        .await?;

    if !deferred
        && disp_snap.available_modes.len() <= 1
        && req_size.is_some_and(|(w, h)| w != disp_snap.current_width || h != disp_snap.current_height)
    {
        vdd_snap.last_notice = Some(
            "当前虚拟屏仅暴露单一分辨率，请点击「修复/重载驱动」写入 2K/4K 预置并绑定物理显卡"
                .to_string(),
        );
    }
    let cur_warn = ctx.current_capture_warning();
    let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
    if !deferred {
        ctx.force_idr.store(true, Ordering::Relaxed);
        ctx.display_epoch.fetch_add(1, Ordering::Relaxed);
    }
    if !mon_list.is_empty() {
        let _ = ctx
            .ctrl_out_tx
            .send(ControlMsg::MonitorList(mon_list))
            .await;
    }
    let _ = ctx
        .ctrl_out_tx
        .send(ControlMsg::DisplayState(disp_snap))
        .await;
    let _ = ctx
        .ctrl_out_tx
        .send(ControlMsg::VirtualDisplayState(vdd_snap))
        .await;
    Ok(())
}

async fn handle_set_monitor_resolution(
    ctx: &ControlContext,
    display_id: u32,
    req_w: u32,
    req_h: u32,
) -> Result<()> {
    tracing::info!(
        "主控端请求切换副屏 {} 分辨率 -> {}×{}",
        display_id,
        req_w,
        req_h
    );
    let cat_ref = ctx.display_catalog.clone();
    let coord_ref = ctx.display_coord.clone();
    let hdr_ref = ctx.primary_is_hdr.clone();
    let (mon_list_res, vdd_snap) = ctx
        .workers
        .spawn_blocking(move || {
            let res = monitors::set_monitor_resolution(&cat_ref, display_id, req_w, req_h);
            let notice = match &res {
                Ok(list) => list
                    .iter()
                    .find(|m| m.id == display_id)
                    .map(|m| format!("屏幕 {display_id} 已切换为 {}×{}", m.width, m.height)),
                Err(e) => Some(format!("切换屏幕 {display_id} 分辨率失败: {e:#}")),
            };
            if notice.is_some() {
                coord_ref.set_notice(notice);
            }
            let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
            (res, vdd_snap)
        })
        .await?;
    if let Ok(mon_list) = mon_list_res {
        let _ = ctx
            .ctrl_out_tx
            .send(ControlMsg::MonitorList(mon_list))
            .await;
    }
    if ctx.trusted_session {
        let _ = ctx
            .ctrl_out_tx
            .send(ControlMsg::VirtualDisplayState(vdd_snap))
            .await;
    }
    Ok(())
}

//! Stream 1 高优先级键鼠输入管线与独立纯净 OS 注入线程。
//!
//! 关键不变量：
//! - 平台输入注入器始终运行在独立 OS 线程（绝不使用 Tokio 阻塞池线程，防止 `SetThreadDesktop` 污染线程池）；
//! - 统一监听会话 `CancellationToken`：取消时立刻关闭输入通道唤醒 `blocking_recv()`，注入 `InputEvent::ReleaseAll` 后优雅退出，绝不卡键。

use super::monitors::{self, DisplayInputs};
use crate::now_us;
use anyhow::{Context, Result};
use my_remote_net::quic_transport::QuicConnection;
use my_remote_proto::{read_framed_msg_limited, InputEvent, MouseButton};
#[cfg(not(target_os = "linux"))]
use my_remote_proto::KeymapProfile;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use my_remote_input::{win32::WindowsInjector, InputInjector};
#[cfg(target_os = "macos")]
use my_remote_input::{macos::MacOsInjector, InputInjector};
#[cfg(target_os = "linux")]
use my_remote_input::{linux::LinuxX11Injector, InputInjector};
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use my_remote_input::{DryRunInjector, InputInjector};

pub(super) struct InputPipelineContext {
    #[cfg(not(target_os = "linux"))]
    pub keymap: KeymapProfile,
    pub init_size: (u32, u32),
    pub last_input_us: Arc<AtomicU64>,
    pub left_button_down: Arc<AtomicBool>,
    pub active_desktop_size: Arc<AtomicU64>,
    pub inputs: DisplayInputs,
    /// 当会话处于「手机副屏（ExtendedDisplay）」模式时，主视频流对应的副屏虚拟坐标区域
    pub primary_input_area: Option<monitors::InputArea>,
    pub cancel: CancellationToken,
    #[cfg(target_os = "linux")]
    pub linux_injector: LinuxX11Injector,
}

pub(super) async fn run_input_pipeline(
    conn: &QuicConnection,
    ctx: InputPipelineContext,
) -> Result<()> {
    let mut stream = tokio::select! {
        res = conn.accept_uni() => res?,
        _ = ctx.cancel.cancelled() => return Ok(()),
    };
    let (ev_tx, ev_rx) = mpsc::channel::<InputEvent>(256);

    let cancel_reader = ctx.cancel.clone();
    let reader = tokio::spawn(async move {
        loop {
            let ev = tokio::select! {
                res = read_framed_msg_limited::<_, InputEvent>(&mut stream, 128) => res?,
                _ = cancel_reader.cancelled() => break,
            };
            if ev_tx.send(ev).await.is_err() {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    let (inj_done_tx, injector_task) = tokio::sync::oneshot::channel::<Result<()>>();
    let _ = std::thread::Builder::new()
        .name("lucidesk-win-input".to_string())
        .spawn(move || {
            let run = run_injector_os_thread(ctx, ev_rx);
            let _ = inj_done_tx.send(run);
        });

    let _ = reader.await;
    let _ = injector_task.await;
    Ok(())
}

#[cfg(windows)]
fn run_injector_os_thread(
    ctx: InputPipelineContext,
    mut cur_ev_rx: mpsc::Receiver<InputEvent>,
) -> Result<()> {
    let mut cur_size = ctx.init_size;
    let mut pending_retry: Option<InputEvent> = None;

    loop {
        let cancel_c = ctx.cancel.clone();
        let last_in_c = ctx.last_input_us.clone();
        let left_c = ctx.left_button_down.clone();
        let size_c = ctx.active_desktop_size.clone();
        let inputs_c = ctx.inputs.clone();
        let primary_area_c = ctx.primary_input_area.clone();
        let keymap = ctx.keymap;
        let mut rx_moved = cur_ev_rx;
        let mut retry_moved = pending_retry.take();

        let handle = std::thread::Builder::new()
            .name("lucidesk-win-input-worker".to_string())
            .spawn(move || {
                let mut injector = WindowsInjector::new(keymap, cur_size);
                let mut synced_size = cur_size;
                let mut last_warn: Option<Instant> = None;
                let mut buffered_non_move: Option<InputEvent> = retry_moved.take();
                let mut pointer_display = None;
                let mut pointer_ready = true;

                while let Some(first_ev) = match buffered_non_move.take() {
                    Some(ev) => Some(ev),
                    None => rx_moved.blocking_recv(),
                } {
                    if cancel_c.is_cancelled() {
                        break;
                    }
                    let mut ev = first_ev;
                    if ev.is_absolute_move() {
                        while let Ok(next) = rx_moved.try_recv() {
                            if next.is_absolute_move() {
                                ev = next;
                            } else {
                                buffered_non_move = Some(next);
                                break;
                            }
                        }
                    }
                    if matches!(
                        &ev,
                        InputEvent::MouseButton { pressed: true, .. }
                            | InputEvent::MouseWheel { .. }
                    ) && (!pointer_ready
                        || pointer_display
                            .is_some_and(|id| monitors::input_area(&inputs_c, id).is_none()))
                    {
                        continue;
                    }

                    last_in_c.store(now_us(), Ordering::Relaxed);
                    match &ev {
                        InputEvent::MouseButton {
                            button: MouseButton::Left,
                            pressed,
                        } => left_c.store(*pressed, Ordering::Relaxed),
                        InputEvent::ReleaseAll => left_c.store(false, Ordering::Relaxed),
                        _ => {}
                    }
                    let packed = size_c.load(Ordering::Relaxed);
                    let next_size = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                    if next_size != synced_size && next_size.0 > 0 && next_size.1 > 0 {
                        synced_size = next_size;
                        injector.set_display_size(next_size);
                    }
                    let ev_for_retry = ev.clone();
                    let result = match ev {
                        InputEvent::MouseMoveOnDisplay { display_id, x, y } => {
                            pointer_display = Some(display_id);
                            let result = monitors::input_area(&inputs_c, display_id)
                                .context("副屏已关闭或暂不可用")
                                .and_then(|area| injector.move_on_display(area, x, y));
                            pointer_ready = result.is_ok();
                            result
                        }
                        InputEvent::MouseMoveAbs { x, y } => {
                            pointer_display = None;
                            let result = if let Some(area) = primary_area_c
                                .as_ref()
                                .and_then(|a| *super::lock_unpoisoned(a))
                            {
                                injector.move_on_display(area, x, y)
                            } else {
                                injector.inject(InputEvent::MouseMoveAbs { x, y })
                            };
                            pointer_ready = result.is_ok();
                            result
                        }
                        _ => injector.inject(ev),
                    };
                    if injector.is_desktop_tainted() {
                        tracing::warn!("Windows 输入线程桌面绑定失效，立即重建纯净输入线程...");
                        return Some((rx_moved, synced_size, Some(ev_for_retry)));
                    }
                    if let Err(e) = result {
                        let should_log = last_warn
                            .map(|t| t.elapsed() >= Duration::from_secs(5))
                            .unwrap_or(true);
                        if should_log {
                            tracing::warn!(
                                "键鼠注入被系统拦截（若需控制锁屏/UAC/管理员窗口，请在设置页启用系统服务）: {e:#}"
                            );
                            last_warn = Some(Instant::now());
                        }
                    }
                }
                let _ = injector.inject(InputEvent::ReleaseAll);
                None
            });

        match handle.ok().and_then(|h| h.join().ok()).flatten() {
            Some((rx_back, next_size, retry_ev)) if !ctx.cancel.is_cancelled() => {
                cur_ev_rx = rx_back;
                cur_size = next_size;
                pending_retry = retry_ev;
                std::thread::sleep(Duration::from_millis(40));
            }
            _ => break,
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn run_injector_os_thread(
    ctx: InputPipelineContext,
    mut ev_rx: mpsc::Receiver<InputEvent>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut injector = MacOsInjector::new(ctx.keymap, ctx.init_size);
    #[cfg(target_os = "linux")]
    let mut injector = ctx.linux_injector;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mut injector = DryRunInjector::new(ctx.keymap);

    let mut synced_size = ctx.init_size;
    let mut last_warn: Option<Instant> = None;
    let mut buffered_non_move: Option<InputEvent> = None;
    let mut pointer_display = None;
    let mut pointer_ready = true;

    while let Some(first_ev) = match buffered_non_move.take() {
        Some(ev) => Some(ev),
        None => ev_rx.blocking_recv(),
    } {
        if ctx.cancel.is_cancelled() {
            break;
        }
        let mut ev = first_ev;
        if ev.is_absolute_move() {
            while let Ok(next) = ev_rx.try_recv() {
                if next.is_absolute_move() {
                    ev = next;
                } else {
                    buffered_non_move = Some(next);
                    break;
                }
            }
        }

        if matches!(
            &ev,
            InputEvent::MouseButton { pressed: true, .. } | InputEvent::MouseWheel { .. }
        ) && (!pointer_ready
            || pointer_display
                .is_some_and(|id| monitors::input_area(&ctx.inputs, id).is_none()))
        {
            continue;
        }

        ctx.last_input_us.store(now_us(), Ordering::Relaxed);
        match &ev {
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed,
            } => ctx.left_button_down.store(*pressed, Ordering::Relaxed),
            InputEvent::ReleaseAll => ctx.left_button_down.store(false, Ordering::Relaxed),
            _ => {}
        }
        let packed = ctx.active_desktop_size.load(Ordering::Relaxed);
        let cur_size = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
        if cur_size != synced_size && cur_size.0 > 0 && cur_size.1 > 0 {
            synced_size = cur_size;
            injector.set_display_size(cur_size);
        }
        let result = match ev {
            InputEvent::MouseMoveOnDisplay { display_id, x, y } => {
                pointer_display = Some(display_id);
                let result = monitors::input_area(&ctx.inputs, display_id)
                    .context("副屏已关闭或暂不可用")
                    .and_then(|area| injector.move_on_display(area, x, y));
                pointer_ready = result.is_ok();
                result
            }
            InputEvent::MouseMoveAbs { x, y } => {
                pointer_display = None;
                let result = if let Some(area) = ctx
                    .primary_input_area
                    .as_ref()
                    .and_then(|a| *super::lock_unpoisoned(a))
                {
                    injector.move_on_display(area, x, y)
                } else {
                    injector.inject(InputEvent::MouseMoveAbs { x, y })
                };
                pointer_ready = result.is_ok();
                result
            }
            _ => injector.inject(ev),
        };
        if let Err(e) = result {
            let should_log = last_warn
                .map(|t| t.elapsed() >= Duration::from_secs(5))
                .unwrap_or(true);
            if should_log {
                tracing::warn!("键鼠注入失败: {e:#}");
                last_warn = Some(Instant::now());
            }
        }
    }
    let _ = injector.inject(InputEvent::ReleaseAll);
    Ok(())
}

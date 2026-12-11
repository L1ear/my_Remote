pub mod renderer;

use crate::config::ScaleMode;
use anyhow::{anyhow, ensure, Result};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, Tile444Cache, Tile444Decoder,
};
use my_remote_media::video_codec::{create_video_decoder, Nv12Frame, VideoDecoder};
use my_remote_net::quic_transport::QuicViewerClient;
use my_remote_proto::*;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, Event, MouseScrollDelta, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    keyboard::{KeyCode, PhysicalKey},
    window::{CursorIcon, Fullscreen, WindowBuilder},
};

enum Update {
    Frame,
    Cursor(Option<CursorIcon>),
    Disconnected(String),
}

fn standard_cursor_to_winit(kind: StandardCursor) -> CursorIcon {
    match kind {
        StandardCursor::Default => CursorIcon::Default,
        StandardCursor::Text => CursorIcon::Text,
        StandardCursor::Pointer => CursorIcon::Pointer,
        StandardCursor::Wait => CursorIcon::Wait,
        StandardCursor::Progress => CursorIcon::Progress,
        StandardCursor::Crosshair => CursorIcon::Crosshair,
        StandardCursor::Move => CursorIcon::Move,
        StandardCursor::NotAllowed => CursorIcon::NotAllowed,
        StandardCursor::Help => CursorIcon::Help,
        StandardCursor::ResizeEw => CursorIcon::EwResize,
        StandardCursor::ResizeNs => CursorIcon::NsResize,
        StandardCursor::ResizeNwse => CursorIcon::NwseResize,
        StandardCursor::ResizeNesw => CursorIcon::NeswResize,
        StandardCursor::Grab => CursorIcon::Grab,
        StandardCursor::Grabbing => CursorIcon::Grabbing,
        StandardCursor::VerticalText => CursorIcon::VerticalText,
        StandardCursor::AllScroll => CursorIcon::AllScroll,
        StandardCursor::ZoomIn => CursorIcon::ZoomIn,
        StandardCursor::ZoomOut => CursorIcon::ZoomOut,
    }
}

#[derive(Default)]
struct Frames {
    decoder: Tile444Decoder,
    pending_lossless_rects: Vec<DirtyRect>,
    pending_nv12: Option<(Nv12Frame, Vec<DirtyRect>)>,
    bytes: u64,
}

#[allow(dead_code)]
pub fn union_rect(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    DirtyRect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

/// 根据本机显示器物理像素与远端分辨率，计算舒适的初始窗口尺寸（不超过主屏 82%，绝不超出屏幕）
pub fn compute_comfortable_window_size(
    monitor_px: Option<(u32, u32)>,
    desktop: (u32, u32),
) -> PhysicalSize<u32> {
    let (mon_w, mon_h) = monitor_px.unwrap_or((1920, 1080));
    let max_w = ((mon_w as f32) * 0.82).round().max(800.0);
    let max_h = ((mon_h as f32) * 0.82).round().max(520.0);
    let desk_w = desktop.0.max(1) as f32;
    let desk_h = desktop.1.max(1) as f32;
    let scale = (max_w / desk_w).min(max_h / desk_h).min(1.0);
    let w = (desk_w * scale).round().max(640.0) as u32;
    let h = (desk_h * scale).round().max(400.0) as u32;
    PhysicalSize::new(w, h)
}

pub async fn connect(
    addr: SocketAddr,
    pair: Option<String>,
    limit: u64,
    view_only: bool,
) -> Result<()> {
    let pair = match pair {
        Some(code) => code,
        None => {
            println!("请输入被控端本次启动显示的配对码：");
            let mut code = String::new();
            std::io::stdin().read_line(&mut code)?;
            code
        }
    };
    let (client, token) = QuicViewerClient::from_pairing_code(&pair)?;
    let conn = client.connect(addr).await?;
    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
    let hello = ClientHello {
        protocol_version: DESKTOP_PROTOCOL_VERSION,
        client_name: format!("{:?} Viewer", PlatformOs::current()),
        client_os: PlatformOs::current(),
        auth_token: token.into(),
        preferred_color_mode: ColorMode::BuildToLossless444,
        preferred_keymap: KeymapProfile::Native,
    };
    write_framed_msg(&mut ctrl_tx, &hello).await?;
    let welcome: HostWelcome = read_framed_msg_limited(&mut ctrl_rx, 4096).await?;
    ensure!(
        welcome.accepted,
        "被控端拒绝连接: {}",
        welcome.reason.unwrap_or_default()
    );
    let desktop = (welcome.display_width, welcome.display_height);
    ensure!(
        crate::desktop_size_supported(desktop),
        "不支持的桌面尺寸"
    );
    let events = EventLoopBuilder::<Update>::with_user_event().build()?;
    let primary_monitor = events.primary_monitor();
    let monitor_px = primary_monitor.as_ref().map(|m| (m.size().width, m.size().height));
    let initial_size = compute_comfortable_window_size(monitor_px, desktop);
    let mut wb = WindowBuilder::new()
        .with_title("my_Remote · 等待桌面首帧")
        .with_inner_size(initial_size);
    if let Some(m) = primary_monitor {
        let pos = m.position();
        let ms = m.size();
        let cx = pos.x + ((ms.width.saturating_sub(initial_size.width)) / 2) as i32;
        let cy = pos.y + ((ms.height.saturating_sub(initial_size.height)) / 2) as i32;
        wb = wb.with_position(PhysicalPosition::new(cx, cy));
    }
    let window = Arc::new(wb.build(&events)?);
    let mut renderer = renderer::Renderer::new(window.clone(), desktop).await?;
    let mut scale_mode = ScaleMode::Fit;
    renderer.set_scale_mode(scale_mode);

    let frames = Arc::new(Mutex::new(Frames::default()));
    let (input_tx, mut input_rx) = mpsc::channel(512);
    let net_conn = conn.clone();
    let shared = frames.clone();
    let proxy = events.create_proxy();
    let input_proxy = proxy.clone();
    let ctrl_proxy = proxy.clone();
    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<ControlMsg>(32);
    let ctrl_writer = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if write_framed_msg(&mut ctrl_tx, &msg).await.is_err() {
                break;
            }
        }
    });
    let clipboard_sync = Arc::new(crate::clipboard::ClipboardSyncHandle::start(
        ctrl_out_tx,
        !view_only,
        !view_only,
        "cli-viewer",
    ));
    let clip_for_ctrl = clipboard_sync.clone();
    let clip_for_ui = clipboard_sync.clone();
    let clip_stream_conn = conn.clone();
    let clip_stream_sync = clipboard_sync.clone();
    let clip_stream_task = tokio::spawn(async move {
        if let Ok((mut clip_tx, clip_rx)) = clip_stream_conn.open_bi().await {
            if write_framed_msg(&mut clip_tx, &BiStreamHeader::ClipboardBulk)
                .await
                .is_ok()
            {
                let _ = clip_tx.set_priority(-10);
                if let Err(e) = clip_stream_sync.drive_bulk_io(clip_tx, clip_rx).await {
                    tracing::warn!("剪贴板流式通道异常结束 (cli-viewer): {e:#}");
                }
            }
        }
    });
    let ctrl_reader = tokio::spawn(async move {
        while let Ok(msg) = read_framed_msg_limited::<_, ControlMsg>(
            &mut ctrl_rx,
            crate::clipboard::CONTROL_MSG_MAX_BYTES,
        )
        .await
        {
            match msg {
                ControlMsg::CursorShape(upd) => {
                    let icon = match upd {
                        CursorShapeUpdate::Hidden => None,
                        CursorShapeUpdate::Standard(k) => Some(standard_cursor_to_winit(k)),
                        CursorShapeUpdate::CustomBitmap { .. }
                        | CursorShapeUpdate::CachedCustom(_) => Some(CursorIcon::Default),
                    };
                    let _ = ctrl_proxy.send_event(Update::Cursor(icon));
                }
                ControlMsg::ClipboardText(text) => {
                    clip_for_ctrl.apply_remote_text(text);
                }
                _ => {}
            }
        }
    });
    let input_conn = conn.clone();
    let input_writer = tokio::spawn(async move {
        let result: Result<()> = async {
            const MOUSE_MOVE_HOVER_INTERVAL: Duration = Duration::from_millis(8);
            const MOUSE_MOVE_DRAG_INTERVAL: Duration = Duration::from_millis(16);
            let mut stream = input_conn.open_uni().await?;
            stream.set_priority(10)?;
            let mut pending_move: Option<(i32, i32)> = None;
            let mut last_sent_move: Option<(i32, i32)> = None;
            let mut left_down = false;
            let mut last_move_sent_at = Instant::now() - MOUSE_MOVE_DRAG_INTERVAL;

            loop {
                let move_interval = if left_down {
                    MOUSE_MOVE_DRAG_INTERVAL
                } else {
                    MOUSE_MOVE_HOVER_INTERVAL
                };
                let next_ev = if let Some((px, py)) = pending_move {
                    let due = tokio::time::Instant::from_std(last_move_sent_at + move_interval);
                    tokio::select! {
                        biased;
                        maybe_ev = input_rx.recv() => maybe_ev,
                        _ = tokio::time::sleep_until(due) => {
                            pending_move = None;
                            if last_sent_move != Some((px, py)) {
                                write_framed_msg(&mut stream, &InputEvent::MouseMoveAbs { x: px, y: py }).await?;
                                last_sent_move = Some((px, py));
                                last_move_sent_at = Instant::now();
                            }
                            continue;
                        }
                    }
                } else {
                    input_rx.recv().await
                };

                let Some(event) = next_ev else { break };
                match event {
                    InputEvent::MouseMoveAbs { x, y } => {
                        if pending_move.is_none()
                            && last_sent_move != Some((x, y))
                            && last_move_sent_at.elapsed() >= move_interval
                        {
                            write_framed_msg(&mut stream, &InputEvent::MouseMoveAbs { x, y }).await?;
                            last_sent_move = Some((x, y));
                            last_move_sent_at = Instant::now();
                        } else if last_sent_move != Some((x, y)) {
                            pending_move = Some((x, y));
                        }
                    }
                    other => {
                        match &other {
                            InputEvent::MouseButton {
                                button: MouseButton::Left,
                                pressed,
                            } => left_down = *pressed,
                            InputEvent::ReleaseAll => left_down = false,
                            _ => {}
                        }
                        if let Some((px, py)) = pending_move.take() {
                            if last_sent_move != Some((px, py)) {
                                write_framed_msg(
                                    &mut stream,
                                    &InputEvent::MouseMoveAbs { x: px, y: py },
                                )
                                .await?;
                                last_sent_move = Some((px, py));
                                last_move_sent_at = Instant::now();
                            }
                        }
                        write_framed_msg(&mut stream, &other).await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            let _ = input_proxy.send_event(Update::Disconnected(format!("{e:#}")));
        }
    });
    let net_proxy = Mutex::new(proxy);
    let network = tokio::spawn(async move {
        let video = async {
            let mut stream = net_conn.accept_uni().await?;
            let mut h264_decoder: Option<Box<dyn VideoDecoder>> = None;
            let mut tile_cache = Tile444Cache::new();
            loop {
                let packet: VideoFramePacket = read_framed_msg(&mut stream).await?;
                ensure!(
                    (packet.screen_width, packet.screen_height) == desktop,
                    "远端分辨率已改变，请重新连接"
                );
                let pkt_bytes: u64 = packet.tiles.iter().map(|t| t.data.len() as u64).sum();
                match packet.codec {
                    FrameCodec::H264AnnexB => {
                        let Some(primary) = packet.tiles.first() else {
                            continue;
                        };
                        let hints: Vec<DirtyRect> =
                            packet.tiles[1..].iter().map(|t| t.rect).collect();
                        if h264_decoder.is_none() {
                            h264_decoder = Some(create_video_decoder()?);
                        }
                        let dec = h264_decoder.as_mut().unwrap();
                        dec.configure_dimensions(primary.rect.width, primary.rect.height)?;
                        if let Some(nv12) = dec.decode(&primary.data, packet.timestamp_us)? {
                            let mut frames = shared.lock().unwrap();
                            let wake = frames.pending_nv12.is_none()
                                && frames.pending_lossless_rects.is_empty();
                            let merged_hints = match frames.pending_nv12.take() {
                                Some((_, prev_hints))
                                    if !prev_hints.is_empty() && !hints.is_empty() =>
                                {
                                    let mut all = prev_hints;
                                    all.extend(hints);
                                    all
                                }
                                Some(_) => Vec::new(),
                                None => hints,
                            };
                            if merged_hints.is_empty() {
                                frames.pending_lossless_rects.clear();
                            } else if !frames.pending_lossless_rects.is_empty() {
                                frames.pending_lossless_rects.retain(|r| {
                                    !merged_hints.iter().any(|h| {
                                        r.x < h.x.saturating_add(h.width)
                                            && r.x.saturating_add(r.width) > h.x
                                            && r.y < h.y.saturating_add(h.height)
                                            && r.y.saturating_add(r.height) > h.y
                                    })
                                });
                            }
                            frames.pending_nv12 = Some((nv12, merged_hints));
                            frames.bytes += pkt_bytes;
                            if wake {
                                net_proxy
                                    .lock()
                                    .unwrap()
                                    .send_event(Update::Frame)
                                    .map_err(|_| anyhow!("查看窗口已关闭"))?;
                            }
                        }
                    }
                    FrameCodec::Lossless444BatchZstd => {
                        let (decoded, _stats) =
                            decode_batch_packet_with_cache(&packet, &mut tile_cache)?;
                        let mut frames = shared.lock().unwrap();
                        let wake = frames.pending_nv12.is_none()
                            && frames.pending_lossless_rects.is_empty();
                        frames
                            .decoder
                            .blit_decoded_tiles(desktop.0, desktop.1, &decoded)?;
                        for t in &decoded {
                            frames.pending_lossless_rects.push(t.rect);
                        }
                        frames.bytes += pkt_bytes;
                        if wake && !decoded.is_empty() {
                            net_proxy
                                .lock()
                                .unwrap()
                                .send_event(Update::Frame)
                                .map_err(|_| anyhow!("查看窗口已关闭"))?;
                        }
                    }
                    FrameCodec::Lossless444TileZstd => {
                        let decoded = decode_packet_tiles_parallel(&packet)?;
                        let mut frames = shared.lock().unwrap();
                        let wake = frames.pending_nv12.is_none()
                            && frames.pending_lossless_rects.is_empty();
                        frames
                            .decoder
                            .blit_decoded_tiles(desktop.0, desktop.1, &decoded)?;
                        for t in &decoded {
                            frames.pending_lossless_rects.push(t.rect);
                        }
                        frames.bytes += pkt_bytes;
                        if wake && !decoded.is_empty() {
                            net_proxy
                                .lock()
                                .unwrap()
                                .send_event(Update::Frame)
                                .map_err(|_| anyhow!("查看窗口已关闭"))?;
                        }
                    }
                    other => anyhow::bail!("不支持的编码格式 {:?}", other),
                }
            }
        };
        let result: Result<()> = tokio::select! {
            result = video => result,
            reason = net_conn.closed() => Err(reason.into()),
        };
        if let Err(e) = result {
            let message = net_conn
                .close_reason()
                .map_or_else(|| format!("{e:#}"), |r| r.to_string());
            if let Ok(p) = net_proxy.lock() {
                let _ = p.send_event(Update::Disconnected(message));
            }
        }
    });
    println!(
        "已连接 {}，{}×{}。F10 切换自适应/1:1原画，F11 全屏，Scroll Lock 切换 1:1 平移模式。",
        welcome.host_name, desktop.0, desktop.1
    );
    let result = Arc::new(Mutex::new(None));
    let failure = result.clone();
    let ui_conn = conn.clone();
    let mut focused = window.has_focus();
    let mut ready = false;
    let mut pending_frame = false;
    let mut pan_mode = false;
    let mut origin = [0i32; 2];
    let mut pointer: Option<(f64, f64)> = None;
    let mut shown = 0;
    let mut period_frames = 0;
    let mut since = Instant::now();
    let loop_result = events.run(move |event, target| {
        target.set_control_flow(ControlFlow::WaitUntil(since + Duration::from_secs(1)));
        let fail = |message: String| {
            *failure.lock().unwrap() = Some(message);
            target.exit();
        };
        let send = |event| {
            if !view_only && input_tx.try_send(event).is_err() {
                fail("键鼠发送队列已中断或拥塞".into());
            }
        };
        match event {
            Event::UserEvent(Update::Frame) => window.request_redraw(),
            Event::UserEvent(Update::Cursor(icon)) => match icon {
                Some(ic) => {
                    window.set_cursor_visible(true);
                    window.set_cursor_icon(ic);
                }
                None => window.set_cursor_visible(false),
            },
            Event::UserEvent(Update::Disconnected(reason)) => fail(reason),
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => target.exit(),
                WindowEvent::Focused(value) => {
                    focused = value;
                    if value {
                        clip_for_ui.trigger_immediate_sync();
                    } else {
                        send(InputEvent::ReleaseAll);
                    }
                }
                WindowEvent::Resized(size) => {
                    renderer.resize(size);
                    clamp_origin(&mut origin, desktop, size);
                    renderer.pan(origin[0] as u32, origin[1] as u32);
                    window.request_redraw();
                }
                WindowEvent::RedrawRequested => {
                    let mut frame = frames.lock().unwrap();
                    if let Some((nv12, hints)) = frame.pending_nv12.take() {
                        renderer.upload_nv12(&nv12, &hints);
                        pending_frame = true;
                    }
                    if !frame.pending_lossless_rects.is_empty() {
                        let rects = std::mem::take(&mut frame.pending_lossless_rects);
                        renderer.upload_lossless_rects(frame.decoder.framebuffer_bgra(), &rects);
                        pending_frame = true;
                    }
                    drop(frame);
                    match renderer.draw() {
                        Ok(false) => window.request_redraw(),
                        Ok(true) if pending_frame => {
                            ready = true;
                            pending_frame = false;
                            shown += 1;
                            if shown == 1 {
                                println!("已呈现首帧 {}×{}，4:4:4 自适应渲染", desktop.0, desktop.1);
                            }
                            period_frames += 1;
                            if limit > 0 && shown >= limit {
                                target.exit();
                            }
                        }
                        Err(e) => fail(e.to_string()),
                        _ => {}
                    }
                }
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic: false,
                    ..
                } if focused && ready => {
                    let pressed = event.state == ElementState::Pressed;
                    if event.physical_key == PhysicalKey::Code(KeyCode::F11)
                        && pressed
                        && !event.repeat
                    {
                        if window.fullscreen().is_some() {
                            window.set_fullscreen(None);
                        } else {
                            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                        }
                        send(InputEvent::ReleaseAll);
                    } else if event.physical_key == PhysicalKey::Code(KeyCode::F10)
                        && pressed
                        && !event.repeat
                    {
                        scale_mode = match scale_mode {
                            ScaleMode::Fit => ScaleMode::OneToOne,
                            ScaleMode::OneToOne => ScaleMode::Stretch,
                            ScaleMode::Stretch | ScaleMode::CustomPercent(_) => ScaleMode::Fit,
                        };
                        if !scale_mode.supports_pan() {
                            pan_mode = false;
                        }
                        renderer.set_scale_mode(scale_mode);
                        window.request_redraw();
                    } else if event.physical_key == PhysicalKey::Code(KeyCode::ScrollLock) {
                        if pressed && !event.repeat && scale_mode == ScaleMode::OneToOne {
                            pan_mode = !pan_mode;
                            send(InputEvent::ReleaseAll);
                        }
                    } else if pan_mode {
                        if pressed {
                            match event.physical_key {
                                PhysicalKey::Code(KeyCode::ArrowLeft) => origin[0] -= 128,
                                PhysicalKey::Code(KeyCode::ArrowRight) => origin[0] += 128,
                                PhysicalKey::Code(KeyCode::ArrowUp) => origin[1] -= 128,
                                PhysicalKey::Code(KeyCode::ArrowDown) => origin[1] += 128,
                                _ => return,
                            }
                            clamp_origin(&mut origin, desktop, window.inner_size());
                            renderer.pan(origin[0] as u32, origin[1] as u32);
                            window.request_redraw();
                        }
                    } else if let Some(key) = crate::keyboard::physical_key_to_logical(event.physical_key) {
                        send(InputEvent::Key { key, pressed });
                    }
                }
                WindowEvent::CursorLeft { .. } => pointer = None,
                WindowEvent::CursorMoved { position, .. } => {
                    pointer = Some((position.x, position.y));
                    if focused && ready && !pan_mode {
                        if let Some((x, y)) = renderer::map_window_px_to_remote(
                            (position.x, position.y),
                            window.inner_size(),
                            desktop,
                            scale_mode,
                            origin,
                        ) {
                            send(InputEvent::MouseMoveAbs { x, y });
                        }
                    }
                }
                WindowEvent::MouseInput { state, button, .. } if focused && ready && !pan_mode => {
                    let pressed = state == ElementState::Pressed;
                    if pressed {
                        let Some(pt) = pointer else { return };
                        let Some((x, y)) = renderer::map_window_px_to_remote(
                            pt,
                            window.inner_size(),
                            desktop,
                            scale_mode,
                            origin,
                        ) else {
                            return;
                        };
                        send(InputEvent::MouseMoveAbs { x, y });
                    }
                    use winit::event::MouseButton as B;
                    let button = match button {
                        B::Left => MouseButton::Left,
                        B::Right => MouseButton::Right,
                        B::Middle => MouseButton::Middle,
                        B::Back => MouseButton::Back,
                        B::Forward => MouseButton::Forward,
                        _ => return,
                    };
                    send(InputEvent::MouseButton { button, pressed });
                }
                WindowEvent::MouseWheel { delta, .. } if focused && ready && !pan_mode => {
                    if let Some(pt) = pointer {
                        if let Some((x, y)) = renderer::map_window_px_to_remote(
                            pt,
                            window.inner_size(),
                            desktop,
                            scale_mode,
                            origin,
                        ) {
                            send(InputEvent::MouseMoveAbs { x, y });
                            let (dx, dy) = match delta {
                                MouseScrollDelta::LineDelta(x, y) => {
                                    (x as f64 * 120.0, y as f64 * 120.0)
                                }
                                MouseScrollDelta::PixelDelta(p) => (p.x * 3.0, p.y * 3.0),
                            };
                            send(InputEvent::MouseWheel {
                                dx: -dx.round() as i32,
                                dy: dy.round() as i32,
                            });
                        }
                    }
                }
                _ => {}
            },
            Event::AboutToWait if since.elapsed() >= Duration::from_secs(1) => {
                let seconds = since.elapsed().as_secs_f64();
                let bytes = std::mem::take(&mut frames.lock().unwrap().bytes);
                let mode = if pan_mode {
                    "平移"
                } else if view_only {
                    "只读"
                } else {
                    "控制"
                };
                let scale_label = scale_mode.short_label();
                window.set_title(&format!(
                    "{} · QUIC 已连接 · {mode} · {}×{} {scale_label} · {:.1} ms RTT · {:.0} FPS · {:.2} Mbps",
                    welcome.host_name,
                    desktop.0,
                    desktop.1,
                    ui_conn.rtt().as_secs_f64() * 1000.,
                    period_frames as f64 / seconds,
                    bytes as f64 * 8. / seconds / 1e6
                ));
                since = Instant::now();
                period_frames = 0;
                target.set_control_flow(ControlFlow::WaitUntil(since + Duration::from_secs(1)));
            }
            _ => {}
        }
    });
    conn.close(0u32.into(), b"viewer closed");
    network.abort();
    ctrl_writer.abort();
    ctrl_reader.abort();
    clip_stream_task.abort();
    input_writer.abort();
    drop(clipboard_sync);
    loop_result?;
    if let Some(message) = result.lock().unwrap().take() {
        anyhow::bail!("{message}");
    }
    Ok(())
}

pub fn clamp_origin(origin: &mut [i32; 2], desktop: (u32, u32), size: PhysicalSize<u32>) {
    origin[0] = origin[0].clamp(0, desktop.0.saturating_sub(size.width) as i32);
    origin[1] = origin[1].clamp(0, desktop.1.saturating_sub(size.height) as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_pixels_remain_aligned_after_pan_and_resize() {
        let mut origin = [4000, 4000];
        let desktop = (3840, 2160);
        let win = PhysicalSize::new(1920, 1080);
        clamp_origin(&mut origin, desktop, win);
        assert_eq!(
            renderer::map_window_px_to_remote(
                (1919.0, 1079.0),
                win,
                desktop,
                ScaleMode::OneToOne,
                origin
            ),
            Some((3839, 2159))
        );
        let big = PhysicalSize::new(4000, 2400);
        clamp_origin(&mut origin, desktop, big);
        assert_eq!(origin, [0, 0]);
        assert_eq!(
            renderer::map_window_px_to_remote((12.0, 8.0), big, desktop, ScaleMode::OneToOne, origin),
            Some((12, 8))
        );
        assert_eq!(
            renderer::map_window_px_to_remote((3840.0, 12.0), big, desktop, ScaleMode::OneToOne, origin),
            None
        );
        assert_eq!(
            renderer::map_window_px_to_remote((-1.0, 8.0), big, desktop, ScaleMode::OneToOne, origin),
            None
        );
    }

    #[test]
    fn fit_mode_maps_letterboxed_coordinates_accurately() {
        // 16:9 远端桌面 (2560x1440) 在 1280x900 窗口内居中缩放 -> 应映射为 1280x720, y 偏移 90
        let win = PhysicalSize::new(1280, 900);
        let desktop = (2560, 1440);
        let (dx, dy, dw, dh) = renderer::compute_fit_rect((1280, 900), desktop);
        assert_eq!((dx, dy, dw, dh), (0.0, 90.0, 1280.0, 720.0));
        // 黑边区域点击返回 None
        assert_eq!(
            renderer::map_window_px_to_remote((640.0, 10.0), win, desktop, ScaleMode::Fit, [0, 0]),
            None
        );
        // 左上角和中心点映射精确
        assert_eq!(
            renderer::map_window_px_to_remote((0.0, 90.0), win, desktop, ScaleMode::Fit, [0, 0]),
            Some((0, 0))
        );
        assert_eq!(
            renderer::map_window_px_to_remote((640.0, 450.0), win, desktop, ScaleMode::Fit, [0, 0]),
            Some((1280, 720))
        );
    }

    #[test]
    fn comfortable_window_size_never_exceeds_monitor() {
        let sz = compute_comfortable_window_size(Some((1920, 1080)), (2560, 1440));
        assert!(sz.width <= 1600 && sz.height <= 900);
        assert_eq!(sz.width * 9 / 16, sz.height);
    }

    #[test]
    fn stretch_and_custom_zoom_map_coordinates_accurately() {
        let win = PhysicalSize::new(1920, 1080);
        let desktop = (1920, 1080);
        // 50% 自由缩放居中：960×540 位于 (480, 270)
        assert_eq!(
            renderer::map_window_px_to_remote(
                (479.0, 270.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            None
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (480.0, 270.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            Some((0, 0))
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (960.0, 540.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            Some((960, 540))
        );
        // 150% 放大并平移 (480, 270)：窗口左上角对应远端 (320, 180)
        assert_eq!(
            renderer::map_window_px_to_remote(
                (0.0, 0.0),
                win,
                desktop,
                ScaleMode::CustomPercent(150),
                [480, 270]
            ),
            Some((320, 180))
        );
        // Stretch 铺满：1280×900 铺满 2560×1440，中心点精确映射 (1280, 720)
        assert_eq!(
            renderer::map_window_px_to_remote(
                (640.0, 450.0),
                PhysicalSize::new(1280, 900),
                (2560, 1440),
                ScaleMode::Stretch,
                [0, 0]
            ),
            Some((1280, 720))
        );
    }
}

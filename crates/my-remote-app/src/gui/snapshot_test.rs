use super::*;
use crate::config::{AppConfig, SavedPeer, ScaleMode};
use crate::engine::{
    ConnectedSessionInfo, EngineCommand, EngineHandle, EngineUiSnapshot, FrameBufferState,
    HostServiceStatus, MeshStatus, PeerCardModel, SessionStatus,
};
use crate::updater::UpdateStatus;
use crate::win_service::WindowsServiceState;
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_proto::{ColorMode, LinkMode, PlatformOs, StandardCursor};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn save_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let mut raw = Vec::with_capacity(((width * 4 + 1) * height) as usize);
    for y in 0..height as usize {
        raw.push(0);
        let row = &rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        raw.extend_from_slice(row);
    }

    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunks: Vec<&[u8]> = if raw.is_empty() {
        vec![&[]]
    } else {
        raw.chunks(65535).collect()
    };
    for (i, ch) in chunks.iter().enumerate() {
        let final_flag = if i + 1 == chunks.len() { 1u8 } else { 0u8 };
        zlib.push(final_flag);
        let len = ch.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(ch);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 128);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png).expect("write png");
}

fn dummy_engine(snap: EngineUiSnapshot) -> EngineHandle {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<EngineCommand>();
    EngineHandle {
        cmd_tx,
        state: Arc::new(Mutex::new(snap)),
        frames: Arc::new(Mutex::new(FrameBufferState::default())),
        input_tx: Arc::new(Mutex::new(None)),
        clipboard_sync: Arc::new(Mutex::new(None)),
    }
}

fn mock_populated_snapshot() -> EngineUiSnapshot {
    let mut cfg = AppConfig::default();
    cfg.network_name = "mayn_private_lan".to_string();
    cfg.network_secret = "super_secret_key".to_string();
    cfg.allow_incoming = true;
    cfg.always_on_mesh = false;
    cfg.require_access_password = false;
    cfg.default_scale_mode = ScaleMode::Fit;
    cfg.saved_peers = vec![
        SavedPeer {
            hostname: "OFFICE-PC".to_string(),
            virtual_ipv4: "10.126.126.4".to_string(),
            os_hint: "Windows".to_string(),
            last_rtt_ms: Some(12.0),
        },
        SavedPeer {
            hostname: "iMac-Home".to_string(),
            virtual_ipv4: "10.126.126.5".to_string(),
            os_hint: "macOS".to_string(),
            last_rtt_ms: Some(18.0),
        },
    ];

    EngineUiSnapshot {
        config: cfg,
        is_elevated: true,
        has_embedded_easytier: true,
        win_service_state: WindowsServiceState::NotInstalled,
        mesh_status: MeshStatus::Running {
            virtual_ipv4: Some("10.126.126.1".to_string()),
            my_hostname: "MAYN-DESKTOP".to_string(),
            nat_type: "FullCone".to_string(),
            public_ips: vec![],
            lazy_p2p: true,
            temporary_for_session: false,
        },
        host_status: HostServiceStatus::Listening {
            addr: "10.126.126.1:21180".to_string(),
            require_password: false,
        },
        peers: vec![
            PeerCardModel {
                hostname: "STUDIO-4K".to_string(),
                virtual_ipv4: "10.126.126.2".to_string(),
                os_hint: "Windows".to_string(),
                online: true,
                link_mode: Some(LinkMode::LanDirect),
                rtt_ms: Some(1.8),
                nat_type: "FullCone".to_string(),
                protos: vec!["quic".to_string()],
            },
            PeerCardModel {
                hostname: "MacBook-Pro".to_string(),
                virtual_ipv4: "10.126.126.7".to_string(),
                os_hint: "macOS".to_string(),
                online: true,
                link_mode: Some(LinkMode::P2pDirect),
                rtt_ms: Some(14.0),
                nat_type: "Restricted".to_string(),
                protos: vec!["quic".to_string()],
            },
            PeerCardModel {
                hostname: "dev-ubuntu".to_string(),
                virtual_ipv4: "10.126.126.9".to_string(),
                os_hint: "Linux".to_string(),
                online: true,
                link_mode: Some(LinkMode::P2pDirect),
                rtt_ms: Some(38.0),
                nat_type: "PortRestr".to_string(),
                protos: vec!["quic".to_string()],
            },
            PeerCardModel {
                hostname: "OFFICE-PC".to_string(),
                virtual_ipv4: "10.126.126.4".to_string(),
                os_hint: "Windows".to_string(),
                online: false,
                link_mode: None,
                rtt_ms: Some(12.0),
                nat_type: "-".to_string(),
                protos: vec![],
            },
            PeerCardModel {
                hostname: "iMac-Home".to_string(),
                virtual_ipv4: "10.126.126.5".to_string(),
                os_hint: "macOS".to_string(),
                online: false,
                link_mode: None,
                rtt_ms: Some(18.0),
                nat_type: "-".to_string(),
                protos: vec![],
            },
        ],
        session_status: SessionStatus::Idle,
        toast: None,
        last_doctor_summary: None,
        update_status: UpdateStatus::Idle,
        exit_for_update: false,
    }
}

fn render_offscreen_png(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    ppp: f32,
    logical_w: f32,
    logical_h: f32,
    snap: &EngineUiSnapshot,
    mut setup_state: impl FnMut(&mut UiLocalState),
    out_path: &Path,
) {
    let phys_w = (logical_w * ppp).round() as u32;
    let phys_h = (logical_h * ppp).round() as u32;

    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen_ui"),
        size: wgpu::Extent3d {
            width: phys_w,
            height: phys_h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    let mut egui_renderer = egui_wgpu::Renderer::new(device, format, None, 1);

    let ctx = egui::Context::default();
    theme::configure_fonts(&ctx);
    let mut ui_state = UiLocalState::new(&snap.config);
    ui_state.theme_mode = state::ThemeMode::Dark;
    ui_state.accent = theme::AccentPreset::Blue;
    setup_state(&mut ui_state);

    theme::apply_appearance(
        &ctx,
        if ui_state.effective_light() {
            theme::ThemeKind::Light
        } else {
            theme::ThemeKind::Dark
        },
        ui_state.accent,
    );
    // Ensure theme is configured even when Dark+Blue matches initial atomics
    theme::configure_theme(&ctx);

    let engine = dummy_engine(snap.clone());

    // Run 3 frames so layout measurements (sidebar card height, HUD width, animations) settle
    let mut last_output = None;
    for frame_i in 0..3 {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(logical_w, logical_h),
            )),
            time: Some(frame_i as f64 * 0.5),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);

        let out = ctx.run(raw, |c| {
            render_ui(
                c,
                snap,
                &mut ui_state,
                &engine,
                false,
                Some((phys_w, phys_h)),
                winit::dpi::PhysicalSize::new(phys_w, phys_h),
            );
        });
        for (id, delta) in &out.textures_delta.set {
            egui_renderer.update_texture(device, queue, *id, delta);
        }
        last_output = Some(out);
    }

    let full_output = last_output.unwrap();
    let screen_desc = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [phys_w, phys_h],
        pixels_per_point: ppp,
    };
    let paint_jobs = ctx.tessellate(full_output.shapes, ppp);
    let mut encoder = device.create_command_encoder(&Default::default());
    egui_renderer.update_buffers(device, queue, &mut encoder, &paint_jobs, &screen_desc);

    {
        let draw_desktop = matches!(snap.session_status, SessionStatus::Connected(_));
        let (cr, cg, cb) = if draw_desktop || !ui_state.effective_light() {
            (9u8, 12u8, 18u8)
        } else {
            (243u8, 245u8, 249u8)
        };
        let to_lin = |c: u8| -> f64 {
            let v = (c as f64) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let clear = if format.is_srgb() {
            wgpu::Color {
                r: to_lin(cr),
                g: to_lin(cg),
                b: to_lin(cb),
                a: 1.0,
            }
        } else {
            wgpu::Color {
                r: (cr as f64) / 255.0,
                g: (cg as f64) / 255.0,
                b: (cb as f64) / 255.0,
                a: 1.0,
            }
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("offscreen_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
        });
        egui_renderer.render(&mut pass, &paint_jobs, &screen_desc);
    }

    let padded_bpr = (phys_w * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (padded_bpr * phys_h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::ImageCopyTexture {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::ImageCopyBuffer {
            buffer: &readback,
            layout: wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(padded_bpr),
                rows_per_image: Some(phys_h),
            },
        },
        wgpu::Extent3d {
            width: phys_w,
            height: phys_h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);

    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::Maintain::Wait);
    rx.recv().unwrap().unwrap();

    let mapped = slice.get_mapped_range();
    let is_bgra = matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );
    let mut rgba = vec![0u8; (phys_w * phys_h * 4) as usize];
    for y in 0..phys_h as usize {
        let src = &mapped[y * padded_bpr as usize..y * padded_bpr as usize + (phys_w as usize) * 4];
        let dst = &mut rgba[y * (phys_w as usize) * 4..(y + 1) * (phys_w as usize) * 4];
        if is_bgra {
            for x in 0..phys_w as usize {
                dst[x * 4] = src[x * 4 + 2];
                dst[x * 4 + 1] = src[x * 4 + 1];
                dst[x * 4 + 2] = src[x * 4];
                dst[x * 4 + 3] = 255;
            }
        } else {
            dst.copy_from_slice(src);
            for x in 0..phys_w as usize {
                dst[x * 4 + 3] = 255;
            }
        }
    }
    drop(mapped);
    readback.unmap();
    save_rgba_png(out_path, phys_w, phys_h, &rgba);
}

#[test]
fn ui_snapshot_render() {
    let Ok(out_dir) = std::env::var("UI_SNAPSHOT_DIR") else {
        return;
    };
    let out_dir = Path::new(&out_dir);
    std::fs::create_dir_all(out_dir).unwrap();

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let adapter = pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))
    .expect("gpu adapter");
    let (device, queue) =
        pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None))
            .expect("gpu device");

    let snap = mock_populated_snapshot();
    let fmt = wgpu::TextureFormat::Bgra8Unorm;

    // 1. Dark theme devices
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        |_| {},
        &out_dir.join("after_devices_dark.png"),
    );

    // 2. Light theme devices
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        |s| s.theme_mode = state::ThemeMode::Light,
        &out_dir.join("after_devices_light.png"),
    );

    // 3. Light theme devices + update banner (matches user's exact live scenario)
    let mut upd_snap = snap.clone();
    upd_snap.update_status = UpdateStatus::Available(crate::updater::AvailableUpdate {
        version: "0.3.1".to_string(),
        protocol_version: 1,
        pub_date: "2026-11-29".to_string(),
        notes: "- feat(ui): Lucidesk brand refresh, dark/light themes, and integrated titlebar"
            .to_string(),
        platform_key: "windows-x86_64".to_string(),
        asset: crate::updater::PlatformAsset {
            asset: "my-remote-win-x64.zip".to_string(),
            url: String::new(),
            sha256: String::new(),
            size: 0,
            signature: None,
        },
        release_page_url: String::new(),
        signature_enforced: false,
    });
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &upd_snap,
        |s| s.theme_mode = state::ThemeMode::Light,
        &out_dir.join("after_devices_light_update.png"),
    );

    // 4. Settings appearance tab (Dark & Light)
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        |s| {
            s.tab = state::NavTab::Settings;
            s.settings_tab = state::SettingsTab::Appearance;
            s.draft.dirty = true;
        },
        &out_dir.join("after_settings_dark.png"),
    );
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        |s| {
            s.theme_mode = state::ThemeMode::Light;
            s.tab = state::NavTab::Settings;
            s.settings_tab = state::SettingsTab::Appearance;
            s.draft.dirty = true;
        },
        &out_dir.join("after_settings_light.png"),
    );

    // 5. Connecting modal
    let mut conn_snap = snap.clone();
    conn_snap.session_status = SessionStatus::Connecting {
        target_name: "STUDIO-4K".to_string(),
        target_ip: "10.126.126.2".to_string(),
        stage: "正在触发按需 P2P 打洞并建立加密连接…".to_string(),
    };
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &conn_snap,
        |_| {},
        &out_dir.join("after_connecting_dark.png"),
    );

    // 6. Remote session HUD + stats popover
    let mut sess_snap = snap.clone();
    sess_snap.session_status = SessionStatus::Connected(ConnectedSessionInfo {
        host_name: "STUDIO-4K".to_string(),
        host_ip: "10.126.126.2".to_string(),
        host_os: PlatformOs::Windows,
        desktop_size: (3840, 2160),
        view_only: false,
        color_mode: ColorMode::BuildToLossless444,
        codec_label: "H.264 硬解 + 4:4:4".to_string(),
        rtt_ms: 1.8,
        fps: 60.0,
        mbps: 38.42,
        link_mode: LinkMode::LanDirect,
        display_state: None,
        remote_cursor: ResolvedCursor::Standard(StandardCursor::Default),
    });
    render_offscreen_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &sess_snap,
        |s| {
            s.hud.show_stats = true;
            for v in [2.2, 2.0, 2.4, 1.9, 2.1, 1.8, 2.3, 2.0, 1.9, 1.7, 2.2, 2.6, 2.1, 1.9, 1.8] {
                s.hud.rtt_history.push_back(v);
            }
        },
        &out_dir.join("after_session_dark.png"),
    );
}

fn pollster_block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

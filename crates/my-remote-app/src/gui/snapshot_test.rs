use super::*;
use crate::config::{AppConfig, SavedPeer, ScaleMode};
use crate::engine::{
    ConnectStage, ConnectedSessionInfo, EngineHandle, EngineUiSnapshot, HostServiceStatus,
    InputSender, MeshStatus, PeerCardModel, PendingConnectStatus, ViewerAudioUiState,
};
use crate::updater::UpdateStatus;
use crate::service::WindowsServiceState;
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_proto::{ColorMode, LinkMode, PlatformOs, RemoteMonitor, StandardCursor};
use std::path::Path;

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
    EngineHandle::for_test(snap)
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
            ..SavedPeer::default()
        },
        SavedPeer {
            hostname: "iMac-Home".to_string(),
            virtual_ipv4: "10.126.126.5".to_string(),
            os_hint: "macOS".to_string(),
            last_rtt_ms: Some(18.0),
            ..SavedPeer::default()
        },
    ];

    EngineUiSnapshot {
        config: cfg,
        is_elevated: false,
        has_embedded_easytier: true,
        win_service_state: WindowsServiceState::Running,
        autostart_enabled: true,
        vdd_status: my_remote_media::win_vdd::VirtualDisplayDriverStatus::Ready {
            minor_version: 45,
        },
        vdd_busy: false,
        virtual_mic_ready: false,
        virtual_mic_device_name: None,
        virtual_mic_busy: false,
        local_audio_outputs: Vec::new(),
        local_audio_inputs: Vec::new(),
        mesh_status: MeshStatus::Running {
            virtual_ipv4: Some("10.126.126.1".to_string()),
            my_hostname: "MAYN-DESKTOP".to_string(),
            nat_type: "FullCone".to_string(),
            public_ips: vec![],
            lazy_p2p: true,
            temporary_for_session: false,
        },
        host_status: HostServiceStatus::SystemServiceManaged {
            addr: Some("10.126.126.1:21180".to_string()),
            under_control_client: None,
        },
        share_status: crate::assistance::ShareStatus::Idle,
        mobile: Default::default(),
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
                hostname: "OFFICE-PC".to_string(),
                virtual_ipv4: "10.126.126.4".to_string(),
                os_hint: "Windows".to_string(),
                online: false,
                link_mode: None,
                rtt_ms: Some(12.0),
                nat_type: "-".to_string(),
                protos: vec![],
            },
        ],
        sessions: Vec::new(),
        pending_connect: None,
        toast: None,
        last_doctor_summary: None,
        update_status: UpdateStatus::Idle,
        exit_for_update: false,
    }
}

fn mock_connected_info() -> ConnectedSessionInfo {
    ConnectedSessionInfo {
        session_id: 1,
        host_name: "STUDIO-4K".to_string(),
        host_ip: "10.126.126.2".to_string(),
        host_os: PlatformOs::Windows,
        desktop_size: (3840, 2160),
        view_only: false,
        assisted: false,
        color_mode: ColorMode::BuildToLossless444,
        codec_label: "H.264 硬解 + 4:4:4".to_string(),
        rtt_ms: 1.8,
        fps: 60.0,
        mbps: 38.42,
        link_mode: LinkMode::LanDirect,
        telemetry: crate::engine::NetworkTelemetry {
            jitter_ms: 0.4,
            loss_rate_pct: 0.0,
            decode_ms: 2.1,
            rx_total_mbps: 38.9,
            tx_kbps: 46.0,
            total_rx_bytes: 186 * 1024 * 1024,
            total_tx_bytes: 2 * 1024 * 1024,
            cwnd_kb: 512,
            mtu: 1280,
            congestion_delta: 0,
            session_secs: 642,
            host_loss_reported: true,
        },
        display_state: None,
        privacy_state: None,
        virtual_display_state: Some(my_remote_proto::RemoteVirtualDisplayState {
            supported: true,
            driver_ready: true,
            driver_installing: false,
            driver_version: Some("v0.45".to_string()),
            mode: my_remote_proto::VirtualDisplayMode::Off,
            virtual_count: 0,
            max_virtual_displays: 3,
            can_install_driver: true,
            primary_is_hdr: false,
            last_notice: None,
        }),
        audio_state: None,
        local_audio: ViewerAudioUiState::default(),
        supports_audio: true,
        auto_exclusive_virtual_display: false,
        supports_secondary_resolution: true,
        monitors: Vec::new(),
        display_streams: Default::default(),
        stream_qualities: Some(Default::default()),
        remote_cursor: ResolvedCursor::Standard(StandardCursor::Default),
        clipboard_transfer: None,
        file_transfer: None,
    }
}

fn mock_multi_monitor_info() -> ConnectedSessionInfo {
    let mut info = mock_connected_info();
    info.monitors.push(RemoteMonitor {
        id: 2,
        width: 2560,
        height: 1440,
    });
    info
}

#[test]
fn hub_ipc_payload_and_initial_html_roundtrip_cleanly() {
    let mut snap = mock_populated_snapshot();
    snap.config.assistance_server = "https://assist.example.test".into();
    snap.toast = Some(("已保存网络配置并同步守护服务 </script>".to_string(), false));
    snap.pending_connect = Some(PendingConnectStatus::Connecting {
        session_id: 1,
        target_name: "STUDIO-4K".to_string(),
        target_ip: "10.126.126.2".to_string(),
        stage: "正在触发按需 P2P 打洞并建立加密连接…".to_string(),
        stage_kind: ConnectStage::PunchingP2p,
        assisted: false,
    });

    let payload = ipc::build_hub_payload(
        &snap,
        state::ThemeMode::System,
        true,
        theme::AccentPreset::Cyan,
        false,
        true,
    );
    assert_eq!(payload.theme_mode, "system");
    assert_eq!(payload.effective_theme, "light");
    assert_eq!(payload.accent, "cyan");
    assert_eq!(payload.peers.len(), 3);
    assert_eq!(payload.config.assistance_endpoint, "https://assist.example.test");
    assert!(matches!(payload.share, crate::assistance::ShareStatus::Idle));
    assert!(matches!(
        payload.pending_connect,
        Some(ipc::PendingConnectDto::Connecting { active_step: 1, .. })
    ));

    let html = webview_hub::render_initial_hub_html(&payload);
    assert!(!html.contains("{{INIT_THEME_CLASS}}"));
    assert!(!html.contains("{{INIT_ACCENT_CLASS}}"));
    assert!(!html.contains("{{INIT_PLAT_CLASS}}"));
    assert!(!html.contains("{{BRAND_ICON_URI}}"));
    assert!(!html.contains("{{INITIAL_SCRIPT}}"));
    assert!(html.contains("window.__ANDROID_DOWNLOAD__ = {"));
    assert!(html.contains("data-banner-act=\"file-transfer\""));
    assert!(html.contains("c.file_transfer_available"));
    assert!(html.contains("id=\"rowAutostart\""));
    assert!(html.contains("id=\"scardVirtualDisplay\""));
    assert!(html.contains("id=\"scardRemoteAudio\""));
    assert!(html.contains("id=\"modalCertChanged\""));
    assert!(html.contains("id=\"modalHostBusy\""));
    assert!(html.contains("id=\"phoneExtStartBtn\""));
    assert!(html.contains("disconnect_local_incoming"));
    assert!(payload.autostart_enabled);
    assert!(payload.virtual_display.ready);
    assert_eq!(payload.virtual_display.badge_text, "已就绪 (v0.45)");
    assert!(payload.config.auto_virtual_display);
    // 确保内联 JSON 中的 `</script>` 被安全转义为 `<\/script>`，绝不截断脚本块
    assert!(html.contains("<\\/script>"));
    assert!(html.contains("data:image/svg+xml;base64,"));

    // 校验设备证书指纹变更弹窗 DTO 序列化契约
    let mut cert_snap = mock_populated_snapshot();
    cert_snap.pending_connect = Some(PendingConnectStatus::CertChanged {
        target_name: "qws-MacBook-Air.local".to_string(),
        target_ip: "10.126.126.1".to_string(),
        view_only: true,
    });
    let cert_payload = ipc::build_hub_payload(
        &cert_snap,
        state::ThemeMode::Dark,
        false,
        theme::AccentPreset::Blue,
        false,
        true,
    );
    assert!(matches!(
        cert_payload.pending_connect,
        Some(ipc::PendingConnectDto::CertChanged {
            ref target_name,
            ref target_ip,
            view_only: true,
        }) if target_name == "qws-MacBook-Air.local" && target_ip == "10.126.126.1"
    ));
    let cert_json = serde_json::to_string(&cert_payload.pending_connect).unwrap();
    assert!(cert_json.contains("\"kind\":\"cert_changed\""));

    // 校验目标主机已被其他设备远控（抢占/断开）弹窗与多会话列表序列化契约
    let mut busy_snap = mock_populated_snapshot();
    busy_snap.sessions = vec![mock_connected_info()];
    busy_snap.pending_connect = Some(PendingConnectStatus::HostBusy {
        target_name: "MacBook-Pro".to_string(),
        target_ip: "10.126.126.7".to_string(),
        view_only: false,
        occupied_by: "OTHER-LAPTOP".to_string(),
        access_password: Some("123456".to_string()),
    });
    let busy_payload = ipc::build_hub_payload(
        &busy_snap,
        state::ThemeMode::Dark,
        false,
        theme::AccentPreset::Blue,
        false,
        true,
    );
    assert_eq!(busy_payload.sessions.len(), 1);
    assert_eq!(busy_payload.sessions[0].session_id, 1);
    assert_eq!(busy_payload.peers[0].connected_session_id, Some(1));
    assert!(matches!(
        busy_payload.pending_connect,
        Some(ipc::PendingConnectDto::HostBusy {
            ref occupied_by,
            has_password: true,
            ..
        }) if occupied_by == "OTHER-LAPTOP"
    ));
    let busy_json = serde_json::to_string(&busy_payload.pending_connect).unwrap();
    assert!(busy_json.contains("\"kind\":\"host_busy\""));
    assert!(busy_json.contains("OTHER-LAPTOP"));
    assert!(!busy_json.contains("123456"));
}

/// 将主工作台 Hub 在多种典型状态下的首帧 HTML 导出到 `UI_SNAPSHOT_DIR/hub_*.html`，
/// 供无头浏览器截图做视觉回归（未设置环境变量时直接跳过）。
#[test]
fn hub_html_preview_dump() {
    let Ok(out_dir) = std::env::var("UI_SNAPSHOT_DIR") else {
        return;
    };
    let out_dir = Path::new(&out_dir);
    std::fs::create_dir_all(out_dir).unwrap();

    let dump = |name: &str, snap: &EngineUiSnapshot, light: bool| {
        let payload = ipc::build_hub_payload(
            snap,
            if light {
                state::ThemeMode::Light
            } else {
                state::ThemeMode::Dark
            },
            light,
            theme::AccentPreset::Blue,
            false,
            true,
        );
        let html = webview_hub::render_initial_hub_html(&payload);
        std::fs::write(out_dir.join(format!("hub_{name}.html")), html).unwrap();
    };

    let populated = mock_populated_snapshot();
    dump("devices_light", &populated, true);
    dump("devices_dark", &populated, false);

    let mut connected = mock_populated_snapshot();
    connected.sessions = vec![mock_connected_info()];
    connected.update_status = UpdateStatus::Downloading {
        version: "0.16.0".into(),
        downloaded: 18 * 1024 * 1024,
        total: 42 * 1024 * 1024,
    };
    dump("connected_light", &connected, true);

    let mut empty = mock_populated_snapshot();
    empty.config.network_name.clear();
    empty.config.network_secret.clear();
    empty.config.saved_peers.clear();
    empty.peers.clear();
    empty.mesh_status = MeshStatus::Stopped;
    dump("empty_light", &empty, true);

    let mut connecting = mock_populated_snapshot();
    connecting.pending_connect = Some(PendingConnectStatus::Connecting {
        session_id: 2,
        target_name: "STUDIO-4K".to_string(),
        target_ip: "10.126.126.2".to_string(),
        stage: "正在触发按需 P2P 打洞并建立加密连接…".to_string(),
        stage_kind: ConnectStage::PunchingP2p,
        assisted: false,
    });
    dump("connecting_dark", &connecting, false);
}

#[test]
fn web_ipc_commands_deserialize_all_variants() {
    let cmds = [
        r#"{"cmd":"ready"}"#,
        r#"{"cmd":"window_drag"}"#,
        r#"{"cmd":"window_resize","dir":"se"}"#,
        r#"{"cmd":"window_minimize"}"#,
        r#"{"cmd":"window_toggle_maximize"}"#,
        r#"{"cmd":"window_close"}"#,
        r#"{"cmd":"set_theme_mode","mode":"light"}"#,
        r#"{"cmd":"set_accent","accent":"purple"}"#,
        r#"{"cmd":"set_accent","accent":"pink"}"#,
        r#"{"cmd":"set_accent","accent":"graphite"}"#,
        r#"{"cmd":"set_net_overlay_prefs","show":true,"style":"card"}"#,
        r#"{"cmd":"set_net_overlay_prefs","show":false,"style":"single"}"#,
        r#"{"cmd":"copy_text","text":"10.126.126.1"}"#,
        r#"{"cmd":"focus_session_window"}"#,
        r#"{"cmd":"focus_session_window","session_id":1}"#,
        r#"{"cmd":"open_file_transfer"}"#,
        r#"{"cmd":"open_file_transfer","session_id":1}"#,
        r#"{"cmd":"toggle_allow_incoming","enabled":true}"#,
        r#"{"cmd":"toggle_always_on_mesh","enabled":false}"#,
        r#"{"cmd":"run_quick_doctor"}"#,
        r#"{"cmd":"connect_peer","target_name":"PC","target_ip":"10.126.126.2","view_only":false,"access_password":null}"#,
        r#"{"cmd":"connect_peer","target_name":"PC","target_ip":"10.126.126.2","view_only":false,"access_password":"123","force_takeover":true}"#,
        r#"{"cmd":"disconnect_remote_controller","target_name":"PC","target_ip":"10.126.126.2","access_password":null}"#,
        r#"{"cmd":"disconnect_local_incoming"}"#,
        r#"{"cmd":"start_assistance"}"#,
        r#"{"cmd":"start_mobile_pairing"}"#,
        r#"{"cmd":"approve_mobile"}"#,
        r#"{"cmd":"cancel_mobile"}"#,
        r#"{"cmd":"revoke_mobile","id":"phone-id"}"#,
        r#"{"cmd":"start_lan_pairing"}"#,
        r#"{"cmd":"start_lan_extended_display"}"#,
        r#"{"cmd":"connect_assistance","code":"01234567"}"#,
        r#"{"cmd":"allow_assistance"}"#,
        r#"{"cmd":"stop_assistance"}"#,
        r#"{"cmd":"disconnect_session","session_id":1}"#,
        r#"{"cmd":"disconnect_all_sessions"}"#,
        r#"{"cmd":"cancel_pending_connect"}"#,
        r#"{"cmd":"dismiss_password_prompt"}"#,
        r#"{"cmd":"dismiss_host_busy"}"#,
        r#"{"cmd":"dismiss_toast"}"#,
        r#"{"cmd":"remove_saved_peer","virtual_ipv4":"10.126.126.4"}"#,
        r#"{"cmd":"install_service","draft":null}"#,
        r#"{"cmd":"uninstall_service"}"#,
        r#"{"cmd":"set_autostart","enabled":true}"#,
        r#"{"cmd":"install_virtual_display_driver"}"#,
        r#"{"cmd":"uninstall_virtual_display_driver"}"#,
        r#"{"cmd":"install_virtual_mic_driver"}"#,
        r#"{"cmd":"check_for_updates","draft":null}"#,
        r#"{"cmd":"install_available_update"}"#,
    ];
    for raw in cmds {
        let parsed: ipc::WebIpcCommand = serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("failed to parse `{raw}`: {e}"));
        let _ = format!("{parsed:?}");
    }

    let draft_json = r#"{
        "cmd": "save_config",
        "draft": {
            "network_name": "my_lan",
            "network_secret": "s3cr3t",
            "virtual_ipv4": "10.126.126.8",
            "bootstrap_peers_text": "tcp://a:11010\ntcp://b:11010\n",
            "require_access_password": true,
            "access_password": "888888",
            "desktop_port": 21180,
            "assistance_server": "https://assist.example.com",
            "default_scale_mode": "1:1",
            "auto_check_updates": true,
            "update_repo": "owner/repo",
            "update_mirror_prefix": "",
            "close_to_tray": true
        }
    }"#;
    let parsed: ipc::WebIpcCommand = serde_json::from_str(draft_json).expect("parse save_config");
    if let ipc::WebIpcCommand::SaveConfig { draft, silent } = parsed {
        assert!(!silent);
        let applied = draft.apply_into(&AppConfig::default());
        assert_eq!(applied.network_name, "my_lan");
        assert_eq!(applied.bootstrap_peers.len(), 2);
        assert_eq!(applied.default_scale_mode, ScaleMode::OneToOne);
        assert!(applied.require_access_password);
        assert!(!applied.privacy_mode_default);
        assert!(!applied.auto_lock_on_disconnect);
        assert_eq!(applied.assistance_endpoint(), "https://assist.example.com");
    } else {
        panic!("expected SaveConfig");
    }

    let draft_with_privacy = r#"{
        "cmd": "save_config",
        "silent": true,
        "draft": {
            "network_name": "office_lan",
            "network_secret": "sec",
            "virtual_ipv4": "",
            "bootstrap_peers_text": "",
            "require_access_password": false,
            "access_password": "",
            "desktop_port": 21180,
            "default_scale_mode": "fit",
            "auto_check_updates": true,
            "update_repo": "",
            "update_mirror_prefix": "",
            "close_to_tray": true,
            "privacy_mode_default": true,
            "auto_lock_on_disconnect": true
        }
    }"#;
    let parsed_priv: ipc::WebIpcCommand =
        serde_json::from_str(draft_with_privacy).expect("parse privacy draft");
    if let ipc::WebIpcCommand::SaveConfig { draft, silent } = parsed_priv {
        assert!(silent);
        let applied = draft.apply_into(&AppConfig::default());
        assert!(applied.privacy_mode_default);
        assert!(applied.auto_lock_on_disconnect);
    } else {
        panic!("expected SaveConfig");
    }

    // 验证逐设备会话偏好（隐私屏保、断连锁屏、画质、缩放、热键透传）序列化往返与新会话继承
    let mut cfg_peer = AppConfig::default();
    cfg_peer.upsert_saved_peer("WIN-WORKSTATION", "10.126.126.8", "Windows", Some(9.5));
    {
        let p = cfg_peer.find_saved_peer_mut("10.126.126.8").unwrap();
        p.privacy_curtain = Some(true);
        p.auto_lock_on_disconnect = Some(true);
        p.scale_mode = Some(ScaleMode::CustomPercent(125));
        p.color_mode = Some(my_remote_proto::ColorMode::Yuv444);
        p.capture_hotkeys = Some(false);
        p.drag_wireframe = Some(true);
        p.restore_display_on_disconnect = Some(false);
    }
    let json = serde_json::to_string(&cfg_peer).unwrap();
    let reloaded: AppConfig = serde_json::from_str(&json).unwrap();
    let rp = reloaded.find_saved_peer("10.126.126.8").unwrap();
    assert_eq!(rp.privacy_curtain, Some(true));
    assert_eq!(rp.auto_lock_on_disconnect, Some(true));
    assert_eq!(rp.color_mode, Some(my_remote_proto::ColorMode::Yuv444));
    assert_eq!(rp.drag_wireframe, Some(true));
    assert_eq!(rp.restore_display_on_disconnect, Some(false));

    let appearance = state::AppearanceState {
        theme_mode: state::ThemeMode::Dark,
        accent: theme::AccentPreset::Blue,
        system_dark: true,
    };
    let sess_ui = state::UiLocalState::new_session(&reloaded, Some("10.126.126.8"), appearance);
    assert_eq!(sess_ui.scale_mode, ScaleMode::CustomPercent(125));
    assert!(!sess_ui.capture_hotkeys);
}

#[test]
fn headless_session_privacy_popover_smoke_test() {
    let snap = mock_populated_snapshot();
    let mut info = mock_connected_info();
    info.privacy_state = Some(my_remote_proto::RemotePrivacyState {
        supports_privacy_curtain: true,
        supports_auto_lock: true,
        privacy_curtain_enabled: true,
        privacy_curtain_active: true,
        auto_lock_on_disconnect: true,
        last_notice: Some("已在 2 块物理屏幕开启隐私遮挡".to_string()),
    });
    let engine = dummy_engine(snap.clone());
    let ctx = egui::Context::default();
    theme::configure_fonts(&ctx);
    theme::configure_theme(&ctx);
    let appearance = state::AppearanceState {
        theme_mode: state::ThemeMode::Dark,
        accent: theme::AccentPreset::Cyan,
        system_dark: true,
    };
    let mut ui_state =
        state::UiLocalState::new_session(&snap.config, Some(&info.host_ip), appearance);
    ui_state
        .hud
        .set_popover(state::HudPopover::Privacy, true);

    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1180.0, 740.0),
        )),
        time: Some(1.0),
        ..Default::default()
    };
    let out = ctx.run(raw.clone(), |c| {
        render_session_overlay(
            c,
            &info,
            &mut ui_state,
            &engine,
            false,
            Some((2560, 1440)),
            PhysicalSize::new(1180, 740),
        );
    });
    assert!(!out.shapes.is_empty());

    // 同时覆盖 macOS 被控端下的隐私屏保浮层与顶栏入口渲染
    info.host_os = PlatformOs::MacOs;
    ui_state
        .hud
        .set_popover(state::HudPopover::Privacy, true);
    let out_mac = ctx.run(raw, |c| {
        render_session_overlay(
            c,
            &info,
            &mut ui_state,
            &engine,
            false,
            Some((3420, 2214)),
            PhysicalSize::new(1180, 740),
        );
    });
    assert!(!out_mac.shapes.is_empty());
}

#[test]
fn session_hud_focus_keeps_system_shortcut_capture_enabled() {
    let ctx = egui::Context::default();
    ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("display_popover_button")));
    assert!(ctx.wants_keyboard_input());

    let mut session = state::UiLocalState::new_session(
        &AppConfig::default(),
        None,
        state::AppearanceState {
            theme_mode: state::ThemeMode::Dark,
            accent: theme::AccentPreset::Blue,
            system_dark: true,
        },
    );
    assert!(session.captures_system_hotkeys(false));
    assert!(!session.captures_system_hotkeys(true));

    session.capture_hotkeys = false;
    assert!(!session.captures_system_hotkeys(false));
    session.capture_hotkeys = true;
    session.pan_mode = true;
    assert!(!session.captures_system_hotkeys(false));
    session.pan_mode = false;
    session.focused = false;
    assert!(!session.captures_system_hotkeys(false));
}

#[test]
fn input_tx_rwlock_allows_concurrent_hook_and_gui_reads() {
    let snap = mock_populated_snapshot();
    let engine = dummy_engine(snap);
    let handles = std::sync::Arc::new(crate::engine::SessionHandles::new());
    engine
        .session_handles
        .write()
        .unwrap()
        .insert(1, handles.clone());
    engine.set_focused_session(Some(1));
    let (tx, _move_rx, mut reliable_rx) = InputSender::channel(8);
    *handles.input_tx.write().unwrap() = Some(tx);

    // 模拟 GUI 线程持有读锁发鼠标移动时，低级键盘钩子线程仍可无阻塞获取读锁并发送 Ctrl+T
    let gui_read = handles.input_tx.read().unwrap();
    let hook_read = handles
        .input_tx
        .try_read()
        .expect("hook try_read must not contend with GUI read lock");
    let hook_tx = hook_read.as_ref().unwrap();
    hook_tx.send(my_remote_proto::InputEvent::Key {
        key: my_remote_proto::LogicalKey::ControlLeft,
        pressed: true,
    });
    hook_tx.send(my_remote_proto::InputEvent::Key {
        key: my_remote_proto::LogicalKey::Char('t'),
        pressed: true,
    });
    drop(hook_read);
    drop(gui_read);

    assert_eq!(
        reliable_rx.try_recv().unwrap(),
        my_remote_proto::InputEvent::Key {
            key: my_remote_proto::LogicalKey::ControlLeft,
            pressed: true,
        }
    );
    assert_eq!(
        reliable_rx.try_recv().unwrap(),
        my_remote_proto::InputEvent::Key {
            key: my_remote_proto::LogicalKey::Char('t'),
            pressed: true,
        }
    );
}

#[test]
fn headless_session_hud_layout_and_mip_atlas_smoke_test() {
    let snap = mock_populated_snapshot();
    let mut info = mock_connected_info();
    info.clipboard_transfer = Some(crate::clipboard::ClipboardTransferProgress {
        transfer_id: 1,
        direction: crate::clipboard::TransferDirection::Download,
        kind: crate::clipboard::TransferKind::Files,
        label: "design_assets.zip 等 3 项".to_string(),
        transferred_bytes: 18 * 1024 * 1024,
        total_bytes: 40 * 1024 * 1024,
        completed: false,
        error: None,
    });
    let engine = dummy_engine(snap.clone());
    let ctx = egui::Context::default();
    theme::configure_fonts(&ctx);
    theme::configure_theme(&ctx);

    let appearance = state::AppearanceState {
        theme_mode: state::ThemeMode::Dark,
        accent: theme::AccentPreset::Blue,
        system_dark: true,
    };
    let mut ui_state =
        state::UiLocalState::new_session(&snap.config, Some(&info.host_ip), appearance);
    ui_state.hud.set_popover(state::HudPopover::Stats, true);

    // 分别在 100% / 125% / 200% DPI 下跑通多级图标图集 (16/32/64) 与物理像素对齐布局
    for ppp in [1.0_f32, 1.25, 2.0] {
        let phys_w = (1180.0 * ppp).round() as u32;
        let phys_h = (740.0 * ppp).round() as u32;
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1180.0, 740.0),
            )),
            time: Some(0.5),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);

        let out = ctx.run(raw, |c| {
            render_session_overlay(
                c,
                &info,
                &mut ui_state,
                &engine,
                false,
                Some((phys_w, phys_h)),
                winit::dpi::PhysicalSize::new(phys_w, phys_h),
            );
        });
        assert!(!out.shapes.is_empty());
    }
}

#[test]
fn win11_chrome_disables_border_and_rounding_when_fullscreen_or_maximized() {
    assert_eq!(
        win11_window_chrome_attrs(false, false),
        (1, DWMWCP_ROUND, WIN11_BORDER_DARK_COLORREF)
    );
    assert_eq!(
        win11_window_chrome_attrs(true, false),
        (0, DWMWCP_ROUND, WIN11_BORDER_LIGHT_COLORREF)
    );
    assert_eq!(
        win11_window_chrome_attrs(false, true),
        (1, DWMWCP_DONOTROUND, DWMWA_COLOR_NONE)
    );
    assert_eq!(
        win11_window_chrome_attrs(true, true),
        (0, DWMWCP_DONOTROUND, DWMWA_COLOR_NONE)
    );
}

#[test]
fn display_tabs_handle_click_drag_and_close_in_windowed_and_fullscreen_modes() {
    let snap = mock_populated_snapshot();
    let info = mock_multi_monitor_info();
    let engine = dummy_engine(snap.clone());
    for fullscreen in [false, true] {
        let ctx = egui::Context::default();
        theme::configure_fonts(&ctx);
        theme::configure_theme(&ctx);
        let mut state = state::UiLocalState::new_session(
            &snap.config,
            None,
            state::AppearanceState {
                theme_mode: state::ThemeMode::Dark,
                accent: theme::AccentPreset::Blue,
                system_dark: true,
            },
        );
        // Explicit settings keep this independent of the user's saved HUD preferences.
        state.hud.expanded = true;
        state.hud.auto_hide_fullscreen = true;
        let run = |state: &mut state::UiLocalState, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 420.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    render_session_overlay(
                        ctx,
                        &info,
                        state,
                        &engine,
                        fullscreen,
                        Some((2560, 1440)),
                        PhysicalSize::new(640, 420),
                    );
                },
            )
        };
        for _ in 0..3 {
            run(
                &mut state,
                vec![egui::Event::PointerMoved(egui::pos2(320.0, 3.0))],
            );
        }
        let output = run(&mut state, Vec::new());
        let tab_center = |output: &egui::FullOutput, name: &str| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == name => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
        };
        let main = tab_center(&output, "屏幕 1").expect("primary display tab");
        let secondary = tab_center(&output, "屏幕 2").expect("secondary display tab");
        assert!(secondary.x > main.x);
        if !fullscreen {
            assert!(main.x < 130.0);
        }
        assert!(
            secondary.y
                < if fullscreen {
                    80.0
                } else {
                    chrome::SESSION_BAR_H
                }
        );
        let mouse_button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let close = secondary + egui::vec2(secondary.x - main.x - 62.0, 0.0);
        let outside_window = egui::pos2(760.0, 140.0);
        let scenarios = [
            (secondary, secondary, Some(DisplayTabAction::Select(2))),
            (close, close, Some(DisplayTabAction::Close(2))),
            (secondary, main, None),
            (
                main,
                outside_window,
                Some(DisplayTabAction::Detach {
                    id: 1,
                    drop: Some(PhysicalPosition::new(760, 140)),
                }),
            ),
            (
                secondary,
                egui::pos2(370.0, 190.0),
                Some(DisplayTabAction::Detach { id: 2, drop: None }),
            ),
        ];
        for (start, end, expected) in scenarios {
            run(
                &mut state,
                vec![egui::Event::PointerMoved(egui::pos2(320.0, 3.0))],
            );
            run(&mut state, vec![egui::Event::PointerMoved(start)]);
            run(&mut state, vec![mouse_button(start, true)]);
            run(&mut state, vec![egui::Event::PointerMoved(end)]);
            run(&mut state, vec![mouse_button(end, false)]);
            assert_eq!(
                state.display_tab_action.take(),
                expected,
                "fullscreen={fullscreen}, {start:?} to {end:?}"
            );
            assert!(state.window_cmd.is_none());
            assert!(!state.hud.is_popover_open(state::HudPopover::Display));
        }

        state.display_tabs.as_mut().unwrap().hide(2);
        let output = run(
            &mut state,
            vec![egui::Event::PointerMoved(egui::pos2(320.0, 3.0))],
        );
        assert!(tab_center(&output, "屏幕 2").is_none());
        let plus = tab_center(&output, "+").expect("reopen button");
        let button_fill = |output: &egui::FullOutput| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect)
                    if rect.rect.size() == egui::vec2(26.0, 22.0) && rect.rect.contains(plus) =>
                {
                    Some(rect.fill)
                }
                _ => None,
            })
        };
        let hover = run(&mut state, vec![egui::Event::PointerMoved(plus)]);
        let pressed = run(&mut state, vec![mouse_button(plus, true)]);
        assert_ne!(button_fill(&hover), button_fill(&pressed));
        run(&mut state, vec![mouse_button(plus, false)]);
        let output = run(&mut state, Vec::new());
        assert!(display_tabs::is_menu_open(&ctx));
        assert_ne!(button_fill(&hover), button_fill(&output));
        let item = tab_center(&output, "屏幕 2 · 2560×1440").expect("closed display menu item");
        run(&mut state, vec![egui::Event::PointerMoved(item)]);
        run(&mut state, vec![mouse_button(item, true)]);
        run(&mut state, vec![mouse_button(item, false)]);
        assert_eq!(
            state.display_tab_action.take(),
            Some(DisplayTabAction::Select(2))
        );

        #[cfg(windows)]
        {
            state
                .display_tabs
                .as_mut()
                .unwrap()
                .select(info.session_id, 2, &engine);
            for _ in 0..2 {
                super::display_tab_drag::reset_targets(&ctx);
                run(&mut state, vec![egui::Event::PointerMoved(egui::pos2(320.0, 3.0))]);
            }
            super::display_tab_drag::reset_targets(&ctx);
            let output = run(&mut state, Vec::new());
            let current_secondary = tab_center(&output, "屏幕 2").expect("returned tab");
            assert_eq!(
                super::display_tab_drag::target_at(&ctx, current_secondary).map(|target| target.id),
                Some(2),
                "native tab hit in fullscreen={fullscreen} at {current_secondary:?}, layer {:?}",
                ctx.layer_id_at(current_secondary),
            );
            assert!(super::display_tab_drag::target_at(&ctx, current_secondary + (close - secondary)).is_none());
        }

        if !fullscreen {
            state.display_tabs = None;
            state.remote_monitor_id = Some(2);
            let output = run(&mut state, Vec::new());
            let standalone = tab_center(&output, "屏幕 2").expect("standalone tab");
            let close = standalone + egui::vec2(display_tabs::TAB_WIDTH - 62.0, 0.0);
            run(&mut state, vec![egui::Event::PointerMoved(close)]);
            run(&mut state, vec![mouse_button(close, true)]);
            run(&mut state, vec![mouse_button(close, false)]);
            assert!(matches!(state.window_cmd.take(), Some(WindowCmd::Close)));
        }
    }
}

#[test]
fn display_tabs_keep_the_remaining_stream_when_its_window_becomes_the_tab_owner() {
    let info = mock_multi_monitor_info();
    let engine = dummy_engine(mock_populated_snapshot());
    let mut tabs = display_tabs::DisplayTabs::default();

    for (closed, remaining) in [(1, 2), (2, 1)] {
        tabs.select(info.session_id, closed, &engine);
        tabs.detach(info.session_id, remaining, None, None, &engine);
        let request = tabs.detached[0].request;
        tabs.promote(info.session_id, remaining, &engine);

        assert_eq!(tabs.selected_id(), remaining);
        assert!(!tabs.is_detached(remaining));
        assert_eq!(tabs.alternate_tab(remaining, &info), Some(closed));
        assert_eq!(tabs.selected, request);
        tabs.select(info.session_id, closed, &engine);
        assert_eq!(tabs.selected_id(), closed);
        assert_eq!(tabs.alternate_tab(closed, &info), Some(remaining));
    }
}

#[test]
fn closing_a_detached_window_returns_the_tab_and_failed_placement_restores_the_selection() {
    let info = mock_multi_monitor_info();
    let engine = dummy_engine(mock_populated_snapshot());
    let mut tabs = display_tabs::DisplayTabs::default();
    tabs.detach(info.session_id, 2, None, None, &engine);
    assert_eq!(tabs.alternate_tab(1, &info), None);
    tabs.close_detached(info.session_id, 2, &engine);
    assert_eq!(tabs.alternate_tab(1, &info), Some(2));
    assert_eq!(tabs.selected_id(), 1);

    tabs.select(info.session_id, 2, &engine);
    let selected = tabs.selected;
    tabs.detach(info.session_id, 2, None, Some(1), &engine);
    assert_eq!(tabs.selected_id(), 1);
    let detached_request = tabs.detached[0].request;
    assert_ne!(detached_request, selected);
    tabs.placement_failed(info.session_id, 2, &engine);
    assert_eq!(tabs.selected, detached_request);
    assert!(!tabs.is_detached(2));
}

#[test]
fn headless_session_virtual_display_and_hdr_popover_smoke_test() {
    let snap = mock_populated_snapshot();
    let engine = dummy_engine(snap.clone());
    let modes = [
        (false, my_remote_proto::VirtualDisplayMode::Off, 0, true),
        (true, my_remote_proto::VirtualDisplayMode::Off, 0, true),
        (true, my_remote_proto::VirtualDisplayMode::Exclusive, 1, false),
        (true, my_remote_proto::VirtualDisplayMode::Extended, 2, false),
    ];

    for (driver_ready, mode, count, hdr) in modes {
        let mut info = mock_connected_info();
        info.virtual_display_state = Some(my_remote_proto::RemoteVirtualDisplayState {
            supported: true,
            driver_ready,
            driver_installing: false,
            driver_version: driver_ready.then(|| "v0.45".to_string()),
            mode,
            virtual_count: count,
            max_virtual_displays: 3,
            can_install_driver: true,
            primary_is_hdr: hdr,
            last_notice: Some("状态正常".to_string()),
        });

        let ctx = egui::Context::default();
        theme::configure_fonts(&ctx);
        theme::configure_theme(&ctx);
        let mut state = state::UiLocalState::new_session(
            &snap.config,
            None,
            state::AppearanceState {
                theme_mode: state::ThemeMode::Dark,
                accent: theme::AccentPreset::Cyan,
                system_dark: true,
            },
        );
        state.hud.expanded = true;
        state.hud.auto_hide_fullscreen = false;
        state.hud.set_popover(state::HudPopover::Display, true);

        fn collect_shape_texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                egui::Shape::Vec(list) => {
                    for s in list {
                        collect_shape_texts(s, out);
                    }
                }
                _ => {}
            }
        }
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                time: Some(1.0),
                ..Default::default()
            },
            |ctx| {
                render_session_overlay(
                    ctx,
                    &info,
                    &mut state,
                    &engine,
                    false,
                    Some((2560, 1440)),
                    PhysicalSize::new(1280, 800),
                );
            },
        );
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                time: Some(2.0),
                ..Default::default()
            },
            |ctx| {
                render_session_overlay(
                    ctx,
                    &info,
                    &mut state,
                    &engine,
                    false,
                    Some((2560, 1440)),
                    PhysicalSize::new(1280, 800),
                );
            },
        );
        let mut texts = Vec::new();
        for s in &out.shapes {
            collect_shape_texts(&s.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|t| t == "远端虚拟显示器"),
            "missing 远端虚拟显示器 in {texts:?}"
        );
        if hdr {
            assert!(texts.iter().any(|t| t == "HDR→SDR"));
        }
        if !driver_ready {
            assert!(texts.iter().any(|t| t == "在远端一键安装虚拟屏驱动"));
        } else {
            assert!(texts.iter().any(|t| t == "+ 虚拟副屏"));
            if mode == my_remote_proto::VirtualDisplayMode::Exclusive {
                assert!(texts.iter().any(|t| t == "仅用虚拟屏 · 已开启"));
                assert!(texts.iter().any(|t| t == "恢复原显示器"));
            } else if mode == my_remote_proto::VirtualDisplayMode::Extended {
                assert!(texts.iter().any(|t| t == "移除副屏"));
                assert!(texts.iter().any(|t| t == "恢复原显示器"));
            }
        }
    }

    // 切到副屏 2 时也能直接在「分辨率与缩放」面板切换 2K/4K 分辨率与管理虚拟屏
    let mut sec_info = mock_multi_monitor_info();
    sec_info.desktop_size = (1920, 1080);
    let ctx = egui::Context::default();
    theme::configure_fonts(&ctx);
    theme::configure_theme(&ctx);
    let mut state = state::UiLocalState::new_session(
        &snap.config,
        None,
        state::AppearanceState {
            theme_mode: state::ThemeMode::Dark,
            accent: theme::AccentPreset::Cyan,
            system_dark: true,
        },
    );
    state.remote_monitor_id = Some(2);
    state.hud.expanded = true;
    state.hud.auto_hide_fullscreen = false;
    state.hud.set_popover(state::HudPopover::Display, true);
    let mut run_sec = |t: f64| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                time: Some(t),
                ..Default::default()
            },
            |ctx| {
                render_session_overlay(
                    ctx,
                    &sec_info,
                    &mut state,
                    &engine,
                    false,
                    Some((2560, 1440)),
                    PhysicalSize::new(1280, 800),
                );
            },
        )
    };
    let _ = run_sec(1.0);
    let out = run_sec(2.0);
    fn collect_sec_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::Shape::Vec(list) => {
                for s in list {
                    collect_sec_texts(s, out);
                }
            }
            _ => {}
        }
    }
    let mut sec_texts = Vec::new();
    for s in &out.shapes {
        collect_sec_texts(&s.shape, &mut sec_texts);
    }
    assert!(sec_texts.iter().any(|t| t == "屏幕 2 分辨率"));
    assert!(sec_texts.iter().any(|t| t == "2560×1440"));
    assert!(sec_texts.iter().any(|t| t == "远端虚拟显示器"));
}

fn render_offscreen_session_png(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    ppp: f32,
    logical_w: f32,
    logical_h: f32,
    snap: &EngineUiSnapshot,
    info: &ConnectedSessionInfo,
    mut setup_state: impl FnMut(&mut state::UiLocalState),
    out_path: &Path,
) {
    let phys_w = (logical_w * ppp).round() as u32;
    let phys_h = (logical_h * ppp).round() as u32;

    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen_session_ui"),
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
    let appearance = state::AppearanceState {
        theme_mode: state::ThemeMode::Dark,
        accent: theme::AccentPreset::Blue,
        system_dark: true,
    };
    let mut ui_state =
        state::UiLocalState::new_session(&snap.config, Some(&info.host_ip), appearance);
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
    theme::configure_theme(&ctx);

    let engine = dummy_engine(snap.clone());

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
            render_session_overlay(
                c,
                info,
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
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("offscreen_session_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 9.0 / 255.0,
                        g: 12.0 / 255.0,
                        b: 18.0 / 255.0,
                        a: 1.0,
                    }),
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
        let src =
            &mapped[y * padded_bpr as usize..y * padded_bpr as usize + (phys_w as usize) * 4];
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
    let info = mock_multi_monitor_info();
    let fmt = wgpu::TextureFormat::Bgra8Unorm;

    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &info,
        |s| {
            s.hud.expanded = true;
            s.hud.set_popover(state::HudPopover::Stats, true);
            s.hud.show_net_overlay = true;
            for v in [2.2, 2.0, 2.4, 1.9, 2.1, 1.8, 2.3, 2.0, 1.9, 1.7, 2.2, 2.6, 2.1, 1.9, 1.8] {
                s.hud.rtt_history.push_back(v);
            }
            for m in [14.2, 18.5, 22.0, 31.4, 28.6, 35.1, 38.4, 34.0, 29.2, 33.8, 36.5, 38.4] {
                s.hud.mbps_history.push_back(m);
                s.hud.loss_history.push_back(0.0);
            }
        },
        &out_dir.join("after_session_dark.png"),
    );

    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &info,
        |s| {
            s.hud.expanded = true;
            s.hud.set_popover(state::HudPopover::More, true);
            s.hud.show_net_overlay = true;
        },
        &out_dir.join("after_session_more_dark.png"),
    );

    let mut priv_info = info.clone();
    priv_info.privacy_state = Some(my_remote_proto::RemotePrivacyState {
        supports_privacy_curtain: true,
        supports_auto_lock: true,
        privacy_curtain_enabled: true,
        privacy_curtain_active: true,
        auto_lock_on_disconnect: true,
        last_notice: Some("已在 2 块物理屏幕开启隐私遮挡".to_string()),
    });
    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &priv_info,
        |s| {
            s.hud.expanded = true;
            s.hud.set_popover(state::HudPopover::Privacy, true);
            s.hud.show_net_overlay = true;
        },
        &out_dir.join("after_session_privacy_dark.png"),
    );

    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &info,
        |s| {
            s.hud.expanded = false;
            s.hud.dock_edge = state::HudDockEdge::Right;
            s.hud.pos = Some(egui::pos2(1100.0, 50.0));
            s.hud.show_net_overlay = true;
            s.hud.net_overlay_compact_card = true;
            for v in [8.4, 7.9, 9.2, 8.1, 7.6, 8.8, 7.5, 8.0, 8.3, 7.9] {
                s.hud.rtt_history.push_back(v);
            }
        },
        &out_dir.join("after_session_corner_card_dark.png"),
    );

    let mut bad_info = info.clone();
    bad_info.rtt_ms = 132.0;
    bad_info.telemetry.loss_rate_pct = 6.2;
    bad_info.fps = 41.0;
    bad_info.mbps = 8.7;
    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &bad_info,
        |s| {
            s.hud.expanded = false;
            s.hud.dock_edge = state::HudDockEdge::Top;
            s.hud.pos = None;
            s.hud.show_net_overlay = true;
            s.hud.net_overlay_compact_card = false;
        },
        &out_dir.join("after_session_osd_alert_dark.png"),
    );

    let mut info = info;
    info.desktop_size = (info.monitors[0].width, info.monitors[0].height);
    render_offscreen_session_png(
        &device,
        &queue,
        fmt,
        1.25,
        1180.0,
        740.0,
        &snap,
        &info,
        |s| {
            s.theme_mode = state::ThemeMode::Light;
            s.hud.expanded = true;
            s.remote_monitor_id = Some(2);
            s.display_tabs
                .as_mut()
                .unwrap()
                .select(info.session_id, 2, &dummy_engine(snap.clone()));
            s.hud.set_popover(state::HudPopover::Display, true);
            s.hud.show_net_overlay = true;
        },
        &out_dir.join("after_session_light.png"),
    );

    render_osd_style_comparison_png(
        &device,
        &queue,
        fmt,
        1.25,
        &info,
        &out_dir.join("osd_preview_ramp.png"),
    );
}

fn render_osd_style_comparison_png(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    ppp: f32,
    info: &ConnectedSessionInfo,
    out_path: &Path,
) {
    let steps: [f32; 7] = [0.35, 0.40, 0.45, 0.50, 0.56, 0.62, 0.68];
    let logical_w = 820.0_f32;
    let row_h = 104.0_f32;
    let row_gap = 8.0_f32;
    let header_h = 38.0_f32;
    let logical_h = header_h + steps.len() as f32 * row_h + (steps.len() as f32) * row_gap + 12.0;
    let phys_w = (logical_w * ppp).round() as u32;
    let phys_h = (logical_h * ppp).round() as u32;

    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("osd_compare_tex"),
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
    theme::configure_theme(&ctx);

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
            let p = c.layer_painter(egui::LayerId::new(
                egui::Order::Background,
                egui::Id::new("osd_compare_canvas"),
            ));
            p.rect_filled(
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(logical_w, logical_h)),
                egui::Rounding::ZERO,
                egui::Color32::from_rgb(22, 26, 34),
            );
            p.text(
                egui::pos2(16.0, 12.0),
                egui::Align2::LEFT_TOP,
                "底衬透明度线性梯度对比（35% → 68% · 11pt / 10pt 低饱和柔白字 · 左白底网页 / 右深底代码）",
                theme::semibold(12.5),
                egui::Color32::from_rgb(235, 240, 248),
            );

            let label_col_w = 56.0_f32;
            let card_w = (logical_w - 32.0 - label_col_w - 10.0) * 0.5;

            for (row_idx, &ratio) in steps.iter().enumerate() {
                let y0 = header_h + row_idx as f32 * (row_h + row_gap);
                let pct = (ratio * 100.0).round() as u32;
                let badge_rect = egui::Rect::from_min_size(
                    egui::pos2(14.0, y0 + row_h * 0.5 - 13.0),
                    egui::vec2(46.0, 26.0),
                );
                let is_default = pct == 50;
                p.rect(
                    badge_rect,
                    egui::Rounding::same(6.0),
                    if is_default {
                        egui::Color32::from_rgb(44, 68, 92)
                    } else {
                        egui::Color32::from_rgb(34, 40, 50)
                    },
                    egui::Stroke::new(
                        1.0_f32,
                        if is_default {
                            egui::Color32::from_rgb(120, 180, 220)
                        } else {
                            egui::Color32::from_rgb(56, 64, 78)
                        },
                    ),
                );
                p.text(
                    badge_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{pct}%"),
                    theme::mono(11.5),
                    if is_default {
                        egui::Color32::from_rgb(224, 242, 255)
                    } else {
                        egui::Color32::from_rgb(206, 214, 226)
                    },
                );

                for (col_idx, is_white) in [true, false].into_iter().enumerate() {
                    let x0 = 16.0 + label_col_w + col_idx as f32 * (card_w + 10.0);
                    let panel = egui::Rect::from_min_size(
                        egui::pos2(x0, y0),
                        egui::vec2(card_w, row_h),
                    );
                    let bg = if is_white {
                        egui::Color32::from_rgb(255, 255, 255)
                    } else {
                        egui::Color32::from_rgb(14, 17, 23)
                    };
                    let fg_text = if is_white {
                        egui::Color32::from_rgb(31, 35, 40)
                    } else {
                        egui::Color32::from_rgb(201, 209, 217)
                    };
                    let taskbar_bg = if is_white {
                        egui::Color32::from_rgb(142, 160, 178)
                    } else {
                        egui::Color32::from_rgb(28, 32, 40)
                    };
                    let taskbar_fg = if is_white {
                        egui::Color32::from_rgb(20, 24, 30)
                    } else {
                        egui::Color32::from_rgb(220, 226, 234)
                    };

                    p.rect_filled(panel, egui::Rounding::same(6.0), bg);
                    let lines = if is_white {
                        [
                            "  Release Multi-Platform Bundles   OK  12m 18s  ...",
                            "  Cross-Platform CI (Win/Mac/Lin)  OK   1m 42s  ...",
                            "  Android CI · assembleRelease     OK   2m 05s  ...",
                        ]
                    } else {
                        [
                            "p.rect_filled(rect, Rounding::same(6.0), scrim);",
                            "assert!(!ctx.is_pointer_over_area()); // click-thru",
                            "Ok(SessionInfo { rtt: 1.8, fps: 60.0, mbps: 38.4 })",
                        ]
                    };
                    for (li, line) in lines.iter().enumerate() {
                        p.text(
                            egui::pos2(panel.left() + 10.0, panel.top() + 8.0 + li as f32 * 18.0),
                            egui::Align2::LEFT_TOP,
                            *line,
                            theme::mono(9.5),
                            fg_text,
                        );
                    }

                    // 底部紧凑任务栏示意（36px 演示任务栏净空效果，同时让 OSD 刚好停在文字区右下角）
                    let tb = egui::Rect::from_min_max(
                        egui::pos2(panel.left(), panel.bottom() - 32.0),
                        panel.max,
                    );
                    p.rect_filled(
                        tb,
                        egui::Rounding {
                            nw: 0.0,
                            ne: 0.0,
                            sw: 6.0,
                            se: 6.0,
                        },
                        taskbar_bg,
                    );
                    p.text(
                        egui::pos2(tb.right() - 10.0, tb.center().y),
                        egui::Align2::RIGHT_CENTER,
                        "0:32  2026/12/6",
                        theme::font(9.5),
                        taskbar_fg,
                    );

                    // 将逻辑底部向下平移 16px，使 56px 底部净空刚好落在 32px 示意任务栏上方 8px 处
                    let virt_screen = egui::Rect::from_min_max(
                        panel.min,
                        egui::pos2(panel.right(), panel.bottom() + 16.0),
                    );
                    super::hud::paint_net_overlay_with_scrim(
                        c,
                        &p,
                        egui::Id::new(("osd_ramp", row_idx, col_idx)),
                        virt_screen,
                        info,
                        "LAN",
                        ppp,
                        ratio,
                    );
                }
            }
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
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("osd_compare_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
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
        label: Some("osd_cmp_readback"),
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
        let src =
            &mapped[y * padded_bpr as usize..y * padded_bpr as usize + (phys_w as usize) * 4];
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
fn hud_edge_snap_and_stream_health_diagnostics() {
    let screen = egui::Rect::from_min_max(egui::pos2(0.0, 36.0), egui::pos2(1280.0, 720.0));
    let bar_sz = egui::vec2(520.0, 42.0);

    // 拖近顶部居中区域自动磁吸回顶部居中 (None, Top)
    let (pos, edge) = super::hud::snap_hud_to_edge(screen, egui::pos2(400.0, 44.0), bar_sz, 1.0);
    assert_eq!(pos, None);
    assert_eq!(edge, state::HudDockEdge::Top);

    // 拖近右侧边缘自动吸附至 Right，收起态可变为侧边悬浮球
    let (pos, edge) = super::hud::snap_hud_to_edge(screen, egui::pos2(750.0, 260.0), bar_sz, 1.0);
    assert!(pos.is_some());
    assert_eq!(edge, state::HudDockEdge::Right);

    // 拖近左侧边缘自动吸附至 Left
    let (pos, edge) = super::hud::snap_hud_to_edge(screen, egui::pos2(12.0, 240.0), bar_sz, 1.0);
    assert_eq!(pos, Some(egui::pos2(6.0, 240.0)));
    assert_eq!(edge, state::HudDockEdge::Left);

    // 屏幕中部保持自由悬浮
    let (_, edge) = super::hud::snap_hud_to_edge(screen, egui::pos2(300.0, 240.0), bar_sz, 1.0);
    assert_eq!(edge, state::HudDockEdge::Floating);

    // 右下角纯叠加网络 OSD 坐标固定位于远端任务栏上方（预留 56px 底部净空），绝不遮挡时钟托盘或顶部控制条
    let overlay_sz = egui::vec2(118.0, 30.0);
    let wide = egui::Rect::from_min_max(egui::pos2(0.0, 36.0), egui::pos2(1920.0, 1080.0));
    assert_eq!(
        super::hud::compute_net_overlay_pos(wide, overlay_sz, 1.0),
        egui::pos2(
            1920.0 - 118.0 - 10.0,
            1080.0 - 30.0 - super::hud::NET_OVERLAY_BOTTOM_MARGIN
        )
    );
    let narrow = egui::Rect::from_min_max(egui::pos2(0.0, 36.0), egui::pos2(1180.0, 740.0));
    assert_eq!(
        super::hud::compute_net_overlay_pos(narrow, overlay_sz, 1.0),
        egui::pos2(
            1180.0 - 118.0 - 10.0,
            740.0 - 30.0 - super::hud::NET_OVERLAY_BOTTOM_MARGIN
        )
    );

    // 验证右下角网络 OSD 为纯叠加绘制，鼠标悬停其上时 100% 穿透（is_pointer_over_area / wants_pointer_input 均为 false）
    let snap = mock_populated_snapshot();
    let info = mock_connected_info();
    let engine = dummy_engine(snap.clone());
    let ctx = egui::Context::default();
    theme::configure_fonts(&ctx);
    theme::configure_theme(&ctx);
    let mut ui_state = state::UiLocalState::new_session(
        &snap.config,
        Some(&info.host_ip),
        state::AppearanceState {
            theme_mode: state::ThemeMode::Dark,
            accent: theme::AccentPreset::Blue,
            system_dark: true,
        },
    );
    ui_state.hud.show_net_overlay = true;
    let osd_probe = egui::pos2(1180.0 - 40.0, 740.0 - super::hud::NET_OVERLAY_BOTTOM_MARGIN - 12.0);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1180.0, 740.0),
        )),
        events: vec![egui::Event::PointerMoved(osd_probe)],
        time: Some(1.0),
        ..Default::default()
    };
    let _ = ctx.run(raw, |c| {
        render_session_overlay(
            c,
            &info,
            &mut ui_state,
            &engine,
            false,
            Some((1180, 740)),
            PhysicalSize::new(1180, 740),
        );
    });
    assert!(
        !ctx.is_pointer_over_area() && !ctx.wants_pointer_input(),
        "bottom-right network OSD must remain click-through"
    );

    assert_eq!(super::hud::format_duration_hms(65), "01:05");
    assert_eq!(super::hud::format_duration_hms(3661), "01:01:01");

    // 实时诊断分级与调画质建议
    let (_, _, tune_ok) = super::hud::evaluate_stream_health(&LinkMode::P2pDirect, 14.0, 1.2, 0.0, 2.5);
    assert!(!tune_ok);
    let (_, msg_loss, tune_loss) =
        super::hud::evaluate_stream_health(&LinkMode::P2pDirect, 20.0, 2.0, 6.4, 3.0);
    assert!(tune_loss);
    assert!(msg_loss.contains("丢包严重"));
    let (_, msg_frm, tune_frm) =
        super::hud::evaluate_stream_health(&LinkMode::LanDirect, 2.0, 0.2, 0.0, 34.0);
    assert!(tune_frm);
    assert!(msg_frm.contains("帧解码偏慢"));
    let (_, msg_relay, _) = super::hud::evaluate_stream_health(
        &LinkMode::MeshRelay {
            via_peer: "relay".into(),
        },
        45.0,
        2.0,
        0.0,
        2.0,
    );
    assert!(msg_relay.contains("中继转发"));
}

#[test]
fn network_telemetry_math_and_ui_prefs_backwards_compat() {
    assert_eq!(crate::engine::compute_packet_loss_pct(0, 0), 0.0);
    assert!((crate::engine::compute_packet_loss_pct(5, 200) - 2.5).abs() < 1e-6);
    assert_eq!(crate::engine::compute_packet_loss_pct(150, 100), 100.0);

    let j0 = crate::engine::smooth_jitter_ms(0.0, None, 12.0);
    assert_eq!(j0, 0.0);
    let j1 = crate::engine::smooth_jitter_ms(j0, Some(12.0), 20.0);
    assert!((j1 - 2.0).abs() < 1e-6);

    // 旧版 ui_prefs.json（不含新增 HUD 偏好字段）必须零报错反序列化且底衬透明度默认 50%
    let legacy: state::UiPrefs =
        serde_json::from_str(r#"{"theme_mode":"Light","accent":"Cyan"}"#).unwrap();
    assert_eq!(legacy.theme_mode, state::ThemeMode::Light);
    assert!(!legacy.show_net_overlay);
    assert!(!legacy.net_overlay_compact_card);
    assert_eq!(legacy.net_overlay_opacity_pct, state::DEFAULT_NET_OVERLAY_OPACITY_PCT);
    assert!(!legacy.auto_hide_hud_fullscreen);
    assert!(!legacy.pin_hud);
    assert!(!legacy.start_hud_collapsed);

    let mut full = legacy;
    full.show_net_overlay = true;
    full.net_overlay_compact_card = true;
    full.net_overlay_opacity_pct = 65;
    full.auto_hide_hud_fullscreen = true;
    full.pin_hud = true;
    full.start_hud_collapsed = true;
    let json = serde_json::to_string(&full).unwrap();
    let rt: state::UiPrefs = serde_json::from_str(&json).unwrap();
    assert!(
        rt.show_net_overlay
            && rt.net_overlay_compact_card
            && rt.net_overlay_opacity_pct == 65
            && rt.auto_hide_hud_fullscreen
            && rt.pin_hud
            && rt.start_hud_collapsed
    );
}

fn pollster_block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

#[test]
fn smart_match_local_and_auto_exclusive_vdd_preferences_work_cleanly() {
    // 1. SavedPeer 持久化字段向后兼容与往返序列化
    let legacy_peer: crate::config::SavedPeer = serde_json::from_str(
        r#"{"hostname":"WIN-BOX","virtual_ipv4":"10.126.126.2","os_hint":"Windows","last_rtt_ms":3.2}"#,
    )
    .unwrap();
    assert_eq!(legacy_peer.auto_exclusive_virtual_display, None);

    let mut saved_peer = legacy_peer;
    saved_peer.auto_exclusive_virtual_display = Some(true);
    let peer_json = serde_json::to_string(&saved_peer).unwrap();
    let rt_peer: crate::config::SavedPeer = serde_json::from_str(&peer_json).unwrap();
    assert_eq!(rt_peer.auto_exclusive_virtual_display, Some(true));

    // 2. HUD 「适配本机」在物理屏不支持目标分辨率且虚拟屏就绪时应路由至虚拟屏
    let mut info = mock_connected_info();
    let ds = my_remote_proto::RemoteDisplayState {
        current_width: 2560,
        current_height: 1440,
        current_refresh_hz: 100,
        current_scale_percent: 100,
        original_width: 2560,
        original_height: 1440,
        original_scale_percent: 100,
        available_modes: vec![
            my_remote_proto::DisplayModeInfo {
                width: 2560,
                height: 1440,
                refresh_hz: 100,
            },
            my_remote_proto::DisplayModeInfo {
                width: 1920,
                height: 1200,
                refresh_hz: 100,
            },
        ],
        available_scales: vec![100, 125, 150, 200],
        restore_on_disconnect: true,
        supports_drag_wireframe: true,
        drag_wireframe: false,
        last_notice: None,
    };
    assert!(hud::should_route_match_local_via_vdd(&info, &ds, (3420, 2214)));
    assert!(!hud::should_route_match_local_via_vdd(&info, &ds, (2560, 1440)));

    info.view_only = true;
    assert!(!hud::should_route_match_local_via_vdd(&info, &ds, (3420, 2214)));
    info.view_only = false;
    info.assisted = true;
    assert!(!hud::should_route_match_local_via_vdd(&info, &ds, (3420, 2214)));
    info.assisted = false;

    // 3. 连接自动启用虚拟屏判定
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, true, &info, Some((3420, 2214))),
        None
    );
    // 无实体屏自动兜底 (AutoFallback, 出厂 1080p) 时：即使未开启「连接自动仅用虚拟屏」，
    // 也必须自动适配主控端本机分辨率，绝不停留在 1080p！
    info.desktop_size = (1920, 1080);
    info.virtual_display_state.as_mut().unwrap().mode =
        my_remote_proto::VirtualDisplayMode::AutoFallback;
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, true, &info, Some((3420, 2214))),
        Some((3420, 2214))
    );
    assert_eq!(
        should_trigger_auto_exclusive_vdd(true, true, &info, Some((3420, 2214))),
        None
    );
    info.desktop_size = (3420, 2214);
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, true, &info, Some((3420, 2214))),
        None
    );

    // 物理屏在线 (Off) 时仅当开启了「连接自动仅用虚拟屏」才触发
    info.virtual_display_state.as_mut().unwrap().mode = my_remote_proto::VirtualDisplayMode::Off;
    info.auto_exclusive_virtual_display = true;
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, true, &info, Some((3420, 2214))),
        Some((3420, 2214))
    );
    assert_eq!(
        should_trigger_auto_exclusive_vdd(true, true, &info, Some((3420, 2214))),
        None
    );
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, false, &info, Some((3420, 2214))),
        None
    );

    // 已独占虚拟屏则不再重复触发
    info.virtual_display_state.as_mut().unwrap().mode =
        my_remote_proto::VirtualDisplayMode::Exclusive;
    assert_eq!(
        should_trigger_auto_exclusive_vdd(false, true, &info, Some((3420, 2214))),
        None
    );

    // 4. 分辨率列表自动补全虚拟屏高分预设与悬浮弹窗通知同步
    let ds_1080p = my_remote_proto::RemoteDisplayState {
        current_width: 1920,
        current_height: 1080,
        current_refresh_hz: 60,
        current_scale_percent: 100,
        original_width: 1920,
        original_height: 1080,
        original_scale_percent: 100,
        available_modes: vec![my_remote_proto::DisplayModeInfo {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        }],
        available_scales: vec![100, 125, 150],
        restore_on_disconnect: true,
        supports_drag_wireframe: true,
        drag_wireframe: false,
        last_notice: None,
    };
    let modes_with_vdd =
        hud::build_selectable_display_modes(&ds_1080p, Some((2880, 1800)), true);
    assert!(modes_with_vdd
        .iter()
        .any(|m| m.width == 1920 && m.height == 1080 && !m.via_virtual_display));
    assert!(modes_with_vdd
        .iter()
        .any(|m| m.width == 2880 && m.height == 1800 && m.via_virtual_display));
    assert!(modes_with_vdd
        .iter()
        .any(|m| m.width == 3840 && m.height == 2160 && m.via_virtual_display));
    assert!(modes_with_vdd
        .iter()
        .any(|m| m.width == 2560 && m.height == 1440 && m.via_virtual_display));
    // 不应重复添加已存在的 1920x1080
    assert_eq!(
        modes_with_vdd
            .iter()
            .filter(|m| m.width == 1920 && m.height == 1080)
            .count(),
        1
    );
    // 无虚拟屏能力时仅展示原生模式
    let modes_no_vdd =
        hud::build_selectable_display_modes(&ds_1080p, Some((2880, 1800)), false);
    assert_eq!(modes_no_vdd.len(), 1);
    assert!(!modes_no_vdd[0].via_virtual_display);

    // 远端自动切虚拟屏提示同步为悬浮弹窗，且不重复弹出相同内容
    let mut ui_state = state::UiLocalState::new_session(
        &AppConfig::default(),
        None,
        state::AppearanceState::load_with_system_dark(true),
    );
    let mut notice_info = mock_connected_info();
    notice_info.display_state = Some(ds_1080p);
    hud::sync_session_notices(&mut ui_state, &notice_info);
    assert!(ui_state.session_toast.is_none());

    notice_info.display_state.as_mut().unwrap().last_notice = Some(
        "当前显示器不支持 2560×1600，已自动切换至虚拟屏并适配 2560×1600（断开自动恢复原显示器）"
            .to_string(),
    );
    hud::sync_session_notices(&mut ui_state, &notice_info);
    let toast = ui_state.session_toast.as_ref().expect("toast should pop");
    assert!(toast.message.contains("已自动切换至虚拟屏"));
    assert!(!toast.is_warning_like());

    // 关闭弹窗后，相同 notice 不应再次弹出
    ui_state.session_toast = None;
    hud::sync_session_notices(&mut ui_state, &notice_info);
    assert!(ui_state.session_toast.is_none());

    // 收到告警型虚拟屏提示时应以告警样式弹出
    let dxgi_warn =
        "⚠ DXGI 硬件采集暂不可用，当前已降级至 GDI 软采集，请点击「修复/重载驱动」绑定物理显卡"
            .to_string();
    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = Some("⚠ 当前虚拟屏运行在基础显示适配器".to_string());
    hud::sync_session_notices(&mut ui_state, &notice_info);
    let warn_toast = ui_state
        .session_toast
        .as_ref()
        .expect("warning toast should pop");
    assert!(warn_toast.message.contains("基础显示适配器"));
    assert!(warn_toast.is_warning_like());

    // 告警自动淡出后，远端短暂抖动 Some -> None -> Some 不得在冷却期内反复重新弹出
    ui_state.session_toast = None;
    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = None;
    hud::sync_session_notices(&mut ui_state, &notice_info);
    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = Some("⚠ 当前虚拟屏运行在基础显示适配器".to_string());
    hud::sync_session_notices(&mut ui_state, &notice_info);
    assert!(
        ui_state.session_toast.is_none(),
        "flapping identical warning notice must not re-pop within cooldown"
    );

    // 不同的新告警仍应立刻弹出，且点击关闭后即便状态继续抖动也不得再次弹回
    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = Some(dxgi_warn.clone());
    hud::sync_session_notices(&mut ui_state, &notice_info);
    assert!(ui_state.session_toast.is_some());
    ui_state.dismiss_session_toast();
    assert!(ui_state.session_toast.is_none());

    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = None;
    hud::sync_session_notices(&mut ui_state, &notice_info);
    notice_info
        .virtual_display_state
        .as_mut()
        .unwrap()
        .last_notice = Some(dxgi_warn);
    hud::sync_session_notices(&mut ui_state, &notice_info);
    assert!(
        ui_state.session_toast.is_none(),
        "manually dismissed warning toast must stay dismissed across notice flapping"
    );
}

#[test]
fn headless_session_audio_popover_smoke_test() {
    let mut snap = mock_populated_snapshot();
    snap.local_audio_outputs = vec![my_remote_proto::AudioDeviceInfo {
        id: "spk-1".into(),
        name: "Speakers (Realtek)".into(),
        is_default: true,
        is_virtual_cable: false,
    }];
    snap.local_audio_inputs = vec![my_remote_proto::AudioDeviceInfo {
        id: "mic-1".into(),
        name: "USB Microphone".into(),
        is_default: true,
        is_virtual_cable: false,
    }];
    let engine = dummy_engine(snap.clone());

    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::Shape::Vec(list) => {
                for s in list {
                    collect_texts(s, out);
                }
            }
            _ => {}
        }
    }

    for vmic_ready in [false, true] {
        let mut info = mock_connected_info();
        info.audio_state = Some(my_remote_proto::RemoteAudioState {
            speaker_supported: true,
            speaker_streaming: true,
            supports_mute_host_speaker: true,
            host_speaker_muted: false,
            mic_supported: true,
            virtual_mic_ready: vmic_ready,
            virtual_mic_installing: false,
            can_install_virtual_mic: true,
            virtual_mic_device_name: vmic_ready.then(|| "CABLE Input (VB-Audio)".into()),
            mic_receiving: vmic_ready,
            host_mic_targets: if vmic_ready {
                vec![my_remote_proto::AudioDeviceInfo {
                    id: "cable-in".into(),
                    name: "CABLE Input (VB-Audio)".into(),
                    is_default: false,
                    is_virtual_cable: true,
                }]
            } else {
                Vec::new()
            },
            selected_host_mic_target_id: vmic_ready.then(|| "cable-in".into()),
            last_notice: None,
        });
        info.local_audio.mic_enabled = vmic_ready;
        info.local_audio.speaker_level = 0.4;
        info.local_audio.mic_level = if vmic_ready { 0.3 } else { 0.0 };

        let ctx = egui::Context::default();
        theme::configure_fonts(&ctx);
        theme::configure_theme(&ctx);
        let mut ui_state = state::UiLocalState::new_session(
            &snap.config,
            Some(&info.host_ip),
            state::AppearanceState {
                theme_mode: state::ThemeMode::Dark,
                accent: theme::AccentPreset::Cyan,
                system_dark: true,
            },
        );
        ui_state.hud.expanded = true;
        ui_state.hud.set_popover(state::HudPopover::Audio, true);

        let mut last = None;
        for t in [1.0, 2.0] {
            last = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 800.0),
                    )),
                    time: Some(t),
                    ..Default::default()
                },
                |c| {
                    render_session_overlay(
                        c,
                        &info,
                        &mut ui_state,
                        &engine,
                        false,
                        Some((2560, 1440)),
                        PhysicalSize::new(1280, 800),
                    );
                },
            ));
        }
        let mut texts = Vec::new();
        for s in &last.unwrap().shapes {
            collect_texts(&s.shape, &mut texts);
        }
        assert!(texts.iter().any(|t| t == "远程音频控制"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "接收被控端系统声音"), "{texts:?}");
        assert!(
            texts.iter().any(|t| t == "被控端本机静音（防外放打扰）"),
            "{texts:?}"
        );
        if !vmic_ready {
            assert!(
                texts
                    .iter()
                    .any(|t| t == "在远端一键安装虚拟麦克风驱动 (VB-Cable)"),
                "{texts:?}"
            );
        } else {
            assert!(texts.iter().any(|t| t == "双向通话中"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "开启麦克风透传到远端"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "远端虚拟麦目标"), "{texts:?}");
        }
    }
}

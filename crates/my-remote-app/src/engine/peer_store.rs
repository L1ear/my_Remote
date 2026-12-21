//! 引擎侧权威配置补丁与 `SavedPeer` 偏好存储（消除前端 RMW 竞态）。

use super::{lock_unpoisoned, EngineUiSnapshot, PeerCardModel};
use crate::config::{AppConfig, ScaleMode, ServiceLiveStatus};
use crate::gui::ipc::WebConfigDraft;
use my_remote_proto::{ColorMode, LinkMode, PlatformOs, StreamQuality};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub(super) fn apply_config_draft(config: &mut AppConfig, draft: &WebConfigDraft) {
    let preserved_peers = std::mem::take(&mut config.saved_peers);
    let mut updated = draft.apply_into(config);
    updated.saved_peers = preserved_peers;
    *config = updated;
}

pub(super) fn merge_service_peers(
    config: &mut AppConfig,
    svc: &ServiceLiveStatus,
    latest_peer_modes: &Arc<Mutex<HashMap<String, LinkMode>>>,
) -> Vec<PeerCardModel> {
    let mut config_dirty = false;
    let mut mode_map = HashMap::new();
    let mut online_ips = HashMap::new();

    for p in &svc.peers {
        mode_map.insert(p.virtual_ipv4.clone(), p.link_mode.clone());
        online_ips.insert(
            p.virtual_ipv4.clone(),
            PeerCardModel {
                hostname: p.hostname.clone(),
                virtual_ipv4: p.virtual_ipv4.clone(),
                os_hint: p.os_hint.clone(),
                online: true,
                link_mode: Some(p.link_mode.clone()),
                rtt_ms: p.rtt_ms,
                nat_type: if p.nat_type.is_empty() {
                    "-".to_string()
                } else {
                    p.nat_type.clone()
                },
                protos: p.protos.clone(),
            },
        );
        if config.upsert_saved_peer(&p.hostname, &p.virtual_ipv4, &p.os_hint, p.rtt_ms) {
            config_dirty = true;
        }
    }
    if config_dirty {
        let _ = config.save();
    }
    *lock_unpoisoned(latest_peer_modes) = mode_map;

    let mut merged: Vec<PeerCardModel> = online_ips.values().cloned().collect();
    merged.sort_by(|a, b| a.virtual_ipv4.cmp(&b.virtual_ipv4));
    let mut offline: Vec<PeerCardModel> = config
        .saved_peers
        .iter()
        .filter(|sp| {
            !online_ips.contains_key(&sp.virtual_ipv4)
                && svc.virtual_ipv4.as_deref() != Some(sp.virtual_ipv4.as_str())
        })
        .map(|sp| PeerCardModel {
            hostname: sp.hostname.clone(),
            virtual_ipv4: sp.virtual_ipv4.clone(),
            os_hint: sp.os_hint.clone(),
            online: false,
            link_mode: None,
            rtt_ms: sp.last_rtt_ms,
            nat_type: "-".to_string(),
            protos: Vec::new(),
        })
        .collect();
    offline.sort_by(|a, b| a.virtual_ipv4.cmp(&b.virtual_ipv4));
    merged.extend(offline);
    merged
}

pub(super) fn persist_color_mode(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    mode: ColorMode,
) {
    config.default_color_mode = Some(mode);
    if let Some(p) = config.find_saved_peer_mut(ip) {
        p.color_mode = Some(mode);
    }
    let _ = config.save();
    config.sync_to_service_config_if_present();
    lock_unpoisoned(state).config = config.clone();
}

pub(super) fn persist_stream_quality(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    display_id: u32,
    quality: StreamQuality,
) -> anyhow::Result<()> {
    if let Some(peer) = config.find_saved_peer_mut(ip) {
        peer.stream_qualities.insert(display_id, quality);
        let save_result = config.save();
        lock_unpoisoned(state).config = config.clone();
        save_result?;
    }
    Ok(())
}

pub(super) fn persist_display_prefs(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    restore_on_disconnect: Option<bool>,
    drag_wireframe: Option<bool>,
) {
    if let Some(p) = config.find_saved_peer_mut(ip) {
        if let Some(r) = restore_on_disconnect {
            p.restore_display_on_disconnect = Some(r);
        }
        if let Some(w) = drag_wireframe {
            p.drag_wireframe = Some(w);
        }
        let _ = config.save();
        config.sync_to_service_config_if_present();
        lock_unpoisoned(state).config = config.clone();
    }
}

pub(super) fn persist_privacy_prefs(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    privacy_curtain: Option<bool>,
    auto_lock_on_disconnect: Option<bool>,
) {
    if let Some(p) = config.find_saved_peer_mut(ip) {
        if let Some(c) = privacy_curtain {
            p.privacy_curtain = Some(c);
        }
        if let Some(l) = auto_lock_on_disconnect {
            p.auto_lock_on_disconnect = Some(l);
        }
        let _ = config.save();
        config.sync_to_service_config_if_present();
        lock_unpoisoned(state).config = config.clone();
    }
}

pub(super) fn persist_auto_exclusive_vdd(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    host_name: &str,
    host_os: PlatformOs,
    enabled: bool,
) {
    let os_hint = match host_os {
        PlatformOs::Windows => "Windows",
        PlatformOs::MacOs => "macOS",
        PlatformOs::Linux => "Linux",
        _ => "Other",
    };
    if config.find_saved_peer_mut(ip).is_none() {
        config.upsert_saved_peer(host_name, ip, os_hint, None);
    }
    if let Some(p) = config.find_saved_peer_mut(ip) {
        p.auto_exclusive_virtual_display = Some(enabled);
        let _ = config.save();
        config.sync_to_service_config_if_present();
        lock_unpoisoned(state).config = config.clone();
    }
}

pub(super) fn persist_session_ui_prefs(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    host_ip: &str,
    scale_mode: Option<ScaleMode>,
    capture_hotkeys: Option<bool>,
) -> bool {
    let mut changed = false;
    if let Some(sm) = scale_mode {
        if config.default_scale_mode != sm {
            config.default_scale_mode = sm;
            changed = true;
        }
        if let Some(p) = config.find_saved_peer_mut(host_ip) {
            if p.scale_mode != Some(sm) {
                p.scale_mode = Some(sm);
                changed = true;
            }
        }
    }
    if let Some(hk) = capture_hotkeys {
        if config.default_capture_hotkeys != hk {
            config.default_capture_hotkeys = hk;
            changed = true;
        }
        if let Some(p) = config.find_saved_peer_mut(host_ip) {
            if p.capture_hotkeys != Some(hk) {
                p.capture_hotkeys = Some(hk);
                changed = true;
            }
        }
    }
    if changed {
        let _ = config.save();
        config.sync_to_service_config_if_present();
        lock_unpoisoned(state).config = config.clone();
    }
    changed
}

pub(super) fn pin_peer_fingerprint(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    virtual_ipv4: &str,
    fingerprint: String,
) {
    if let Some(peer) = config.find_saved_peer_mut(virtual_ipv4) {
        if peer.cert_fingerprint.as_deref() != Some(fingerprint.as_str()) {
            peer.cert_fingerprint = Some(fingerprint);
            let _ = config.save();
            lock_unpoisoned(state).config = config.clone();
        }
    }
}

pub(super) fn clear_peer_fingerprint(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    virtual_ipv4: &str,
) {
    if let Some(peer) = config.find_saved_peer_mut(virtual_ipv4) {
        if peer.cert_fingerprint.take().is_some() {
            let _ = config.save();
            lock_unpoisoned(state).config = config.clone();
        }
    }
}

pub(super) fn remove_saved_peer(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
) {
    config.saved_peers.retain(|p| p.virtual_ipv4 != ip);
    let _ = config.save();
    let mut st = lock_unpoisoned(state);
    st.config = config.clone();
    st.peers.retain(|p| p.online || p.virtual_ipv4 != ip);
}

pub(super) fn persist_audio_prefs(
    config: &mut AppConfig,
    state: &Arc<Mutex<EngineUiSnapshot>>,
    ip: &str,
    remote_speaker_enabled: Option<bool>,
    mute_host_speaker: Option<bool>,
    remote_speaker_volume: Option<u8>,
) {
    if let Some(p) = config.find_saved_peer_mut(ip) {
        if let Some(v) = remote_speaker_enabled {
            p.remote_speaker_enabled = Some(v);
        }
        if let Some(v) = mute_host_speaker {
            p.mute_host_speaker = Some(v);
        }
        if let Some(v) = remote_speaker_volume {
            p.remote_speaker_volume = Some(v);
        }
        let _ = config.save();
        lock_unpoisoned(state).config = config.clone();
    }
}

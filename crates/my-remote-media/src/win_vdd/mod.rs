//! Windows 虚拟显示器驱动子系统（Parsec Virtual Display Driver / WDDM IddCx）：
//!
//! Phase 1 模块化架构拆解：
//! - `driver_io`：设备接口 IOCTL、物理 GPU 探测、PnP 设备节点热重载、显示器电源监听；
//! - `pnp_presence`：`GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT` 真实在位校验、修复 `psccdd` 拼写与 `0x10` 幽灵屏剔除；
//! - `ccd_topology`：Windows CCD 拓扑查询、独占主屏切换与物理拓扑恢复；
//! - `modes`：2K/4K/自定义分辨率注册表预置表与物理 GPU 绑定；
//! - `guard`：纯 RAII `VirtualDisplayGuard`（零全局 `AtomicUsize` 静态协调变量），由 `HostDisplayCoordinator` 单一托管。

pub mod ccd_topology;
pub mod driver_io;
pub mod guard;
pub mod modes;
pub mod pnp_presence;
#[cfg(any(windows, test))]
mod reload;

pub use ccd_topology::{
    activate_existing_parsec_primary, has_active_ccd_primary_path, has_active_parsec_primary_path,
    is_parsec_display_device_name, is_primary_display_simulated_headless,
    is_primary_display_third_party_virtual_only, is_simulated_display_device_name,
    is_third_party_virtual_display_device_name, is_virtual_display_device_name,
    probe_display_topology, should_auto_replace_primary_with_parsec_vdd,
    third_party_virtual_display_name, DisplayTopologyProbe,
};
pub use driver_io::{
    console_display_off_duration, detect_preferred_hardware_gpu_info,
    detect_preferred_hardware_gpu_vendor_id, encode_remove_index_be,
    ensure_console_display_power_monitor, is_console_display_off, query_driver_status,
    VDD_IOCTL_ADD, VDD_IOCTL_REMOVE, VDD_IOCTL_UPDATE, VDD_IOCTL_VERSION,
};
pub use guard::VirtualDisplayGuard;
pub use modes::{
    build_parsec_vdd_preset_modes, configure_parsec_vdd_driver, configure_parsec_vdd_driver_force,
    extract_custom_preset_mode, inspect_parsec_vdd_config, parsec_vdd_presets_satisfy,
    read_existing_custom_preset_mode, should_restart_parsec_vda_for_config,
    LUCIDESK_VDD_CONFIG_REV,
};
pub use pnp_presence::{
    check_pnp_monitor_present, classify_ccd_path, is_generic_nonpnp_monitor_descriptor,
    is_parsec_display_descriptor, is_simulated_headless_path_info,
    is_simulated_headless_target_info, is_third_party_virtual_display_descriptor,
    is_virtual_display_descriptor, normalize_monitor_device_key, query_present_pnp_monitors,
    CcdPathClassificationInput, DisplayPathKind, DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK,
    DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM,
};

/// 单次远控会话最多主动挂载的虚拟显示器数量（1 块独占主屏 + 2 块副屏，或 3 块扩展副屏）
pub const MAX_SESSION_VIRTUAL_DISPLAYS: u32 = 3;

/// Parsec 官方 WHQL 签名虚拟显示器驱动直链与 SHA-256 校验值
pub const PARSEC_VDD_DOWNLOAD_URL: &str = "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe";
pub const PARSEC_VDD_EXPECTED_SHA256: &str =
    "e23332448fdaf5aa017cb308db5ef6855fac526a7ded05d80c039404126d5362";

/// 跨平台虚拟显示器驱动状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualDisplayDriverStatus {
    /// 非 Windows 平台
    Unsupported,
    /// 尚未安装或设备接口不可用
    NotInstalled,
    /// 驱动已就绪并响应 IOCTL 版本探测
    Ready { minor_version: u32 },
}

impl VirtualDisplayDriverStatus {
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// 只读诊断：检查当前主机 Parsec VDD 的 2K/4K 预置表与物理 GPU 绑定状态（无需管理员权限即可读取）
#[derive(Debug, Clone, Default)]
pub struct ParsecVddConfigStatus {
    pub presets_ok: bool,
    pub gpu_binding_ok: bool,
    pub config_rev_ok: bool,
    pub preferred_gpu_vendor: Option<u32>,
    pub preferred_gpu_name: Option<String>,
}

impl ParsecVddConfigStatus {
    pub fn is_fully_configured(&self) -> bool {
        self.presets_ok && self.gpu_binding_ok && self.config_rev_ok
    }
}

/// 无头 / 锁屏解锁过渡期中对已存活 `VirtualDisplayGuard` 的陈旧检测决策
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleVddGuardAction {
    /// 保持现有虚拟屏守卫，等待桌面与 DXGI 收敛
    Keep,
    /// 确认已在普通桌面持续无输出超时，尝试激活现有路径或重置陈旧守卫
    TryActivateOrReset,
    /// 心跳已确认断开（例如驱动已热重载），立即释放死守卫
    DropDead,
}

pub fn decide_stale_vdd_guard_action(
    guard_alive: bool,
    guard_age_ms: u64,
    continuous_no_output_ms: u64,
    since_secure_exit_ms: Option<u64>,
) -> StaleVddGuardAction {
    if !guard_alive {
        return StaleVddGuardAction::DropDead;
    }
    if since_secure_exit_ms.is_some_and(|ms| ms < 5_000) {
        return StaleVddGuardAction::Keep;
    }
    if guard_age_ms >= 6_000 && continuous_no_output_ms >= 6_000 {
        StaleVddGuardAction::TryActivateOrReset
    } else {
        StaleVddGuardAction::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_index_encodes_as_big_endian_u16() {
        assert_eq!(encode_remove_index_be(0), [0x00, 0x00]);
        assert_eq!(encode_remove_index_be(1), [0x00, 0x01]);
        assert_eq!(encode_remove_index_be(0x0102), [0x01, 0x02]);
    }

    #[test]
    fn parsec_vdd_preset_modes_include_high_res_and_custom_client_size() {
        let base = build_parsec_vdd_preset_modes(None);
        assert!(base.contains(&(3840, 2160, 60)));
        assert!(base.contains(&(2560, 1440, 60)));
        assert!(base.contains(&(1920, 1080, 60)));
        assert_eq!(build_parsec_vdd_preset_modes(Some((2560, 1440))), base);

        let ultrawide = build_parsec_vdd_preset_modes(Some((3440, 1440)));
        assert_eq!(ultrawide[0], (3440, 1440, 60));
        assert!(ultrawide.contains(&(3840, 2160, 60)));
        assert!(ultrawide.contains(&(2560, 1440, 60)));
    }

    #[test]
    fn virtual_display_descriptor_matches_vdd_without_touching_physical_gpus() {
        assert!(is_virtual_display_descriptor("Parsec Virtual Display Adapter"));
        assert!(is_virtual_display_descriptor(r"ROOT\PARSEC\VDA"));
        assert!(is_virtual_display_descriptor("MONITOR\\PSCCDD0"));
        assert!(is_virtual_display_descriptor("MONITOR\\PSCDD00"));
        assert!(is_virtual_display_descriptor("GameViewer Virtual Display Adapter"));
        assert!(is_virtual_display_descriptor("OrayIddDriver Device"));
        assert!(is_virtual_display_descriptor("SudoMaker Virtual Display"));

        assert!(!is_virtual_display_descriptor("NVIDIA GeForce RTX 4090"));
        assert!(!is_virtual_display_descriptor("AMD Radeon(TM) Graphics"));
        assert!(!is_virtual_display_descriptor("Intel(R) UHD Graphics 770"));
        assert!(!is_virtual_display_descriptor("Generic PnP Monitor"));
        assert!(!is_virtual_display_descriptor("DELL U2723QE"));
        assert!(!is_virtual_display_descriptor(""));
    }

    #[test]
    fn driver_status_probe_is_safe_and_non_panicking() {
        let status = query_driver_status();
        #[cfg(not(windows))]
        assert_eq!(status, VirtualDisplayDriverStatus::Unsupported);
        #[cfg(windows)]
        let _ = status.is_ready();
    }

    #[test]
    fn parsec_vdd_config_status_requires_presets_gpu_and_rev() {
        let mut st = ParsecVddConfigStatus {
            presets_ok: true,
            gpu_binding_ok: true,
            config_rev_ok: true,
            preferred_gpu_vendor: Some(0x10DE),
            preferred_gpu_name: Some("NVIDIA GeForce RTX".to_string()),
        };
        assert!(st.is_fully_configured());
        st.config_rev_ok = false;
        assert!(!st.is_fully_configured());
        st.config_rev_ok = true;
        st.gpu_binding_ok = false;
        assert!(!st.is_fully_configured());
        st.gpu_binding_ok = true;
        st.presets_ok = false;
        assert!(!st.is_fully_configured());
    }

    #[test]
    fn simulated_headless_target_detector_matches_only_windows_forced_fallback() {
        assert!(is_simulated_headless_target_info(0x11, 0, 0, "", ""));
        assert!(is_simulated_headless_target_info(0x05, 0, 0, "", "  "));
        assert!(is_simulated_headless_target_info(0x09, 0, 0, "", ""));
        assert!(!is_simulated_headless_target_info(
            0x01,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        assert!(!is_simulated_headless_target_info(
            0x01,
            0,
            0,
            "",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));
        assert!(!is_simulated_headless_target_info(
            0x11,
            0x4123,
            0x0000,
            "Parsec Virtual Display",
            r"\\?\DISPLAY#PSCCDD0#..."
        ));
        assert!(!is_simulated_headless_target_info(
            0x11,
            0,
            0,
            "",
            r"\\?\DISPLAY#PSCDD00#..."
        ));
    }

    #[test]
    fn third_party_virtual_display_descriptor_excludes_parsec_and_physical_displays() {
        assert!(is_third_party_virtual_display_descriptor(
            "GameViewer Virtual Display Adapter"
        ));
        assert!(is_third_party_virtual_display_descriptor(
            r"Root\GameViewerIddDriver"
        ));
        assert!(is_third_party_virtual_display_descriptor(
            "Todesk Virtual Display Adapter"
        ));
        assert!(is_third_party_virtual_display_descriptor(r"Root\tdIdd"));
        assert!(is_third_party_virtual_display_descriptor(
            "OrayIddDriver Device"
        ));
        assert!(is_third_party_virtual_display_descriptor(
            "MuMu Virtual Display Adapter"
        ));
        assert!(is_third_party_virtual_display_descriptor(
            r"Root\MuMuIddDriver"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            "Parsec Virtual Display Adapter"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            r"ROOT\PARSEC\VDA"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            r"MONITOR\PSCCDD0"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            r"MONITOR\PSCDD00"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            "NVIDIA GeForce RTX 4070 SUPER"
        ));
        assert!(!is_third_party_virtual_display_descriptor("DELL S2719DGF"));
        assert!(!is_third_party_virtual_display_descriptor(""));
    }

    #[test]
    fn parsec_vdd_presets_satisfy_accepts_custom_client_res_without_false_nag() {
        let default_modes: Vec<(u32, u32)> = build_parsec_vdd_preset_modes(None)
            .into_iter()
            .map(|(w, h, _)| (w, h))
            .collect();
        assert!(parsec_vdd_presets_satisfy(&default_modes, None));
        assert!(parsec_vdd_presets_satisfy(
            &default_modes,
            Some((2560, 1440))
        ));
        assert!(!parsec_vdd_presets_satisfy(
            &default_modes,
            Some((3420, 2214))
        ));

        let mac_modes: Vec<(u32, u32)> = build_parsec_vdd_preset_modes(Some((3420, 2214)))
            .into_iter()
            .map(|(w, h, _)| (w, h))
            .collect();
        assert!(parsec_vdd_presets_satisfy(&mac_modes, None));
        assert!(parsec_vdd_presets_satisfy(&mac_modes, Some((3420, 2214))));
        assert!(parsec_vdd_presets_satisfy(&mac_modes, Some((1920, 1080))));
        assert!(!parsec_vdd_presets_satisfy(&mac_modes, Some((3440, 1440))));

        assert!(!parsec_vdd_presets_satisfy(&mac_modes[..4], None));
        let incomplete = vec![
            (3420, 2214),
            (2560, 1600),
            (2560, 1440),
            (1920, 1200),
            (1920, 1080),
        ];
        assert!(!parsec_vdd_presets_satisfy(&incomplete, None));
    }

    #[test]
    fn extract_custom_preset_mode_preserves_non_default_resolution() {
        let default_modes: Vec<(u32, u32)> = build_parsec_vdd_preset_modes(None)
            .into_iter()
            .map(|(w, h, _)| (w, h))
            .collect();
        assert_eq!(extract_custom_preset_mode(&default_modes), None);

        let mac_modes: Vec<(u32, u32)> = build_parsec_vdd_preset_modes(Some((3420, 2214)))
            .into_iter()
            .map(|(w, h, _)| (w, h))
            .collect();
        assert_eq!(extract_custom_preset_mode(&mac_modes), Some((3420, 2214)));
    }

    #[test]
    fn restart_parsec_vda_is_skipped_for_preset_only_updates() {
        let ready_gpu_and_rev = ParsecVddConfigStatus {
            presets_ok: false,
            gpu_binding_ok: true,
            config_rev_ok: true,
            preferred_gpu_vendor: Some(0x1002),
            preferred_gpu_name: Some("AMD Radeon(TM) Graphics".to_string()),
        };
        assert!(!should_restart_parsec_vda_for_config(&ready_gpu_and_rev, false));
        assert!(should_restart_parsec_vda_for_config(&ready_gpu_and_rev, true));

        let missing_gpu = ParsecVddConfigStatus {
            presets_ok: true,
            gpu_binding_ok: false,
            config_rev_ok: true,
            ..Default::default()
        };
        assert!(should_restart_parsec_vda_for_config(&missing_gpu, false));

        let old_rev = ParsecVddConfigStatus {
            presets_ok: true,
            gpu_binding_ok: true,
            config_rev_ok: false,
            ..Default::default()
        };
        assert!(should_restart_parsec_vda_for_config(&old_rev, false));
    }

    #[test]
    fn simulated_headless_path_detector_catches_unavailable_default_monitor_and_cached_edid() {
        assert!(is_simulated_headless_path_info(
            false,
            0x01,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        assert!(is_simulated_headless_path_info(
            true,
            0x11,
            false,
            0,
            0,
            "Default Monitor",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));
        assert!(is_simulated_headless_path_info(
            true,
            0x11,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        assert!(is_simulated_headless_path_info(
            true,
            0x05,
            true,
            0x10AC,
            0xD0E6,
            "DELL",
            r"\\?\DISPLAY#DELD0E6#1"
        ));
        assert!(is_simulated_headless_path_info(
            true,
            0x09,
            false,
            0,
            0,
            "",
            r"\\?\DISPLAY#NOEDID#1"
        ));
        assert!(!is_simulated_headless_path_info(
            true,
            0x01,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        assert!(!is_simulated_headless_path_info(
            true,
            0x01,
            false,
            0,
            0,
            "",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));
        assert!(!is_simulated_headless_path_info(
            false,
            0x11,
            true,
            0x4123,
            0,
            "Parsec Virtual Display",
            r"\\?\DISPLAY#PSCCDD0#..."
        ));
        assert!(!is_simulated_headless_path_info(
            true,
            0x11,
            false,
            0,
            0,
            "GameViewer Virtual Display",
            r"\\?\DISPLAY#GV0001#..."
        ));
    }

    #[test]
    fn console_display_power_monitor_queries_safely() {
        ensure_console_display_power_monitor();
        let _ = is_console_display_off();
        let _ = console_display_off_duration();
    }

    #[test]
    fn stale_vdd_guard_decision_protects_pin_unlock_transition() {
        assert_eq!(
            decide_stale_vdd_guard_action(false, 500, 0, Some(0)),
            StaleVddGuardAction::DropDead
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 10_000, Some(100)),
            StaleVddGuardAction::Keep
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 10_000, Some(4_999)),
            StaleVddGuardAction::Keep
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 2_000, Some(5_500)),
            StaleVddGuardAction::Keep
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 4_500, 6_500, None),
            StaleVddGuardAction::Keep
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 6_000, 6_000, Some(5_000)),
            StaleVddGuardAction::TryActivateOrReset
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 10_000, 6_000, None),
            StaleVddGuardAction::TryActivateOrReset
        );
    }
}

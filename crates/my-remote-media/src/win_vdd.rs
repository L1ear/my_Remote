//! Windows 虚拟显示器驱动控制（Parsec Virtual Display Driver / WDDM IddCx）：
//!
//! 1. **无头 / 物理关屏自动兜底**：解决远端 Windows 主机物理关闭显示器（尤其 DP 断开 HPD）、合盖或无头主机无任何物理输出时 DXGI 无法采集而黑屏的问题；
//! 2. **远控会话主动虚拟屏（对标 UU 远程）**：支持会话中一键「仅使用虚拟屏」（独占干净 SDR 虚拟主屏、屏蔽物理屏/旧屏、断开自动还原 CCD 原始拓扑）
//!    与「+ 新建虚拟扩展副屏」（动态加屏并实时推送至顶部多屏标签栏，支持独立开窗）；
//! 3. **安全零残留**：通过 `SetupDi*` + `CreateFileW` + `DeviceIoControl` 直接驱动微软 WHQL 签名的 `Root\Parsec\VDA`，
//!    `VirtualDisplayGuard` 持有 80ms 心跳保活，会话结束或异常退出时自动安全卸载，绝不残留幽灵副屏。

use std::sync::atomic::{AtomicUsize, Ordering};

/// 单次远控会话最多主动挂载的虚拟显示器数量（1 块独占主屏 + 2 块副屏，或 3 块扩展副屏）
pub const MAX_SESSION_VIRTUAL_DISPLAYS: u32 = 3;

static DRIVER_RELOAD_IN_PROGRESS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_VDD_GUARD_COUNT: AtomicUsize = AtomicUsize::new(0);
static SESSION_EXCLUSIVE_OWNED_GUARD: AtomicUsize = AtomicUsize::new(0);

/// 查询当前进程是否正在执行 ParsecVDA 驱动热重载（供 `DxgiCapturer` 主动释放无头自动虚拟屏句柄，避免自锁 PnP 禁用）
pub fn is_driver_reload_in_progress() -> bool {
    DRIVER_RELOAD_IN_PROGRESS.load(Ordering::Acquire) > 0
}

/// 查询当前进程内仍处于存活态的 `VirtualDisplayGuard` 数量（用于重载驱动前确认所有设备句柄已彻底关闭）
pub fn active_guard_count() -> usize {
    ACTIVE_VDD_GUARD_COUNT.load(Ordering::Acquire)
}

/// 查询当前是否存在会话控制器托管的独占 Parsec 虚拟主屏守卫（供 `DxgiCapturer` 识别并回收冗余的无头兜底守卫）
pub fn is_session_exclusive_guard_active() -> bool {
    SESSION_EXCLUSIVE_OWNED_GUARD.load(Ordering::Acquire) > 0
}

/// 无头 / 锁屏解锁过渡期中对已存活 `VirtualDisplayGuard` 的陈旧检测决策：
/// 避免仅因用户在锁屏页输入 PIN 耗时超过 4 秒，就在切回 `Default` 桌面的首帧误杀唯一虚拟屏导致黑屏卡死。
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
    // 刚离开 Winlogon 安全桌面后保留至少 5 秒宽限期，让 DWM / Explorer / ParsecVDA 完成桌面重绑定
    if since_secure_exit_ms.is_some_and(|ms| ms < 5_000) {
        return StaleVddGuardAction::Keep;
    }
    // 同时要求守卫自身已存活 >= 6 秒且“持续无可用输出”已累计 >= 6 秒，防止瞬态抖动误杀唯一虚拟屏
    if guard_age_ms >= 6_000 && continuous_no_output_ms >= 6_000 {
        StaleVddGuardAction::TryActivateOrReset
    } else {
        StaleVddGuardAction::Keep
    }
}

/// RAII 驱动重载协调守卫：置位期间阻止采集器挂载新虚拟屏并促使其释放旧句柄，离开作用域自动恢复
pub struct DriverReloadGuard;

impl DriverReloadGuard {
    pub fn acquire() -> Self {
        DRIVER_RELOAD_IN_PROGRESS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for DriverReloadGuard {
    fn drop(&mut self) {
        DRIVER_RELOAD_IN_PROGRESS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Parsec 官方 WHQL 签名虚拟显示器驱动直链与 SHA-256 校验值
pub const PARSEC_VDD_DOWNLOAD_URL: &str = "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe";
pub const PARSEC_VDD_EXPECTED_SHA256: &str =
    "e23332448fdaf5aa017cb308db5ef6855fac526a7ded05d80c039404126d5362";

#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_ADD: u32 = 0x0022_E004;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_REMOVE: u32 = 0x0022_A008;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_UPDATE: u32 = 0x0022_A00C;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_VERSION: u32 = 0x0022_E010;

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

/// Parsec VDD 注册表配置版本号（递增以触发旧版未完整重载设备的远端主机自动执行一次真实的 Disable/Enable 重载）
pub const LUCIDESK_VDD_CONFIG_REV: u32 = 2;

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

/// 按 `parsec-vdd.h` 约定编码 `VDD_IOCTL_REMOVE` 的 16-bit 大端索引负载
#[inline]
pub fn encode_remove_index_be(display_index: u32) -> [u8; 2] {
    (display_index as u16).to_be_bytes()
}

/// 生成写入 `HKLM\SOFTWARE\Parsec\vdd\{0..4}` 的 5 组预置分辨率 `(width, height, hz)`：
/// 覆盖 4K、2K (16:10 / 16:9)、1920×1200 与 1080p；若主控端指定了自定义分辨率（如超宽屏或 MacBook Retina），
/// 自动将其置于 0 号槽位并去重保留其余高价值分辨率。
pub fn build_parsec_vdd_preset_modes(preferred: Option<(u32, u32)>) -> [(u32, u32, u32); 5] {
    const BASE: [(u32, u32, u32); 5] = [
        (3840, 2160, 60),
        (2560, 1600, 60),
        (2560, 1440, 60),
        (1920, 1200, 60),
        (1920, 1080, 60),
    ];
    let Some((pw, ph)) = preferred else {
        return BASE;
    };
    if !(800..=7680).contains(&pw) || !(600..=4320).contains(&ph) {
        return BASE;
    }
    if BASE.iter().any(|&(w, h, _)| w == pw && h == ph) {
        return BASE;
    }
    let mut out = [(0u32, 0u32, 60u32); 5];
    out[0] = (pw, ph, 60);
    let mut dst = 1usize;
    for &m in &BASE {
        if dst >= 5 {
            break;
        }
        if m.0 == pw && m.1 == ph {
            continue;
        }
        out[dst] = m;
        dst += 1;
    }
    out
}

/// 校验注册表 `HKLM\SOFTWARE\Parsec\vdd\{0..4}` 中已存在的 5 组模式是否满足高分预置要求：
/// - 必须包含 4 组核心高分预置 (`3840×2160`, `2560×1600`, `2560×1440`, `1920×1200`)；
/// - 当主控端自定义分辨率（如 MacBook `3420×2214` 或超宽屏）占据 0 号槽位时，即使挤掉了默认 5 号槽位的
///   `1920×1080`（ParsecVDA 出厂内置的 91 组模式已原生包含 1080p），通用检查 (`preferred == None`) 仍判定为就绪，
///   避免状态栏误报「尚未完成 2K/4K 预置」；
/// - 若显式指定了有效目标分辨率 `preferred = Some((pw, ph))`（且非内置 1080p），则要求其必须存在于列表中。
pub fn parsec_vdd_presets_satisfy(
    existing_modes: &[(u32, u32)],
    preferred: Option<(u32, u32)>,
) -> bool {
    const CORE_HIGH_RES: [(u32, u32); 4] = [
        (3840, 2160),
        (2560, 1600),
        (2560, 1440),
        (1920, 1200),
    ];
    if existing_modes.len() < 5 {
        return false;
    }
    if !CORE_HIGH_RES.iter().all(|m| existing_modes.contains(m)) {
        return false;
    }
    if let Some((pw, ph)) = preferred {
        if (800..=7680).contains(&pw)
            && (600..=4320).contains(&ph)
            && (pw, ph) != (1920, 1080)
            && !existing_modes.contains(&(pw, ph))
        {
            return false;
        }
    }
    true
}

/// 从已读取的注册表预置列表中提取非默认 5 组的自定义分辨率（如 MacBook `3420×2214` / 超宽屏），
/// 供修复或重载驱动时原样保留，避免将其覆盖回默认列表。
pub fn extract_custom_preset_mode(existing_modes: &[(u32, u32)]) -> Option<(u32, u32)> {
    const BASE: [(u32, u32); 5] = [
        (3840, 2160),
        (2560, 1600),
        (2560, 1440),
        (1920, 1200),
        (1920, 1080),
    ];
    existing_modes.iter().copied().find(|&(w, h)| {
        (800..=7680).contains(&w) && (600..=4320).contains(&h) && !BASE.contains(&(w, h))
    })
}

/// 纯逻辑判定：更新 Parsec VDD 注册表后是否需要执行 `Disable -> Enable` 重载 `ParsecVDA` 驱动节点。
///
/// `ParsecVDA` (`mm.dll` v0.45) 的 `EvtIddCxMonitorQueryTargetModes` 在每次挂载虚拟屏时均会实时重读
/// `HKLM\SOFTWARE\Parsec\vdd\{0..4}`；因此仅更新分辨率预置（如新增 MacBook `3420×2214`）无需重载驱动，
/// 仅当首次写入 GPU 绑定、配置版本升级或用户显式请求强制重载时才重启设备节点。
pub fn should_restart_parsec_vda_for_config(
    status: &ParsecVddConfigStatus,
    force_restart: bool,
) -> bool {
    force_restart || !status.gpu_binding_ok || !status.config_rev_ok
}

/// Windows CCD 目标强制可用标志掩码（无真实物理显示器时，Windows 会通过
/// `DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_BOOT | PATH | SYSTEM` 伪造一个 1024×768 模拟屏：
/// DWM 帧率被限死在 ~13 FPS、无硬件光标平面、分辨率最高 1080p 且无 EDID/监视器路径）。
pub const DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM: u32 = 0x0000_0010;
pub const DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK: u32 =
    0x0000_0004 | 0x0000_0008 | DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM;

/// 判断监视器名称或设备路径是否属于 Windows 通用无 EDID / 默认占位监视器（非真实物理屏 EDID）
pub fn is_generic_nonpnp_monitor_descriptor(friendly_name: &str, device_path: &str) -> bool {
    let path_lower = device_path.trim().to_ascii_lowercase();
    let name_lower = friendly_name.trim().to_ascii_lowercase();
    if path_lower.is_empty()
        || path_lower.contains("default_monitor")
        || path_lower.contains("noedid")
        || path_lower.contains("nonpnp")
        || path_lower.contains("ms_000")
        || path_lower.contains("simulated")
    {
        return true;
    }
    name_lower == "default monitor" || name_lower == "generic non-pnp monitor"
}

/// 纯逻辑判定：CCD 活动路径是否属于 Windows 无头模拟兜底屏或已断连的强制占位屏（非真实物理显示器、非 IddCx 虚拟屏）。
///
/// 覆盖 Windows 10/11 物理关屏 / DP 掉 HPD 时的全部常见形态：
/// 1. 活动路径但 `target_available == false`（Windows CCD 明确报告物理目标不可用/已断连）；
/// 2. 带有 `DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM (0x10)` 的系统非持久无头模拟屏
///    （即使 Windows 11 显示拓扑持久化缓存了上次关屏前的 EDID/名称，或挂了 `DISPLAY#Default_Monitor`）；
/// 3. 带有 `FORCED_AVAILABILITY_BOOT | PATH` 且无有效 EDID、或为 `OUTPUT_TECHNOLOGY_OTHER` / 通用非 PnP 占位路径。
pub fn is_simulated_headless_path_info(
    target_available: bool,
    status_flags: u32,
    output_technology_is_other: bool,
    edid_manufacture_id: u16,
    edid_product_code_id: u16,
    friendly_name: &str,
    device_path: &str,
) -> bool {
    // 虚拟显示器（含 ParsecVDA 与第三方 IddCx）由专属分支判断，绝不混入 Windows 模拟屏
    if is_virtual_display_descriptor(friendly_name) || is_virtual_display_descriptor(device_path) {
        return false;
    }
    if !target_available {
        return true;
    }
    if (status_flags & DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM) != 0 {
        return true;
    }
    if (status_flags & DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK) == 0 {
        return false;
    }
    output_technology_is_other
        || (edid_manufacture_id == 0 && edid_product_code_id == 0)
        || is_generic_nonpnp_monitor_descriptor(friendly_name, device_path)
}

/// 纯逻辑判定：CCD 活动目标是否属于 Windows 无头模拟兜底屏（非真实物理显示器、非 IddCx 虚拟屏）。
pub fn is_simulated_headless_target_info(
    status_flags: u32,
    edid_manufacture_id: u16,
    edid_product_code_id: u16,
    friendly_name: &str,
    device_path: &str,
) -> bool {
    is_simulated_headless_path_info(
        true,
        status_flags,
        false,
        edid_manufacture_id,
        edid_product_code_id,
        friendly_name,
        device_path,
    )
}

/// 判断 Windows 显示适配器或监视器描述字符串是否属于 Parsec 自家虚拟显示器驱动。
pub fn is_parsec_display_descriptor(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.contains("parsec") || lower.contains("pscdd")
}

/// 判断 Windows 显示适配器或监视器描述字符串是否属于虚拟显示器驱动（无物理屏幕面板）。
/// 绝不误匹配真实物理 GPU（NVIDIA/AMD/Intel）或物理显示器（Generic PnP Monitor 等）。
pub fn is_virtual_display_descriptor(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    is_parsec_display_descriptor(&lower)
        || lower.contains("gameviewer")
        || lower.contains("orayidd")
        || lower.contains("todesk")
        || lower.contains("tdidd")
        || lower.contains("mumuidd")
        || lower.contains("virtual display")
        || lower.contains("indirect display")
        || lower.contains("iddsample")
        || lower.contains("mttvdd")
        || lower.contains("spacedesk")
        || lower.contains("amyuni")
        || lower.contains("sudomaker")
}

/// 判断显示适配器/监视器描述是否属于第三方远控虚拟屏（如 UU 远程 GameViewer / ToDesk / 向日葵 Oray / MuMu 等，非 Parsec VDD）：
/// 这类第三方后台进程常驻时会每数秒强行重置其虚拟屏分辨率并触发 `0x887A0026` DXGI 中断。
pub fn is_third_party_virtual_display_descriptor(text: &str) -> bool {
    is_virtual_display_descriptor(text) && !is_parsec_display_descriptor(text)
}

#[cfg(windows)]
mod imp {
    use super::{
        build_parsec_vdd_preset_modes, encode_remove_index_be, extract_custom_preset_mode,
        is_parsec_display_descriptor, is_simulated_headless_path_info,
        is_third_party_virtual_display_descriptor, is_virtual_display_descriptor,
        parsec_vdd_presets_satisfy, should_restart_parsec_vda_for_config, ParsecVddConfigStatus,
        VirtualDisplayDriverStatus, ACTIVE_VDD_GUARD_COUNT, LUCIDESK_VDD_CONFIG_REV,
        MAX_SESSION_VIRTUAL_DISPLAYS, SESSION_EXCLUSIVE_OWNED_GUARD, VDD_IOCTL_ADD,
        VDD_IOCTL_REMOVE, VDD_IOCTL_UPDATE, VDD_IOCTL_VERSION,
    };
    use anyhow::{bail, Context, Result};
    use my_remote_proto::{RemoteVirtualDisplayState, VirtualDisplayMode};
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
        SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW, DICS_DISABLE,
        DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SPDRP_HARDWAREID, SP_CLASSINSTALL_HEADER, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
    };
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        SetDisplayConfig, DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES,
        SDC_APPLY, SDC_TOPOLOGY_EXTEND, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    };
    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, LUID};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
    };
    use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
        FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Power::{
        PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
        POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
        REG_VALUE_TYPE,
    };
    use windows::Win32::System::Threading::CreateEventW;
    use windows::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_POWERSETTINGCHANGE, REGISTER_NOTIFICATION_FLAGS,
    };

    /// Windows 控制台显示器电源状态 GUID (`GUID_CONSOLE_DISPLAY_STATE`):
    /// `{6FE69556-704A-47A0-8F24-C28D936FDA47}` — Data DWORD: `0=Off`, `1=On`, `2=Dimmed`。
    const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_values(
        0x6fe6_9556,
        0x704a,
        0x47a0,
        [0x8f, 0x24, 0xc2, 0x8d, 0x93, 0x6f, 0xda, 0x47],
    );
    const DEVICE_NOTIFY_CALLBACK_FLAG: u32 = 2;
    const CONSOLE_DISPLAY_STATE_UNKNOWN: u8 = 255;
    const CONSOLE_DISPLAY_STATE_OFF: u8 = 0;

    static CONSOLE_DISPLAY_STATE: AtomicU8 = AtomicU8::new(CONSOLE_DISPLAY_STATE_UNKNOWN);
    static CONSOLE_DISPLAY_OFF_SINCE_MS: AtomicU64 = AtomicU64::new(0);
    static POWER_MONITOR_EPOCH: OnceLock<Instant> = OnceLock::new();
    static POWER_MONITOR_INIT: OnceLock<isize> = OnceLock::new();

    fn power_monitor_now_ms() -> u64 {
        let epoch = POWER_MONITOR_EPOCH.get_or_init(Instant::now);
        (epoch.elapsed().as_millis() as u64).max(1)
    }

    unsafe extern "system" fn console_display_power_callback(
        _context: *const c_void,
        event_type: u32,
        setting_ptr: *const c_void,
    ) -> u32 {
        if event_type == PBT_POWERSETTINGCHANGE && !setting_ptr.is_null() {
            let setting = &*(setting_ptr.cast::<POWERBROADCAST_SETTING>());
            if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 4 {
                let data_ptr = std::ptr::addr_of!(setting.Data).cast::<u8>();
                let bytes = std::slice::from_raw_parts(data_ptr, 4);
                let state = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let state_u8 = state.min(2) as u8;
                CONSOLE_DISPLAY_STATE.store(state_u8, Ordering::Release);
                if state_u8 == CONSOLE_DISPLAY_STATE_OFF {
                    let now_ms = power_monitor_now_ms();
                    let _ = CONSOLE_DISPLAY_OFF_SINCE_MS.compare_exchange(
                        0,
                        now_ms,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                } else {
                    CONSOLE_DISPLAY_OFF_SINCE_MS.store(0, Ordering::Release);
                }
            }
        }
        0
    }

    /// 进程级单次注册 Windows `GUID_CONSOLE_DISPLAY_STATE` 电源状态回调（无需 HWND 消息循环，支持 SYSTEM 服务与 GUI 进程）。
    /// 注册成功后 Windows 会立即同步推送一次当前显示器开关态（`0=关闭 / 1=开启 / 2=调暗`）。
    pub fn ensure_console_display_power_monitor() {
        let _ = POWER_MONITOR_INIT.get_or_init(|| {
            let _ = POWER_MONITOR_EPOCH.get_or_init(Instant::now);
            let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(console_display_power_callback),
                Context: std::ptr::null_mut(),
            }));
            let mut handle: *mut c_void = std::ptr::null_mut();
            let err = unsafe {
                PowerSettingRegisterNotification(
                    &GUID_CONSOLE_DISPLAY_STATE,
                    REGISTER_NOTIFICATION_FLAGS(DEVICE_NOTIFY_CALLBACK_FLAG),
                    HANDLE((params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast::<c_void>()),
                    &mut handle,
                )
            };
            if err.0 != 0 {
                tracing::debug!(
                    "注册 GUID_CONSOLE_DISPLAY_STATE 电源通知未成功 (code={})，将依靠 DXGI/CCD 检测",
                    err.0
                );
                0
            } else {
                handle as isize
            }
        });
    }

    /// 查询 Windows 当前是否报告控制台显示器处于关闭态 (`PowerMonitorOff`)
    pub fn is_console_display_off() -> bool {
        ensure_console_display_power_monitor();
        CONSOLE_DISPLAY_STATE.load(Ordering::Acquire) == CONSOLE_DISPLAY_STATE_OFF
    }

    /// 若控制台显示器处于关闭态，返回已持续关闭的时长
    pub fn console_display_off_duration() -> Option<Duration> {
        ensure_console_display_power_monitor();
        if CONSOLE_DISPLAY_STATE.load(Ordering::Acquire) != CONSOLE_DISPLAY_STATE_OFF {
            return None;
        }
        let since = CONSOLE_DISPLAY_OFF_SINCE_MS.load(Ordering::Acquire);
        if since == 0 {
            return Some(Duration::ZERO);
        }
        let now = power_monitor_now_ms();
        Some(Duration::from_millis(now.saturating_sub(since)))
    }

    /// Display adapter device setup class GUID: `{4d36e968-e325-11ce-bfc1-08002be10318}`
    const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_values(
        0x4d36_e968,
        0xe325,
        0x11ce,
        [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
    );

    /// Parsec Virtual Display Adapter 设备接口 GUID: `{00b41627-04c4-429e-a26e-0265cf50c8fa}`
    const VDD_ADAPTER_GUID: GUID = GUID::from_values(
        0x00b4_1627,
        0x04c4,
        0x429e,
        [0xa2, 0x6e, 0x02, 0x65, 0xcf, 0x50, 0xc8, 0xfa],
    );

    const GENERIC_READ_ACCESS: u32 = 0x8000_0000;
    const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;

    fn open_device_handle() -> Option<HANDLE> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&VDD_ADAPTER_GUID),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
            .ok()?;

            let mut found = None;
            let mut iface_index = 0u32;
            loop {
                let mut iface_data = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInterfaces(
                    dev_info,
                    None,
                    &VDD_ADAPTER_GUID,
                    iface_index,
                    &mut iface_data,
                )
                .is_err()
                {
                    break;
                }
                iface_index += 1;

                let mut required_size = 0u32;
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface_data,
                    None,
                    0,
                    Some(&mut required_size),
                    None,
                );
                if required_size < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
                    continue;
                }

                // 4-byte 对齐分配，满足 SP_DEVICE_INTERFACE_DETAIL_DATA_W 的内存对齐要求
                let words = (required_size as usize).div_ceil(size_of::<u32>());
                let mut raw_buf = vec![0u32; words];
                let detail_ptr = raw_buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail_ptr).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;

                if SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface_data,
                    Some(detail_ptr),
                    required_size,
                    None,
                    None,
                )
                .is_err()
                {
                    continue;
                }

                let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>();
                if let Ok(handle) = CreateFileW(
                    PCWSTR(path_ptr),
                    GENERIC_READ_ACCESS | GENERIC_WRITE_ACCESS,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_NO_BUFFERING
                        | FILE_FLAG_OVERLAPPED
                        | FILE_FLAG_WRITE_THROUGH,
                    None,
                ) {
                    if !handle.is_invalid() {
                        found = Some(handle);
                        break;
                    }
                }
            }

            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            found
        }
    }

    fn vdd_io_control(handle: HANDLE, code: u32, payload: &[u8]) -> Option<u32> {
        if handle.is_invalid() {
            return None;
        }
        unsafe {
            let mut in_buf = [0u8; 32];
            let copy_len = payload.len().min(in_buf.len());
            in_buf[..copy_len].copy_from_slice(&payload[..copy_len]);

            let mut out_buf: u32 = 0;
            let event = CreateEventW(None, true, false, PCWSTR::null()).ok()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };

            let mut transferred = 0u32;
            let io_res = DeviceIoControl(
                handle,
                code,
                Some(in_buf.as_ptr().cast::<c_void>()),
                in_buf.len() as u32,
                Some((&mut out_buf as *mut u32).cast::<c_void>()),
                size_of::<u32>() as u32,
                Some(&mut transferred),
                Some(&mut overlapped),
            );

            let ok = match io_res {
                Ok(()) => true,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    if GetOverlappedResultEx(handle, &overlapped, &mut transferred, 5000, false)
                        .is_ok()
                    {
                        true
                    } else {
                        // 超时或等待失败时，必须先取消该挂起 IRP 并阻塞等待驱动彻底结束该请求，
                        // 严禁在内核/UMDF 驱动仍持有栈上 in_buf/out_buf/overlapped 指针时提前返回或关闭事件句柄！
                        let _ = CancelIoEx(handle, Some(&overlapped));
                        let _ = GetOverlappedResult(handle, &overlapped, &mut transferred, true);
                        false
                    }
                }
                Err(_) => false,
            };
            let _ = CloseHandle(event);
            ok.then_some(out_buf)
        }
    }

    pub fn query_driver_status() -> VirtualDisplayDriverStatus {
        let Some(handle) = open_device_handle() else {
            return VirtualDisplayDriverStatus::NotInstalled;
        };
        let ver = vdd_io_control(handle, VDD_IOCTL_VERSION, &[]);
        unsafe {
            let _ = CloseHandle(handle);
        }
        match ver {
            Some(minor) if minor != u32::MAX => VirtualDisplayDriverStatus::Ready {
                minor_version: minor,
            },
            _ => VirtualDisplayDriverStatus::NotInstalled,
        }
    }

    fn to_wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn read_reg_dword(hkey: HKEY, name: &str) -> Option<u32> {
        let name_w = to_wide_z(name);
        let mut reg_type = REG_VALUE_TYPE(0);
        let mut buf = [0u8; 4];
        let mut size = buf.len() as u32;
        let err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if err.is_ok() && reg_type == REG_DWORD && size == 4 {
            Some(u32::from_le_bytes(buf))
        } else {
            None
        }
    }

    fn write_reg_dword(hkey: HKEY, name: &str, value: u32) -> Result<()> {
        let name_w = to_wide_z(name);
        let bytes = value.to_le_bytes();
        let err = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                Some(0),
                REG_DWORD,
                Some(&bytes),
            )
        };
        if err.is_err() {
            bail!("写入注册表值 {name}={value} 失败 (code={})", err.0);
        }
        Ok(())
    }

    /// 检测本机首选物理硬件 GPU 的 PCI Vendor ID 与名称（忽略 Microsoft Basic Render Driver / WARP 软件适配器）：
    /// 优先显存最大的独立/核显硬件适配器，用于将 ParsecVDA v0.45 显式绑定到真实 GPU，防止无头主机回退至软渲染 (9 FPS + 锁定 1080p)。
    pub fn detect_preferred_hardware_gpu_info() -> Option<(u32, String)> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut best: Option<(u32, String, u64, u8)> = None;
            for idx in 0.. {
                let adapter = match factory.EnumAdapters1(idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
                    || desc.VendorId == 0
                    || desc.VendorId == 0x1414
                {
                    continue;
                }
                let name = utf16_z_to_string(&desc.Description);
                let vram = desc.DedicatedVideoMemory as u64;
                let vendor_rank: u8 = match desc.VendorId {
                    0x10DE => 3, // NVIDIA
                    0x1002 => 2, // AMD
                    0x8086 => 1, // Intel
                    _ => 0,
                };
                let better = match &best {
                    None => true,
                    Some((_, _, best_vram, best_rank)) => {
                        vram > *best_vram || (vram == *best_vram && vendor_rank > *best_rank)
                    }
                };
                if better {
                    best = Some((desc.VendorId, name, vram, vendor_rank));
                }
            }
            best.map(|(vid, name, _, _)| (vid, name))
        }
    }

    pub fn detect_preferred_hardware_gpu_vendor_id() -> Option<u32> {
        detect_preferred_hardware_gpu_info().map(|(vid, _)| vid)
    }

    fn read_parsec_vdd_registry_modes() -> Vec<(u32, u32)> {
        let mut existing_modes: Vec<(u32, u32)> = Vec::with_capacity(5);
        for slot in 0..5 {
            let sub_w = to_wide_z(&format!(r"SOFTWARE\Parsec\vdd\{slot}"));
            let mut hkey = HKEY::default();
            let opened = unsafe {
                RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(sub_w.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut hkey,
                )
            };
            if opened.is_err() {
                continue;
            }
            let w = read_reg_dword(hkey, "width");
            let h = read_reg_dword(hkey, "height");
            let hz = read_reg_dword(hkey, "hz");
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            if let (Some(w), Some(h), Some(hz)) = (w, h, hz) {
                if (800..=7680).contains(&w) && (600..=4320).contains(&h) && hz >= 60 {
                    existing_modes.push((w, h));
                }
            }
        }
        existing_modes
    }

    /// 只读提取当前注册表中已保存的自定义分辨率（若存在），供驱动修复/重载时原样保留
    pub fn read_existing_custom_preset_mode() -> Option<(u32, u32)> {
        let existing = read_parsec_vdd_registry_modes();
        extract_custom_preset_mode(&existing)
    }

    /// 只读检查 `HKLM\SOFTWARE\Parsec\vdd` 与 `ParsecVDA\Parameters` 是否已就绪（非管理员进程亦可调用）
    pub fn inspect_parsec_vdd_config(preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
        let gpu_info = detect_preferred_hardware_gpu_info();
        let preferred_vendor = gpu_info.as_ref().map(|(v, _)| *v);
        let preferred_gpu_name = gpu_info.map(|(_, n)| n);

        let existing_modes = read_parsec_vdd_registry_modes();
        let presets_ok = parsec_vdd_presets_satisfy(&existing_modes, preferred);

        let config_rev_ok = {
            let root_w = to_wide_z(r"SOFTWARE\Parsec\vdd");
            let mut hkey = HKEY::default();
            let opened = unsafe {
                RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(root_w.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut hkey,
                )
            };
            if opened.is_ok() {
                let rev = read_reg_dword(hkey, "LucideskConfigRev").unwrap_or(0);
                unsafe {
                    let _ = RegCloseKey(hkey);
                }
                rev >= LUCIDESK_VDD_CONFIG_REV
            } else {
                false
            }
        };

        let params_w = to_wide_z(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\WUDF\Services\ParsecVDA\Parameters",
        );
        let mut gpu_binding_ok = true;
        {
            let mut hkey = HKEY::default();
            let opened = unsafe {
                RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(params_w.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut hkey,
                )
            };
            if opened.is_ok() {
                let disable_change = read_reg_dword(hkey, "DisablePreferredRenderAdapterChange");
                let cur_vendor = read_reg_dword(hkey, "PreferredRenderAdapterVendorId");
                unsafe {
                    let _ = RegCloseKey(hkey);
                }
                if disable_change != Some(0) {
                    gpu_binding_ok = false;
                }
                if let Some(vid) = preferred_vendor {
                    if cur_vendor != Some(vid) {
                        gpu_binding_ok = false;
                    }
                }
            } else {
                gpu_binding_ok = false;
            }
        }

        ParsecVddConfigStatus {
            presets_ok,
            gpu_binding_ok,
            config_rev_ok,
            preferred_gpu_vendor: preferred_vendor,
            preferred_gpu_name,
        }
    }

    /// 判断指定 Windows GDI 显示器设备名（如 `\\.\DISPLAY2`）是否对应虚拟显示器驱动（无物理屏幕）。
    pub fn is_virtual_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_len = device_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(device_name.len());
        if target_len == 0 {
            return false;
        }
        let target_str = String::from_utf16_lossy(&device_name[..target_len]);
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_virtual_display_descriptor(&adapter_str)
                    || is_virtual_display_descriptor(&adapter_id)
                {
                    return true;
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_virtual_display_descriptor(&mon_str)
                        || is_virtual_display_descriptor(&mon_id)
                    {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    /// 若指定 Windows GDI 显示器（如 `\\.\DISPLAY173`）属于第三方虚拟显示器驱动（如 UU 远程 GameViewer / ToDesk / Oray / MuMu，非 Parsec VDD），
    /// 返回其适配器名称；物理显示器与 Parsec 自家虚拟屏均返回 `None`。
    pub fn third_party_virtual_display_name(device_name: &[u16; 32]) -> Option<String> {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return None;
        }
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_parsec_display_descriptor(&adapter_str)
                    || is_parsec_display_descriptor(&adapter_id)
                {
                    return None;
                }
                if is_third_party_virtual_display_descriptor(&adapter_str)
                    || is_third_party_virtual_display_descriptor(&adapter_id)
                {
                    return Some(if !adapter_str.is_empty() {
                        adapter_str
                    } else {
                        adapter_id
                    });
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_parsec_display_descriptor(&mon_str)
                        || is_parsec_display_descriptor(&mon_id)
                    {
                        return None;
                    }
                    if is_third_party_virtual_display_descriptor(&mon_str)
                        || is_third_party_virtual_display_descriptor(&mon_id)
                    {
                        return Some(if !adapter_str.is_empty() {
                            adapter_str
                        } else if !mon_str.is_empty() {
                            mon_str
                        } else {
                            mon_id
                        });
                    }
                }
                break;
            }
        }
        None
    }

    /// 判断指定 Windows GDI 显示器设备名（如 `\\.\DISPLAY2`）是否属于 Parsec 自家虚拟显示器驱动。
    pub fn is_parsec_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return false;
        }
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_parsec_display_descriptor(&adapter_str)
                    || is_parsec_display_descriptor(&adapter_id)
                {
                    return true;
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_parsec_display_descriptor(&mon_str)
                        || is_parsec_display_descriptor(&mon_id)
                    {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    pub fn is_third_party_virtual_display_device_name(device_name: &[u16; 32]) -> bool {
        third_party_virtual_display_name(device_name).is_some()
    }

    fn restart_parsec_vda_device() -> Result<()> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT,
            )
            .context("枚举显示适配器设备节点失败")?;

            let mut restarted = false;
            let mut idx = 0u32;
            loop {
                let mut dev_data = SP_DEVINFO_DATA {
                    cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInfo(dev_info, idx, &mut dev_data).is_err() {
                    break;
                }
                idx += 1;

                let mut raw = [0u8; 512];
                let mut required = 0u32;
                if SetupDiGetDeviceRegistryPropertyW(
                    dev_info,
                    &dev_data,
                    SPDRP_HARDWAREID,
                    None,
                    Some(&mut raw),
                    Some(&mut required),
                )
                .is_err()
                {
                    continue;
                }
                let u16_len = (required as usize).min(raw.len()) / 2;
                let wide: Vec<u16> = raw[..u16_len * 2]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let hwid = String::from_utf16_lossy(&wide).to_ascii_lowercase();
                if !(hwid.contains("root\\parsec\\vda")
                    || hwid.contains("parsec\\vda")
                    || hwid.contains("parsec"))
                {
                    continue;
                }

                let apply_state = |state: windows::Win32::Devices::DeviceAndDriverInstallation::SETUP_DI_STATE_CHANGE| -> Result<()> {
                    let params = SP_PROPCHANGE_PARAMS {
                        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                            InstallFunction: DIF_PROPERTYCHANGE,
                        },
                        StateChange: state,
                        Scope: DICS_FLAG_GLOBAL,
                        HwProfile: 0,
                    };
                    SetupDiSetClassInstallParamsW(
                        dev_info,
                        Some(&dev_data),
                        Some(&params.ClassInstallHeader),
                        size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                    )?;
                    SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info, Some(&dev_data))?;
                    Ok(())
                };

                // UMDF 2 驱动 (WUDFHost.exe / ParsecVDA) 必须完整执行 Disable -> Enable 才会真正卸载 mm.dll 并重新读取
                // HKLM\SOFTWARE\Parsec\vdd 与 PreferredRenderAdapterVendorId（单纯 DICS_PROPCHANGE 不会重启 UMDF 宿主）！
                if apply_state(DICS_DISABLE).is_ok() {
                    std::thread::sleep(Duration::from_millis(500));
                    if apply_state(DICS_ENABLE).is_ok() {
                        restarted = true;
                        break;
                    }
                    // 即使启用初次返回异常，再次重试一次确保绝不残留禁用态
                    std::thread::sleep(Duration::from_millis(300));
                    if apply_state(DICS_ENABLE).is_ok() {
                        restarted = true;
                        break;
                    }
                }
            }

            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            anyhow::ensure!(restarted, "未找到或未能重启 ParsecVDA 设备节点");

            let deadline = Instant::now() + Duration::from_millis(4000);
            while Instant::now() < deadline {
                if query_driver_status().is_ready() {
                    // 等待 ParsecVDA 内部的 IddCxAdapterInitAsync 完成初始化，避免紧随其后的 VDD_IOCTL_ADD
                    // 命中 Event 5 ("Failed to find an open monitor handle") 返回无效索引 16
                    std::thread::sleep(Duration::from_millis(350));
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            Ok(())
        }
    }

    /// 预写入 Parsec VDD v0.45 注册表高分预置表 (`HKLM\SOFTWARE\Parsec\vdd\{0..4}`) 与物理 GPU 绑定参数
    /// (`HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\WUDF\Services\ParsecVDA\Parameters`)：
    /// - 解决 ParsecVDA 默认未配置注册表或无头主机误绑 Microsoft Basic Render Driver 时仅暴露 1080p 与 9 FPS 软渲染问题；
    /// - 若仅更新分辨率预置表（GPU 绑定与配置版本均已就绪且未强制重载），直接免重启写入注册表，由驱动下次挂载实时读取；
    /// - 仅当 GPU 绑定变更、配置版本升级或显式要求强制重载时才执行 `Disable -> Enable` 重载设备节点。
    pub fn configure_parsec_vdd_driver(
        preferred: Option<(u32, u32)>,
        allow_restart: bool,
    ) -> Result<bool> {
        configure_parsec_vdd_driver_force(preferred, allow_restart, false)
    }

    pub fn configure_parsec_vdd_driver_force(
        preferred: Option<(u32, u32)>,
        allow_restart: bool,
        force_restart: bool,
    ) -> Result<bool> {
        let effective_preferred = preferred.or_else(read_existing_custom_preset_mode);
        let presets = build_parsec_vdd_preset_modes(effective_preferred);
        let status = inspect_parsec_vdd_config(effective_preferred);
        let preferred_vendor = status.preferred_gpu_vendor;

        if status.is_fully_configured() && !force_restart {
            return Ok(false);
        }

        // 2. 写入 5 组高分预置分辨率到 HKLM\SOFTWARE\Parsec\vdd\{0..4}
        if !status.presets_ok {
            for (slot, &(w, h, hz)) in presets.iter().enumerate() {
                let sub_w = to_wide_z(&format!(r"SOFTWARE\Parsec\vdd\{slot}"));
                let mut hkey = HKEY::default();
                let err = unsafe {
                    RegCreateKeyExW(
                        HKEY_LOCAL_MACHINE,
                        PCWSTR(sub_w.as_ptr()),
                        Some(0),
                        PCWSTR::null(),
                        REG_OPTION_NON_VOLATILE,
                        KEY_WRITE | KEY_READ,
                        None,
                        &mut hkey,
                        None,
                    )
                };
                if err.is_err() {
                    bail!(
                        "无法写入 HKLM\\SOFTWARE\\Parsec\\vdd\\{slot} (code={})",
                        err.0
                    );
                }
                let res = write_reg_dword(hkey, "width", w)
                    .and_then(|()| write_reg_dword(hkey, "height", h))
                    .and_then(|()| write_reg_dword(hkey, "hz", hz));
                unsafe {
                    let _ = RegCloseKey(hkey);
                }
                res?;
            }
        }

        // 3. 绑定物理硬件 GPU，避免无头主机 ParsecVDA 回退到 Microsoft Basic Render Driver
        let params_w = to_wide_z(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\WUDF\Services\ParsecVDA\Parameters",
        );
        if !status.gpu_binding_ok {
            let mut hkey = HKEY::default();
            let err = unsafe {
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(params_w.as_ptr()),
                    Some(0),
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE | KEY_READ,
                    None,
                    &mut hkey,
                    None,
                )
            };
            if err.is_err() {
                bail!("无法写入 ParsecVDA 渲染适配器配置 (code={})", err.0);
            }
            let mut res = write_reg_dword(hkey, "DisablePreferredRenderAdapterChange", 0);
            if res.is_ok() {
                if let Some(vid) = preferred_vendor {
                    res = write_reg_dword(hkey, "PreferredRenderAdapterVendorId", vid);
                }
            }
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            res?;
        }

        let need_restart = should_restart_parsec_vda_for_config(&status, force_restart);
        tracing::info!(
            "已更新 Parsec VDD 高分预置表与硬件 GPU 绑定 (gpu={:?}, vendor={:?}, presets={:?}, need_restart={need_restart})",
            status.preferred_gpu_name,
            preferred_vendor.map(|v| format!("0x{v:04X}")),
            presets
        );

        // 4. 仅在需要重载 GPU 绑定/升级版本/强制重载时执行 Disable -> Enable；
        //    纯分辨率预置表更新由驱动在下次挂载显示器时实时读取，无需重启设备节点！
        let mut restarted = false;
        if allow_restart && need_restart {
            match restart_parsec_vda_device() {
                Ok(()) => {
                    tracing::info!("已通过 Disable/Enable 完整重载 ParsecVDA 虚拟显示适配器，高分预置与物理 GPU 绑定已立即生效");
                    restarted = true;
                }
                Err(e) => {
                    tracing::warn!("重载 ParsecVDA 设备节点未完成（请以管理员/系统服务运行或重启电脑后生效）: {e:#}");
                    if force_restart {
                        return Err(e);
                    }
                }
            }
        }

        // 仅在真实完成重载（或原驱动尚未运行）后写入 LucideskConfigRev，确保后续不会跳过重载
        if !status.config_rev_ok && (restarted || !query_driver_status().is_ready()) {
            let root_w = to_wide_z(r"SOFTWARE\Parsec\vdd");
            let mut hkey = HKEY::default();
            let err = unsafe {
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(root_w.as_ptr()),
                    Some(0),
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE | KEY_READ,
                    None,
                    &mut hkey,
                    None,
                )
            };
            if err.is_ok() {
                let _ = write_reg_dword(hkey, "LucideskConfigRev", LUCIDESK_VDD_CONFIG_REV);
                unsafe {
                    let _ = RegCloseKey(hkey);
                }
            }
        }
        Ok(restarted)
    }

    /// RAII 虚拟显示器守卫：挂载一块 Parsec 虚拟屏并持续心跳保活，Drop 时自动安全拔除
    pub struct VirtualDisplayGuard {
        handle_raw: isize,
        display_index: u32,
        stop: Arc<AtomicBool>,
        alive: Arc<AtomicBool>,
        created_at: Instant,
        heartbeat: Option<JoinHandle<()>>,
        restore_topology: Option<SavedDisplayTopology>,
    }

    impl VirtualDisplayGuard {
        pub fn plug_in() -> Result<Self> {
            let handle = open_device_handle()
                .context("未检测到已安装的 Parsec 虚拟显示器驱动 (Root\\Parsec\\VDA)")?;

            // 关键防护（针对 ParsecVDA mm.dll v0.45 内部看门狗竞态）：
            // 驱动看门狗线程每 100ms 检查 `now - last_update_time > 1000ms`，超时会置位 `timed_out = 1`
            // 并派发清理工作项；且 `VDD_IOCTL_UPDATE` 仅更新时间戳、不会清除已置位的 `timed_out`。
            // 若空闲超 1 秒后直接发 `VDD_IOCTL_ADD`，驱动 worker 在创建完显示器后会硬性 `Sleep(3000)`，
            // 醒来发现 `timed_out == 1` 并在 3.0 秒整把刚创建的虚拟屏强行拔除 (surprise removed)！
            // 因此必须先发送 `VDD_IOCTL_UPDATE` 并启动保活心跳线程，预热排空看门狗状态后再 `VDD_IOCTL_ADD`！
            let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);

            let handle_raw = handle.0 as isize;
            let stop = Arc::new(AtomicBool::new(false));
            let alive = Arc::new(AtomicBool::new(true));
            let prev_guards = ACTIVE_VDD_GUARD_COUNT.fetch_add(1, Ordering::AcqRel);

            struct PendingGuard {
                handle_raw: isize,
                stop: Arc<AtomicBool>,
                heartbeat: Option<JoinHandle<()>>,
                committed: bool,
            }
            impl Drop for PendingGuard {
                fn drop(&mut self) {
                    if !self.committed {
                        self.stop.store(true, Ordering::Release);
                        if let Some(join) = self.heartbeat.take() {
                            let _ = join.join();
                        }
                        let h = HANDLE(self.handle_raw as *mut c_void);
                        if !h.is_invalid() {
                            unsafe {
                                let _ = CloseHandle(h);
                            }
                        }
                        ACTIVE_VDD_GUARD_COUNT.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }

            let stop_bg = stop.clone();
            let alive_bg = alive.clone();
            let heartbeat = std::thread::Builder::new()
                .name("lucidesk-vdd-keepalive".to_string())
                .spawn(move || {
                    let h = HANDLE(handle_raw as *mut c_void);
                    let mut consecutive_fails = 0u32;
                    while !stop_bg.load(Ordering::Acquire) {
                        if vdd_io_control(h, VDD_IOCTL_UPDATE, &[]).is_some() {
                            consecutive_fails = 0;
                        } else {
                            consecutive_fails = consecutive_fails.saturating_add(1);
                            if consecutive_fails == 1 || consecutive_fails >= 5 {
                                tracing::warn!(
                                    "Parsec VDD 心跳保活 IOCTL 异常 (consecutive_fails={consecutive_fails})"
                                );
                            }
                            if consecutive_fails >= 5 {
                                alive_bg.store(false, Ordering::Release);
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(80));
                    }
                })
                .ok();

            let mut pending = PendingGuard {
                handle_raw,
                stop: stop.clone(),
                heartbeat,
                committed: false,
            };

            // 若当前尚无其他保活守卫（驱动可能已空闲超过 1 秒），等待 220ms（> 2 个 100ms 看门狗周期）
            // 让驱动看门狗看到最新心跳且空闲期间入队的 timed_out 清理工作项完全排空归零。
            if prev_guards == 0 {
                std::thread::sleep(Duration::from_millis(220));
            }

            // 若驱动刚完成热重载，`IddCxAdapterInitAsync` 尚未就绪时 `VDD_IOCTL_ADD` 会返回 16 (0x10)
            // 并由驱动日志记录 Event 5 ("Failed to find an open monitor handle")；在 7 秒窗口内短重试。
            let retry_deadline = Instant::now() + Duration::from_secs(7);
            let mut display_index: Option<u32> = None;
            let mut last_invalid: Option<u32> = None;
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                match vdd_io_control(handle, VDD_IOCTL_ADD, &[]) {
                    Some(idx) if idx <= 15 => {
                        display_index = Some(idx);
                        break;
                    }
                    Some(idx) => {
                        last_invalid = Some(idx);
                        if attempt >= 3 || Instant::now() >= retry_deadline {
                            break;
                        }
                        tracing::debug!(
                            "Parsec VDD 适配器初始化尚未就绪或返回无效槽位 (attempt={attempt}, index={idx})，短暂重试..."
                        );
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    None => {
                        if attempt >= 3 || Instant::now() >= retry_deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }
            let Some(display_index) = display_index else {
                if let Some(idx) = last_invalid {
                    bail!(
                        "Parsec VDD 返回无效虚拟显示器索引 ({idx})，请重试或重启主机以释放异常驱动状态"
                    );
                }
                bail!("调用 Parsec VDD 添加虚拟显示器失败");
            };
            let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);

            pending.committed = true;
            let heartbeat = pending.heartbeat.take();
            tracing::info!(
                "已动态挂载 Parsec 虚拟显示器 (index={})，会话结束将自动卸载",
                display_index
            );

            Ok(Self {
                handle_raw,
                display_index,
                stop,
                alive,
                created_at: Instant::now(),
                heartbeat,
                restore_topology: None,
            })
        }

        pub fn display_index(&self) -> u32 {
            self.display_index
        }

        pub fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }

        pub fn age(&self) -> Duration {
            self.created_at.elapsed()
        }
    }

    impl Drop for VirtualDisplayGuard {
        fn drop(&mut self) {
            if let Some(saved) = self.restore_topology.take() {
                if !super::is_driver_reload_in_progress()
                    && !super::is_session_exclusive_guard_active()
                {
                    if let Err(e) = restore_ccd_topology(&saved) {
                        tracing::debug!(
                            "自动虚拟屏退出时恢复原显示器拓扑未完成（原物理屏可能仍关闭）: {e:#}"
                        );
                    }
                }
            }
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.heartbeat.take() {
                let _ = join.join();
            }
            let handle = HANDLE(self.handle_raw as *mut c_void);
            if !handle.is_invalid() {
                let payload = encode_remove_index_be(self.display_index);
                let _ = vdd_io_control(handle, VDD_IOCTL_REMOVE, &payload);
                let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
            ACTIVE_VDD_GUARD_COUNT.fetch_sub(1, Ordering::AcqRel);
            tracing::info!("已自动卸载 Parsec 虚拟显示器 (index={})", self.display_index);
        }
    }

    const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
    const MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;

    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    struct TargetKey {
        adapter_low: u32,
        adapter_high: i32,
        target_id: u32,
    }

    impl TargetKey {
        fn from_luid(luid: LUID, target_id: u32) -> Self {
            Self {
                adapter_low: luid.LowPart,
                adapter_high: luid.HighPart,
                target_id,
            }
        }
    }

    struct SavedDisplayTopology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    fn utf16_z_to_string(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len])
    }

    fn query_ccd(
        flags: windows::Win32::Devices::Display::QUERY_DISPLAY_CONFIG_FLAGS,
    ) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
        unsafe {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            let err = GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count);
            anyhow::ensure!(
                err.0 == 0,
                "GetDisplayConfigBufferSizes 失败 (code={})",
                err.0
            );
            if path_count == 0 {
                return Ok((Vec::new(), Vec::new()));
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let err = QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            anyhow::ensure!(err.0 == 0, "QueryDisplayConfig 失败 (code={})", err.0);
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            Ok((paths, modes))
        }
    }

    fn is_parsec_adapter(adapter_id: LUID) -> bool {
        unsafe {
            let mut info = DISPLAYCONFIG_ADAPTER_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                    size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
                    adapterId: adapter_id,
                    id: 0,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return false;
            }
            let path = utf16_z_to_string(&info.adapterDevicePath).to_ascii_lowercase();
            path.contains("parsec") || path.contains("vda") && path.contains("root#parsec")
        }
    }

    fn is_parsec_target(adapter_id: LUID, target_id: u32) -> bool {
        if is_parsec_adapter(adapter_id) {
            return true;
        }
        unsafe {
            let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: adapter_id,
                    id: target_id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return false;
            }
            let friendly = utf16_z_to_string(&info.monitorFriendlyDeviceName).to_ascii_lowercase();
            let dev_path = utf16_z_to_string(&info.monitorDevicePath).to_ascii_lowercase();
            friendly.contains("parsec") || dev_path.contains("parsec") || dev_path.contains("pscdd")
        }
    }

    fn is_microsoft_basic_display_adapter(adapter_id: LUID) -> bool {
        unsafe {
            let mut info = DISPLAYCONFIG_ADAPTER_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                    size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
                    adapterId: adapter_id,
                    id: 0,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return false;
            }
            let path = utf16_z_to_string(&info.adapterDevicePath).to_ascii_lowercase();
            path.contains("basicdisplay") || path.contains("msbdd") || path.contains("ven_1414")
        }
    }

    fn is_simulated_headless_path(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        if is_parsec_target(path.targetInfo.adapterId, path.targetInfo.id) {
            return false;
        }
        let target_available = path.targetInfo.targetAvailable.as_bool();
        let output_tech_is_other =
            path.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER;
        unsafe {
            let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return !target_available
                    || (path.targetInfo.statusFlags
                        & super::DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK)
                        != 0;
            }
            let friendly = utf16_z_to_string(&info.monitorFriendlyDeviceName);
            let dev_path = utf16_z_to_string(&info.monitorDevicePath);
            if is_virtual_display_descriptor(&friendly) || is_virtual_display_descriptor(&dev_path) {
                return false;
            }
            if is_simulated_headless_path_info(
                target_available,
                path.targetInfo.statusFlags,
                output_tech_is_other,
                info.edidManufactureId,
                info.edidProductCodeId,
                &friendly,
                &dev_path,
            ) {
                return true;
            }
            // 本机拥有独立/核显物理 GPU，但当前非虚拟屏主输出却掉进了 Microsoft Basic Display Driver（典型无头回退态）
            if is_microsoft_basic_display_adapter(path.targetInfo.adapterId)
                && detect_preferred_hardware_gpu_vendor_id().is_some()
            {
                return true;
            }
            false
        }
    }

    fn path_source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
        unsafe {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                return None;
            }
            let name = utf16_z_to_string(&src.viewGdiDeviceName);
            (!name.is_empty()).then_some(name)
        }
    }

    /// 判断指定 Windows GDI 显示器（如 `\\.\DISPLAY1`）是否为 Windows 无头模拟兜底屏
    /// （物理显示器全部断开/关机时由系统伪造的 `FORCED_AVAILABILITY_SYSTEM` 1024×768/13 FPS 伪屏）。
    pub fn is_simulated_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return false;
        }
        let Ok((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return false;
        };
        let mut matched_any = false;
        for p in &paths {
            if let Some(gdi) = path_source_gdi_name(p) {
                if gdi.eq_ignore_ascii_case(&target_str) {
                    matched_any = true;
                    if !is_simulated_headless_path(p) {
                        return false;
                    }
                }
            }
        }
        matched_any
    }

    /// 判断当前主桌面 `(0, 0)` 是否仅运行在 Windows 无头模拟兜底屏上（无真实物理屏且非虚拟屏驱动）。
    pub fn is_primary_display_simulated_headless() -> bool {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return false;
        };
        let mut found_primary = false;
        for p in &paths {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            let is_primary = modes.get(idx).is_some_and(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                }
            });
            if !is_primary {
                continue;
            }
            found_primary = true;
            if !is_simulated_headless_path(p) {
                return false;
            }
        }
        found_primary
    }

    fn is_third_party_virtual_path(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        if is_parsec_target(path.targetInfo.adapterId, path.targetInfo.id) {
            return false;
        }
        let Some(gdi) = path_source_gdi_name(path) else {
            return false;
        };
        let mut buf = [0u16; 32];
        for (dst, ch) in buf.iter_mut().zip(gdi.encode_utf16()) {
            *dst = ch;
        }
        is_third_party_virtual_display_device_name(&buf)
    }

    /// 判断当前桌面是否处于「无任何真实物理显示器，仅由第三方远控虚拟屏（如 UU 远程 GameViewer / ToDesk / Oray / MuMu）占据 `(0, 0)` 主屏」状态：
    /// 此时第三方后台服务常会每数秒强行重置该虚拟屏分辨率并引发 `0x887A0026` 中断，应自动切换至本程序可控的 Parsec 虚拟屏！
    pub fn is_primary_display_third_party_virtual_only() -> bool {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return false;
        };
        let mut primary_has_third_party = false;
        for p in &paths {
            let is_parsec = is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id);
            let is_sim = is_simulated_headless_path(p);
            let is_third_party = !is_parsec && !is_sim && is_third_party_virtual_path(p);
            // 只要存在任一真实物理显示器，绝不自动抢占用户物理屏幕拓扑
            if !is_parsec && !is_sim && !is_third_party {
                return false;
            }
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            let is_primary = modes.get(idx).is_some_and(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                }
            });
            if is_primary {
                if is_parsec {
                    return false;
                }
                if is_third_party {
                    primary_has_third_party = true;
                }
            }
        }
        primary_has_third_party
    }

    /// 检查 Windows CCD 是否存在至少一条活动的主显示器路径（若 `QueryDisplayConfig` 明确返回 0 条活动路径则返回 `false`）
    pub fn has_active_ccd_primary_path() -> bool {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return true;
        };
        if paths.is_empty() {
            return false;
        }
        if modes.is_empty() {
            return true;
        }
        paths.iter().any(|p| {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            modes.get(idx).is_some_and(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                }
            })
        })
    }

    /// 判断当前主屏是否需要被自动无头虚拟屏兜底接管（Windows 13 FPS 模拟屏，或无物理屏时被第三方远控虚拟屏独占）
    pub fn should_auto_replace_primary_with_parsec_vdd() -> bool {
        is_primary_display_simulated_headless() || is_primary_display_third_party_virtual_only()
    }

    pub fn has_active_parsec_primary_path() -> bool {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return false;
        };
        paths.iter().any(|p| {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            let is_primary = modes.get(idx).is_some_and(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                }
            });
            is_primary && is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id)
        })
    }

    /// 若当前已挂载有 Parsec 虚拟显示器目标但尚未接管 `(0, 0)` 主屏（例如锁屏 `Winlogon` 下挂屏后刚解锁回到 `Default` 桌面），
    /// 直接通过 CCD 将其提升为独占主屏，避免重复挂载第二块虚拟屏。
    pub fn activate_existing_parsec_primary() -> bool {
        if has_active_parsec_primary_path() {
            return true;
        }
        let Some(target) = list_available_parsec_targets().into_iter().next() else {
            return false;
        };
        let Some(path) = pick_path_for_target(target) else {
            return false;
        };
        if let Err(e) = apply_single_exclusive_path(path) {
            tracing::warn!("将已挂载的 Parsec 虚拟屏提升为主屏失败: {e:#}");
            return false;
        }
        let settle_deadline = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < settle_deadline {
            if has_active_parsec_primary_path() {
                std::thread::sleep(Duration::from_millis(100));
                return true;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        has_active_parsec_primary_path()
    }

    fn list_available_parsec_targets() -> HashSet<TargetKey> {
        let mut set = HashSet::new();
        let Ok((paths, _)) = query_ccd(QDC_ALL_PATHS) else {
            return set;
        };
        for p in &paths {
            if p.targetInfo.targetAvailable.as_bool()
                && is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id)
            {
                set.insert(TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id));
            }
        }
        set
    }

    fn count_active_non_parsec_paths() -> usize {
        let Ok((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return 0;
        };
        paths
            .iter()
            .filter(|p| {
                !is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id)
                    && !is_simulated_headless_path(p)
            })
            .count()
    }

    /// 统计当前具有独立桌面坐标区域的活动显示器数量（复制/镜像屏合并为 1 块，扩展屏按实际数量统计）
    fn count_active_unique_desktops() -> usize {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return 0;
        };
        let mut origins: HashSet<(i32, i32)> = HashSet::new();
        for p in &paths {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            if let Some(m) = modes.get(idx) {
                if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    origins.insert((pos.x, pos.y));
                }
            }
        }
        origins.len()
    }

    fn pick_path_for_target(target: TargetKey) -> Option<DISPLAYCONFIG_PATH_INFO> {
        let (paths, _) = query_ccd(QDC_ALL_PATHS).ok()?;
        let mut best: Option<DISPLAYCONFIG_PATH_INFO> = None;
        for p in paths {
            if TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id) != target {
                continue;
            }
            if !p.targetInfo.targetAvailable.as_bool() {
                continue;
            }
            let is_active = (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
            let better = match best {
                None => true,
                Some(prev) => {
                    let prev_active = (prev.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
                    (is_active && !prev_active)
                        || (is_active == prev_active && p.sourceInfo.id < prev.sourceInfo.id)
                }
            };
            if better {
                best = Some(p);
            }
        }
        best
    }

    fn apply_single_exclusive_path(mut path: DISPLAYCONFIG_PATH_INFO) -> Result<()> {
        path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        path.targetInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        let paths = [path];
        // 严禁传 SDC_SAVE_TO_DATABASE：仅内存中临时切换拓扑，断电/异常重启自动回归原物理显示器！
        let status = unsafe {
            SetDisplayConfig(
                Some(&paths),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        anyhow::ensure!(
            status == 0,
            "SetDisplayConfig 切换独占虚拟屏失败 (code={status})"
        );
        Ok(())
    }

    fn restore_ccd_topology(saved: &SavedDisplayTopology) -> Result<()> {
        if saved.paths.is_empty() {
            return Ok(());
        }
        let status = unsafe {
            SetDisplayConfig(
                Some(&saved.paths),
                Some(&saved.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status == 0 {
            return Ok(());
        }
        // 兜底：若模式索引已变化，清空 modeInfoIdx 允许 Windows 自动协商原始路径的合法模式
        let mut relaxed = saved.paths.clone();
        for p in &mut relaxed {
            p.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            p.sourceInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
            p.targetInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        }
        let status2 = unsafe {
            SetDisplayConfig(
                Some(&relaxed),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status2 == 0 {
            return Ok(());
        }
        // 最终兜底：切回系统默认扩展拓扑
        let status3 = unsafe {
            SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES)
        };
        anyhow::ensure!(
            status3 == 0,
            "恢复原始显示器拓扑失败 (codes={status}/{status2}/{status3})"
        );
        Ok(())
    }

    fn ensure_extend_topology() {
        unsafe {
            let _ = SetDisplayConfig(
                None,
                None,
                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
            );
        }
    }

    fn count_active_real_physical_paths() -> usize {
        let Ok((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return 0;
        };
        paths
            .iter()
            .filter(|p| {
                !is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id)
                    && !is_simulated_headless_path(p)
                    && !is_third_party_virtual_path(p)
            })
            .count()
    }

    /// 无头兜底专用：挂载一块 Parsec 虚拟显示器并确保其接管 `(0, 0)` 主屏（彻底替代 Windows 13 FPS 模拟屏、第三方冲突虚拟屏、已关机物理屏或无输出黑屏）。
    pub fn plug_in_and_activate_primary() -> Result<VirtualDisplayGuard> {
        let can_restart = list_available_parsec_targets().is_empty();
        let _ = configure_parsec_vdd_driver(None, can_restart);
        let replacing_simulated = is_primary_display_simulated_headless();
        let replacing_third_party = is_primary_display_third_party_virtual_only();
        // 若当前仍存在活动物理显示器路径（例如 HDMI/DP 物理关屏后显卡仍保持 EDID 握手），
        // 预先快照其 CCD 拓扑，在本次自动虚拟屏 Drop 退出时尽最大努力还原原显示器布局。
        let saved_physical_topology = if !replacing_simulated
            && !replacing_third_party
            && count_active_real_physical_paths() > 0
        {
            query_ccd(QDC_ONLY_ACTIVE_PATHS)
                .ok()
                .filter(|(p, _)| !p.is_empty())
                .map(|(paths, modes)| SavedDisplayTopology { paths, modes })
        } else {
            None
        };

        let before_targets = list_available_parsec_targets();
        let mut guard = VirtualDisplayGuard::plug_in()?;

        let deadline = Instant::now() + Duration::from_millis(2800);
        let mut chosen_target: Option<TargetKey> = None;
        while Instant::now() < deadline {
            if has_active_parsec_primary_path() && !should_auto_replace_primary_with_parsec_vdd() {
                std::thread::sleep(Duration::from_millis(120));
                return Ok(guard);
            }
            let cur_targets = list_available_parsec_targets();
            if let Some(&new_t) = cur_targets.difference(&before_targets).next() {
                chosen_target = Some(new_t);
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        if chosen_target.is_none() {
            chosen_target = list_available_parsec_targets().into_iter().next();
        }

        // 若替换的是 Windows 模拟屏或无输出，先给系统 400ms 窗口观察是否会自动撤掉模拟屏并提升 Parsec 为主屏；
        // 若替换的是第三方虚拟屏或仍保持 EDID 的已关屏物理显示器，Windows 不会自动停用它，直接执行 CCD 独占切换！
        if !replacing_third_party && saved_physical_topology.is_none() {
            let auto_promote_deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < auto_promote_deadline {
                if has_active_parsec_primary_path()
                    && !should_auto_replace_primary_with_parsec_vdd()
                {
                    std::thread::sleep(Duration::from_millis(100));
                    return Ok(guard);
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        }

        if let Some(target) = chosen_target {
            if let Some(path) = pick_path_for_target(target) {
                if let Err(e) = apply_single_exclusive_path(path) {
                    tracing::warn!("自动兜底切换 Parsec 虚拟屏为主屏返回异常: {e:#}");
                } else {
                    guard.restore_topology = saved_physical_topology;
                    let settle_deadline = Instant::now() + Duration::from_millis(2000);
                    while Instant::now() < settle_deadline {
                        if has_active_parsec_primary_path()
                            && !should_auto_replace_primary_with_parsec_vdd()
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
        }
        Ok(guard)
    }

    /// 单个远控会话的虚拟显示器生命周期控制器（支持独占虚拟主屏、动态扩展虚拟副屏与断连自动还原）
    pub struct VirtualDisplaySessionController {
        guards: Vec<VirtualDisplayGuard>,
        exclusive_mode: bool,
        closed: bool,
        saved_topology: Option<SavedDisplayTopology>,
        driver_installing: bool,
        last_notice: Option<String>,
        last_preferred_size: Option<(u32, u32)>,
        deferred_exclusive_request: Option<Option<(u32, u32)>>,
        last_auto_reload_at: Option<Instant>,
    }

    impl VirtualDisplaySessionController {
        pub fn new() -> Self {
            Self {
                guards: Vec::new(),
                exclusive_mode: false,
                closed: false,
                saved_topology: None,
                driver_installing: false,
                last_notice: None,
                last_preferred_size: None,
                deferred_exclusive_request: None,
                last_auto_reload_at: None,
            }
        }

        /// 当目标分辨率 `(pw, ph)` 已写入注册表但当前虚拟屏仍未暴露该模式时（常见于驱动仍停留在软件渲染器
        /// 或启动时尚未加载新预置），自动执行一次安全热重载 (`DriverReloadGuard` + `Disable -> Enable`)，
        /// 通知采集线程释放旧句柄、重载物理 GPU 绑定与高分预置表后再重新挂载独占虚拟屏。
        fn auto_reload_and_replug_exclusive(&mut self, pw: u32, ph: u32) -> Result<bool> {
            if self.closed
                || self
                    .last_auto_reload_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
            {
                return Ok(false);
            }
            self.last_auto_reload_at = Some(Instant::now());
            tracing::info!(
                "Parsec 虚拟屏尚未暴露目标模式 {pw}×{ph}，自动执行一次安全驱动热重载以加载物理 GPU 绑定与自定义分辨率..."
            );
            {
                let _reload_guard = super::DriverReloadGuard::acquire();
                self.set_exclusive_mode(false);
                self.guards.clear();
                let wait_deadline = Instant::now() + Duration::from_millis(2600);
                while Instant::now() < wait_deadline && super::active_guard_count() > 0 {
                    std::thread::sleep(Duration::from_millis(80));
                }
                configure_parsec_vdd_driver_force(Some((pw, ph)), true, true)?;
            }
            if self.closed {
                return Ok(false);
            }
            let retry_before = list_available_parsec_targets();
            let fresh_guard = VirtualDisplayGuard::plug_in()?;
            self.guards.push(fresh_guard);
            let retry_deadline = Instant::now() + Duration::from_millis(3000);
            let mut retry_target: Option<TargetKey> = None;
            while Instant::now() < retry_deadline {
                let cur = list_available_parsec_targets();
                if let Some(&t) = cur.difference(&retry_before).next() {
                    retry_target = Some(t);
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if retry_target.is_none() {
                retry_target = list_available_parsec_targets().into_iter().next();
            }
            if let Some(path) = retry_target.and_then(pick_path_for_target) {
                apply_single_exclusive_path(path)?;
                let settle = Instant::now() + Duration::from_millis(2200);
                while Instant::now() < settle {
                    if count_active_unique_desktops() >= 1 && count_active_non_parsec_paths() == 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
                std::thread::sleep(Duration::from_millis(180));
                self.set_exclusive_mode(true);
                return Ok(true);
            }
            Ok(false)
        }

        fn set_exclusive_mode(&mut self, active: bool) {
            if self.exclusive_mode == active {
                return;
            }
            self.exclusive_mode = active;
            if active {
                SESSION_EXCLUSIVE_OWNED_GUARD.fetch_add(1, Ordering::AcqRel);
            } else {
                let _ = SESSION_EXCLUSIVE_OWNED_GUARD.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |v| Some(v.saturating_sub(1)),
                );
            }
        }

        /// 标记会话已结束并立即卸载全部会话虚拟屏、还原物理显示器拓扑；
        /// 此后即使后台异步驱动重载任务延迟完成，也绝不会再次启用独占或扩展虚拟屏。
        pub fn close_for_shutdown(&mut self) {
            self.closed = true;
            self.deferred_exclusive_request = None;
            if let Err(e) = self.disable_all(true) {
                tracing::warn!("会话结束清理虚拟显示器异常: {e:#}");
            }
        }

        pub fn is_closed(&self) -> bool {
            self.closed
        }

        pub fn is_deferred_for_secure_desktop(&self) -> bool {
            self.deferred_exclusive_request.is_some()
        }

        pub fn has_deferred_exclusive(&self) -> bool {
            self.deferred_exclusive_request.is_some()
        }

        pub fn take_deferred_exclusive(&mut self) -> Option<Option<(u32, u32)>> {
            self.deferred_exclusive_request.take()
        }

        pub fn set_installing(&mut self, installing: bool, notice: Option<String>) {
            self.driver_installing = installing;
            if notice.is_some() {
                self.last_notice = notice;
            }
        }

        pub fn set_notice(&mut self, notice: Option<String>) {
            self.last_notice = notice;
        }

        pub fn is_exclusive(&self) -> bool {
            self.exclusive_mode
        }

        pub fn is_installing(&self) -> bool {
            self.driver_installing
        }

        pub fn last_preferred_size(&self) -> Option<(u32, u32)> {
            self.last_preferred_size
        }

        /// 清理因驱动重载/热插拔而失效的旧虚拟显示器句柄守卫
        pub fn prune_stale_guards(&mut self) {
            self.guards.retain(|g| g.is_alive());
            if self.guards.is_empty() {
                self.set_exclusive_mode(false);
            }
        }

        /// 对齐内存守卫与系统真实 CCD 状态：
        /// 若 Parsec 虚拟屏在驱动内部意外掉线/被系统 surprise-remove（即使心跳句柄仍能通信），
        /// 自动释放残留僵尸句柄并同步重置 `exclusive_mode`，防止界面永久卡在「仅用虚拟屏 · 已开启」。
        pub fn reconcile_live_state(&mut self) -> bool {
            if self.driver_installing {
                return false;
            }
            let prev_exclusive = self.exclusive_mode;
            let prev_guards = self.guards.len();
            self.prune_stale_guards();

            if !self.guards.is_empty()
                && self
                    .guards
                    .iter()
                    .all(|g| g.age() >= Duration::from_millis(3500))
            {
                let parsec_targets_gone = list_available_parsec_targets().is_empty();
                let exclusive_lost = self.exclusive_mode
                    && !has_active_parsec_primary_path()
                    && self.guards.len() == 1;
                if parsec_targets_gone || exclusive_lost {
                    tracing::warn!(
                        "检测到 Parsec 虚拟显示器已从系统 CCD 拓扑中消失 (exclusive={}, guards={}, targets_gone={})，自动重置会话状态并释放残留句柄",
                        self.exclusive_mode,
                        self.guards.len(),
                        parsec_targets_gone
                    );
                    self.set_exclusive_mode(false);
                    self.saved_topology = None;
                    self.guards.clear();
                    self.last_notice = Some(
                        "检测到虚拟显示器已被系统意外移除，已同步重置状态；可重新点击「仅用虚拟屏」"
                            .to_string(),
                    );
                    return true;
                }
            }

            if prev_exclusive != self.exclusive_mode || prev_guards != self.guards.len() {
                if prev_exclusive && !self.exclusive_mode {
                    self.saved_topology = None;
                    self.last_notice = Some(
                        "检测到虚拟显示器心跳已断开，已同步重置状态；可重新点击「仅用虚拟屏」"
                            .to_string(),
                    );
                }
                return true;
            }
            false
        }

        /// 执行 ParsecVDA `Disable -> Enable` 重载前调用：
        /// 主动卸载全部会话虚拟屏并关闭所有 `ROOT\DISPLAY\...` 设备句柄，避免本进程否决 PnP 禁用导致 `DN_NEED_RESTART`。
        /// 返回重载前的 `(was_exclusive, last_preferred_size)` 以便重载后按原配置恢复。
        pub fn release_for_driver_reload(&mut self) -> (bool, Option<(u32, u32)>) {
            let was_exclusive = self.exclusive_mode;
            let preferred = self.last_preferred_size;
            if let Err(e) = self.disable_all(true) {
                tracing::warn!("重载驱动前释放会话虚拟屏句柄异常: {e:#}");
            }
            (was_exclusive, preferred)
        }

        pub fn snapshot(
            &self,
            auto_fallback_active: bool,
            primary_is_hdr: bool,
        ) -> RemoteVirtualDisplayState {
            let status = query_driver_status();
            let (driver_ready, driver_version) = match status {
                VirtualDisplayDriverStatus::Ready { minor_version } => {
                    (true, Some(format!("v0.{minor_version}")))
                }
                _ => (false, None),
            };
            let mode = if self.exclusive_mode {
                VirtualDisplayMode::Exclusive
            } else if !self.guards.is_empty() {
                VirtualDisplayMode::Extended
            } else if auto_fallback_active {
                VirtualDisplayMode::AutoFallback
            } else {
                VirtualDisplayMode::Off
            };
            let virtual_count = if !self.guards.is_empty() {
                self.guards.len() as u32
            } else if auto_fallback_active {
                1
            } else {
                0
            };
            RemoteVirtualDisplayState {
                supported: true,
                driver_ready,
                driver_installing: self.driver_installing,
                driver_version,
                mode,
                virtual_count,
                max_virtual_displays: MAX_SESSION_VIRTUAL_DISPLAYS,
                can_install_driver: true,
                primary_is_hdr,
                last_notice: self.last_notice.clone(),
            }
        }

        pub fn enable_exclusive(
            &mut self,
            auto_fallback_active: bool,
            preferred_size: Option<(u32, u32)>,
        ) -> Result<()> {
            if self.closed {
                bail!("远控会话已结束，取消启用独占虚拟屏");
            }
            let valid_preferred = preferred_size
                .filter(|&(w, h)| (800..=7680).contains(&w) && (600..=4320).contains(&h));
            if let Some(sz) = valid_preferred {
                self.last_preferred_size = Some(sz);
            }
            let _ = self.reconcile_live_state();
            if !query_driver_status().is_ready() {
                let msg = "远端尚未安装虚拟显示器驱动，请先点击一键安装";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            }

            // 锁屏 / PIN 登录 / UAC 安全桌面期间绝不调用 SetDisplayConfig 或热插第二块虚拟屏，
            // 仅预写目标分辨率到注册表（不重启驱动），暂存请求待解锁进入 Default 桌面后自动完成适配。
            if crate::win_desktop::is_input_desktop_secure() {
                if let Some(sz) = valid_preferred {
                    if let Err(e) = configure_parsec_vdd_driver(Some(sz), false) {
                        tracing::debug!("锁屏期间预写 Parsec VDD 分辨率注册表失败: {e:#}");
                    }
                }
                self.deferred_exclusive_request = Some(valid_preferred);
                self.last_notice = Some(
                    "远端正处于锁屏界面，已暂存虚拟屏分辨率适配，解锁进入桌面后自动生效"
                        .to_string(),
                );
                tracing::info!(
                    "远端处于 Winlogon 安全桌面，暂缓启用/刷新独占虚拟屏 (preferred={:?})，待解锁进入桌面后自动执行",
                    valid_preferred
                );
                return Ok(());
            }
            self.deferred_exclusive_request = None;

            let need_refresh_for_preferred = valid_preferred.is_some_and(|(w, h)| {
                !inspect_parsec_vdd_config(Some((w, h))).presets_ok
                    || !crate::display_control::primary_supports_mode(w, h)
            });

            if self.exclusive_mode {
                if has_active_parsec_primary_path() {
                    if !need_refresh_for_preferred {
                        self.last_notice = Some("当前已处于「仅使用虚拟屏」模式".to_string());
                        return Ok(());
                    }
                    // 已在独占虚拟屏，但目标自定义分辨率（如中途将窗口移到 MacBook 屏）不在旧虚拟屏枚举表中：
                    // 更新注册表 0 号槽后热挂载一块新虚拟屏并先切过去再卸载旧虚拟屏，全程零回切物理屏闪烁！
                    let Some((pw, ph)) = valid_preferred else {
                        return Ok(());
                    };
                    if let Err(e) = configure_parsec_vdd_driver(Some((pw, ph)), false) {
                        tracing::warn!("刷新自定义虚拟屏预置 {pw}×{ph} 失败: {e:#}");
                        if !inspect_parsec_vdd_config(Some((pw, ph))).presets_ok {
                            return Ok(());
                        }
                    }
                    let before_targets = list_available_parsec_targets();
                    let new_guard = match VirtualDisplayGuard::plug_in() {
                        Ok(g) => g,
                        Err(e) => {
                            self.last_notice = Some(format!("刷新虚拟屏分辨率挂载失败: {e:#}"));
                            return Err(e);
                        }
                    };
                    let deadline = Instant::now() + Duration::from_millis(2800);
                    let mut chosen_target: Option<TargetKey> = None;
                    while Instant::now() < deadline {
                        let cur_targets = list_available_parsec_targets();
                        if let Some(&new_t) = cur_targets.difference(&before_targets).next() {
                            chosen_target = Some(new_t);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    let Some(target) = chosen_target else {
                        drop(new_guard);
                        let msg = "刷新虚拟屏分辨率时未检测到新显示路径，请重试";
                        self.last_notice = Some(msg.to_string());
                        bail!("{msg}");
                    };
                    let Some(path) = pick_path_for_target(target) else {
                        drop(new_guard);
                        let msg = "刷新虚拟屏分辨率时未找到可用输出路径";
                        self.last_notice = Some(msg.to_string());
                        bail!("{msg}");
                    };
                    if let Err(e) = apply_single_exclusive_path(path) {
                        drop(new_guard);
                        self.last_notice = Some(format!("刷新虚拟屏模式切换失败: {e:#}"));
                        return Err(e);
                    }
                    let settle_deadline = Instant::now() + Duration::from_millis(2200);
                    while Instant::now() < settle_deadline {
                        if count_active_unique_desktops() >= 1
                            && count_active_non_parsec_paths() == 0
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    std::thread::sleep(Duration::from_millis(120));
                    // 先把新守卫接管独占主屏后再释放旧守卫，避免物理屏回闪
                    let old_guards = std::mem::replace(&mut self.guards, vec![new_guard]);
                    drop(old_guards);
                    if !crate::display_control::primary_supports_mode(pw, ph)
                        && inspect_parsec_vdd_config(Some((pw, ph))).presets_ok
                    {
                        if let Err(e) = self.auto_reload_and_replug_exclusive(pw, ph) {
                            tracing::warn!("刷新独占虚拟屏后自动热重载驱动未完成: {e:#}");
                        }
                    }
                    self.last_notice = Some(format!(
                        "已更新虚拟屏分辨率预置并适配 {pw}×{ph}（断开自动恢复原显示器）"
                    ));
                    tracing::info!("已无闪切刷新独占 Parsec 虚拟屏以支持 {pw}×{ph}");
                    return Ok(());
                }
                tracing::warn!("独占虚拟屏状态与系统主屏不一致，清理残留句柄后重新挂载");
                self.set_exclusive_mode(false);
                self.saved_topology = None;
                self.guards.clear();
            }

            let can_restart = self.guards.is_empty() && list_available_parsec_targets().is_empty();
            let config_write_err = configure_parsec_vdd_driver(preferred_size, can_restart).err();
            if let Some(ref e) = config_write_err {
                tracing::warn!("预配置 Parsec VDD 注册表/重载未成功: {e:#}");
            }

            let primary_ready_for_preferred = valid_preferred
                .map(|(w, h)| crate::display_control::primary_supports_mode(w, h))
                .unwrap_or(true);
            let presets_ready_after = valid_preferred
                .map(|sz| inspect_parsec_vdd_config(Some(sz)).presets_ok)
                .unwrap_or(true);

            let non_parsec_active = count_active_non_parsec_paths();
            if auto_fallback_active
                && non_parsec_active == 0
                && self.guards.is_empty()
                && !should_auto_replace_primary_with_parsec_vdd()
                && (primary_ready_for_preferred || !presets_ready_after)
            {
                let cfg_diag = inspect_parsec_vdd_config(preferred_size);
                self.last_notice = Some(if !cfg_diag.is_fully_configured() {
                    "当前处于无头虚拟屏兜底模式，且虚拟屏尚未写入 2K/4K 与物理显卡绑定，请点击「修复/重载驱动」"
                        .to_string()
                } else {
                    "当前已处于无头虚拟屏兜底模式（无活动物理屏）".to_string()
                });
                return Ok(());
            }

            // 快照当前活动物理屏拓扑，供关闭虚拟屏或断开连接时精确还原
            let saved_before = if self.saved_topology.is_none() && non_parsec_active > 0 {
                query_ccd(QDC_ONLY_ACTIVE_PATHS)
                    .ok()
                    .filter(|(p, _)| !p.is_empty())
                    .map(|(paths, modes)| SavedDisplayTopology { paths, modes })
            } else {
                None
            };

            let before_targets = list_available_parsec_targets();
            let plugged_new = if self.guards.is_empty() {
                let guard = match VirtualDisplayGuard::plug_in() {
                    Ok(g) => g,
                    Err(e) => {
                        self.last_notice = Some(format!("挂载虚拟显示器失败: {e:#}"));
                        return Err(e);
                    }
                };
                self.guards.push(guard);
                true
            } else {
                false
            };

            // 等待 Windows PnP 与 CCD 识别出新的 Parsec 虚拟显示目标
            let deadline = Instant::now() + Duration::from_millis(2800);
            let mut chosen_target: Option<TargetKey> = None;
            while Instant::now() < deadline {
                let cur_targets = list_available_parsec_targets();
                if let Some(&new_t) = cur_targets.difference(&before_targets).next() {
                    chosen_target = Some(new_t);
                    break;
                }
                if !plugged_new {
                    if let Some(&existing) = cur_targets.iter().next() {
                        chosen_target = Some(existing);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if chosen_target.is_none() {
                chosen_target = list_available_parsec_targets().into_iter().next();
            }

            let Some(target) = chosen_target else {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                let msg = "已挂载虚拟屏但未检测到 Parsec 显示路径，请重试";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            };

            let Some(path) = pick_path_for_target(target) else {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                let msg = "未找到可用的 Parsec 虚拟屏输出路径";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            };

            if let Err(e) = apply_single_exclusive_path(path) {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                self.last_notice = Some(format!("切换「仅使用虚拟屏」失败: {e:#}"));
                return Err(e);
            }

            // 等待 Windows 完成主屏切换并就绪
            let settle_deadline = Instant::now() + Duration::from_millis(2200);
            while Instant::now() < settle_deadline {
                if count_active_unique_desktops() >= 1 && count_active_non_parsec_paths() == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            std::thread::sleep(Duration::from_millis(120));

            if self.saved_topology.is_none() {
                self.saved_topology = saved_before;
            }
            self.set_exclusive_mode(true);
            if let Some((pw, ph)) = valid_preferred {
                if !crate::display_control::primary_supports_mode(pw, ph)
                    && inspect_parsec_vdd_config(Some((pw, ph))).presets_ok
                {
                    if let Err(e) = self.auto_reload_and_replug_exclusive(pw, ph) {
                        tracing::warn!("首次切换虚拟屏后自动热重载驱动未完成: {e:#}");
                    }
                }
            }
            self.last_notice = Some(
                "已切入「仅使用虚拟屏」（标准 SDR 画面，原显示器已暂时屏蔽，断开自动恢复）"
                    .to_string(),
            );
            tracing::info!("已切换至独占 Parsec 虚拟主屏模式 (guards={})", self.guards.len());
            Ok(())
        }

        pub fn add_extended(&mut self, preferred_size: Option<(u32, u32)>) -> Result<()> {
            if self.closed {
                bail!("远控会话已结束，取消新增虚拟副屏");
            }
            if let Some((w, h)) = preferred_size {
                if (800..=7680).contains(&w) && (600..=4320).contains(&h) {
                    self.last_preferred_size = Some((w, h));
                }
            }
            let _ = self.reconcile_live_state();
            if !query_driver_status().is_ready() {
                let msg = "远端尚未安装虚拟显示器驱动，请先点击一键安装";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            }
            if (self.guards.len() as u32) >= MAX_SESSION_VIRTUAL_DISPLAYS {
                let msg = format!(
                    "单次会话最多挂载 {MAX_SESSION_VIRTUAL_DISPLAYS} 块虚拟显示器"
                );
                self.last_notice = Some(msg.clone());
                bail!("{msg}");
            }

            let can_restart = self.guards.is_empty() && list_available_parsec_targets().is_empty();
            if let Err(e) = configure_parsec_vdd_driver(preferred_size, can_restart) {
                tracing::debug!("预配置 Parsec VDD 注册表未写入（可能非管理员进程）: {e:#}");
            }

            let before_desktops = count_active_unique_desktops();
            let before_targets = list_available_parsec_targets();
            let before_secondary: HashSet<[u16; 32]> = crate::dxgi::additional_displays()
                .unwrap_or_default()
                .into_iter()
                .map(|(dev, _, _)| dev)
                .collect();
            let guard = match VirtualDisplayGuard::plug_in() {
                Ok(g) => g,
                Err(e) => {
                    self.last_notice = Some(format!("挂载虚拟扩展副屏失败: {e:#}"));
                    return Err(e);
                }
            };

            let deadline = Instant::now() + Duration::from_millis(2800);
            let mut nudged_extend = false;
            let mut new_secondary_dev: Option<[u16; 32]> = None;
            while Instant::now() < deadline {
                if let Ok(cur_list) = crate::dxgi::additional_displays() {
                    if let Some((dev, _, _)) =
                        cur_list.into_iter().find(|(d, _, _)| !before_secondary.contains(d))
                    {
                        new_secondary_dev = Some(dev);
                        break;
                    }
                }
                let cur_desktops = count_active_unique_desktops();
                if cur_desktops > before_desktops && new_secondary_dev.is_some() {
                    break;
                }
                // 若 Windows 默认把新虚拟屏设成“复制”或“未激活”，主动切到扩展模式
                if !nudged_extend
                    && deadline.saturating_duration_since(Instant::now())
                        < Duration::from_millis(2100)
                {
                    let cur_targets = list_available_parsec_targets();
                    if cur_targets.len() > before_targets.len() || !cur_targets.is_empty() {
                        ensure_extend_topology();
                        nudged_extend = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            std::thread::sleep(Duration::from_millis(120));

            // 若指定了目标分辨率（如主控端本机 2K/4K），自动将新挂载的 Parsec 虚拟副屏从出厂 1080p 升至匹配分辨率
            let mut applied_res: Option<(u32, u32)> = None;
            if let (Some(dev), Some((tw, th))) = (new_secondary_dev, preferred_size) {
                if tw >= 800 && th >= 600 {
                    match crate::display_control::set_device_resolution_by_name(&dev, tw, th) {
                        Ok(mode) => {
                            applied_res = Some((mode.width, mode.height));
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        Err(e) => {
                            tracing::debug!(
                                "自动设置新虚拟副屏目标分辨率 {tw}×{th} 失败（保留默认模式）: {e:#}"
                            );
                        }
                    }
                }
            }

            self.guards.push(guard);
            let total = self.guards.len();
            let res_note = applied_res
                .map(|(w, h)| format!("（{w}×{h}）"))
                .unwrap_or_default();
            self.last_notice = Some(format!(
                "已新增虚拟扩展副屏{res_note}（当前共 {total} 块虚拟屏，顶部标签可切换或在副屏调整分辨率）"
            ));
            tracing::info!(
                "已新增 Parsec 虚拟扩展副屏 (total_guards={total}, applied={:?})",
                applied_res
            );
            Ok(())
        }

        pub fn remove_last_extended(&mut self) -> Result<()> {
            let min_keep = usize::from(self.exclusive_mode);
            if self.guards.len() <= min_keep {
                self.last_notice = Some("当前没有可移除的虚拟扩展副屏".to_string());
                return Ok(());
            }
            let before_desktops = count_active_unique_desktops();
            // 立即 drop 守卫以触发停止心跳与 VDD_IOCTL_REMOVE 拔屏，再等待 Windows 完成桌面拓扑收敛
            drop(self.guards.pop());
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                if count_active_unique_desktops() < before_desktops {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            std::thread::sleep(Duration::from_millis(80));
            self.last_notice = Some(if self.guards.is_empty() {
                "已移除全部虚拟扩展副屏".to_string()
            } else {
                format!("已移除 1 块虚拟副屏（剩余 {} 块虚拟屏）", self.guards.len())
            });
            Ok(())
        }

        pub fn disable_all(&mut self, force_for_shutdown: bool) -> Result<()> {
            self.deferred_exclusive_request = None;
            if !self.exclusive_mode && self.guards.is_empty() {
                self.last_notice = None;
                return Ok(());
            }

            if self.exclusive_mode {
                // 若存在额外虚拟副屏，先拔除副屏
                while self.guards.len() > 1 {
                    drop(self.guards.pop());
                }

                if let Some(saved) = self.saved_topology.as_ref() {
                    if let Err(e) = restore_ccd_topology(saved) {
                        tracing::warn!("恢复原始显示器拓扑返回异常: {e:#}");
                    }
                } else {
                    ensure_extend_topology();
                }

                let deadline = Instant::now() + Duration::from_millis(1600);
                while Instant::now() < deadline {
                    if count_active_non_parsec_paths() > 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }

                // 防黑屏保护：会话运行中若原物理屏确实已拔线/断电不可恢复，绝不拔除最后一块虚拟屏！
                if !force_for_shutdown && count_active_non_parsec_paths() == 0 {
                    self.last_notice = Some(
                        "未检测到可恢复的物理显示器，已保留主虚拟屏以防止黑屏".to_string(),
                    );
                    return Ok(());
                }

                self.set_exclusive_mode(false);
                self.saved_topology = None;
                self.guards.clear();
                std::thread::sleep(Duration::from_millis(220));
                self.last_notice = Some("已关闭虚拟屏并恢复原始显示器".to_string());
                tracing::info!("已关闭独占虚拟屏并恢复原始物理显示器拓扑");
                return Ok(());
            }

            self.guards.clear();
            std::thread::sleep(Duration::from_millis(200));
            self.last_notice = Some("已卸载全部虚拟显示器".to_string());
            Ok(())
        }
    }

    impl Drop for VirtualDisplaySessionController {
        fn drop(&mut self) {
            if let Err(e) = self.disable_all(true) {
                tracing::warn!("会话结束清理虚拟显示器异常: {e:#}");
            }
            self.set_exclusive_mode(false);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{ParsecVddConfigStatus, VirtualDisplayDriverStatus, MAX_SESSION_VIRTUAL_DISPLAYS};
    use anyhow::{bail, Result};
    use my_remote_proto::{RemoteVirtualDisplayState, VirtualDisplayMode};

    pub fn query_driver_status() -> VirtualDisplayDriverStatus {
        VirtualDisplayDriverStatus::Unsupported
    }

    pub fn detect_preferred_hardware_gpu_info() -> Option<(u32, String)> {
        None
    }

    pub fn detect_preferred_hardware_gpu_vendor_id() -> Option<u32> {
        None
    }

    pub fn inspect_parsec_vdd_config(_preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
        ParsecVddConfigStatus::default()
    }

    pub fn read_existing_custom_preset_mode() -> Option<(u32, u32)> {
        None
    }

    pub fn ensure_console_display_power_monitor() {}

    pub fn is_console_display_off() -> bool {
        false
    }

    pub fn console_display_off_duration() -> Option<std::time::Duration> {
        None
    }

    pub fn is_virtual_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_parsec_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn third_party_virtual_display_name(_device_name: &[u16; 32]) -> Option<String> {
        None
    }

    pub fn is_third_party_virtual_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_simulated_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_primary_display_simulated_headless() -> bool {
        false
    }

    pub fn is_primary_display_third_party_virtual_only() -> bool {
        false
    }

    pub fn has_active_ccd_primary_path() -> bool {
        true
    }

    pub fn has_active_parsec_primary_path() -> bool {
        false
    }

    pub fn activate_existing_parsec_primary() -> bool {
        false
    }

    pub fn should_auto_replace_primary_with_parsec_vdd() -> bool {
        false
    }

    pub fn plug_in_and_activate_primary() -> Result<VirtualDisplayGuard> {
        VirtualDisplayGuard::plug_in()
    }

    pub fn configure_parsec_vdd_driver(
        _preferred: Option<(u32, u32)>,
        _allow_restart: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    pub fn configure_parsec_vdd_driver_force(
        _preferred: Option<(u32, u32)>,
        _allow_restart: bool,
        _force_restart: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    pub struct VirtualDisplayGuard;

    impl VirtualDisplayGuard {
        pub fn plug_in() -> Result<Self> {
            bail!("当前平台不支持 Windows Parsec 虚拟显示器驱动")
        }

        pub fn display_index(&self) -> u32 {
            0
        }

        pub fn is_alive(&self) -> bool {
            false
        }

        pub fn age(&self) -> std::time::Duration {
            std::time::Duration::ZERO
        }
    }

    pub struct VirtualDisplaySessionController;

    impl VirtualDisplaySessionController {
        pub fn new() -> Self {
            Self
        }

        pub fn set_installing(&mut self, _installing: bool, _notice: Option<String>) {}

        pub fn set_notice(&mut self, _notice: Option<String>) {}

        pub fn is_exclusive(&self) -> bool {
            false
        }

        pub fn is_installing(&self) -> bool {
            false
        }

        pub fn last_preferred_size(&self) -> Option<(u32, u32)> {
            None
        }

        pub fn is_closed(&self) -> bool {
            false
        }

        pub fn is_deferred_for_secure_desktop(&self) -> bool {
            false
        }

        pub fn has_deferred_exclusive(&self) -> bool {
            false
        }

        pub fn take_deferred_exclusive(&mut self) -> Option<Option<(u32, u32)>> {
            None
        }

        pub fn close_for_shutdown(&mut self) {}

        pub fn prune_stale_guards(&mut self) {}

        pub fn reconcile_live_state(&mut self) -> bool {
            false
        }

        pub fn release_for_driver_reload(&mut self) -> (bool, Option<(u32, u32)>) {
            (false, None)
        }

        pub fn snapshot(
            &self,
            _auto_fallback_active: bool,
            primary_is_hdr: bool,
        ) -> RemoteVirtualDisplayState {
            RemoteVirtualDisplayState {
                supported: false,
                driver_ready: false,
                driver_installing: false,
                driver_version: None,
                mode: VirtualDisplayMode::Off,
                virtual_count: 0,
                max_virtual_displays: MAX_SESSION_VIRTUAL_DISPLAYS,
                can_install_driver: false,
                primary_is_hdr,
                last_notice: None,
            }
        }

        pub fn enable_exclusive(
            &mut self,
            _auto_fallback_active: bool,
            _preferred_size: Option<(u32, u32)>,
        ) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn add_extended(&mut self, _preferred_size: Option<(u32, u32)>) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn remove_last_extended(&mut self) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn disable_all(&mut self, _force_for_shutdown: bool) -> Result<()> {
            Ok(())
        }
    }
}

pub use imp::{
    activate_existing_parsec_primary, configure_parsec_vdd_driver,
    configure_parsec_vdd_driver_force, console_display_off_duration,
    detect_preferred_hardware_gpu_info, detect_preferred_hardware_gpu_vendor_id,
    ensure_console_display_power_monitor, has_active_ccd_primary_path,
    has_active_parsec_primary_path, inspect_parsec_vdd_config, is_console_display_off,
    is_parsec_display_device_name, is_primary_display_simulated_headless,
    is_primary_display_third_party_virtual_only, is_simulated_display_device_name,
    is_third_party_virtual_display_device_name, is_virtual_display_device_name,
    plug_in_and_activate_primary, query_driver_status, read_existing_custom_preset_mode,
    should_auto_replace_primary_with_parsec_vdd, third_party_virtual_display_name,
    VirtualDisplayGuard, VirtualDisplaySessionController,
};

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_proto::VirtualDisplayMode;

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

        // 标准 2K 直接复现固定 5 组预置，不触发无谓重排
        assert_eq!(build_parsec_vdd_preset_modes(Some((2560, 1440))), base);

        // 非标超宽/MacBook Retina 分辨率自动置于 0 号槽，并保留 4K/2K/16:10
        let ultrawide = build_parsec_vdd_preset_modes(Some((3440, 1440)));
        assert_eq!(ultrawide[0], (3440, 1440, 60));
        assert!(ultrawide.contains(&(3840, 2160, 60)));
        assert!(ultrawide.contains(&(2560, 1440, 60)));
    }

    #[test]
    fn virtual_display_descriptor_matches_vdd_without_touching_physical_gpus() {
        assert!(is_virtual_display_descriptor("Parsec Virtual Display Adapter"));
        assert!(is_virtual_display_descriptor(r"ROOT\PARSEC\VDA"));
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
    fn session_controller_snapshot_reflects_auto_fallback_and_hdr() {
        let ctrl = VirtualDisplaySessionController::new();
        let off = ctrl.snapshot(false, false);
        assert_eq!(off.mode, VirtualDisplayMode::Off);
        assert_eq!(off.virtual_count, 0);
        assert!(!off.primary_is_hdr);

        let auto_hdr = ctrl.snapshot(true, true);
        assert!(auto_hdr.primary_is_hdr);
        #[cfg(windows)]
        {
            assert!(auto_hdr.supported);
            assert_eq!(auto_hdr.mode, VirtualDisplayMode::AutoFallback);
            assert_eq!(auto_hdr.virtual_count, 1);
        }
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
        // 真实无头机器观测值：IN_USE (0x01) | FORCED_AVAILABILITY_SYSTEM (0x10), edid=0:0, path=""
        assert!(is_simulated_headless_target_info(0x11, 0, 0, "", ""));
        assert!(is_simulated_headless_target_info(0x05, 0, 0, "", "  "));
        assert!(is_simulated_headless_target_info(0x09, 0, 0, "", ""));

        // 真实物理显示器（有 EDID 与设备路径，无 FORCED_AVAILABILITY）绝不误判
        assert!(!is_simulated_headless_target_info(
            0x01,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        // 无 EDID 老式 VGA 显示器（非强制可用且有监视器设备路径）绝不误判
        assert!(!is_simulated_headless_target_info(
            0x01,
            0,
            0,
            "",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));
        // 即使带有 forced 标志，只要存在有效 EDID 或非空监视器路径（如 ParsecVDA）也绝不误判
        assert!(!is_simulated_headless_target_info(
            0x11,
            0x4123,
            0x0000,
            "Parsec Virtual Display",
            r"\\?\DISPLAY#PSCDD00#..."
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
        // 第三方远控虚拟屏（可能每 5 秒强行锁回分辨率并触发 0x887A0026）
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

        // Parsec 自家虚拟屏绝不误判为第三方冲突虚拟屏
        assert!(!is_third_party_virtual_display_descriptor(
            "Parsec Virtual Display Adapter"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            r"ROOT\PARSEC\VDA"
        ));
        assert!(!is_third_party_virtual_display_descriptor(
            r"MONITOR\PSCDD00"
        ));

        // 真实物理显卡与物理显示器绝不误判
        assert!(!is_third_party_virtual_display_descriptor(
            "NVIDIA GeForce RTX 4070 SUPER"
        ));
        assert!(!is_third_party_virtual_display_descriptor("DELL S2719DGF"));
        assert!(!is_third_party_virtual_display_descriptor(""));
    }

    #[test]
    fn closed_session_controller_rejects_reenable_after_shutdown() {
        let mut ctrl = VirtualDisplaySessionController::new();
        ctrl.close_for_shutdown();
        #[cfg(windows)]
        {
            assert!(ctrl.is_closed());
            assert!(ctrl.enable_exclusive(false, None).is_err());
            assert!(ctrl.add_extended(None).is_err());
        }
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

        // MacBook Retina 自定义分辨率写入 0 号槽并挤掉默认 1920×1080 后：
        // 通用检查 (preferred=None) 仍应判定为已配置就绪，绝不误报“尚未完成 2K/4K 预置”
        let mac_modes: Vec<(u32, u32)> = build_parsec_vdd_preset_modes(Some((3420, 2214)))
            .into_iter()
            .map(|(w, h, _)| (w, h))
            .collect();
        assert!(parsec_vdd_presets_satisfy(&mac_modes, None));
        assert!(parsec_vdd_presets_satisfy(&mac_modes, Some((3420, 2214))));
        assert!(parsec_vdd_presets_satisfy(&mac_modes, Some((1920, 1080))));
        assert!(!parsec_vdd_presets_satisfy(&mac_modes, Some((3440, 1440))));

        // 缺少核心高分预置或槽位不足 5 个时应判定为未就绪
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
        assert!(
            !should_restart_parsec_vda_for_config(&ready_gpu_and_rev, false),
            "仅变更分辨率预置表时不应触发 Disable/Enable 重载"
        );
        assert!(
            should_restart_parsec_vda_for_config(&ready_gpu_and_rev, true),
            "用户显式请求修复/重载驱动时必须执行重启"
        );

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
    fn driver_reload_guard_tracks_active_reload_scope() {
        assert!(!is_driver_reload_in_progress());
        {
            let _g1 = DriverReloadGuard::acquire();
            assert!(is_driver_reload_in_progress());
            {
                let _g2 = DriverReloadGuard::acquire();
                assert!(is_driver_reload_in_progress());
            }
            assert!(is_driver_reload_in_progress());
        }
        assert!(!is_driver_reload_in_progress());
    }

    #[test]
    fn simulated_headless_path_detector_catches_unavailable_default_monitor_and_cached_edid() {
        // 1. 物理显示器已断开/关机，Windows CCD 明确报告 targetAvailable == false
        assert!(is_simulated_headless_path_info(
            false,
            0x01,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));

        // 2. Windows 10/11 关屏后创建系统模拟屏并挂 Default_Monitor 占位路径
        assert!(is_simulated_headless_path_info(
            true,
            0x11,
            false,
            0,
            0,
            "Default Monitor",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));

        // 3. Windows 11 拓扑持久化在 FORCED_AVAILABILITY_SYSTEM (0x10) 下仍保留关屏前缓存 EDID
        assert!(is_simulated_headless_path_info(
            true,
            0x11,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));

        // 4. FORCED_AVAILABILITY_BOOT/PATH 且输出技术为 OTHER 或无 EDID 占位路径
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

        // 5. 正常亮屏物理显示器（targetAvailable=true 且无 FORCED_AVAILABILITY）绝不误判
        assert!(!is_simulated_headless_path_info(
            true,
            0x01,
            false,
            0x10AC,
            0xD0E6,
            "DELL S2719DGF",
            r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256"
        ));
        // 正常亮屏的老式无 EDID VGA 显示器（targetAvailable=true 且无 FORCED_AVAILABILITY）绝不误判
        assert!(!is_simulated_headless_path_info(
            true,
            0x01,
            false,
            0,
            0,
            "",
            r"\\?\DISPLAY#Default_Monitor#4&1234"
        ));
        // 虚拟显示器（Parsec 与第三方）由专属分支处理，绝不归类为 Windows 模拟屏
        assert!(!is_simulated_headless_path_info(
            false,
            0x11,
            true,
            0x4123,
            0,
            "Parsec Virtual Display",
            r"\\?\DISPLAY#PSCDD00#..."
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
        // 死守卫始终立即释放
        assert_eq!(
            decide_stale_vdd_guard_action(false, 500, 0, Some(0)),
            StaleVddGuardAction::DropDead
        );

        // 用户在锁屏输入 PIN 花了 20 秒，刚刚解锁切回 Default 桌面（since_secure_exit < 5s）：
        // 绝不可因 guard_age=20s 而在首帧误杀唯一虚拟屏！
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 10_000, Some(100)),
            StaleVddGuardAction::Keep
        );
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 10_000, Some(4_999)),
            StaleVddGuardAction::Keep
        );

        // 解锁满 5 秒后，若持续无输出时间不足 6 秒仍保持等待
        assert_eq!(
            decide_stale_vdd_guard_action(true, 20_000, 2_000, Some(5_500)),
            StaleVddGuardAction::Keep
        );
        // 守卫年龄本身不足 6 秒也不提前重置
        assert_eq!(
            decide_stale_vdd_guard_action(true, 4_500, 6_500, None),
            StaleVddGuardAction::Keep
        );

        // 仅当离开安全桌面 >= 5 秒（或未处于解锁过渡）、守卫存活 >= 6 秒且持续无输出 >= 6 秒时才触发激活/重置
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

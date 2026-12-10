//! Windows 显示器 PnP 真实在位校验（`GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT`）与 CCD 路径分类器
//!
//! 一次性根治日志中查出的两类幽灵屏根因：
//! 1. 修复 `pscdd` → `psccdd` 拼写失误（真实 Parsec 虚拟显示器硬件 ID 为 `MONITOR\PSCCDD0` / `DISPLAY\PSCCDD0\...`），
//!    同时保留对旧 `pscdd` 字样的兼容；
//! 2. 取消对 Parsec `FORCED_AVAILABILITY_SYSTEM (0x10)` 幽灵屏的盲豁免，并通过 `GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT`
//!    核验目标监视器是否真实存在于 PnP 树中，将死掉的 Parsec/第三方虚拟屏精准归类为 `DisplayPathKind::GhostVirtual`，
//!    杜绝将其误认作活动物理屏或可用虚拟屏目标。

use std::collections::HashSet;

/// Windows CCD 目标强制可用标志掩码（无真实物理显示器时，Windows 会通过
/// `DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_BOOT | PATH | SYSTEM` 伪造模拟/幽灵占位屏）。
pub const DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM: u32 = 0x0000_0010;
pub const DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK: u32 =
    0x0000_0004 | 0x0000_0008 | DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM;

/// 统一的 CCD 路径权威分类结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayPathKind {
    /// 真实在位的物理显示器（CCD 与 PnP 均有效）
    RealPhysical,
    /// 真实在位的 Parsec 虚拟显示器（无 `0x10` 强制占位且 PnP 在位）
    LiveParsecVirtual,
    /// 真实在位的第三方远控虚拟显示器（GameViewer / ToDesk / Oray / MuMu 等）
    ThirdPartyVirtual,
    /// 已失效的幽灵虚拟显示器（Parsec/第三方虚拟屏带有 `0x10`、`targetAvailable=false` 或不在 PnP `DIGCF_PRESENT` 中）
    GhostVirtual,
    /// Windows 无头模拟兜底屏 / 不可用物理占位屏 / BasicDisplay 回退屏
    SimulatedHeadless,
}

impl DisplayPathKind {
    #[inline]
    pub fn is_live_real_or_parsec(self) -> bool {
        matches!(self, Self::RealPhysical | Self::LiveParsecVirtual)
    }

    #[inline]
    pub fn requires_auto_vdd_replacement(self) -> bool {
        matches!(
            self,
            Self::SimulatedHeadless | Self::GhostVirtual | Self::ThirdPartyVirtual
        )
    }
}

/// 将 Windows PnP 实例 ID（如 `DISPLAY\PSCCDD0\1&33320F0&1&UID256`）或 CCD `monitorDevicePath`
/// （如 `\\?\DISPLAY#PSCCDD0#1&33320f0&1&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}`）
/// 规范化为统一小写键 `"display\\psccdd0\\1&33320f0&1&uid256"` 以便精确 1:1 匹配。
pub fn normalize_monitor_device_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_prefix = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\\.\"))
        .unwrap_or(trimmed);
    let without_guid = match without_prefix.find("#{") {
        Some(idx) => &without_prefix[..idx],
        None => without_prefix,
    };
    let normalized = without_guid.replace('#', "\\").to_ascii_lowercase();
    let normalized = normalized.trim_matches('\\').to_string();
    (!normalized.is_empty()).then_some(normalized)
}

/// 核验给定 CCD `monitorDevicePath` 是否存在于当前 `GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT` 快照中：
/// - `None` 表示 PnP 查询不可用或 `device_path` 为空，交由 CCD 标志继续判定；
/// - `Some(true)` 表示目标监视器在 PnP 树中真实在位；
/// - `Some(false)` 表示 PnP 查询成功且该监视器已不存在（幽灵/断连残留）。
pub fn check_pnp_monitor_present(
    present_monitors: Option<&HashSet<String>>,
    device_path: &str,
) -> Option<bool> {
    let set = present_monitors?;
    let key = normalize_monitor_device_key(device_path)?;
    Some(set.contains(&key))
}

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

/// 判断 Windows 显示适配器或监视器描述字符串是否属于 Parsec 自家虚拟显示器驱动。
///
/// 修复历史拼写失误：同时识别真实硬件 ID `PSCCDD`（如 `MONITOR\PSCCDD0` / `DISPLAY\PSCCDD0\...`）
/// 与旧测试字样 `PSCDD`。
pub fn is_parsec_display_descriptor(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.contains("parsec") || lower.contains("psccdd") || lower.contains("pscdd")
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

/// 纯逻辑判定：CCD 活动路径是否属于 Windows 无头模拟兜底屏或已断连的强制占位屏（非真实物理显示器、非 IddCx 虚拟屏）。
pub fn is_simulated_headless_path_info(
    target_available: bool,
    status_flags: u32,
    output_technology_is_other: bool,
    edid_manufacture_id: u16,
    edid_product_code_id: u16,
    friendly_name: &str,
    device_path: &str,
) -> bool {
    // 虚拟显示器（含 ParsecVDA 与第三方 IddCx）由 `classify_ccd_path` 归类为 Live/ThirdParty/GhostVirtual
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

/// CCD 路径分类纯逻辑输入（支持跨平台无头单测）
#[derive(Debug, Clone, Copy)]
pub struct CcdPathClassificationInput<'a> {
    pub is_parsec_adapter: bool,
    pub is_basic_display_adapter: bool,
    pub has_hardware_gpu: bool,
    pub target_available: bool,
    pub status_flags: u32,
    pub output_technology_is_other: bool,
    pub edid_manufacture_id: u16,
    pub edid_product_code_id: u16,
    pub friendly_name: &'a str,
    pub device_path: &'a str,
    pub adapter_or_gdi_is_third_party: bool,
    /// `Some(true)` = PnP `GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT` 确认存在；
    /// `Some(false)` = PnP 查询成功但该监视器不存在（幽灵/断连残留）；
    /// `None` = PnP 不可用或路径为空。
    pub pnp_monitor_present: Option<bool>,
}

/// 权威 CCD 路径分类器：
/// - 彻底取消对 Parsec `0x10` (`FORCED_AVAILABILITY_SYSTEM`) / `!target_available` / PnP 缺席幽灵屏的盲豁免；
/// - 区分 `RealPhysical`、`LiveParsecVirtual`、`ThirdPartyVirtual`、`GhostVirtual`、`SimulatedHeadless`。
pub fn classify_ccd_path(input: &CcdPathClassificationInput<'_>) -> DisplayPathKind {
    let is_parsec = input.is_parsec_adapter
        || is_parsec_display_descriptor(input.friendly_name)
        || is_parsec_display_descriptor(input.device_path);
    let is_third_party = !is_parsec
        && (input.adapter_or_gdi_is_third_party
            || is_third_party_virtual_display_descriptor(input.friendly_name)
            || is_third_party_virtual_display_descriptor(input.device_path));

    let forced_system = (input.status_flags & DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM) != 0;
    let pnp_absent = input.pnp_monitor_present == Some(false);

    if is_parsec {
        if !input.target_available || forced_system || pnp_absent {
            return DisplayPathKind::GhostVirtual;
        }
        return DisplayPathKind::LiveParsecVirtual;
    }

    if is_third_party {
        if !input.target_available || forced_system || pnp_absent {
            return DisplayPathKind::GhostVirtual;
        }
        return DisplayPathKind::ThirdPartyVirtual;
    }

    if is_simulated_headless_path_info(
        input.target_available,
        input.status_flags,
        input.output_technology_is_other,
        input.edid_manufacture_id,
        input.edid_product_code_id,
        input.friendly_name,
        input.device_path,
    ) {
        return DisplayPathKind::SimulatedHeadless;
    }

    if input.is_basic_display_adapter && input.has_hardware_gpu {
        return DisplayPathKind::SimulatedHeadless;
    }

    if pnp_absent {
        return DisplayPathKind::SimulatedHeadless;
    }

    DisplayPathKind::RealPhysical
}

/// Windows 实时枚举当前在位 PnP 监视器实例键集合（`GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT`）。
///
/// 返回 `Some(set)` 表示 SetupAPI 枚举成功（即使 `set` 为空，亦精确代表当前无任何在位监视器）；
/// 仅当 `SetupDiGetClassDevsW` 本身失败时返回 `None`。
#[cfg(windows)]
pub fn query_present_pnp_monitors() -> Option<HashSet<String>> {
    use std::mem::size_of;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
        SetupDiGetDeviceInstanceIdW, DIGCF_PRESENT, SP_DEVINFO_DATA,
    };

    /// Monitor device setup class GUID (`GUID_DEVCLASS_MONITOR`): `{4d36e96e-e325-11ce-bfc1-08002be10318}`
    const GUID_DEVCLASS_MONITOR: GUID = GUID::from_values(
        0x4d36_e96e,
        0xe325,
        0x11ce,
        [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
    );

    unsafe {
        let dev_info = SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_MONITOR),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        )
        .ok()?;

        let mut present = HashSet::new();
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

            let mut buf = [0u16; 512];
            let mut required = 0u32;
            if SetupDiGetDeviceInstanceIdW(
                dev_info,
                &dev_data,
                Some(&mut buf),
                Some(&mut required),
            )
            .is_ok()
            {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let raw = String::from_utf16_lossy(&buf[..len]);
                if let Some(key) = normalize_monitor_device_key(&raw) {
                    present.insert(key);
                }
            } else if required as usize > buf.len() {
                let mut dyn_buf = vec![0u16; required as usize];
                if SetupDiGetDeviceInstanceIdW(
                    dev_info,
                    &dev_data,
                    Some(&mut dyn_buf),
                    None,
                )
                .is_ok()
                {
                    let len = dyn_buf
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(dyn_buf.len());
                    let raw = String::from_utf16_lossy(&dyn_buf[..len]);
                    if let Some(key) = normalize_monitor_device_key(&raw) {
                        present.insert(key);
                    }
                }
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(dev_info);
        Some(present)
    }
}

#[cfg(not(windows))]
pub fn query_present_pnp_monitors() -> Option<HashSet<String>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ccd_monitor_path_and_pnp_instance_id_identically() {
        let pnp = r"DISPLAY\PSCCDD0\1&33320F0&1&UID256";
        let ccd = r"\\?\DISPLAY#PSCCDD0#1&33320f0&1&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let k_pnp = normalize_monitor_device_key(pnp).unwrap();
        let k_ccd = normalize_monitor_device_key(ccd).unwrap();
        assert_eq!(k_pnp, k_ccd);
        assert_eq!(k_pnp, r"display\psccdd0\1&33320f0&1&uid256");
        assert_eq!(normalize_monitor_device_key("   "), None);
    }

    #[test]
    fn parsec_descriptor_matches_real_psccdd0_and_legacy_pscdd() {
        assert!(is_parsec_display_descriptor(r"MONITOR\PSCCDD0"));
        assert!(is_parsec_display_descriptor(
            r"DISPLAY\PSCCDD0\1&33320F0&1&UID256"
        ));
        assert!(is_parsec_display_descriptor(
            r"\\?\DISPLAY#PSCCDD0#1&33320f0&1&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
        ));
        assert!(is_parsec_display_descriptor(r"MONITOR\PSCDD00"));
        assert!(is_parsec_display_descriptor("Parsec Virtual Display Adapter"));
        assert!(!is_third_party_virtual_display_descriptor(
            r"MONITOR\PSCCDD0"
        ));
        assert!(!is_parsec_display_descriptor("DELL U2723QE"));
    }

    #[test]
    fn classify_ccd_path_rejects_ghost_parsec_0x10_and_pnp_absent_monitors() {
        let mut present = HashSet::new();
        present.insert(
            normalize_monitor_device_key(r"DISPLAY\PSCCDD0\1&33320F0&1&UID256").unwrap(),
        );

        let parsec_path =
            r"\\?\DISPLAY#PSCCDD0#1&33320f0&1&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

        // 1. 正常在位 Parsec 虚拟屏（targetAvailable=true, 无 0x10, PnP 在位）-> LiveParsecVirtual
        let live = classify_ccd_path(&CcdPathClassificationInput {
            is_parsec_adapter: true,
            is_basic_display_adapter: false,
            has_hardware_gpu: true,
            target_available: true,
            status_flags: 0x01,
            output_technology_is_other: true,
            edid_manufacture_id: 0x4123,
            edid_product_code_id: 0,
            friendly_name: "Generic Monitor (ParsecVDA)",
            device_path: parsec_path,
            adapter_or_gdi_is_third_party: false,
            pnp_monitor_present: check_pnp_monitor_present(Some(&present), parsec_path),
        });
        assert_eq!(live, DisplayPathKind::LiveParsecVirtual);

        // 2. Parsec 0x10 强制可用幽灵屏（即使 adapter 是 Parsec 且 targetAvailable=true）-> GhostVirtual！
        let ghost_0x10 = classify_ccd_path(&CcdPathClassificationInput {
            is_parsec_adapter: true,
            is_basic_display_adapter: false,
            has_hardware_gpu: true,
            target_available: true,
            status_flags: 0x11, // IN_USE | FORCED_AVAILABILITY_SYSTEM
            output_technology_is_other: true,
            edid_manufacture_id: 0x4123,
            edid_product_code_id: 0,
            friendly_name: "",
            device_path: parsec_path,
            adapter_or_gdi_is_third_party: false,
            pnp_monitor_present: Some(true),
        });
        assert_eq!(ghost_0x10, DisplayPathKind::GhostVirtual);
        assert!(ghost_0x10.requires_auto_vdd_replacement());

        // 3. Parsec 路径虽无 0x10，但 PnP `GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT` 确认已拔出（空集合）-> GhostVirtual！
        let empty_pnp = HashSet::new();
        let ghost_pnp = classify_ccd_path(&CcdPathClassificationInput {
            is_parsec_adapter: true,
            is_basic_display_adapter: false,
            has_hardware_gpu: true,
            target_available: true,
            status_flags: 0x01,
            output_technology_is_other: true,
            edid_manufacture_id: 0x4123,
            edid_product_code_id: 0,
            friendly_name: "",
            device_path: parsec_path,
            adapter_or_gdi_is_third_party: false,
            pnp_monitor_present: check_pnp_monitor_present(Some(&empty_pnp), parsec_path),
        });
        assert_eq!(ghost_pnp, DisplayPathKind::GhostVirtual);

        // 4. 物理屏缓存路径不在 PnP 现存监视器集合中 -> SimulatedHeadless（拒绝误判为真实物理屏）
        let dead_phys_path = r"\\?\DISPLAY#DELD0E6#1&28a6823a&d&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let dead_phys = classify_ccd_path(&CcdPathClassificationInput {
            is_parsec_adapter: false,
            is_basic_display_adapter: false,
            has_hardware_gpu: true,
            target_available: true,
            status_flags: 0x01,
            output_technology_is_other: false,
            edid_manufacture_id: 0x10AC,
            edid_product_code_id: 0xD0E6,
            friendly_name: "DELL S2719DGF",
            device_path: dead_phys_path,
            adapter_or_gdi_is_third_party: false,
            pnp_monitor_present: check_pnp_monitor_present(Some(&present), dead_phys_path),
        });
        assert_eq!(dead_phys, DisplayPathKind::SimulatedHeadless);

        // 5. 真实物理屏在 PnP 中确认在位 -> RealPhysical
        present.insert(normalize_monitor_device_key(dead_phys_path).unwrap());
        let live_phys = classify_ccd_path(&CcdPathClassificationInput {
            is_parsec_adapter: false,
            is_basic_display_adapter: false,
            has_hardware_gpu: true,
            target_available: true,
            status_flags: 0x01,
            output_technology_is_other: false,
            edid_manufacture_id: 0x10AC,
            edid_product_code_id: 0xD0E6,
            friendly_name: "DELL S2719DGF",
            device_path: dead_phys_path,
            adapter_or_gdi_is_third_party: false,
            pnp_monitor_present: check_pnp_monitor_present(Some(&present), dead_phys_path),
        });
        assert_eq!(live_phys, DisplayPathKind::RealPhysical);
    }

    #[cfg(windows)]
    #[test]
    fn windows_live_pnp_monitor_query_succeeds_safely() {
        let present = query_present_pnp_monitors();
        assert!(present.is_some(), "SetupDiGetClassDevsW(GUID_DEVCLASS_MONITOR) should succeed");
        println!("[Win PnP Present Monitors] count={} keys={:?}", present.as_ref().unwrap().len(), present);
    }
}

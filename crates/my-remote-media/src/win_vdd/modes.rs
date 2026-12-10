//! Parsec VDD v0.45 注册表 2K/4K 高分预置表与物理 GPU 绑定配置

use super::ParsecVddConfigStatus;

/// Parsec VDD 注册表配置版本号
pub const LUCIDESK_VDD_CONFIG_REV: u32 = 2;

/// 生成写入 `HKLM\SOFTWARE\Parsec\vdd\{0..4}` 的 5 组预置分辨率 `(width, height, hz)`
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

/// 校验注册表 `HKLM\SOFTWARE\Parsec\vdd\{0..4}` 中已存在的 5 组模式是否满足高分预置要求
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

/// 从已读取的注册表预置列表中提取非默认 5 组的自定义分辨率（如 MacBook `3420×2214` / 超宽屏）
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
pub fn should_restart_parsec_vda_for_config(
    status: &ParsecVddConfigStatus,
    force_restart: bool,
) -> bool {
    force_restart || !status.gpu_binding_ok || !status.config_rev_ok
}

#[cfg(windows)]
mod imp {
    use super::{
        build_parsec_vdd_preset_modes, extract_custom_preset_mode, parsec_vdd_presets_satisfy,
        should_restart_parsec_vda_for_config, ParsecVddConfigStatus, LUCIDESK_VDD_CONFIG_REV,
    };
    use crate::win_vdd::driver_io::{
        detect_preferred_hardware_gpu_info, query_driver_status, restart_parsec_vda_device,
    };
    use anyhow::{bail, Result};
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
        REG_VALUE_TYPE,
    };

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

    pub fn read_existing_custom_preset_mode() -> Option<(u32, u32)> {
        let existing = read_parsec_vdd_registry_modes();
        extract_custom_preset_mode(&existing)
    }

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
}

#[cfg(not(windows))]
mod imp {
    use super::ParsecVddConfigStatus;
    use anyhow::Result;

    pub fn read_existing_custom_preset_mode() -> Option<(u32, u32)> {
        None
    }

    pub fn inspect_parsec_vdd_config(_preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
        ParsecVddConfigStatus::default()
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
}

pub use imp::{
    configure_parsec_vdd_driver, configure_parsec_vdd_driver_force, inspect_parsec_vdd_config,
    read_existing_custom_preset_mode,
};

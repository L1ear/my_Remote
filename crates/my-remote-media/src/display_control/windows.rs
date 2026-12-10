//! Windows 原生显示分辨率与 DPI 缩放后端（GDI `EnumDisplaySettingsW` / `ChangeDisplaySettingsExW` + CCD DPI）
//!
//! 关键策略区分：
//! - **真实物理屏 (`DisplayPanelKind::Physical`)**：采用纯动态 `CDS_TYPE(0)`，绝不修改物理屏注册表默认模式；
//! - **会话 Parsec 虚拟屏 (`DisplayPanelKind::SessionParsecVirtual`)**：采用 `CDS_UPDATEREGISTRY | CDS_RESET`
//!   固化当前会话虚拟屏模式，彻底抵抗 GameViewer/ToDesk 等第三方虚拟屏 PnP 拔出或锁屏切桌面导致的 `1920×1080` 回弹！

use super::{pick_best_mode, DisplayPanelKind, RawDisplaySnapshot};
use my_remote_proto::DisplayModeInfo;
use windows::Win32::Graphics::Gdi::*;

pub(super) struct PlatformDisplayBackend {
    primary_device_name: Option<Vec<u16>>,
    initial_panel: DisplayPanelKind,
    original_devmode: Option<DEVMODEW>,
}

fn wide_vec_to_fixed_32(wide: &[u16]) -> [u16; 32] {
    let mut fixed = [0u16; 32];
    for (dst, &ch) in fixed.iter_mut().zip(wide.iter()) {
        *dst = ch;
        if ch == 0 {
            break;
        }
    }
    fixed
}

fn classify_windows_device_panel(dev_wide: Option<&[u16]>) -> DisplayPanelKind {
    let Some(wide) = dev_wide else {
        return DisplayPanelKind::OtherVirtualOrSimulated;
    };
    let fixed = wide_vec_to_fixed_32(wide);
    if crate::win_vdd::is_parsec_display_device_name(&fixed) {
        return DisplayPanelKind::SessionParsecVirtual;
    }
    if crate::win_vdd::is_virtual_display_device_name(&fixed)
        || crate::win_vdd::is_simulated_display_device_name(&fixed)
    {
        return DisplayPanelKind::OtherVirtualOrSimulated;
    }
    DisplayPanelKind::Physical
}

impl PlatformDisplayBackend {
    pub(super) fn new() -> Self {
        let primary_device_name = find_primary_device_name();
        let initial_panel = classify_windows_device_panel(primary_device_name.as_deref());
        let dev = match &primary_device_name {
            Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
            None => windows::core::PCWSTR::null(),
        };
        let original_devmode = unsafe {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut dm).as_bool()
                && dm.dmPelsWidth > 0
                && dm.dmPelsHeight > 0
            {
                Some(dm)
            } else {
                None
            }
        };
        Self {
            primary_device_name,
            initial_panel,
            original_devmode,
        }
    }

    pub(super) fn initial_panel_kind(&self) -> DisplayPanelKind {
        self.initial_panel
    }

    pub(super) fn active_panel_kind(&self) -> DisplayPanelKind {
        let active = find_primary_device_name();
        classify_windows_device_panel(active.as_deref())
    }

    fn active_primary_device_name(&self) -> Option<Vec<u16>> {
        find_primary_device_name().or_else(|| self.primary_device_name.clone())
    }

    pub(super) fn is_on_original_primary_device(&self) -> bool {
        match (&self.primary_device_name, find_primary_device_name()) {
            (Some(orig), Some(cur)) => orig.eq_ignore_ascii_case_u16(&cur),
            _ => true,
        }
    }

    fn device_pcwstr(&self) -> windows::core::PCWSTR {
        match &self.primary_device_name {
            Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
            None => windows::core::PCWSTR::null(),
        }
    }

    pub(super) fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        // 实时探测当前活动主显示器名称，兼容热插拔与「仅用虚拟屏」主屏切换
        let active_dev = self.active_primary_device_name();
        let dev = match &active_dev {
            Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
            None => windows::core::PCWSTR::null(),
        };
        let (mut cur_w, mut cur_h, mut cur_hz) = (fallback_size.0, fallback_size.1, 60u32);
        let mut cur_orientation: Option<u32> = None;

        unsafe {
            let mut cur_dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut cur_dm).as_bool() {
                if cur_dm.dmPelsWidth > 0 && cur_dm.dmPelsHeight > 0 {
                    cur_w = cur_dm.dmPelsWidth;
                    cur_h = cur_dm.dmPelsHeight;
                }
                if cur_dm.dmDisplayFrequency > 0 {
                    cur_hz = cur_dm.dmDisplayFrequency;
                }
                if (cur_dm.dmFields & DM_DISPLAYORIENTATION).0 != 0 {
                    cur_orientation = Some(cur_dm.Anonymous1.Anonymous2.dmDisplayOrientation.0);
                }
            }

            // 联合枚举标准模式与 EDS_RAWMODE 原始驱动模式，防止 Windows 对虚拟显示器隐藏 2K/4K 等非 EDID 裁剪模式
            let mut by_res = enumerate_device_modes_win(dev, cur_orientation);

            // 确保当前分辨率一定在列表中
            if cur_w > 0 && cur_h > 0 {
                by_res
                    .entry((cur_w, cur_h))
                    .and_modify(|h| *h = (*h).max(cur_hz))
                    .or_insert(cur_hz);
            }

            let mut modes: Vec<DisplayModeInfo> = by_res
                .into_iter()
                .map(|((width, height), refresh_hz)| DisplayModeInfo {
                    width,
                    height,
                    refresh_hz,
                })
                .collect();
            modes.sort_by(|a, b| {
                let area_a = u64::from(a.width) * u64::from(a.height);
                let area_b = u64::from(b.width) * u64::from(b.height);
                area_b.cmp(&area_a).then_with(|| b.width.cmp(&a.width))
            });

            let (cur_scale, avail_scales) = win_query_primary_dpi().unwrap_or((100, vec![100]));

            RawDisplaySnapshot {
                current_width: cur_w,
                current_height: cur_h,
                current_refresh_hz: cur_hz,
                current_scale_percent: cur_scale,
                available_scales: avail_scales,
                available_modes: modes,
            }
        }
    }

    pub(super) fn set_resolution(
        &self,
        width: u32,
        height: u32,
        preferred_hz: u32,
        panel_kind: DisplayPanelKind,
    ) -> anyhow::Result<()> {
        let active_dev = self.active_primary_device_name();
        let dev = match &active_dev {
            Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
            None => windows::core::PCWSTR::null(),
        };
        // 双重核验：仅当明确绑定到具体的 Parsec 虚拟屏设备名时才启用 CDS_UPDATEREGISTRY，
        // 绝不对真实物理屏或 NULL 设备名写入注册表默认模式！
        let persist_vdd_registry = active_dev.is_some()
            && (panel_kind == DisplayPanelKind::SessionParsecVirtual
                || classify_windows_device_panel(active_dev.as_deref())
                    == DisplayPanelKind::SessionParsecVirtual);

        unsafe {
            let mut cur_dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            anyhow::ensure!(
                EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut cur_dm).as_bool(),
                "无法读取当前显示模式"
            );
            let cur_orient = if (cur_dm.dmFields & DM_DISPLAYORIENTATION).0 != 0 {
                Some(cur_dm.Anonymous1.Anonymous2.dmDisplayOrientation.0)
            } else {
                None
            };

            // 从标准模式 + EDS_RAWMODE 中精确挑选最匹配的目标 DEVMODEW
            let best = find_best_devmode_win(dev, width, height, preferred_hz, cur_orient);

            let mut target = best.unwrap_or(cur_dm);
            target.dmPelsWidth = width;
            target.dmPelsHeight = height;
            target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            if best.is_some() && target.dmDisplayFrequency > 0 {
                target.dmFields |= DM_DISPLAYFREQUENCY;
            }

            const CDS_UPDATEREGISTRY_FLAG: CDS_TYPE = CDS_TYPE(0x0000_0001);
            const CDS_RESET_FLAG: CDS_TYPE = CDS_TYPE(0x4000_0000);
            let primary_flag = if persist_vdd_registry {
                CDS_UPDATEREGISTRY_FLAG | CDS_RESET_FLAG
            } else {
                CDS_TYPE(0)
            };

            let mut res = ChangeDisplaySettingsExW(dev, Some(&target), None, primary_flag, None);
            if res != DISP_CHANGE_SUCCESSFUL && (target.dmFields.0 & DM_DISPLAYFREQUENCY.0) != 0 {
                target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
                res = ChangeDisplaySettingsExW(dev, Some(&target), None, primary_flag, None);
            }
            if res != DISP_CHANGE_SUCCESSFUL && persist_vdd_registry {
                res = ChangeDisplaySettingsExW(
                    dev,
                    Some(&target),
                    None,
                    CDS_UPDATEREGISTRY_FLAG,
                    None,
                );
            }
            if res != DISP_CHANGE_SUCCESSFUL {
                res = ChangeDisplaySettingsExW(dev, Some(&target), None, CDS_TYPE(0), None);
            }
            if res != DISP_CHANGE_SUCCESSFUL {
                res = ChangeDisplaySettingsExW(dev, Some(&target), None, CDS_RESET_FLAG, None);
            }
            if res != DISP_CHANGE_SUCCESSFUL {
                // 兜底：使用完全零初始化的干净 DEVMODEW，消除旧非原生分辨率残留的 dmDisplayFixedOutput (GPU 拉伸/居中) 冲突
                let clean_dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    dmPelsWidth: width,
                    dmPelsHeight: height,
                    dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
                    ..Default::default()
                };
                if persist_vdd_registry {
                    res = ChangeDisplaySettingsExW(
                        dev,
                        Some(&clean_dm),
                        None,
                        CDS_UPDATEREGISTRY_FLAG | CDS_RESET_FLAG,
                        None,
                    );
                }
                if res != DISP_CHANGE_SUCCESSFUL {
                    res = ChangeDisplaySettingsExW(dev, Some(&clean_dm), None, CDS_TYPE(0), None);
                }
                if res != DISP_CHANGE_SUCCESSFUL {
                    res = ChangeDisplaySettingsExW(dev, Some(&clean_dm), None, CDS_RESET_FLAG, None);
                }
                if res != DISP_CHANGE_SUCCESSFUL && active_dev.is_some() {
                    // 最终兜底：针对主屏传 NULL 设备名，兼容部分 IddCx 虚拟屏刚切换拓扑时的设备名过渡态（绝不带 UPDATEREGISTRY）
                    res = ChangeDisplaySettingsExW(
                        windows::core::PCWSTR::null(),
                        Some(&clean_dm),
                        None,
                        CDS_RESET_FLAG,
                        None,
                    );
                }
            }
            anyhow::ensure!(
                res == DISP_CHANGE_SUCCESSFUL,
                "ChangeDisplaySettingsExW 返回错误码 {} (desktop={:?})",
                res.0,
                crate::win_desktop::query_input_desktop_name()
            );
            tracing::info!(
                "已实时切换 Windows 主显示器分辨率 -> {}×{} @ {}Hz (persist_vdd={})",
                width,
                height,
                target.dmDisplayFrequency,
                persist_vdd_registry
            );
            Ok(())
        }
    }

    pub(super) fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        // 若当前活动主屏已切换至另一显示器（例如「仅用虚拟屏」模式下的 ParsecVDA），
        // 严禁对已被屏蔽的旧设备名执行恢复，直接作用于当前活动主屏！
        if !self.is_on_original_primary_device() {
            return self.set_resolution(orig_w, orig_h, orig_hz, self.active_panel_kind());
        }

        let dev = self.device_pcwstr();
        unsafe {
            // 1. Win32 官方标准还原方式：传 lpDevMode = None, dwFlags = 0 直接回滚动态 CDS_TYPE(0) 变更至注册表原始模式
            let reset_res = ChangeDisplaySettingsExW(dev, None, None, CDS_TYPE(0), None);
            if reset_res == DISP_CHANGE_SUCCESSFUL {
                let mut verify_dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut verify_dm).as_bool()
                    && verify_dm.dmPelsWidth == orig_w
                    && verify_dm.dmPelsHeight == orig_h
                {
                    tracing::info!(
                        "已通过注册表默认模式精确恢复 Windows 主显示器分辨率 -> {}×{} @ {}Hz",
                        verify_dm.dmPelsWidth,
                        verify_dm.dmPelsHeight,
                        verify_dm.dmDisplayFrequency
                    );
                    return Ok(());
                }
            }

            // 2. 若初始会话启动时本身处于其他动态模式，回退至会话开始时快照的原始 DEVMODEW
            if let Some(mut saved) = self.original_devmode {
                saved.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
                if saved.dmDisplayFrequency > 0 {
                    saved.dmFields |= DM_DISPLAYFREQUENCY;
                }
                if ChangeDisplaySettingsExW(dev, Some(&saved), None, CDS_TYPE(0), None)
                    == DISP_CHANGE_SUCCESSFUL
                {
                    return Ok(());
                }
            }
        }
        self.set_resolution(orig_w, orig_h, orig_hz, self.active_panel_kind())
    }

    pub(super) fn set_scale_percent(&self, scale_percent: u32) -> anyhow::Result<u32> {
        win_set_primary_dpi(scale_percent)
    }

    pub(super) fn supports_drag_wireframe(&self) -> bool {
        true
    }

    pub(super) fn query_drag_wireframe(&self) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETDRAGFULLWINDOWS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        };
        let mut drag_full: i32 = 1;
        let res = unsafe {
            SystemParametersInfoW(
                SPI_GETDRAGFULLWINDOWS,
                0,
                Some((&mut drag_full as *mut i32).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        res.is_ok() && drag_full == 0
    }

    pub(super) fn set_drag_wireframe(&self, wireframe: bool) -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPIF_SENDCHANGE, SPI_SETDRAGFULLWINDOWS,
        };
        // 仅广播 SPIF_SENDCHANGE、绝不写注册表 (SPIF_UPDATEINIFILE)，即使意外断电/崩溃也自动恢复原设置
        let drag_full: u32 = if wireframe { 0 } else { 1 };
        unsafe {
            SystemParametersInfoW(SPI_SETDRAGFULLWINDOWS, drag_full, None, SPIF_SENDCHANGE)
                .map_err(|e| anyhow::anyhow!("设置 Windows 拖窗线框模式失败: {e}"))?;
        }
        tracing::info!(
            "已切换 Windows 拖窗/缩放模式 -> {}",
            if wireframe {
                "仅显示线框（流畅模式）"
            } else {
                "显示窗口内容"
            }
        );
        Ok(())
    }
}

trait U16SliceEqAscii {
    fn eq_ignore_ascii_case_u16(&self, other: &[u16]) -> bool;
}

impl U16SliceEqAscii for [u16] {
    fn eq_ignore_ascii_case_u16(&self, other: &[u16]) -> bool {
        let al = self.iter().position(|&c| c == 0).unwrap_or(self.len());
        let bl = other.iter().position(|&c| c == 0).unwrap_or(other.len());
        al == bl
            && self[..al].iter().zip(&other[..bl]).all(|(&a, &b)| {
                let la = if (b'A' as u16..=b'Z' as u16).contains(&a) {
                    a + 32
                } else {
                    a
                };
                let lb = if (b'A' as u16..=b'Z' as u16).contains(&b) {
                    b + 32
                } else {
                    b
                };
                la == lb
            })
    }
}

unsafe fn enumerate_device_modes_win(
    dev: windows::core::PCWSTR,
    cur_orientation: Option<u32>,
) -> std::collections::BTreeMap<(u32, u32), u32> {
    use std::collections::BTreeMap;

    let mut by_res: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for flags in [ENUM_DISPLAY_SETTINGS_FLAGS(0), EDS_RAWMODE] {
        let mut idx = 0u32;
        loop {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsExW(dev, ENUM_DISPLAY_SETTINGS_MODE(idx), &mut dm, flags)
                .as_bool()
            {
                break;
            }
            idx += 1;
            if (dm.dmBitsPerPel != 0 && dm.dmBitsPerPel < 24)
                || dm.dmPelsWidth < 800
                || dm.dmPelsHeight < 600
                || dm.dmPelsWidth > 7680
                || dm.dmPelsHeight > 4320
            {
                continue;
            }
            if let Some(cur_orient) = cur_orientation {
                if (dm.dmFields & DM_DISPLAYORIENTATION).0 != 0
                    && dm.Anonymous1.Anonymous2.dmDisplayOrientation.0 != cur_orient
                {
                    continue;
                }
            }
            let hz = dm.dmDisplayFrequency.max(30);
            let entry = by_res.entry((dm.dmPelsWidth, dm.dmPelsHeight)).or_insert(0);
            if hz > *entry {
                *entry = hz;
            }
        }
    }
    by_res
}

unsafe fn find_best_devmode_win(
    dev: windows::core::PCWSTR,
    width: u32,
    height: u32,
    preferred_hz: u32,
    cur_orientation: Option<u32>,
) -> Option<DEVMODEW> {
    let mut best: Option<DEVMODEW> = None;
    for flags in [ENUM_DISPLAY_SETTINGS_FLAGS(0), EDS_RAWMODE] {
        let mut idx = 0u32;
        loop {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsExW(dev, ENUM_DISPLAY_SETTINGS_MODE(idx), &mut dm, flags)
                .as_bool()
            {
                break;
            }
            idx += 1;
            if (dm.dmBitsPerPel != 0 && dm.dmBitsPerPel < 24)
                || dm.dmPelsWidth != width
                || dm.dmPelsHeight != height
            {
                continue;
            }
            if let Some(cur_orient) = cur_orientation {
                if (dm.dmFields & DM_DISPLAYORIENTATION).0 != 0
                    && dm.Anonymous1.Anonymous2.dmDisplayOrientation.0 != cur_orient
                {
                    continue;
                }
            }
            let better = match best {
                None => true,
                Some(prev) => {
                    let d_new = dm.dmDisplayFrequency.abs_diff(preferred_hz);
                    let d_prev = prev.dmDisplayFrequency.abs_diff(preferred_hz);
                    d_new < d_prev
                        || (d_new == d_prev && dm.dmDisplayFrequency > prev.dmDisplayFrequency)
                }
            };
            if better {
                best = Some(dm);
            }
        }
    }
    best
}

fn device_name_to_wide_z(device_name: &[u16; 32]) -> Vec<u16> {
    let len = device_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(device_name.len());
    let mut out = device_name[..len].to_vec();
    out.push(0);
    out
}

/// 检查当前活动 Windows 主显示器枚举模式表中是否已实际暴露目标分辨率 `(width, height)`
pub fn primary_supports_mode(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let active_dev = find_primary_device_name();
    let dev = match &active_dev {
        Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
        None => windows::core::PCWSTR::null(),
    };
    unsafe {
        let mut cur_dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let has_cur = EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut cur_dm).as_bool();
        if has_cur && cur_dm.dmPelsWidth == width && cur_dm.dmPelsHeight == height {
            return true;
        }
        let cur_orient = if has_cur && (cur_dm.dmFields & DM_DISPLAYORIENTATION).0 != 0 {
            Some(cur_dm.Anonymous1.Anonymous2.dmDisplayOrientation.0)
        } else {
            None
        };
        let by_res = enumerate_device_modes_win(dev, cur_orient);
        by_res.contains_key(&(width, height))
    }
}

/// 查询指定 Windows GDI 显示器（如 `\\.\DISPLAY2`）所有可用分辨率模式（支持副屏与虚拟扩展屏）
pub fn query_device_modes_by_name(device_name: &[u16; 32]) -> Vec<DisplayModeInfo> {
    let wide = device_name_to_wide_z(device_name);
    let dev = windows::core::PCWSTR(wide.as_ptr());
    unsafe {
        let mut cur_dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let has_cur = EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut cur_dm).as_bool();
        let cur_orient = if has_cur && (cur_dm.dmFields & DM_DISPLAYORIENTATION).0 != 0 {
            Some(cur_dm.Anonymous1.Anonymous2.dmDisplayOrientation.0)
        } else {
            None
        };

        let mut by_res = enumerate_device_modes_win(dev, cur_orient);
        if has_cur && cur_dm.dmPelsWidth > 0 && cur_dm.dmPelsHeight > 0 {
            let hz = cur_dm.dmDisplayFrequency.max(30);
            by_res
                .entry((cur_dm.dmPelsWidth, cur_dm.dmPelsHeight))
                .and_modify(|h| *h = (*h).max(hz))
                .or_insert(hz);
        }

        let mut modes: Vec<DisplayModeInfo> = by_res
            .into_iter()
            .map(|((width, height), refresh_hz)| DisplayModeInfo {
                width,
                height,
                refresh_hz,
            })
            .collect();
        modes.sort_by(|a, b| {
            let area_a = u64::from(a.width) * u64::from(a.height);
            let area_b = u64::from(b.width) * u64::from(b.height);
            area_b.cmp(&area_a).then_with(|| b.width.cmp(&a.width))
        });
        modes
    }
}

/// 实时切换指定 Windows GDI 显示器（如虚拟扩展副屏 `\\.\DISPLAY2`）的分辨率：
/// 虚拟屏使用 `CDS_UPDATEREGISTRY` 抗第三方 PnP 回弹，物理副屏保持纯动态 `CDS_TYPE(0)`。
pub fn set_device_resolution_by_name(
    device_name: &[u16; 32],
    target_w: u32,
    target_h: u32,
) -> anyhow::Result<DisplayModeInfo> {
    let modes = query_device_modes_by_name(device_name);
    let (chosen, _) = pick_best_mode(&modes, target_w, target_h)
        .ok_or_else(|| anyhow::anyhow!("未找到目标显示器可用的分辨率模式"))?;

    let is_parsec_vdd = crate::win_vdd::is_parsec_display_device_name(device_name);
    let wide = device_name_to_wide_z(device_name);
    let dev = windows::core::PCWSTR(wide.as_ptr());
    unsafe {
        let mut cur_dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        anyhow::ensure!(
            EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS, &mut cur_dm).as_bool(),
            "无法读取目标显示器当前模式"
        );
        if cur_dm.dmPelsWidth == chosen.width && cur_dm.dmPelsHeight == chosen.height {
            return Ok(DisplayModeInfo {
                width: chosen.width,
                height: chosen.height,
                refresh_hz: cur_dm.dmDisplayFrequency.max(chosen.refresh_hz),
            });
        }
        let cur_orient = if (cur_dm.dmFields & DM_DISPLAYORIENTATION).0 != 0 {
            Some(cur_dm.Anonymous1.Anonymous2.dmDisplayOrientation.0)
        } else {
            None
        };

        let best = find_best_devmode_win(
            dev,
            chosen.width,
            chosen.height,
            chosen.refresh_hz,
            cur_orient,
        );

        let mut target = best.unwrap_or(cur_dm);
        target.dmPelsWidth = chosen.width;
        target.dmPelsHeight = chosen.height;
        target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
        if best.is_some() && target.dmDisplayFrequency > 0 {
            target.dmFields |= DM_DISPLAYFREQUENCY;
        }

        const CDS_UPDATEREGISTRY_FLAG: CDS_TYPE = CDS_TYPE(0x0000_0001);
        let primary_flag = if is_parsec_vdd {
            CDS_UPDATEREGISTRY_FLAG
        } else {
            CDS_TYPE(0)
        };
        let mut res = ChangeDisplaySettingsExW(dev, Some(&target), None, primary_flag, None);
        if res != DISP_CHANGE_SUCCESSFUL && (target.dmFields.0 & DM_DISPLAYFREQUENCY.0) != 0 {
            target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            res = ChangeDisplaySettingsExW(dev, Some(&target), None, primary_flag, None);
        }
        if res != DISP_CHANGE_SUCCESSFUL && is_parsec_vdd {
            res = ChangeDisplaySettingsExW(dev, Some(&target), None, CDS_TYPE(0), None);
        }
        if res != DISP_CHANGE_SUCCESSFUL {
            let clean_dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                dmPelsWidth: chosen.width,
                dmPelsHeight: chosen.height,
                dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
                ..Default::default()
            };
            res = ChangeDisplaySettingsExW(dev, Some(&clean_dm), None, CDS_TYPE(0), None);
        }
        anyhow::ensure!(
            res == DISP_CHANGE_SUCCESSFUL,
            "切换副屏分辨率失败 (ChangeDisplaySettingsExW={})",
            res.0
        );
        let applied_hz = target.dmDisplayFrequency.max(chosen.refresh_hz);
        tracing::info!(
            "已实时切换 Windows 副屏分辨率 -> {}×{} @ {}Hz (persist_vdd={})",
            chosen.width,
            chosen.height,
            applied_hz,
            is_parsec_vdd
        );
        Ok(DisplayModeInfo {
            width: chosen.width,
            height: chosen.height,
            refresh_hz: applied_hz,
        })
    }
}

fn find_primary_device_name() -> Option<Vec<u16>> {
    unsafe {
        let mut fallback: Option<Vec<u16>> = None;
        let mut idx = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(windows::core::PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                break;
            }
            idx += 1;
            let is_primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE).0 != 0;
            let is_attached = (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 != 0;
            if is_primary {
                let len = dd
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(dd.DeviceName.len());
                let mut out = dd.DeviceName[..len].to_vec();
                out.push(0);
                if is_attached {
                    return Some(out);
                }
                if fallback.is_none() {
                    fallback = Some(out);
                }
            }
        }
        fallback
    }
}

const WIN_DPI_TABLE: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

fn win_find_primary_ccd_source() -> anyhow::Result<(windows::Win32::Foundation::LUID, u32)> {
    use windows::Win32::Devices::Display::*;
    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let err = GetDisplayConfigBufferSizes(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            &mut mode_count,
        );
        anyhow::ensure!(
            err.0 == 0 && path_count > 0,
            "GetDisplayConfigBufferSizes 失败: {}",
            err.0
        );

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let err = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        );
        anyhow::ensure!(err.0 == 0, "QueryDisplayConfig 失败: {}", err.0);
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);

        for p in &paths {
            let mode_idx = p.sourceInfo.Anonymous.modeInfoIdx as usize;
            if let Some(m) = modes.get(mode_idx) {
                if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    let pos = m.Anonymous.sourceMode.position;
                    if pos.x == 0 && pos.y == 0 {
                        return Ok((p.sourceInfo.adapterId, p.sourceInfo.id));
                    }
                }
            }
        }
        let first = paths
            .first()
            .ok_or_else(|| anyhow::anyhow!("未找到活动的显示路径"))?;
        Ok((first.sourceInfo.adapterId, first.sourceInfo.id))
    }
}

fn win_query_primary_dpi_raw() -> anyhow::Result<(windows::Win32::Foundation::LUID, u32, usize, i32, i32)> {
    use windows::Win32::Devices::Display::*;
    let (adapter_id, source_id) = win_find_primary_ccd_source()?;
    let mut req = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3), // DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    anyhow::ensure!(status == 0, "DisplayConfigGetDeviceInfo(DPI) 失败: {status}");

    let max_table = (WIN_DPI_TABLE.len() - 1) as i32;
    let rec_idx = (-req.min_scale_rel).clamp(0, max_table) as usize;
    Ok((adapter_id, source_id, rec_idx, req.cur_scale_rel, req.max_scale_rel))
}

fn win_query_primary_dpi() -> anyhow::Result<(u32, Vec<u32>)> {
    let (_, _, rec_idx, cur_rel, max_rel) = win_query_primary_dpi_raw()?;
    let max_table = (WIN_DPI_TABLE.len() - 1) as i32;
    let cur_idx = (rec_idx as i32 + cur_rel).clamp(0, max_table) as usize;
    let max_idx = (rec_idx as i32 + max_rel).clamp(cur_idx as i32, max_table) as usize;
    // 对 UI 展示控制在常用 100%~350% 范围（同时保证包含当前实际档位）
    let mut scales: Vec<u32> = WIN_DPI_TABLE[..=max_idx]
        .iter()
        .copied()
        .filter(|&s| s <= 300 || s == WIN_DPI_TABLE[cur_idx])
        .collect();
    if scales.is_empty() {
        scales.push(WIN_DPI_TABLE[cur_idx]);
    }
    Ok((WIN_DPI_TABLE[cur_idx], scales))
}

fn win_set_primary_dpi(target_percent: u32) -> anyhow::Result<u32> {
    use windows::Win32::Devices::Display::*;
    let (adapter_id, source_id, rec_idx, _, max_rel) = win_query_primary_dpi_raw()?;
    let max_table = (WIN_DPI_TABLE.len() - 1) as i32;
    let max_idx = (rec_idx as i32 + max_rel).clamp(0, max_table) as usize;

    // 在当前显示器允许的 DPI 档位中找最接近目标值的档位
    let target_idx = (0..=max_idx)
        .min_by_key(|&i| WIN_DPI_TABLE[i].abs_diff(target_percent))
        .unwrap_or(0);
    let scale_rel = target_idx as i32 - rec_idx as i32;

    let req = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4), // DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        scale_rel,
    };
    let status = unsafe { DisplayConfigSetDeviceInfo(&req.header) };
    anyhow::ensure!(status == 0, "DisplayConfigSetDeviceInfo(DPI) 失败: {status}");
    let applied = WIN_DPI_TABLE[target_idx];
    tracing::info!("已实时切换 Windows 主显示器系统 DPI 缩放 -> {applied}%");
    Ok(applied)
}

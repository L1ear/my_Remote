//! 跨平台远端主显示器分辨率与系统 DPI 缩放控制器（Windows / macOS / Linux）
//!
//! 能力特性：
//! - **Windows**：通过原生 `EnumDisplaySettingsW` / `ChangeDisplaySettingsExW` 动态热切分辨率（兼容物理屏与虚拟屏），
//!   并通过 Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGet/SetDeviceInfo`) 实时切换系统 DPI 缩放（100%~350%，免注销秒生效）；
//! - **macOS**：通过 CoreGraphics `CGDisplayCopyAllDisplayModes` / `CGDisplaySetDisplayMode` 切换物理与 Retina HiDPI 缩放模式；
//! - **Linux**：通过 `xrandr` 查询与切换 X11 / XWayland 主显示器分辨率；
//! - **RAII 自动还原**：会话结束 `Drop` 时若开启 `restore_on_disconnect`（默认开启），自动恢复会话前的原始分辨率与 DPI 缩放。

use my_remote_proto::{DisplayModeInfo, RemoteDisplayState};

/// 纯逻辑判定：根据显示器当前像素尺寸、逻辑尺寸、是否内置屏及原生物理面板分辨率，
/// 计算最适合远控「适配本机」的目标像素分辨率：
/// - 外接屏开启虚拟超采 HiDPI（如物理 2K 面板开 macOS 5K HiDPI：`backing = 5120×2880`，原生物理面板 `2560×1440`）时，
///   优先返回原生物理面板像素 `2560×1440`，避免被控端白白渲染 4 倍虚拟像素，并配合客户端 Sharp-Bilinear 整数倍直采实现物理 1:1 零模糊；
/// - MacBook 内置 Retina 屏或真 4K/5K 物理外接屏保持当前物理/Retina 像素不变。
pub fn resolve_optimal_local_remote_px(
    cur_pixel: (u32, u32),
    cur_logical: (u32, u32),
    is_builtin: bool,
    native_panel_px: Option<(u32, u32)>,
) -> (u32, u32) {
    if cur_pixel.0 == 0 || cur_pixel.1 == 0 || is_builtin {
        return cur_pixel;
    }
    let is_scaled_hidpi = cur_logical.0 > 0
        && cur_logical.1 > 0
        && (cur_pixel.0 > cur_logical.0 || cur_pixel.1 > cur_logical.1);
    if !is_scaled_hidpi {
        return cur_pixel;
    }
    if let Some((nw, nh)) = native_panel_px {
        if nw >= 800 && nh >= 600 && (cur_pixel.0 > nw || cur_pixel.1 > nh) {
            let cur_aspect = f64::from(cur_pixel.0) / f64::from(cur_pixel.1);
            let nat_aspect = f64::from(nw) / f64::from(nh);
            if (cur_aspect - nat_aspect).abs() <= 0.15 {
                return (nw, nh);
            }
        }
    }
    cur_pixel
}

/// 查询本机指定显示器最适合用于远控「适配本机」的目标像素分辨率：
/// - macOS：识别外接显示器虚拟超采 HiDPI（如物理 2K 屏开 5K HiDPI）并返回真实物理面板分辨率；
/// - Windows / Linux：直接返回显示器物理像素 `fallback_px`。
#[cfg(target_os = "macos")]
pub fn resolve_local_monitor_remote_px(display_id: u32, fallback_px: (u32, u32)) -> (u32, u32) {
    macos_disp::resolve_optimal_remote_px_for_display(display_id, fallback_px)
}

#[cfg(not(target_os = "macos"))]
pub fn resolve_local_monitor_remote_px(_display_id: u32, fallback_px: (u32, u32)) -> (u32, u32) {
    fallback_px
}

/// 在可用分辨率列表中匹配目标宽高：精确匹配优先，否则按纵横比与像素面积综合最优匹配
pub fn pick_best_mode(
    modes: &[DisplayModeInfo],
    target_w: u32,
    target_h: u32,
) -> Option<(DisplayModeInfo, bool)> {
    if modes.is_empty() || target_w == 0 || target_h == 0 {
        return None;
    }
    if let Some(&exact) = modes
        .iter()
        .find(|m| m.width == target_w && m.height == target_h)
    {
        return Some((exact, true));
    }

    let target_aspect = target_w as f64 / target_h as f64;
    let target_area = (target_w as f64 * target_h as f64).ln();
    let best = modes.iter().copied().min_by(|a, b| {
        let score = |m: DisplayModeInfo| -> f64 {
            let aspect = m.width as f64 / m.height as f64;
            let aspect_diff = (aspect - target_aspect).abs();
            let area_diff = ((m.width as f64 * m.height as f64).ln() - target_area).abs();
            aspect_diff * 4.5 + area_diff
        };
        score(*a)
            .partial_cmp(&score(*b))
            .unwrap_or(std::cmp::Ordering::Equal)
    })?;
    Some((best, false))
}

#[derive(Debug, Clone)]
struct RawDisplaySnapshot {
    current_width: u32,
    current_height: u32,
    current_refresh_hz: u32,
    current_scale_percent: u32,
    available_scales: Vec<u32>,
    available_modes: Vec<DisplayModeInfo>,
}

/// 单次远控会话的显示器状态控制器（离开作用域时自动按需还原原始分辨率、DPI 缩放与拖窗显示模式）
pub struct DisplaySessionController {
    original_width: u32,
    original_height: u32,
    original_refresh_hz: u32,
    original_scale_percent: u32,
    original_drag_wireframe: bool,
    supports_drag_wireframe: bool,
    restore_on_disconnect: bool,
    modified_resolution: bool,
    modified_scale: bool,
    modified_drag_wireframe: bool,
    last_notice: Option<String>,
    platform: PlatformDisplayBackend,
}

impl DisplaySessionController {
    pub fn new(fallback_size: (u32, u32)) -> Self {
        let platform = PlatformDisplayBackend::new();
        let snap = platform.query(fallback_size);
        let supports_drag_wireframe = platform.supports_drag_wireframe();
        let original_drag_wireframe = if supports_drag_wireframe {
            platform.query_drag_wireframe()
        } else {
            false
        };
        Self {
            original_width: snap.current_width,
            original_height: snap.current_height,
            original_refresh_hz: snap.current_refresh_hz,
            original_scale_percent: snap.current_scale_percent,
            original_drag_wireframe,
            supports_drag_wireframe,
            restore_on_disconnect: true,
            modified_resolution: false,
            modified_scale: false,
            modified_drag_wireframe: false,
            last_notice: None,
            platform,
        }
    }

    pub fn snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        let raw = self.platform.query(fallback_size);
        let drag_wireframe = if self.supports_drag_wireframe {
            self.platform.query_drag_wireframe()
        } else {
            false
        };
        RemoteDisplayState {
            current_width: raw.current_width,
            current_height: raw.current_height,
            current_refresh_hz: raw.current_refresh_hz,
            current_scale_percent: raw.current_scale_percent,
            available_scales: raw.available_scales,
            available_modes: raw.available_modes,
            original_width: self.original_width,
            original_height: self.original_height,
            original_scale_percent: self.original_scale_percent,
            restore_on_disconnect: self.restore_on_disconnect,
            supports_drag_wireframe: self.supports_drag_wireframe,
            drag_wireframe,
            last_notice: self.last_notice.clone(),
        }
    }

    pub fn apply_config(
        &mut self,
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
        fallback_size: (u32, u32),
    ) -> RemoteDisplayState {
        if let Some(restore) = restore_on_disconnect {
            self.restore_on_disconnect = restore;
        }
        let mut notices: Vec<String> = Vec::new();
        let current = self.platform.query(fallback_size);

        // 1. 若请求修改分辨率，先匹配最优可用模式并切换
        if let (Some(tw), Some(th)) = (width, height) {
            if tw != current.current_width || th != current.current_height {
                if let Some((chosen, exact)) = pick_best_mode(&current.available_modes, tw, th) {
                    if chosen.width != current.current_width
                        || chosen.height != current.current_height
                    {
                        let is_returning_to_orig = self.platform.is_on_original_primary_device()
                            && chosen.width == self.original_width
                            && chosen.height == self.original_height
                            && scale_percent.is_none()
                            && !self.modified_scale;
                        let switch_res = if is_returning_to_orig {
                            self.platform.restore_native_original(
                                self.original_width,
                                self.original_height,
                                self.original_refresh_hz,
                                self.original_scale_percent,
                            )
                        } else {
                            self.platform.set_resolution(
                                chosen.width,
                                chosen.height,
                                chosen.refresh_hz,
                            )
                        };
                        match switch_res {
                            Ok(()) => {
                                self.modified_resolution = chosen.width != self.original_width
                                    || chosen.height != self.original_height;
                                if is_returning_to_orig {
                                    let after = self.platform.query(fallback_size);
                                    if after.current_scale_percent != self.original_scale_percent {
                                        let _ = self
                                            .platform
                                            .set_scale_percent(self.original_scale_percent);
                                    }
                                }
                                if !exact {
                                    notices.push(format!(
                                        "远端显示器不支持 {tw}×{th}，已自动适配为 {}×{}",
                                        chosen.width, chosen.height
                                    ));
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "切换远端分辨率 {}×{} 失败: {e:#}",
                                    chosen.width,
                                    chosen.height
                                );
                                notices.push(format!("切换分辨率失败: {e}"));
                            }
                        }
                    } else if !exact {
                        notices.push(format!(
                            "当前 {}×{} 已是该显示器最接近 {tw}×{th} 的模式",
                            chosen.width, chosen.height
                        ));
                    }
                } else {
                    notices.push("未获取到可用的显示器分辨率列表".to_string());
                }
            }
        }

        // 2. 若请求修改系统 DPI 缩放，在分辨率生效后再实时应用（Windows 切分辨率后会重算推荐 DPI 基准）
        if let Some(target_scale) = scale_percent {
            let after_res = self.platform.query(fallback_size);
            if target_scale != after_res.current_scale_percent {
                match self.platform.set_scale_percent(target_scale) {
                    Ok(actual_scale) => {
                        self.modified_scale = actual_scale != self.original_scale_percent;
                    }
                    Err(e) => {
                        tracing::warn!("切换远端系统缩放 {target_scale}% 失败: {e:#}");
                        notices.push(format!("切换系统缩放失败: {e}"));
                    }
                }
            }
        }

        // 3. 若请求切换“拖窗/缩放仅显示线框”流畅模式（不写注册表，断开会话必定自动恢复原值）
        if let Some(wireframe) = drag_wireframe {
            if self.supports_drag_wireframe {
                match self.platform.set_drag_wireframe(wireframe) {
                    Ok(()) => {
                        self.modified_drag_wireframe = wireframe != self.original_drag_wireframe;
                    }
                    Err(e) => {
                        tracing::warn!("切换拖窗线框模式 ({wireframe}) 失败: {e:#}");
                        notices.push(format!("切换线框拖窗模式失败: {e}"));
                    }
                }
            } else {
                notices.push("当前远端系统暂不支持线框拖窗模式".to_string());
            }
        }

        self.last_notice = if notices.is_empty() {
            None
        } else {
            Some(notices.join("；"))
        };
        self.snapshot(fallback_size)
    }

    pub fn restore_original(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        let mut notices: Vec<String> = Vec::new();
        let cur = self.platform.query(fallback_size);
        let need_res_restore = self.modified_resolution
            || cur.current_width != self.original_width
            || cur.current_height != self.original_height;

        if need_res_restore {
            if let Err(e) = self.platform.restore_native_original(
                self.original_width,
                self.original_height,
                self.original_refresh_hz,
                self.original_scale_percent,
            ) {
                notices.push(format!("恢复原分辨率失败: {e}"));
            } else {
                self.modified_resolution = false;
            }
        }

        let after_res = self.platform.query(fallback_size);
        if self.modified_scale || after_res.current_scale_percent != self.original_scale_percent {
            if after_res.current_scale_percent != self.original_scale_percent {
                if let Err(e) = self.platform.set_scale_percent(self.original_scale_percent) {
                    if self.modified_scale {
                        notices.push(format!("恢复原缩放失败: {e}"));
                    }
                } else {
                    self.modified_scale = false;
                }
            } else {
                self.modified_scale = false;
            }
        }

        if self.modified_drag_wireframe && self.supports_drag_wireframe {
            if let Err(e) = self.platform.set_drag_wireframe(self.original_drag_wireframe) {
                notices.push(format!("恢复拖窗模式失败: {e}"));
            } else {
                self.modified_drag_wireframe = false;
            }
        }
        self.last_notice = if notices.is_empty() {
            Some(format!(
                "已恢复原始显示设置 ({}×{} · {}%)",
                self.original_width, self.original_height, self.original_scale_percent
            ))
        } else {
            Some(notices.join("；"))
        };
        self.snapshot(fallback_size)
    }
}

impl Drop for DisplaySessionController {
    fn drop(&mut self) {
        if self.modified_drag_wireframe && self.supports_drag_wireframe {
            if let Err(e) = self.platform.set_drag_wireframe(self.original_drag_wireframe) {
                tracing::warn!("断连自动恢复拖窗显示模式失败: {e:#}");
            }
        }
        if !self.restore_on_disconnect || (!self.modified_resolution && !self.modified_scale) {
            return;
        }
        tracing::info!(
            "远控会话结束，正在自动恢复主显示器原始设置 ({}×{} @ {}Hz, {}%)...",
            self.original_width,
            self.original_height,
            self.original_refresh_hz,
            self.original_scale_percent
        );
        if self.modified_resolution {
            if let Err(e) = self.platform.restore_native_original(
                self.original_width,
                self.original_height,
                self.original_refresh_hz,
                self.original_scale_percent,
            ) {
                tracing::warn!("断连自动恢复分辨率失败: {e:#}");
            }
        }
        let after = self.platform.query((self.original_width, self.original_height));
        if self.modified_scale || after.current_scale_percent != self.original_scale_percent {
            if after.current_scale_percent != self.original_scale_percent {
                if let Err(e) = self.platform.set_scale_percent(self.original_scale_percent) {
                    if self.modified_scale {
                        tracing::warn!("断连自动恢复系统 DPI 缩放失败: {e:#}");
                    }
                }
            }
        }
    }
}

// ============================================================================
// Windows 原生后端（GDI EnumDisplaySettingsW / ChangeDisplaySettingsExW + CCD DPI）
// ============================================================================
#[cfg(windows)]
struct PlatformDisplayBackend {
    primary_device_name: Option<Vec<u16>>,
    original_devmode: Option<windows::Win32::Graphics::Gdi::DEVMODEW>,
}

#[cfg(windows)]
impl PlatformDisplayBackend {
    fn new() -> Self {
        use windows::Win32::Graphics::Gdi::{
            EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
        };
        let primary_device_name = find_primary_device_name();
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
            original_devmode,
        }
    }

    fn active_primary_device_name(&self) -> Option<Vec<u16>> {
        find_primary_device_name().or_else(|| self.primary_device_name.clone())
    }

    fn is_on_original_primary_device(&self) -> bool {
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

    fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        use windows::Win32::Graphics::Gdi::*;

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

    fn set_resolution(&self, width: u32, height: u32, preferred_hz: u32) -> anyhow::Result<()> {
        use windows::Win32::Graphics::Gdi::*;

        let active_dev = self.active_primary_device_name();
        let dev = match &active_dev {
            Some(buf) => windows::core::PCWSTR(buf.as_ptr()),
            None => windows::core::PCWSTR::null(),
        };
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

            // 动态切换（不写入永久注册表，系统异常重启自动恢复原分辨率；且立即生效于物理屏与虚拟屏）
            const CDS_RESET_FLAG: CDS_TYPE = CDS_TYPE(0x4000_0000);
            let mut res = ChangeDisplaySettingsExW(dev, Some(&target), None, CDS_TYPE(0), None);
            if res != DISP_CHANGE_SUCCESSFUL && (target.dmFields.0 & DM_DISPLAYFREQUENCY.0) != 0 {
                target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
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
                res = ChangeDisplaySettingsExW(dev, Some(&clean_dm), None, CDS_TYPE(0), None);
                if res != DISP_CHANGE_SUCCESSFUL {
                    res = ChangeDisplaySettingsExW(dev, Some(&clean_dm), None, CDS_RESET_FLAG, None);
                }
                if res != DISP_CHANGE_SUCCESSFUL && active_dev.is_some() {
                    // 最终兜底：针对主屏传 NULL 设备名，兼容部分 IddCx 虚拟屏刚切换拓扑时的设备名过渡态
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
                "已实时切换 Windows 主显示器分辨率 -> {}×{} @ {}Hz",
                width,
                height,
                target.dmDisplayFrequency
            );
            Ok(())
        }
    }

    fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        use windows::Win32::Graphics::Gdi::*;

        // 若当前活动主屏已切换至另一显示器（例如「仅用虚拟屏」模式下的 ParsecVDA），
        // 严禁对已被屏蔽的旧设备名执行恢复，直接作用于当前活动主屏！
        if !self.is_on_original_primary_device() {
            return self.set_resolution(orig_w, orig_h, orig_hz);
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
        self.set_resolution(orig_w, orig_h, orig_hz)
    }

    fn set_scale_percent(&self, scale_percent: u32) -> anyhow::Result<u32> {
        win_set_primary_dpi(scale_percent)
    }

    fn supports_drag_wireframe(&self) -> bool {
        true
    }

    fn query_drag_wireframe(&self) -> bool {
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

    fn set_drag_wireframe(&self, wireframe: bool) -> anyhow::Result<()> {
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

#[cfg(windows)]
trait U16SliceEqAscii {
    fn eq_ignore_ascii_case_u16(&self, other: &[u16]) -> bool;
}

#[cfg(windows)]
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

#[cfg(windows)]
unsafe fn enumerate_device_modes_win(
    dev: windows::core::PCWSTR,
    cur_orientation: Option<u32>,
) -> std::collections::BTreeMap<(u32, u32), u32> {
    use std::collections::BTreeMap;
    use windows::Win32::Graphics::Gdi::*;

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

#[cfg(windows)]
unsafe fn find_best_devmode_win(
    dev: windows::core::PCWSTR,
    width: u32,
    height: u32,
    preferred_hz: u32,
    cur_orientation: Option<u32>,
) -> Option<windows::Win32::Graphics::Gdi::DEVMODEW> {
    use windows::Win32::Graphics::Gdi::*;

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

#[cfg(windows)]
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
#[cfg(windows)]
pub fn primary_supports_mode(width: u32, height: u32) -> bool {
    use windows::Win32::Graphics::Gdi::*;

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
#[cfg(windows)]
pub fn query_device_modes_by_name(device_name: &[u16; 32]) -> Vec<DisplayModeInfo> {
    use windows::Win32::Graphics::Gdi::*;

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

/// 实时切换指定 Windows GDI 显示器（如虚拟扩展副屏 `\\.\DISPLAY2`）的分辨率（不写永久注册表）
#[cfg(windows)]
pub fn set_device_resolution_by_name(
    device_name: &[u16; 32],
    target_w: u32,
    target_h: u32,
) -> anyhow::Result<DisplayModeInfo> {
    use windows::Win32::Graphics::Gdi::*;

    let modes = query_device_modes_by_name(device_name);
    let (chosen, _) = pick_best_mode(&modes, target_w, target_h)
        .ok_or_else(|| anyhow::anyhow!("未找到目标显示器可用的分辨率模式"))?;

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

        // 先用 CDS_UPDATEREGISTRY=0 动态应用到指定副屏
        let mut res = ChangeDisplaySettingsExW(dev, Some(&target), None, CDS_TYPE(0), None);
        if res != DISP_CHANGE_SUCCESSFUL && (target.dmFields.0 & DM_DISPLAYFREQUENCY.0) != 0 {
            target.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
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
            "已实时切换 Windows 副屏分辨率 -> {}×{} @ {}Hz",
            chosen.width,
            chosen.height,
            applied_hz
        );
        Ok(DisplayModeInfo {
            width: chosen.width,
            height: chosen.height,
            refresh_hz: applied_hz,
        })
    }
}

#[cfg(windows)]
fn find_primary_device_name() -> Option<Vec<u16>> {
    use windows::Win32::Graphics::Gdi::*;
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

#[cfg(windows)]
const WIN_DPI_TABLE: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[cfg(windows)]
#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[cfg(windows)]
#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

#[cfg(windows)]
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
        anyhow::ensure!(err.0 == 0 && path_count > 0, "GetDisplayConfigBufferSizes 失败: {}", err.0);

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

#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(windows)]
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

    let mut req = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4), // DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        scale_rel,
    };
    let status = unsafe { DisplayConfigSetDeviceInfo(&mut req.header) };
    anyhow::ensure!(status == 0, "DisplayConfigSetDeviceInfo(DPI) 失败: {status}");
    let applied = WIN_DPI_TABLE[target_idx];
    tracing::info!("已实时切换 Windows 主显示器系统 DPI 缩放 -> {applied}%");
    Ok(applied)
}

// ============================================================================
// macOS 原生后端（CoreGraphics 完整 Retina HiDPI 模式枚举 + 原始 CGDisplayModeRef 精确还原）
// ============================================================================
#[cfg(target_os = "macos")]
struct PlatformDisplayBackend {
    original_display_id: macos_disp::CGDirectDisplayID,
    original_mode: *const std::ffi::c_void,
}

#[cfg(target_os = "macos")]
unsafe impl Send for PlatformDisplayBackend {}

#[cfg(target_os = "macos")]
mod macos_disp {
    use my_remote_proto::DisplayModeInfo;
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::ptr;

    pub type CGDirectDisplayID = u32;
    pub type CGDisplayModeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGDisplayShowDuplicateLowResolutionModes: CFStringRef;
        pub fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> u32;
        pub fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
        fn CGDisplayCopyAllDisplayModes(
            display: CGDirectDisplayID,
            options: CFDictionaryRef,
        ) -> CFArrayRef;
        pub fn CGDisplaySetDisplayMode(
            display: CGDirectDisplayID,
            mode: CGDisplayModeRef,
            options: CFDictionaryRef,
        ) -> i32;
        fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
        fn CGDisplayModeGetIOFlags(mode: CGDisplayModeRef) -> u32;
        fn CGDisplayModeIsUsableForDesktopGUI(mode: CGDisplayModeRef) -> bool;
        pub fn CGDisplayModeRelease(mode: CGDisplayModeRef);
    }

    #[repr(C)]
    struct CFDictionaryKeyCallBacks {
        _opaque: [usize; 6],
    }

    #[repr(C)]
    struct CFDictionaryValueCallBacks {
        _opaque: [usize; 5],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
        static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            num_values: isize,
            key_callbacks: *const CFDictionaryKeyCallBacks,
            value_callbacks: *const CFDictionaryValueCallBacks,
        ) -> CFDictionaryRef;
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFRelease(cf: CFTypeRef);
    }

    /// 传入 `kCGDisplayShowDuplicateLowResolutionModes = kCFBooleanTrue`，
    /// 确保 Apple Silicon / Retina 屏幕完整返回所有 2x HiDPI 缩放模式（如 MacBook Air 原生 3420×2214）！
    unsafe fn copy_all_display_modes_including_hidpi(did: CGDirectDisplayID) -> CFArrayRef {
        let keys = [kCGDisplayShowDuplicateLowResolutionModes];
        let vals = [kCFBooleanTrue];
        let opts = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        );
        let arr = CGDisplayCopyAllDisplayModes(did, opts);
        if !opts.is_null() {
            CFRelease(opts);
        }
        if !arr.is_null() {
            arr
        } else {
            CGDisplayCopyAllDisplayModes(did, ptr::null())
        }
    }

    /// `IOGraphicsTypes.h` 中的 `kDisplayModeNativeFlag`（面板 EDID 原生物理时序标志）
    const DISPLAY_MODE_NATIVE_FLAG: u32 = 0x0200_0000;

    /// 查询指定 macOS 显示器（按 `CGDirectDisplayID`）的原生物理面板像素，
    /// 并据此计算最适合用于远控「适配本机」的目标像素分辨率。
    pub fn resolve_optimal_remote_px_for_display(
        did: CGDirectDisplayID,
        fallback_px: (u32, u32),
    ) -> (u32, u32) {
        if did == 0 {
            return fallback_px;
        }
        unsafe {
            let cur = CGDisplayCopyDisplayMode(did);
            if cur.is_null() {
                return fallback_px;
            }
            let cur_pw = CGDisplayModeGetPixelWidth(cur) as u32;
            let cur_ph = CGDisplayModeGetPixelHeight(cur) as u32;
            let cur_lw = CGDisplayModeGetWidth(cur) as u32;
            let cur_lh = CGDisplayModeGetHeight(cur) as u32;
            CGDisplayModeRelease(cur);
            if cur_pw == 0 || cur_ph == 0 {
                return fallback_px;
            }
            let is_builtin = CGDisplayIsBuiltin(did) != 0;
            if is_builtin {
                return (cur_pw, cur_ph);
            }

            let mut best_native_1x: Option<(u32, u32)> = None;
            let mut best_native_any: Option<(u32, u32)> = None;
            let mut best_1x: Option<(u32, u32)> = None;
            let arr = copy_all_display_modes_including_hidpi(did);
            if !arr.is_null() {
                let count = CFArrayGetCount(arr);
                for i in 0..count {
                    let m = CFArrayGetValueAtIndex(arr, i) as CGDisplayModeRef;
                    if m.is_null() || !CGDisplayModeIsUsableForDesktopGUI(m) {
                        continue;
                    }
                    let pw = CGDisplayModeGetPixelWidth(m) as u32;
                    let ph = CGDisplayModeGetPixelHeight(m) as u32;
                    let lw = CGDisplayModeGetWidth(m) as u32;
                    let lh = CGDisplayModeGetHeight(m) as u32;
                    if pw < 800 || ph < 600 || pw > 7680 || ph > 4320 {
                        continue;
                    }
                    let area = u64::from(pw) * u64::from(ph);
                    let is_1x = pw == lw && ph == lh;
                    let is_native = (CGDisplayModeGetIOFlags(m) & DISPLAY_MODE_NATIVE_FLAG) != 0;
                    if is_native {
                        if best_native_any
                            .map(|(bw, bh)| area > u64::from(bw) * u64::from(bh))
                            .unwrap_or(true)
                        {
                            best_native_any = Some((pw, ph));
                        }
                        if is_1x
                            && best_native_1x
                                .map(|(bw, bh)| area > u64::from(bw) * u64::from(bh))
                                .unwrap_or(true)
                        {
                            best_native_1x = Some((pw, ph));
                        }
                    }
                    if is_1x
                        && best_1x
                            .map(|(bw, bh)| area > u64::from(bw) * u64::from(bh))
                            .unwrap_or(true)
                    {
                        best_1x = Some((pw, ph));
                    }
                }
                CFRelease(arr);
            }

            let native_panel_px = best_native_1x.or(best_native_any).or(best_1x);
            let resolved = super::resolve_optimal_local_remote_px(
                (cur_pw, cur_ph),
                (cur_lw, cur_lh),
                is_builtin,
                native_panel_px,
            );
            if resolved != (cur_pw, cur_ph) {
                tracing::info!(
                    "检测到 macOS 外接屏处于虚拟超采 HiDPI (display_id={}, backing={}×{}, logical={}×{}, native={:?})，远控本机适配采用真实物理像素 {}×{}",
                    did,
                    cur_pw,
                    cur_ph,
                    cur_lw,
                    cur_lh,
                    native_panel_px,
                    resolved.0,
                    resolved.1
                );
            }
            resolved
        }
    }

    pub fn query(fallback: (u32, u32)) -> super::RawDisplaySnapshot {
        unsafe {
            let did = CGMainDisplayID();
            let cur = CGDisplayCopyDisplayMode(did);
            let (mut cur_w, mut cur_h, mut cur_hz, mut cur_scale) =
                (fallback.0, fallback.1, 60u32, 100u32);
            if !cur.is_null() {
                let pw = CGDisplayModeGetPixelWidth(cur) as u32;
                let ph = CGDisplayModeGetPixelHeight(cur) as u32;
                let lw = CGDisplayModeGetWidth(cur) as u32;
                if pw > 0 && ph > 0 {
                    cur_w = pw;
                    cur_h = ph;
                }
                if lw > 0 && pw > 0 {
                    cur_scale = ((pw as f64 / lw as f64) * 100.0).round() as u32;
                }
                let hz = CGDisplayModeGetRefreshRate(cur).round() as u32;
                if hz > 0 {
                    cur_hz = hz;
                }
                CGDisplayModeRelease(cur);
            }

            let mut by_res: BTreeMap<(u32, u32), u32> = BTreeMap::new();
            let mut scales_set = std::collections::BTreeSet::new();
            scales_set.insert(cur_scale);

            let arr = copy_all_display_modes_including_hidpi(did);
            if !arr.is_null() {
                let count = CFArrayGetCount(arr);
                for i in 0..count {
                    let m = CFArrayGetValueAtIndex(arr, i) as CGDisplayModeRef;
                    if m.is_null() || !CGDisplayModeIsUsableForDesktopGUI(m) {
                        continue;
                    }
                    let pw = CGDisplayModeGetPixelWidth(m) as u32;
                    let ph = CGDisplayModeGetPixelHeight(m) as u32;
                    let lw = CGDisplayModeGetWidth(m) as u32;
                    if pw < 800 || ph < 600 || pw > 7680 || ph > 4320 {
                        continue;
                    }
                    if lw > 0 && pw == cur_w && ph == cur_h {
                        let sc = ((pw as f64 / lw as f64) * 100.0).round() as u32;
                        if sc == 100 || sc == 200 {
                            scales_set.insert(sc);
                        }
                    }
                    let hz = (CGDisplayModeGetRefreshRate(m).round() as u32).max(60);
                    let entry = by_res.entry((pw, ph)).or_insert(0);
                    if hz > *entry {
                        *entry = hz;
                    }
                }
                CFRelease(arr);
            }

            by_res
                .entry((cur_w, cur_h))
                .and_modify(|h| *h = (*h).max(cur_hz))
                .or_insert(cur_hz);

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

            super::RawDisplaySnapshot {
                current_width: cur_w,
                current_height: cur_h,
                current_refresh_hz: cur_hz,
                current_scale_percent: cur_scale,
                available_scales: scales_set.into_iter().collect(),
                available_modes: modes,
            }
        }
    }

    pub fn set_mode(
        target_pw: u32,
        target_ph: u32,
        target_scale: Option<u32>,
    ) -> anyhow::Result<u32> {
        unsafe {
            let did = CGMainDisplayID();
            let arr = copy_all_display_modes_including_hidpi(did);
            anyhow::ensure!(!arr.is_null(), "CGDisplayCopyAllDisplayModes 返回空");

            let mut chosen: CGDisplayModeRef = ptr::null();
            let mut chosen_scale = 100u32;
            let mut best_score = i64::MAX;

            let count = CFArrayGetCount(arr);
            for i in 0..count {
                let m = CFArrayGetValueAtIndex(arr, i) as CGDisplayModeRef;
                if m.is_null() || !CGDisplayModeIsUsableForDesktopGUI(m) {
                    continue;
                }
                let pw = CGDisplayModeGetPixelWidth(m) as u32;
                let ph = CGDisplayModeGetPixelHeight(m) as u32;
                let lw = CGDisplayModeGetWidth(m) as u32;
                if pw != target_pw || ph != target_ph {
                    continue;
                }
                let sc = if lw > 0 {
                    ((pw as f64 / lw as f64) * 100.0).round() as u32
                } else {
                    100
                };
                let score = match target_scale {
                    Some(ts) => (sc as i64 - ts as i64).abs() * 1000
                        - (CGDisplayModeGetRefreshRate(m).round() as i64),
                    // 未指定缩放时默认优先选择 200% Retina HiDPI 清晰模式
                    None => (sc as i64 - 200).abs() * 100
                        - (CGDisplayModeGetRefreshRate(m).round() as i64),
                };
                if score < best_score {
                    best_score = score;
                    chosen = m;
                    chosen_scale = sc;
                }
            }

            if chosen.is_null() {
                CFRelease(arr);
                anyhow::bail!("macOS 主屏未找到 {target_pw}×{target_ph} 显示模式");
            }
            let err = CGDisplaySetDisplayMode(did, chosen, ptr::null());
            CFRelease(arr);
            anyhow::ensure!(err == 0, "CGDisplaySetDisplayMode 失败 (CGError={err})");
            Ok(chosen_scale)
        }
    }
}

#[cfg(target_os = "macos")]
impl PlatformDisplayBackend {
    fn new() -> Self {
        let original_display_id = unsafe { macos_disp::CGMainDisplayID() };
        let original_mode = unsafe { macos_disp::CGDisplayCopyDisplayMode(original_display_id) };
        Self {
            original_display_id,
            original_mode,
        }
    }

    fn is_on_original_primary_device(&self) -> bool {
        true
    }

    fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        macos_disp::query(fallback_size)
    }

    fn set_resolution(&self, width: u32, height: u32, _preferred_hz: u32) -> anyhow::Result<()> {
        let cur_scale = macos_disp::query((width, height)).current_scale_percent;
        let _ = macos_disp::set_mode(width, height, Some(cur_scale))?;
        Ok(())
    }

    fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        _orig_hz: u32,
        orig_scale: u32,
    ) -> anyhow::Result<()> {
        let cur_did = unsafe { macos_disp::CGMainDisplayID() };
        if !self.original_mode.is_null() && cur_did == self.original_display_id {
            let err = unsafe {
                macos_disp::CGDisplaySetDisplayMode(
                    self.original_display_id,
                    self.original_mode,
                    std::ptr::null(),
                )
            };
            if err == 0 {
                return Ok(());
            }
        }
        let _ = macos_disp::set_mode(orig_w, orig_h, Some(orig_scale))?;
        Ok(())
    }

    fn set_scale_percent(&self, scale_percent: u32) -> anyhow::Result<u32> {
        let snap = macos_disp::query((0, 0));
        macos_disp::set_mode(snap.current_width, snap.current_height, Some(scale_percent))
    }

    fn supports_drag_wireframe(&self) -> bool {
        false
    }

    fn query_drag_wireframe(&self) -> bool {
        false
    }

    fn set_drag_wireframe(&self, _wireframe: bool) -> anyhow::Result<()> {
        anyhow::bail!("macOS 暂不支持线框拖窗模式")
    }
}

#[cfg(target_os = "macos")]
impl Drop for PlatformDisplayBackend {
    fn drop(&mut self) {
        if !self.original_mode.is_null() {
            unsafe {
                macos_disp::CGDisplayModeRelease(self.original_mode);
            }
            self.original_mode = std::ptr::null();
        }
    }
}

// ============================================================================
// Linux 原生后端（xrandr 命令行探测与切换，零编译期 C 依赖）
// ============================================================================
#[cfg(target_os = "linux")]
struct PlatformDisplayBackend;

#[cfg(target_os = "linux")]
impl PlatformDisplayBackend {
    fn new() -> Self {
        Self
    }

    fn is_on_original_primary_device(&self) -> bool {
        true
    }

    fn parse_xrandr() -> Option<(String, u32, u32, u32, Vec<DisplayModeInfo>)> {
        use std::collections::BTreeMap;
        use std::process::Command;

        let out = Command::new("xrandr").arg("--query").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut chosen_output: Option<String> = None;
        let mut active_block = false;
        let mut cur_w = 0u32;
        let mut cur_h = 0u32;
        let mut cur_hz = 60u32;
        let mut by_res: BTreeMap<(u32, u32), u32> = BTreeMap::new();

        for line in text.lines() {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                if line.contains(" connected") {
                    let name = line.split_whitespace().next()?.to_string();
                    let is_primary = line.contains(" primary ");
                    if chosen_output.is_none() || is_primary {
                        chosen_output = Some(name);
                        by_res.clear();
                        cur_w = 0;
                        cur_h = 0;
                        active_block = true;
                    } else {
                        active_block = false;
                    }
                } else {
                    active_block = false;
                }
                continue;
            }
            if !active_block {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(res_tok) = parts.next() else { continue };
            let Some((ws, hs)) = res_tok.split_once('x') else { continue };
            let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) else { continue };
            if w < 800 || h < 600 || w > 7680 || h > 4320 {
                continue;
            }
            let mut max_hz = 60u32;
            for tok in parts {
                let is_cur = tok.contains('*');
                let clean = tok.trim_end_matches(|c| c == '*' || c == '+');
                if let Ok(hz_f) = clean.parse::<f64>() {
                    let hz = hz_f.round() as u32;
                    if hz > max_hz {
                        max_hz = hz;
                    }
                    if is_cur {
                        cur_w = w;
                        cur_h = h;
                        cur_hz = hz.max(30);
                    }
                }
            }
            let entry = by_res.entry((w, h)).or_insert(0);
            if max_hz > *entry {
                *entry = max_hz;
            }
        }

        let output_name = chosen_output?;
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
        Some((output_name, cur_w, cur_h, cur_hz, modes))
    }

    fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        if let Some((_, cw, ch, chz, modes)) = Self::parse_xrandr() {
            let cur_w = if cw > 0 { cw } else { fallback_size.0 };
            let cur_h = if ch > 0 { ch } else { fallback_size.1 };
            return RawDisplaySnapshot {
                current_width: cur_w,
                current_height: cur_h,
                current_refresh_hz: chz,
                current_scale_percent: 100,
                available_scales: vec![],
                available_modes: modes,
            };
        }
        RawDisplaySnapshot {
            current_width: fallback_size.0,
            current_height: fallback_size.1,
            current_refresh_hz: 60,
            current_scale_percent: 100,
            available_scales: vec![],
            available_modes: vec![DisplayModeInfo {
                width: fallback_size.0,
                height: fallback_size.1,
                refresh_hz: 60,
            }],
        }
    }

    fn set_resolution(&self, width: u32, height: u32, _preferred_hz: u32) -> anyhow::Result<()> {
        let (output, _, _, _, _) =
            Self::parse_xrandr().ok_or_else(|| anyhow::anyhow!("未检测到 xrandr 可用输出"))?;
        let status = std::process::Command::new("xrandr")
            .args(["--output", &output, "--mode", &format!("{width}x{height}")])
            .status()?;
        anyhow::ensure!(status.success(), "xrandr 切换分辨率失败");
        Ok(())
    }

    fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        self.set_resolution(orig_w, orig_h, orig_hz)
    }

    fn set_scale_percent(&self, _scale_percent: u32) -> anyhow::Result<u32> {
        anyhow::bail!("Linux 桌面环境暂不支持通过标准接口热修改全局 DPI，建议在远控悬浮窗使用本地画面缩放")
    }

    fn supports_drag_wireframe(&self) -> bool {
        false
    }

    fn query_drag_wireframe(&self) -> bool {
        false
    }

    fn set_drag_wireframe(&self, _wireframe: bool) -> anyhow::Result<()> {
        anyhow::bail!("Linux 桌面环境暂不支持线框拖窗模式")
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
struct PlatformDisplayBackend;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
impl PlatformDisplayBackend {
    fn new() -> Self {
        Self
    }

    fn is_on_original_primary_device(&self) -> bool {
        true
    }

    fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        RawDisplaySnapshot {
            current_width: fallback_size.0,
            current_height: fallback_size.1,
            current_refresh_hz: 60,
            current_scale_percent: 100,
            available_scales: vec![],
            available_modes: vec![DisplayModeInfo {
                width: fallback_size.0,
                height: fallback_size.1,
                refresh_hz: 60,
            }],
        }
    }

    fn set_resolution(&self, _width: u32, _height: u32, _preferred_hz: u32) -> anyhow::Result<()> {
        anyhow::bail!("当前平台暂不支持修改显示器分辨率")
    }

    fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        self.set_resolution(orig_w, orig_h, orig_hz)
    }

    fn set_scale_percent(&self, _scale_percent: u32) -> anyhow::Result<u32> {
        anyhow::bail!("当前平台暂不支持修改系统缩放")
    }

    fn supports_drag_wireframe(&self) -> bool {
        false
    }

    fn query_drag_wireframe(&self) -> bool {
        false
    }

    fn set_drag_wireframe(&self, _wireframe: bool) -> anyhow::Result<()> {
        anyhow::bail!("当前平台暂不支持线框拖窗模式")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_best_mode_prefers_exact_then_closest_aspect_and_area() {
        let modes = vec![
            DisplayModeInfo { width: 3840, height: 2160, refresh_hz: 60 },
            DisplayModeInfo { width: 2560, height: 1440, refresh_hz: 144 },
            DisplayModeInfo { width: 1920, height: 1080, refresh_hz: 60 },
            DisplayModeInfo { width: 1280, height: 720, refresh_hz: 60 },
        ];
        let (m1, exact1) = pick_best_mode(&modes, 2560, 1440).unwrap();
        assert!(exact1);
        assert_eq!((m1.width, m1.height), (2560, 1440));

        // MacBook 16:10 (2560x1600) 映射到 16:9 屏应匹配 2560x1440
        let (m2, exact2) = pick_best_mode(&modes, 2560, 1600).unwrap();
        assert!(!exact2);
        assert_eq!((m2.width, m2.height), (2560, 1440));
    }

    #[test]
    fn resolve_optimal_local_remote_px_unwraps_virtual_external_hidpi_to_physical_panel() {
        // 物理 2K 外接屏开启 macOS 5K HiDPI (2560x1440 @ 2x -> backing 5120x2880)：应还原真实物理 2560x1440
        assert_eq!(
            resolve_optimal_local_remote_px((5120, 2880), (2560, 1440), false, Some((2560, 1440))),
            (2560, 1440)
        );
        // 物理 2K 外接屏开启 4K HiDPI (1920x1080 @ 2x -> backing 3840x2160)：同样还原物理 2560x1440
        assert_eq!(
            resolve_optimal_local_remote_px((3840, 2160), (1920, 1080), false, Some((2560, 1440))),
            (2560, 1440)
        );
        // 真 4K 外接屏跑 1080p@2x (backing 3840x2160)：保持原生 4K
        assert_eq!(
            resolve_optimal_local_remote_px((3840, 2160), (1920, 1080), false, Some((3840, 2160))),
            (3840, 2160)
        );
        // 真 4K 外接屏跑缩放 2K@2x (backing 5120x2880)：回落至物理原生 4K
        assert_eq!(
            resolve_optimal_local_remote_px((5120, 2880), (2560, 1440), false, Some((3840, 2160))),
            (3840, 2160)
        );
        // 真 5K Studio Display (native 5120x2880)：保持原生 5K
        assert_eq!(
            resolve_optimal_local_remote_px((5120, 2880), (2560, 1440), false, Some((5120, 2880))),
            (5120, 2880)
        );
        // MacBook 内置 Retina 屏（更多空间 3420x2214）：保持当前 Retina 缓冲分辨率
        assert_eq!(
            resolve_optimal_local_remote_px((3420, 2214), (1710, 1107), true, Some((2880, 1864))),
            (3420, 2214)
        );
        // 非 HiDPI 普通外接屏：原样返回
        assert_eq!(
            resolve_optimal_local_remote_px((2560, 1440), (2560, 1440), false, Some((2560, 1440))),
            (2560, 1440)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_read_only_display_modes_include_hidpi_native_mode() {
        let ctrl = DisplaySessionController::new((1920, 1080));
        let snap = ctrl.snapshot((1920, 1080));
        let main_id = unsafe { macos_disp::CGMainDisplayID() };
        let resolved = resolve_local_monitor_remote_px(
            main_id,
            (snap.current_width, snap.current_height),
        );
        println!(
            "[macOS Display Control Verified] main_id={} current={}x{} @ {}Hz | scale={}% | resolved_remote={}x{} | avail_scales={:?} | avail_modes={}",
            main_id,
            snap.current_width,
            snap.current_height,
            snap.current_refresh_hz,
            snap.current_scale_percent,
            resolved.0,
            resolved.1,
            snap.available_scales,
            snap.available_modes.len(),
        );
        assert!(resolved.0 >= 800 && resolved.1 >= 600);
        assert!(snap.current_width >= 800 && snap.current_height >= 600);
        assert!(
            snap.available_modes
                .iter()
                .any(|m| m.width == snap.original_width && m.height == snap.original_height),
            "available_modes must include original native/HiDPI mode"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_read_only_display_modes_and_dpi_query_succeeds() {
        let ctrl = DisplaySessionController::new((1920, 1080));
        let snap = ctrl.snapshot((1920, 1080));
        println!(
            "[Win Display Control Verified] current={}x{} @ {}Hz | scale={}% | avail_scales={:?} | avail_modes={} | wireframe_supported={} drag_wireframe={}",
            snap.current_width,
            snap.current_height,
            snap.current_refresh_hz,
            snap.current_scale_percent,
            snap.available_scales,
            snap.available_modes.len(),
            snap.supports_drag_wireframe,
            snap.drag_wireframe
        );
        assert!(snap.current_width >= 800 && snap.current_height >= 600);
        assert!(!snap.available_modes.is_empty());
        assert!(snap.current_scale_percent >= 100);
        assert!(!snap.available_scales.is_empty());
        assert!(snap.supports_drag_wireframe);
    }
}

//! 跨平台远端主显示器分辨率与系统 DPI 缩放控制器（Windows / macOS / Linux）
//!
//! 能力特性：
//! - **Windows (`windows.rs`)**：通过原生 `EnumDisplaySettingsW` / `ChangeDisplaySettingsExW` 动态热切分辨率，
//!   并通过 Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGet/SetDeviceInfo`) 实时切换系统 DPI 缩放；
//!   区分面板类型：物理屏采用纯内存动态模式并在断连时精确还原；会话 Parsec 虚拟屏采用 `CDS_UPDATEREGISTRY`
//!   抗第三方虚拟屏 PnP 拔出回弹，且断连卸载阶段跳过无意义的 `restore(1920×1080)`。
//! - **macOS (`macos.rs`)**：通过 CoreGraphics `CGDisplayCopyAllDisplayModes` / `CGDisplaySetDisplayMode` 切换物理与 Retina HiDPI 缩放模式；
//! - **Linux (`linux.rs`)**：通过 `xrandr` 查询与切换 X11 / XWayland 主显示器分辨率；
//! - **幂等收尾**：支持由 `HostDisplayCoordinator` 在确定性关闭栅栏内显式调用 `teardown_for_disconnect`，`Drop` 仅作兜底安全网。

use my_remote_proto::{DisplayModeInfo, RemoteDisplayState};

#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(windows)]
use self::windows::PlatformDisplayBackend;
#[cfg(target_os = "macos")]
use self::macos::PlatformDisplayBackend;
#[cfg(target_os = "linux")]
use self::linux::PlatformDisplayBackend;

#[cfg(windows)]
pub use self::windows::{
    primary_supports_mode, query_device_modes_by_name, set_device_resolution_by_name,
};

/// 远端主显示面板类型（用于决定分辨率持久化策略与断连恢复策略）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayPanelKind {
    /// 真实物理显示器：采用非持久动态模式并在断连时按策略恢复原始模式/DPI
    Physical,
    /// 本程序托管的临时 Parsec 虚拟显示器：采用 `CDS_UPDATEREGISTRY` 抗第三方 PnP 回弹，断连卸载时跳过无意义恢复
    SessionParsecVirtual,
    /// 第三方虚拟显示器或 Windows 无头模拟屏
    OtherVirtualOrSimulated,
}

/// 纯逻辑判定：断连收尾阶段是否应当对主显示器执行原始分辨率/DPI 恢复。
///
/// 关键不变量：
/// - 仅当用户开启 `restore_on_disconnect`、会话初始主屏确为 `DisplayPanelKind::Physical`、
///   未要求跳过虚拟屏恢复、且物理主屏的分辨率或缩放确实被修改过时，才执行恢复；
/// - 若会话全程运行在即将卸载的临时 Parsec 虚拟屏或无头模拟屏上，一律跳过无意义的 `restore(1920×1080)`。
pub fn should_restore_display_on_disconnect(
    restore_on_disconnect: bool,
    original_panel_kind: DisplayPanelKind,
    modified_physical_resolution: bool,
    modified_physical_scale: bool,
    skip_restore_for_temporary_vdd: bool,
) -> (bool, bool) {
    if !restore_on_disconnect
        || skip_restore_for_temporary_vdd
        || original_panel_kind != DisplayPanelKind::Physical
    {
        return (false, false);
    }
    (modified_physical_resolution, modified_physical_scale)
}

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
    macos::resolve_optimal_remote_px_for_display(display_id, fallback_px)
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
pub(super) struct RawDisplaySnapshot {
    pub(super) current_width: u32,
    pub(super) current_height: u32,
    pub(super) current_refresh_hz: u32,
    pub(super) current_scale_percent: u32,
    pub(super) available_scales: Vec<u32>,
    pub(super) available_modes: Vec<DisplayModeInfo>,
}

/// 单次远控会话的显示器状态控制器（支持由 `HostDisplayCoordinator` 确定性收尾，并在 Drop 时兜底）
pub struct DisplaySessionController {
    original_width: u32,
    original_height: u32,
    original_refresh_hz: u32,
    original_scale_percent: u32,
    original_panel_kind: DisplayPanelKind,
    original_drag_wireframe: bool,
    supports_drag_wireframe: bool,
    restore_on_disconnect: bool,
    modified_physical_resolution: bool,
    modified_physical_scale: bool,
    modified_virtual_resolution: bool,
    modified_drag_wireframe: bool,
    teardown_completed: bool,
    last_notice: Option<String>,
    platform: PlatformDisplayBackend,
}

impl DisplaySessionController {
    pub fn new(fallback_size: (u32, u32)) -> Self {
        let platform = PlatformDisplayBackend::new();
        let snap = platform.query(fallback_size);
        let original_panel_kind = platform.initial_panel_kind();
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
            original_panel_kind,
            original_drag_wireframe,
            supports_drag_wireframe,
            restore_on_disconnect: true,
            modified_physical_resolution: false,
            modified_physical_scale: false,
            modified_virtual_resolution: false,
            modified_drag_wireframe: false,
            teardown_completed: false,
            last_notice: None,
            platform,
        }
    }

    pub fn original_panel_kind(&self) -> DisplayPanelKind {
        self.original_panel_kind
    }

    pub fn active_panel_kind(&self) -> DisplayPanelKind {
        self.platform.active_panel_kind()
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
        let active_panel = self.platform.active_panel_kind();

        // 1. 若请求修改分辨率，先匹配最优可用模式并切换
        if let (Some(tw), Some(th)) = (width, height) {
            if tw != current.current_width || th != current.current_height {
                if let Some((chosen, exact)) = pick_best_mode(&current.available_modes, tw, th) {
                    if chosen.width != current.current_width
                        || chosen.height != current.current_height
                    {
                        let on_original_physical = active_panel == DisplayPanelKind::Physical
                            && self.original_panel_kind == DisplayPanelKind::Physical
                            && self.platform.is_on_original_primary_device();
                        let is_returning_to_orig = on_original_physical
                            && chosen.width == self.original_width
                            && chosen.height == self.original_height
                            && scale_percent.is_none()
                            && !self.modified_physical_scale;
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
                                active_panel,
                            )
                        };
                        match switch_res {
                            Ok(()) => {
                                if on_original_physical {
                                    self.modified_physical_resolution =
                                        chosen.width != self.original_width
                                            || chosen.height != self.original_height;
                                } else {
                                    self.modified_virtual_resolution = true;
                                }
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
                        if self.platform.active_panel_kind() == DisplayPanelKind::Physical
                            && self.original_panel_kind == DisplayPanelKind::Physical
                            && self.platform.is_on_original_primary_device()
                        {
                            self.modified_physical_scale =
                                actual_scale != self.original_scale_percent;
                        }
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
        let need_res_restore = self.modified_physical_resolution
            || self.modified_virtual_resolution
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
                self.modified_physical_resolution = false;
                self.modified_virtual_resolution = false;
            }
        }

        let after_res = self.platform.query(fallback_size);
        if self.modified_physical_scale || after_res.current_scale_percent != self.original_scale_percent
        {
            if after_res.current_scale_percent != self.original_scale_percent {
                if let Err(e) = self.platform.set_scale_percent(self.original_scale_percent) {
                    if self.modified_physical_scale {
                        notices.push(format!("恢复原缩放失败: {e}"));
                    }
                } else {
                    self.modified_physical_scale = false;
                }
            } else {
                self.modified_physical_scale = false;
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

    /// 确定性断连收尾（幂等，由 `HostDisplayCoordinator` 在停止采集并卸载临时虚拟屏后调用）：
    /// - 始终恢复拖窗线框模式（若已修改）；
    /// - 仅当会话初始主屏为真实物理屏且确曾修改该物理屏分辨率/缩放（且未指定跳过临时虚拟屏）时才执行还原；
    /// - 对已卸载或即将卸载的临时 Parsec 虚拟屏跳过无意义的 `restore(1920×1080)`。
    pub fn teardown_for_disconnect(&mut self, skip_restore_for_temporary_vdd: bool) {
        if self.teardown_completed {
            return;
        }
        self.teardown_completed = true;

        if self.modified_drag_wireframe && self.supports_drag_wireframe {
            if let Err(e) = self.platform.set_drag_wireframe(self.original_drag_wireframe) {
                tracing::warn!("断连自动恢复拖窗显示模式失败: {e:#}");
            }
            self.modified_drag_wireframe = false;
        }

        let (restore_res, restore_scale) = should_restore_display_on_disconnect(
            self.restore_on_disconnect,
            self.original_panel_kind,
            self.modified_physical_resolution,
            self.modified_physical_scale,
            skip_restore_for_temporary_vdd,
        );

        if !restore_res && !restore_scale {
            if self.modified_virtual_resolution
                || self.original_panel_kind != DisplayPanelKind::Physical
            {
                tracing::info!(
                    "远控会话结束：会话分辨率变更仅作用于临时虚拟屏或无物理主屏 (original_panel={:?})，跳过无意义的断连分辨率回滚",
                    self.original_panel_kind
                );
            }
            return;
        }

        if self.platform.active_panel_kind() != DisplayPanelKind::Physical {
            tracing::info!(
                "远控会话结束：当前活动主屏并非物理显示器 ({:?})，跳过物理屏分辨率恢复",
                self.platform.active_panel_kind()
            );
            return;
        }

        tracing::info!(
            "远控会话结束，正在自动恢复物理主显示器原始设置 ({}×{} @ {}Hz, {}%)...",
            self.original_width,
            self.original_height,
            self.original_refresh_hz,
            self.original_scale_percent
        );
        if restore_res {
            if let Err(e) = self.platform.restore_native_original(
                self.original_width,
                self.original_height,
                self.original_refresh_hz,
                self.original_scale_percent,
            ) {
                tracing::warn!("断连自动恢复物理主屏分辨率失败: {e:#}");
            }
            self.modified_physical_resolution = false;
        }
        let after = self.platform.query((self.original_width, self.original_height));
        if restore_scale || after.current_scale_percent != self.original_scale_percent {
            if after.current_scale_percent != self.original_scale_percent {
                if let Err(e) = self.platform.set_scale_percent(self.original_scale_percent) {
                    if restore_scale {
                        tracing::warn!("断连自动恢复物理主屏 DPI 缩放失败: {e:#}");
                    }
                }
            }
            self.modified_physical_scale = false;
        }
    }
}

impl Drop for DisplaySessionController {
    fn drop(&mut self) {
        self.teardown_for_disconnect(false);
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
struct PlatformDisplayBackend;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
impl PlatformDisplayBackend {
    fn new() -> Self {
        Self
    }

    fn initial_panel_kind(&self) -> DisplayPanelKind {
        DisplayPanelKind::Physical
    }

    fn active_panel_kind(&self) -> DisplayPanelKind {
        DisplayPanelKind::Physical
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

    fn set_resolution(
        &self,
        _width: u32,
        _height: u32,
        _preferred_hz: u32,
        _panel_kind: DisplayPanelKind,
    ) -> anyhow::Result<()> {
        anyhow::bail!("当前平台暂不支持修改显示器分辨率")
    }

    fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        self.set_resolution(orig_w, orig_h, orig_hz, DisplayPanelKind::Physical)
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
    fn disconnect_restore_policy_skips_temporary_virtual_display_and_restores_modified_physical() {
        // 1. 临时 Parsec 虚拟屏或无头模拟屏绝不执行无意义的 restore(1920x1080)
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::SessionParsecVirtual,
                true,
                true,
                false
            ),
            (false, false)
        );
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::OtherVirtualOrSimulated,
                true,
                true,
                false
            ),
            (false, false)
        );

        // 2. 真实物理屏但会话中途改的只是独占虚拟屏分辨率（未动物理屏）：跳过恢复
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::Physical,
                false,
                false,
                false
            ),
            (false, false)
        );

        // 3. 真实物理屏且确实修改了物理屏分辨率/缩放：按开关恢复
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::Physical,
                true,
                false,
                false
            ),
            (true, false)
        );
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::Physical,
                true,
                true,
                false
            ),
            (true, true)
        );
        assert_eq!(
            should_restore_display_on_disconnect(
                false,
                DisplayPanelKind::Physical,
                true,
                true,
                false
            ),
            (false, false)
        );
        assert_eq!(
            should_restore_display_on_disconnect(
                true,
                DisplayPanelKind::Physical,
                true,
                true,
                true
            ),
            (false, false)
        );
    }

    #[test]
    fn pick_best_mode_prefers_exact_then_closest_aspect_and_area() {
        let modes = vec![
            DisplayModeInfo {
                width: 3840,
                height: 2160,
                refresh_hz: 60,
            },
            DisplayModeInfo {
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            DisplayModeInfo {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            DisplayModeInfo {
                width: 1280,
                height: 720,
                refresh_hz: 60,
            },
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
        let main_id = macos::main_display_id();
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
            "[Win Display Control Verified] panel={:?} current={}x{} @ {}Hz | scale={}% | avail_scales={:?} | avail_modes={} | wireframe_supported={} drag_wireframe={}",
            ctrl.original_panel_kind(),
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

//! macOS 原生显示控制后端（CoreGraphics 完整 Retina HiDPI 模式枚举 + 原始 `CGDisplayModeRef` 精确还原）

use super::{resolve_optimal_local_remote_px, DisplayPanelKind, RawDisplaySnapshot};
use my_remote_proto::DisplayModeInfo;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::ptr;

pub type CGDirectDisplayID = u32;
type CGDisplayModeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGDisplayShowDuplicateLowResolutionModes: CFStringRef;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> u32;
    fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
    fn CGDisplayCopyAllDisplayModes(
        display: CGDirectDisplayID,
        options: CFDictionaryRef,
    ) -> CFArrayRef;
    fn CGDisplaySetDisplayMode(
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
    fn CGDisplayModeRelease(mode: CGDisplayModeRef);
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

#[cfg(test)]
pub(super) fn main_display_id() -> CGDirectDisplayID {
    unsafe { CGMainDisplayID() }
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
        let resolved = resolve_optimal_local_remote_px(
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

fn query_raw(fallback: (u32, u32)) -> RawDisplaySnapshot {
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
        let mut scales_set = BTreeSet::new();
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

        RawDisplaySnapshot {
            current_width: cur_w,
            current_height: cur_h,
            current_refresh_hz: cur_hz,
            current_scale_percent: cur_scale,
            available_scales: scales_set.into_iter().collect(),
            available_modes: modes,
        }
    }
}

fn set_mode(target_pw: u32, target_ph: u32, target_scale: Option<u32>) -> anyhow::Result<u32> {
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
                Some(ts) => {
                    (sc as i64 - ts as i64).abs() * 1000
                        - (CGDisplayModeGetRefreshRate(m).round() as i64)
                }
                // 未指定缩放时默认优先选择 200% Retina HiDPI 清晰模式
                None => {
                    (sc as i64 - 200).abs() * 100 - (CGDisplayModeGetRefreshRate(m).round() as i64)
                }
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

pub(super) struct PlatformDisplayBackend {
    original_display_id: CGDirectDisplayID,
    original_mode: *const c_void,
}

unsafe impl Send for PlatformDisplayBackend {}

impl PlatformDisplayBackend {
    pub(super) fn new() -> Self {
        let original_display_id = unsafe { CGMainDisplayID() };
        let original_mode = unsafe { CGDisplayCopyDisplayMode(original_display_id) };
        Self {
            original_display_id,
            original_mode,
        }
    }

    pub(super) fn initial_panel_kind(&self) -> DisplayPanelKind {
        DisplayPanelKind::Physical
    }

    pub(super) fn active_panel_kind(&self) -> DisplayPanelKind {
        DisplayPanelKind::Physical
    }

    pub(super) fn is_on_original_primary_device(&self) -> bool {
        true
    }

    pub(super) fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
        query_raw(fallback_size)
    }

    pub(super) fn set_resolution(
        &self,
        width: u32,
        height: u32,
        _preferred_hz: u32,
        _panel_kind: DisplayPanelKind,
    ) -> anyhow::Result<()> {
        let cur_scale = query_raw((width, height)).current_scale_percent;
        let _ = set_mode(width, height, Some(cur_scale))?;
        Ok(())
    }

    pub(super) fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        _orig_hz: u32,
        orig_scale: u32,
    ) -> anyhow::Result<()> {
        let cur_did = unsafe { CGMainDisplayID() };
        if !self.original_mode.is_null() && cur_did == self.original_display_id {
            let err = unsafe {
                CGDisplaySetDisplayMode(self.original_display_id, self.original_mode, ptr::null())
            };
            if err == 0 {
                return Ok(());
            }
        }
        let _ = set_mode(orig_w, orig_h, Some(orig_scale))?;
        Ok(())
    }

    pub(super) fn set_scale_percent(&self, scale_percent: u32) -> anyhow::Result<u32> {
        let snap = query_raw((0, 0));
        set_mode(snap.current_width, snap.current_height, Some(scale_percent))
    }

    pub(super) fn supports_drag_wireframe(&self) -> bool {
        false
    }

    pub(super) fn query_drag_wireframe(&self) -> bool {
        false
    }

    pub(super) fn set_drag_wireframe(&self, _wireframe: bool) -> anyhow::Result<()> {
        anyhow::bail!("macOS 暂不支持线框拖窗模式")
    }
}

impl Drop for PlatformDisplayBackend {
    fn drop(&mut self) {
        if !self.original_mode.is_null() {
            unsafe {
                CGDisplayModeRelease(self.original_mode);
            }
            self.original_mode = ptr::null();
        }
    }
}

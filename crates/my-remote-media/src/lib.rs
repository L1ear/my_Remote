//! Phase 2：跨平台 2K/4K 4:4:4 采集、GPU 硬件 H.264 编解码与 Build-to-Lossless 锐化引擎

pub mod audio;
pub mod cursor_capture;
pub mod display_control;
pub mod display_orchestrator;
pub mod tile_codec;
pub mod video_codec;
pub mod win_vdd;

#[cfg(windows)]
pub mod dxgi;
#[cfg(windows)]
pub use my_remote_common::win_desktop;
#[cfg(target_os = "macos")]
pub mod macos_capture;
#[cfg(target_os = "linux")]
pub mod linux_capture;

use anyhow::Result;
use my_remote_proto::{ColorMode, DirtyRect, DisplayInputArea};

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    /// 更改区域（含移动目标）；空列表表示没有提示，编码器需检查整帧。
    pub dirty_rects: Vec<DirtyRect>,
    /// 逐行紧密排列的物理像素。
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub max_fps: u16,
    pub color_mode: ColorMode,
    /// 画面静止超过该毫秒数后触发 4:4:4 无损脏区补帧（Build-to-Lossless）
    pub lossless_refine_delay_ms: u32,
}

/// 屏幕采集 Trait（Windows DXGI / macOS CoreGraphics / Linux X11 / 跨平台合成源）
pub trait ScreenCapturer: Send {
    fn display_size(&self) -> (u32, u32);

    /// Input area for secondary-display capture. A paused capture has no live area.
    fn input_area(&self) -> Option<DisplayInputArea> {
        None
    }

    fn capture_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>>;

    /// 零克隆原地采集（更新内部持久 BGRA 缓存并返回时间戳与脏区，默认回退到 `capture_next_frame`）
    fn capture_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        let _ = timeout_ms;
        Ok(None)
    }

    /// 读取最近一次 `capture_in_place` 更新的紧密排列 BGRA 像素缓冲
    fn latest_bgra(&self) -> &[u8] {
        &[]
    }

    /// 当前采集的显示输出是否处于 HDR / 广色域线性模式（并已自动启用 FP16 → SDR 色调映射）
    fn is_hdr_active(&self) -> bool {
        false
    }

    /// 当前采集器是否因无活动物理显示器而自动挂载了兜底虚拟显示器
    fn is_auto_virtual_display_active(&self) -> bool {
        false
    }

    /// 当前采集输出的鼠标指针是否已被操作系统直接烘焙到桌面帧像素中（常见于无硬件光标的 IddCx 虚拟屏或软渲染器）。
    /// 返回 `Some(((left, top, right, bottom), baked))` 供被控端自动抑制重复本地指针。
    fn baked_cursor_state(&self) -> Option<((i32, i32, i32, i32), bool)> {
        None
    }

    /// 若当前采集正处于降级状态（如运行在软渲染器 WARP 或 GDI 兜底模式），返回面向用户的诊断提示；正常 60fps 硬件采集返回 `None`。
    fn capture_health_warning(&self) -> Option<String> {
        None
    }

    /// 若采集器刚刚完成安全桌面（锁屏/UAC `Winlogon`）与普通桌面（`Default`）之间的切换并恢复采集，
    /// 返回 `true` 并清除一次性标记，供视频管线立即重建编码器与强刷首帧 IDR。
    fn take_desktop_switched(&mut self) -> bool {
        false
    }

    /// 当前采集器是否正处于 Windows 安全桌面（`Winlogon` 锁屏/登录页/UAC）
    fn is_on_secure_desktop(&self) -> bool {
        false
    }
}

/// 跨平台合成 2K 代码编辑器测试源（用于无显示器 CI 与 P2P 4:4:4 链路压测）
pub struct SyntheticCodeCapturer {
    width: u32,
    height: u32,
    tick: u32,
    base_bgra: Vec<u8>,
    frame_bgra: Vec<u8>,
}

impl SyntheticCodeCapturer {
    pub fn new(width: u32, height: u32) -> Self {
        let mut base_bgra = vec![0u8; (width as usize) * (height as usize) * 4];
        for y in 0..height {
            for x in 0..width {
                let off = ((y * width + x) * 4) as usize;
                let (r, g, b) = if x < 220 {
                    (37, 37, 38)
                } else if (y % 24) >= 6
                    && (y % 24) <= 16
                    && x > 260
                    && x < width.saturating_sub(200)
                    && ((x / 8) % 4 != 0)
                {
                    match (y / 24) % 3 {
                        0 => (244, 71, 71),
                        1 => (86, 156, 214),
                        _ => (212, 212, 212),
                    }
                } else {
                    (30, 30, 30)
                };
                base_bgra[off] = b;
                base_bgra[off + 1] = g;
                base_bgra[off + 2] = r;
                base_bgra[off + 3] = 255;
            }
        }
        let frame_bgra = base_bgra.clone();
        Self {
            width,
            height,
            tick: 0,
            base_bgra,
            frame_bgra,
        }
    }

    fn render_tick(&mut self) -> (u64, Vec<DirtyRect>) {
        let w = self.width;
        let h = self.height;
        self.frame_bgra.copy_from_slice(&self.base_bgra);
        let cx = 280 + (self.tick % 60) * 12;
        let cy = 96;
        for dy in 0..18 {
            for dx in 0..3 {
                if cx + dx < w && cy + dy < h {
                    let off = (((cy + dy) * w + (cx + dx)) * 4) as usize;
                    self.frame_bgra[off] = 255;
                    self.frame_bgra[off + 1] = 255;
                    self.frame_bgra[off + 2] = 255;
                    self.frame_bgra[off + 3] = 255;
                }
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        (ts, Vec::new())
    }
}

impl ScreenCapturer for SyntheticCodeCapturer {
    fn display_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture_next_frame(&mut self, _timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let (ts, dirty_rects) = self.render_tick();
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            timestamp_us: ts,
            dirty_rects,
            bgra: self.frame_bgra.clone(),
        }))
    }

    fn capture_in_place(&mut self, _timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        std::thread::sleep(std::time::Duration::from_millis(16));
        Ok(Some(self.render_tick()))
    }

    fn latest_bgra(&self) -> &[u8] {
        &self.frame_bgra
    }
}

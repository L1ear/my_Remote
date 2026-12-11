//! 远控桌面 GPU 渲染管线与窗口尺寸/坐标映射工具（历史重复 CLI 渲染主循环已统一收口至 `gui` + `engine`）。

pub mod renderer;

use winit::dpi::PhysicalSize;

/// 根据本机显示器物理像素与远端分辨率，计算舒适的初始窗口尺寸（不超过主屏 82%，绝不超出屏幕）
pub fn compute_comfortable_window_size(
    monitor_px: Option<(u32, u32)>,
    desktop: (u32, u32),
) -> PhysicalSize<u32> {
    let (mon_w, mon_h) = monitor_px.unwrap_or((1920, 1080));
    let max_w = ((mon_w as f32) * 0.82).round().max(800.0);
    let max_h = ((mon_h as f32) * 0.82).round().max(520.0);
    let desk_w = desktop.0.max(1) as f32;
    let desk_h = desktop.1.max(1) as f32;
    let scale = (max_w / desk_w).min(max_h / desk_h).min(1.0);
    let w = (desk_w * scale).round().max(640.0) as u32;
    let h = (desk_h * scale).round().max(400.0) as u32;
    PhysicalSize::new(w, h)
}

#[cfg(test)]
fn clamp_origin(origin: &mut [i32; 2], desktop: (u32, u32), size: PhysicalSize<u32>) {
    origin[0] = origin[0].clamp(0, desktop.0.saturating_sub(size.width) as i32);
    origin[1] = origin[1].clamp(0, desktop.1.saturating_sub(size.height) as i32);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScaleMode;

    #[test]
    fn physical_pixels_remain_aligned_after_pan_and_resize() {
        let mut origin = [4000, 4000];
        let desktop = (3840, 2160);
        let win = PhysicalSize::new(1920, 1080);
        clamp_origin(&mut origin, desktop, win);
        assert_eq!(
            renderer::map_window_px_to_remote(
                (1919.0, 1079.0),
                win,
                desktop,
                ScaleMode::OneToOne,
                origin
            ),
            Some((3839, 2159))
        );
        let big = PhysicalSize::new(4000, 2400);
        clamp_origin(&mut origin, desktop, big);
        assert_eq!(origin, [0, 0]);
        assert_eq!(
            renderer::map_window_px_to_remote(
                (12.0, 8.0),
                big,
                desktop,
                ScaleMode::OneToOne,
                origin
            ),
            Some((12, 8))
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (3840.0, 12.0),
                big,
                desktop,
                ScaleMode::OneToOne,
                origin
            ),
            None
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (-1.0, 8.0),
                big,
                desktop,
                ScaleMode::OneToOne,
                origin
            ),
            None
        );
    }

    #[test]
    fn fit_mode_maps_letterboxed_coordinates_accurately() {
        let win = PhysicalSize::new(1280, 900);
        let desktop = (2560, 1440);
        let (dx, dy, dw, dh) = renderer::compute_fit_rect((1280, 900), desktop);
        assert_eq!((dx, dy, dw, dh), (0.0, 90.0, 1280.0, 720.0));
        assert_eq!(
            renderer::map_window_px_to_remote((640.0, 10.0), win, desktop, ScaleMode::Fit, [0, 0]),
            None
        );
        assert_eq!(
            renderer::map_window_px_to_remote((0.0, 90.0), win, desktop, ScaleMode::Fit, [0, 0]),
            Some((0, 0))
        );
        assert_eq!(
            renderer::map_window_px_to_remote((640.0, 450.0), win, desktop, ScaleMode::Fit, [0, 0]),
            Some((1280, 720))
        );
    }

    #[test]
    fn comfortable_window_size_never_exceeds_monitor() {
        let sz = compute_comfortable_window_size(Some((1920, 1080)), (2560, 1440));
        assert!(sz.width <= 1600 && sz.height <= 900);
        assert_eq!(sz.width * 9 / 16, sz.height);
    }

    #[test]
    fn stretch_and_custom_zoom_map_coordinates_accurately() {
        let win = PhysicalSize::new(1920, 1080);
        let desktop = (1920, 1080);
        assert_eq!(
            renderer::map_window_px_to_remote(
                (479.0, 270.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            None
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (480.0, 270.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            Some((0, 0))
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (960.0, 540.0),
                win,
                desktop,
                ScaleMode::CustomPercent(50),
                [0, 0]
            ),
            Some((960, 540))
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (0.0, 0.0),
                win,
                desktop,
                ScaleMode::CustomPercent(150),
                [480, 270]
            ),
            Some((320, 180))
        );
        assert_eq!(
            renderer::map_window_px_to_remote(
                (640.0, 450.0),
                PhysicalSize::new(1280, 900),
                (2560, 1440),
                ScaleMode::Stretch,
                [0, 0]
            ),
            Some((1280, 720))
        );
    }
}

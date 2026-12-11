use super::platform::window_native_hwnd;
use windows::Win32::{
    Foundation::POINT,
    UI::{
        Input::KeyboardAndMouse::GetCapture,
        WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT},
    },
};
use winit::{dpi::PhysicalPosition, window::Window};

pub(super) fn has_mouse_capture(window: &Window) -> bool {
    let hwnd = window_native_hwnd(window);
    hwnd != 0 && unsafe { GetCapture().0 as isize == hwnd }
}

fn screen_position(
    position: PhysicalPosition<f64>,
    window_origin: PhysicalPosition<i32>,
) -> PhysicalPosition<f64> {
    PhysicalPosition::new(
        position.x + f64::from(window_origin.x),
        position.y + f64::from(window_origin.y),
    )
}

pub(super) fn client_position(
    position: PhysicalPosition<f64>,
    window_origin: PhysicalPosition<i32>,
) -> (f64, f64) {
    (
        position.x - f64::from(window_origin.x),
        position.y - f64::from(window_origin.y),
    )
}

/// Winit keeps delivering positions relative to the captured viewer after the
/// pointer leaves it. Resolve the top-level window actually under the pointer.
pub(super) fn target_window(
    capture_window: &Window,
    position: PhysicalPosition<f64>,
) -> Option<(isize, PhysicalPosition<f64>)> {
    let screen = screen_position(position, capture_window.inner_position().ok()?);
    let point = POINT {
        x: screen.x.floor() as i32,
        y: screen.y.floor() as i32,
    };
    let window = unsafe { WindowFromPoint(point) };
    if window.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(window, GA_ROOT) }.0 as isize;
    (root != 0).then_some((root, screen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ScaleMode, viewer::renderer::map_window_px_to_remote};
    use winit::dpi::PhysicalSize;

    #[test]
    fn captured_motion_uses_the_destination_viewers_physical_pixels() {
        let left = PhysicalPosition::new(-2560, 60);
        let right = PhysicalPosition::new(0, -120);

        let screen = screen_position(PhysicalPosition::new(2960.0, 270.0), left);
        let right_pixel = client_position(screen, right);
        assert_eq!(right_pixel, (400.0, 450.0));
        assert_eq!(
            map_window_px_to_remote(
                right_pixel,
                PhysicalSize::new(1920, 1080),
                (3840, 2160),
                ScaleMode::Fit,
                [0, 0],
            ),
            Some((800, 900)),
        );

        let screen = screen_position(PhysicalPosition::new(-180.0, 300.0), right);
        assert_eq!(client_position(screen, left), (2380.0, 120.0));
    }
}

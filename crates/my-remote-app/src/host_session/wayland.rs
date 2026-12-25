//! A private helper per authenticated Wayland session. Its D-Bus connection
//! owns both grants; closing the capture also revokes input.
use anyhow::{ensure, Context, Result};
use my_remote_input::{
    keymap::CoderKeymapTranslator, linux::logical_key_to_x11_keysym, InputInjector,
};
use my_remote_media::{CapturedFrame, ScreenCapturer};
use my_remote_proto::{DirtyRect, InputEvent, KeymapProfile, MouseButton};
use std::{
    io::{ErrorKind, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

type Pointer = (u16, u16, u16, u16, Vec<u8>);
pub(super) type PointerSlot = std::sync::Arc<std::sync::Mutex<Option<Pointer>>>;

type Desktop = (Box<dyn ScreenCapturer>, Box<dyn InputInjector>);

#[cfg(target_os = "linux")]
pub(super) fn restore_scope(network: &str, peer: std::net::IpAddr) -> Option<String> {
    use sha2::{Digest, Sha256};
    let path = std::path::PathBuf::from(std::env::var_os("HOME")?)
        .join(".config/my_Remote/wayland-restore-peer");
    let allowed = std::fs::read_to_string(path).ok()?;
    let peer = peer.to_canonical();
    if network.is_empty() || allowed.trim().parse::<std::net::IpAddr>().ok()? != peer {
        return None;
    }
    // Only a scoped digest crosses the helper boundary, never the mesh secret.
    let digest = Sha256::new()
        .chain_update(b"my-remote-wayland-v1\0")
        .chain_update(peer.to_string())
        .chain_update([0])
        .chain_update(network.as_bytes())
        .finalize();
    Some(format!("{digest:x}"))
}

#[cfg(target_os = "linux")]
pub(super) fn open(
    profile: KeymapProfile,
    restore_scope: Option<String>,
    pointer: PointerSlot,
    cancelled: impl Fn() -> bool,
) -> Result<Desktop> {
    let mut helper = Command::new("/usr/bin/python3");
    helper.args(["-I", "-c", include_str!("wayland_portal.py")]);
    helper.arg(restore_scope.unwrap_or_default());
    if let Ok(exe) = std::env::current_exe() {
        helper.arg(exe.with_file_name("lucidesk-pw"));
    }
    start_with_pointer(helper, profile, cancelled, pointer)
}

#[cfg(test)]
fn start(helper: Command, profile: KeymapProfile, cancelled: impl FnMut() -> bool) -> Result<Desktop> {
    start_with_pointer(helper, profile, cancelled, PointerSlot::default())
}

fn start_with_pointer(
    mut helper: Command,
    profile: KeymapProfile,
    mut cancelled: impl FnMut() -> bool,
    pointer: PointerSlot,
) -> Result<Desktop> {
    let (frames, stdout) = UnixStream::pair()?;
    let (events, stdin) = UnixStream::pair()?;
    events.set_write_timeout(Some(Duration::from_millis(250)))?;
    let child = helper
        .stdin(Stdio::from(OwnedFd::from(stdin)))
        .stdout(Stdio::from(OwnedFd::from(stdout)))
        .spawn()
        .context("Wayland 共享需要 Python 3")?;
    drop(helper); // Parent must not hold the child socket ends open.
    let mut capture = Capture {
        child,
        frames,
        size: (0, 0),
        pixels: Vec::new(),
        first: true,
        pointer,
    };
    let deadline = Instant::now() + Duration::from_secs(55);
    loop {
        ensure!(!cancelled(), "Wayland 共享请求已取消");
        ensure!(Instant::now() < deadline, "等待 Wayland 本机共享授权超时");
        if capture.read_frame(200).context(
            "Wayland 未收到首帧，请在被控端允许共享并检查桌面门户、PipeWire 和 GStreamer 依赖",
        )? {
            break;
        }
    }
    let input = Controls {
        events,
        size: capture.size,
        keys: CoderKeymapTranslator::new(profile),
    };
    Ok((Box::new(capture), Box::new(input)))
}

struct Capture {
    child: Child,
    frames: UnixStream,
    size: (u32, u32),
    pixels: Vec<u8>,
    first: bool,
    pointer: PointerSlot,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Capture {
    fn read_frame(&mut self, timeout_ms: u32) -> Result<bool> {
        let mut header = [0u8; 8];
        self.frames
            .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(1).into())))?;
        match self.frames.read(&mut header) {
            Ok(0) => anyhow::bail!("Wayland 屏幕共享已结束"),
            Ok(n) => {
                // Only an idle stream can skip a poll. A truncated frame is fatal.
                self.frames.set_read_timeout(Some(Duration::from_secs(3)))?;
                self.frames.read_exact(&mut header[n..])?;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
        }
        let w = u32::from_le_bytes(header[..4].try_into()?);
        let h = u32::from_le_bytes(header[4..].try_into()?);
        // Zero-width records contain a cursor only and never count as frames.
        if w == 0 {
            ensure!(h == 1, "Unknown PipeWire record");
            let mut fields = [0u8; 8];
            self.frames.read_exact(&mut fields)?;
            let [w,h,x,y] = [0,2,4,6].map(|i| u16::from_le_bytes([fields[i],fields[i+1]]));
            ensure!(w <= 384 && h <= 384 && x < w && y < h, "Invalid pointer");
            let mut rgba = vec![0; w as usize * h as usize * 4];
            self.frames.read_exact(&mut rgba)?;
            *super::lock_unpoisoned(&self.pointer) = Some((w,h,x,y,rgba));
            return Ok(false);
        }
        ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 8192 * 8192,
            "Invalid PipeWire dimensions"
        );
        self.pixels.resize((w * h * 4) as usize, 0);
        self.frames.read_exact(&mut self.pixels)?;
        self.size = (w, h);
        Ok(true)
    }
}

impl ScreenCapturer for Capture {
    fn display_size(&self) -> (u32, u32) {
        self.size
    }

    fn capture_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        if std::mem::take(&mut self.first) || self.read_frame(timeout_ms)? {
            Ok(Some((crate::now_us(), vec![])))
        } else {
            Ok(None)
        }
    }

    fn latest_bgra(&self) -> &[u8] {
        &self.pixels
    }

    fn capture_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        Ok(self
            .capture_in_place(timeout_ms)?
            .map(|(timestamp_us, dirty_rects)| CapturedFrame {
                width: self.size.0,
                height: self.size.1,
                timestamp_us,
                dirty_rects,
                bgra: self.pixels.clone(),
            }))
    }
}

struct Controls {
    events: UnixStream,
    size: (u32, u32),
    keys: CoderKeymapTranslator,
}

impl InputInjector for Controls {
    fn set_keymap_profile(&mut self, profile: KeymapProfile) {
        self.keys.set_profile(profile);
    }

    fn set_display_size(&mut self, size: (u32, u32)) {
        self.size = size;
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        for event in self.keys.translate(event) {
            let line = match event {
                InputEvent::MouseMoveAbs { x, y } => {
                    let fraction = |v: i32, n: u32| {
                        f64::from((v.max(0) as u32).min(n.saturating_sub(1))) / f64::from(n.max(1))
                    };
                    format!(
                        "move {} {}\n",
                        fraction(x, self.size.0),
                        fraction(y, self.size.1)
                    )
                }
                InputEvent::MouseButton { button, pressed } => {
                    let code = match button {
                        MouseButton::Left => 272,
                        MouseButton::Right => 273,
                        MouseButton::Middle => 274,
                        MouseButton::Back => 275,
                        MouseButton::Forward => 276,
                    };
                    format!("button {code} {}\n", u8::from(pressed))
                }
                InputEvent::MouseWheel { dx, dy } => {
                    format!("wheel {} {}\n", f64::from(dx) / 120., -f64::from(dy) / 120.)
                }
                InputEvent::Key { key, pressed } => {
                    let Some(code) = logical_key_to_x11_keysym(key) else {
                        continue;
                    };
                    format!("key {code} {}\n", u8::from(pressed))
                }
                InputEvent::ReleaseAll => {
                    self.keys.set_profile(self.keys.profile());
                    "release\n".into()
                }
                InputEvent::MouseMoveOnDisplay { .. } => continue,
            };
            self.events.write_all(line.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn pointer_record_does_not_replace_first_frame() -> Result<()> {
        let pointer = PointerSlot::default();
        let helper = stub(r"printf '\000\000\000\000\001\000\000\000\002\000\001\000\001\000\000\000abcdefgh\001\000\000\000\001\000\000\000abcd'; read line");
        let (cap, _) = start_with_pointer(helper, KeymapProfile::Native, || false, pointer.clone())?;
        assert_eq!(cap.latest_bgra(), b"abcd");
        assert_eq!(pointer.lock().unwrap().take(), Some((2,1,1,0,b"abcdefgh".to_vec())));
        Ok(())
    }

    #[test]
    fn first_frame_is_preserved_and_eof_ends_session() -> Result<()> {
        // Keep the writer alive until the first frame has been consumed.
        let helper = stub(r"printf '\002\000\000\000\001\000\000\000abcdefgh'; read line");
        let (mut cap, mut input) = start(helper, KeymapProfile::Native, || false)?;
        assert_eq!(cap.display_size(), (2, 1));
        assert!(cap.capture_in_place(0)?.is_some());
        assert_eq!(cap.latest_bgra(), b"abcdefgh");
        input.inject(InputEvent::ReleaseAll)?;
        assert!(cap.capture_in_place(2000).is_err());
        Ok(())
    }

    #[test]
    fn denied_truncated_and_oversized_frames_never_accept() {
        for script in [
            "exit 1",
            r"printf '\001\000'",
            r"printf '\001\000\000\000\001\000\000\000abc'",
            r"printf '\377\377\377\377\377\377\377\377'",
        ] {
            assert!(start(stub(script), KeymapProfile::Native, || false).is_err());
        }
    }

    #[test]
    fn idle_consent_can_be_cancelled() {
        let mut polls = 0;
        let cancel = || {
            polls += 1;
            polls > 1
        };
        assert!(start(stub("read line"), KeymapProfile::Native, cancel).is_err());
        assert_eq!(polls, 2);
    }

    #[test]
    fn normalize_physical_pixels_and_release_input() -> Result<()> {
        let (events, mut reader) = UnixStream::pair()?;
        let mut input = Controls {
            events,
            size: (1920, 1080),
            keys: CoderKeymapTranslator::new(KeymapProfile::Native),
        };
        input.inject(InputEvent::MouseMoveAbs { x: 960, y: 540 })?;
        input.inject(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        })?;
        input.inject(InputEvent::MouseWheel { dx: 120, dy: 60 })?;
        input.inject(InputEvent::ReleaseAll)?;
        drop(input);
        let mut lines = String::new();
        reader.read_to_string(&mut lines)?;
        assert_eq!(lines, "move 0.5 0.5\nbutton 272 1\nwheel 1 -0.5\nrelease\n");
        Ok(())
    }
}

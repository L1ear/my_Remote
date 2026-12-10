//! Linux 原生显示控制后端（`xrandr` 命令行探测与切换，零编译期 C 依赖）

use super::{DisplayPanelKind, RawDisplaySnapshot};
use my_remote_proto::DisplayModeInfo;
use std::collections::BTreeMap;
use std::process::Command;

pub(super) struct PlatformDisplayBackend;

impl PlatformDisplayBackend {
    pub(super) fn new() -> Self {
        Self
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

    fn parse_xrandr() -> Option<(String, u32, u32, u32, Vec<DisplayModeInfo>)> {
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
            let Some(res_tok) = parts.next() else {
                continue;
            };
            let Some((ws, hs)) = res_tok.split_once('x') else {
                continue;
            };
            let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) else {
                continue;
            };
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

    pub(super) fn query(&self, fallback_size: (u32, u32)) -> RawDisplaySnapshot {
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

    pub(super) fn set_resolution(
        &self,
        width: u32,
        height: u32,
        _preferred_hz: u32,
        _panel_kind: DisplayPanelKind,
    ) -> anyhow::Result<()> {
        let (output, _, _, _, _) =
            Self::parse_xrandr().ok_or_else(|| anyhow::anyhow!("未检测到 xrandr 可用输出"))?;
        let status = Command::new("xrandr")
            .args(["--output", &output, "--mode", &format!("{width}x{height}")])
            .status()?;
        anyhow::ensure!(status.success(), "xrandr 切换分辨率失败");
        Ok(())
    }

    pub(super) fn restore_native_original(
        &self,
        orig_w: u32,
        orig_h: u32,
        orig_hz: u32,
        _orig_scale: u32,
    ) -> anyhow::Result<()> {
        self.set_resolution(orig_w, orig_h, orig_hz, DisplayPanelKind::Physical)
    }

    pub(super) fn set_scale_percent(&self, _scale_percent: u32) -> anyhow::Result<u32> {
        anyhow::bail!(
            "Linux 桌面环境暂不支持通过标准接口热修改全局 DPI，建议在远控悬浮窗使用本地画面缩放"
        )
    }

    pub(super) fn supports_drag_wireframe(&self) -> bool {
        false
    }

    pub(super) fn query_drag_wireframe(&self) -> bool {
        false
    }

    pub(super) fn set_drag_wireframe(&self, _wireframe: bool) -> anyhow::Result<()> {
        anyhow::bail!("Linux 桌面环境暂不支持线框拖窗模式")
    }
}

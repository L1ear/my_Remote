//! 高精度抗锯齿矢量图标图集与品牌 Logo 纹理渲染（1:1 严格对齐 ui_preview.html 的 Lucide/平台 SVG）
//!
//! 实现原理：
//! - 所有图标在首次挂载到 `egui::Context` 时，在 24×24 坐标系下以 `stroke-width=1.8`、圆头圆角连接（round cap/join）
//!   及 4×4 超采样距离场/奇偶环绕填充光栅化至高清 Alpha 图集纹理（64×64/格），后续每帧仅需 2 个三角形的 GPU 纹理采样着色；
//! - 品牌 Logo 直接使用内嵌 `assets/icon_128.rgba` 并预生成 64×64 / 32×32 盒式下采样级联纹理，在 30px 侧栏与 16px 远控顶栏下零锯齿。

use egui::{
    epaint::Mesh, pos2, Color32, ColorImage, Id, Painter, Pos2, Rect, Rounding, Shape,
    TextureHandle, TextureOptions, Vec2,
};
use std::f32::consts::{PI, TAU};
use std::sync::Arc;

const LOGO_128_RGBA: &[u8] = include_bytes!("../../assets/icon_128.rgba");

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Icon {
    Monitor = 0,
    Windows,
    Apple,
    Linux,
    Shield,
    ShieldCheck,
    Lock,
    Bolt,
    Network,
    Gear,
    Fullscreen,
    ExitFullscreen,
    OneToOne,
    Fit,
    Pan,
    Eye,
    EyeOff,
    Keyboard,
    Mouse,
    Pin,
    Grip,
    Copy,
    Check,
    Pulse,
    Refresh,
    Power,
    Close,
    ChevronDown,
    ChevronUp,
    ChevronRight,
    Globe,
    Key,
    Info,
    Alert,
    Clock,
    Plus,
    Link,
    Sliders,
    Sun,
    Moon,
    AutoTheme,
    Search,
    VolumeOn,
    VolumeOff,
    MicOn,
    MicOff,
}

impl Icon {
    pub const COUNT: usize = 46;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Monitor,
        Self::Windows,
        Self::Apple,
        Self::Linux,
        Self::Shield,
        Self::ShieldCheck,
        Self::Lock,
        Self::Bolt,
        Self::Network,
        Self::Gear,
        Self::Fullscreen,
        Self::ExitFullscreen,
        Self::OneToOne,
        Self::Fit,
        Self::Pan,
        Self::Eye,
        Self::EyeOff,
        Self::Keyboard,
        Self::Mouse,
        Self::Pin,
        Self::Grip,
        Self::Copy,
        Self::Check,
        Self::Pulse,
        Self::Refresh,
        Self::Power,
        Self::Close,
        Self::ChevronDown,
        Self::ChevronUp,
        Self::ChevronRight,
        Self::Globe,
        Self::Key,
        Self::Info,
        Self::Alert,
        Self::Clock,
        Self::Plus,
        Self::Link,
        Self::Sliders,
        Self::Sun,
        Self::Moon,
        Self::AutoTheme,
        Self::Search,
        Self::VolumeOn,
        Self::VolumeOff,
        Self::MicOn,
        Self::MicOff,
    ];
}

const CELL_PX: usize = 64;
const PAD_PX: usize = 4;
const INNER_PX: usize = CELL_PX - PAD_PX * 2; // 56px 承载 0..24 坐标，四周各留 4px 防线性采样串色
const ATLAS_COLS: usize = 8;
const ATLAS_ROWS: usize = (Icon::COUNT + ATLAS_COLS - 1) / ATLAS_COLS; // 6 行 -> 512×384

#[derive(Clone)]
struct GuiTextures {
    atlas_64: TextureHandle,
    atlas_32: TextureHandle,
    atlas_16: TextureHandle,
    logo_128: TextureHandle,
    logo_64: TextureHandle,
    logo_32: TextureHandle,
}

fn downsample_2x(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let nw = w / 2;
    let nh = h / 2;
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        for x in 0..nw {
            let mut acc = [0u32; 4];
            let mut alpha_sum = 0u32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let i = ((y * 2 + dy) * w + (x * 2 + dx)) * 4;
                    let a = src[i + 3] as u32;
                    acc[0] += src[i] as u32 * a;
                    acc[1] += src[i + 1] as u32 * a;
                    acc[2] += src[i + 2] as u32 * a;
                    acc[3] += a;
                    alpha_sum += a;
                }
            }
            let o = (y * nw + x) * 4;
            if alpha_sum > 0 {
                out[o] = ((acc[0] + alpha_sum / 2) / alpha_sum).min(255) as u8;
                out[o + 1] = ((acc[1] + alpha_sum / 2) / alpha_sum).min(255) as u8;
                out[o + 2] = ((acc[2] + alpha_sum / 2) / alpha_sum).min(255) as u8;
                out[o + 3] = ((acc[3] + 2) / 4).min(255) as u8;
            }
        }
    }
    out
}

fn downsample_color_image_2x(img: &ColorImage) -> ColorImage {
    let [w, h] = img.size;
    let mut raw = Vec::with_capacity(w * h * 4);
    for px in &img.pixels {
        raw.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    let half = downsample_2x(&raw, w, h);
    ColorImage::from_rgba_unmultiplied([w / 2, h / 2], &half)
}

fn ensure_textures(ctx: &egui::Context) -> GuiTextures {
    let cache_id = Id::new("lucidesk_gui_textures_v3");
    if let Some(t) = ctx.data(|d| d.get_temp::<Arc<GuiTextures>>(cache_id)) {
        return (*t).clone();
    }

    let atlas_img_64 = build_icon_atlas();
    let atlas_img_32 = downsample_color_image_2x(&atlas_img_64);
    let atlas_img_16 = downsample_color_image_2x(&atlas_img_32);
    let atlas_64 = ctx.load_texture(
        "lucidesk_icon_atlas_64",
        atlas_img_64,
        TextureOptions::LINEAR,
    );
    let atlas_32 = ctx.load_texture(
        "lucidesk_icon_atlas_32",
        atlas_img_32,
        TextureOptions::LINEAR,
    );
    let atlas_16 = ctx.load_texture(
        "lucidesk_icon_atlas_16",
        atlas_img_16,
        TextureOptions::LINEAR,
    );

    let rgba_64 = downsample_2x(LOGO_128_RGBA, 128, 128);
    let rgba_32 = downsample_2x(&rgba_64, 64, 64);

    let logo_128 = ctx.load_texture(
        "lucidesk_logo_128",
        ColorImage::from_rgba_unmultiplied([128, 128], LOGO_128_RGBA),
        TextureOptions::LINEAR,
    );
    let logo_64 = ctx.load_texture(
        "lucidesk_logo_64",
        ColorImage::from_rgba_unmultiplied([64, 64], &rgba_64),
        TextureOptions::LINEAR,
    );
    let logo_32 = ctx.load_texture(
        "lucidesk_logo_32",
        ColorImage::from_rgba_unmultiplied([32, 32], &rgba_32),
        TextureOptions::LINEAR,
    );

    let bundle = Arc::new(GuiTextures {
        atlas_64,
        atlas_32,
        atlas_16,
        logo_128,
        logo_64,
        logo_32,
    });
    ctx.data_mut(|d| d.insert_temp(cache_id, bundle.clone()));
    (*bundle).clone()
}

// ───────────────────── 24×24 矢量几何超采样光栅器 ─────────────────────

enum Prim {
    /// 圆头圆角连接描边折线（closed=true 时首尾闭合）
    StrokePoly {
        pts: Vec<(f32, f32)>,
        closed: bool,
        hw: f32,
    },
    /// 描边圆
    StrokeCircle {
        cx: f32,
        cy: f32,
        r: f32,
        hw: f32,
    },
    /// 实心圆点
    FillCircle {
        cx: f32,
        cy: f32,
        r: f32,
    },
    /// 奇偶环绕填充多边形（支持任意凹多边形与孔洞轮廓）
    FillPoly {
        rings: Vec<Vec<(f32, f32)>>,
    },
}

#[derive(Default)]
struct Canvas24 {
    prims: Vec<Prim>,
}

const HW_DEFAULT: f32 = 0.92; // stroke-width = 1.84 in 24×24 viewBox (matches ui_preview.html 1.8)

impl Canvas24 {
    fn line(&mut self, pts: &[(f32, f32)]) {
        self.prims.push(Prim::StrokePoly {
            pts: pts.to_vec(),
            closed: false,
            hw: HW_DEFAULT,
        });
    }

    fn line_w(&mut self, pts: &[(f32, f32)], stroke_w: f32) {
        self.prims.push(Prim::StrokePoly {
            pts: pts.to_vec(),
            closed: false,
            hw: stroke_w * 0.5,
        });
    }

    fn closed(&mut self, pts: &[(f32, f32)]) {
        self.prims.push(Prim::StrokePoly {
            pts: pts.to_vec(),
            closed: true,
            hw: HW_DEFAULT,
        });
    }

    fn circle(&mut self, cx: f32, cy: f32, r: f32) {
        self.prims.push(Prim::StrokeCircle {
            cx,
            cy,
            r,
            hw: HW_DEFAULT,
        });
    }

    fn dot(&mut self, cx: f32, cy: f32, r: f32) {
        self.prims.push(Prim::FillCircle { cx, cy, r });
    }

    fn arc(&mut self, cx: f32, cy: f32, r: f32, deg0: f32, deg1: f32) {
        let steps = (((deg1 - deg0).abs() / 6.0).ceil() as usize).max(6);
        let pts: Vec<(f32, f32)> = (0..=steps)
            .map(|i| {
                let a = (deg0 + (deg1 - deg0) * (i as f32 / steps as f32)).to_radians();
                (cx + r * a.cos(), cy + r * a.sin())
            })
            .collect();
        self.line(&pts);
    }

    fn rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        let r = r.min(w * 0.5).min(h * 0.5);
        let corners = [
            (x + w - r, y + r, -PI * 0.5),
            (x + w - r, y + h - r, 0.0),
            (x + r, y + h - r, PI * 0.5),
            (x + r, y + r, PI),
        ];
        let mut pts = Vec::with_capacity(36);
        for (cx, cy, start) in corners {
            if r <= 0.01 {
                pts.push((cx, cy));
            } else {
                for i in 0..=6 {
                    let a = start + (PI * 0.5) * (i as f32 / 6.0);
                    pts.push((cx + r * a.cos(), cy + r * a.sin()));
                }
            }
        }
        self.closed(&pts);
    }

    fn fill_poly(&mut self, ring: Vec<(f32, f32)>) {
        self.prims.push(Prim::FillPoly { rings: vec![ring] });
    }

    fn fill_rings(&mut self, rings: Vec<Vec<(f32, f32)>>) {
        self.prims.push(Prim::FillPoly { rings });
    }
}

fn cubic(
    out: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    steps: usize,
) {
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0
            + 3.0 * u * u * t * p1.0
            + 3.0 * u * t * t * p2.0
            + t * t * t * p3.0;
        let y = u * u * u * p0.1
            + 3.0 * u * u * t * p1.1
            + 3.0 * u * t * t * p2.1
            + t * t * t * p3.1;
        out.push((x, y));
    }
}

fn dist_sq_seg(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let wx = px - a.0;
    let wy = py - a.1;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 1e-8 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (a.0 + t * vx);
    let dy = py - (a.1 + t * vy);
    dx * dx + dy * dy
}

fn point_in_even_odd(px: f32, py: f32, rings: &[Vec<(f32, f32)>]) -> bool {
    let mut inside = false;
    for ring in rings {
        let n = ring.len();
        if n < 3 {
            continue;
        }
        let mut j = n - 1;
        for i in 0..n {
            let (xi, yi) = ring[i];
            let (xj, yj) = ring[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

fn hit_canvas(c: &Canvas24, x: f32, y: f32) -> bool {
    for prim in &c.prims {
        match prim {
            Prim::StrokePoly { pts, closed, hw } => {
                let hw_sq = hw * hw;
                if pts.len() == 1 {
                    let dx = x - pts[0].0;
                    let dy = y - pts[0].1;
                    if dx * dx + dy * dy <= hw_sq {
                        return true;
                    }
                } else if pts.len() >= 2 {
                    for seg in pts.windows(2) {
                        if dist_sq_seg(x, y, seg[0], seg[1]) <= hw_sq {
                            return true;
                        }
                    }
                    if *closed {
                        if dist_sq_seg(x, y, *pts.last().unwrap(), pts[0]) <= hw_sq {
                            return true;
                        }
                    }
                }
            }
            Prim::StrokeCircle { cx, cy, r, hw } => {
                let d = ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt();
                if (d - r).abs() <= *hw {
                    return true;
                }
            }
            Prim::FillCircle { cx, cy, r } => {
                if (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r {
                    return true;
                }
            }
            Prim::FillPoly { rings } => {
                if point_in_even_odd(x, y, rings) {
                    return true;
                }
            }
        }
    }
    false
}

fn build_icon_canvas(icon: Icon) -> Canvas24 {
    let mut c = Canvas24::default();
    match icon {
        Icon::Monitor => {
            // <rect x="2" y="3" width="20" height="14" rx="2"/><path d="M8 21h8M12 17v4"/>
            c.rrect(2.0, 3.0, 20.0, 14.0, 2.0);
            c.line(&[(8.0, 21.0), (16.0, 21.0)]);
            c.line(&[(12.0, 17.0), (12.0, 21.0)]);
        }
        Icon::Sliders => {
            // <path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>
            c.line(&[(4.0, 21.0), (4.0, 14.0)]);
            c.line(&[(4.0, 10.0), (4.0, 3.0)]);
            c.line(&[(12.0, 21.0), (12.0, 12.0)]);
            c.line(&[(12.0, 8.0), (12.0, 3.0)]);
            c.line(&[(20.0, 21.0), (20.0, 16.0)]);
            c.line(&[(20.0, 12.0), (20.0, 3.0)]);
            c.line(&[(1.5, 14.0), (6.5, 14.0)]);
            c.line(&[(9.5, 8.0), (14.5, 8.0)]);
            c.line(&[(17.5, 16.0), (22.5, 16.0)]);
        }
        Icon::Link => {
            // Exact Lucide link: two interlocking tilted U-hooks
            // Hook 1: M10 13 a5 5 0 0 0 7.54.54 l3-3 a5 5 0 0 0-7.07-7.07 l-1.72 1.71
            let mut h1 = Vec::new();
            // Center of top-right arc is (17, 7), radius 5, from -135 deg to +45 deg
            let s1 = (-135.0_f32).to_radians();
            h1.push((17.0 + 5.0 * s1.cos() - 1.72, 7.0 + 5.0 * s1.sin() + 1.72));
            for i in 0..=12 {
                let a = (-135.0 + 180.0 * (i as f32 / 12.0)).to_radians();
                h1.push((17.0 + 5.0 * a.cos(), 7.0 + 5.0 * a.sin()));
            }
            // Straight segment (-3, +3) to center (14, 10) arc from +45 deg to +140 deg
            for i in 0..=8 {
                let a = (45.0 + 98.0 * (i as f32 / 8.0)).to_radians();
                h1.push((14.0 + 5.0 * a.cos(), 10.0 + 5.0 * a.sin()));
            }
            c.line(&h1);

            let mut h2 = Vec::new();
            for p in &h1 {
                h2.push((24.0 - p.0, 24.0 - p.1));
            }
            c.line(&h2);
        }
        Icon::Bolt => {
            // <path d="M13 2 3 14h9l-1 8 10-12h-9l1-8z"/>
            c.closed(&[
                (13.0, 2.0),
                (3.0, 14.0),
                (12.0, 14.0),
                (11.0, 22.0),
                (21.0, 10.0),
                (12.0, 10.0),
            ]);
        }
        Icon::Eye | Icon::EyeOff => {
            // <path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>
            let mut ring = vec![(2.0, 12.0)];
            cubic(&mut ring, (2.0, 12.0), (5.5, 5.0), (18.5, 5.0), (22.0, 12.0), 18);
            cubic(&mut ring, (22.0, 12.0), (18.5, 19.0), (5.5, 19.0), (2.0, 12.0), 18);
            c.closed(&ring);
            c.circle(12.0, 12.0, 3.0);
            if icon == Icon::EyeOff {
                c.line(&[(3.0, 3.0), (21.0, 21.0)]);
            }
        }
        Icon::Copy => {
            // <rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>
            c.rrect(9.0, 9.0, 13.0, 13.0, 2.0);
            let mut back = vec![(5.0, 15.0), (4.0, 15.0)];
            for i in 1..=5 {
                let a = PI * 0.5 + (PI * 0.5) * (i as f32 / 5.0);
                back.push((4.0 + 2.0 * a.cos(), 13.0 + 2.0 * a.sin()));
            }
            back.push((2.0, 4.0));
            for i in 1..=5 {
                let a = PI + (PI * 0.5) * (i as f32 / 5.0);
                back.push((4.0 + 2.0 * a.cos(), 4.0 + 2.0 * a.sin()));
            }
            back.push((13.0, 2.0));
            for i in 1..=5 {
                let a = -PI * 0.5 + (PI * 0.5) * (i as f32 / 5.0);
                back.push((13.0 + 2.0 * a.cos(), 4.0 + 2.0 * a.sin()));
            }
            back.push((15.0, 5.0));
            c.line(&back);
        }
        Icon::Pulse => {
            // <path d="M22 12h-4l-3 9L9 3l-3 9H2"/>
            c.line(&[
                (22.0, 12.0),
                (18.0, 12.0),
                (15.0, 21.0),
                (9.0, 3.0),
                (6.0, 12.0),
                (2.0, 12.0),
            ]);
        }
        Icon::Shield | Icon::ShieldCheck => {
            // <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>
            let mut s = vec![(12.0, 22.0)];
            cubic(&mut s, (12.0, 22.0), (16.0, 20.0), (20.0, 16.5), (20.0, 12.0), 14);
            s.push((20.0, 5.0));
            s.push((12.0, 2.0));
            s.push((4.0, 5.0));
            s.push((4.0, 12.0));
            cubic(&mut s, (4.0, 12.0), (4.0, 16.5), (8.0, 20.0), (12.0, 22.0), 14);
            c.closed(&s);
            if icon == Icon::ShieldCheck {
                c.line(&[(9.0, 12.0), (11.0, 14.0), (15.0, 10.0)]);
            }
        }
        Icon::Network => {
            // <rect x="16" y="16" width="6" height="6" rx="1"/><rect x="2" y="16" width="6" height="6" rx="1"/><rect x="9" y="2" width="6" height="6" rx="1"/><path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3M12 12V8"/>
            c.rrect(16.0, 16.0, 6.0, 6.0, 1.0);
            c.rrect(2.0, 16.0, 6.0, 6.0, 1.0);
            c.rrect(9.0, 2.0, 6.0, 6.0, 1.0);
            c.line(&[
                (5.0, 16.0),
                (5.0, 13.0),
                (6.0, 12.0),
                (18.0, 12.0),
                (19.0, 13.0),
                (19.0, 16.0),
            ]);
            c.line(&[(12.0, 12.0), (12.0, 8.0)]);
        }
        Icon::Globe => {
            // <circle cx="12" cy="12" r="10"/><path d="M2 12h20M12 2a15.3 15.3 0 0 1 4 10..."/>
            c.circle(12.0, 12.0, 10.0);
            c.line(&[(2.0, 12.0), (22.0, 12.0)]);
            let mut m1 = vec![(12.0, 2.0)];
            cubic(&mut m1, (12.0, 2.0), (17.2, 6.8), (17.2, 17.2), (12.0, 22.0), 16);
            cubic(&mut m1, (12.0, 22.0), (6.8, 17.2), (6.8, 6.8), (12.0, 2.0), 16);
            c.closed(&m1);
        }
        Icon::Key => {
            // <circle cx="7.5" cy="15.5" r="5.5"/><path d="m21 2-9.6 9.6M15.5 7.5l3 3L22 7l-3-3"/>
            c.circle(7.5, 15.5, 5.5);
            c.line(&[(21.0, 2.0), (11.4, 11.6)]);
            c.line(&[(15.5, 7.5), (18.5, 10.5), (22.0, 7.0), (19.0, 4.0)]);
        }
        Icon::Power => {
            // <path d="M18.36 6.64a9 9 0 1 1-12.73 0M12 2v10"/>
            c.arc(12.0, 13.0, 9.0, -45.0, 225.0);
            c.line(&[(12.0, 2.0), (12.0, 12.0)]);
        }
        Icon::Check => {
            // <path d="M20 6 9 17l-5-5"/>
            c.line(&[(20.0, 6.0), (9.0, 17.0), (4.0, 12.0)]);
        }
        Icon::Close => {
            // <path d="M18 6 6 18M6 6l12 12"/>
            c.line(&[(18.0, 6.0), (6.0, 18.0)]);
            c.line(&[(6.0, 6.0), (18.0, 18.0)]);
        }
        Icon::Sun => {
            // <circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2..."/>
            c.circle(12.0, 12.0, 4.0);
            for i in 0..8 {
                let a = (i as f32) * (TAU / 8.0);
                let (cs, sn) = (a.cos(), a.sin());
                c.line(&[
                    (12.0 + 7.2 * cs, 12.0 + 7.2 * sn),
                    (12.0 + 9.8 * cs, 12.0 + 9.8 * sn),
                ]);
            }
        }
        Icon::Moon => {
            // Exact W3C SVG path: <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9z"/>
            // 1) Inner concave arc from (12,3) to (21,12): chord midpoint (16.5, 7.5), r = 4.5*sqrt(2), angle 225° -> 45°
            let mut pts = Vec::with_capacity(42);
            let r_in = 4.5 * std::f32::consts::SQRT_2;
            for i in 0..=18 {
                let deg = 225.0 - 180.0 * (i as f32 / 18.0);
                let a = deg.to_radians();
                pts.push((16.5 + r_in * a.cos(), 7.5 + r_in * a.sin()));
            }
            // 2) Outer convex arc from (21,12) back to (12,3): center (12, 12), r = 9, angle 0° -> 270°
            for i in 1..22 {
                let deg = 270.0 * (i as f32 / 22.0);
                let a = deg.to_radians();
                pts.push((12.0 + 9.0 * a.cos(), 12.0 + 9.0 * a.sin()));
            }
            c.closed(&pts);
        }
        Icon::AutoTheme => {
            // <circle cx="12" cy="12" r="9"/><path d="M12 3v18"/><path d="M12 3a9 9 0 0 1 0 18z" fill="currentColor"/>
            c.circle(12.0, 12.0, 9.0);
            c.line(&[(12.0, 3.0), (12.0, 21.0)]);
            let mut half = vec![(12.0, 3.0)];
            for i in 0..=20 {
                let a = -PI * 0.5 + PI * (i as f32 / 20.0);
                half.push((12.0 + 9.0 * a.cos(), 12.0 + 9.0 * a.sin()));
            }
            half.push((12.0, 21.0));
            c.fill_poly(half);
        }
        Icon::Search => {
            // <circle cx="11" cy="11" r="7"/><path d="m21 21-4.3-4.3"/>
            c.circle(11.0, 11.0, 7.0);
            c.line(&[(21.0, 21.0), (16.2, 16.2)]);
        }
        Icon::Plus => {
            c.line(&[(12.0, 5.0), (12.0, 19.0)]);
            c.line(&[(5.0, 12.0), (19.0, 12.0)]);
        }
        Icon::Fit | Icon::Fullscreen => {
            // <path d="M8 3H5a2 2 0 0 0-2 2v3M21 8V5a2 2 0 0 0-2-2h-3M3 16v3a2 2 0 0 0 2 2h3M16 21h3a2 2 0 0 0 2-2v-3"/>
            c.line(&[(8.0, 3.0), (4.5, 3.0), (3.0, 4.5), (3.0, 8.0)]);
            c.line(&[(21.0, 8.0), (21.0, 4.5), (19.5, 3.0), (16.0, 3.0)]);
            c.line(&[(3.0, 16.0), (3.0, 19.5), (4.5, 21.0), (8.0, 21.0)]);
            c.line(&[(16.0, 21.0), (19.5, 21.0), (21.0, 19.5), (21.0, 16.0)]);
        }
        Icon::ExitFullscreen => {
            c.line(&[(8.5, 3.0), (8.5, 8.5), (3.0, 8.5)]);
            c.line(&[(21.0, 8.5), (15.5, 8.5), (15.5, 3.0)]);
            c.line(&[(15.5, 21.0), (15.5, 15.5), (21.0, 15.5)]);
            c.line(&[(3.0, 15.5), (8.5, 15.5), (8.5, 21.0)]);
        }
        Icon::OneToOne => {
            c.rrect(2.5, 4.5, 19.0, 15.0, 2.4);
            c.line_w(&[(7.0, 10.0), (8.6, 8.8), (8.6, 15.2)], 1.6);
            c.dot(12.0, 10.3, 1.0);
            c.dot(12.0, 13.8, 1.0);
            c.line_w(&[(14.6, 10.0), (16.2, 8.8), (16.2, 15.2)], 1.6);
        }
        Icon::Pan => {
            c.line(&[(12.0, 2.5), (12.0, 21.5)]);
            c.line(&[(2.5, 12.0), (21.5, 12.0)]);
            c.line(&[(9.0, 5.5), (12.0, 2.5), (15.0, 5.5)]);
            c.line(&[(9.0, 18.5), (12.0, 21.5), (15.0, 18.5)]);
            c.line(&[(5.5, 9.0), (2.5, 12.0), (5.5, 15.0)]);
            c.line(&[(18.5, 9.0), (21.5, 12.0), (18.5, 15.0)]);
        }
        Icon::Mouse => {
            // <path d="m4 4 7 17 2.5-7.5L21 11z"/>
            c.closed(&[(4.0, 4.0), (11.0, 21.0), (13.5, 13.5), (21.0, 11.0)]);
        }
        Icon::Keyboard => {
            // <rect x="2" y="6" width="20" height="12" rx="2"/><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10"/>
            c.rrect(2.0, 6.0, 20.0, 12.0, 2.0);
            for x in [6.0, 10.0, 14.0, 18.0] {
                c.dot(x, 10.0, 1.05);
            }
            c.line(&[(7.0, 14.0), (17.0, 14.0)]);
        }
        Icon::Lock => {
            // <rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>
            c.rrect(4.0, 11.0, 16.0, 10.0, 2.0);
            c.line(&[(8.0, 11.0), (8.0, 7.0)]);
            c.arc(12.0, 7.0, 4.0, 180.0, 360.0);
            c.line(&[(16.0, 7.0), (16.0, 11.0)]);
        }
        Icon::Pin => {
            // <path d="M12 17v5M8 3h8l-1 7 3 4H6l3-4z"/>
            c.line(&[(12.0, 14.0), (12.0, 21.5)]);
            c.closed(&[
                (8.0, 3.0),
                (16.0, 3.0),
                (15.0, 10.0),
                (18.0, 14.0),
                (6.0, 14.0),
                (9.0, 10.0),
            ]);
        }
        Icon::Grip => {
            // <circle cx="9" cy="6" r="1"/>... (radius 1.45 filled for crispness at 14px)
            for y in [6.0, 12.0, 18.0] {
                c.dot(9.0, y, 1.45);
                c.dot(15.0, y, 1.45);
            }
        }
        Icon::ChevronDown => c.line(&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)]),
        Icon::ChevronUp => c.line(&[(18.0, 15.0), (12.0, 9.0), (6.0, 15.0)]),
        Icon::ChevronRight => c.line(&[(9.0, 18.0), (15.0, 12.0), (9.0, 6.0)]),
        Icon::Windows => {
            // Exact P.win from ui_preview.html:
            // M3 5.5 10.5 4.5v7H3z M12 4.3 21 3v8.5h-9z M3 12.5h7.5v7L3 18.5z M12 12.5h9V21l-9-1.3z
            c.fill_rings(vec![
                vec![(3.0, 5.5), (10.5, 4.5), (10.5, 11.4), (3.0, 11.4)],
                vec![(12.1, 4.3), (21.0, 3.0), (21.0, 11.4), (12.1, 11.4)],
                vec![(3.0, 12.6), (10.5, 12.6), (10.5, 19.5), (3.0, 18.5)],
                vec![(12.1, 12.6), (21.0, 12.6), (21.0, 21.0), (12.1, 19.7)],
            ]);
        }
        Icon::Apple => {
            // Exact P.apple from ui_preview.html!
            let mut body = vec![(16.4, 12.6)];
            cubic(&mut body, (16.4, 12.6), (16.4, 10.3), (18.3, 9.2), (18.4, 9.1), 10);
            cubic(&mut body, (18.4, 9.1), (17.3, 7.5), (15.6, 7.3), (15.0, 7.3), 10);
            cubic(&mut body, (15.0, 7.3), (13.6, 7.2), (12.2, 8.2), (11.5, 8.2), 10);
            cubic(&mut body, (11.5, 8.2), (10.8, 8.2), (9.7, 7.3), (8.5, 7.4), 10);
            cubic(&mut body, (8.5, 7.4), (6.9, 7.4), (5.5, 8.3), (4.7, 9.7), 10);
            cubic(&mut body, (4.7, 9.7), (3.1, 12.5), (4.3, 16.6), (5.8, 18.8), 14);
            cubic(&mut body, (5.8, 18.8), (6.6, 19.9), (7.5, 21.1), (8.6, 21.0), 10);
            cubic(&mut body, (8.6, 21.0), (9.7, 21.0), (10.2, 20.3), (11.5, 20.3), 10);
            cubic(&mut body, (11.5, 20.3), (12.8, 20.3), (13.2, 21.0), (14.4, 21.0), 10);
            cubic(&mut body, (14.4, 21.0), (15.6, 21.0), (16.4, 19.9), (17.1, 18.8), 10);
            cubic(&mut body, (17.1, 18.8), (18.0, 17.6), (18.3, 16.4), (18.3, 16.3), 10);
            cubic(&mut body, (18.3, 16.3), (18.2, 16.3), (16.4, 15.4), (16.4, 12.6), 12);

            let mut leaf = vec![(14.2, 5.8)];
            cubic(&mut leaf, (14.2, 5.8), (14.8, 5.0), (15.2, 4.0), (15.1, 3.0), 10);
            cubic(&mut leaf, (15.1, 3.0), (14.2, 3.0), (13.1, 3.6), (12.5, 4.4), 10);
            cubic(&mut leaf, (12.5, 4.4), (11.9, 5.1), (11.4, 6.1), (11.6, 7.1), 10);
            cubic(&mut leaf, (11.6, 7.1), (12.6, 7.2), (13.6, 6.6), (14.2, 5.8), 10);

            c.fill_rings(vec![body, leaf]);
        }
        Icon::Linux => {
            // Exact P.linux from ui_preview.html: <path d="m4 17 6-6-6-6M12 19h8"/>
            c.line(&[(4.0, 17.0), (10.0, 11.0), (4.0, 5.0)]);
            c.line(&[(12.0, 19.0), (20.0, 19.0)]);
        }
        Icon::Alert => {
            // <circle cx="12" cy="12" r="10"/><path d="M12 8v4M12 16h.01"/>
            c.circle(12.0, 12.0, 10.0);
            c.line(&[(12.0, 8.0), (12.0, 12.2)]);
            c.dot(12.0, 16.0, 1.1);
        }
        Icon::Info => {
            c.circle(12.0, 12.0, 10.0);
            c.line(&[(12.0, 11.5), (12.0, 16.5)]);
            c.dot(12.0, 8.0, 1.1);
        }
        Icon::Clock => {
            c.circle(12.0, 12.0, 10.0);
            c.line(&[(12.0, 6.5), (12.0, 12.0), (15.8, 14.2)]);
        }
        Icon::Refresh => {
            // <path d="M3 12a9 9 0 0 1 15-6.7L21 8M21 3v5h-5M21 12a9 9 0 0 1-15 6.7L3 16M3 21v-5h5"/>
            c.arc(12.0, 12.0, 9.0, 180.0, 318.0);
            c.line(&[(18.7, 6.0), (21.0, 8.0)]);
            c.line(&[(21.0, 3.0), (21.0, 8.0), (16.0, 8.0)]);
            c.arc(12.0, 12.0, 9.0, 0.0, 138.0);
            c.line(&[(5.3, 18.0), (3.0, 16.0)]);
            c.line(&[(3.0, 21.0), (3.0, 16.0), (8.0, 16.0)]);
        }
        Icon::Gear => {
            let teeth = 8;
            let mut v = Vec::with_capacity(teeth * 4);
            for i in 0..teeth {
                let base = i as f32 / teeth as f32 * TAU;
                let step = TAU / teeth as f32;
                for (da, r) in [(-0.17, 9.6), (0.17, 9.6), (0.30, 7.3), (step - 0.30, 7.3)] {
                    let a = base + da;
                    v.push((12.0 + r * a.cos(), 12.0 + r * a.sin()));
                }
            }
            c.closed(&v);
            c.circle(12.0, 12.0, 3.0);
        }
        Icon::VolumeOn => {
            // 扬声器轮廓 + 两道声波弧
            c.closed(&[
                (3.0, 9.2),
                (7.2, 9.2),
                (11.6, 5.2),
                (11.6, 18.8),
                (7.2, 14.8),
                (3.0, 14.8),
            ]);
            c.arc(12.5, 12.0, 4.2, -45.0, 45.0);
            c.arc(12.5, 12.0, 7.8, -48.0, 48.0);
        }
        Icon::VolumeOff => {
            c.closed(&[
                (3.0, 9.2),
                (7.2, 9.2),
                (11.6, 5.2),
                (11.6, 18.8),
                (7.2, 14.8),
                (3.0, 14.8),
            ]);
            c.line(&[(15.5, 9.0), (21.0, 15.0)]);
            c.line(&[(21.0, 9.0), (15.5, 15.0)]);
        }
        Icon::MicOn => {
            // 胶囊话筒 + U 形底座 + 支架
            c.rrect(9.0, 3.0, 15.0, 13.0, 3.0);
            c.arc(12.0, 10.5, 6.2, 10.0, 170.0);
            c.line(&[(12.0, 16.7), (12.0, 21.0)]);
            c.line(&[(8.2, 21.0), (15.8, 21.0)]);
        }
        Icon::MicOff => {
            c.rrect(9.0, 3.0, 15.0, 13.0, 3.0);
            c.arc(12.0, 10.5, 6.2, 15.0, 165.0);
            c.line(&[(12.0, 16.7), (12.0, 21.0)]);
            c.line(&[(8.2, 21.0), (15.8, 21.0)]);
            c.line(&[(3.5, 3.5), (20.5, 20.5)]);
        }
    }
    c
}

fn build_icon_atlas() -> ColorImage {
    let w = ATLAS_COLS * CELL_PX;
    let h = ATLAS_ROWS * CELL_PX;
    let mut pixels = vec![Color32::TRANSPARENT; w * h];

    // 4×4 超采样（16 子采样点/纹素）生成极致平滑边缘的白色预乘/非预乘 Alpha 图集
    const SS: usize = 4;
    let inv_ss = 1.0 / (SS as f32);
    let scale = 24.0 / (INNER_PX as f32);

    for icon in Icon::ALL {
        let idx = icon as usize;
        let col = idx % ATLAS_COLS;
        let row = idx / ATLAS_COLS;
        let canvas = build_icon_canvas(icon);
        let ox = col * CELL_PX + PAD_PX;
        let oy = row * CELL_PX + PAD_PX;

        for py in 0..INNER_PX {
            for px in 0..INNER_PX {
                let mut hits = 0u32;
                for sy in 0..SS {
                    let y24 = ((py as f32) + ((sy as f32) + 0.5) * inv_ss) * scale;
                    for sx in 0..SS {
                        let x24 = ((px as f32) + ((sx as f32) + 0.5) * inv_ss) * scale;
                        if hit_canvas(&canvas, x24, y24) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let a = ((hits * 255 + (SS * SS / 2) as u32) / (SS * SS) as u32).min(255) as u8;
                    pixels[(oy + py) * w + (ox + px)] =
                        Color32::from_rgba_unmultiplied(255, 255, 255, a);
                }
            }
        }
    }

    ColorImage {
        size: [w, h],
        pixels,
    }
}

#[inline]
fn snap_square_rect(center: Pos2, size: f32, ppp: f32) -> (Rect, f32) {
    let phys_sz = (size * ppp).round().max(1.0);
    let logical_sz = phys_sz / ppp;
    let min_x = ((center.x - logical_sz * 0.5) * ppp).round() / ppp;
    let min_y = ((center.y - logical_sz * 0.5) * ppp).round() / ppp;
    (
        Rect::from_min_size(pos2(min_x, min_y), Vec2::splat(logical_sz)),
        phys_sz,
    )
}

/// 在 `rect`（取内切正方形并对齐物理像素网格）内绘制多级预过滤抗锯齿矢量图标
pub fn paint(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let size = rect.width().min(rect.height());
    if size <= 0.5 {
        return;
    }
    let ppp = p.ctx().pixels_per_point().max(1.0);
    let (dst, phys_px) = snap_square_rect(rect.center(), size, ppp);
    let tex = ensure_textures(p.ctx());
    let atlas = if phys_px <= 16.0 {
        &tex.atlas_16
    } else if phys_px <= 32.0 {
        &tex.atlas_32
    } else {
        &tex.atlas_64
    };

    let idx = icon as usize;
    let col = (idx % ATLAS_COLS) as f32;
    let row = (idx / ATLAS_COLS) as f32;
    let aw = (ATLAS_COLS * CELL_PX) as f32;
    let ah = (ATLAS_ROWS * CELL_PX) as f32;

    let u0 = (col * CELL_PX as f32 + PAD_PX as f32) / aw;
    let v0 = (row * CELL_PX as f32 + PAD_PX as f32) / ah;
    let u1 = (col * CELL_PX as f32 + (PAD_PX + INNER_PX) as f32) / aw;
    let v1 = (row * CELL_PX as f32 + (PAD_PX + INNER_PX) as f32) / ah;

    p.image(
        atlas.id(),
        dst,
        Rect::from_min_max(pos2(u0, v0), pos2(u1, v1)),
        color,
    );
}

/// 品牌 Logo（澄屏 Lucidesk · Twin Panes）：自动按物理像素尺寸选取预过滤级联纹理并对齐物理像素网格
pub fn paint_logo(p: &Painter, rect: Rect) {
    let size = rect.width().min(rect.height());
    if size <= 0.5 {
        return;
    }
    let ppp = p.ctx().pixels_per_point().max(1.0);
    let (dst, phys_px) = snap_square_rect(rect.center(), size, ppp);
    let tex = ensure_textures(p.ctx());
    let handle = if phys_px <= 36.0 {
        &tex.logo_32
    } else if phys_px <= 72.0 {
        &tex.logo_64
    } else {
        &tex.logo_128
    };
    p.image(
        handle.id(),
        dst,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
}

/// 支持四角独立圆角的渐变填充（凸多边形扇形三角化，逐顶点着色）
pub fn rrect_gradient_corners(
    p: &Painter,
    rect: Rect,
    rounding: Rounding,
    color_at: impl Fn(Pos2) -> Color32,
) {
    let max_r = rect.width().min(rect.height()) * 0.5;
    let ne = rounding.ne.clamp(0.0, max_r);
    let se = rounding.se.clamp(0.0, max_r);
    let sw = rounding.sw.clamp(0.0, max_r);
    let nw = rounding.nw.clamp(0.0, max_r);

    let corners = [
        (pos2(rect.right() - ne, rect.top() + ne), ne, -PI * 0.5),
        (pos2(rect.right() - se, rect.bottom() - se), se, 0.0),
        (pos2(rect.left() + sw, rect.bottom() - sw), sw, PI * 0.5),
        (pos2(rect.left() + nw, rect.top() + nw), nw, PI),
    ];

    let mut mesh = Mesh::default();
    let c = rect.center();
    mesh.colored_vertex(c, color_at(c));
    const SEG: usize = 8;
    for (center, r, start) in corners {
        if r <= 0.01 {
            mesh.colored_vertex(center, color_at(center));
        } else {
            for i in 0..=SEG {
                let a = start + (PI * 0.5) * i as f32 / SEG as f32;
                let pt = pos2(center.x + r * a.cos(), center.y + r * a.sin());
                mesh.colored_vertex(pt, color_at(pt));
            }
        }
    }
    let n = mesh.vertices.len() as u32;
    for i in 1..n {
        let j = if i + 1 < n { i + 1 } else { 1 };
        mesh.add_triangle(0, i, j);
    }
    p.add(Shape::mesh(mesh));
}

/// 等圆角矩形渐变填充
pub fn rrect_gradient(p: &Painter, rect: Rect, radius: f32, color_at: impl Fn(Pos2) -> Color32) {
    rrect_gradient_corners(p, rect, Rounding::same(radius), color_at);
}

/// P2P 信号强度柱（严格匹配 ui_preview.html `.sig`：4 根 3px 宽圆角竖条，高度 4/6/8/10px，对齐物理像素）
pub fn signal_bars(p: &Painter, rect: Rect, level: u8, color: Color32, dim: Color32) {
    let ppp = p.ctx().pixels_per_point().max(1.0);
    let snap = |v: f32| (v * ppp).round() / ppp;
    let heights = [0.40_f32, 0.60, 0.80, 1.00];
    let n = 4;
    let gap = 2.0_f32.min(rect.width() * 0.14);
    let bw = ((rect.width() - gap * (n as f32 - 1.0)) / n as f32).max(2.0);
    let bottom = snap(rect.bottom());
    for (i, &hf) in heights.iter().enumerate() {
        let h = snap(rect.height() * hf).max(1.0 / ppp);
        let x0 = snap(rect.left() + i as f32 * (bw + gap));
        let x1 = snap(x0 + bw).max(x0 + 1.0 / ppp);
        let r = Rect::from_min_max(pos2(x0, bottom - h), pos2(x1, bottom));
        let c = if (i as u8) < level { color } else { dim };
        p.rect_filled(r, Rounding::same(1.0), c);
    }
}

/// 根据 RTT 估算信号格数
pub fn rtt_level(rtt_ms: Option<f64>) -> u8 {
    match rtt_ms {
        Some(r) if r < 15.0 => 4,
        Some(r) if r < 45.0 => 3,
        Some(r) if r < 100.0 => 2,
        Some(_) => 1,
        None => 3,
    }
}

//! 纯矢量图标（egui::Painter 绘制，24 网格坐标系，约 1.5px 描边）
//!
//! 全部图标以几何路径实时绘制，任何平台 / 字体下都清晰锐利，绝不依赖 emoji 或缺字方框。

use egui::{epaint::Mesh, pos2, Color32, Painter, Pos2, Rect, Rounding, Shape, Stroke, Vec2};
use std::f32::consts::{PI, TAU};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Monitor,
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
}

/// 24 网格画笔
struct Pen<'a> {
    p: &'a Painter,
    o: Pos2,
    s: f32,
    color: Color32,
    stroke: Stroke,
}

impl<'a> Pen<'a> {
    fn new(p: &'a Painter, rect: Rect, color: Color32) -> Self {
        let size = rect.width().min(rect.height());
        let o = rect.center() - Vec2::splat(size * 0.5);
        let s = size / 24.0;
        let sw = (1.5 * (size / 16.0)).clamp(1.15, 2.2);
        Self {
            p,
            o,
            s,
            color,
            stroke: Stroke::new(sw, color),
        }
    }

    fn pt(&self, x: f32, y: f32) -> Pos2 {
        self.o + Vec2::new(x, y) * self.s
    }

    fn pts(&self, v: &[(f32, f32)]) -> Vec<Pos2> {
        v.iter().map(|&(x, y)| self.pt(x, y)).collect()
    }

    fn line(&self, v: &[(f32, f32)]) {
        if v.len() == 2 {
            self.p
                .line_segment([self.pt(v[0].0, v[0].1), self.pt(v[1].0, v[1].1)], self.stroke);
        } else {
            self.p.add(Shape::line(self.pts(v), self.stroke));
        }
    }

    fn closed(&self, v: &[(f32, f32)]) {
        self.p.add(Shape::closed_line(self.pts(v), self.stroke));
    }

    fn fill(&self, v: &[(f32, f32)]) {
        self.p
            .add(Shape::convex_polygon(self.pts(v), self.color, Stroke::NONE));
    }

    fn fill_color(&self, v: &[(f32, f32)], c: Color32) {
        self.p.add(Shape::convex_polygon(self.pts(v), c, Stroke::NONE));
    }

    fn circle(&self, x: f32, y: f32, r: f32) {
        self.p.circle_stroke(self.pt(x, y), r * self.s, self.stroke);
    }

    fn dot(&self, x: f32, y: f32, r: f32) {
        self.p.circle_filled(self.pt(x, y), r * self.s, self.color);
    }

    fn rrect(&self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) {
        self.p.rect_stroke(
            Rect::from_min_max(self.pt(x0, y0), self.pt(x1, y1)),
            Rounding::same(r * self.s),
            self.stroke,
        );
    }

    fn rrect_fill(&self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, c: Color32) {
        self.p.rect_filled(
            Rect::from_min_max(self.pt(x0, y0), self.pt(x1, y1)),
            Rounding::same(r * self.s),
            c,
        );
    }

    /// 角度制圆弧（0° 指向正右，顺时针为正，因屏幕 y 轴向下）
    fn arc(&self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32) {
        let n = (((a1 - a0).abs() / 12.0).ceil() as usize).max(4);
        let pts: Vec<Pos2> = (0..=n)
            .map(|i| {
                let a = (a0 + (a1 - a0) * i as f32 / n as f32).to_radians();
                self.pt(cx + r * a.cos(), cy + r * a.sin())
            })
            .collect();
        self.p.add(Shape::line(pts, self.stroke));
    }

    fn ellipse_pts(&self, cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<(f32, f32)> {
        (0..32)
            .map(|i| {
                let a = i as f32 / 32.0 * TAU;
                (cx + rx * a.cos(), cy + ry * a.sin())
            })
            .collect()
    }
}

/// 在 `rect`（取内切正方形）内绘制图标
pub fn paint(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let g = Pen::new(p, rect, color);
    match icon {
        Icon::Monitor => {
            g.rrect(2.5, 3.5, 21.5, 16.5, 2.2);
            g.line(&[(12.0, 16.5), (12.0, 20.0)]);
            g.line(&[(7.5, 20.5), (16.5, 20.5)]);
        }
        Icon::Windows => {
            let r = 0.8;
            g.rrect_fill(3.0, 3.0, 11.2, 11.2, r, color);
            g.rrect_fill(12.8, 3.0, 21.0, 11.2, r, color);
            g.rrect_fill(3.0, 12.8, 11.2, 21.0, r, color);
            g.rrect_fill(12.8, 12.8, 21.0, 21.0, r, color);
        }
        Icon::Apple => {
            // 由两侧圆 + 下部椭圆拼合成苹果轮廓，再叠加叶片
            g.p.circle_filled(g.pt(8.9, 13.0), 5.4 * g.s, color);
            g.p.circle_filled(g.pt(15.1, 13.0), 5.4 * g.s, color);
            g.fill(&g.ellipse_pts(12.0, 16.0, 6.6, 5.6));
            g.fill(&[(10.4, 18.0), (13.6, 18.0), (14.2, 21.4), (9.8, 21.4)]);
            // 叶片（倾斜椭圆）
            let leaf: Vec<(f32, f32)> = (0..20)
                .map(|i| {
                    let a = i as f32 / 20.0 * TAU;
                    let (x, y) = (1.0 * a.cos(), 2.6 * a.sin());
                    let rot = 0.65_f32;
                    (
                        13.6 + x * rot.cos() - y * rot.sin(),
                        4.6 + x * rot.sin() + y * rot.cos(),
                    )
                })
                .collect();
            g.fill(&leaf);
        }
        Icon::Linux => {
            // 极简企鹅：实心头部 + 描边身体 + 腹部 + 双脚
            g.p.circle_filled(g.pt(12.0, 6.8), 4.3 * g.s, color);
            let body = g.ellipse_pts(12.0, 15.4, 6.2, 6.4);
            g.fill_color(&body, color.gamma_multiply(0.28));
            g.closed(&body);
            g.fill(&g.ellipse_pts(8.4, 21.3, 2.7, 1.3));
            g.fill(&g.ellipse_pts(15.6, 21.3, 2.7, 1.3));
        }
        Icon::Shield | Icon::ShieldCheck => {
            g.closed(&[
                (12.0, 2.5),
                (19.8, 5.4),
                (19.8, 11.0),
                (18.9, 14.6),
                (16.3, 18.0),
                (12.0, 21.5),
                (7.7, 18.0),
                (5.1, 14.6),
                (4.2, 11.0),
                (4.2, 5.4),
            ]);
            if icon == Icon::ShieldCheck {
                g.line(&[(8.6, 12.0), (11.0, 14.4), (15.6, 9.6)]);
            }
        }
        Icon::Lock => {
            g.rrect(4.5, 10.5, 19.5, 21.0, 2.4);
            g.line(&[(8.0, 10.5), (8.0, 7.5)]);
            g.line(&[(16.0, 10.5), (16.0, 7.5)]);
            g.arc(12.0, 7.5, 4.0, 180.0, 360.0);
            g.dot(12.0, 15.6, 1.5);
        }
        Icon::Bolt => {
            g.fill(&[(13.0, 2.0), (4.0, 14.0), (11.0, 14.0), (13.0, 10.0)]);
            g.fill(&[(11.0, 14.0), (10.0, 22.0), (20.0, 10.0), (13.0, 10.0)]);
        }
        Icon::Network => {
            g.line(&[(12.0, 7.5), (6.4, 16.3)]);
            g.line(&[(12.0, 7.5), (17.6, 16.3)]);
            g.line(&[(7.8, 18.5), (16.2, 18.5)]);
            g.circle(12.0, 5.2, 2.6);
            g.circle(5.2, 18.5, 2.6);
            g.circle(18.8, 18.5, 2.6);
        }
        Icon::Gear => {
            let teeth = 8;
            let mut v = Vec::with_capacity(teeth * 4);
            for i in 0..teeth {
                let base = i as f32 / teeth as f32 * TAU;
                let step = TAU / teeth as f32;
                for (da, r) in [
                    (-0.17, 9.6),
                    (0.17, 9.6),
                    (0.30, 7.3),
                    (step - 0.30, 7.3),
                ] {
                    let a = base + da;
                    v.push((12.0 + r * a.cos(), 12.0 + r * a.sin()));
                }
            }
            g.closed(&v);
            g.circle(12.0, 12.0, 3.0);
        }
        Icon::Fullscreen => {
            g.line(&[(3.0, 8.5), (3.0, 3.0), (8.5, 3.0)]);
            g.line(&[(15.5, 3.0), (21.0, 3.0), (21.0, 8.5)]);
            g.line(&[(21.0, 15.5), (21.0, 21.0), (15.5, 21.0)]);
            g.line(&[(8.5, 21.0), (3.0, 21.0), (3.0, 15.5)]);
        }
        Icon::ExitFullscreen => {
            g.line(&[(8.5, 3.0), (8.5, 8.5), (3.0, 8.5)]);
            g.line(&[(21.0, 8.5), (15.5, 8.5), (15.5, 3.0)]);
            g.line(&[(15.5, 21.0), (15.5, 15.5), (21.0, 15.5)]);
            g.line(&[(3.0, 15.5), (8.5, 15.5), (8.5, 21.0)]);
        }
        Icon::OneToOne => {
            g.rrect(2.5, 4.5, 21.5, 19.5, 2.6);
            g.line(&[(7.0, 10.0), (8.8, 8.8), (8.8, 15.4)]);
            g.dot(12.0, 10.6, 1.15);
            g.dot(12.0, 14.0, 1.15);
            g.line(&[(14.6, 10.0), (16.4, 8.8), (16.4, 15.4)]);
        }
        Icon::Fit => {
            g.rrect(2.5, 4.5, 21.5, 19.5, 2.6);
            g.rrect_fill(7.0, 8.8, 17.0, 15.2, 1.2, color.gamma_multiply(0.45));
            g.line(&[(5.5, 9.5), (5.5, 7.5), (7.5, 7.5)]);
            g.line(&[(16.5, 16.5), (18.5, 16.5), (18.5, 14.5)]);
        }
        Icon::Pan => {
            g.line(&[(12.0, 2.5), (12.0, 21.5)]);
            g.line(&[(2.5, 12.0), (21.5, 12.0)]);
            g.line(&[(9.0, 5.5), (12.0, 2.5), (15.0, 5.5)]);
            g.line(&[(9.0, 18.5), (12.0, 21.5), (15.0, 18.5)]);
            g.line(&[(5.5, 9.0), (2.5, 12.0), (5.5, 15.0)]);
            g.line(&[(18.5, 9.0), (21.5, 12.0), (18.5, 15.0)]);
        }
        Icon::Eye | Icon::EyeOff => {
            let mut v = Vec::new();
            for i in 0..=16 {
                let t = i as f32 / 16.0;
                v.push((2.0 + 20.0 * t, 12.0 - 7.0 * (PI * t).sin()));
            }
            for i in (1..16).rev() {
                let t = i as f32 / 16.0;
                v.push((2.0 + 20.0 * t, 12.0 + 7.0 * (PI * t).sin()));
            }
            g.closed(&v);
            g.circle(12.0, 12.0, 3.1);
            if icon == Icon::EyeOff {
                g.line(&[(3.5, 3.5), (20.5, 20.5)]);
            }
        }
        Icon::Keyboard => {
            g.rrect(2.0, 6.0, 22.0, 18.5, 2.4);
            for x in [6.0, 9.33, 12.66, 16.0] {
                g.dot(x, 10.2, 0.95);
            }
            g.dot(18.6, 10.2, 0.95);
            g.line(&[(7.5, 14.6), (16.5, 14.6)]);
        }
        Icon::Mouse => {
            g.rrect(6.5, 2.5, 17.5, 21.5, 5.5);
            g.line(&[(12.0, 6.5), (12.0, 10.0)]);
        }
        Icon::Pin => {
            g.closed(&[
                (8.0, 3.0),
                (16.0, 3.0),
                (14.4, 4.8),
                (14.4, 9.6),
                (18.0, 14.2),
                (6.0, 14.2),
                (9.6, 9.6),
                (9.6, 4.8),
            ]);
            g.line(&[(12.0, 14.2), (12.0, 21.5)]);
        }
        Icon::Grip => {
            for y in [6.0, 12.0, 18.0] {
                g.dot(9.0, y, 1.7);
                g.dot(15.0, y, 1.7);
            }
        }
        Icon::Copy => {
            g.rrect(8.5, 8.5, 20.5, 20.5, 2.2);
            g.line(&[(4.5, 15.5), (3.8, 15.5), (3.5, 15.0), (3.5, 4.5), (4.5, 3.5), (15.0, 3.5), (15.5, 4.0), (15.5, 5.2)]);
        }
        Icon::Check => {
            g.line(&[(4.8, 12.6), (9.8, 17.4), (19.4, 7.0)]);
        }
        Icon::Pulse => {
            g.line(&[
                (2.0, 12.5),
                (6.2, 12.5),
                (9.0, 5.0),
                (14.6, 19.5),
                (17.6, 12.5),
                (22.0, 12.5),
            ]);
        }
        Icon::Refresh => {
            g.arc(12.0, 12.0, 8.0, -60.0, 230.0);
            let a = (-60.0_f32).to_radians();
            let (ex, ey) = (12.0 + 8.0 * a.cos(), 12.0 + 8.0 * a.sin());
            g.line(&[(ex - 4.4, ey - 0.6), (ex, ey), (ex - 0.2, ey + 4.4)]);
        }
        Icon::Power => {
            g.arc(12.0, 13.0, 8.0, -50.0, 230.0);
            g.line(&[(12.0, 2.8), (12.0, 11.5)]);
        }
        Icon::Close => {
            g.line(&[(6.0, 6.0), (18.0, 18.0)]);
            g.line(&[(18.0, 6.0), (6.0, 18.0)]);
        }
        Icon::ChevronDown => g.line(&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)]),
        Icon::ChevronUp => g.line(&[(6.0, 15.0), (12.0, 9.0), (18.0, 15.0)]),
        Icon::ChevronRight => g.line(&[(9.0, 6.0), (15.0, 12.0), (9.0, 18.0)]),
        Icon::Globe => {
            g.circle(12.0, 12.0, 9.2);
            g.closed(&g.ellipse_pts(12.0, 12.0, 3.9, 9.2));
            g.line(&[(3.0, 12.0), (21.0, 12.0)]);
        }
        Icon::Key => {
            g.circle(7.6, 15.8, 4.4);
            g.line(&[(10.8, 12.6), (20.5, 3.0)]);
            g.line(&[(17.6, 5.9), (20.4, 8.7)]);
            g.line(&[(14.8, 8.7), (16.8, 10.7)]);
        }
        Icon::Info => {
            g.circle(12.0, 12.0, 9.2);
            g.line(&[(12.0, 11.0), (12.0, 16.6)]);
            g.dot(12.0, 7.8, 1.2);
        }
        Icon::Alert => {
            g.closed(&[(12.0, 3.2), (21.6, 19.8), (2.4, 19.8)]);
            g.line(&[(12.0, 9.4), (12.0, 14.2)]);
            g.dot(12.0, 16.9, 1.15);
        }
        Icon::Clock => {
            g.circle(12.0, 12.0, 9.2);
            g.line(&[(12.0, 6.8), (12.0, 12.0), (15.6, 14.2)]);
        }
        Icon::Plus => {
            g.line(&[(12.0, 5.0), (12.0, 19.0)]);
            g.line(&[(5.0, 12.0), (19.0, 12.0)]);
        }
        Icon::Link => {
            g.closed(&capsule(8.6, 15.4, 3.6, 3.3, -45.0));
            g.closed(&capsule(15.4, 8.6, 3.6, 3.3, -45.0));
        }
    }
}

/// 胶囊轮廓点（中心、半长、半径、旋转角度制）
fn capsule(cx: f32, cy: f32, half_len: f32, r: f32, angle_deg: f32) -> Vec<(f32, f32)> {
    let a = angle_deg.to_radians();
    let (ca, sa) = (a.cos(), a.sin());
    let mut local = Vec::with_capacity(28);
    for i in 0..=12 {
        let t = -PI / 2.0 + PI * i as f32 / 12.0;
        local.push((half_len + r * t.cos(), r * t.sin()));
    }
    for i in 0..=12 {
        let t = PI / 2.0 + PI * i as f32 / 12.0;
        local.push((-half_len + r * t.cos(), r * t.sin()));
    }
    local
        .into_iter()
        .map(|(x, y)| (cx + x * ca - y * sa, cy + x * sa + y * ca))
        .collect()
}

/// 品牌 Logo（澄屏 Lucidesk · Twin Panes）：深蓝黑玻璃底 + 后层钴蓝屏 + 前层青→钴蓝通透发光屏，
/// 与应用图标 assets/icon.svg 同一几何（1024 栅格等比缩放），纯矢量绘制，任意 DPI 下锐利。
pub fn paint_logo(p: &Painter, rect: Rect) {
    let size = rect.width().min(rect.height());
    let o = rect.center() - Vec2::splat(size * 0.5);
    let u = size / 1024.0;
    let at = |x: f32, y: f32| pos2(o.x + x * u, o.y + y * u);
    let lerp_c = |a: Color32, b: Color32, t: f32| {
        let t = t.clamp(0.0, 1.0);
        let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
        Color32::from_rgba_unmultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
    };

    // 1. 底座：超椭圆近似圆角（22.5%）+ 竖直渐变
    let tile = Rect::from_min_size(o, Vec2::splat(size));
    let (top_c, bot_c) = (Color32::from_rgb(28, 39, 64), Color32::from_rgb(9, 12, 18));
    rrect_gradient(p, tile, size * 0.225, |pt| lerp_c(top_c, bot_c, (pt.y - tile.top()) / size));
    p.rect_stroke(
        tile.shrink(0.5),
        Rounding::same(size * 0.225),
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 30)),
    );

    // 2. 后层屏（被控端）
    let back = Rect::from_min_max(at(196.0, 256.0), at(696.0, 616.0));
    let rr = 72.0 * u;
    let (b0, b1) = (Color32::from_rgb(52, 98, 178), Color32::from_rgb(28, 50, 98));
    rrect_gradient(p, back, rr, |pt| {
        lerp_c(b0, b1, ((pt.x - back.left()) + (pt.y - back.top())) / (back.width() + back.height()))
    });

    // 3. 负空间间隙：用底座同色覆盖前层外扩区域
    let front = Rect::from_min_max(at(328.0, 408.0), at(828.0, 768.0));
    let gap = 34.0 * u;
    rrect_gradient(p, front.expand(gap), rr + gap, |pt| lerp_c(top_c, bot_c, (pt.y - tile.top()) / size));

    // 4. 前层屏（控制端）：青 → 钴蓝对角渐变 + 顶部镜面高光
    let (c0, c1, c2) = (
        Color32::from_rgb(34, 211, 238),
        Color32::from_rgb(59, 130, 246),
        Color32::from_rgb(47, 91, 234),
    );
    rrect_gradient(p, front, rr, |pt| {
        let t = ((pt.x - front.left()) + (pt.y - front.top())) / (front.width() + front.height());
        if t < 0.55 {
            lerp_c(c0, c1, t / 0.55)
        } else {
            lerp_c(c1, c2, (t - 0.55) / 0.45)
        }
    });
    if size >= 24.0 {
        p.line_segment(
            [
                pos2(front.left() + rr, front.top() + 1.0),
                pos2(front.right() - rr, front.top() + 1.0),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 150)),
        );
    }
}

/// 圆角矩形渐变填充（凸多边形扇形三角化，逐顶点着色）
fn rrect_gradient(p: &Painter, rect: Rect, radius: f32, color_at: impl Fn(Pos2) -> Color32) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let corners = [
        (pos2(rect.right() - r, rect.top() + r), -PI * 0.5),
        (pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (pos2(rect.left() + r, rect.bottom() - r), PI * 0.5),
        (pos2(rect.left() + r, rect.top() + r), PI),
    ];
    let mut mesh = Mesh::default();
    let c = rect.center();
    mesh.colored_vertex(c, color_at(c));
    const SEG: usize = 8;
    for (center, start) in corners {
        for i in 0..=SEG {
            let a = start + (PI * 0.5) * i as f32 / SEG as f32;
            let pt = pos2(center.x + r * a.cos(), center.y + r * a.sin());
            mesh.colored_vertex(pt, color_at(pt));
        }
    }
    let n = mesh.vertices.len() as u32;
    for i in 1..n {
        let j = if i + 1 < n { i + 1 } else { 1 };
        mesh.add_triangle(0, i, j);
    }
    p.add(Shape::mesh(mesh));
}

/// 竖直线性渐变矩形（顶 → 底）
pub fn gradient_rect(p: &Painter, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    p.add(Shape::mesh(mesh));
}

/// 水平线性渐变矩形（左 → 右）
pub fn gradient_rect_h(p: &Painter, rect: Rect, left: Color32, right: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), left);
    mesh.colored_vertex(rect.right_top(), right);
    mesh.colored_vertex(rect.left_bottom(), left);
    mesh.colored_vertex(rect.right_bottom(), right);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    p.add(Shape::mesh(mesh));
}

/// P2P 信号强度柱（level 0..=4）
pub fn signal_bars(p: &Painter, rect: Rect, level: u8, color: Color32, dim: Color32) {
    let n = 4;
    let gap = (rect.width() * 0.12).max(1.0);
    let bw = (rect.width() - gap * (n as f32 - 1.0)) / n as f32;
    for i in 0..n {
        let h = rect.height() * (0.35 + 0.65 * (i as f32 + 1.0) / n as f32);
        let x = rect.left() + i as f32 * (bw + gap);
        let r = Rect::from_min_max(pos2(x, rect.bottom() - h), pos2(x + bw, rect.bottom()));
        let c = if (i as u8) < level { color } else { dim };
        p.rect_filled(r, Rounding::same(bw * 0.35), c);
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

/// 识别系统字符串对应的矢量图标与品牌色
pub fn os_icon(os_hint: &str) -> (Icon, Color32) {
    let lower = os_hint.to_lowercase();
    if lower.contains("mac") || lower.contains("darwin") || lower.contains("ios") {
        (Icon::Apple, if crate::gui::theme::is_light() { Color32::from_rgb(71, 85, 105) } else { Color32::from_rgb(214, 220, 230) })
    } else if lower.contains("linux")
        || lower.contains("ubuntu")
        || lower.contains("debian")
        || lower.contains("arch")
        || lower.contains("fedora")
    {
        (Icon::Linux, if crate::gui::theme::is_light() { Color32::from_rgb(202, 138, 4) } else { Color32::from_rgb(250, 204, 21) })
    } else if lower.contains("win") {
        (Icon::Windows, if crate::gui::theme::is_light() { Color32::from_rgb(2, 132, 199) } else { Color32::from_rgb(56, 189, 248) })
    } else {
        (Icon::Monitor, crate::gui::theme::TEXT_2())
    }
}

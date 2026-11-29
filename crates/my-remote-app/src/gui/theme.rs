//! 设计系统：分层暗色表面、品牌色、字体族与全局 egui 视觉配置
//!
//! 表面层级（由深到浅）：Canvas → Sidebar → Surface(卡片) → Raised(悬停/抬升)
//! 强调色采用 Cobalt 钴蓝，状态色遵循 绿=直连 / 青=局域网 / 琥珀=中继或待处理 / 红=危险。

use egui::{
    epaint::Shadow, Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, Rounding,
    Stroke, Vec2,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// 界面主题：深色（默认）/ 浅色。色板在运行时切换，所有颜色通过同名函数读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Dark,
    Light,
}

static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

pub fn current_kind() -> ThemeKind {
    if is_light() {
        ThemeKind::Light
    } else {
        ThemeKind::Dark
    }
}

/// 切换全局色板并立即重建 egui Visuals（同一帧内生效）
pub fn apply_kind(ctx: &egui::Context, kind: ThemeKind) {
    let changed = current_kind() != kind;
    LIGHT.store(kind == ThemeKind::Light, Ordering::Relaxed);
    if changed {
        configure_theme(ctx);
        ctx.request_repaint();
    }
}

struct Palette {
    canvas: Color32,
    sidebar: Color32,
    surface: Color32,
    raised: Color32,
    inset: Color32,
    border: Color32,
    border_soft: Color32,
    border_strong: Color32,
    text: Color32,
    text_2: Color32,
    text_3: Color32,
    accent: Color32,
    accent_hi: Color32,
    accent_lo: Color32,
    green: Color32,
    cyan: Color32,
    amber: Color32,
    red: Color32,
    red_deep: Color32,
}

const DARK: Palette = Palette {
    canvas: Color32::from_rgb(9, 12, 18),         // #090C12
    sidebar: Color32::from_rgb(14, 19, 29),       // #0E131D
    surface: Color32::from_rgb(19, 26, 38),       // #131A26
    raised: Color32::from_rgb(25, 34, 50),        // #192232
    inset: Color32::from_rgb(12, 16, 25),         // #0C1019
    border: Color32::from_rgb(31, 41, 59),        // #1F293B
    border_soft: Color32::from_rgb(25, 33, 48),   // #192130
    border_strong: Color32::from_rgb(46, 66, 102), // #2E4266
    text: Color32::from_rgb(236, 241, 248),
    text_2: Color32::from_rgb(150, 164, 186),
    text_3: Color32::from_rgb(98, 113, 138),
    accent: Color32::from_rgb(59, 130, 246), // Cobalt #3B82F6
    accent_hi: Color32::from_rgb(96, 157, 250),
    accent_lo: Color32::from_rgb(37, 99, 235),
    green: Color32::from_rgb(34, 197, 94),
    cyan: Color32::from_rgb(34, 211, 238),
    amber: Color32::from_rgb(245, 158, 11),
    red: Color32::from_rgb(239, 68, 68),
    red_deep: Color32::from_rgb(220, 38, 38),
};

const LIGHT_PAL: Palette = Palette {
    canvas: Color32::from_rgb(245, 247, 250),        // #F5F7FA
    sidebar: Color32::from_rgb(236, 239, 244),       // #ECEFF4
    surface: Color32::from_rgb(255, 255, 255),       // #FFFFFF
    raised: Color32::from_rgb(242, 245, 249),        // #F2F5F9
    inset: Color32::from_rgb(241, 244, 248),         // #F1F4F8
    border: Color32::from_rgb(226, 231, 238),        // #E2E7EE
    border_soft: Color32::from_rgb(234, 238, 243),   // #EAEEF3
    border_strong: Color32::from_rgb(199, 210, 226), // #C7D2E2
    text: Color32::from_rgb(11, 18, 32),             // #0B1220
    text_2: Color32::from_rgb(74, 85, 104),          // #4A5568
    text_3: Color32::from_rgb(135, 146, 166),        // #8792A6
    accent: Color32::from_rgb(37, 99, 235),          // #2563EB
    accent_hi: Color32::from_rgb(29, 78, 216),       // #1D4ED8（浅底上作强调文字）
    accent_lo: Color32::from_rgb(30, 64, 175),
    green: Color32::from_rgb(22, 163, 74),
    cyan: Color32::from_rgb(8, 145, 178),
    amber: Color32::from_rgb(217, 119, 6),
    red: Color32::from_rgb(220, 38, 38),
    red_deep: Color32::from_rgb(185, 28, 28),
};

#[inline]
fn pal() -> &'static Palette {
    if is_light() {
        &LIGHT_PAL
    } else {
        &DARK
    }
}

macro_rules! palette_fns {
    ($($name:ident => $field:ident),* $(,)?) => {
        $(
            #[allow(non_snake_case)]
            #[inline]
            pub fn $name() -> Color32 {
                pal().$field
            }
        )*
    };
}

// ── 表面层级 / 文字 / 品牌与状态（运行时随主题切换） ──
palette_fns! {
    CANVAS => canvas,
    SIDEBAR => sidebar,
    SURFACE => surface,
    RAISED => raised,
    INSET => inset,
    BORDER => border,
    BORDER_SOFT => border_soft,
    BORDER_STRONG => border_strong,
    TEXT => text,
    TEXT_2 => text_2,
    TEXT_3 => text_3,
    ACCENT => accent,
    ACCENT_HI => accent_hi,
    ACCENT_LO => accent_lo,
    GREEN => green,
    CYAN => cyan,
    AMBER => amber,
    RED => red,
    RED_DEEP => red_deep,
}

/// 悬停/按压高光叠加层：深色主题用白色微光，浅色主题用黑色微影
pub fn hl(a: u8) -> Color32 {
    if is_light() {
        Color32::from_black_alpha(((a as f32) * 0.55).round() as u8)
    } else {
        alpha(Color32::WHITE, a)
    }
}

/// 卡片顶部 1px 镜面高光（浅色主题下不需要）
pub fn sheen(a: u8) -> Color32 {
    if is_light() {
        Color32::TRANSPARENT
    } else {
        alpha(Color32::WHITE, a)
    }
}

/// 让颜色朝「更醒目」方向偏移：深色主题提亮，浅色主题压暗
pub fn lift(c: Color32, t: f32) -> Color32 {
    if is_light() {
        mix(c, Color32::BLACK, t * 0.55)
    } else {
        mix(c, Color32::WHITE, t)
    }
}

/// 悬停态最高对比文字
#[allow(non_snake_case)]
pub fn TEXT_STRONG() -> Color32 {
    if is_light() {
        Color32::from_rgb(2, 6, 23)
    } else {
        Color32::WHITE
    }
}

/// 强调色淡底上的前景文字
pub fn on_tint() -> Color32 {
    if is_light() {
        ACCENT_HI()
    } else {
        Color32::WHITE
    }
}

/// 状态色淡底（横幅 / Toast / 提示框背景）
pub fn tint_bg(c: Color32) -> Color32 {
    mix(SURFACE(), Color32::from_rgb(c.r(), c.g(), c.b()), if is_light() { 0.07 } else { 0.11 })
}

/// 模态遮罩
pub fn scrim() -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(15, 23, 42, 96)
    } else {
        Color32::from_rgba_unmultiplied(6, 9, 15, 202)
    }
}

/// 远控悬浮胶囊 / 浮层的玻璃底色（a = 不透明度）
pub fn glass(a: u8) -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(255, 255, 255, a)
    } else {
        Color32::from_rgba_unmultiplied(13, 18, 29, a)
    }
}

pub fn glass_stroke() -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(15, 23, 42, 34)
    } else {
        Color32::from_rgba_unmultiplied(146, 178, 228, 62)
    }
}

/// 阴影强度系数（浅色主题阴影更轻）
pub fn shadow_alpha(a: u8) -> u8 {
    if is_light() {
        ((a as f32) * 0.35).round() as u8
    } else {
        a
    }
}

// ── 尺度 ──
pub const SIDEBAR_WIDTH: f32 = 248.0;
pub const R_CARD: f32 = 14.0;
pub const R_CTRL: f32 = 9.0;

pub const BOLD_FAMILY: &str = "ui_bold";

/// 同色改透明度（非预乘输入）
pub fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// 线性插值两种不透明颜色
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

pub fn font(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(BOLD_FAMILY.into()))
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

pub fn soft_shadow() -> Shadow {
    Shadow {
        offset: Vec2::new(0.0, 10.0),
        blur: 28.0,
        spread: 0.0,
        color: Color32::from_black_alpha(shadow_alpha(110)),
    }
}

pub fn modal_shadow() -> Shadow {
    Shadow {
        offset: Vec2::new(0.0, 18.0),
        blur: 48.0,
        spread: 2.0,
        color: Color32::from_black_alpha(shadow_alpha(150)),
    }
}

/// 加载各操作系统自带的清晰中文字体（常规 + 粗体两档字重）
pub fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(windows)]
    let (regular, heavy): (&[&str], &[&str]) = (
        &[
            "C:\\Windows\\Fonts\\msyh.ttc",
            "C:\\Windows\\Fonts\\msyh.ttf",
            "C:\\Windows\\Fonts\\simhei.ttf",
            "C:\\Windows\\Fonts\\Deng.ttf",
        ],
        &[
            "C:\\Windows\\Fonts\\msyhbd.ttc",
            "C:\\Windows\\Fonts\\msyhbd.ttf",
            "C:\\Windows\\Fonts\\Dengb.ttf",
        ],
    );
    #[cfg(target_os = "macos")]
    let (regular, heavy): (&[&str], &[&str]) = (
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
        ],
        &[
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ],
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    let (regular, heavy): (&[&str], &[&str]) = (
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ],
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc",
        ],
    );

    let mut has_regular = false;
    for path in regular {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cjk_regular".to_string(), FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk_regular".to_string());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("cjk_regular".to_string());
            has_regular = true;
            break;
        }
    }

    let mut bold_stack: Vec<String> = Vec::new();
    for path in heavy {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cjk_bold".to_string(), FontData::from_owned(bytes));
            bold_stack.push("cjk_bold".to_string());
            break;
        }
    }
    if has_regular {
        bold_stack.push("cjk_regular".to_string());
    }
    // 兜底：沿用默认比例字体链，保证命名字体族永远可用
    if let Some(prop) = fonts.families.get(&FontFamily::Proportional).cloned() {
        for f in prop {
            if !bold_stack.contains(&f) {
                bold_stack.push(f);
            }
        }
    }
    fonts
        .families
        .insert(FontFamily::Name(BOLD_FAMILY.into()), bold_stack);

    ctx.set_fonts(fonts);
}

pub fn configure_theme(ctx: &egui::Context) {
    let mut v = if is_light() {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    v.window_fill = SURFACE();
    v.panel_fill = CANVAS();
    v.faint_bg_color = INSET();
    v.extreme_bg_color = INSET();
    v.code_bg_color = INSET();
    v.override_text_color = Some(TEXT());
    v.window_rounding = Rounding::same(R_CARD);
    v.window_stroke = Stroke::new(1.0_f32, BORDER());
    v.window_shadow = soft_shadow();
    v.popup_shadow = Shadow {
        offset: Vec2::new(0.0, 6.0),
        blur: 18.0,
        spread: 0.0,
        color: Color32::from_black_alpha(shadow_alpha(120)),
    };
    v.menu_rounding = Rounding::same(10.0);
    v.hyperlink_color = ACCENT_HI();

    v.widgets.noninteractive.bg_fill = SURFACE();
    v.widgets.noninteractive.weak_bg_fill = SURFACE();
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER());
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_2());
    v.widgets.noninteractive.rounding = Rounding::same(R_CTRL);

    v.widgets.inactive.bg_fill = RAISED();
    v.widgets.inactive.weak_bg_fill = RAISED();
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER());
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT());
    v.widgets.inactive.rounding = Rounding::same(R_CTRL);

    v.widgets.hovered.bg_fill = mix(RAISED(), ACCENT(), 0.10);
    v.widgets.hovered.weak_bg_fill = mix(RAISED(), ACCENT(), 0.10);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG());
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT());
    v.widgets.hovered.rounding = Rounding::same(R_CTRL);

    v.widgets.active.bg_fill = ACCENT_LO();
    v.widgets.active.weak_bg_fill = ACCENT_LO();
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT());
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.rounding = Rounding::same(R_CTRL);

    v.widgets.open = v.widgets.hovered;

    v.selection.bg_fill = alpha(ACCENT(), 90);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_HI());
    v.text_cursor = Stroke::new(1.5_f32, ACCENT_HI());
    ctx.set_visuals(v);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.spacing.window_margin = Margin::same(16.0);
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating = true;
    style.spacing.tooltip_width = 320.0;
    style.interaction.tooltip_delay = 0.25;
    style.interaction.selectable_labels = false;
    ctx.set_style(style);
}

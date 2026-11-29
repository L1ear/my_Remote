//! 设计系统：分层暗色表面、品牌色、字体族与全局 egui 视觉配置
//!
//! 表面层级（由深到浅）：Canvas → Sidebar → Surface(卡片) → Raised(悬停/抬升)
//! 强调色采用 Cobalt 钴蓝，状态色遵循 绿=直连 / 青=局域网 / 琥珀=中继或待处理 / 红=危险。

use egui::{
    epaint::Shadow, Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, Rounding,
    Stroke, Vec2,
};

// ── 表面层级 ──
pub const CANVAS: Color32 = Color32::from_rgb(9, 12, 18); // #090C12
pub const SIDEBAR: Color32 = Color32::from_rgb(14, 19, 29); // #0E131D
pub const SURFACE: Color32 = Color32::from_rgb(19, 26, 38); // #131A26
pub const RAISED: Color32 = Color32::from_rgb(25, 34, 50); // 悬停 / 抬升
pub const INSET: Color32 = Color32::from_rgb(12, 16, 25); // 输入框 / 轨道 / 内嵌条
pub const BORDER: Color32 = Color32::from_rgb(31, 41, 59);
pub const BORDER_SOFT: Color32 = Color32::from_rgb(25, 33, 48);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(46, 66, 102); // #2E4266

// ── 文字 ──
pub const TEXT: Color32 = Color32::from_rgb(236, 241, 248);
pub const TEXT_2: Color32 = Color32::from_rgb(150, 164, 186);
pub const TEXT_3: Color32 = Color32::from_rgb(98, 113, 138);

// ── 品牌与状态 ──
pub const ACCENT: Color32 = Color32::from_rgb(59, 130, 246); // Cobalt
pub const ACCENT_HI: Color32 = Color32::from_rgb(96, 157, 250);
pub const ACCENT_LO: Color32 = Color32::from_rgb(37, 99, 235);
pub const GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const CYAN: Color32 = Color32::from_rgb(34, 211, 238);
pub const AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const RED_DEEP: Color32 = Color32::from_rgb(220, 38, 38);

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
        color: Color32::from_black_alpha(110),
    }
}

pub fn modal_shadow() -> Shadow {
    Shadow {
        offset: Vec2::new(0.0, 18.0),
        blur: 48.0,
        spread: 2.0,
        color: Color32::from_black_alpha(150),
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
    let mut v = egui::Visuals::dark();
    v.window_fill = SURFACE;
    v.panel_fill = CANVAS;
    v.faint_bg_color = INSET;
    v.extreme_bg_color = INSET;
    v.code_bg_color = INSET;
    v.override_text_color = Some(TEXT);
    v.window_rounding = Rounding::same(R_CARD);
    v.window_stroke = Stroke::new(1.0_f32, BORDER);
    v.window_shadow = soft_shadow();
    v.popup_shadow = Shadow {
        offset: Vec2::new(0.0, 6.0),
        blur: 18.0,
        spread: 0.0,
        color: Color32::from_black_alpha(120),
    };
    v.menu_rounding = Rounding::same(10.0);
    v.hyperlink_color = ACCENT_HI;

    v.widgets.noninteractive.bg_fill = SURFACE;
    v.widgets.noninteractive.weak_bg_fill = SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_2);
    v.widgets.noninteractive.rounding = Rounding::same(R_CTRL);

    v.widgets.inactive.bg_fill = RAISED;
    v.widgets.inactive.weak_bg_fill = RAISED;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.inactive.rounding = Rounding::same(R_CTRL);

    v.widgets.hovered.bg_fill = Color32::from_rgb(32, 43, 63);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(32, 43, 63);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.hovered.rounding = Rounding::same(R_CTRL);

    v.widgets.active.bg_fill = ACCENT_LO;
    v.widgets.active.weak_bg_fill = ACCENT_LO;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.rounding = Rounding::same(R_CTRL);

    v.widgets.open = v.widgets.hovered;

    v.selection.bg_fill = alpha(ACCENT, 90);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_HI);
    v.text_cursor = Stroke::new(1.5_f32, ACCENT_HI);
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

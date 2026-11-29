//! 设计系统：分层暗色表面、品牌色、字体族与全局 egui 视觉配置
//!
//! 表面层级（由深到浅）：Canvas → Sidebar → Surface(卡片) → Raised(悬停/抬升)
//! 强调色采用 Cobalt 钴蓝，状态色遵循 绿=直连 / 青=局域网 / 琥珀=中继或待处理 / 红=危险。

use egui::{
    epaint::Shadow, Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, Rounding,
    Stroke, Vec2,
};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// 界面主题：深色（默认）/ 浅色。色板在运行时切换，所有颜色通过同名函数读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Dark,
    Light,
}

/// 5 组品牌强调色预设（与 ui_preview.html 外观页完全一致）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum AccentPreset {
    #[default]
    Blue,
    Cyan,
    Purple,
    Green,
    Amber,
}

impl AccentPreset {
    pub const ALL: [Self; 5] = [Self::Blue, Self::Cyan, Self::Purple, Self::Green, Self::Amber];

    pub fn index(self) -> u8 {
        match self {
            Self::Blue => 0,
            Self::Cyan => 1,
            Self::Purple => 2,
            Self::Green => 3,
            Self::Amber => 4,
        }
    }

    pub fn from_index(i: u8) -> Self {
        match i {
            1 => Self::Cyan,
            2 => Self::Purple,
            3 => Self::Green,
            4 => Self::Amber,
            _ => Self::Blue,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "钴蓝",
            Self::Cyan => "冰青",
            Self::Purple => "紫罗兰",
            Self::Green => "翠绿",
            Self::Amber => "琥珀",
        }
    }

    /// 强调色圆点展示色（与设计稿一致）
    pub fn swatch(self) -> Color32 {
        match self {
            Self::Blue => Color32::from_rgb(59, 130, 246),
            Self::Cyan => Color32::from_rgb(34, 211, 238),
            Self::Purple => Color32::from_rgb(139, 92, 246),
            Self::Green => Color32::from_rgb(34, 197, 94),
            Self::Amber => Color32::from_rgb(245, 158, 11),
        }
    }

    /// 返回 `(accent, accent_hi, accent_lo, accent_text)`，严格对齐 ui_preview.html 深/浅色令牌
    fn quad(self, light: bool) -> (Color32, Color32, Color32, Color32) {
        match (self, light) {
            (Self::Blue, false) => (
                Color32::from_rgb(59, 130, 246),  // #3B82F6
                Color32::from_rgb(96, 157, 250),  // #609DFA
                Color32::from_rgb(37, 99, 235),   // #2563EB
                Color32::from_rgb(138, 184, 255), // #8AB8FF
            ),
            (Self::Blue, true) => (
                Color32::from_rgb(37, 99, 235),  // #2563EB
                Color32::from_rgb(59, 130, 246), // #3B82F6
                Color32::from_rgb(29, 78, 216),  // #1D4ED8
                Color32::from_rgb(29, 78, 216),  // #1D4ED8
            ),
            (Self::Cyan, false) => (
                Color32::from_rgb(6, 182, 212),
                Color32::from_rgb(34, 211, 238),
                Color32::from_rgb(8, 145, 178),
                Color32::from_rgb(103, 232, 249),
            ),
            (Self::Cyan, true) => (
                Color32::from_rgb(8, 145, 178),
                Color32::from_rgb(6, 182, 212),
                Color32::from_rgb(14, 116, 144),
                Color32::from_rgb(14, 116, 144),
            ),
            (Self::Purple, false) => (
                Color32::from_rgb(139, 92, 246),
                Color32::from_rgb(167, 139, 250),
                Color32::from_rgb(124, 58, 237),
                Color32::from_rgb(196, 181, 253),
            ),
            (Self::Purple, true) => (
                Color32::from_rgb(124, 58, 237),
                Color32::from_rgb(139, 92, 246),
                Color32::from_rgb(109, 40, 217),
                Color32::from_rgb(109, 40, 217),
            ),
            (Self::Green, false) => (
                Color32::from_rgb(34, 197, 94),
                Color32::from_rgb(74, 222, 128),
                Color32::from_rgb(22, 163, 74),
                Color32::from_rgb(134, 239, 172),
            ),
            (Self::Green, true) => (
                Color32::from_rgb(22, 163, 74),
                Color32::from_rgb(34, 197, 94),
                Color32::from_rgb(21, 128, 61),
                Color32::from_rgb(21, 128, 61),
            ),
            (Self::Amber, false) => (
                Color32::from_rgb(245, 158, 11),
                Color32::from_rgb(251, 191, 36),
                Color32::from_rgb(217, 119, 6),
                Color32::from_rgb(252, 211, 77),
            ),
            (Self::Amber, true) => (
                Color32::from_rgb(217, 119, 6),
                Color32::from_rgb(245, 158, 11),
                Color32::from_rgb(180, 83, 9),
                Color32::from_rgb(180, 83, 9),
            ),
        }
    }
}

static LIGHT: AtomicBool = AtomicBool::new(false);
static ACCENT_IDX: AtomicU8 = AtomicU8::new(0);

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

pub fn current_accent() -> AccentPreset {
    AccentPreset::from_index(ACCENT_IDX.load(Ordering::Relaxed))
}

/// 切换全局色板与强调色并立即重建 egui Visuals（同一帧内生效）
pub fn apply_appearance(ctx: &egui::Context, kind: ThemeKind, accent: AccentPreset) {
    let changed = current_kind() != kind || current_accent() != accent;
    LIGHT.store(kind == ThemeKind::Light, Ordering::Relaxed);
    ACCENT_IDX.store(accent.index(), Ordering::Relaxed);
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
    green: Color32::from_rgb(34, 197, 94),
    cyan: Color32::from_rgb(34, 211, 238),
    amber: Color32::from_rgb(245, 158, 11),
    red: Color32::from_rgb(239, 68, 68),
    red_deep: Color32::from_rgb(220, 38, 38),
};

const LIGHT_PAL: Palette = Palette {
    canvas: Color32::from_rgb(243, 245, 249),        // #F3F5F9 清透冷白画布，烘托纯白卡片层次
    sidebar: Color32::from_rgb(236, 239, 245),       // #ECEFF5
    surface: Color32::from_rgb(255, 255, 255),       // #FFFFFF
    raised: Color32::from_rgb(248, 250, 253),        // #F8FAFD
    inset: Color32::from_rgb(242, 245, 249),         // #F2F5F9
    border: Color32::from_rgb(232, 236, 243),        // #E8ECF3 柔和微对比细线
    border_soft: Color32::from_rgb(239, 242, 247),   // #EFF2F7 内嵌凹槽极弱边线
    border_strong: Color32::from_rgb(209, 217, 230), // #D1D9E6
    text: Color32::from_rgb(11, 18, 32),             // #0B1220
    text_2: Color32::from_rgb(74, 85, 104),          // #4A5568
    text_3: Color32::from_rgb(135, 146, 166),        // #8792A6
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
    GREEN => green,
    CYAN => cyan,
    AMBER => amber,
    RED => red,
    RED_DEEP => red_deep,
}

#[allow(non_snake_case)]
#[inline]
pub fn ACCENT() -> Color32 {
    current_accent().quad(is_light()).0
}

#[allow(non_snake_case)]
#[inline]
pub fn ACCENT_HI() -> Color32 {
    current_accent().quad(is_light()).1
}

#[allow(non_snake_case)]
#[inline]
pub fn ACCENT_LO() -> Color32 {
    current_accent().quad(is_light()).2
}

#[allow(non_snake_case)]
#[inline]
pub fn ACCENT_TEXT() -> Color32 {
    current_accent().quad(is_light()).3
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

/// 状态色淡底（横幅 / Toast / 提示框背景）
pub fn tint_bg(c: Color32) -> Color32 {
    mix(SURFACE(), Color32::from_rgb(c.r(), c.g(), c.b()), if is_light() { 0.07 } else { 0.11 })
}

/// 状态色柔和不透明描边（避免半透明黑化，在浅色主题下呈现清透粉彩细边）
pub fn tint_border(c: Color32) -> Color32 {
    mix(SURFACE(), Color32::from_rgb(c.r(), c.g(), c.b()), if is_light() { 0.24 } else { 0.36 })
}

/// 白色卡片内部凹槽控件的默认静息边线（浅色下极弱化消除“框套框”线框感，深色保持清晰边界）
pub fn inset_border() -> Color32 {
    if is_light() {
        BORDER_SOFT()
    } else {
        BORDER()
    }
}

/// 浅色主题卡片的微悬浮环境柔影（深色主题返回无开销空阴影）
pub fn card_resting_shadow() -> Shadow {
    if is_light() {
        Shadow {
            offset: Vec2::new(0.0, 2.0),
            blur: 8.0,
            spread: 0.0,
            color: Color32::from_black_alpha(7),
        }
    } else {
        Shadow::NONE
    }
}

/// 模态遮罩（严格匹配 ui_preview.html --scrim）
pub fn scrim() -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(15, 23, 42, 82)
    } else {
        Color32::from_rgba_unmultiplied(6, 9, 15, 199)
    }
}

/// 远控悬浮胶囊 / 浮层的玻璃底色（严格匹配 ui_preview.html --hud）
pub fn glass(a: u8) -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(255, 255, 255, a)
    } else {
        Color32::from_rgba_unmultiplied(11, 15, 24, a)
    }
}

pub fn glass_stroke() -> Color32 {
    if is_light() {
        Color32::from_rgba_unmultiplied(15, 23, 42, 26)
    } else {
        Color32::from_rgba_unmultiplied(146, 178, 228, 61)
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

pub const SEMIBOLD_FAMILY: &str = "ui_semibold";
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

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD_FAMILY.into()))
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

/// 加载跨平台原生多字重字体栈（对齐 ui_preview.html：西文 Segoe UI / SF / Cantarell 优先 + CJK 雅黑/苹方/思源 + 等宽 Cascadia/Consolas）
pub fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fn load_first(paths: &[&str]) -> Option<FontData> {
        for p in paths {
            if let Ok(bytes) = std::fs::read(p) {
                return Some(FontData::from_owned(bytes));
            }
        }
        None
    }

    #[cfg(windows)]
    let (latin_reg, latin_semi, latin_bold, mono_candidates, cjk_reg, cjk_bold): (
        &[&str],
        &[&str],
        &[&str],
        Vec<String>,
        &[&str],
        &[&str],
    ) = {
        let mut monos = vec![
            "C:\\Windows\\Fonts\\CascadiaMono.ttf".to_string(),
            "C:\\Windows\\Fonts\\CascadiaCode.ttf".to_string(),
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            monos.push(format!("{local}\\Microsoft\\Windows\\Fonts\\CascadiaMono.ttf"));
            monos.push(format!("{local}\\Microsoft\\Windows\\Fonts\\CascadiaCode.ttf"));
        }
        monos.push("C:\\Windows\\Fonts\\consola.ttf".to_string());
        (
            &["C:\\Windows\\Fonts\\segoeui.ttf"],
            &[
                "C:\\Windows\\Fonts\\seguisb.ttf",
                "C:\\Windows\\Fonts\\segoeuib.ttf",
            ],
            &[
                "C:\\Windows\\Fonts\\segoeuib.ttf",
                "C:\\Windows\\Fonts\\seguisb.ttf",
            ],
            monos,
            &[
                "C:\\Windows\\Fonts\\msyh.ttc",
                "C:\\Windows\\Fonts\\msyh.ttf",
                "C:\\Windows\\Fonts\\Deng.ttf",
                "C:\\Windows\\Fonts\\simhei.ttf",
            ],
            &[
                "C:\\Windows\\Fonts\\msyhbd.ttc",
                "C:\\Windows\\Fonts\\msyhbd.ttf",
                "C:\\Windows\\Fonts\\Dengb.ttf",
            ],
        )
    };

    #[cfg(target_os = "macos")]
    let (latin_reg, latin_semi, latin_bold, mono_candidates, cjk_reg, cjk_bold): (
        &[&str],
        &[&str],
        &[&str],
        Vec<String>,
        &[&str],
        &[&str],
    ) = (
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ],
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ],
        &[
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/SFNS.ttf",
        ],
        vec![
            "/System/Library/Fonts/SFNSMono.ttf".to_string(),
            "/System/Library/Fonts/Menlo.ttc".to_string(),
            "/System/Library/Fonts/Monaco.ttf".to_string(),
        ],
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
    let (latin_reg, latin_semi, latin_bold, mono_candidates, cjk_reg, cjk_bold): (
        &[&str],
        &[&str],
        &[&str],
        Vec<String>,
        &[&str],
        &[&str],
    ) = (
        &[
            "/usr/share/fonts/opentype/cantarell/Cantarell-Regular.otf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ],
        &[
            "/usr/share/fonts/opentype/cantarell/Cantarell-Bold.otf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-M.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ],
        &[
            "/usr/share/fonts/opentype/cantarell/Cantarell-Bold.otf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ],
        vec![
            "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf".to_string(),
            "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf".to_string(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf".to_string(),
        ],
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

    let has_latin_reg = if let Some(fd) = load_first(latin_reg) {
        fonts.font_data.insert("latin_regular".to_string(), fd);
        true
    } else {
        false
    };
    let has_latin_semi = if let Some(fd) = load_first(latin_semi) {
        fonts.font_data.insert("latin_semibold".to_string(), fd);
        true
    } else {
        false
    };
    let has_latin_bold = if let Some(fd) = load_first(latin_bold) {
        fonts.font_data.insert("latin_bold".to_string(), fd);
        true
    } else {
        false
    };
    let mono_refs: Vec<&str> = mono_candidates.iter().map(String::as_str).collect();
    let has_mono = if let Some(fd) = load_first(&mono_refs) {
        let fd = fd.tweak(egui::FontTweak {
            y_offset_factor: 0.08,
            ..Default::default()
        });
        fonts.font_data.insert("ui_mono".to_string(), fd);
        true
    } else {
        false
    };
    let has_cjk_reg = if let Some(fd) = load_first(cjk_reg) {
        fonts.font_data.insert("cjk_regular".to_string(), fd);
        true
    } else {
        false
    };
    let has_cjk_bold = if let Some(fd) = load_first(cjk_bold) {
        fonts.font_data.insert("cjk_bold".to_string(), fd);
        true
    } else {
        false
    };

    // Proportional: 西文原生 UI 字体优先 -> CJK 常规 -> 内置回退
    {
        let prop = fonts.families.entry(FontFamily::Proportional).or_default();
        let mut idx = 0;
        if has_latin_reg {
            prop.insert(idx, "latin_regular".to_string());
            idx += 1;
        }
        if has_cjk_reg {
            prop.insert(idx, "cjk_regular".to_string());
        }
    }

    // Monospace: 原生等宽字体优先（含半角 · 与 ×，彻底消除 CJK 全角点号大空隙） -> 西文 -> CJK
    {
        let mono_fam = fonts.families.entry(FontFamily::Monospace).or_default();
        if has_mono {
            mono_fam.insert(0, "ui_mono".to_string());
        }
        if has_latin_reg {
            mono_fam.push("latin_regular".to_string());
        }
        if has_cjk_reg {
            mono_fam.push("cjk_regular".to_string());
        }
    }

    let fallback_prop = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    // Semibold (600): 用于按钮、导航选中态、徽章、卡片子项
    let mut semi_stack: Vec<String> = Vec::new();
    if has_latin_semi {
        semi_stack.push("latin_semibold".to_string());
    } else if has_latin_bold {
        semi_stack.push("latin_bold".to_string());
    }
    if has_cjk_bold {
        semi_stack.push("cjk_bold".to_string());
    } else if has_cjk_reg {
        semi_stack.push("cjk_regular".to_string());
    }
    for f in &fallback_prop {
        if !semi_stack.contains(f) {
            semi_stack.push(f.clone());
        }
    }
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD_FAMILY.into()), semi_stack);

    // Bold (700): 用于大标题、主机名、弹窗主标题
    let mut bold_stack: Vec<String> = Vec::new();
    if has_latin_bold {
        bold_stack.push("latin_bold".to_string());
    } else if has_latin_semi {
        bold_stack.push("latin_semibold".to_string());
    }
    if has_cjk_bold {
        bold_stack.push("cjk_bold".to_string());
    } else if has_cjk_reg {
        bold_stack.push("cjk_regular".to_string());
    }
    for f in &fallback_prop {
        if !bold_stack.contains(f) {
            bold_stack.push(f.clone());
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

//! RillSQL 设计底座：品牌主题、色板与通用控件。
//!
//! 所有页面都从这里取颜色和控件，不在业务视图里写死色值。
//! 浅色与深色是两套分别调过的色板，不是机械反色。

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Theme, ThemeMode};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, ElementId, Entity, FocusHandle, FontFeatures, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, RenderOnce, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Window,
    div, hsla, px, rgb,
};

pub use super::scroll_area::{scrollbar_overlay, ScrollAreaExt, SCROLLBAR_GUTTER};
pub use gpui_kit::component::scroll::ScrollbarAxis;

/// 将较大的元素构建分支放到独立栈帧，降低未优化构建的栈峰值。
/// 闭包在当前线程立即执行，不分配堆内存；发布构建允许编译器内联。
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline)]
pub(crate) fn stack_frame<T>(build: impl FnOnce() -> T) -> T {
    build()
}

/// 内置 4 套全局联动主题：同时驱动 UI 色板、编辑器画布/行号栏与 SQL 语法高亮。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemePreset {
    /// 极简工作室（默认）：中性微灰瓷白 + 午夜炭墨，现代靛蓝主色。
    #[default]
    Studio,
    /// 暖纸炭墨：低蓝光暖米纸面 + 温润深炭墨，松石青主色。
    Linen,
    /// 冷雾石板：冷雾石板灰 + 深海石板黑，海洋青主色。
    Mist,
    /// 森墨青玉：柔玉白 + 深松炭黑，翡翠绿主色。
    Pine,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 4] = [ThemePreset::Studio, ThemePreset::Linen, ThemePreset::Mist, ThemePreset::Pine];

    pub fn code(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Linen => "linen",
            Self::Mist => "mist",
            Self::Pine => "pine",
        }
    }

    /// 归一化主题 preset 键；同时平滑迁移旧版 5 档 `editor_theme`（auto/contrast/warm/cool/mono）。
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "studio" | "auto" | "contrast" | "mono" => Self::Studio,
            "linen" | "warm" => Self::Linen,
            "mist" | "cool" => Self::Mist,
            "pine" => Self::Pine,
            _ => Self::Studio,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Studio => "shell.settings.themePresetStudio",
            Self::Linen => "shell.settings.themePresetLinen",
            Self::Mist => "shell.settings.themePresetMist",
            Self::Pine => "shell.settings.themePresetPine",
        }
    }

    pub fn description_key(self) -> &'static str {
        match self {
            Self::Studio => "shell.settings.themePresetStudioDesc",
            Self::Linen => "shell.settings.themePresetLinenDesc",
            Self::Mist => "shell.settings.themePresetMistDesc",
            Self::Pine => "shell.settings.themePresetPineDesc",
        }
    }

    /// 对应 preset 在浅/深模式下的 `(surface, text)` hex 值，确保编辑器画布与工作区浑然一体。
    pub fn surface_and_text_hex(self, dark: bool) -> (u32, u32) {
        match (self, dark) {
            (Self::Studio, false) => (0xfcfdff, 0x182337),
            (Self::Studio, true) => (0x101825, 0xe2ebf7),
            (Self::Linen, false) => (0xfbf9f5, 0x1c1a17),
            (Self::Linen, true) => (0x12110f, 0xf3f0ea),
            (Self::Mist, false) => (0xf9fbfd, 0x121b22),
            (Self::Mist, true) => (0x0e1419, 0xedf3f7),
            (Self::Pine, false) => (0xfafcf9, 0x141d17),
            (Self::Pine, true) => (0x0e1511, 0xedf5f0),
        }
    }
}

/// 一套色板。字段名按用途取，不按色相取。
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// 工作区底色（编辑器、表格、表单）。
    pub surface: Hsla,
    /// 外壳底色（顶栏、侧栏、状态栏、标签条）。
    pub chrome: Hsla,
    /// 比外壳再深/浅一档的深沉表面令牌（零活动栏外壳后保留供色板层级与对比度测试引用）。
    #[allow(dead_code)]
    pub rail: Hsla,
    /// 浮层与卡片。
    pub raised: Hsla,
    /// 凹陷表面：比工作区和外壳都收进去一档，用来放代码、预览和嵌套分区。
    pub sunken: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub line: Hsla,
    pub line_soft: Hsla,
    pub line_strong: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_active: Hsla,
    pub accent_soft: Hsla,
    pub accent_text: Hsla,
    /// 实心强调底上的前景（主按钮文字与图标）。
    pub on_accent: Hsla,
    /// 列表与表格使用透明底，以保留行分隔和状态。
    pub selection: Hsla,
    /// 文本选择使用实色，跨行选择时不叠加当前行底色。
    pub text_selection: Hsla,
    pub zebra: Hsla,
    pub ok: Hsla,
    pub warn: Hsla,
    pub danger: Hsla,
    pub info: Hsla,
    pub ok_soft: Hsla,
    pub warn_soft: Hsla,
    pub danger_soft: Hsla,
    /// 类型徽标与 chip 的低饱和底色：与正文色搭配，比 hover 更安静、比工作区更显。
    #[allow(dead_code)] // 由 chip / type_badge 使用，页面在后续任务里接入。
    pub badge: Hsla,
    /// 模态弹窗与全屏浮层的统一遮罩底色。
    pub scrim: Hsla,
    /// 窄屏侧栏抽屉或次级弹层的轻柔遮罩底色。
    pub scrim_soft: Hsla,
    pub dark: bool,
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn alpha(value: u32, a: f32) -> Hsla {
    let mut color: Hsla = rgb(value).into();
    color.a = a;
    color
}

impl Palette {
    #[allow(dead_code)] // 默认 Studio 浅色色板入口，供测试与外部调用方使用。
    pub fn light() -> Self {
        Self::for_preset(ThemePreset::Studio, false)
    }

    #[allow(dead_code)] // 默认 Studio 深色色板入口，供测试与外部调用方使用。
    pub fn dark() -> Self {
        Self::for_preset(ThemePreset::Studio, true)
    }

    /// 暗色下的危险色是亮珊瑚色，此时实心按钮需要深色字。
    fn on_danger(&self) -> Hsla {
        if self.dark { self.sunken } else { self.on_accent }
    }

    pub fn for_preset(preset: ThemePreset, dark: bool) -> Self {
        match (preset, dark) {
            (ThemePreset::Studio, false) => Self {
                // Studio 浅色以雾灰蓝衬托纸面，蓝色用于可交互状态。
                surface: hex(0xfcfdff),
                chrome: hex(0xeff3f9),
                rail: hex(0xe5ebf5),
                raised: hex(0xffffff),
                sunken: hex(0xe3eaf4),
                hover: hex(0xe1e9f6),
                active: hex(0xd3e1f6),
                line: hex(0xd4deed),
                line_soft: hex(0xe6ecf5),
                line_strong: hex(0xafbfd7),
                text: hex(0x182337),
                text_muted: hex(0x40516b),
                text_faint: hex(0x526079),
                accent: hex(0x175cd3),
                accent_hover: hex(0x124fb9),
                accent_active: hex(0x103e95),
                accent_soft: hex(0xe3eeff),
                accent_text: hex(0x124da9),
                on_accent: hex(0xffffff),
                selection: alpha(0x2674e8, 0.15),
                text_selection: hex(0xb4d6ff),
                zebra: hex(0xf5f8fc),
                ok: hex(0x087054),
                warn: hex(0x924707),
                danger: hex(0xbd273f),
                info: hex(0x1656ad),
                ok_soft: hex(0xe0f6ec),
                warn_soft: hex(0xfff1d9),
                danger_soft: hex(0xffe9ed),
                badge: hex(0xe6ecf6),
                scrim: alpha(0x090c14, 0.38),
                scrim_soft: alpha(0x090c14, 0.22),
                dark: false,
            },
            (ThemePreset::Studio, true) => Self {
                // Studio 深色以深墨蓝区分画布和工具区。
                surface: hex(0x101825),
                chrome: hex(0x182234),
                rail: hex(0x0c1422),
                raised: hex(0x202e43),
                sunken: hex(0x0b1220),
                hover: hex(0x223552),
                active: hex(0x2b405e),
                line: hex(0x30435f),
                line_soft: hex(0x213046),
                line_strong: hex(0x4c6383),
                text: hex(0xe2ebf7),
                text_muted: hex(0xb2c3dc),
                text_faint: hex(0xa1b4cf),
                accent: hex(0x306ad7),
                accent_hover: hex(0x245ac2),
                accent_active: hex(0x1d4da6),
                accent_soft: hex(0x1a3257),
                accent_text: hex(0x95c4ff),
                on_accent: hex(0xffffff),
                selection: alpha(0x508eff, 0.27),
                text_selection: hex(0x234575),
                zebra: hex(0x141e2d),
                ok: hex(0x51d9ab),
                warn: hex(0xffbe63),
                danger: hex(0xff899a),
                info: hex(0x88c0ff),
                ok_soft: hex(0x0e332f),
                warn_soft: hex(0x392914),
                danger_soft: hex(0x401f32),
                badge: hex(0x263448),
                scrim: alpha(0x000000, 0.58),
                scrim_soft: alpha(0x000000, 0.38),
                dark: true,
            },
            (ThemePreset::Linen, false) => Self {
                // 暖纸炭墨浅色：低蓝光暖米纸面 + 松石青主色。
                surface: hex(0xfbf9f5),
                chrome: hex(0xf2efe9),
                rail: hex(0xebe7df),
                raised: hex(0xfffefb),
                sunken: hex(0xe8e4dc),
                hover: hex(0xe6e1d7),
                active: hex(0xdcd6ca),
                line: hex(0xded9ce),
                line_soft: hex(0xebe7de),
                line_strong: hex(0xc4bdb0),
                text: hex(0x1c1a17),
                text_muted: hex(0x544f47),
                text_faint: hex(0x5e584f),
                accent: hex(0x1d6f63),
                accent_hover: hex(0x175f54),
                accent_active: hex(0x124e45),
                accent_soft: hex(0xe4f2ef),
                accent_text: hex(0x165c52),
                on_accent: hex(0xffffff),
                selection: alpha(0x1d6f63, 0.15),
                text_selection: hex(0xa4e1d6),
                zebra: hex(0xf5f2ec),
                ok: hex(0x157046),
                warn: hex(0x965106),
                danger: hex(0xbf2c37),
                info: hex(0x1f5b8f),
                ok_soft: hex(0xe6f4ec),
                warn_soft: hex(0xfcf1df),
                danger_soft: hex(0xfcebed),
                badge: hex(0xe9e5dd),
                scrim: alpha(0x12100d, 0.36),
                scrim_soft: alpha(0x12100d, 0.22),
                dark: false,
            },
            (ThemePreset::Linen, true) => Self {
                // 暖纸炭墨深色：温润深炭墨 + 松石青主色。
                surface: hex(0x12110f),
                chrome: hex(0x191714),
                rail: hex(0x0f0e0c),
                raised: hex(0x22201c),
                sunken: hex(0x0c0b09),
                hover: hex(0x2a2722),
                active: hex(0x34302a),
                line: hex(0x312e28),
                line_soft: hex(0x23201c),
                line_strong: hex(0x4a453d),
                text: hex(0xf3f0ea),
                text_muted: hex(0xc0b9ad),
                text_faint: hex(0xafa89c),
                accent: hex(0x228275),
                accent_hover: hex(0x1c7166),
                accent_active: hex(0x176056),
                accent_soft: hex(0x142c29),
                accent_text: hex(0x78d9cb),
                on_accent: hex(0xffffff),
                selection: alpha(0x2ba091, 0.27),
                text_selection: hex(0x134c48),
                zebra: hex(0x161512),
                ok: hex(0x3dd69a),
                warn: hex(0xf3b948),
                danger: hex(0xf4767b),
                info: hex(0x7db3f5),
                ok_soft: hex(0x152b22),
                warn_soft: hex(0x322614),
                danger_soft: hex(0x371c1f),
                badge: hex(0x24211d),
                scrim: alpha(0x000000, 0.56),
                scrim_soft: alpha(0x000000, 0.38),
                dark: true,
            },
            (ThemePreset::Mist, false) => Self {
                // 冷雾石板浅色：冷雾石板灰 + 海洋青主色。
                surface: hex(0xf9fbfd),
                chrome: hex(0xf0f4f7),
                rail: hex(0xe8eff4),
                raised: hex(0xffffff),
                sunken: hex(0xe4ebf0),
                hover: hex(0xe1e9ef),
                active: hex(0xd5e0e8),
                line: hex(0xd6e0e7),
                line_soft: hex(0xe7eef3),
                line_strong: hex(0xbac8d3),
                text: hex(0x121b22),
                text_muted: hex(0x445460),
                text_faint: hex(0x4e5f6d),
                accent: hex(0x0f6d82),
                accent_hover: hex(0x0c5e70),
                accent_active: hex(0x094e5e),
                accent_soft: hex(0xe4f3f7),
                accent_text: hex(0x0b5a6c),
                on_accent: hex(0xffffff),
                selection: alpha(0x0f6d82, 0.15),
                text_selection: hex(0xa7dff5),
                zebra: hex(0xf3f7fa),
                ok: hex(0x127147),
                warn: hex(0x945005),
                danger: hex(0xc22a38),
                info: hex(0x155d96),
                ok_soft: hex(0xe5f5ee),
                warn_soft: hex(0xfdf2e0),
                danger_soft: hex(0xfdebef),
                badge: hex(0xe6edf2),
                scrim: alpha(0x071017, 0.36),
                scrim_soft: alpha(0x071017, 0.22),
                dark: false,
            },
            (ThemePreset::Mist, true) => Self {
                // 冷雾石板深色：深海石板黑 + 海洋青主色。
                surface: hex(0x0e1419),
                chrome: hex(0x141c23),
                rail: hex(0x0b1015),
                raised: hex(0x1b252f),
                sunken: hex(0x090d11),
                hover: hex(0x222f3b),
                active: hex(0x2b3a49),
                line: hex(0x293744),
                line_soft: hex(0x1c2731),
                line_strong: hex(0x405365),
                text: hex(0xedf3f7),
                text_muted: hex(0xb0c1cf),
                text_faint: hex(0xa1b4c4),
                accent: hex(0x1a8198),
                accent_hover: hex(0x157186),
                accent_active: hex(0x116073),
                accent_soft: hex(0x122b36),
                accent_text: hex(0x74d6ec),
                on_accent: hex(0xffffff),
                selection: alpha(0x289db8, 0.27),
                text_selection: hex(0x114963),
                zebra: hex(0x121920),
                ok: hex(0x34d399),
                warn: hex(0xf5b841),
                danger: hex(0xf4717a),
                info: hex(0x79b8ff),
                ok_soft: hex(0x112b24),
                warn_soft: hex(0x302614),
                danger_soft: hex(0x361b23),
                badge: hex(0x1d2833),
                scrim: alpha(0x000000, 0.56),
                scrim_soft: alpha(0x000000, 0.38),
                dark: true,
            },
            (ThemePreset::Pine, false) => Self {
                // 森墨青玉浅色：柔玉白 + 翡翠绿主色。
                surface: hex(0xfafcf9),
                chrome: hex(0xf0f4f0),
                rail: hex(0xe8efe9),
                raised: hex(0xffffff),
                sunken: hex(0xe4ebe5),
                hover: hex(0xe1eae3),
                active: hex(0xd5e1d8),
                line: hex(0xd6e1d8),
                line_soft: hex(0xe7efe8),
                line_strong: hex(0xbac8bd),
                text: hex(0x141d17),
                text_muted: hex(0x46564b),
                text_faint: hex(0x506156),
                accent: hex(0x18744b),
                accent_hover: hex(0x13633f),
                accent_active: hex(0x0f5234),
                accent_soft: hex(0xe5f5ec),
                accent_text: hex(0x13603e),
                on_accent: hex(0xffffff),
                selection: alpha(0x18744b, 0.15),
                text_selection: hex(0xaae4c6),
                zebra: hex(0xf3f7f4),
                ok: hex(0x147147),
                warn: hex(0x955005),
                danger: hex(0xc22a37),
                info: hex(0x1d5d93),
                ok_soft: hex(0xe6f5ed),
                warn_soft: hex(0xfdf2e0),
                danger_soft: hex(0xfdebef),
                badge: hex(0xe6ede7),
                scrim: alpha(0x08120c, 0.36),
                scrim_soft: alpha(0x08120c, 0.22),
                dark: false,
            },
            (ThemePreset::Pine, true) => Self {
                // 森墨青玉深色：深松炭黑 + 翡翠绿主色。
                surface: hex(0x0e1511),
                chrome: hex(0x141d18),
                rail: hex(0x0b110d),
                raised: hex(0x1b2720),
                sunken: hex(0x090e0b),
                hover: hex(0x223128),
                active: hex(0x2b3d32),
                line: hex(0x28382e),
                line_soft: hex(0x1c2821),
                line_strong: hex(0x3f5447),
                text: hex(0xedf5f0),
                text_muted: hex(0xb1c3b7),
                text_faint: hex(0xa3b7aa),
                accent: hex(0x1d8759),
                accent_hover: hex(0x18764d),
                accent_active: hex(0x136441),
                accent_soft: hex(0x122c20),
                accent_text: hex(0x74e3b0),
                on_accent: hex(0xffffff),
                selection: alpha(0x2aa36e, 0.27),
                text_selection: hex(0x184c37),
                zebra: hex(0x121a15),
                ok: hex(0x3ee09c),
                warn: hex(0xf5b841),
                danger: hex(0xf4717a),
                info: hex(0x78b8ff),
                ok_soft: hex(0x122c21),
                warn_soft: hex(0x312614),
                danger_soft: hex(0x361b22),
                badge: hex(0x1d2922),
                scrim: alpha(0x000000, 0.56),
                scrim_soft: alpha(0x000000, 0.38),
                dark: true,
            },
        }
    }

    pub fn of(cx: &App) -> Self {
        Self::for_preset(active_preset(cx), cx.theme().is_dark())
    }
}

/// 将半透明叠色（如 `p.selection`）合成到不透明底色（如 `p.chrome`）上，得到视觉一致且完全不透明的表面色。
/// 用于浮在文字上方的悬停快捷按钮，避免半透明底透出下方截断的文字。
pub fn blend_opaque(base: Hsla, overlay: Hsla) -> Hsla {
    if overlay.a >= 0.999 {
        return overlay;
    }
    let b = base.to_rgb();
    let o = overlay.to_rgb();
    let a = o.a.clamp(0., 1.);
    let inv = 1. - a;
    let rgb = gpui_kit::Rgba {
        r: o.r * a + b.r * inv,
        g: o.g * a + b.g * inv,
        b: o.b * a + b.b * inv,
        a: 1.,
    };
    let mut out: Hsla = rgb.into();
    out.a = 1.;
    out
}

/// 当前生效的全局联动主题预设。
struct ActivePreset(ThemePreset);

impl gpui_kit::Global for ActivePreset {}

/// 读取当前全局联动主题预设（未初始化时默认 `ThemePreset::Studio`）。
pub fn active_preset(cx: &App) -> ThemePreset {
    cx.try_global::<ActivePreset>().map(|current| current.0).unwrap_or_default()
}

/// 切换明暗并把当前 `ThemePreset` 的品牌色板与 SQL 语法高亮原子写入组件库主题。
pub fn apply_theme(dark: bool, cx: &mut App) {
    let preset = active_preset(cx);
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let p = Palette::for_preset(preset, dark);
    let white = hex(0xffffff);
    let clear = hsla(0., 0., 0., 0.);
    Theme::update(cx, |theme| {
        brand(theme, &p, white, clear);
        theme.cursor_blink = caret_blink();
        apply_highlight_theme(theme, preset, &p);
    });
}

/// 光标静置多久后停止闪烁（保持可见）。闪烁每 500ms 通知一次编辑器，会连带整个工作台重新 prepaint/paint；
/// 停在桌面上不动的窗口（包括失焦、在后台的窗口）因此有持续的空闲 CPU（T4 实测 300 个标签时约 18%）。
/// 任何按键、点击或光标移动都会重新开始闪烁。
pub const CARET_IDLE_SECS: u64 = 8;

/// 全应用的光标闪烁策略：500ms 一闪，静置 `CARET_IDLE_SECS` 秒后停在可见状态。
pub fn caret_blink() -> gpui_kit::component::input::CursorBlink {
    gpui_kit::component::input::CursorBlink::default().with_idle_timeout(std::time::Duration::from_secs(CARET_IDLE_SECS))
}

/// 切换全局联动主题预设：原子刷写 `ActivePreset`、组件库 `brand()` 色板与编辑器 `highlight_theme`。
pub fn set_theme_preset(preset: ThemePreset, cx: &mut App) {
    let dark = cx.theme().is_dark();
    let expected_name = sql_theme_name(preset, dark);
    let preset_unchanged = cx.try_global::<ActivePreset>().is_some_and(|current| current.0 == preset);
    if preset_unchanged && cx.theme().highlight_theme.name == expected_name {
        return;
    }
    cx.set_global(ActivePreset(preset));
    let p = Palette::for_preset(preset, dark);
    let white = hex(0xffffff);
    let clear = hsla(0., 0., 0., 0.);
    Theme::update(cx, |theme| {
        brand(theme, &p, white, clear);
        apply_highlight_theme(theme, preset, &p);
    });
}

/// 设置页改了主题预设 / 编辑器配色：兼容旧入口，直接驱动 `set_theme_preset`。
pub fn set_editor_surface(editor_theme: &str, cx: &mut App) {
    set_theme_preset(ThemePreset::parse(editor_theme), cx);
}

/// 把当前 `ThemePreset` 的编辑器底色、行号栏、当前行高亮与联动 SQL 语法高亮写入 `theme.highlight_theme`。
fn apply_highlight_theme(theme: &mut Theme, preset: ThemePreset, p: &Palette) {
    let (bg_hex, fg_hex) = preset.surface_and_text_hex(p.dark);
    let background = hex(bg_hex);
    let foreground = hex(fg_hex);
    let active_line = p.accent.opacity(if p.dark { 0.10 } else { 0.045 });
    let theme_name = sql_theme_name(preset, p.dark);
    let mut highlight = (*theme.highlight_theme).clone();
    highlight.name = theme_name;
    highlight.style.editor_background = Some(background);
    highlight.style.editor_gutter_background = Some(background);
    highlight.style.editor_foreground = Some(foreground);
    highlight.style.editor_active_line = Some(active_line);
    highlight.style.editor_line_number = Some(p.text_faint);
    highlight.style.editor_active_line_number = Some(p.accent_text);
    apply_sql_syntax(&mut highlight.style.syntax, preset, p.dark);
    theme.highlight_theme = Arc::new(highlight);
}

fn sql_theme_name(preset: ThemePreset, dark: bool) -> String {
    format!("rillsql-sql-{}-{}", preset.code(), if dark { "dark" } else { "light" })
}

/// SQL 语法里要彼此区分的记号种类，以及它们在浅/深两套配色里的颜色。
/// 4 套 `ThemePreset` 各自配备独立协调且通过 WCAG AA（≥ 4.5:1）与区分度（RGB ≥ 60）校验的语法色板。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqlTokenColor {
    /// 高亮主题里的记号名（tree-sitter 捕获名的前缀）。
    pub scope: &'static str,
    pub light: u32,
    pub dark: u32,
    pub bold: bool,
    pub italic: bool,
}

const SQL_TOKENS_STUDIO: &[SqlTokenColor] = &[
    SqlTokenColor { scope: "keyword", light: 0x134eb3, dark: 0x83c9ff, bold: true, italic: false },
    SqlTokenColor { scope: "function", light: 0x6b28bc, dark: 0xd2a8ff, bold: false, italic: false },
    SqlTokenColor { scope: "type", light: 0x9a3412, dark: 0xffb86c, bold: false, italic: false },
    SqlTokenColor { scope: "string", light: 0x07654c, dark: 0x6ee7b7, bold: false, italic: false },
    SqlTokenColor { scope: "number", light: 0xaa2347, dark: 0xff9b88, bold: false, italic: false },
    SqlTokenColor { scope: "boolean", light: 0xb1181a, dark: 0xff9880, bold: false, italic: false },
    SqlTokenColor { scope: "comment", light: 0x545a68, dark: 0xaab5ba, bold: false, italic: true },
    SqlTokenColor { scope: "operator", light: 0x2e3440, dark: 0xc8cdd8, bold: false, italic: false },
    SqlTokenColor { scope: "punctuation", light: 0x454c59, dark: 0xb0b7c6, bold: false, italic: false },
    SqlTokenColor { scope: "variable", light: 0x182337, dark: 0xe2ebf7, bold: false, italic: false },
    SqlTokenColor { scope: "property", light: 0x182337, dark: 0xe2ebf7, bold: false, italic: false },
    SqlTokenColor { scope: "attribute", light: 0x9a3412, dark: 0xffb86c, bold: false, italic: false },
    SqlTokenColor { scope: "variable.special", light: 0x9816ab, dark: 0xfa95b5, bold: false, italic: false },
];

const SQL_TOKENS_LINEN: &[SqlTokenColor] = &[
    SqlTokenColor { scope: "keyword", light: 0x165c52, dark: 0x63d6c5, bold: true, italic: false },
    SqlTokenColor { scope: "function", light: 0x6e2ce1, dark: 0xd6a4ff, bold: false, italic: false },
    SqlTokenColor { scope: "type", light: 0x944410, dark: 0xf4b668, bold: false, italic: false },
    SqlTokenColor { scope: "string", light: 0x3f6212, dark: 0xa9db74, bold: false, italic: false },
    SqlTokenColor { scope: "number", light: 0xb02118, dark: 0xff9876, bold: false, italic: false },
    SqlTokenColor { scope: "boolean", light: 0xb02118, dark: 0xff9876, bold: false, italic: false },
    SqlTokenColor { scope: "comment", light: 0x5e584f, dark: 0xb4b3a3, bold: false, italic: true },
    SqlTokenColor { scope: "operator", light: 0x3b352d, dark: 0xd4cdc1, bold: false, italic: false },
    SqlTokenColor { scope: "punctuation", light: 0x524b41, dark: 0xbbb3a6, bold: false, italic: false },
    SqlTokenColor { scope: "variable", light: 0x1c1a17, dark: 0xf3f0ea, bold: false, italic: false },
    SqlTokenColor { scope: "property", light: 0x1c1a17, dark: 0xf3f0ea, bold: false, italic: false },
    SqlTokenColor { scope: "attribute", light: 0x944410, dark: 0xf4b668, bold: false, italic: false },
    SqlTokenColor { scope: "variable.special", light: 0x9d174d, dark: 0xf795ba, bold: false, italic: false },
];

const SQL_TOKENS_MIST: &[SqlTokenColor] = &[
    SqlTokenColor { scope: "keyword", light: 0x0b5a6c, dark: 0x62d1eb, bold: true, italic: false },
    SqlTokenColor { scope: "function", light: 0x5b3fd6, dark: 0xc4a7ff, bold: false, italic: false },
    SqlTokenColor { scope: "type", light: 0x9a3d12, dark: 0xfab770, bold: false, italic: false },
    SqlTokenColor { scope: "string", light: 0x206a1d, dark: 0x72e0a8, bold: false, italic: false },
    SqlTokenColor { scope: "number", light: 0xb51838, dark: 0xff9690, bold: false, italic: false },
    SqlTokenColor { scope: "boolean", light: 0xb51838, dark: 0xff9690, bold: false, italic: false },
    SqlTokenColor { scope: "comment", light: 0x4e5d6d, dark: 0x9fb6c0, bold: false, italic: true },
    SqlTokenColor { scope: "operator", light: 0x243644, dark: 0xc1d2df, bold: false, italic: false },
    SqlTokenColor { scope: "punctuation", light: 0x3b4e5e, dark: 0xa6bac9, bold: false, italic: false },
    SqlTokenColor { scope: "variable", light: 0x121b22, dark: 0xedf3f7, bold: false, italic: false },
    SqlTokenColor { scope: "property", light: 0x121b22, dark: 0xedf3f7, bold: false, italic: false },
    SqlTokenColor { scope: "attribute", light: 0x9a3d12, dark: 0xfab770, bold: false, italic: false },
    SqlTokenColor { scope: "variable.special", light: 0x9d1b8a, dark: 0xf890d4, bold: false, italic: false },
];

const SQL_TOKENS_PINE: &[SqlTokenColor] = &[
    SqlTokenColor { scope: "keyword", light: 0x13603e, dark: 0x6ae0a9, bold: true, italic: false },
    SqlTokenColor { scope: "function", light: 0x6938c7, dark: 0xd2a8ff, bold: false, italic: false },
    SqlTokenColor { scope: "type", light: 0x99420e, dark: 0xf6b96d, bold: false, italic: false },
    SqlTokenColor { scope: "string", light: 0x0f5f7c, dark: 0x74c7f5, bold: false, italic: false },
    SqlTokenColor { scope: "number", light: 0xb41b2c, dark: 0xff947e, bold: false, italic: false },
    SqlTokenColor { scope: "boolean", light: 0xb41b2c, dark: 0xff947e, bold: false, italic: false },
    SqlTokenColor { scope: "comment", light: 0x4e6156, dark: 0x9fb7a5, bold: false, italic: true },
    SqlTokenColor { scope: "operator", light: 0x28382d, dark: 0xc5d7cb, bold: false, italic: false },
    SqlTokenColor { scope: "punctuation", light: 0x3e5044, dark: 0xa9beb0, bold: false, italic: false },
    SqlTokenColor { scope: "variable", light: 0x141d17, dark: 0xedf5f0, bold: false, italic: false },
    SqlTokenColor { scope: "property", light: 0x141d17, dark: 0xedf5f0, bold: false, italic: false },
    SqlTokenColor { scope: "attribute", light: 0x99420e, dark: 0xf6b96d, bold: false, italic: false },
    SqlTokenColor { scope: "variable.special", light: 0x9c1b7b, dark: 0xf693ba, bold: false, italic: false },
];

/// 默认（Studio）SQL 语法色板；各预设的联动色板见 [`sql_token_colors`]。
#[allow(dead_code)]
pub const SQL_TOKEN_COLORS: &[SqlTokenColor] = SQL_TOKENS_STUDIO;

/// 返回指定主题预设的 13 档联动 SQL 语法色板。
pub fn sql_token_colors(preset: ThemePreset) -> &'static [SqlTokenColor] {
    match preset {
        ThemePreset::Studio => SQL_TOKENS_STUDIO,
        ThemePreset::Linen => SQL_TOKENS_LINEN,
        ThemePreset::Mist => SQL_TOKENS_MIST,
        ThemePreset::Pine => SQL_TOKENS_PINE,
    }
}

/// 一种记号在指定预设与明暗下的颜色。
#[cfg(test)]
pub fn sql_token_color_for(preset: ThemePreset, scope: &str, dark: bool) -> Option<u32> {
    sql_token_colors(preset)
        .iter()
        .find(|token| token.scope == scope)
        .map(|token| if dark { token.dark } else { token.light })
}

/// 一种记号在默认（Studio）主题与明暗下的颜色。
#[cfg(test)]
pub fn sql_token_color(scope: &str, dark: bool) -> Option<u32> {
    sql_token_color_for(ThemePreset::Studio, scope, dark)
}

fn theme_style(color: u32, bold: bool, italic: bool) -> Option<gpui_kit::component::highlighter::ThemeStyle> {
    let mut value = serde_json::json!({ "color": format!("#{color:06x}") });
    if bold {
        value["font_weight"] = serde_json::json!(700);
    }
    if italic {
        value["font_style"] = serde_json::json!("italic");
    }
    serde_json::from_value(value).ok()
}

/// 把对应 `ThemePreset` 的 SQL 配色写进高亮主题的语法颜色。
fn apply_sql_syntax(syntax: &mut gpui_kit::component::highlighter::SyntaxColors, preset: ThemePreset, dark: bool) {
    for token in sql_token_colors(preset) {
        let style = theme_style(if dark { token.dark } else { token.light }, token.bold, token.italic);
        let slot = match token.scope {
            "keyword" => &mut syntax.keyword,
            "function" => &mut syntax.function,
            "type" => &mut syntax.type_,
            "string" => &mut syntax.string,
            "number" => &mut syntax.number,
            "boolean" => &mut syntax.boolean,
            "comment" => &mut syntax.comment,
            "operator" => &mut syntax.operator,
            "punctuation" => &mut syntax.punctuation,
            "variable" => &mut syntax.variable,
            "property" => &mut syntax.property,
            "attribute" => &mut syntax.attribute,
            "variable.special" => &mut syntax.variable_special,
            _ => continue,
        };
        *slot = style;
    }
    syntax.constant = syntax.number;
    // 子类回退到父类时不能被组件库默认主题里的同名子项截走。
    syntax.punctuation_bracket = None;
    syntax.punctuation_delimiter = None;
    syntax.punctuation_list_marker = None;
    syntax.punctuation_special = None;
    syntax.comment_doc = None;
    syntax.string_escape = None;
    syntax.string_regex = None;
    syntax.string_special = None;
    syntax.string_special_symbol = None;
}

/// WCAG 2.x 相对亮度。
#[cfg(test)]
pub fn relative_luminance(color: u32) -> f64 {
    let channel = |shift: u32| {
        let value = ((color >> shift) & 0xff) as f64 / 255.0;
        if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// WCAG 2.x 对比度（1..=21）。
#[cfg(test)]
pub fn contrast_ratio(foreground: u32, background: u32) -> f64 {
    let (a, b) = (relative_luminance(foreground), relative_luminance(background));
    let (light, dark) = if a > b { (a, b) } else { (b, a) };
    (light + 0.05) / (dark + 0.05)
}

/// 当前高亮主题里某个记号的颜色（测试用）。
#[cfg(test)]
pub fn syntax_color(cx: &App, scope: &str) -> Option<Hsla> {
    use gpui_kit::component::input::HighlightStyleResolver as _;
    cx.theme().highlight_theme.style(scope).and_then(|style| style.color)
}

/// 行号栏当前的底色（测试用）：与编辑器正文的配色底色应当一致。
#[cfg(test)]
pub fn editor_gutter_background(cx: &App) -> Option<Hsla> {
    cx.theme().highlight_theme.style.editor_gutter_background
}

fn brand(theme: &mut Theme, p: &Palette, _white: Hsla, clear: Hsla) {
    let dark = p.dark;
    theme.font_size = px(TypeScale::MD);
    theme.mono_font_size = px(TypeScale::MD);
    // 组件库按钮、输入框用 radius（控件 6px），对话框、通知等浮层用 radius_lg（面板 10px）。
    theme.radius = px(Radius::CONTROL);
    // 桌面工具的滚动条常驻：表格、树、长列表一眼看得出还能往哪儿滚，不必先滚一下才出现。
    theme.scrollbar_mode = gpui_kit::component::scroll::ScrollbarMode::Always;
    theme.radius_lg = px(Radius::PANEL);
    let c = &mut theme.colors;
    c.background = p.surface;
    c.foreground = p.text;
    c.border = p.line;
    c.muted = p.chrome;
    c.muted_foreground = p.text_muted;
    c.primary = p.accent;
    c.primary_hover = p.accent_hover;
    c.primary_active = p.accent_active;
    c.primary_foreground = p.on_accent;
    c.button_primary = p.accent;
    c.button_primary_hover = p.accent_hover;
    c.button_primary_active = p.accent_active;
    c.button_primary_foreground = p.on_accent;
    c.secondary = if dark { p.raised } else { p.surface };
    c.secondary_hover = p.hover;
    c.secondary_active = p.active;
    c.secondary_foreground = p.text;
    c.button = if dark { p.raised } else { p.surface };
    c.button_hover = p.hover;
    c.button_active = p.active;
    c.button_foreground = p.text;
    c.accent = p.hover;
    c.accent_foreground = p.text;
    // 可编辑边界比容器分隔线更清晰，焦点和光标在暗色画布上仍可见。
    c.input = p.line_strong;
    c.ring = p.accent_text;
    c.caret = p.accent_text;
    c.selection = p.text_selection;
    c.danger = p.danger;
    c.success = p.ok;
    c.warning = p.warn;
    c.info = p.info;
    c.sidebar = p.chrome;
    c.sidebar_border = p.line_soft;
    c.sidebar_foreground = p.text;
    c.sidebar_accent = p.hover;
    c.sidebar_accent_foreground = p.text;
    c.sidebar_primary = p.accent;
    c.sidebar_primary_foreground = p.on_accent;
    c.title_bar = p.chrome;
    c.title_bar_border = p.line_soft;
    c.status_bar = p.chrome;
    c.status_bar_border = p.line_soft;
    c.tab_bar = p.chrome;
    c.tab = clear;
    c.tab_active = p.surface;
    c.tab_active_foreground = p.text;
    c.tab_foreground = p.text_muted;
    c.list = p.surface;
    c.list_hover = p.hover;
    c.list_active = p.selection;
    c.list_active_border = p.accent;
    c.list_even = p.zebra;
    c.list_head = p.chrome;
    c.table = p.surface;
    c.table_head = p.chrome;
    c.table_head_foreground = p.text_muted;
    c.table_hover = p.hover;
    c.table_active = p.selection;
    c.table_active_border = p.accent;
    c.table_even = p.zebra;
    c.table_row_border = p.line_soft;
    c.popover = p.raised;
    c.popover_foreground = p.text;
    c.link = p.accent_text;
    c.link_hover = p.accent;
    c.link_active = p.accent_active;
}

// ---------------------------------------------------------------- 字号与圆角

/// 字号刻度：规范 S4.1 的五档 `11 / 12 / 13 / 15 / 18` px。
/// 业务视图只用这里的档位，不写裸字号；`style_literals_follow_design_tokens` 扫描源码守住它。
pub struct TypeScale;

impl TypeScale {
    /// 分区标签、键帽、徽标、次要元信息。
    pub const XS: f32 = 11.;
    /// 默认 UI 字号：列表、表单、按钮、正文。
    pub const SM: f32 = 12.;
    /// 强调正文、对话框小标题、空态标题、代码预览。
    pub const MD: f32 = 13.;
    /// 面板与页面标题。
    pub const LG: f32 = 15.;
    /// 统计大数字（对比结果计数）。页面主标题不超过 16px（规范 S8.6），欢迎区品牌字用 `LG`。
    pub const XL: f32 = 18.;
}

/// 圆角：现代桌面工作台三档刻度 —— 标签 4px、控件 6px、面板/卡片/浮层 10px。
pub struct Radius;

impl Radius {
    /// 状态/环境标签（`kit::pill`、`kit::env_tag`）。
    pub const TAG: f32 = 4.;
    /// 按钮、列表行、标签、菜单项、分段项、输入类控件。
    pub const CONTROL: f32 = 6.;
    /// 面板、卡片、提示条、浮层、对话框、代码块。
    pub const PANEL: f32 = 10.;
}

/// 焦点环宽度：规范 S5.3 的 2px。
pub const FOCUS_RING_W: f32 = 2.;

/// 间距刻度：`2 / 4 / 6 / 8 / 12 / 16 / 24` px。业务视图的内边距、外边距与 gap 只取这里的档位；
/// `px_literals_stay_under_ratchet` 按视图目录统计裸 `px(n)`，只许下降。
pub struct Space;

impl Space {
    /// 零宽：弹性盒里允许收缩到零（`min_w(px(Space::ZERO))`），不计入间距刻度。
    pub const ZERO: f32 = 0.;
    /// 图标与文字之间、紧贴的徽标内边距。
    pub const XXS: f32 = 2.;
    /// 行内元素间距、chip 内边距。
    pub const XS: f32 = 4.;
    /// 控件内水平内边距。
    pub const SM: f32 = 6.;
    /// 默认 gap：工具条按钮之间、列表行内边距。
    pub const MD: f32 = 8.;
    /// 分组之间、浮层内边距。
    pub const LG: f32 = 12.;
    /// 区块之间。
    pub const XL: f32 = 16.;
    /// 页面级大段落之间。
    pub const XXL: f32 = 24.;

    pub const ALL: [f32; 7] = [Self::XXS, Self::XS, Self::SM, Self::MD, Self::LG, Self::XL, Self::XXL];
}

/// 固定几何的小控件尺寸：徽标与 chip 在不同行里宽高一致，列表才对得齐。
pub struct ControlSize;

impl ControlSize {
    #[allow(dead_code)] // 由 type_badge 使用。
    /// 类型徽标固定宽度（Redis 类型、字段类型）：最长的 `stream` / `ZSET` 也不撑宽。
    pub const BADGE_W: f32 = 44.;
    /// 选择器弹层的最小 / 最大宽度。
    pub const PICKER_MIN_W: f32 = 240.;
    pub const PICKER_MAX_W: f32 = 420.;
    /// 标签列表弹层的最小 / 最大宽度：标题、环境与“连接 / 库”路径放得下，路径在关闭按钮前省略。
    pub const TAB_PICKER_MIN_W: f32 = 360.;
    pub const TAB_PICKER_MAX_W: f32 = 480.;
    /// 选择器弹层与窗口边缘之间至少留的距离。
    pub const POPOVER_MARGIN: f32 = 8.;
    /// 日期时间选择器里一格日期的边长；7 格一行即选择器宽度，月份/年份网格按同一宽度三等分。
    /// 32 时 7 格宽 224，时间行（图标 + 3×36 + 54 + 分隔）放得下。
    pub const DATE_CELL: f32 = 32.;
    /// 时间段（时/分/秒）输入框宽度；毫秒段按位数加宽。小号输入框左右内边距后要放下两位宽数字（30 会把 09 截成 0…）。
    pub const TIME_SEGMENT_W: f32 = 36.;
    /// 表单里单个名称类输入框的最小 / 最大宽度（索引名、注释）。
    pub const FORM_MIN_W: f32 = 200.;
    pub const FORM_MAX_W: f32 = 360.;
    /// 索引列 chip 里前缀长度输入框的宽度（四五位数字）。
    pub const PREFIX_W: f32 = 56.;
}

// ---------------------------------------------------------------- 四态

/// 自定义可点元素的四态样式。数值只由色板与是否禁用决定，
/// `interactive` 照此绘制，测试也直接断言这一份值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InteractionStyle {
    pub hover_bg: Option<Hsla>,
    pub active_bg: Option<Hsla>,
    /// 键盘聚焦时的焦点环颜色；禁用时为 None（不可聚焦）。
    pub ring: Option<Hsla>,
    pub ring_width: f32,
    pub opacity: f32,
    pub focusable: bool,
}

pub fn interaction_style(p: &Palette, disabled: bool) -> InteractionStyle {
    if disabled {
        InteractionStyle { hover_bg: None, active_bg: None, ring: None, ring_width: 0., opacity: 0.55, focusable: false }
    } else {
        InteractionStyle { hover_bg: Some(p.hover), active_bg: Some(p.active), ring: Some(p.accent_text), ring_width: FOCUS_RING_W, opacity: 1., focusable: true }
    }
}

/// 给自定义可点元素统一加 hover / active / focus-visible（2px 焦点环）/ disabled 四态。
/// 可用时成为 Tab 停靠点，键盘聚焦才出焦点环（鼠标点击不出）；禁用时去掉 hover/active、
/// 降低不透明度、光标改为 not-allowed，并且不可聚焦。
pub fn interactive<E>(element: E, p: &Palette, disabled: bool) -> E
where
    E: gpui_kit::StatefulInteractiveElement + gpui_kit::Styled,
{
    let style = interaction_style(p, disabled);
    let mut element = interactive_states(element, p, disabled);
    if let Some(bg) = style.hover_bg {
        element = element.hover(move |s| s.bg(bg));
    }
    element
}

/// 同 `interactive`，但 hover 由调用方自己定义（例如分段控件里未选项只提亮文字）。
pub fn interactive_states<E>(element: E, p: &Palette, disabled: bool) -> E
where
    E: gpui_kit::StatefulInteractiveElement + gpui_kit::Styled,
{
    apply_interaction_style(element, interaction_style(p, disabled))
}

fn apply_interaction_style<E>(element: E, style: InteractionStyle) -> E
where
    E: gpui_kit::StatefulInteractiveElement + gpui_kit::Styled,
{
    let mut element = element.opacity(style.opacity);
    if !style.focusable {
        return element.cursor_not_allowed();
    }
    // 可聚焦的 div 被鼠标按下时会把键盘焦点抢到自己身上。这些元素只为键盘 Tab 可达才设 tab_index，
    // 鼠标点击不应让网格、编辑器或对象树丢掉焦点：按下时 prevent_default 抑制这次转移（点击照常触发）。
    element = element
        .cursor_pointer()
        .tab_index(0)
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| window.prevent_default());
    if let Some(bg) = style.active_bg {
        element = element.active(move |s| s.bg(bg));
    }
    if let Some(ring) = style.ring {
        let width = style.ring_width;
        element = element.focus_visible(move |s| s.shadow(vec![focus_ring(ring, width)]));
    }
    element
}

/// 焦点环：元素内侧一圈 `width` 宽的实线（inset 阴影，无模糊）。
/// 内侧阴影画在背景之上、子元素之下，只着色边缘 `width` 宽的一圈；外侧投影在没有背景的元素上
/// 会把整块区域涂成强调色（投影本身是一块实心矩形，只靠不透明背景遮住中间），所以不用。
pub fn focus_ring(color: Hsla, width: f32) -> gpui_kit::BoxShadow {
    gpui_kit::BoxShadow { color, offset: gpui_kit::point(px(0.), px(0.)), blur_radius: px(0.), spread_radius: px(width), inset: true }
}

/// 列表容器管的行（对象树、命令面板、右键菜单、连接/历史列表）：键盘焦点在容器上，
/// 当前行用选中底色表达（规范 S5.2 Listbox 的 activedescendant 做法），行本身不抢焦点。
/// 这里只补按下反馈与光标；hover 仍由调用方按是否选中决定。
pub fn row_states<E>(element: E, p: &Palette) -> E
where
    E: gpui_kit::StatefulInteractiveElement + gpui_kit::Styled,
{
    let active = p.active;
    element.cursor_pointer().active(move |s| s.bg(active))
}

// ---------------------------------------------------------------- 控件几何

/// 图标尺寸三档，与 `TypeScale` 的字号搭配使用；业务页不再写 13/14/16 这类裸值。
pub struct IconSize;

impl IconSize {
    /// 行内动作（页签关闭、行尾图标）：与 12px 正文同排。
    pub const INLINE: f32 = 12.;
    /// 控件内图标（页签类型图标、工具条按钮）：与 12–13px 文字同排。
    pub const CONTROL: f32 = 14.;
    /// 活动栏与空态的大图标。
    pub const RAIL: f32 = 18.;
}

/// 分隔线粗细（`border_1` 等）。
pub const HAIRLINE: f32 = 1.;

/// 纯图标动作的方形点击区域三档。点击区域与图标尺寸分开取值：
/// 图标可以画小，命中范围不能跟着缩到点不中。
pub struct HitArea;

impl HitArea {
    /// 页签关闭、行内尾部动作。
    pub const INLINE: f32 = 20.;
    /// 工具条与页签条尾部的紧凑动作（新建页签）。
    pub const CONTROL: f32 = 26.;
    /// 活动栏。
    pub const RAIL: f32 = 38.;
}

/// 按点击区域取图标档，同一排的图标视觉大小一致。
pub fn icon_size_for(hit: f32) -> f32 {
    if hit >= HitArea::RAIL {
        IconSize::RAIL
    } else if hit >= HitArea::CONTROL {
        IconSize::CONTROL
    } else {
        IconSize::INLINE
    }
}

/// 控件内文字行高：字号 × 1.25 向上取整。
/// 显式给行高后，文字行盒与同排图标、附属动作共用同一个垂直中心，不随字体默认行距漂浮。
pub fn line_height(size: f32) -> f32 {
    (size * 1.25).ceil()
}

/// 控件内的一段文字：字号、字重、颜色与行高一次设好。
/// 调用方只给 `TypeScale` 档位（扫描测试守住），行高与基线由这里统一。
pub fn control_text(text: impl Into<SharedString>, size: f32, weight: FontWeight, color: Hsla) -> gpui_kit::Div {
    div().text_size(px(size)).line_height(px(line_height(size))).font_weight(weight).text_color(color).child(text.into())
}

/// 纯图标动作：固定点击区域、按区域取的图标、hover/pressed/focus/disabled 四态、
/// tooltip 与无障碍名称。页签关闭、页签条新建和工具条图标都走这里，
/// 不再由各页面拼 `Button` 的尺寸档，也不再各写一套命中范围。
///
/// 四态统一走 `interactive`（而非只挂按下态的 `interactive_states`）：悬停有背景反馈，
/// 禁用时 hover/active/focus 一起消失、不成为 Tab 停靠点、也不挂点击。
/// 全应用只有这一处拼纯图标动作的几何与状态：页签关闭、页签条新建、工具条和行尾图标都走这里。
#[allow(clippy::too_many_arguments)]
fn icon_action_base(
    id: impl Into<ElementId>,
    name: IconName,
    label: impl Into<SharedString>,
    hit: f32,
    color: Hsla,
    p: &Palette,
    disabled: bool,
    selected: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let label = label.into();
    // 选中的纯图标动作自己持有强调浅底，用不带 hover 的那条交互路径：
    // 悬停换底会把选中底盖掉，让"当前项"看起来变成普通项。
    let base = if selected {
        interactive_states(div().id(id), p, disabled).bg(p.accent_soft)
    } else {
        interactive(div().id(id), p, disabled)
    };
    base.role(gpui_kit::Role::Button)
        .aria_label(label.clone())
        // 选中态是开关/当前项的语义：读屏与测试按 aria-selected 判断，而不是靠底色。
        .when(selected, |this| this.aria_selected(true))
        .tooltip_text(label)
        .flex_none()
        .size(px(hit))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(Radius::CONTROL))
        .child(icon(name, icon_size_for(hit), color))
        .when(!disabled, |this| this.on_click(on_click))
}

#[allow(clippy::too_many_arguments)]
pub fn icon_action(
    id: impl Into<ElementId>,
    name: IconName,
    label: impl Into<SharedString>,
    hit: f32,
    color: Hsla,
    p: &Palette,
    disabled: bool,
    selected: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement + gpui_kit::StatefulInteractiveElement + gpui_kit::Styled {
    icon_action_base(id, name, label, hit, color, p, disabled, selected, on_click).test_support()
}

// ---------------------------------------------------------------- 尺寸指标

/// 视口窄于这个宽度时，水平页边距收到紧凑档，避免把内容挤出屏幕。
pub const NARROW_PAGE_WIDTH: f32 = 760.;

/// 外壳与页面的尺寸指标。只由密度决定，绘制与模型布局共用这一份值，
/// 不再让页面各自保留一套高度常量。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    /// 树、列表、标签行高度。
    pub row_h: f32,
    /// 对象树行高度。
    pub tree_row_h: f32,
    /// 上下文菜单 / 浮层行高度。
    pub menu_row_h: f32,
    /// 分段控件与紧凑按钮高度。
    pub control_h: f32,
    pub topbar_h: f32,
    pub tabs_h: f32,
    pub status_h: f32,
    /// 根节点内边距，与 `WorkbenchModel::painted` 共用。
    pub pad: f32,
    /// 页面内容左右内边距。
    pub page_pad: f32,
    /// 页面内容上下内边距。
    pub page_pad_y: f32,
    /// 列表行的上下内边距。
    pub row_pad_y: f32,
}

impl Metrics {
    /// 规范 S2.2 / S9：紧凑密度为 行 26 / 树 23 / 控件 26。
    pub fn compact() -> Self {
        Self {
            row_h: 26.,
            tree_row_h: 23.,
            menu_row_h: 24.,
            control_h: 26.,
            topbar_h: 38.,
            tabs_h: 32.,
            status_h: 24.,
            pad: 4.,
            page_pad: 16.,
            page_pad_y: 14.,
            row_pad_y: 5.,
        }
    }

    /// 规范 S9：标准密度为 行 32 / 树 30 / 控件 30。
    pub fn standard() -> Self {
        Self {
            row_h: 32.,
            tree_row_h: 28.,
            menu_row_h: 28.,
            control_h: 30.,
            topbar_h: 42.,
            tabs_h: 36.,
            status_h: 26.,
            pad: 8.,
            page_pad: 20.,
            page_pad_y: 18.,
            row_pad_y: 7.,
        }
    }

    /// 当前外壳密度。外壳每帧把自己的密度发布到这里，子视图像取色板一样取尺寸，
    /// 不必逐个实体下发；没发布过（独立测试窗口）时取默认的紧凑密度（规范 S9）。
    pub fn of(cx: &App) -> Self {
        cx.try_global::<DensityMetrics>().map(|global| global.0).unwrap_or_else(Self::compact)
    }

    /// 发布密度；变了返回 true，调用方据此通知子视图重绘。
    pub fn publish(self, cx: &mut App) -> bool {
        FIELD_H.with(|cell| cell.set(self.control_h));
        if cx.try_global::<DensityMetrics>().is_some_and(|global| global.0 == self) {
            return false;
        }
        cx.set_global(DensityMetrics(self));
        true
    }

    /// 页面工具条（查询工具条、Mongo/Redis 顶栏）：标准 42。
    pub fn toolbar_h(&self) -> f32 {
        self.topbar_h - 2.
    }

    /// 区块标题栏（结果头、记录视图头、列表表头）：紧凑 30（规范 S7.2 结果头）、标准 34。
    pub fn bar_h(&self) -> f32 {
        self.tabs_h - 2.
    }

    /// 网格工具条（含查找框）：标准 40。
    pub fn tools_h(&self) -> f32 {
        self.topbar_h - 4.
    }

    /// 细条（选区统计、提示条）：标准 22。
    pub fn strip_h(&self) -> f32 {
        self.status_h - 4.
    }

    pub fn relaxed() -> Self {
        Self {
            row_h: 40.,
            tree_row_h: 36.,
            menu_row_h: 34.,
            control_h: 34.,
            topbar_h: 46.,
            tabs_h: 40.,
            status_h: 28.,
            pad: 12.,
            page_pad: 26.,
            page_pad_y: 24.,
            row_pad_y: 9.,
        }
    }

    /// 分栏内边距：紧凑 10 / 标准 12 / 宽松 16。
    pub fn pane_pad(&self) -> f32 {
        self.by_density(10., 12., 16.)
    }

    /// 区块间距：紧凑 12 / 标准 16 / 宽松 20。
    pub fn section_gap(&self) -> f32 {
        self.by_density(12., 16., 20.)
    }

    /// 卡片内边距：紧凑 12 / 标准 14 / 宽松 18。
    pub fn card_pad(&self) -> f32 {
        self.by_density(12., 14., 18.)
    }

    /// 次级页统一页头高度：紧凑 42 / 标准 48 / 宽松 54。
    pub fn header_h(&self) -> f32 {
        self.by_density(42., 48., 54.)
    }

    /// chip 与筛选胶囊高度：紧凑 20 / 标准 22 / 宽松 24。
    pub fn chip_h(&self) -> f32 {
        self.by_density(20., 22., 24.)
    }

    /// 类型徽标高度：紧凑 16 / 标准 18 / 宽松 20。总比所在行矮一截，不顶边。
    pub fn badge_h(&self) -> f32 {
        self.by_density(16., 18., 20.)
    }

    /// 数据网格的行高与表头高：紧凑 24 / 标准 28 / 宽松 36。
    pub fn grid_row_h(&self) -> f32 {
        self.by_density(24., 28., 36.)
    }

    /// 只读表格与键列表的行高：与列表行同档。
    pub fn table_row_h(&self) -> f32 {
        self.row_h
    }

    /// 输入框、选择器搜索框高度：与控件同档。
    pub fn input_h(&self) -> f32 {
        self.control_h
    }

    /// 间距按密度映射：紧凑与标准取刻度本身，宽松上调一档（到 [`Space::XXL`] 封顶）。
    /// 不在刻度上的值先向上吸附到最近的一档。
    pub fn space(&self, step: f32) -> f32 {
        let shift = self.by_density(0., 0., 1.) as usize;
        let at = Space::ALL.iter().position(|value| *value >= step).unwrap_or(Space::ALL.len() - 1);
        Space::ALL[(at + shift).min(Space::ALL.len() - 1)]
    }

    /// 水平页边距。视口窄于 [`NARROW_PAGE_WIDTH`] 时钳到紧凑档，不改垂直边距。
    pub fn page_pad_for(&self, viewport_width: f32) -> f32 {
        if viewport_width < NARROW_PAGE_WIDTH {
            self.page_pad.min(Self::compact().page_pad)
        } else {
            self.page_pad
        }
    }

    /// 拷贝一份指标，只把水平页边距按视口钳制。调用方继续读 `page_pad` 即可。
    pub fn for_viewport(self, viewport_width: f32) -> Self {
        let mut metrics = self;
        metrics.page_pad = self.page_pad_for(viewport_width);
        metrics
    }

    fn by_density(&self, compact: f32, standard: f32, relaxed: f32) -> f32 {
        if self.row_h < 32. {
            compact
        } else if self.row_h < 40. {
            standard
        } else {
            relaxed
        }
    }
}

struct DensityMetrics(Metrics);

impl gpui_kit::Global for DensityMetrics {}

// ---------------------------------------------------------------- 引擎与环境

/// 引擎缩写与品牌色（由适配器 EngineMeta 提供）。只做识别，不做商标；认不出的名字用通用灰色 DB。
pub fn engine_mark(engine: &str) -> (&'static str, u32) {
    crate::adapters::registry::parse_loose(engine)
        .map(|engine| crate::adapters::adapter(engine).meta().mark())
        .unwrap_or(("DB", 0x64748b))
}

/// 引擎显示名（由适配器 EngineMeta 提供）；认不出的名字显示 Database。
pub fn engine_label(engine: &str) -> &'static str {
    crate::adapters::registry::parse_loose(engine).map(|engine| crate::adapters::adapter(engine).meta().label()).unwrap_or("Database")
}

/// 圆角方块里的两字母引擎徽标：柔和微透底 + 清晰品牌描边与色相，比纯色大红大绿块更精致现代。
pub fn engine_badge(engine: &str, size: f32) -> AnyElement {
    let (abbr, color) = engine_mark(engine);
    let solid = hex(color);
    let soft = alpha(color, 0.14);
    let border = alpha(color, 0.28);
    div()
        .flex_none()
        .size(px(size))
        .rounded(px((size / 4.).max(3.)))
        .bg(soft)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .text_color(solid)
        .text_size(px((size * 0.42).max(8.)))
        .font_weight(FontWeight::BOLD)
        .child(abbr)
        .into_any_element()
}

/// 环境安全语义色带与柔和底色：仅在识别到环境语义（prod/test/dev/info）时返回 `Some((主色, 柔和底))`，
/// 无环境标签或默认本地连接返回 `None`，避免渲染多余占位装饰。
pub fn env_tint(env: &str, p: &Palette) -> Option<(Hsla, Hsla)> {
    match env.trim().to_ascii_lowercase().as_str() {
        "prod" | "production" => Some((p.danger, p.danger_soft)),
        "test" | "staging" => Some((p.warn, p.warn_soft)),
        "dev" | "development" => Some((p.ok, p.ok_soft)),
        "info" => Some((p.info, p.info.opacity(0.14))),
        _ => None,
    }
}

/// 顶部 2px 环境安全细色带：用于工作区活动页签、连接卡片与查询目标胶囊；无环境标签时返回 `None`。
pub fn env_accent_bar(env: &str, p: &Palette) -> Option<AnyElement> {
    let (color, _) = env_tint(env, p)?;
    Some(
        div()
            .absolute()
            .top_0()
            .left(px(Space::SM))
            .right(px(Space::SM))
            .h(px(2.))
            .rounded(px(Radius::TAG))
            .bg(color)
            .into_any_element(),
    )
}

/// 环境色：开发绿、测试黄、生产红、本地灰。
pub fn env_colors(env: &str, p: &Palette) -> (Hsla, Hsla) {
    env_tint(env, p).unwrap_or((p.text_muted, p.hover))
}

pub fn env_tag(env: &str, label: impl Into<SharedString>, p: &Palette) -> AnyElement {
    let (fg, bg) = env_colors(env, p);
    pill(label, fg, bg)
}

pub fn pill(label: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .h(px(19.))
        .rounded(px(Radius::TAG))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.14))
        .text_color(fg)
        .text_size(px(TypeScale::XS))
        .font_weight(FontWeight::MEDIUM)
        .flex()
        .items_center()
        .child(label.into())
        .into_any_element()
}

pub fn status_dot(color: Hsla) -> AnyElement {
    div().flex_none().size(px(7.)).rounded_full().bg(color).into_any_element()
}

// ---------------------------------------------------------------- 文字与布局

pub fn icon(name: IconName, size: f32, color: Hsla) -> Icon {
    Icon::new(name).size(px(size)).text_color(color)
}

/// 分区小标题：11px、加粗、弱色。
pub fn eyebrow(text: impl Into<SharedString>, p: &Palette) -> AnyElement {
    div()
        .text_size(px(TypeScale::XS))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_faint)
        .child(text.into())
        .into_any_element()
}

pub fn title(text: impl Into<SharedString>, size: f32, p: &Palette) -> AnyElement {
    div()
        .text_size(px(size))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text)
        .child(text.into())
        .into_any_element()
}

pub fn muted(text: impl Into<SharedString>, p: &Palette) -> AnyElement {
    div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(text.into()).into_any_element()
}

/// 普通分组保持平面，阴影只留给悬浮在内容上方的控件。
pub fn card(p: &Palette) -> gpui_kit::Div {
    div()
        .bg(p.raised)
        .border_1()
        .border_color(p.line)
        .rounded(px(Radius::PANEL))
}

/// 凹陷表面：圆角面板，底色比工作区、外壳和浮层都收进去一档。
pub fn sunken(p: &Palette) -> gpui_kit::Div {
    div().bg(p.sunken).border_1().border_color(p.line_soft).rounded(px(Radius::PANEL))
}

/// 等宽数字。行号、计数、耗时、分值走这里，避免位数变化时左右跳动。
pub fn metric_value(text: impl Into<SharedString>, p: &Palette) -> AnyElement {
    div()
        .text_size(px(TypeScale::SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text)
        .font_features(tabular_figures())
        .child(text.into())
        .into_any_element()
}

pub fn tabular_figures() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

/// 拖拽条携带的值。父容器用 `on_drag_move::<ResizeDrag>` 跟随宽度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizeDrag {
    pub key: SharedString,
}

struct ResizeGhost;

impl Render for ResizeGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

/// 约 6px 的纵向拖拽条：列调整光标，悬停或拖拽时画强调色细线，双击调用复位。
/// 拖拽已经在这条上开始；宽度更新挂在父容器的 `on_drag_move::<ResizeDrag>`。
pub fn resize_handle(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    dragging: bool,
    p: &Palette,
    on_reset: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let key = id.into();
    let group = key.clone();
    let accent = p.accent;
    let line = if dragging { p.accent } else { p.line_soft };
    div()
        .group(group.clone())
        .id(ElementId::Name(key.clone()))
        .test_support()
        .flex_none()
        .w(px(RESIZE_HANDLE_W))
        .h_full()
        .cursor_col_resize()
        .flex()
        .items_center()
        .justify_center()
        .role(gpui_kit::Role::Button)
        .aria_label(label)
        .child(div().w(px(if dragging { 2. } else { 1. })).h_full().bg(line).group_hover(group, move |style| style.w(px(2.)).bg(accent)))
        .on_drag(ResizeDrag { key }, |_drag, _offset, _window, cx| cx.new(|_| ResizeGhost))
        .on_click(move |event, window, cx| {
            if click_count(event) >= 2 {
                on_reset(event, window, cx);
            }
        })
}

fn click_count(event: &ClickEvent) -> usize {
    match event {
        ClickEvent::Mouse(mouse) => mouse.down.click_count.max(mouse.up.click_count),
        ClickEvent::Touch(touch) => touch.tap_count,
        ClickEvent::Keyboard(_) => 1,
    }
}

/// 纵向分隔条的命中宽度。
pub const RESIZE_HANDLE_W: f32 = 6.;

/// 三态语义（需求 R4 / 规范 S8.5 / S12.4）：同一份排版，只换语义、图标色调与文案。
/// 页面按场景选语义，不再各自发明另一套三态；三类文案必须不同 ——
/// 无数据说明这里将出现什么，无命中说明怎么调整条件，错误说明问题与纠正动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateKind {
    /// 无数据：这里还没有数据；主操作是添加入口。
    NoData,
    /// 用户操作无命中（筛选、搜索、目录过滤）；主操作是清除条件。
    NoMatch,
    /// 错误：读取或执行失败；主操作是重试。
    Error,
}

impl StateKind {
    /// 图标块的（前景, 底色）。三类靠色调区分，尺寸与位置完全一致。
    pub fn icon_colors(self, p: &Palette) -> (Hsla, Hsla) {
        match self {
            StateKind::NoData => (p.accent_text, p.accent_soft),
            StateKind::NoMatch => (p.text_muted, p.hover),
            StateKind::Error => (p.danger, p.danger_soft),
        }
    }

    fn block_id(self) -> &'static str {
        match self {
            StateKind::NoData => "empty-state",
            StateKind::NoMatch => "no-match-state",
            StateKind::Error => "error-state",
        }
    }

    fn detail_id(self) -> &'static str {
        match self {
            StateKind::Error => "error-state-detail",
            _ => "empty-state-detail",
        }
    }
}

/// 图标块的边长：规范 S8.5 的 16px 图标放在方形浅底里。
const STATE_ICON_BOX: f32 = 30.;
/// 主操作与说明同列贴齐。
pub const STATE_ACTION_INSET: f32 = 0.;
/// 说明文字的最大宽度：窄面板里按面板宽换行，宽页面里不拉成一整行。
pub const STATE_DETAIL_MAX_W: f32 = 360.;

/// 三态共用排版：左对齐成块（图标块 + 标题 + 说明 + 可选主操作），不居中、不保留内容区的表头骨架。
fn state_block(kind: StateKind, icon_name: IconName, heading: impl Into<SharedString>, detail: impl Into<SharedString>, p: &Palette, action: Option<AnyElement>) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    let (fg, bg) = kind.icon_colors(p);
    let mut block = div()
        .id(kind.block_id())
        .test_support()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(Space::MD))
        .px(px(Space::LG))
        .py(px(Space::LG))
        // 窄面板里也要能收窄：GPUI 文本的最小内容宽是整行宽，不写 min_w(0) 就会撑出面板。
        .min_w(px(0.))
        .max_w_full()
        .child(
            div()
                .min_w_0()
                .max_w_full()
                .flex()
                .items_center()
                .gap(px(Space::MD))
                .child(
                    div()
                        .flex_none()
                        .size(px(STATE_ICON_BOX))
                        .rounded(px(Radius::CONTROL))
                        .bg(bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(icon_name, IconSize::CONTROL, fg)),
                )
                .child(div().min_w_0().child(title(heading, TypeScale::MD, p))),
        )
        .child(
            div()
                .id(kind.detail_id())
                .test_support()
                .w_full()
                .max_w(px(STATE_DETAIL_MAX_W))
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                // R5：错误说明可以用鼠标选中并 ⌘C 复制（其余空态仍是普通文字）。
                .map(|this| {
                    let detail: SharedString = detail.into();
                    if kind == StateKind::Error {
                        this.child(selectable_text("state-detail-text", detail))
                    } else {
                        this.child(detail)
                    }
                }),
        );
    if let Some(action) = action {
        // 行容器按内容宽排列按钮：主操作是一个按钮，不被拉成整行宽的横条。
        block = block.child(div().id("state-action").test_support().w_full().pt(px(2.)).pl(px(STATE_ACTION_INSET)).flex().items_center().gap(px(8.)).child(action));
    }
    block
}

/// 空态（无数据）：左对齐成块，图标、标题、说明；主操作用 `empty_state_with_action`。
pub fn empty_state(icon_name: IconName, heading: impl Into<SharedString>, detail: impl Into<SharedString>, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::NoData, icon_name, heading, detail, p, None)
}

/// 无数据空态 + 上下文主操作（新建、添加、打开…）。空态替换内容区，不保留表头骨架。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn empty_state_with_action(icon_name: IconName, heading: impl Into<SharedString>, detail: impl Into<SharedString>, action: impl IntoElement, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::NoData, icon_name, heading, detail, p, Some(action.into_any_element()))
}

/// 无命中空态（筛选、搜索）：说明怎么调整条件，主操作通常是清除筛选。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn no_match_state(icon_name: IconName, heading: impl Into<SharedString>, detail: impl Into<SharedString>, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::NoMatch, icon_name, heading, detail, p, None)
}

/// 无命中空态 + 清除条件一类的下一步。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn no_match_state_with_action(icon_name: IconName, heading: impl Into<SharedString>, detail: impl Into<SharedString>, action: impl IntoElement, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::NoMatch, icon_name, heading, detail, p, Some(action.into_any_element()))
}

/// 可用鼠标选中、⌘C 复制的只读文字（错误、日志）：字号与颜色继承外层。
/// `id` 只需在最近的带 id 祖先内唯一。
pub fn selectable_text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> gpui_kit::base::SelectableText {
    gpui_kit::base::SelectableText::new(id, text)
}

/// 错误态：与空态同一排版，图标块换危险色。
pub fn error_state(heading: impl Into<SharedString>, detail: impl Into<SharedString>, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::Error, IconName::CircleAlert, heading, detail, p, None)
}

/// 错误态 + 重试一类的纠正动作。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn error_state_with_action(heading: impl Into<SharedString>, detail: impl Into<SharedString>, action: impl IntoElement, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    state_block(StateKind::Error, IconName::CircleAlert, heading, detail, p, Some(action.into_any_element()))
}

/// 首屏加载（整块）：居中的小号转圈 + 一行说明（规范 S8.5 三种状态之一）。加载优先于空态。
/// 能预估内容行结构时优先用 `skeleton_state`（骨架 + 增量内容），只有一次性整块读取才回落到这里。
pub fn loading_state(text: impl Into<SharedString>, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    div()
        .id("loading-state")
        .test_support()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .p(px(16.))
        .text_size(px(TypeScale::SM))
        .text_color(p.text_muted)
        .child(gpui_kit::component::spinner::Spinner::new().small().color(p.accent))
        .child(text.into())
}

/// 局部加载（行、节点、字段旁）：一行小号转圈，贴左、单行高，不占整块。
/// 局部刷新不整块换成 `loading_state`，页面也不用自己拼转圈加文字。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn inline_loading(text: impl Into<SharedString>, layout: &Metrics, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    div()
        .id("inline-loading")
        .test_support()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_h(px(layout.strip_h()))
        .text_size(px(TypeScale::XS))
        .text_color(p.text_muted)
        .child(gpui_kit::component::spinner::Spinner::new().small().color(p.accent))
        .child(text.into())
}

/// 首屏骨架：按当前密度排出的占位行，读到数据后逐行换成真实内容（增量），
/// 不用全屏转圈盖住整个工作台。占位块是静态色块，没有位移动画，减少动效时同样成立。
// 底座入口：本任务只提供语义，调用方在 T2–T15 逐屏接入。
#[allow(dead_code)]
pub fn skeleton_state(rows: usize, layout: &Metrics, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::Styled + IntoElement {
    const WIDTHS: [f32; 6] = [0.62, 0.78, 0.45, 0.70, 0.58, 0.86];
    let rows = rows.max(1);
    let bar_h = (layout.row_h - 10.).max(8.);
    let mut block = div()
        .id("skeleton-state")
        .test_support()
        .flex()
        .flex_col()
        .gap(px(6.))
        .px(px(12.))
        .py(px(10.))
        // 窄面板里也要能收窄：占位行按容器宽排，不撑出面板。
        .min_w(px(0.))
        .max_w_full();
    for (index, ratio) in WIDTHS.iter().copied().cycle().take(rows).enumerate() {
        block = block.child(
            div()
                .id(("skeleton-row", index))
                .test_support()
                .w_full()
                .h(px(layout.row_h))
                .flex()
                .items_center()
                .child(div().flex_none().h(px(bar_h)).w(gpui_kit::relative(ratio)).rounded(px(Radius::CONTROL)).bg(p.line_soft)),
        );
    }
    block
}

/// 键盘提示 kbd。
pub fn kbd(text: impl Into<SharedString>, p: &Palette) -> AnyElement {
    kbd_element(text.into(), p)
}

/// 按键帽样式包住任意内容（例如带搜索高亮的组合键）。
pub fn kbd_element(content: impl IntoElement, p: &Palette) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .h(px(20.))
        .rounded(px(Radius::TAG))
        .border_1()
        .border_color(p.line)
        .bg(if p.dark { p.sunken } else { p.raised })
        .when(!p.dark, |this| this.shadow_xs())
        .font_features(tabular_figures())
        .text_size(px(TypeScale::XS))
        .text_color(p.text_muted)
        .flex()
        .items_center()
        .child(content)
        .into_any_element()
}

pub fn shortcut(key: &str) -> String {
    // 菜单表里的组合键用平台无关的 Mod+ 记法：macOS 显示 ⌘，其它平台显示 Ctrl。
    // 真正按 Control 键的组合写作 Control+ 或 Ctrl+（例如 Control+Tab、用户改绑出来的 Ctrl+Alt+R），
    // macOS 上显示 ⌃，不能误显示成 ⌘；与 `app::keymap::display_chord_for` 保持一致。
    if cfg!(target_os = "macos") {
        key.replace("Control+", "⌃").replace("Mod+", "⌘").replace("Ctrl+", "⌃").replace("Shift+", "⇧").replace("Alt+", "⌥")
    } else {
        key.replace("Control+", "Ctrl+").replace("Mod+", "Ctrl+")
    }
}

/// 触发补全的组合键：macOS 上 ⌃Space 切输入法、⌘Space 是聚焦搜索，都被系统占用，改用 ⌥Space。
pub const AUTOCOMPLETE_CHORD: &str = if cfg!(target_os = "macos") { "Alt+Space" } else { "Control+Space" };

pub fn vline(p: &Palette) -> AnyElement {
    div().flex_none().w(px(1.)).h(px(14.)).mx(px(4.)).bg(p.line_soft).into_any_element()
}

// ---------------------------------------------------------------- 按钮

pub type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// 纯图标按钮的色调。只换前景色与可选的一圈边界线，
/// 命中范围、图标档与四态仍由 `icon_action` 统一，页面不再各配一套。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconTone {
    /// 幽灵样式：次级文字色，日常工具条与行尾动作。
    Muted,
    /// 主操作：强调色，整条工具条上只有一个。
    Accent,
    /// 描边：幽灵样式外加一圈控件边界线，用于成对的步进/翻页。
    Outline,
}

/// 纯图标按钮：`icon_button` 的返回值。
///
/// 渲染时走 `icon_action`，因此命中范围只有 `HitArea` 三档、图标随命中档取尺寸、
/// 四态只有一个实现。`xsmall/small/outline/primary/disabled/tooltip` 保留既有写法，
/// 但不再是 `Button` 的第二套尺寸档与状态规则。带文字的按钮继续用
/// `tool_button`/`primary_button`/`secondary_button`/`danger_button`。
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    name: IconName,
    label: SharedString,
    /// 悬停提示可以比无障碍名称更具体（例如禁用原因），默认与 `label` 相同。
    tooltip: Option<SharedString>,
    hit: f32,
    tone: IconTone,
    disabled: bool,
    selected: bool,
    on_click: Click,
}

impl IconButton {
    /// 行内尺寸：页签关闭、列表行尾动作。
    pub fn xsmall(mut self) -> Self {
        self.hit = HitArea::INLINE;
        self
    }

    /// 工具条尺寸，也是默认档。
    pub fn small(mut self) -> Self {
        self.hit = HitArea::CONTROL;
        self
    }

    /// 主操作色调。
    pub fn primary(mut self) -> Self {
        self.tone = IconTone::Accent;
        self
    }

    /// 描边样式。
    #[allow(dead_code)]
    pub fn outline(mut self) -> Self {
        self.tone = IconTone::Outline;
        self
    }

    /// 当前项：强调浅底 + 强调色图标，替代表达开关是否打开。
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// 禁用：不可点、不悬停、不成为 Tab 停靠点；调用方同时给出原因。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 悬停提示换成更具体的一句话；无障碍名称仍是 `label`。
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = Palette::of(cx);
        let color = match (self.tone, self.selected) {
            (IconTone::Accent, _) => p.accent,
            (_, true) => p.accent_text,
            (IconTone::Muted | IconTone::Outline, false) => p.text_muted,
        };
        // 悬停提示与无障碍名称是两件事：提示可以更具体（例如禁用原因），
        // 名称仍必须是控件做的事，读屏与测试按它找控件。
        let tip = self.tooltip.clone().unwrap_or_else(|| self.label.clone());
        let mut button = icon_action_base(self.id, self.name, tip, self.hit, color, &p, self.disabled, self.selected, self.on_click);
        if self.tooltip.is_some() {
            button = button.aria_label(self.label.clone());
        }
        if self.tone == IconTone::Outline {
            button = button.border_1().border_color(p.line_strong);
        }
        A11yDisabled { inner: button, disabled: self.disabled }.test_support()
    }
}

/// 图标按钮：幽灵样式、带提示。`label` 同时作为无障碍名称，测试按它找控件。
pub fn icon_button(id: impl Into<ElementId>, name: IconName, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> IconButton {
    IconButton {
        id: id.into(),
        name,
        label: label.into(),
        tooltip: None,
        hit: HitArea::CONTROL,
        tone: IconTone::Muted,
        disabled: false,
        selected: false,
        on_click: Box::new(on_click),
    }
}

/// 文字动作按钮的统一变体。全应用所有带文字的操作按钮共用一套高度、圆角、字重、图标与四态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionVariant {
    /// 主动作：强调实心底，白字。每个视图最多一个。
    Primary,
    /// 次要动作：清晰描边 + 表面底色。
    Secondary,
    /// 轻强调：强调浅底 + 强调文字（用于次主入口或已激活状态）。
    Subtle,
    /// 工具条/行内动作：默认透明，悬停浮现浅底。
    Ghost,
    /// 危险确认动作：危险实心底，文字随明暗模式切换。
    Danger,
    /// 温和危险动作：危险浅底 + 危险文字，不抢主操作视线。
    DangerSoft,
}

impl ActionVariant {
    fn interaction(self, p: &Palette, inert: bool) -> InteractionStyle {
        let mut style = interaction_style(p, inert);
        // 焦点环画在按钮内部，实心底需要与文字相同的对比色。
        style.ring = style.ring.map(|ring| match self {
            Self::Primary => p.on_accent,
            Self::Danger => p.on_danger(),
            _ => ring,
        });
        style
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionSize {
    /// 跟随当前密度 `Metrics.control_h`。
    Control,
    /// 紧凑行内档 `(Metrics.control_h - 4.).max(22.)`。
    Inline,
}

/// 全应用统一的带文字动作按钮。
#[derive(IntoElement)]
pub struct ActionButton {
    id: ElementId,
    icon: Option<IconName>,
    trailing_icon: Option<IconName>,
    label: SharedString,
    aria_label: Option<SharedString>,
    tooltip: Option<SharedString>,
    variant: ActionVariant,
    size: ActionSize,
    disabled: bool,
    loading: bool,
    selected: bool,
    focus: Option<FocusHandle>,
    on_click: Click,
}

impl ActionButton {
    fn new(
        id: impl Into<ElementId>,
        icon: Option<IconName>,
        label: impl Into<SharedString>,
        variant: ActionVariant,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            trailing_icon: None,
            label: label.into(),
            aria_label: None,
            tooltip: None,
            variant,
            size: ActionSize::Control,
            disabled: false,
            loading: false,
            selected: false,
            focus: None,
            on_click: Box::new(on_click),
        }
    }

    /// 跟随当前密度的标准控件高度。
    pub fn small(mut self) -> Self {
        self.size = ActionSize::Control;
        self
    }

    /// 紧凑行内尺寸（列表行尾、辅助标签条）。
    pub fn xsmall(mut self) -> Self {
        self.size = ActionSize::Inline;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    pub fn accessibility_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    #[allow(dead_code)]
    pub fn trailing_icon(mut self, icon: IconName) -> Self {
        self.trailing_icon = Some(icon);
        self
    }

    pub fn focus_handle(mut self, handle: &FocusHandle) -> Self {
        self.focus = Some(handle.clone());
        self
    }
}

/// 为自定义按钮元素补齐无障碍节点上的 `disabled` 标记（GPUI 的 `Div` 没有 `aria_disabled` 方法）。
struct A11yDisabled<E> {
    inner: E,
    disabled: bool,
}

impl<E: gpui::Element> IntoElement for A11yDisabled<E> {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl<E: gpui::InteractiveElement> gpui::InteractiveElement for A11yDisabled<E> {
    fn interactivity(&mut self) -> &mut gpui::Interactivity {
        self.inner.interactivity()
    }
}

impl<E: gpui::Element> gpui::Element for A11yDisabled<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.inner.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.inner.source_location()
    }

    fn request_layout(&mut self, id: Option<&gpui::GlobalElementId>, inspector: Option<&gpui::InspectorElementId>, window: &mut Window, cx: &mut App) -> (gpui::LayoutId, Self::RequestLayoutState) {
        self.inner.request_layout(id, inspector, window, cx)
    }

    fn prepaint(&mut self, id: Option<&gpui::GlobalElementId>, inspector: Option<&gpui::InspectorElementId>, bounds: gpui::Bounds<gpui::Pixels>, layout: &mut Self::RequestLayoutState, window: &mut Window, cx: &mut App) -> Self::PrepaintState {
        self.inner.prepaint(id, inspector, bounds, layout, window, cx)
    }

    fn paint(&mut self, id: Option<&gpui::GlobalElementId>, inspector: Option<&gpui::InspectorElementId>, bounds: gpui::Bounds<gpui::Pixels>, layout: &mut Self::RequestLayoutState, prepaint: &mut Self::PrepaintState, window: &mut Window, cx: &mut App) {
        self.inner.paint(id, inspector, bounds, layout, prepaint, window, cx)
    }

    fn a11y_role(&self) -> Option<gpui::Role> {
        self.inner.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        self.inner.write_a11y_info(node);
        if self.disabled {
            node.set_disabled();
        }
    }

    fn a11y_synthetic_children(&mut self, prepaint: &mut Self::PrepaintState, builder: &mut gpui::A11ySubtreeBuilder) {
        self.inner.a11y_synthetic_children(prepaint, builder);
    }
}

impl RenderOnce for ActionButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = Palette::of(cx);
        let m = Metrics::of(cx);
        let inert = self.disabled || self.loading;
        let (height, pad_x, icon_sz, gap) = match self.size {
            ActionSize::Control => (m.control_h, 11., IconSize::CONTROL, 6.),
            ActionSize::Inline => (18., 8., IconSize::INLINE, 5.),
        };
        let effective_variant = if self.selected && self.variant == ActionVariant::Ghost {
            ActionVariant::Subtle
        } else {
            self.variant
        };
        let (fg, icon_fg) = match effective_variant {
            ActionVariant::Primary => (p.on_accent, p.on_accent),
            ActionVariant::Danger => (p.on_danger(), p.on_danger()),
            ActionVariant::Subtle => (p.accent_text, p.accent_text),
            ActionVariant::DangerSoft => (p.danger, p.danger),
            ActionVariant::Secondary => (p.text, p.text_muted),
            ActionVariant::Ghost => (p.text, p.text_muted),
        };
        let aria = self.aria_label.unwrap_or_else(|| self.label.clone());
        let mut el = apply_interaction_style(div().id(self.id), effective_variant.interaction(&p, inert))
            .role(gpui_kit::Role::Button)
            .aria_label(aria)
            .when(self.selected, |this| this.aria_selected(true))
            .flex_none()
            .h(px(height))
            .px(px(pad_x))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(gap))
            .whitespace_nowrap()
            .rounded(px(Radius::CONTROL));

        if let Some(tip) = self.tooltip {
            el = el.tooltip_text(tip);
        }
        if let Some(handle) = self.focus {
            el = el.track_focus(&handle);
        }

        el = match effective_variant {
            ActionVariant::Primary => el
                .bg(p.accent)
                .border_1()
                .border_color(p.accent)
                .when(!p.dark, |this| this.shadow_xs())
                .when(!inert, |this| {
                    this.hover(|s| s.bg(p.accent_hover).border_color(p.accent_hover))
                        .active(|s| s.bg(p.accent_active).border_color(p.accent_active))
                }),
            ActionVariant::Secondary => el
                .bg(p.raised)
                .border_1()
                .border_color(p.line_strong)
                .when(!inert, |this| {
                    this.hover(|s| s.bg(p.hover).border_color(p.line_strong))
                        .active(|s| s.bg(p.active))
                }),
            ActionVariant::Subtle => el
                .bg(p.accent_soft)
                .border_1()
                .border_color(p.accent.opacity(0.28))
                .when(!inert, |this| {
                    this.hover(|s| s.border_color(p.accent.opacity(0.55)))
                        .active(|s| s.bg(p.selection))
                }),
            ActionVariant::Ghost => el.when(!inert, |this| {
                this.hover(|s| s.bg(p.hover)).active(|s| s.bg(p.active))
            }),
            ActionVariant::Danger => el
                .bg(p.danger)
                .border_1()
                .border_color(p.danger)
                .when(!inert, |this| {
                    this.hover(|s| s.opacity(0.92)).active(|s| s.opacity(0.85))
                }),
            ActionVariant::DangerSoft => el
                .bg(p.danger_soft)
                .border_1()
                .border_color(p.danger.opacity(0.22))
                .when(!inert, |this| {
                    this.hover(|s| s.border_color(p.danger.opacity(0.6)))
                        .active(|s| s.opacity(0.88))
                }),
        };

        if self.loading {
            el = el.child(gpui_kit::component::spinner::Spinner::new().xsmall().color(icon_fg));
        } else if let Some(name) = self.icon {
            el = el.child(icon(name, icon_sz, icon_fg));
        }
        el = el.child(control_text(
            self.label,
            TypeScale::SM,
            if matches!(effective_variant, ActionVariant::Primary | ActionVariant::Danger | ActionVariant::Subtle) {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            },
            fg,
        ));
        if let Some(trailing) = self.trailing_icon {
            el = el.child(icon(trailing, IconSize::INLINE, p.text_faint));
        }
        let el = el.when(!inert, |this| this.on_click(self.on_click));
        A11yDisabled { inner: el, disabled: inert }.test_support()
    }
}

/// 工具条按钮：幽灵样式、图标 + 文字。
pub fn tool_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::Ghost, on_click)
}

/// 主要动作按钮。
pub fn primary_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::Primary, on_click)
}

/// 次要动作按钮（描边）。
pub fn secondary_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::Secondary, on_click)
}

/// 轻强调按钮（强调浅底 + 强调文字）。
pub fn subtle_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::Subtle, on_click)
}

/// 危险确认按钮（实心红底）。
pub fn danger_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::Danger, on_click)
}

/// 温和危险按钮（浅红底 + 红字，用于非模态工具条删除入口）。
pub fn danger_soft_button(id: impl Into<ElementId>, name: Option<IconName>, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> ActionButton {
    ActionButton::new(id, name, label, ActionVariant::DangerSoft, on_click)
}

/// 弹出菜单条目的统一排版：左侧图标 + 正文 + 右侧快捷键提示。
pub fn popup_menu_row(icon_name: Option<IconName>, label: impl Into<SharedString>, shortcut_hint: Option<SharedString>, danger: bool, p: &Palette) -> gpui_kit::Div {
    let fg = if danger { p.danger } else { p.text };
    let icon_fg = if danger { p.danger } else { p.text_muted };
    div()
        .w_full()
        .min_w(px(176.))
        .flex()
        .items_center()
        .gap(px(8.))
        .text_size(px(TypeScale::SM))
        .text_color(fg)
        .when_some(icon_name, |this, name| this.child(icon(name, IconSize::CONTROL, icon_fg)))
        .child(div().flex_1().min_w(px(0.)).truncate().child(label.into()))
        .when_some(shortcut_hint, |this, hint| {
            this.child(
                div()
                    .flex_none()
                    .pl(px(12.))
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(hint),
            )
        })
}

/// 分段选择：一组互斥选项，凹陷轨道 + 浮起选中卡片；高度由调用方按当前密度的控件高传入。
pub fn segmented_sized(items: Vec<(SharedString, SharedString, bool, Click)>, p: &Palette, height: f32) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_none()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(Radius::CONTROL))
        .bg(p.sunken);
    for (id, label, selected, on_click) in items {
        row = row.child(
            interactive_states(div().id(ElementId::Name(id)), p, false)
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_label(label.clone())
                .aria_selected(selected)
                .px(px(10.))
                .h(px(height))
                .flex()
                .items_center()
                .rounded(px(Radius::CONTROL))
                .text_size(px(TypeScale::SM))
                .when(selected, |this| {
                    this.bg(p.raised)
                        .border_1()
                        .border_color(p.line_strong)
                        .text_color(p.accent_text)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.hover).text_color(p.text)))
                .child(label)
                .on_click(move |event, window, cx| on_click(event, window, cx)),
        );
    }
    div().flex().child(row).into_any_element()
}

/// 模态里分段选择的槽：浅底圆角，选中项浮起（与 `segmented_sized` 同一外观）。选项多时整槽换行，不被裁切。
/// 调用方往里放各自的分段项（带图标、说明或禁用态），槽本身的外观只在这里定义。
pub fn segment_track(p: &Palette) -> gpui_kit::Div {
    div()
        .flex()
        .flex_wrap()
        .flex_none()
        .self_start()
        .max_w_full()
        .p(px(Space::XXS))
        .gap(px(Space::XXS))
        .rounded(px(Radius::CONTROL))
        .bg(p.sunken)
        .border_1()
        .border_color(p.line_soft)
}

// ---------------------------------------------------------------- 模态

/// 模态卡片的宽度档位：确认框、变更预览、长文本（对象定义、放大编辑）。
pub struct ModalWidth;

impl ModalWidth {
    /// 确认框、密码提示：一段说明 + 一排按钮。
    pub const CONFIRM: f32 = 440.;
    /// 变更预览（表数据、结构）：SQL 列表 + 说明 + 按钮。
    pub const PREVIEW: f32 = 640.;
    /// 对象定义、放大编辑：整段代码或长文本。
    pub const WIDE: f32 = 760.;
}

/// 全应用模态卡片的外壳：对话框角色、遮挡、宽度档位（窄窗口按 92% 收缩）、浮层底色、描边、面板圆角与投影；
/// 卡片内的点击不冒泡到遮罩（遮罩点空白处关闭）。内边距与布局由调用方决定：
/// 简单确认用 `modal_card`，带独立滚动区的预览在外壳里自己分头、体、脚。
pub fn modal_surface(id: impl Into<ElementId>, label: impl Into<SharedString>, width: f32, p: &Palette) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .role(gpui_kit::Role::Dialog)
        .aria_label(label.into())
        .occlude()
        .w(px(width))
        .max_w(gpui_kit::relative(0.92))
        .max_h(gpui_kit::relative(0.92))
        .min_w_0()
        .flex()
        .flex_col()
        .bg(p.raised)
        .border_1()
        .border_color(if p.dark { p.line_soft } else { p.line })
        .rounded(px(Radius::PANEL))
        .shadow_lg()
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// 带语气图标的确认卡：图标块（提示 / 警告 / 危险着色）+ 标题 + 说明；调用方再追加 `modal_actions`。
pub fn modal_card(id: impl Into<ElementId>, icon_name: IconName, tone: Hsla, title_text: SharedString, body: SharedString, p: &Palette) -> gpui_kit::Stateful<gpui_kit::Div> {
    modal_surface(id, title_text.clone(), ModalWidth::CONFIRM, p)
        .p(px(Space::XL + Space::XS))
        .gap(px(Space::XL))
        .child(
            div()
                .flex()
                .gap(px(Space::LG))
                .child(
                    div()
                        .flex_none()
                        .size(px(HitArea::RAIL - Space::XXS))
                        .rounded(px(Radius::PANEL))
                        .bg(tone.opacity(0.14))
                        .border_1()
                        .border_color(tone.opacity(0.24))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(icon_name, IconSize::RAIL, tone)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Space::SM))
                        .min_w_0()
                        .child(title(title_text, TypeScale::LG, p))
                        .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(body)),
                ),
        )
}

/// 模态底部的按钮行：右对齐，按钮间距统一。
pub fn modal_actions() -> gpui_kit::Div {
    div().flex().flex_wrap().items_center().justify_end().gap(px(Space::MD))
}

/// 模态焦点陷阱的标准接口：把对话框注册到 GPUI 的 focus trap，Tab/Shift+Tab 只在容器内循环。
/// 连接表单与确认/密码层都走这一处，避免每个模态各拼一套焦点容器注册。
pub fn modal_focus_trap<E>(element: E, id: impl Into<ElementId>, container: &FocusHandle) -> AnyElement
where
    E: gpui_kit::InteractiveElement + gpui_kit::ParentElement + gpui_kit::Styled + gpui_kit::Element + 'static,
{
    use gpui_kit::base::FocusTrapElement as _;
    element.focus_trap(id, container).into_any_element()
}

// ---------------------------------------------------------------- 下拉触发按钮

/// 下拉菜单的触发按钮。`dropdown_menu` 的锚定、键盘与焦点行为由 gpui-kit `Button` 提供，
/// 视图不直接 `Button::new`：外观与尺寸只在这三个变体里取。
/// 工具条档（幽灵、标准高度）：“更多”、模板、外键列选择等。
pub fn menu_button(id: impl Into<ElementId>) -> gpui_kit::component::button::Button {
    use gpui_kit::component::button::ButtonVariants as _;
    gpui_kit::component::button::Button::new(id).ghost().small()
}

/// 行内档（幽灵、紧凑高度）：表格行、筛选条里的类型 / 列 / 运算符选择。
pub fn inline_menu_button(id: impl Into<ElementId>) -> gpui_kit::component::button::Button {
    use gpui_kit::component::button::ButtonVariants as _;
    gpui_kit::component::button::Button::new(id).ghost().xsmall()
}

/// 表单档（描边、标准高度）：表单里像选择框一样的取值按钮。
pub fn field_menu_button(id: impl Into<ElementId>) -> gpui_kit::component::button::Button {
    gpui_kit::component::button::Button::new(id).outline().small()
}

/// 统一的下划线功能标签（页签条里的一项）：高度跟密度的工具条，选中项底边 2px 强调色、文字加重，
/// 未选中项弱化、悬停变亮。调用方在返回值上继续追加状态点、计数与点击。
pub fn underline_tab(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool, layout: &Metrics, p: &Palette) -> impl gpui_kit::ParentElement + gpui_kit::StatefulInteractiveElement + gpui_kit::Styled + IntoElement {
    let label = label.into();
    interactive_states(div().id(id), p, false)
        .test_support()
        .role(gpui_kit::Role::Tab)
        .aria_label(label.clone())
        .aria_selected(active)
        .flex_none()
        .h(px(layout.bar_h() - Space::XS))
        .px(px(Space::MD + Space::XXS))
        .flex()
        .items_center()
        .gap(px(Space::XS))
        .text_size(px(TypeScale::SM))
        .border_b_2()
        .when(active, |this| this.border_color(p.accent).text_color(p.accent_text).font_weight(FontWeight::SEMIBOLD))
        .when(!active, |this| this.border_color(gpui_kit::transparent_black()).text_color(p.text_muted).hover(|s| s.bg(p.hover).text_color(p.text)))
        .child(label)
}

/// 统一筛选胶囊/标签项：用于连接环境筛选、命令面板范围、Redis 类型筛选等。
#[allow(clippy::too_many_arguments)]
pub fn filter_chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    aria: Option<SharedString>,
    dot: Option<Hsla>,
    count: Option<usize>,
    selected: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label = label.into();
    let aria_label = aria.unwrap_or_else(|| label.clone());
    interactive_states(div().id(id), p, false)
        .test_support()
        .role(gpui_kit::Role::Button)
        .aria_label(aria_label)
        .aria_selected(selected)
        .h(px(24.))
        .px(px(9.))
        .flex()
        .items_center()
        .gap(px(5.))
        .rounded(px(Radius::CONTROL))
        .border_1()
        .text_size(px(TypeScale::XS))
        .when(selected, |this| {
            this.border_color(p.accent.opacity(0.45))
                .bg(p.accent_soft)
                .text_color(p.accent_text)
                .font_weight(FontWeight::MEDIUM)
        })
        .when(!selected, |this| {
            this.border_color(p.line_soft)
                .bg(if p.dark { p.chrome } else { p.surface })
                .text_color(p.text_muted)
                .hover(|style| style.bg(p.hover).text_color(p.text).border_color(p.line))
        })
        .when_some(dot, |this, color| this.child(div().size(px(7.)).rounded_full().bg(color)))
        .child(label)
        .when_some(count, |this, n| {
            this.child(
                div()
                    .font_features(tabular_figures())
                    .text_color(if selected { p.accent_text } else { p.text_faint })
                    .when(n == 0, |s| s.opacity(0.6))
                    .child(SharedString::from(n.to_string())),
            )
        })
        .on_click(on_click)
        .into_any_element()
}

// ---------------------------------------------------------------- chip、徽标与表格行

#[allow(dead_code)] // 共享样式：页面在后续任务里接入。
/// chip 与类型徽标的语义色调。底色一律低饱和，文字保持 4.5:1。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipTone {
    Neutral,
    Accent,
    Ok,
    Warn,
    Danger,
    Info,
}

#[allow(dead_code)]
impl ChipTone {
    pub const ALL: [ChipTone; 6] = [ChipTone::Neutral, ChipTone::Accent, ChipTone::Ok, ChipTone::Warn, ChipTone::Danger, ChipTone::Info];

    /// (前景, 底色)。中性色用正文色加徽标底，其余用状态色加各自的 soft 底。
    pub fn colors(self, p: &Palette) -> (Hsla, Hsla) {
        match self {
            ChipTone::Neutral => (p.text, p.badge),
            ChipTone::Accent => (p.accent_text, p.accent_soft),
            ChipTone::Ok => (p.ok, p.ok_soft),
            ChipTone::Warn => (p.warn, p.warn_soft),
            ChipTone::Danger => (p.danger, p.danger_soft),
            ChipTone::Info => (p.info, p.accent_soft),
        }
    }
}

#[allow(dead_code)]
/// 类型徽标与 chip 的几何：高度跟密度，徽标宽度固定，chip 宽度跟文字。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChipStyle {
    pub fg: Hsla,
    pub bg: Hsla,
    pub height: f32,
    /// 固定宽度；None 时宽度跟文字走。
    pub width: Option<f32>,
    pub pad_x: f32,
    pub radius: f32,
    pub text_size: f32,
}

#[allow(dead_code)]
pub fn chip_style(tone: ChipTone, fixed_width: bool, m: &Metrics, p: &Palette) -> ChipStyle {
    let (fg, bg) = tone.colors(p);
    if fixed_width {
        ChipStyle { fg, bg, height: m.badge_h(), width: Some(ControlSize::BADGE_W), pad_x: Space::XS, radius: Radius::TAG, text_size: TypeScale::XS }
    } else {
        ChipStyle { fg, bg, height: m.chip_h(), width: None, pad_x: Space::SM, radius: Radius::TAG, text_size: TypeScale::XS }
    }
}

#[allow(dead_code)]
fn chip_element(label: SharedString, style: ChipStyle) -> gpui_kit::Div {
    div()
        .flex_none()
        .h(px(style.height))
        .when_some(style.width, |this, width| this.w(px(width)).justify_center())
        .px(px(style.pad_x))
        .rounded(px(Radius::TAG))
        .bg(style.bg)
        .text_color(style.fg)
        .text_size(px(TypeScale::XS))
        .line_height(px(line_height(style.text_size)))
        .font_weight(FontWeight::MEDIUM)
        .flex()
        .items_center()
        .overflow_hidden()
        .child(div().truncate().child(label))
}

/// 通用 chip：状态、标签、计数。宽度跟文字，高度跟密度。
#[allow(dead_code)]
pub fn chip(label: impl Into<SharedString>, tone: ChipTone, m: &Metrics, p: &Palette) -> AnyElement {
    chip_element(label.into(), chip_style(tone, false, m, p)).into_any_element()
}

/// 类型徽标（Redis 类型、字段类型）：固定宽高，文字居中，超长截断；一列里上下对齐。
#[allow(dead_code)]
pub fn type_badge(label: impl Into<SharedString>, tone: ChipTone, m: &Metrics, p: &Palette) -> AnyElement {
    chip_element(label.into(), chip_style(tone, true, m, p)).into_any_element()
}

#[allow(dead_code)]
/// 只读表格、键列表、资源列表行的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowState {
    Idle,
    Hover,
    Selected,
    /// 选中且键盘焦点在这一行（或这一格）。
    Focused,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowStyle {
    pub bg: Option<Hsla>,
    /// 内侧描边（仅焦点行）。
    pub ring: Option<Hsla>,
    /// 行底分隔线。只有一层，不嵌套卡片边框。
    pub divider: Hsla,
}

#[allow(dead_code)]
pub fn row_style(state: RowState, p: &Palette) -> RowStyle {
    let divider = p.line_soft;
    match state {
        RowState::Idle => RowStyle { bg: None, ring: None, divider },
        RowState::Hover => RowStyle { bg: Some(p.hover), ring: None, divider },
        RowState::Selected => RowStyle { bg: Some(p.selection), ring: None, divider },
        RowState::Focused => RowStyle { bg: Some(p.selection), ring: Some(p.accent_text), divider },
    }
}

#[allow(dead_code)]
/// 给一行套上统一的三态：悬停提亮、选中强调底、焦点加 1px 内描边。分隔线画在行底。
pub fn table_row<E>(element: E, selected: bool, focused: bool, p: &Palette) -> E
where
    E: gpui_kit::StatefulInteractiveElement + gpui_kit::Styled,
{
    let state = match (selected, focused) {
        (_, true) => RowState::Focused,
        (true, false) => RowState::Selected,
        _ => RowState::Idle,
    };
    let style = row_style(state, p);
    let hover = row_style(RowState::Hover, p).bg;
    let mut element = element.border_b_1().border_color(style.divider);
    if let Some(bg) = style.bg {
        element = element.bg(bg);
    } else if let Some(bg) = hover {
        element = element.hover(move |s| s.bg(bg));
    }
    if let Some(ring) = style.ring {
        element = element.shadow(vec![focus_ring(ring, 1.)]);
    }
    element
}

/// 统一提示横幅的语义色调。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerTone {
    Info,
    Success,
    Warn,
    Danger,
}

impl BannerTone {
    pub fn colors(self, p: &Palette) -> (Hsla, Hsla, Hsla) {
        match self {
            BannerTone::Info => (p.accent_text, p.accent_soft, p.accent.opacity(0.22)),
            BannerTone::Success => (p.ok, p.ok_soft, p.ok.opacity(0.24)),
            BannerTone::Warn => (p.warn, p.warn_soft, p.warn.opacity(0.26)),
            BannerTone::Danger => (p.danger, p.danger_soft, p.danger.opacity(0.26)),
        }
    }
}

/// 统一提示条，左侧标示严重程度，多行消息的图标与首行对齐。
pub fn banner(tone: BannerTone, icon_name: IconName, text: impl Into<SharedString>, action: Option<AnyElement>, p: &Palette) -> gpui_kit::Div {
    banner_with(tone, icon_name, text.into().into_any_element(), action, p)
}

/// 文字可选中复制的提示条（错误条）：`id` 在最近的带 id 祖先内唯一。
pub fn banner_selectable(tone: BannerTone, icon_name: IconName, id: impl Into<ElementId>, text: impl Into<SharedString>, action: Option<AnyElement>, p: &Palette) -> gpui_kit::Div {
    banner_with(tone, icon_name, selectable_text(id, text).into_any_element(), action, p)
}

fn banner_with(tone: BannerTone, icon_name: IconName, text: AnyElement, action: Option<AnyElement>, p: &Palette) -> gpui_kit::Div {
    let (fg, bg, _) = tone.colors(p);
    let mut row = div()
        .min_w_0()
        .px(px(Space::LG))
        .py(px(Space::MD))
        .rounded(px(Radius::CONTROL))
        .bg(bg)
        .border_l_2()
        .border_color(fg)
        .flex()
        .items_start()
        .gap(px(Space::MD))
        .text_size(px(TypeScale::SM))
        .text_color(p.text)
        .child(div().flex_none().pt(px(Space::XXS)).child(icon(icon_name, IconSize::CONTROL, fg)))
        .child(div().flex_1().min_w_0().child(text));
    if let Some(action) = action {
        row = row.child(div().flex_none().child(action));
    }
    row
}

/// 统一开关视觉（36×20 圆胶囊轨道 + 16px 纯白圆滑块）。
pub fn switch_visual(on: bool, p: &Palette) -> AnyElement {
    div()
        .flex_none()
        .w(px(36.))
        .h(px(20.))
        .p(px(2.))
        .rounded_full()
        .bg(if on { p.accent } else { p.line_strong })
        .flex()
        .items_center()
        .when(on, |this| this.justify_end())
        .child(div().size(px(16.)).rounded_full().bg(hex(0xffffff)).shadow_sm())
        .into_any_element()
}

/// 统一一体式步进器：`[ - | 数值 | + ]` 合并在一个精致边框容器内。
#[allow(clippy::too_many_arguments)]
pub fn stepper(
    dec_id: impl Into<ElementId>,
    inc_id: impl Into<ElementId>,
    dec_label: impl Into<SharedString>,
    inc_label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    at_min: bool,
    at_max: bool,
    height: f32,
    p: &Palette,
    on_dec: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_inc: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let step_w = (height - 2.).max(24.);
    let step_btn = |id: ElementId, name: IconName, label: SharedString, disabled: bool, on_click: Click| {
        let label_tip = label.clone();
        interactive(div().id(id), p, disabled)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label)
            .tooltip_text(label_tip)
            .flex_none()
            .w(px(step_w))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .child(icon(name, IconSize::INLINE, if disabled { p.text_faint } else { p.text_muted }))
            .when(!disabled, |this| this.on_click(on_click))
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(height))
        .rounded(px(Radius::CONTROL))
        .border_1()
        .border_color(p.line)
        .bg(if p.dark { p.raised } else { p.surface })
        .overflow_hidden()
        .child(step_btn(dec_id.into(), IconName::Minus, dec_label.into(), at_min, Box::new(on_dec)))
        .child(
            div()
                .min_w(px(62.))
                .h_full()
                .px(px(8.))
                .border_l_1()
                .border_r_1()
                .border_color(p.line_soft)
                .flex()
                .items_center()
                .justify_center()
                .font_features(tabular_figures())
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text)
                .child(value.into()),
        )
        .child(step_btn(inc_id.into(), IconName::Plus, inc_label.into(), at_max, Box::new(on_inc)))
        .into_any_element()
}

/// 给可交互元素加一句文字提示。
pub trait Tip: gpui_kit::StatefulInteractiveElement + Sized {
    fn tooltip_text(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        self.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
    }
}

impl<E: gpui_kit::StatefulInteractiveElement> Tip for E {}

pub fn click(handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Click {
    Box::new(handler)
}

// ---------------------------------------------------------------- 文本框

/// 一组真正的文本框。值的唯一来源仍是视图模型：
/// 输入时回调写进模型；模型被别处改了，下次渲染把新值推回文本框。
pub struct Fields<K: Copy + Eq + Hash + 'static> {
    inputs: HashMap<K, Entity<InputState>>,
    /// 上次渲染时模型里的值。只有模型自己变了才回推文本框，
    /// 免得渲染赶在输入事件送达之前，把刚打的字冲掉。
    last: HashMap<K, String>,
    /// 上次绑定时的占位符；语言切换后要更新已创建输入框的占位符。
    placeholders: HashMap<K, String>,
    subscriptions: Vec<Subscription>,
}

impl<K: Copy + Eq + Hash + 'static> Default for Fields<K> {
    fn default() -> Self {
        Self { inputs: HashMap::new(), last: HashMap::new(), placeholders: HashMap::new(), subscriptions: Vec::new() }
    }
}

/// 模型值变了才写回文本框；`last` 记住上次见到的模型值。
pub fn sync_text(state: &Entity<InputState>, last: &mut String, value: &str, window: &mut Window, cx: &mut App) {
    if last.as_str() == value {
        return;
    }
    *last = value.to_owned();
    if state.read(cx).value().as_ref() != value {
        let value = value.to_owned();
        state.update(cx, |state, cx| state.set_value(value, window, cx));
    }
}

/// 同 `sync_text`，用于多行编辑器。
pub fn sync_editor(state: &Entity<gpui_kit::component::input::EditorState>, last: &mut String, value: &str, window: &mut Window, cx: &mut App) {
    if last.as_str() == value {
        return;
    }
    *last = value.to_owned();
    if state.read(cx).value().as_ref() != value {
        let value = value.to_owned();
        state.update(cx, |state, cx| state.set_value(value, window, cx));
    }
}

pub struct FieldSpec<'a> {
    pub placeholder: &'a str,
    pub masked: bool,
}

impl<K: Copy + Eq + Hash + 'static> Fields<K> {
    /// 取（或建）文本框，并把模型值同步进去。`on_change` 在每次输入后收到新值。
    pub fn bind<V: 'static>(
        &mut self,
        key: K,
        value: &str,
        spec: FieldSpec<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_change: fn(&mut V, K, String, &mut Context<V>),
    ) -> Entity<InputState> {
        self.bind_enter(key, value, spec, window, cx, on_change, None)
    }

    /// 同 `bind`，另外在回车时调用 `on_enter`。
    #[allow(clippy::too_many_arguments)]
    pub fn bind_enter<V: 'static>(
        &mut self,
        key: K,
        value: &str,
        spec: FieldSpec<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_change: fn(&mut V, K, String, &mut Context<V>),
        on_enter: Option<fn(&mut V, K, &mut Context<V>)>,
    ) -> Entity<InputState> {
        self.bind_enter_with(key, value, spec, window, cx, on_change, on_enter, false)
    }

    /// 同 `bind_enter`，但只响应不带 Ctrl/⌘/Shift 的回车（组合回车留给外层快捷键，如 ⌘Enter 预览）。
    #[allow(clippy::too_many_arguments)]
    pub fn bind_plain_enter<V: 'static>(
        &mut self,
        key: K,
        value: &str,
        spec: FieldSpec<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_change: fn(&mut V, K, String, &mut Context<V>),
        on_enter: fn(&mut V, K, &mut Context<V>),
    ) -> Entity<InputState> {
        self.bind_enter_with(key, value, spec, window, cx, on_change, Some(on_enter), true)
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_enter_with<V: 'static>(
        &mut self,
        key: K,
        value: &str,
        spec: FieldSpec<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_change: fn(&mut V, K, String, &mut Context<V>),
        on_enter: Option<fn(&mut V, K, &mut Context<V>)>,
        plain_only: bool,
    ) -> Entity<InputState> {
        if let Some(state) = self.inputs.get(&key).cloned() {
            // 语言切换后占位符也要跟随，否则已创建的输入框会保留旧语言文案。
            let desired = spec.placeholder.to_owned();
            let stale = self.placeholders.get(&key) != Some(&desired);
            if stale {
                let placeholder = SharedString::from(desired.clone());
                state.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
                self.placeholders.insert(key, desired);
            }
            let last = self.last.entry(key).or_default();
            sync_text(&state, last, value, window, cx);
            return state;
        }
        self.last.insert(key, value.to_owned());
        let placeholder = SharedString::from(spec.placeholder.to_owned());
        let masked = spec.masked;
        let initial = SharedString::from(value.to_owned());
        let state = cx.new(|cx| {
            InputState::new(window, cx).placeholder(placeholder).masked(masked).default_value(initial)
        });
        let subscription = cx.subscribe(&state, move |this: &mut V, state, event: &InputEvent, cx| {
            match event {
                InputEvent::Change => {
                    let text = state.read(cx).value().to_string();
                    on_change(this, key, text, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if plain_only && (*secondary || *shift) {
                        return;
                    }
                    if let Some(on_enter) = on_enter {
                        on_enter(this, key, cx);
                        cx.notify();
                    }
                }
                _ => {}
            }
        });
        self.subscriptions.push(subscription);
        self.inputs.insert(key, state.clone());
        state
    }

    /// 这个字段在本轮渲染里建过输入框（隐藏的分组里没有）。
    pub fn contains(&self, key: K) -> bool {
        self.inputs.contains_key(&key)
    }

    pub fn focus(&self, key: K, window: &mut Window, cx: &mut App) {
        if let Some(state) = self.inputs.get(&key) {
            state.update(cx, |state, cx| state.focus(window, cx));
        }
    }

    /// 聚焦并全选：新建出来的默认名可以直接整段改写。
    pub fn focus_select_all(&self, key: K, window: &mut Window, cx: &mut App) {
        if let Some(state) = self.inputs.get(&key) {
            state.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            });
        }
    }

    pub fn is_focused(&self, key: K, window: &Window, cx: &App) -> bool {
        self.inputs
            .get(&key)
            .is_some_and(|state| gpui_kit::Focusable::focus_handle(state.read(cx), cx).is_focused(window))
    }
}

// 有框单行输入框的高度跟随当前密度的 `control_h`，与同一行的按钮、分段控件齐高。
// 组件库的 small 档是 1.5rem，而工作台 rem 是 13px，只剩 19.5px，比旁边控件矮一截。
// 密度由外壳每帧在界面线程上发布（`Metrics::publish`），这里不需要 cx；没发布过时取紧凑档。
// 按线程存放：界面只在一个线程上渲染，并行的测试各自一个线程，互不串档。
thread_local! {
    static FIELD_H: std::cell::Cell<f32> = std::cell::Cell::new(Metrics::compact().control_h);
}

pub fn field_h() -> f32 {
    FIELD_H.with(std::cell::Cell::get)
}

/// 文本框外观：小号、带 id，高度与按钮共享当前密度的控件尺寸。
pub fn text_input(id: impl Into<ElementId>, state: &Entity<InputState>, label: impl Into<SharedString>) -> Input {
    gpui_kit::Styled::h(Input::new(state).id(id).small().aria_label(label), px(field_h()))
}

/// 嵌在别的容器里的无外观输入框（单元格原位编辑、筛选条件块）：高度由容器决定，不套用表单高度。
pub fn inline_input(id: impl Into<ElementId>, state: &Entity<InputState>, label: impl Into<SharedString>) -> Input {
    Input::new(state).id(id).small().appearance(false).aria_label(label)
}

/// 无框搜索输入框：用于命令面板、目标选择器等头部内嵌搜索，不再叠第二圈边框与外发光。
pub fn borderless_input(id: impl Into<ElementId>, state: &Entity<InputState>, label: impl Into<SharedString>) -> Input {
    Input::new(state).id(id).small().appearance(false).bordered(false).focus_bordered(false).aria_label(label)
}

/// 搜索/筛选输入框左侧的前置图标容器：统一留出右侧间距，避免无外观输入框里光标贴在图标上。
pub fn input_prefix(name: IconName, size: f32, color: Hsla) -> gpui_kit::Div {
    div().mr(px(4.)).flex().items_center().child(icon(name, size, color))
}

/// 表单行：上方小标签，下方控件。
pub fn form_row(label: impl Into<SharedString>, control: impl IntoElement, p: &Palette) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .min_w_0()
        .child(div().text_size(px(TypeScale::SM)).font_weight(FontWeight::MEDIUM).text_color(p.text).child(label.into()))
        .child(control)
        .into_any_element()
}

use gpui_kit::prelude::FluentBuilder as _;

#[cfg(test)]
mod palette_tests {
    use super::*;

    fn luminance(color: Hsla) -> f32 {
        let rgba: gpui_kit::Rgba = color.into();
        let channel = |value: f32| {
            if value <= 0.03928 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
    }

    fn contrast(foreground: Hsla, background: Hsla) -> f32 {
        let (a, b) = (luminance(foreground), luminance(background));
        let (light, dark) = if a >= b { (a, b) } else { (b, a) };
        (light + 0.05) / (dark + 0.05)
    }

    fn all_palettes() -> Vec<(ThemePreset, Palette)> {
        let mut out = Vec::with_capacity(ThemePreset::ALL.len() * 2);
        for preset in ThemePreset::ALL {
            out.push((preset, Palette::for_preset(preset, false)));
            out.push((preset, Palette::for_preset(preset, true)));
        }
        out
    }

    #[test]
    fn code_selection_is_distinct_from_rows_and_preserves_syntax_contrast() {
        for (preset, p) in all_palettes() {
            assert_eq!(p.text_selection.a, 1.);
            assert_ne!(p.text_selection, blend_opaque(p.surface, p.selection));
            assert!(contrast(p.surface, p.text_selection) >= 1.3, "{preset:?} text selection too faint");
            assert!(contrast(p.text, p.text_selection) >= 4.5);
            assert!(contrast(p.on_danger(), p.danger) >= 4.5);
            for token in sql_token_colors(preset) {
                let fg = hex(if p.dark { token.dark } else { token.light });
                let ratio = contrast(fg, p.text_selection);
                assert!(ratio >= 4.5, "{preset:?} {} on selection dark={}: {ratio:.2}", token.scope, p.dark);
            }
        }
    }

    /// 正文、提示与状态文字在选中/悬停底上也达到 WCAG AA 的 4.5:1（覆盖全部 4 套预设 × 浅/深）。
    #[test]
    fn every_theme_keeps_faint_text_readable_on_selected_backgrounds() {
        for (preset, p) in all_palettes() {
            for background in [p.active, p.accent_soft, p.hover] {
                assert!(
                    contrast(p.text_faint, background) >= 4.5,
                    "{preset:?} dark={} faint on selected background: {:.2}",
                    p.dark,
                    contrast(p.text_faint, background)
                );
            }
            for (color, background) in [(p.ok, p.ok_soft), (p.warn, p.warn_soft), (p.danger, p.danger_soft), (p.info, p.accent_soft)] {
                assert!(
                    contrast(color, background) >= 4.5,
                    "{preset:?} dark={} status on soft background: {:.2}",
                    p.dark,
                    contrast(color, background)
                );
            }
        }
    }

    /// 正文、提示与状态文字在全部 4 套主题 × 浅/深模式下都达到 WCAG AA 的 4.5:1，
    /// 四级表面明度阶梯严格单调，且遮罩令牌与环境安全色带语义完备。
    #[test]
    fn every_theme_keeps_text_readable() {
        for (preset, p) in all_palettes() {
            for (name, fg) in [("text", p.text), ("muted", p.text_muted), ("faint", p.text_faint)] {
                for (surface_name, bg) in [("surface", p.surface), ("chrome", p.chrome), ("raised", p.raised), ("sunken", p.sunken)] {
                    let ratio = contrast(fg, bg);
                    assert!(ratio >= 4.5, "{preset:?} {name} on {surface_name}: {ratio:.2} (dark={})", p.dark);
                }
            }
            for (name, fg, bg) in [
                ("ok", p.ok, p.ok_soft),
                ("warn", p.warn, p.warn_soft),
                ("danger", p.danger, p.danger_soft),
                ("accent", p.accent_text, p.accent_soft),
            ] {
                let ratio = contrast(fg, bg);
                assert!(ratio >= 4.5, "{preset:?} {name} on soft: {ratio:.2} (dark={})", p.dark);
            }
            for (name, color) in [("ok", p.ok), ("warn", p.warn), ("danger", p.danger), ("info", p.info)] {
                let ratio = contrast(color, p.surface);
                assert!(ratio >= 4.5, "{preset:?} {name} on surface: {ratio:.2} (dark={})", p.dark);
            }
            assert_ne!(p.sunken, p.surface, "{preset:?}: 凹陷面和工作区不是同一色");
            assert_ne!(p.sunken, p.chrome, "{preset:?}: 凹陷面和外壳不是同一色");
            assert_ne!(p.sunken, p.raised, "{preset:?}: 凹陷面和浮层不是同一色");
            assert!(luminance(p.sunken) < luminance(p.surface), "{preset:?}: 凹陷面比工作区更沉");
            // 实心主按钮文字在强调底上满足 WCAG AA（≥ 4.5:1）。
            let on_accent_ratio = contrast(p.on_accent, p.accent);
            assert!(on_accent_ratio >= 4.5, "{preset:?} on_accent on accent: {on_accent_ratio:.2} (dark={})", p.dark);
            // 遮罩令牌必须半透明且全屏遮罩深于轻柔抽屉遮罩。
            assert!(p.scrim.a > p.scrim_soft.a && p.scrim_soft.a > 0.1 && p.scrim.a < 0.9, "{preset:?} dark={} scrim alpha", p.dark);
            // 环境安全色带：prod/test/dev/info 有明确语义色，空字符串与本地默认不画装饰。
            assert_eq!(env_tint("prod", &p), Some((p.danger, p.danger_soft)));
            assert_eq!(env_tint("test", &p), Some((p.warn, p.warn_soft)));
            assert_eq!(env_tint("dev", &p), Some((p.ok, p.ok_soft)));
            assert!(env_tint("info", &p).is_some());
            assert_eq!(env_tint("", &p), None);
            assert_eq!(env_tint("local", &p), None);
            assert!(env_accent_bar("prod", &p).is_some());
            assert!(env_accent_bar("", &p).is_none());
            assert!(env_accent_bar("local", &p).is_none());
        }
        // 全部 4 套预设的浅/深四级表面层级各自清晰严格单调。
        for preset in ThemePreset::ALL {
            let light = Palette::for_preset(preset, false);
            assert!(
                luminance(light.sunken) < luminance(light.chrome)
                    && luminance(light.chrome) < luminance(light.surface)
                    && luminance(light.surface) < luminance(light.raised),
                "{preset:?} 浅色四级表面明度应严格递增：sunken < chrome < surface < raised"
            );
            let dark = Palette::for_preset(preset, true);
            assert!(
                luminance(dark.sunken) < luminance(dark.surface)
                    && luminance(dark.surface) < luminance(dark.chrome)
                    && luminance(dark.chrome) < luminance(dark.raised),
                "{preset:?} 深色四级表面明度应严格递增：sunken < surface < chrome < raised"
            );
        }
    }

    /// 关键图标、焦点环与状态标记在实际背景上至少 3:1（WCAG 非文本对比度，覆盖全部 4 套预设 × 浅/深）。
    #[test]
    fn every_theme_keeps_icons_and_state_marks_above_three_to_one() {
        for (preset, p) in all_palettes() {
            for (name, fg, bg) in [
                ("idle icon on chrome", p.text_muted, p.chrome),
                ("idle icon on surface", p.text_muted, p.surface),
                ("active icon on surface", p.accent_text, p.surface),
                ("active icon on chrome", p.accent_text, p.chrome),
                ("quiet icon on hover", p.text_faint, p.hover),
                ("quiet icon on surface", p.text_faint, p.surface),
                ("dirty mark on chrome", p.text_muted, p.chrome),
                ("focus ring on surface", p.accent, p.surface),
                ("focus ring on chrome", p.accent, p.chrome),
            ] {
                let ratio = contrast(fg, bg);
                assert!(ratio >= 3., "{preset:?} {name}: {ratio:.2} (dark={})", p.dark);
            }
        }
    }

    /// chip 与类型徽标：每种色调的文字在自己的低饱和底上都过 4.5:1；徽标宽度固定、高度跟密度。
    #[test]
    fn chips_and_badges_are_low_saturation_and_readable() {
        for (preset, p) in all_palettes() {
            for tone in ChipTone::ALL {
                let (fg, bg) = tone.colors(&p);
                assert!(contrast(fg, bg) >= 4.5, "{preset:?} {tone:?} on its chip: {:.2} (dark={})", contrast(fg, bg), p.dark);
                assert!(bg.s <= 0.6 || bg.l <= 0.25 || bg.l >= 0.9, "{preset:?} {tone:?} 底色低饱和：{bg:?}");
            }
            assert_ne!(p.badge, p.surface, "{preset:?} 徽标底与工作区可区分");
            assert!(contrast(p.text_faint, p.badge) >= 4.5, "{preset:?} 徽标上的弱文字仍可读");
        }
        for m in [Metrics::compact(), Metrics::standard(), Metrics::relaxed()] {
            let p = Palette::light();
            let badge = chip_style(ChipTone::Neutral, true, &m, &p);
            let chip = chip_style(ChipTone::Ok, false, &m, &p);
            assert_eq!(badge.width, Some(ControlSize::BADGE_W), "徽标固定宽度");
            assert_eq!(chip.width, None, "chip 宽度跟文字");
            assert!(badge.height < m.row_h && chip.height < m.row_h, "徽标与 chip 比所在行矮");
            assert_eq!((badge.text_size, badge.radius), (TypeScale::XS, Radius::TAG));
        }
        let (c, s, r) = (Metrics::compact(), Metrics::standard(), Metrics::relaxed());
        assert!(c.chip_h() < s.chip_h() && s.chip_h() < r.chip_h());
        assert!(c.badge_h() < s.badge_h() && s.badge_h() < r.badge_h());
        assert_eq!((c.table_row_h(), c.input_h()), (c.row_h, c.control_h));
    }

    /// 间距刻度与密度映射：紧凑、标准取刻度本身，宽松上调一档，封顶 24。
    #[test]
    fn space_scale_maps_by_density() {
        assert_eq!(Space::ALL, [2., 4., 6., 8., 12., 16., 24.]);
        let (c, s, r) = (Metrics::compact(), Metrics::standard(), Metrics::relaxed());
        assert_eq!((c.space(Space::MD), s.space(Space::MD), r.space(Space::MD)), (8., 8., 12.));
        assert_eq!(r.space(Space::XXL), 24., "封顶");
        assert_eq!(c.space(5.), 6., "不在刻度上的值向上吸附");
    }

    /// 表格行三态：悬停、选中、焦点各不相同；只有一层分隔线。深色主题单独校准：
    /// 悬停底、分隔线在工作区上看得见，选中底比悬停更显眼（覆盖全部 4 套预设）。
    #[test]
    fn table_row_states_are_distinct_and_dark_theme_is_tuned() {
        for (_, p) in all_palettes() {
            let idle = row_style(RowState::Idle, &p);
            let hover = row_style(RowState::Hover, &p);
            let selected = row_style(RowState::Selected, &p);
            let focused = row_style(RowState::Focused, &p);
            assert_eq!(idle.bg, None);
            assert_ne!(hover.bg, selected.bg);
            assert_eq!(focused.bg, selected.bg);
            assert!(focused.ring.is_some() && selected.ring.is_none());
            assert!([idle, hover, selected, focused].iter().all(|s| s.divider == p.line_soft), "只有一层分隔线");
        }
        for preset in ThemePreset::ALL {
            let light = Palette::for_preset(preset, false);
            let dark = Palette::for_preset(preset, true);
            assert!(contrast(dark.hover, dark.surface) >= 1.25, "{preset:?} 深色悬停底在工作区上可见：{:.2}", contrast(dark.hover, dark.surface));
            assert!(contrast(dark.line, dark.surface) >= 1.25, "{preset:?} 深色分隔线可见：{:.2}", contrast(dark.line, dark.surface));
            assert!(contrast(dark.line_soft, dark.surface) >= 1.1, "{preset:?} 深色行分隔线可见：{:.2}", contrast(dark.line_soft, dark.surface));
            assert!(dark.selection.a > light.selection.a, "{preset:?} 深色选中底单独加浓，不是浅色的反转");
            assert_ne!(dark.badge, dark.hover, "{preset:?} 徽标底与悬停底不同，悬停行里的徽标仍看得见");
        }
    }

    /// 三档密度必须真的拉开行高，否则切换只是文案变化。
    /// 紧凑与标准按规范 S9（紧凑 26/23/26、标准 32/30/30，行/树/控件）；宽松不小于标准。
    #[test]
    fn density_metrics_are_distinct_and_ordered() {
        let (compact, standard, relaxed) = (Metrics::compact(), Metrics::standard(), Metrics::relaxed());
        assert!(compact.row_h < standard.row_h && standard.row_h < relaxed.row_h);
        assert!(compact.tree_row_h < standard.tree_row_h && standard.tree_row_h < relaxed.tree_row_h);
        assert!(compact.control_h < standard.control_h && standard.control_h < relaxed.control_h);
        assert!(compact.pad < standard.pad && standard.pad < relaxed.pad);
        assert_eq!(relaxed.pad, 12., "宽松档保留锁定的 pad");
        assert_eq!((compact.page_pad, compact.page_pad_y), (16., 14.));
        assert_eq!((standard.page_pad, standard.page_pad_y), (20., 18.));
        assert_eq!((relaxed.page_pad, relaxed.page_pad_y), (26., 24.));
        assert!(compact.page_pad < standard.page_pad && standard.page_pad < relaxed.page_pad);
        assert!(compact.page_pad_y < standard.page_pad_y && standard.page_pad_y < relaxed.page_pad_y);
        assert_eq!((compact.pane_pad(), standard.pane_pad(), relaxed.pane_pad()), (10., 12., 16.));
        assert_eq!((compact.section_gap(), standard.section_gap(), relaxed.section_gap()), (12., 16., 20.));
        assert_eq!((compact.card_pad(), standard.card_pad(), relaxed.card_pad()), (12., 14., 18.));
        assert_eq!((compact.header_h(), standard.header_h(), relaxed.header_h()), (42., 48., 54.));
        assert!(compact.pane_pad() < standard.pane_pad() && standard.pane_pad() < relaxed.pane_pad());
        assert!(compact.section_gap() < standard.section_gap() && standard.section_gap() < relaxed.section_gap());
        assert!(compact.card_pad() < standard.card_pad() && standard.card_pad() < relaxed.card_pad());
        assert!(compact.header_h() < standard.header_h() && standard.header_h() < relaxed.header_h());
        assert_eq!(relaxed.page_pad_for(NARROW_PAGE_WIDTH), relaxed.page_pad, "760 不钳制");
        assert_eq!(relaxed.page_pad_for(NARROW_PAGE_WIDTH - 1.), compact.page_pad, "窄于 760 收到紧凑水平边距");
        assert_eq!(standard.for_viewport(400.).page_pad, compact.page_pad);
        assert_eq!(standard.for_viewport(400.).page_pad_y, standard.page_pad_y, "钳制不动垂直边距");
        assert_eq!(compact.for_viewport(320.).page_pad, compact.page_pad);
        assert_eq!((compact.row_h, compact.tree_row_h, compact.control_h), (26., 23., 26.), "紧凑密度按规范 S2.2 / S9");
        assert_eq!((standard.row_h, standard.tree_row_h, standard.control_h), (32., 28., 30.), "标准密度：树行 28");
        assert_eq!((relaxed.row_h, relaxed.tree_row_h, relaxed.control_h), (40., 36., 34.), "宽松密度不小于标准");
        assert_eq!(crate::app::Shell::default().density, crate::app::Density::Compact, "默认密度为紧凑（规范 S9）");
    }

    /// 自定义可点元素的四态：可用时有 hover/active 底色与 2px 焦点环，禁用时全部去掉且不可聚焦。
    /// 焦点环在全部 4 套预设 × 浅/深的工作区、外壳、浮层、悬停底上都达到非文字元素的 3:1。
    #[test]
    fn interactive_states_have_visible_focus_ring_in_both_themes() {
        for (preset, p) in all_palettes() {
            let on = interaction_style(&p, false);
            assert_eq!(on.ring_width, 2., "焦点环 2px");
            assert!(on.focusable && on.opacity == 1.);
            assert_ne!(on.hover_bg, None);
            assert_ne!(on.active_bg, on.hover_bg, "按下与悬停可区分");
            let ring = on.ring.expect("可用时有焦点环");
            for (name, bg) in [("surface", p.surface), ("chrome", p.chrome), ("raised", p.raised), ("rail", p.rail), ("hover", p.hover), ("sunken", p.sunken)] {
                let ratio = contrast(ring, bg);
                assert!(ratio >= 3., "{preset:?} focus ring on {name}: {ratio:.2} (dark={})", p.dark);
            }
            let off = interaction_style(&p, true);
            assert_eq!((off.hover_bg, off.active_bg, off.ring, off.focusable), (None, None, None, false), "禁用去掉反馈且不可聚焦");
            assert!(off.opacity < 1.);
        }
    }

    #[test]
    fn solid_action_focus_rings_contrast_with_the_button_fill() {
        for (preset, p) in all_palettes() {
            for (variant, fill, expected) in [
                (ActionVariant::Primary, p.accent, p.on_accent),
                (ActionVariant::Danger, p.danger, p.on_danger()),
            ] {
                let ring = variant.interaction(&p, false).ring.unwrap();
                assert_eq!(ring, expected);
                assert!(contrast(ring, fill) >= 3., "{preset:?} {variant:?} dark={}", p.dark);
                assert!(variant.interaction(&p, true).ring.is_none());
            }
            for variant in [ActionVariant::Ghost, ActionVariant::Secondary, ActionVariant::Subtle, ActionVariant::DangerSoft] {
                assert_eq!(variant.interaction(&p, false).ring, interaction_style(&p, false).ring);
            }
        }
    }

    /// 焦点环只描一圈边，不涂满元素：没有背景的活动栏按钮、未选中的标签/分段项/列表行聚焦时，
    /// 中间的图标与文字底色不变。gpui 的外侧投影是一块实心矩形（只靠不透明背景遮住中间），
    /// 内侧阴影则挖掉 `bounds.dilate(-spread)` 的洞，只着色边缘。
    #[test]
    fn focus_ring_outlines_the_element_without_filling_it() {
        for (_, p) in all_palettes() {
            let style = interaction_style(&p, false);
            let ring = focus_ring(style.ring.unwrap(), style.ring_width);
            assert!(ring.inset, "内侧环：不会在无背景元素上涂出整块强调色");
            assert_eq!((ring.blur_radius, ring.spread_radius), (px(0.), px(2.)), "2px 实线，不模糊");
            assert_eq!(ring.offset, gpui_kit::point(px(0.), px(0.)));
            // 活动栏按钮、紧凑分段项、结果标签：环内都留出未着色的内容区。
            for (w, h) in [(40., 40.), (60., 22.), (90., 26.)] {
                let bounds = gpui_kit::Bounds::new(gpui_kit::point(px(0.), px(0.)), gpui_kit::size(px(w), px(h)));
                let hole = bounds.dilate(-ring.spread_radius);
                assert_eq!((hole.size.width, hole.size.height), (px(w - 4.), px(h - 4.)), "中间不着色");
            }
        }
    }
}

#[cfg(test)]
mod field_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{Render, TestAppContext};

    struct Probe {
        fields: Fields<u8>,
        value: String,
    }

    impl Render for Probe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let value = self.value.clone();
            let state = self.fields.bind(1u8, &value, FieldSpec { placeholder: "p", masked: false }, window, cx, |this: &mut Self, _, value, _| this.value = value);
            div().size_full().child(text_input("probe", &state, "probe"))
        }
    }

    #[gpui_kit::test]
    fn typed_text_survives_render_and_model_changes_flow_back(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |_, cx| cx.new(|_| Probe { fields: Fields::default(), value: String::new() })).unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("probe", cx);
            window.input("ab", cx);
        })
        .unwrap();
        let value = cx.update(|cx| view.read(cx).value.clone());
        assert_eq!(value, "ab", "渲染不能在输入事件送达前把刚打的字冲掉");
        cx.update(|cx| view.update(cx, |probe, _| probe.value = "从模型改".into()));
        cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
        let shown = cx.update(|cx| view.read(cx).fields.inputs.get(&1).unwrap().read(cx).value().to_string());
        assert_eq!(shown, "从模型改", "模型自己变了要推回文本框");
    }
}


#[cfg(test)]
mod interactive_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{Render, TestAppContext};

    struct Probe {
        disabled: bool,
    }

    impl Render for Probe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            div().size_full().child(interactive(div().id("probe-item"), &p, self.disabled).w(px(80.)).h(px(24.)).child("probe"))
        }
    }

    fn focus_after_tab(disabled: bool, dark: bool, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(dark, cx);
        });
        let (window, _) = cx.update(|cx| gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |_, cx| cx.new(|_| Probe { disabled })).unwrap());
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.focus_next(cx);
            window.render_frame(cx);
            window.focused(cx).is_some()
        })
        .unwrap()
    }

    /// 键盘 Tab 能停到可用的自定义可点元素上（焦点环随之出现），禁用的不能。
    #[gpui_kit::test]
    fn interactive_element_is_a_tab_stop_unless_disabled_light(cx: &mut TestAppContext) {
        assert!(focus_after_tab(false, false, cx), "浅色：可用元素是 Tab 停靠点");
    }

    #[gpui_kit::test]
    fn interactive_element_is_a_tab_stop_unless_disabled_dark(cx: &mut TestAppContext) {
        assert!(focus_after_tab(false, true, cx), "深色：可用元素是 Tab 停靠点");
    }

    #[gpui_kit::test]
    fn disabled_interactive_element_is_skipped_by_tab(cx: &mut TestAppContext) {
        assert!(!focus_after_tab(true, false, cx), "禁用元素不可聚焦");
    }

    /// 网格/编辑器/树一类的焦点容器持有焦点时，鼠标点一下自定义可点元素（标签、分段项、活动栏按钮）：
    /// 点击照常触发，但键盘焦点留在原容器，既有快捷键不受影响。
    struct Holder {
        grid: gpui_kit::FocusHandle,
        clicks: u32,
    }

    impl Render for Holder {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().id("holder-grid").track_focus(&self.grid).w(px(200.)).h(px(100.)).child("grid"))
                .child(
                    interactive(div().id("holder-tab"), &p, false)
                        .test_support()
                        .w(px(80.))
                        .h(px(24.))
                        .child("tab")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clicks += 1;
                            cx.notify();
                        })),
                )
        }
    }

    #[gpui_kit::test]
    fn clicking_an_interactive_element_keeps_focus_where_it_was(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |_, cx| cx.new(|cx| Holder { grid: cx.focus_handle(), clicks: 0 })).unwrap()
        });
        let grid = cx.update(|cx| view.read(cx).grid.clone());
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.focus(&grid, cx);
            window.render_frame(cx);
            window.click("holder-tab", cx);
            window.render_frame(cx);
            assert!(grid.is_focused(window), "点击后焦点仍在网格上");
        })
        .unwrap();
        assert_eq!(cx.update(|cx| view.read(cx).clicks), 1, "点击照常生效");
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// 允许不走字号/圆角 token 的表达式。每条都写明理由；其余一律必须是 `TypeScale::*` / `Radius::*`。
    const EXCEPTIONS: &[(&str, &str, &str)] = &[
        ("ui/kit.rs", "px((size * 0.42).max(8.))", "引擎徽标里的两字母缩写随徽标尺寸等比缩放，属于图形而非排版"),
        ("ui/kit.rs", "px((size / 4.).max(3.))", "引擎徽标方块的圆角随徽标尺寸等比缩放，属于图形"),
        ("ui/kit.rs", "px(size)", "kit::title 与 kit::control_text 的实现；调用方的 size 参数本身被本测试按 TypeScale 检查"),
        ("ui/editor_proto.rs", "px(self.font_size)", "SQL 编辑器字号来自用户设置（规范 S4.1：编辑器字号由设置控制）"),
        ("app/shell/chrome.rs", "px(size * 0.28)", "品牌标记的圆角随尺寸等比缩放，属于图形"),
        ("app/views/query/plan_canvas.rs", "px(text_sm)", "计划画布节点卡片随画布缩放：字号为 TypeScale::SM × 缩放"),
        ("app/views/query/plan_canvas.rs", "px(text_xs)", "计划画布节点卡片随画布缩放：字号为 TypeScale::XS × 缩放"),
        ("app/views/query/plan_canvas.rs", "px(radius)", "计划画布节点卡片随画布缩放：圆角为 Radius::PANEL × 缩放"),
        ("app/views/query/plan_canvas.rs", "px(tag_radius)", "计划画布访问方式标签随画布缩放：圆角为 Radius::TAG × 缩放"),
    ];

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// 取 `open` 之后、与之配对的右括号之前的文本。
    fn balanced(text: &str, open: usize) -> Option<&str> {
        let mut depth = 0usize;
        for (offset, ch) in text[open..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&text[open + 1..open + offset]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// 按顶层逗号切分参数。
    fn args(text: &str) -> Vec<String> {
        let (mut out, mut depth, mut current) = (Vec::new(), 0i32, String::new());
        for ch in text.chars() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(current.trim().to_owned());
                    current.clear();
                    continue;
                }
                _ => {}
            }
            current.push(ch);
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_owned());
        }
        out
    }

    /// 去掉注释行与测试模块，只看产品代码。
    fn product_source(text: &str) -> String {
        let mut out = String::new();
        for line in text.lines() {
            if line.trim_start().starts_with("mod token_tests") {
                break;
            }
            if line.trim_start().starts_with("//") {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// (文件, 调用, 实参) 中不合规的那些。
    pub(super) fn violations(files: &[(String, String)]) -> Vec<String> {
        let mut bad = Vec::new();
        for (name, text) in files {
            let source = product_source(text);
            for (call, token) in [(".text_size(", "px(TypeScale::"), (".rounded(", "px(Radius::")] {
                for (at, _) in source.match_indices(call) {
                    let Some(arg) = balanced(&source, at + call.len() - 1) else { continue };
                    let arg = arg.trim();
                    let tokenized = arg.starts_with(token) && arg.ends_with(')') && arg[token.len()..arg.len() - 1].chars().all(|c| c.is_ascii_uppercase() || c == '_');
                    let excepted = EXCEPTIONS.iter().any(|(file, expr, _)| file == name && *expr == arg);
                    if !tokenized && !excepted {
                        bad.push(format!("{name}: {call}{arg})"));
                    }
                }
            }
            for call in ["kit::title(", "(title("] {
                for (at, _) in source.match_indices(call) {
                    if call == "(title(" && name != "ui/kit.rs" {
                        continue;
                    }
                    let Some(inner) = balanced(&source, at + call.len() - 1) else { continue };
                    let parts = args(inner);
                    if parts.len() == 3 && !parts[1].starts_with("TypeScale::") {
                        bad.push(format!("{name}: title(.., {}, ..)", parts[1]));
                    }
                }
            }
        }
        bad
    }

    fn sources() -> Vec<(String, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut paths = Vec::new();
        rust_files(&root.join("app"), &mut paths);
        rust_files(&root.join("ui"), &mut paths);
        paths
            .into_iter()
            .map(|path| {
                let name = path.strip_prefix(&root).unwrap().to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
                (name, std::fs::read_to_string(&path).unwrap())
            })
            .collect()
    }

    /// app/ 与 ui/ 的字号只取五档刻度、圆角只取标签 3 / 控件 4 / 面板 6；例外逐条列出理由。
    #[test]
    fn style_literals_follow_design_tokens() {
        assert_eq!([TypeScale::XS, TypeScale::SM, TypeScale::MD, TypeScale::LG, TypeScale::XL], [11., 12., 13., 15., 18.], "规范 S4.1 五档字号");
        assert_eq!((Radius::TAG, Radius::CONTROL, Radius::PANEL), (4., 6., 10.), "现代圆角三档：标签 4 / 控件 6 / 面板 10");
        let files = sources();
        assert!(files.len() > 20, "扫描到了 app/ 与 ui/ 的源码");
        let bad = violations(&files);
        assert!(bad.is_empty(), "以下样式没有走设计 token：\n{}", bad.join("\n"));
        // 间距与尺寸：各视图目录的裸 px(n) 计数不超过棘轮上限。
        assert_px_ratchet(&files);
        for (file, expr, reason) in EXCEPTIONS {
            assert!(!reason.is_empty());
            assert!(files.iter().any(|(name, text)| name == file && text.contains(expr)), "例外 {file} {expr} 已不存在，应从清单删除");
        }
    }

    /// 裸 `px(n)` 的棘轮上限：按视图目录统计产品代码里写死数字的间距与尺寸（不含测试模块与注释行）。
    /// 上限起始于 2026-11-20 建档时的计数（外壳 590、对比 94、表数据 153、Mongo 58、查询 190、Redis 267、结构 236），只许下降。改到某个目录、换成 `Space` / `Metrics` /
    /// `ControlSize` 等 token 后，把这里的数字一起改小；新增视图目录必须在这里登记。
    pub(super) const PX_CEILINGS: &[(&str, usize)] = &[
        // 2026-11-23（T8）kit::modal_surface / modal_card / segment_track / 下拉触发按钮收口后按当前计数下调：
        // 外壳 495 → 414、表数据 135 → 88、查询 155 → 36、Redis 169 → 165、结构 189 → 163、导出 44 → 39。
        // 2026-11-21（T8）按当前计数下调：改到的目录（外壳、对比、表数据、Mongo、查询、Redis、结构）都比建档时少。
        // 2026-12-07（UI/UX 重塑 T1–T6）全仓收口到设计令牌后按当前计数进一步下调（合计再降 226 处）：
        // 外壳 414 → 337、对比 69 → 0、关系图 32 → 20、表数据 88 → 78、Mongo 41 → 26、查询 36 → 32、Redis 165 → 160、结构 163 → 129。
        ("app/shell", 337),
        ("app/views", 0),
        ("app/views/admin", 35),
        ("app/views/compare", 0),
        ("app/views/connections", 0),
        ("app/views/diagram", 20),
        ("app/views/export", 39),
        ("app/views/grid", 78),
        ("app/views/history", 0),
        ("app/views/mongo", 26),
        // 2026-11-21（T1）对象编辑器只登记模块与草稿状态，还没有 GPUI 视图，裸 px 为 0。
        ("app/views/object_editor", 0),
        ("app/views/overview", 0),
        ("app/views/query", 32),
        ("app/views/redis", 160),
        ("app/views/settings", 0),
        ("app/views/structure", 129),
        ("app/views/welcome", 0),
    ];

    /// 产品代码部分：去掉注释行，遇到 `#[cfg(test)]` 模块即止；独立的测试文件整份不算。
    fn product_code(name: &str, text: &str) -> String {
        let file = name.rsplit('/').next().unwrap_or(name);
        if file == "tests.rs" || file.ends_with("_tests.rs") {
            return String::new();
        }
        let lines: Vec<&str> = text.lines().collect();
        let mut out = String::new();
        for (ix, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("#[cfg(test)]") && lines.get(ix + 1).is_some_and(|next| next.trim_start().starts_with("mod ")) {
                break;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// `px(` 之后紧跟数字字面量（可带负号）的次数。`px(Space::MD)`、`px(m.row_h)` 不算。
    pub(super) fn bare_px_count(source: &str) -> usize {
        source
            .match_indices("px(")
            .filter(|(at, _)| {
                let before = source[..*at].chars().next_back();
                if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return false;
                }
                let rest = source[at + 3..].trim_start();
                let rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
                rest.chars().next().is_some_and(|c| c.is_ascii_digit())
            })
            .count()
    }

    /// 文件归入的棘轮组：`app/views/<目录>`、`app/views`（直属文件）与 `app/shell`；其余不统计。
    pub(super) fn ratchet_group(name: &str) -> Option<String> {
        if let Some(rest) = name.strip_prefix("app/views/") {
            return Some(match rest.split_once('/') {
                Some((dir, _)) => format!("app/views/{dir}"),
                None => "app/views".to_owned(),
            });
        }
        name.starts_with("app/shell/").then(|| "app/shell".to_owned())
    }

    pub(super) fn px_counts(files: &[(String, String)]) -> std::collections::BTreeMap<String, usize> {
        let mut counts = std::collections::BTreeMap::new();
        for (name, text) in files {
            if let Some(group) = ratchet_group(name) {
                *counts.entry(group).or_insert(0) += bare_px_count(&product_code(name, text));
            }
        }
        counts
    }

    /// 超过上限、或没有登记上限的组。
    pub(super) fn px_ratchet_violations(counts: &std::collections::BTreeMap<String, usize>, ceilings: &[(&str, usize)]) -> Vec<String> {
        let mut bad = Vec::new();
        for (group, count) in counts {
            match ceilings.iter().find(|(name, _)| name == group) {
                Some((_, ceiling)) if count > ceiling => bad.push(format!("{group}: 裸 px(n) {count} 处，超过上限 {ceiling}；新代码改用 Space / Metrics / ControlSize token")),
                Some(_) => {}
                None => bad.push(format!("{group}: 裸 px(n) {count} 处，没有登记上限；在 PX_CEILINGS 里加一行")),
            }
        }
        bad
    }

    /// 视图目录与外壳里的裸 `px(n)` 不超过棘轮上限（`style_literals_follow_design_tokens` 调用）。
    fn assert_px_ratchet(files: &[(String, String)]) {
        let counts = px_counts(files);
        assert!(counts.contains_key("app/shell") && counts.len() > 5, "扫描到了各视图目录：{counts:?}");
        let bad = px_ratchet_violations(&counts, PX_CEILINGS);
        assert!(bad.is_empty(), "裸 px(n) 棘轮：\n{}", bad.join("\n"));
        for (group, _) in PX_CEILINGS {
            assert!(counts.contains_key(*group), "上限 {group} 对应的目录已不存在，应从清单删除");
        }
    }

    /// 棘轮本身：多一处裸 px 就失败；token、注释与测试模块不计数。
    #[test]
    fn px_ratchet_counts_bare_literals_only() {
        assert_eq!(bare_px_count("div().p(px(8.)).h(px(-1.)).w(px( 12.0))"), 3);
        assert_eq!(bare_px_count("div().p(px(Space::MD)).h(px(m.row_h)).w(px(size * 2.))"), 0);
        assert_eq!(bare_px_count("let x = opx(3.); my_px(4.)"), 0);
        let file = "fn a() { div().p(px(4.)); }\n// div().p(px(5.))\n#[cfg(test)]\nmod tests {\n fn b() { px(9.); }\n}\n";
        assert_eq!(bare_px_count(&product_code("app/views/redis/view.rs", file)), 1);
        assert_eq!(product_code("app/views/redis/tests.rs", file), "");
        assert_eq!(ratchet_group("app/views/redis/view.rs").as_deref(), Some("app/views/redis"));
        assert_eq!(ratchet_group("app/views/mod.rs").as_deref(), Some("app/views"));
        assert_eq!(ratchet_group("app/shell/chrome.rs").as_deref(), Some("app/shell"));
        assert_eq!(ratchet_group("ui/kit.rs"), None);
        let files = vec![("app/views/probe/mod.rs".to_owned(), "div().p(px(4.)).m(px(2.))".to_owned())];
        let counts = px_counts(&files);
        assert!(px_ratchet_violations(&counts, &[("app/views/probe", 2)]).is_empty());
        let over = px_ratchet_violations(&counts, &[("app/views/probe", 1)]);
        assert_eq!(over.len(), 1, "多一处就失败");
        assert!(over[0].contains("app/views/probe"));
        assert_eq!(px_ratchet_violations(&counts, &[]).len(), 1, "未登记的目录也失败");
    }

    /// 回退任何一处替换（裸字号、旧圆角、标题裸字号）都会被扫描抓到。
    #[test]
    fn style_scan_rejects_reverted_literals() {
        for (snippet, hint) in [
            ("div().text_size(px(12.5))", "12.5"),
            ("div().text_size(px(12.))", "12."),
            ("div().rounded(px(8.))", "8."),
            ("div().rounded(px(6.))", "6."),
            ("kit::title(text, 16., &p)", "16."),
            ("div().child(title(heading, 14., p))", "14."),
            ("div().text_size(px(TypeScale::SM + 1.))", "+ 1."),
        ] {
            let file = if snippet.contains("(title(") { "ui/kit.rs" } else { "app/views/probe.rs" };
            let bad = violations(&[(file.to_owned(), snippet.to_owned())]);
            assert_eq!(bad.len(), 1, "{snippet} 必须被拒绝");
            assert!(bad[0].contains(hint));
        }
        let ok = violations(&[(
            "app/views/probe.rs".to_owned(),
            "div().text_size(px(TypeScale::SM)).rounded(px(Radius::PANEL)).child(kit::title(t, TypeScale::LG, &p))".to_owned(),
        )]);
        assert!(ok.is_empty(), "{ok:?}");
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{Bounds, Point, Render, TestAppContext, WindowBounds, WindowOptions};

    const HEADING: &str = "还没有表";
    const DETAIL: &str = "连接数据库后这里会列出表，也可以用 Ctrl+N 新建查询。";

    struct Probe {
        kind: StateKind,
        action: bool,
        clicks: u32,
    }

    impl Render for Probe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            let action = self.action.then(|| {
                primary_button("state-action-button", None, "重试", cx.listener(|this: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                    this.clicks += 1;
                    cx.notify();
                }))
                .into_any_element()
            });
            let block = match (self.kind, action) {
                (StateKind::NoData, None) => empty_state(IconName::Database, HEADING, DETAIL, &p).into_any_element(),
                (StateKind::NoData, Some(action)) => empty_state_with_action(IconName::Database, HEADING, DETAIL, action, &p).into_any_element(),
                (StateKind::NoMatch, None) => no_match_state(IconName::Search, HEADING, DETAIL, &p).into_any_element(),
                (StateKind::NoMatch, Some(action)) => no_match_state_with_action(IconName::Search, HEADING, DETAIL, action, &p).into_any_element(),
                (StateKind::Error, None) => error_state(HEADING, DETAIL, &p).into_any_element(),
                (StateKind::Error, Some(action)) => error_state_with_action(HEADING, DETAIL, action, &p).into_any_element(),
            };
            div().id("state-host").test_support().size_full().child(block)
        }
    }

    fn open(cx: &mut TestAppContext, width: f32, height: f32, kind: StateKind, action: bool) -> (gpui_kit::AnyWindowHandle, Entity<Probe>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(false, cx);
        });
        let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(width), px(height)) };
        cx.update(|cx| {
            gpui_kit::open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, cx, |_, cx| {
                cx.new(|_| Probe { kind, action, clicks: 0 })
            })
            .expect("state window")
        })
    }

    /// 空/错误态左对齐成块（规范 S8.5、需求 R4）：图标、标题、说明、主操作都贴左侧文字列，
    /// 不是整块居中；说明最宽 360 并在 1360/900/640 都不越出视口。主操作真的可点。
    #[gpui_kit::test]
    fn states_are_left_aligned_with_their_action_at_every_width(cx: &mut TestAppContext) {
        for width in [1360., 900., 640.] {
            let (window, view) = open(cx, width, 900., StateKind::NoData, true);
            let (host, detail, action, button) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    (
                        window.find("state-host").bounds(),
                        window.find("empty-state-detail").bounds(),
                        window.find("state-action").bounds(),
                        window.find("state-action-button").bounds(),
                    )
                })
                .unwrap();
            let inset = f32::from(detail.origin.x - host.origin.x);
            assert!((inset - 12.).abs() < 0.5, "{width}: 说明贴左侧内边距，不是居中（实际 {inset}）");
            assert!((f32::from(action.origin.x - detail.origin.x)).abs() < 0.5, "{width}: 主操作与说明同一列");
            let button_inset = f32::from(button.origin.x - detail.origin.x);
            assert!((button_inset - STATE_ACTION_INSET).abs() < 0.5, "{width}: 主操作与标题文字左对齐（实际 {button_inset}）");
            assert!(f32::from(button.size.width) < 200., "{width}: 主操作按内容宽，不被拉成整行（实际 {}）", f32::from(button.size.width));
            assert!(f32::from(detail.size.width) <= STATE_DETAIL_MAX_W + 0.5, "{width}: 说明最宽 {STATE_DETAIL_MAX_W}");
            let right = f32::from(detail.origin.x + detail.size.width);
            assert!(right <= f32::from(host.origin.x + host.size.width) + 0.5, "{width}: 说明右缘 {right} 越出视口");
            cx.update_window(window, |_, window, cx| window.click("state-action-button", cx)).unwrap();
            assert_eq!(cx.update(|cx| view.read(cx).clicks), 1, "{width}: 主操作可点");
        }
    }

    /// 三类语义共用一份排版与几何，只换图标色调：无数据 / 无命中 / 错误不能各画一套。
    #[gpui_kit::test]
    fn empty_no_match_and_error_share_one_layout_with_distinct_tones(cx: &mut TestAppContext) {
        for p in [Palette::light(), Palette::dark()] {
            let data = StateKind::NoData.icon_colors(&p);
            let no_match = StateKind::NoMatch.icon_colors(&p);
            let error = StateKind::Error.icon_colors(&p);
            assert_eq!(data, (p.accent_text, p.accent_soft), "无数据用强调浅底");
            assert_eq!(no_match, (p.text_muted, p.hover), "无命中用中性底，不报警");
            assert_eq!(error, (p.danger, p.danger_soft), "错误用危险色");
            assert_ne!(data.1, no_match.1, "无数据与无命中底色不同");
            assert_ne!(no_match.1, error.1, "无命中与错误底色不同");
        }
        let mut geometry = Vec::new();
        for (kind, block_id, detail_id) in [
            (StateKind::NoData, "empty-state", "empty-state-detail"),
            (StateKind::NoMatch, "no-match-state", "empty-state-detail"),
            (StateKind::Error, "error-state", "error-state-detail"),
        ] {
            let (window, _) = open(cx, 900., 600., kind, false);
            let (block, detail) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    (window.find(block_id).bounds(), window.find(detail_id).bounds())
                })
                .unwrap();
            let inset = f32::from(detail.origin.x - block.origin.x);
            assert!((inset - 12.).abs() < 0.5, "{block_id}: 三种语义的说明都在同一列（实际 {inset}）");
            geometry.push((f32::from(detail.origin.y - block.origin.y), f32::from(block.size.height), f32::from(detail.size.width)));
        }
        assert_eq!(geometry[0], geometry[1], "无数据与无命中共用同一几何");
        assert_eq!(geometry[1], geometry[2], "无命中与错误共用同一几何");
    }

    struct LoadingProbe {
        layout: Metrics,
        inline: bool,
    }

    impl Render for LoadingProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            let body = if self.inline {
                inline_loading("正在读取表…", &self.layout, &p).into_any_element()
            } else {
                loading_state("正在读取表…", &p).size_full().into_any_element()
            };
            div().id("state-host").test_support().size_full().child(body)
        }
    }

    fn open_loading(cx: &mut TestAppContext, layout: Metrics, inline: bool) -> gpui_kit::AnyWindowHandle {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(false, cx);
        });
        let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(640.), px(400.)) };
        cx.update(|cx| {
            let (window, _) = gpui_kit::open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, cx, |_, cx| {
                cx.new(|_| LoadingProbe { layout, inline })
            })
            .expect("loading window");
            window
        })
    }

    /// 局部加载是一行（行高 = `strip_h`、内容宽、贴左侧），首屏加载才整块；
    /// 两者不能互相冒充（需求 R4：加载优先骨架/增量，局部不整块换转圈）。
    #[gpui_kit::test]
    fn local_loading_stays_one_line_while_first_screen_loading_fills_the_block(cx: &mut TestAppContext) {
        let layout = Metrics::compact();
        let window = open_loading(cx, layout, true);
        let (host, inline) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (window.find("state-host").bounds(), window.find("inline-loading").bounds())
            })
            .unwrap();
        assert!((f32::from(inline.size.height) - layout.strip_h()).abs() < 0.5, "局部加载只有一行高");
        assert!((f32::from(inline.origin.x - host.origin.x)).abs() < 0.5, "局部加载贴左侧，不居中");
        let window = open_loading(cx, layout, false);
        let (host, block) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (window.find("state-host").bounds(), window.find("loading-state").bounds())
            })
            .unwrap();
        assert!((f32::from(block.size.width) - f32::from(host.size.width)).abs() < 0.5, "首屏加载整块占满");
        assert!(f32::from(block.size.height) > layout.strip_h() * 2., "首屏加载是整块，不是一行");
    }

    struct SkeletonProbe {
        layout: Metrics,
    }

    impl Render for SkeletonProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            div().id("state-host").test_support().size_full().flex().flex_col().child(skeleton_state(5, &self.layout, &p))
        }
    }

    /// 首屏骨架按当前密度排行，行数正好是请求数；它替代整块转圈，不额外叠一层全屏 Spinner。
    #[gpui_kit::test]
    fn skeleton_state_is_density_driven_and_replaces_the_full_screen_spinner(cx: &mut TestAppContext) {
        for (layout, row_h) in [(Metrics::compact(), 26.), (Metrics::standard(), 32.)] {
            cx.update(|cx| {
                gpui_kit::init(cx);
                apply_theme(false, cx);
            });
            let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(900.), px(600.)) };
            let window = cx.update(|cx| {
                let (window, _) = gpui_kit::open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, cx, |_, cx| {
                    cx.new(|_| SkeletonProbe { layout })
                })
                .expect("skeleton window");
                window
            });
            let (rows, spinner) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let rows: Vec<f32> = (0usize..5).map(|index| f32::from(window.find(("skeleton-row", index)).bounds().size.height)).collect();
                    (rows, window.try_find("loading-state").is_some())
                })
                .unwrap();
            assert_eq!(rows, vec![row_h; 5], "骨架行高随密度（{row_h}）");
            assert!(!spinner, "骨架不叠一层全屏转圈");
            let extra = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    window.try_find(("skeleton-row", 5usize)).is_some()
                })
                .unwrap();
            assert!(!extra, "只画请求的行数");
        }
    }

    struct RowProbe;

    impl Render for RowProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            div().size_full().child(row_states(div().id("managed-row").child("行"), &p))
        }
    }

    /// 反向：容器持有焦点的列表行（`row_states`）不是 Tab 停靠点，Tab 不会跑进行里；
    /// 焦点仍留在树/面板容器上，快捷键照常生效（规范 S12.3）。
    #[gpui_kit::test]
    fn row_states_are_not_tab_stops(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(false, cx);
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| RowProbe)).expect("row window")
        });
        let focused = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.focus_next(cx);
                window.render_frame(cx);
                window.focused(cx).is_some()
            })
            .unwrap();
        assert!(!focused, "列表行不抢键盘焦点");
    }
}

#[cfg(test)]
mod metric_tests {
    use super::*;
    use gpui_kit::TestAppContext;

    /// 派生高度只由密度决定：紧凑/标准/宽松三档严格递增，且不是写死的常量。
    #[test]
    fn derived_heights_follow_density_and_never_coincide() {
        let (compact, standard, relaxed) = (Metrics::compact(), Metrics::standard(), Metrics::relaxed());
        assert_eq!(
            (compact.toolbar_h(), compact.bar_h(), compact.tools_h(), compact.strip_h()),
            (36., 30., 34., 20.),
            "紧凑派生高度（规范 S12.2：bar_h 紧凑 30）"
        );
        assert_eq!((standard.toolbar_h(), standard.bar_h(), standard.tools_h(), standard.strip_h()), (40., 34., 38., 22.));
        assert_eq!((relaxed.toolbar_h(), relaxed.bar_h(), relaxed.tools_h(), relaxed.strip_h()), (44., 38., 42., 24.));
        for (left, right) in [(&compact, &standard), (&standard, &relaxed)] {
            assert!(left.toolbar_h() < right.toolbar_h());
            assert!(left.bar_h() < right.bar_h());
            assert!(left.tools_h() < right.tools_h());
            assert!(left.strip_h() < right.strip_h());
        }
        // 反向：派生高度不是常量，不能三档相同
        assert_ne!(compact.bar_h(), standard.bar_h());
        assert_ne!(standard.strip_h(), relaxed.strip_h());
        assert!(compact.tools_h() > compact.bar_h(), "网格工具条高于结果头");
    }

    /// 内边距按 density 三档取值，边界互斥：31.9 仍是紧凑、32 起算标准、40 起算宽松。
    #[test]
    fn pane_padding_switches_on_exact_density_boundaries() {
        let mut metrics = Metrics::compact();
        assert_eq!((metrics.pane_pad(), metrics.section_gap(), metrics.card_pad()), (10., 12., 12.));
        metrics.row_h = 31.9;
        assert_eq!(metrics.pane_pad(), 10., "31.9 仍是紧凑档");
        metrics.row_h = 32.;
        assert_eq!((metrics.pane_pad(), metrics.section_gap(), metrics.card_pad()), (12., 16., 14.), "32 起算标准档");
        metrics.row_h = 39.9;
        assert_eq!(metrics.pane_pad(), 12., "39.9 仍是标准档");
        metrics.row_h = 40.;
        assert_eq!((metrics.pane_pad(), metrics.section_gap(), metrics.card_pad()), (16., 20., 18.), "40 起算宽松档");
    }

    /// 三档宽度只钳水平页边距：1360/900 保留当前密度，640 收到紧凑；垂直边距与行高不动。
    #[test]
    fn viewport_clamping_touches_only_horizontal_padding_at_the_three_widths() {
        for layout in [Metrics::compact(), Metrics::standard(), Metrics::relaxed()] {
            for width in [1360., 900.] {
                let scoped = layout.for_viewport(width);
                assert_eq!(scoped.page_pad, layout.page_pad, "{width}: 宽屏不钳制");
                assert_eq!(scoped.page_pad_y, layout.page_pad_y);
                assert_eq!(scoped.row_h, layout.row_h);
            }
            let narrow = layout.for_viewport(640.);
            assert_eq!(narrow.page_pad, Metrics::compact().page_pad, "640 收到紧凑水平边距");
            assert_eq!(narrow.page_pad_y, layout.page_pad_y, "640 不动垂直边距（反向）");
            assert_eq!(narrow.row_h, layout.row_h, "640 不改密度（反向）");
            assert_eq!(narrow.tree_row_h, layout.tree_row_h);
        }
        assert_eq!(Metrics::relaxed().page_pad_for(NARROW_PAGE_WIDTH), Metrics::relaxed().page_pad, "760 是边界内");
        assert_eq!(Metrics::relaxed().page_pad_for(NARROW_PAGE_WIDTH - 1.), Metrics::compact().page_pad, "边界下一像素就钳制");
        assert_eq!(Metrics::compact().page_pad_for(640.), Metrics::compact().page_pad, "紧凑档钳制后不变");
    }

    /// 密度全局量：未发布时回落紧凑，发布同值不触发重绘，改档才返回 true。
    #[gpui_kit::test]
    fn density_global_defaults_to_compact_and_reports_real_changes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            assert_eq!(Metrics::of(cx), Metrics::compact(), "未发布时回落紧凑（规范 S9）");
            assert!(Metrics::standard().publish(cx), "第一次发布有变化");
            assert_eq!(Metrics::of(cx), Metrics::standard());
            assert!(!Metrics::standard().publish(cx), "同值重复发布不触发重绘");
            assert!(Metrics::compact().publish(cx), "切回紧凑也是变化");
            assert_eq!(Metrics::of(cx), Metrics::compact());
        });
    }

    /// 主题色板跟随应用主题；深色不是浅色的机械反色。
    #[gpui_kit::test]
    fn palette_of_tracks_the_theme_and_dark_is_not_an_inversion(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(false, cx);
            assert!(!Palette::of(cx).dark, "浅色主题");
            apply_theme(true, cx);
            assert!(Palette::of(cx).dark, "深色主题");
            apply_theme(false, cx);
            assert!(!Palette::of(cx).dark, "切回浅色");
        });
        let (light, dark) = (Palette::light(), Palette::dark());
        let flip = |color: Hsla| {
            let mut out = color;
            out.h = (out.h + 0.5).fract();
            out.l = 1. - out.l;
            out
        };
        for (name, light_color, dark_color) in [("surface", light.surface, dark.surface), ("text", light.text, dark.text), ("accent", light.accent, dark.accent)] {
            assert_ne!(light_color, dark_color, "{name}: 两套主题取值不同");
            assert_ne!(flip(light_color), dark_color, "{name}: 深色是单独调的，不是反色");
        }
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{Bounds, Context, Point, Render, TestAppContext, Window, WindowBounds, WindowOptions};

    /// 控件行高只由字号推出：五档字号各有确定行高，并随字号单调递增。
    /// 显式行高让图标、文字和附属动作共用同一个垂直中心，不靠字体默认行距碰运气。
    #[test]
    fn control_line_height_derives_from_type_scale() {
        let expected = [(TypeScale::XS, 14.), (TypeScale::SM, 15.), (TypeScale::MD, 17.), (TypeScale::LG, 19.), (TypeScale::XL, 23.)];
        for (size, height) in expected {
            assert_eq!(line_height(size), height, "{size}px 的行高");
            assert!(line_height(size) > size, "{size}px 的行高包住文字");
        }
        for pair in expected.windows(2) {
            assert!(line_height(pair[0].0) < line_height(pair[1].0), "行高随字号递增");
        }
        assert_eq!(line_height(12.), line_height(TypeScale::SM), "同字号同结果，不受调用点影响");
    }

    /// 点击区域三档决定图标档：行内 12、控件 14、活动栏 18；图标永远小于命中范围。
    #[test]
    fn hit_areas_map_to_icon_sizes() {
        assert_eq!((HitArea::INLINE, HitArea::CONTROL, HitArea::RAIL), (20., 26., 38.));
        assert_eq!((IconSize::INLINE, IconSize::CONTROL, IconSize::RAIL), (12., 14., 18.));
        assert_eq!(icon_size_for(HitArea::INLINE), IconSize::INLINE);
        assert_eq!(icon_size_for(HitArea::CONTROL), IconSize::CONTROL);
        assert_eq!(icon_size_for(HitArea::RAIL), IconSize::RAIL);
        for hit in [HitArea::INLINE, HitArea::CONTROL, HitArea::RAIL] {
            assert!(icon_size_for(hit) < hit, "图标 {hit} 不得撑满命中范围");
        }
    }

    struct Probe {
        clicks: usize,
    }

    impl Render for Probe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_start()
                // 探针不贴左上角：测试窗口的指针初始停在 (0,0)，贴着角落的元素一开始就算被悬停。
                .p(px(40.))
                .child(icon_action(
                    "probe-action",
                    IconName::Plus,
                    "新建查询",
                    HitArea::CONTROL,
                    p.text_muted,
                    &p,
                    false,
                    false,
                    cx.listener(|this: &mut Self, _, _, cx| {
                        this.clicks += 1;
                        cx.notify();
                    }),
                ))
                .child(icon_action(
                    "probe-action-off",
                    IconName::X,
                    "关闭",
                    HitArea::INLINE,
                    p.text_faint,
                    &p,
                    true,
                    false,
                    cx.listener(|this: &mut Self, _, _, cx| {
                        this.clicks += 10;
                        cx.notify();
                    }),
                ))
                .child(control_text("控件文字", TypeScale::SM, FontWeight::MEDIUM, p.text).id("probe-label").test_support())
        }
    }

    fn open(cx: &mut TestAppContext, width: f32, dark: bool) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Probe>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(dark, cx);
        });
        let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(width), px(400.)) };
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |_, cx| cx.new(|_| Probe { clicks: 0 }),
            )
            .expect("control window")
        })
    }

    /// 行号栏、编辑器正文与全局 UI 色板原子联动：默认 Studio、切预设（含旧值 warm → linen 迁移）及切明暗后同步生效。
    #[gpui_kit::test]
    fn the_editor_gutter_matches_the_editor_surface(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(true, cx);
            let studio_dark = hex(ThemePreset::Studio.surface_and_text_hex(true).0);
            assert_eq!(active_preset(cx), ThemePreset::Studio);
            assert_eq!(editor_gutter_background(cx), Some(studio_dark), "深色下与 Studio 工作区一致");
            assert_eq!(Palette::of(cx).accent, Palette::for_preset(ThemePreset::Studio, true).accent);
            set_editor_surface("warm", cx);
            assert_eq!(active_preset(cx), ThemePreset::Linen, "旧值 warm 平滑迁移到 Linen");
            assert_eq!(editor_gutter_background(cx), Some(hex(ThemePreset::Linen.surface_and_text_hex(true).0)));
            assert_eq!(Palette::of(cx).accent, Palette::for_preset(ThemePreset::Linen, true).accent);
            assert_eq!(cx.theme().colors.primary, Palette::for_preset(ThemePreset::Linen, true).accent);
            apply_theme(false, cx);
            assert_eq!(active_preset(cx), ThemePreset::Linen, "切明暗后沿用当前主题预设");
            assert_eq!(editor_gutter_background(cx), Some(hex(ThemePreset::Linen.surface_and_text_hex(false).0)));
            assert_eq!(Palette::of(cx).accent, Palette::for_preset(ThemePreset::Linen, false).accent);
            set_theme_preset(ThemePreset::Studio, cx);
        });
    }

    /// 自有 SQL 配色：4 套 `ThemePreset` × 浅/深模式下的每种记号都在对应工作区底色上满足 WCAG AA 4.5:1。
    #[test]
    fn sql_token_colors_meet_wcag_aa_on_every_editor_background() {
        assert!((contrast_ratio(0x000000, 0xffffff) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(0x777777, 0x777777) - 1.0).abs() < 1e-9);
        for preset in ThemePreset::ALL {
            for dark in [false, true] {
                let (background, _) = preset.surface_and_text_hex(dark);
                for token in sql_token_colors(preset) {
                    let color = if dark { token.dark } else { token.light };
                    let ratio = contrast_ratio(color, background);
                    assert!(ratio >= 4.5, "{preset:?} {} 在 dark={dark} 底色 #{background:06x} 上只有 {ratio:.2}:1", token.scope);
                }
            }
        }
    }

    /// 关键字、字符串、注释、标识符、函数、数字在全部 4 套预设 × 浅/深模式下彼此可区分（RGB 欧氏距离 ≥ 60）。
    #[test]
    fn sql_token_kinds_are_distinguishable() {
        let kinds = ["keyword", "string", "comment", "variable", "function", "number"];
        for preset in ThemePreset::ALL {
            for dark in [false, true] {
                let colors: Vec<(&str, u32)> = kinds.iter().map(|kind| (*kind, sql_token_color_for(preset, kind, dark).expect(kind))).collect();
                for (index, (left, a)) in colors.iter().enumerate() {
                    for (right, b) in colors.iter().skip(index + 1) {
                        let distance = [16u32, 8, 0]
                            .iter()
                            .map(|shift| ((*a >> shift) & 0xff) as i32 - ((*b >> shift) & 0xff) as i32)
                            .map(|delta| (delta * delta) as f64)
                            .sum::<f64>()
                            .sqrt();
                        assert!(distance >= 60.0, "{preset:?} {left} 与 {right} 太接近（dark={dark}，距离 {distance:.0}）");
                    }
                }
            }
            for token in sql_token_colors(preset) {
                assert!(theme_style(token.light, token.bold, token.italic).is_some(), "{preset:?} {} 的样式要能写进高亮主题", token.scope);
            }
        }
    }

    /// 切换明暗与 4 套主题预设后，高亮主题原子联动对应预设的 SQL 语法色板，子类记号回退到父类。
    #[gpui_kit::test]
    fn the_highlight_theme_uses_rillsql_sql_colors(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for dark in [false, true] {
                apply_theme(dark, cx);
                for preset in ThemePreset::ALL {
                    set_theme_preset(preset, cx);
                    let p = Palette::for_preset(preset, dark);
                    assert_eq!(cx.theme().selection, p.text_selection);
                    assert_eq!(cx.theme().list_active, p.selection);
                    assert_eq!(cx.theme().table_active, p.selection);
                    for scope in ["keyword", "string", "comment", "variable", "function", "number"] {
                        assert_eq!(syntax_color(cx, scope), sql_token_color_for(preset, scope, dark).map(hex), "{preset:?} {scope} dark={dark}");
                    }
                    assert_eq!(
                        syntax_color(cx, "function.call"),
                        sql_token_color_for(preset, "function", dark).map(hex),
                        "{preset:?} function.call 回退到 function"
                    );
                    assert_eq!(syntax_color(cx, "keyword.operator"), sql_token_color_for(preset, "keyword", dark).map(hex));
                }
                set_theme_preset(ThemePreset::Studio, cx);
            }
        });
    }

    /// 纯图标动作：命中范围是 HitArea 方形、无障碍名称与角色就位、点击真的触发；
    /// 控件文字行高取 line_height，同排控件的基线因此一致。
    #[gpui_kit::test]
    fn icon_action_keeps_its_hit_area_and_control_text_keeps_its_line_box(cx: &mut TestAppContext) {
        for width in [1360., 900., 640.] {
            for dark in [false, true] {
                let (window, view) = open(cx, width, dark);
                let (action, role, label, text) = cx
                    .update_window(window, |_, window, cx| {
                        window.render_frame(cx);
                        let action = window.find("probe-action");
                        let text = window.find("probe-label");
                        (action.bounds(), action.role(), action.label().map(str::to_owned), text.bounds())
                    })
                    .unwrap();
                let note = format!("{width} dark={dark}");
                assert!((f32::from(action.size.width) - HitArea::CONTROL).abs() < 0.5, "{note}: 命中宽度");
                assert!((f32::from(action.size.height) - HitArea::CONTROL).abs() < 0.5, "{note}: 命中高度");
                assert_eq!(role, Some(gpui_kit::Role::Button), "{note}: 图标动作的角色");
                assert_eq!(label.as_deref(), Some("新建查询"), "{note}: 无障碍名称");
                assert!((f32::from(text.size.height) - line_height(TypeScale::SM)).abs() < 0.5, "{note}: 文字行高");
                cx.update_window(window, |_, window, cx| window.click("probe-action", cx)).unwrap();
                assert_eq!(cx.update(|cx| view.read(cx).clicks), 1, "{note}: 图标动作可点");
            }
        }
    }

    /// 本帧实际画出的实心背景里有没有这个颜色：断言的是渲染结果，不只是样式对象里的字段。
    fn paints_background(window: &Window, color: Hsla) -> bool {
        window.painted_quads().iter().filter_map(|quad| quad.background.as_solid()).any(|drawn| {
            (drawn.h - color.h).abs() < 0.002
                && (drawn.s - color.s).abs() < 0.002
                && (drawn.l - color.l).abs() < 0.002
                && (drawn.a - color.a).abs() < 0.002
        })
    }

    /// 纯图标动作走同一条交互路径：可用时悬停换背景；禁用时不换背景、不响应点击，
    /// 也不是 Tab 停靠点（禁用分支不给 tab_index，键盘焦点没地方落）。
    #[gpui_kit::test]
    fn icon_action_hovers_when_enabled_and_stays_inert_when_disabled(cx: &mut TestAppContext) {
        for dark in [false, true] {
            let (window, view) = open(cx, 900., dark);
            let note = format!("dark={dark}");
            let p = cx.update(|cx| Palette::of(cx));
            let (idle, hovered, left) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let idle = paints_background(window, p.hover);
                    window.hover("probe-action", cx);
                    let hovered = paints_background(window, p.hover);
                    // 指针移到禁用动作上：可用动作的 hover 背景必须撤掉，禁用的自己也不画。
                    window.hover("probe-action-off", cx);
                    let left = paints_background(window, p.hover);
                    (idle, hovered, left)
                })
                .unwrap();
            assert!(!idle, "{note}: 未悬停时没有 hover 背景");
            assert!(hovered, "{note}: 悬停可用动作出现 hover 背景");
            assert!(!left, "{note}: 移到禁用动作后不再有 hover 背景");
            cx.update_window(window, |_, window, cx| window.click("probe-action-off", cx)).unwrap();
            assert_eq!(cx.update(|cx| view.read(cx).clicks), 0, "{note}: 禁用动作不响应点击");
            let (first, second) = cx
                .update_window(window, |_, window, cx| {
                    window.focus_next(cx);
                    let first = window.focused(cx);
                    window.focus_next(cx);
                    let second = window.focused(cx);
                    (first, second)
                })
                .unwrap();
            assert!(first.is_some(), "{note}: 可用动作是 Tab 停靠点");
            assert_eq!(first, second, "{note}: 禁用动作不在停靠序列里（焦点只在唯一可用动作上循环）");
        }
    }

    /// 各页面用的纯图标按钮探针：默认档、行内档、禁用、选中、描边各一个。
    struct IconProbe {
        clicks: usize,
    }

    impl Render for IconProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_start()
                .p(px(40.))
                .child(icon_button("ib-control", IconName::Plus, "新建查询", cx.listener(|this: &mut Self, _, _, cx| {
                    this.clicks += 1;
                    cx.notify();
                })))
                .child(icon_button("ib-inline", IconName::X, "关闭", cx.listener(|this: &mut Self, _, _, cx| {
                    this.clicks += 10;
                    cx.notify();
                })).xsmall())
                .child(
                    icon_button("ib-off", IconName::Trash, "删除", cx.listener(|this: &mut Self, _, _, cx| {
                        this.clicks += 100;
                        cx.notify();
                    }))
                    .xsmall()
                    .disabled(true)
                    .tooltip("当前对象只读"),
                )
                .child(icon_button("ib-selected", IconName::PanelRight, "记录面板", cx.listener(|this: &mut Self, _, _, cx| {
                    this.clicks += 1000;
                    cx.notify();
                })).selected(true))
                .child(icon_button("ib-outline", IconName::ArrowRightLeft, "对比", cx.listener(|this: &mut Self, _, _, cx| {
                    this.clicks += 10_000;
                    cx.notify();
                })).outline())
        }
    }

    fn open_icons(cx: &mut TestAppContext, width: f32, dark: bool) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<IconProbe>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme(dark, cx);
        });
        let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(width), px(400.)) };
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |_, cx| cx.new(|_| IconProbe { clicks: 0 }),
            )
            .expect("icon button window")
        })
    }

    /// 各页面用的 `icon_button` 只有一个实现：命中范围仍是 `HitArea` 三档、图标随之取档、
    /// 角色与无障碍名称就位，`disabled` 真的不可点且不在 Tab 序列里。
    /// 页面把同一批控件从 `Button` 换成这里之后，几何与四态不再分叉。
    #[gpui_kit::test]
    fn icon_button_keeps_icon_action_hit_area_role_and_states(cx: &mut TestAppContext) {
        for width in [1360., 900., 640.] {
            for dark in [false, true] {
                let (window, view) = open_icons(cx, width, dark);
                let note = format!("{width} dark={dark}");
                let (control, inline, disabled, selected, outline, role, label) = cx
                    .update_window(window, |_, window, cx| {
                        window.render_frame(cx);
                        let control = window.find("ib-control");
                        let inline = window.find("ib-inline");
                        let disabled = window.find("ib-off");
                        let selected = window.find("ib-selected");
                        let outline = window.find("ib-outline");
                        let role = control.role();
                        let label = control.label().map(str::to_owned);
                        (control.bounds(), inline.bounds(), disabled.bounds(), selected.bounds(), outline.bounds(), role, label)
                    })
                    .unwrap();
                assert!((f32::from(control.size.width) - HitArea::CONTROL).abs() < 0.5, "{note}: 默认档命中宽度");
                assert!((f32::from(control.size.height) - HitArea::CONTROL).abs() < 0.5, "{note}: 默认档命中高度");
                assert!((f32::from(inline.size.width) - HitArea::INLINE).abs() < 0.5, "{note}: xsmall 只换命中档");
                assert!((f32::from(disabled.size.height) - HitArea::INLINE).abs() < 0.5, "{note}: 禁用的几何不变");
                assert!((f32::from(selected.size.width) - HitArea::CONTROL).abs() < 0.5, "{note}: 选中项尺寸不变");
                assert!((f32::from(outline.size.width) - HitArea::CONTROL).abs() < 0.5, "{note}: 描边画在命中范围里");
                assert_eq!(role, Some(gpui_kit::Role::Button), "{note}: 图标按钮的角色");
                assert_eq!(label.as_deref(), Some("新建查询"), "{note}: 无障碍名称");
                cx.update_window(window, |_, window, cx| window.click("ib-control", cx)).unwrap();
                cx.update_window(window, |_, window, cx| window.click("ib-off", cx)).unwrap();
                assert_eq!(cx.update(|cx| view.read(cx).clicks), 1, "{note}: 可用项可点、禁用项不响应");
                let (first, second) = cx
                    .update_window(window, |_, window, cx| {
                        window.focus_next(cx);
                        let first = window.focused(cx);
                        window.focus_next(cx);
                        let second = window.focused(cx);
                        (first, second)
                    })
                    .unwrap();
                assert!(first.is_some(), "{note}: 可用图标按钮是 Tab 停靠点");
                assert_ne!(first, second, "{note}: 禁用项不进停靠序列，焦点继续往后走");
            }
        }
    }

    /// 选中的图标按钮自己持有强调浅底：悬停时不会被普通悬停底盖掉，替代表达“当前项”与“开关已开”。
    #[gpui_kit::test]
    fn selected_icon_button_keeps_its_accent_soft_background_on_hover(cx: &mut TestAppContext) {
        for dark in [false, true] {
            let (window, _view) = open_icons(cx, 900., dark);
            let note = format!("dark={dark}");
            let p = cx.update(|cx| Palette::of(cx));
            let (idle, hovered, after) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let idle = paints_background(window, p.accent_soft);
                    window.hover("ib-selected", cx);
                    let hovered = paints_background(window, p.accent_soft);
                    window.hover("ib-control", cx);
                    let after = paints_background(window, p.accent_soft);
                    (idle, hovered, after)
                })
                .unwrap();
            assert!(idle, "{note}: 选中项有强调浅底");
            assert!(hovered, "{note}: 悬停不盖掉选中底");
            assert!(after, "{note}: 指针移开后选中底仍在");
        }
    }
}


/// 关键信息（表名、完整路径、连接地址等）点一下就复制。悬停时出现复制图标，
/// 复制后图标变成对勾约 1.5 秒；状态挂在元素上，调用方不用自己记。
pub fn copyable(
    id: impl Into<ElementId>,
    value: impl Into<SharedString>,
    content: impl IntoElement,
    tooltip: impl Into<SharedString>,
    p: &Palette,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use gpui_kit::prelude::FluentBuilder as _;
    let id: ElementId = id.into();
    let group = SharedString::from(format!("copyable-{id}"));
    let state = window.use_keyed_state(id.clone(), cx, |_, _| false);
    let copied = *state.read(cx);
    let value: SharedString = value.into();
    let tooltip: SharedString = tooltip.into();
    let icon_color = if copied { p.ok } else { p.text_faint };
    div()
        .id(id)
        .group(group.clone())
        .min_w(px(0.))
        .flex()
        .items_center()
        .gap(px(4.))
        .px(px(4.))
        .mx(px(-4.))
        .rounded(px(Radius::CONTROL))
        .cursor_pointer()
        .hover(|style| style.bg(p.hover))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(div().min_w(px(0.)).truncate().child(content))
        .child(
            div()
                .flex_none()
                .when(!copied, |this| this.invisible().group_hover(group, |style| style.visible()))
                .child(icon(if copied { IconName::Check } else { IconName::Copy }, 12., icon_color)),
        )
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(value.to_string()));
            state.update(cx, |copied, cx| {
                *copied = true;
                cx.notify();
            });
            let state = state.clone();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
                state.update(cx, |copied, cx| {
                    *copied = false;
                    cx.notify();
                });
            })
            .detach();
        })
        .into_any_element()
}

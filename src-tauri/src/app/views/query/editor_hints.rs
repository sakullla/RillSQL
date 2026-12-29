//! 空白查询里的键盘提示。只展示当前仍然绑定的按键，不创建可执行动作或 Tab 停靠点。

use gpui_kit::assets::IconName;
use gpui_kit::{AnyElement, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, relative};

use crate::app::keymap;
use crate::i18n::{self, Locale};
use crate::ui::kit::{self, Palette, Radius, Space, TypeScale};

const SHORTCUT_LIST_W: f32 = 300.;

#[inline(never)]
pub(super) fn render(locale: Locale, p: &Palette) -> AnyElement {
    let title = SharedString::from(i18n::text(locale, "query.empty.start"));
    let shortcuts = [
        ("execute-query", "query.empty.auto"),
        ("run-script", "query.run.all"),
        ("autocomplete", "shell.shortcuts.autocomplete"),
        ("format", "query.editor.menu.format"),
    ];
    let rows = shortcuts.into_iter().filter_map(|(command, label)| {
        let chord = keymap::hint(command)?;
        let label = SharedString::from(i18n::text(locale, label));
        Some(
            div()
                .id(SharedString::from(format!("query-blank-{command}")))
                .test_support()
                .aria_label(SharedString::from(format!("{label}  {chord}")))
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(Space::MD))
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(div().min_w_0().truncate().child(label))
                .child(kit::kbd(chord, p)),
        )
    });
    // 从首行下方开始，焦点、光标和鼠标命中仍由真正的编辑器负责。
    div()
        .id("query-blank-hints")
        .test_support()
        .aria_label(title.clone())
        .absolute()
        .left_0()
        .right_0()
        .top(px(Space::XXL * 2.))
        .bottom_0()
        .overflow_hidden()
        .flex()
        .justify_center()
        .items_center()
        .child(
            div()
                .w(px(SHORTCUT_LIST_W))
                .max_w(relative(0.92))
                .flex()
                .flex_col()
                .gap(px(Space::MD))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(Space::MD))
                        .mb(px(Space::SM))
                        .text_size(px(TypeScale::LG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(
                            div()
                                .rounded(px(Radius::CONTROL))
                                .p(px(Space::SM))
                                .bg(p.accent_soft)
                                .child(kit::icon(IconName::SquareTerminal, kit::IconSize::CONTROL, p.accent_text)),
                        )
                        .child(title),
                )
                .children(rows),
        )
        .into_any_element()
}

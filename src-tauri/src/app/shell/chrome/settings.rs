//! 偏好设置、快捷键、SQL 片段与应用更新。

use super::*;
use crate::app::views::settings::{SaveState, SettingsSection, FONT_RANGE, OBJECT_PAGE_RANGE, PAGE_SIZE_RANGE, PREVIEW_RANGE};

/// 设置内容区宽于它时四张主题卡片排一行，否则每行两张。
const PRESET_ROW_MIN_W: f32 = 680.;
const PRESET_PAIR_W: f32 = 240.;

impl Workbench {
    pub(super) fn settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let s = self.model.settings.clone();
        let theme = self.model.shell.theme;
        let seg = |this: &mut Self, items: &[(&str, &str, bool)], cx: &mut Context<Self>| {
            let built = items
                .iter()
                .map(|(id, key, selected)| (SharedString::from(id.to_string()), this.t(key), *selected, kit::click(act(id.to_string(), cx))))
                .collect::<Vec<_>>();
            kit::segmented_sized(built, &Palette::of(cx), m.control_h)
        };
        let stepper = |this: &Self, id: &'static str, value: String, at_min: bool, at_max: bool, cx: &mut Context<Self>| {
            kit::stepper(
                SharedString::from(format!("{id}-down")),
                SharedString::from(format!("{id}-up")),
                this.t("ui.settings.smaller"),
                this.t("ui.settings.increase"),
                SharedString::from(value),
                at_min,
                at_max,
                m.control_h,
                &Palette::of(cx),
                act(format!("{id}-down"), cx),
                act(format!("{id}-up"), cx),
            )
        };
        let width = self.model.layout().content_width as f32;
        let pad = m.page_pad_for(width);
        // 每项一行：标签与说明在左，控件在右；窄窗口里控件掉到下一行而不是把名称挤没。
        let group = |id: &'static str, title: SharedString, rows: Vec<(SharedString, Option<SharedString>, AnyElement)>| {
            rows.into_iter().enumerate().fold(kit::FormSection::new(id, title), |section, (index, (label, hint, control))| {
                let field = kit::FormField::inline(format!("{id}-{index}"), label, control);
                section.field(match hint {
                    Some(hint) => field.hint(hint),
                    None => field,
                })
            })
        };

        // 只构建当前分区的表单：另一个分区的控件不进元素树，Tab 也不会走到看不见的控件上。
        let section = self.model.settings_section;
        let section_body = match section {
            SettingsSection::Editor => {
                let basics = stack_frame(|| {
                    let font = kit::stepper(
                        "font-down",
                        "font-up",
                        self.t("ui.settings.smaller"),
                        self.t("ui.settings.larger"),
                        SharedString::from(format!("{} px", s.editor_font)),
                        s.editor_font <= FONT_RANGE.0,
                        s.editor_font >= FONT_RANGE.1,
                        m.control_h,
                        &p,
                        act("font-down", cx),
                        act("font-up", cx),
                    );
                    let active_preset = kit::ThemePreset::parse(&s.editor_theme);
                    // 实时 SQL 配色与字号预览：使用当前 ThemePreset 联动语法色与真实 s.editor_font，所见即所得。
                    let preview_p = Palette::for_preset(active_preset, p.dark);
                    let active_tokens = kit::sql_token_colors(active_preset);
                    let token_fg = |scope: &str| -> gpui_kit::Hsla {
                        active_tokens
                            .iter()
                            .find(|t| t.scope == scope)
                            .map(|t| gpui_kit::rgb(if p.dark { t.dark } else { t.light }).into())
                            .unwrap_or(preview_p.text)
                    };
                    let mono = cx.theme().mono_font_family.clone();
                    let preview_font_px = s.editor_font as f32;
                    let preview_line = |line_no: &'static str, spans: Vec<(&'static str, gpui_kit::Hsla, bool)>| {
                        let mut row = div()
                            .flex()
                            .items_center()
                            .gap(px(Space::MD))
                            .child(
                                kit::control_text(line_no, preview_font_px, FontWeight::NORMAL, preview_p.text_faint)
                                    .flex_none()
                                    .font_features(kit::tabular_figures()),
                            );
                        let mut code = div().flex().flex_wrap().items_center();
                        for (text, color, bold) in spans {
                            code = code.child(kit::control_text(
                                text,
                                preview_font_px,
                                if bold { FontWeight::BOLD } else { FontWeight::NORMAL },
                                color,
                            ));
                        }
                        row = row.child(code);
                        row
                    };
                    let kw = token_fg("keyword");
                    let var = token_fg("variable");
                    let func = token_fg("function");
                    let str_c = token_fg("string");
                    let num = token_fg("number");
                    let op = token_fg("operator");
                    let cmt = token_fg("comment");
                    let editor_preview = div()
                        .id("settings-editor-preview")
                        .test_support()
                        .w_full()
                        .rounded(px(Radius::PANEL))
                        .border_1()
                        .border_color(preview_p.line)
                        .bg(preview_p.surface)
                        .overflow_hidden()
                        .child(
                            div()
                                .px(px(Space::LG))
                                .py(px(Space::SM))
                                .border_b_1()
                                .border_color(preview_p.line_soft)
                                .bg(preview_p.chrome)
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(TypeScale::XS))
                                .text_color(preview_p.text_muted)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(Space::SM))
                                        .child(self.t("shell.settings.editorPreview"))
                                        .child(div().text_color(preview_p.text_faint).child("·"))
                                        .child(self.t(active_preset.label_key())),
                                )
                                .child(
                                    div()
                                        .font_features(kit::tabular_figures())
                                        .text_color(preview_p.text_faint)
                                        .child(SharedString::from(format!("{} px", s.editor_font))),
                                ),
                        )
                        .child(
                            div()
                                .id("settings-editor-preview-code")
                                .test_support()
                                .px(px(Space::LG))
                                .py(px(Space::MD))
                                .flex()
                                .flex_col()
                                .gap(px(Space::XXS))
                                .font_family(mono)
                                .child(preview_line("1", vec![("-- Active users summary", cmt, false)]))
                                .child(preview_line(
                                    "2",
                                    vec![
                                        ("SELECT ", kw, true),
                                        ("id, ", var, false),
                                        ("COUNT", func, false),
                                        ("(*) ", op, false),
                                        ("FROM ", kw, true),
                                        ("users ", var, false),
                                        ("WHERE ", kw, true),
                                        ("status ", var, false),
                                        ("= ", op, false),
                                        ("'active'", str_c, false),
                                    ],
                                ))
                                .child(preview_line(
                                    "3",
                                    vec![
                                        ("GROUP BY ", kw, true),
                                        ("id ", var, false),
                                        ("LIMIT ", kw, true),
                                        ("50", num, false),
                                        (";", op, false),
                                    ],
                                )),
                        );
                    let hints_seg = seg(
                        self,
                        &[("hints-compact", "ui.settings.hintsCompact", s.object_hints != "off"), ("hints-off", "ui.settings.hintsOff", s.object_hints == "off")],
                        cx,
                    );
                    let alias_seg = seg(
                        self,
                        &[("alias-on", "ui.settings.aliasOn", s.completion_alias), ("alias-off", "ui.settings.aliasOff", !s.completion_alias)],
                        cx,
                    );
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Space::LG))
                        .child(group(
                            "settings-group-editor",
                            self.t("ui.settings.navEditor"),
                            vec![
                                (self.t("shell.settings.editorFont"), None, font.into_any_element()),
                                (self.t("ui.settings.objectHints"), Some(self.t("ui.settings.objectHintsHint")), hints_seg),
                                (self.t("ui.settings.completionAlias"), Some(self.t("ui.settings.completionAliasHint")), alias_seg),
                            ],
                        ))
                        .child(editor_preview)
                });
                let snippets = self.snippet_settings(&p, &m, window, cx);
                let shortcuts = self.shortcut_settings(&p, &m, window, cx);
                div().flex().flex_col().gap(px(Space::XXL)).child(basics).child(snippets).child(shortcuts).into_any_element()
            }
            SettingsSection::Appearance => stack_frame(|| {
                let theme_seg = seg(
                    self,
                    &[
                        ("theme-light", "shell.theme.light", theme == ThemePreference::Light),
                        ("theme-dark", "shell.theme.dark", theme == ThemePreference::Dark),
                        ("theme-system", "shell.theme.system", theme == ThemePreference::System),
                    ],
                    cx,
                );
                let density_seg = seg(
                    self,
                    &[
                        ("density-compact", "shell.settings.densityCompact", s.density == "compact"),
                        ("density-standard", "shell.settings.densityStandard", s.density == "standard"),
                        ("density-relaxed", "shell.settings.densityRelaxed", s.density == "relaxed"),
                    ],
                    cx,
                );
                let locale_seg = seg(
                    self,
                    &[("locale-zh", "common.localeZh", self.model.shell.locale == crate::app::Locale::ZhCn), ("locale-en", "common.localeEn", self.model.shell.locale == crate::app::Locale::En)],
                    cx,
                );
                // 4 套联动主题可视化卡片选择器：缩略色块实时预览当前明暗模式下的外壳、画布、主色与语法色。
                let active_preset = kit::ThemePreset::parse(&s.editor_theme);
                let mut preset_grid = div()
                    .id("settings-theme-presets")
                    .test_support()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap(px(Space::MD));
                for preset in kit::ThemePreset::ALL {
                    let selected = active_preset == preset;
                    let sample_p = Palette::for_preset(preset, p.dark);
                    let sample_tokens = kit::sql_token_colors(preset);
                    let swatch_color = |scope: &str| -> gpui_kit::Hsla {
                        sample_tokens
                            .iter()
                            .find(|t| t.scope == scope)
                            .map(|t| gpui_kit::rgb(if p.dark { t.dark } else { t.light }).into())
                            .unwrap_or(sample_p.accent)
                    };
                    let kw_c = swatch_color("keyword");
                    let fn_c = swatch_color("function");
                    let str_c = swatch_color("string");
                    let cmd = format!("editor-theme-set-{}", preset.code());
                    let label = self.t(preset.label_key());
                    let desc = self.t(preset.description_key());
                    let mini_preview = div()
                        .w_full()
                        .h(px(kit::HitArea::RAIL + Space::MD))
                        .rounded(px(Radius::CONTROL))
                        .border_1()
                        .border_color(sample_p.line_soft)
                        .bg(sample_p.surface)
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex_none()
                                .h(px(Space::LG))
                                .px(px(Space::SM))
                                .bg(sample_p.chrome)
                                .border_b_1()
                                .border_color(sample_p.line_soft)
                                .flex()
                                .items_center()
                                .gap(px(Space::XS))
                                .child(div().size(px(Space::SM)).rounded_full().bg(sample_p.accent))
                                .child(div().flex_1().h(px(Space::XS)).rounded(px(Radius::TAG)).bg(sample_p.line)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(Space::XXL + Space::MD))
                                        .h_full()
                                        .bg(sample_p.chrome)
                                        .border_r_1()
                                        .border_color(sample_p.line_soft),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .p(px(Space::SM))
                                        .flex()
                                        .flex_col()
                                        .justify_center()
                                        .gap(px(Space::XS))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(Space::XS))
                                                .child(div().w(px(Space::XXL)).h(px(Space::XS)).rounded(px(Radius::TAG)).bg(kw_c))
                                                .child(div().w(px(Space::XL)).h(px(Space::XS)).rounded(px(Radius::TAG)).bg(fn_c)),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(Space::XS))
                                                .child(div().w(px(Space::XL)).h(px(Space::XS)).rounded(px(Radius::TAG)).bg(sample_p.text_muted))
                                                .child(div().w(px(Space::XXL + Space::SM)).h(px(Space::XS)).rounded(px(Radius::TAG)).bg(str_c)),
                                        ),
                                ),
                        );
                    preset_grid = preset_grid.child(
                        kit::interactive_states(div().id(SharedString::from(cmd.clone())), &p, false)
                            .test_support()
                            .role(gpui_kit::Role::Button)
                            .aria_label(label.clone())
                            .aria_description(desc.clone())
                            .tooltip_text(desc)
                            .aria_selected(selected)
                            .flex_1()
                            // 四张要么排一行，要么两两成行，不留落单的一张。
                            .min_w(px(if width < PRESET_ROW_MIN_W { PRESET_PAIR_W } else { 148. }))
                            .p(px(Space::MD))
                            .rounded(px(Radius::PANEL))
                            .when(selected, |this| this.bg(p.accent_soft))
                            .when(!selected, |this| this.hover(|s| s.bg(p.hover)))
                            .flex()
                            .flex_col()
                            .gap(px(Space::SM))
                            .child(mini_preview)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(Space::XS))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(TypeScale::SM))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if selected { p.accent_text } else { p.text })
                                            .child(label),
                                    )
                                    .when(selected, |this| this.child(kit::icon(IconName::Check, kit::IconSize::INLINE, p.accent_text))),
                            )
                            .on_click(act(cmd, cx)),
                    );
                }
                let theme_presets_card = div()
                    .id("settings-group-theme-presets")
                    .test_support()
                    .role(gpui_kit::Role::Group)
                    .aria_label(self.t("shell.settings.themePreset"))
                    .aria_description(self.t("shell.settings.themePresetHint"))
                    .flex()
                    .flex_col()
                    .gap(px(Space::MD))
                    .child(kit::title(self.t("shell.settings.themePreset"), TypeScale::MD, &p))
                    .child(preset_grid);
                div()
                .flex()
                .flex_col()
                .gap(px(Space::XXL))
                .child(group(
                    "settings-group-appearance",
                    self.t("ui.settings.appearance"),
                    vec![
                        (self.t("shell.settings.theme"), None, theme_seg),
                        (self.t("shell.settings.density"), None, density_seg),
                        (self.t("shell.settings.language"), None, locale_seg),
                    ],
                ))
                .child(theme_presets_card)
                .into_any_element()
            }),
            SettingsSection::Data => stack_frame(|| {
                let timeout_seg = seg(
                    self,
                    &[
                        ("timeout-0", "ui.settings.timeoutOff", s.query_timeout_sec == 0),
                        ("timeout-15", "ui.settings.timeout15", s.query_timeout_sec == 15),
                        ("timeout-60", "ui.settings.timeout60", s.query_timeout_sec == 60),
                    ],
                    cx,
                );
                let null_seg = seg(
                    self,
                    &[("null-NULL", "ui.settings.nullWord", s.null_copy == "NULL"), ("null-empty", "ui.settings.nullEmpty", s.null_copy == "empty"), ("null-N", "ui.settings.nullN", s.null_copy == "N")],
                    cx,
                );
                let empty_seg = seg(
                    self,
                    &[("empty-hint", "ui.settings.emptyHint", s.empty_display != "blank"), ("empty-blank", "ui.settings.emptyBlank", s.empty_display == "blank")],
                    cx,
                );
                // 复制 NULL 也写成空文本时，粘贴回来或在别处看到的 NULL 与空字符串分不出来：就地说明。
                let null_hint = (s.null_copy == "empty").then(|| self.t("ui.settings.nullEmptyClash"));
                let page_size = stepper(
                    self,
                    "page-size",
                    s.page_size.to_string(),
                    s.page_size <= PAGE_SIZE_RANGE.0,
                    s.page_size >= PAGE_SIZE_RANGE.1,
                    cx,
                );
                let preview = stepper(
                    self,
                    "preview",
                    format!("{} KB", s.preview_kb),
                    s.preview_kb <= PREVIEW_RANGE.0,
                    s.preview_kb >= PREVIEW_RANGE.1,
                    cx,
                );
                let object_page_step = stepper(
                    self,
                    "object-page",
                    s.object_page.to_string(),
                    s.object_page <= OBJECT_PAGE_RANGE.0,
                    s.object_page >= OBJECT_PAGE_RANGE.1,
                    cx,
                );
                let mut object_page = div().flex().items_center().gap(px(6.));
                for preset in [200_i64, 500, 1000, 2000] {
                    let cmd = format!("object-page-{preset}");
                    let selected = s.object_page == preset;
                    object_page = object_page.child(
                        kit::filter_chip(
                            SharedString::from(format!("settings-object-page-{preset}")),
                            SharedString::from(preset.to_string()),
                            None,
                            None,
                            None,
                            selected,
                            &p,
                            act(cmd, cx),
                        ),
                    );
                }
                object_page = object_page.child(object_page_step);
                let naming_rows = self.index_naming_rows(&s.index_naming, &p, window, cx);
                let tx_default_seg = seg(
                    self,
                    &[("tx-default-auto", "ui.settings.txAuto", !s.transaction_manual), ("tx-default-manual", "ui.settings.txManual", s.transaction_manual)],
                    cx,
                );
                let tx_adv_seg = seg(
                    self,
                    &[("tx-adv-off", "ui.settings.txAdvancedOff", !s.transaction_advanced), ("tx-adv-on", "ui.settings.txAdvancedOn", s.transaction_advanced)],
                    cx,
                );
                let tx_manual_hint = s.transaction_manual.then(|| self.t("ui.settings.txManualHint"));
                div()
                .flex()
                .flex_col()
                .gap(px(Space::XXL))
                .child(group(
                    "settings-group-transaction",
                    self.t("ui.settings.transaction"),
                    vec![
                        (self.t("ui.settings.txDefault"), tx_manual_hint, tx_default_seg),
                        (self.t("ui.settings.txAdvanced"), Some(self.t("ui.settings.txAdvancedHint")), tx_adv_seg),
                    ],
                ))
                .child(group("settings-group-index-naming", self.t("ui.settings.indexNaming"), naming_rows))
                .child(group(
                    "settings-group-data",
                    self.t("ui.settings.data"),
                    vec![
                        (self.t("shell.settings.rowsPerPage"), None, page_size.into_any_element()),
                        (self.t("shell.settings.previewLimit"), None, preview.into_any_element()),
                        (self.t("shell.settings.objectPage"), None, object_page.into_any_element()),
                        (self.t("shell.settings.nullCopy"), null_hint, null_seg),
                        (self.t("shell.settings.emptyDisplay"), None, empty_seg),
                        (self.t("shell.settings.timeout"), None, timeout_seg),
                    ],
                )).into_any_element()
            }),
            SettingsSection::Local => stack_frame(|| {
                let updates = kit::interactive_states(div().id("toggle-updates"), &p, false)
                    .role(gpui_kit::Role::Switch)
                    .aria_label(self.t("shell.update.autoCheck"))
                    .aria_selected(s.auto_check_updates)
                    .child(switch_visual(s.auto_check_updates, &p))
                    .on_click(act("toggle-updates", cx));
                div()
                .flex()
                .flex_col()
                .gap(px(Space::XXL))
                .child(self.update_card(updates.into_any_element(), &p, &m, cx))
                .child({
                    // 常态只说明密码保存位置，有问题时优先显示处理方式。
                    let alert = &self.model.vault_alert;
                    let lines = vault_alert_lines(alert, |key| self.model.text(key));
                    let status_hint = if lines.is_empty() { self.t("ui.settings.keychainHint") } else { SharedString::from(lines.join("\n")) };
                    let can_retry = alert.can_retry();
                    let retry: AnyElement = if can_retry {
                        kit::tool_button("settings-vault-retry", Some(IconName::RefreshCw), self.t(alert.retry_label_key()), act("vault-retry-migration", cx))
                            .loading(alert.retrying)
                            .disabled(alert.retrying)
                            .small()
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    };
                    let mut rows = vec![(self.t("ui.settings.vaultStatus"), Some(status_hint), retry)];
                    #[cfg(target_os = "macos")]
                    rows.push((self.t("ui.settings.keychainTitle"), Some(self.t("ui.settings.keychainMac")), div().into_any_element()));
                    // 修订 6：旧密码按需迁入；这里给出待迁入数量（只看本地元数据），可以全部迁入或不再迁移。
                    // 只剩迁入失败的条目时也显示：“不再迁移”要一直可达，免得只能逐条重试。
                    if alert.shows_legacy_row() {
                        let busy = alert.busy();
                        let actions = div()
                            .flex()
                            .flex_wrap()
                            .gap(px(Space::SM))
                            .child(
                                kit::tool_button("vault-migrate-all", Some(IconName::Download), self.t("ui.settings.legacyMigrateAll"), act("vault-migrate-all", cx))
                                    .loading(alert.migrating_all)
                                    .disabled(busy)
                                    .small(),
                            )
                            .child(
                                kit::tool_button("vault-dismiss-legacy", None, self.t("ui.settings.legacyDismiss"), act("vault-dismiss-legacy", cx))
                                    .loading(alert.dismissing)
                                    .disabled(busy)
                                    .small(),
                            );
                        rows.push((
                            self.t("ui.settings.legacyTitle"),
                            Some(SharedString::from(legacy_pending_line(alert, |key| self.model.text(key)))),
                            actions.into_any_element(),
                        ));
                    }
                    group("settings-security", self.t("ui.settings.security"), rows)
                })
                .child(
                    div()
                        .id("settings-local-hint")
                        .text_size(px(TypeScale::SM))
                        .text_color(p.text_muted)
                        .child(self.t("ui.settings.localHint")),
                )
                .into_any_element()
            }),
        };
        let form = div()
            .id("settings-form")
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("shell.settings.title"))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .scroll_area_y()
            .child(
                div()
                    .max_w(px(880.))
                    .min_w_0()
                    .px(px(pad))
                    .pt(px(Space::MD))
                    .pb(px(m.page_pad_y))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXL))
                    .child(section_body),
            );

        // 分区导航：宽窗口在左侧竖排，窄窗口折成顶部一行，右侧表单始终可滚动到底。
        let nav_items: Vec<_> = SettingsSection::ALL
            .iter()
            .map(|item| (SharedString::from(item.command()), self.t(item.label_key()), *item == section, kit::click(act(item.command(), cx))))
            .collect();
        let side_by_side = settings_side_by_side(width);
        let nav: AnyElement = if side_by_side {
            let mut column = div()
                .id("settings-nav")
                .test_support()
                .role(gpui_kit::Role::Navigation)
                .aria_label(self.t("ui.settings.nav"))
                .flex_none()
                .w(px(180.))
                .pt(px(Space::MD))
                .pl(px(pad - Space::MD))
                .flex()
                .flex_col()
                .gap(px(Space::XXS));
            for (item, (id, label, selected, click)) in SettingsSection::ALL.into_iter().zip(nav_items) {
                let icon = match item {
                    SettingsSection::Appearance => IconName::Sun,
                    SettingsSection::Data => IconName::Database,
                    SettingsSection::Editor => IconName::SquareTerminal,
                    SettingsSection::Local => IconName::Folder,
                };
                column = column.child(
                    kit::interactive_states(div().id(id), &p, false)
                        .test_support()
                        .role(gpui_kit::Role::Button)
                        .aria_label(label.clone())
                        .aria_selected(selected)
                        .h(px(m.row_h + 6.))
                        .px(px(Space::MD))
                        .flex()
                        .items_center()
                        .rounded(px(Radius::CONTROL))
                        .text_size(px(TypeScale::SM))
                        .when(selected, |this| this.bg(p.selection).text_color(p.text).font_weight(FontWeight::MEDIUM))
                        .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.hover).text_color(p.text)))
                        .gap(px(Space::MD))
                        .child(kit::icon(icon, kit::IconSize::CONTROL, if selected { p.text } else { p.text_muted }))
                        .child(label)
                        .on_click(click),
                );
            }
            column.into_any_element()
        } else {
            div()
                .id("settings-nav")
                .test_support()
                .role(gpui_kit::Role::Navigation)
                .aria_label(self.t("ui.settings.nav"))
                .flex_none()
                .px(px(pad))
                .py(px(Space::XS))
                .child(kit::segmented_sized(nav_items, &p, m.control_h))
                .into_any_element()
        };

        let body = div()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .when(side_by_side, |this| this.flex_row())
            .when(!side_by_side, |this| this.flex_col())
            .child(nav)
            .child(
                div().flex_1().min_w_0().min_h_0().flex().flex_col()
                    .child(form)
                    // 失败时在滚动区外保留详情和重试入口。
                    .when(matches!(self.model.settings_save, SaveState::Failed { .. }), |this| {
                        this.child(div().flex_none().px(px(pad)).py(px(Space::XS)).child(self.settings_save_row(&p, &m, cx)))
                    }),
            );

        let mut header = kit::PageHeader::new("settings-header", self.t("shell.settings.title")).width(width);
        if matches!(self.model.settings_save, SaveState::Saving | SaveState::Saved) {
            header = header.badge(self.settings_save_row(&p, &m, cx));
        }
        if !self.model.tabs.is_empty() {
            header = header.leading(kit::icon_button("settings-back", IconName::ArrowLeft, self.t("ui.page.backWorkspace"), act("back-workspace", cx)).small());
        }
        div()
            .id("settings-page")
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("shell.settings.title"))
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// 设置页「编辑器」分区：SQL 片段管理（R4）。
    /// 列表给出每条片段的名称、触发前缀与正文，右侧是编辑与删除；表单保存即写盘，
    /// 校验或写盘失败时原因就地显示，原有片段不受影响。快捷键管理（R5）并列挂在同一个分区。
    fn snippet_settings(&mut self, p: &Palette, m: &kit::Metrics, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use crate::app::views::settings::{SnippetField, SnippetNotice};
        // 保存成功或确认层关闭后，表单/确认层连同聚焦的按钮一起消失：焦点交给「新增片段」按钮。
        let focus_new = std::mem::take(&mut self.model.snippets.focus_new);
        let panel = self.model.snippets.clone();
        let listed = crate::state::snippets::global().map(|store| store.list()).unwrap_or_default();
        // 状态文字先取好：下面绑定输入框要独占 self。
        let problem = panel.problem.as_ref().map(|problem| {
            (
                SharedString::from(i18n::fill(&self.model.text(problem.label_key()), &[("value", problem.value())])),
                SharedString::from(problem.detail().to_owned()),
            )
        });
        let notice = panel.notice.map(|notice| {
            self.t(match notice {
                SnippetNotice::Saved => "ui.settings.snippetSaved",
                SnippetNotice::Deleted => "ui.settings.snippetDeleted",
            })
        });

        let mut list = div().flex().flex_col();
        if listed.is_empty() {
            list = list.child(kit::empty_state(IconName::Braces, self.t("ui.settings.snippetNone"), self.t("ui.settings.snippetNoneHint"), p));
        }
        for snippet in &listed {
            let name = snippet.name.clone();
            let edit = format!("snippet-edit-{name}");
            let delete = format!("snippet-delete-{name}");
            // 多行正文在列表里只预览第一行非空内容：行里不放换行，行高不会被撑开。
            let preview = snippet.body.lines().find(|line| !line.trim().is_empty()).unwrap_or("").to_owned();
            list = list.child(
                div()
                    .id(SharedString::from(format!("snippet-row-{name}")))
                    .test_support()
                    .role(gpui_kit::Role::ListItem)
                    .aria_label(SharedString::from(name.clone()))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Space::MD))
                    .py(px(m.row_pad_y))
                    .border_b_1()
                    .border_color(p.line_soft)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(kit::ControlSize::PICKER_MIN_W))
                            .flex()
                            .flex_col()
                            .gap(px(Space::XXS))
                            .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(name.clone())))
                            .child(
                                div()
                                    .text_size(px(TypeScale::SM))
                                    .text_color(p.text_faint)
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .truncate()
                                    .child(SharedString::from(preview)),
                            ),
                    )
                    .child(kit::chip(SharedString::from(snippet.prefix.clone()), kit::ChipTone::Neutral, m, p))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(Space::XS))
                            .child(
                                kit::tool_button(SharedString::from(edit.clone()), Some(IconName::Pencil), self.t("ui.settings.snippetEdit"), act(edit, cx)).xsmall(),
                            )
                            .child(
                                kit::tool_button(SharedString::from(delete.clone()), Some(IconName::Trash), self.t("ui.settings.snippetDelete"), act(delete, cx)).xsmall(),
                            ),
                    ),
            );
        }

        let list_card = div()
            .id("settings-group-snippets")
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("ui.settings.snippets"))
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .child(kit::title(self.t("ui.settings.snippets"), TypeScale::MD, p))
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(Space::MD))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(kit::ControlSize::PICKER_MIN_W))
                            .text_size(px(TypeScale::SM))
                            .text_color(p.text_muted)
                            .child(self.t("ui.settings.snippetsHint")),
                    )
                    .child(
                        kit::secondary_button("snippet-new", Some(IconName::Plus), self.t("ui.settings.snippetNew"), act("snippet-new", cx))
                            .focus_handle(&self.snippet_new_focus),
                    ),
            )
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(self.t("ui.settings.snippetBuiltinNote")),
            );

        let mut column = div().flex().flex_col().gap(px(Space::MD)).child(list_card);
        if let Some(draft) = panel.draft.clone() {
            let name_placeholder = self.model.text("ui.settings.snippetNamePlaceholder");
            let prefix_placeholder = self.model.text("ui.settings.snippetPrefixPlaceholder");
            let body_placeholder = self.model.text("ui.settings.snippetBodyPlaceholder");
            let name_input = self.input_for(DraftField::SnippetName, &name_placeholder, false, window, cx);
            let prefix_input = self.input_for(DraftField::SnippetPrefix, &prefix_placeholder, false, window, cx);
            // 正文是多行 SQL 编辑器：实体与订阅常驻外壳，这里只把模型里的正文同步进去。
            let body_value = self.model.snippets.value(SnippetField::Body);
            let body_editor = self.snippet_body_editor(&body_placeholder, window, cx);
            kit::sync_editor(&body_editor, &mut self.snippet_body_sync, &body_value, window, cx);
            let body_input = div()
                .flex()
                .flex_col()
                .gap(px(Space::XXS))
                .child(
                    div()
                        .id("settings-snippet-body")
                        .test_support()
                        .h(px(Space::XXL * 8.))
                        .overflow_hidden()
                        .child(
                            Editor::new(&body_editor)
                                .h(gpui_kit::relative(1.))
                                .aria_label(self.t("ui.settings.snippetBody")),
                        ),
                )
                .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(self.t("ui.settings.snippetBodyHint")));
            let title = if draft.original.is_some() { self.t("ui.settings.snippetEditing") } else { self.t("ui.settings.snippetCreating") };
            column = column.child(
                div()
                    .id("settings-group-snippet-form")
                    .test_support()
                    .role(gpui_kit::Role::Group)
                    .aria_label(title.clone())
                    .flex()
                    .flex_col()
                    .gap(px(Space::SM))
                    .child(kit::title(title, TypeScale::MD, p))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(Space::LG))
                            .child(kit::form_row(self.t("ui.settings.snippetName"), name_input, p))
                            .child(kit::form_row(self.t("ui.settings.snippetPrefix"), prefix_input, p))
                            .child(kit::form_row(self.t("ui.settings.snippetBody"), body_input, p))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::SM))
                                    .child(kit::primary_button("snippet-save", Some(IconName::Check), self.t("ui.settings.snippetSave"), act("snippet-save", cx)))
                                    .child(kit::tool_button("snippet-cancel", None, self.t("ui.settings.snippetCancel"), act("snippet-cancel", cx))),
                            ),
                    ),
            );
        }

        let status: AnyElement = match (problem, notice) {
            (Some((message, detail)), _) => {
                let mut line = div()
                    .id("settings-snippet-problem")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.danger)
                    .child(message);
                if !detail.is_empty() {
                    line = line.child(div().text_color(p.text_muted).child(detail));
                }
                line.into_any_element()
            }
            (None, Some(message)) => div()
                .id("settings-snippet-notice")
                .test_support()
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(message)
                .into_any_element(),
            _ => div().into_any_element(),
        };
        // 读不懂的原片段文件：覆盖之前另存的备份位置在这里显示，用户可以自己去找回原内容。
        let backup_pending = crate::state::snippets::global().is_some_and(|store| store.backup_pending());
        let backup_line: AnyElement = match panel.backup.clone() {
            Some(path) => div()
                .id("settings-snippet-backup")
                .test_support()
                .text_size(px(TypeScale::SM))
                .text_color(p.warn)
                .child(SharedString::from(i18n::fill(&self.model.text("ui.settings.snippetBackup"), &[("value", &path)])))
                .into_any_element(),
            None if backup_pending => div()
                .id("settings-snippet-backup-pending")
                .test_support()
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(self.t("ui.settings.snippetBackupPending"))
                .into_any_element(),
            None => div().into_any_element(),
        };
        // 保存成功或确认层关闭后，键盘焦点落到「新增片段」按钮上：它是列表区里始终存在的控件，
        // 有可见的焦点环，从这里按 Tab 还能继续往后走。
        if focus_new {
            window.focus(&self.snippet_new_focus, cx);
        }
        column.child(div().flex().flex_col().gap(px(Space::XS)).child(backup_line).child(status)).into_any_element()
    }

    /// 片段删除确认层：回车或空格激活当前聚焦的按钮；焦点不在这两个按钮上时返回 false。
    pub(super) fn snippet_delete_activate_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(focused) = window.focused(cx) else { return false };
        let command = if focused == self.snippet_delete_cancel_focus {
            "snippet-cancel-delete"
        } else if focused == self.snippet_delete_confirm_focus {
            "snippet-confirm-delete"
        } else {
            return false;
        };
        self.perform(command, cx);
        cx.notify();
        true
    }

    /// 片段表单的多行 SQL 正文编辑器（R4）：实体与订阅常驻外壳，输入时把正文逐字写回模型，
    /// 换行与缩进都不动。语言切换后占位符跟着更新；正文本身是用户数据，不翻译。
    fn snippet_body_editor(&mut self, placeholder: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<EditorState> {
        use crate::app::views::settings::SnippetField;
        if let Some(editor) = self.snippet_body_editor.as_ref().map(|(editor, _)| editor.clone()) {
            if self.snippet_body_placeholder != placeholder {
                self.snippet_body_placeholder = placeholder.to_owned();
                let placeholder = SharedString::from(placeholder.to_owned());
                editor.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
            }
            return editor;
        }
        let initial = self.model.snippets.value(SnippetField::Body);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .soft_wrap(true)
                .placeholder(SharedString::from(placeholder.to_owned()))
                .default_value(initial.clone())
        });
        self.snippet_body_sync = initial;
        self.snippet_body_placeholder = placeholder.to_owned();
        let subscription = cx.subscribe(&editor, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = state.read(cx).value().to_string();
                this.model.set_field(DraftField::SnippetBody, text);
                cx.notify();
            }
        });
        self.snippet_body_editor = Some((editor.clone(), subscription));
        editor
    }

    /// 设置页「编辑器」分区：快捷键管理（R5）。
    /// 按分组列出全部条目：可重绑的给出当前组合键与「改绑」「恢复默认」，只展示的标明原因。
    /// 录入时即时校验，保存或恢复默认后下一帧重新注册按键绑定，新组合键立即生效。
    fn shortcut_settings(&mut self, p: &Palette, m: &kit::Metrics, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use crate::app::keymap;
        use crate::app::views::settings::KeybindingNotice;
        let mac = cfg!(target_os = "macos");
        let panel = self.model.keybindings.clone();
        let store = crate::state::keybindings::global();
        // 状态文字先取好：下面绑定输入框要独占 self。
        let problem = panel.problem.as_ref().map(|problem| self.keybinding_problem_text(problem));
        let live = store.and_then(|store| panel.live_problem(store)).map(|problem| self.keybinding_problem_text(&problem));
        let notice = panel.notice.map(|notice| {
            self.t(match notice {
                KeybindingNotice::Saved => "ui.settings.keySaved",
                KeybindingNotice::Reset => "ui.settings.keyResetDone",
                KeybindingNotice::ResetAll => "ui.settings.keyResetAllDone",
            })
        });
        // 单项恢复默认时占着同一组合键的改绑被撤销：把条目名称列出来，而不是只说“已恢复”。
        let revoked = if panel.revoked.is_empty() {
            None
        } else {
            let names: Vec<String> = panel
                .revoked
                .iter()
                .map(|id| match crate::app::keymap::shortcut(id) {
                    Some(shortcut) => self.model.text(shortcut.label_key),
                    None => id.clone(),
                })
                .collect();
            Some(SharedString::from(i18n::fill(&self.model.text("ui.settings.keyRevoked"), &[("value", &names.join(", "))])))
        };
        let draft_id = panel.draft_id().map(str::to_owned);

        let mut list = div().flex().flex_col();
        for group in keymap::GROUPS {
            list = list.child(
                div()
                    .pt(px(Space::LG))
                    .pb(px(Space::XXS))
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.text_faint).child(self.t(&format!("ui.help.{group}")))),
            );
            for shortcut in keymap::SHORTCUTS.iter().filter(|shortcut| shortcut.group == group) {
                let id = shortcut.id;
                let shown = keymap::display_chord_for(shortcut.chord_for(mac), mac);
                let rebindable = shortcut.rebindable();
                let unbound = self.unbound_note(shortcut, mac);
                let editing = draft_id.as_deref() == Some(id);
                let mut row = div()
                    .id(SharedString::from(format!("keybinding-row-{id}")))
                    .test_support()
                    .role(gpui_kit::Role::ListItem)
                    .aria_label(SharedString::from(id))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Space::MD))
                    .py(px(m.row_pad_y))
                    .border_b_1()
                    .border_color(p.line_soft)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(kit::ControlSize::PICKER_MIN_W))
                            .flex()
                            .flex_col()
                            .gap(px(Space::XXS))
                            .child(div().font_weight(FontWeight::MEDIUM).child(self.t(shortcut.label_key)))
                            .children(unbound.clone().map(|note| unbound_text(format!("keybinding-unbound-{id}"), note, p)))
                            .when(!rebindable, |this| {
                                this.child(div().text_size(px(TypeScale::SM)).text_color(p.text_faint).child(self.t(keymap::display_only_reason(shortcut))))
                            }),
                    )
                    .when(unbound.is_none(), |this| this.child(kit::kbd(shown, p)));
                if rebindable {
                    row = row.child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(Space::XS))
                            .child(
                                kit::tool_button(
                                    SharedString::from(format!("keybinding-edit-{id}")),
                                    Some(IconName::Pencil),
                                    self.t("ui.settings.keyRebind"),
                                    act(format!("keybinding-edit-{id}"), cx),
                                )
                                .xsmall(),
                            )
                            .child(
                                kit::tool_button(
                                    SharedString::from(format!("keybinding-reset-{id}")),
                                    Some(IconName::RotateCcw),
                                    self.t("ui.settings.keyReset"),
                                    act(format!("keybinding-reset-{id}"), cx),
                                )
                                .xsmall(),
                            ),
                    );
                } else {
                    row = row.child(kit::chip(self.t("ui.settings.keyNotRebindable"), kit::ChipTone::Neutral, m, p));
                }
                list = list.child(row);
                if editing {
                    let placeholder = self.model.text("ui.settings.keyChordPlaceholder");
                    let input = self.input_for(DraftField::KeybindingChord, &placeholder, false, window, cx);
                    let mut draft = div()
                        .id(SharedString::from(format!("keybinding-draft-{id}")))
                        .test_support()
                        .flex()
                        .flex_col()
                        .gap(px(Space::SM))
                        .px(px(Space::MD))
                        .py(px(Space::SM))
                        .bg(p.sunken)
                        .border_b_1()
                        .border_color(p.line_soft)
                        .child(kit::form_row(self.t("ui.settings.keyChord"), input, p))
                        .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(self.t("ui.settings.keyChordHint")))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(Space::SM))
                                .child(kit::primary_button("keybinding-save", Some(IconName::Check), self.t("ui.settings.keySave"), act("keybinding-save", cx)))
                                .child(kit::tool_button("keybinding-cancel", None, self.t("ui.settings.keyCancel"), act("keybinding-cancel", cx))),
                        );
                    if let Some((message, detail)) = live.clone() {
                        let mut line = div()
                            .id("settings-keybinding-live")
                            .test_support()
                            .flex()
                            .flex_col()
                            .gap(px(Space::XXS))
                            .text_size(px(TypeScale::SM))
                            .text_color(p.danger)
                            .child(message);
                        if !detail.is_empty() {
                            line = line.child(div().text_color(p.text_muted).child(detail));
                        }
                        draft = draft.child(line);
                    }
                    list = list.child(draft);
                }
            }
        }

        let mut column = div()
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .child(
                div()
                    .id("settings-group-shortcuts")
                    .test_support()
                    .role(gpui_kit::Role::Group)
                    .aria_label(self.t("ui.settings.shortcuts"))
                    .flex()
                    .flex_col()
                    .gap(px(Space::SM))
                    .child(kit::title(self.t("ui.settings.shortcuts"), TypeScale::MD, p))
                    .child(list)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(Space::MD))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(kit::ControlSize::PICKER_MIN_W))
                                    .text_size(px(TypeScale::SM))
                                    .text_color(p.text_muted)
                                    .child(self.t("ui.settings.shortcutsHint")),
                            )
                            .child(
                                kit::secondary_button(
                                    "keybinding-reset-all",
                                    Some(IconName::RotateCcw),
                                    self.t("ui.settings.keyResetAll"),
                                    act("keybinding-reset-all", cx),
                                ),
                            ),
                    ),
            );
        let status: AnyElement = match (problem, notice) {
            (Some((message, detail)), _) => {
                let mut line = div()
                    .id("settings-keybinding-problem")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.danger)
                    .child(message);
                if !detail.is_empty() {
                    line = line.child(div().text_color(p.text_muted).child(detail));
                }
                line.into_any_element()
            }
            (None, Some(message)) => div()
                .id("settings-keybinding-notice")
                .test_support()
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(message)
                .into_any_element(),
            _ => div().into_any_element(),
        };
        column = column.child(status);
        if let Some(message) = revoked {
            column = column.child(
                div()
                    .id("settings-keybinding-revoked")
                    .test_support()
                    .aria_label(message.clone())
                    .text_size(px(TypeScale::SM))
                    .text_color(p.warn)
                    .child(message),
            );
        }
        column.into_any_element()
    }

    /// 出厂键让给了用户的改绑、现在没有绑定的命令：说明默认是哪个键、被哪条命令用着。
    pub(super) fn unbound_note(&self, shortcut: &crate::app::keymap::Shortcut, mac: bool) -> Option<SharedString> {
        use crate::app::keymap;
        let owner = keymap::yielded_to(shortcut, mac, keymap::global_overrides().as_deref())?;
        let chord = keymap::display_chord_for(shortcut.factory_chord_for(mac), mac);
        let owner = self.model.text(owner.label_key);
        Some(i18n::fill(&self.model.text("ui.settings.keyUnbound"), &[("chord", &chord), ("owner", &owner)]).into())
    }

    /// 快捷键被拒绝的原因文字：冲突对象在注册表里时换成条目名称，而不是内部 id。
    fn keybinding_problem_text(&self, problem: &crate::state::KeybindingProblem) -> (SharedString, SharedString) {
        let value = match crate::app::keymap::shortcut(problem.value()) {
            Some(shortcut) => self.model.text(shortcut.label_key),
            None => problem.value().to_owned(),
        };
        (
            SharedString::from(i18n::fill(&self.model.text(problem.label_key()), &[("value", &value)])),
            SharedString::from(problem.detail().to_owned()),
        )
    }

    /// 软件更新卡片：当前版本、检查状态、主操作；有新版本时给下载进度与更新说明；
    /// 最后一行是“启动时自动检查”的开关。状态文字与按钮只按 `UpdateState` 画，不另记一份。
    fn update_card(&self, auto_switch: AnyElement, p: &Palette, m: &kit::Metrics, cx: &mut Context<Self>) -> AnyElement {
        use crate::app::shell::update::UpdateStage;
        let update = &self.model.update;
        let route = &self.model.update_route;
        let offer = update.offer.as_ref();
        let version = offer.map(|offer| format!("v{}", offer.version)).unwrap_or_default();
        let fill = |key: &str, pairs: &[(&str, &str)]| SharedString::from(i18n::fill(&self.model.text(key), pairs));
        let installable = offer.is_some_and(|offer| offer.installable(route));
        let (status, tone): (SharedString, gpui_kit::Hsla) = match &update.stage {
            UpdateStage::Idle => (self.t("update.idle"), p.text_muted),
            UpdateStage::Checking { .. } => (self.t("update.checking"), p.text_muted),
            UpdateStage::Latest { checked_at } => {
                let checked = fill("update.checkedAt", &[("time", checked_at)]);
                (SharedString::from(format!("{} · {checked}", self.model.text("update.latest"))), p.ok)
            }
            UpdateStage::Available => (fill("update.available", &[("version", &version)]), p.accent_text),
            UpdateStage::Downloading { .. } => (fill("update.downloading", &[("version", &version)]), p.accent_text),
            UpdateStage::Installing => (self.t("update.installing"), p.accent_text),
            UpdateStage::Ready => (fill("update.ready", &[("version", &version)]), p.ok),
            UpdateStage::Failed { message } => (fill("update.failed", &[("reason", message)]), p.danger),
        };
        // 辅助说明：只能手动下载时说明原因；Windows 安装会关闭应用，提前说清楚。
        let hint: Option<SharedString> = match &update.stage {
            UpdateStage::Available | UpdateStage::Failed { .. } if offer.is_some() && !installable => Some(self.t("update.manualOnly")),
            UpdateStage::Available if installable && cfg!(target_os = "windows") => Some(self.t("update.windowsHint")),
            _ => None,
        };
        let check = |label: SharedString, loading: bool, cx: &mut Context<Self>| {
            kit::secondary_button("update-check", Some(IconName::RefreshCw), label, act("check-updates", cx)).loading(loading).disabled(loading).into_any_element()
        };
        let open_page = |primary: bool, cx: &mut Context<Self>| {
            let label = self.t("update.openPage");
            if primary {
                kit::primary_button("update-open-page", Some(IconName::ExternalLink), label, act("update-open-page", cx)).into_any_element()
            } else {
                kit::tool_button("update-open-page", Some(IconName::ExternalLink), label, act("update-open-page", cx)).into_any_element()
            }
        };
        let mut actions = div().flex().flex_none().flex_wrap().items_center().gap(px(6.));
        actions = match &update.stage {
            UpdateStage::Checking { .. } => actions.child(check(self.t("update.checking"), true, cx)),
            UpdateStage::Available | UpdateStage::Failed { .. } if installable => {
                let key = if matches!(update.stage, UpdateStage::Failed { .. }) { "update.retryInstall" } else { "update.install" };
                actions
                    .child(kit::primary_button("update-install", Some(IconName::Download), self.t(key), act("update-install", cx)))
                    .child(open_page(false, cx))
            }
            UpdateStage::Available | UpdateStage::Failed { .. } if offer.is_some() => actions.child(open_page(true, cx)).child(check(self.t("update.check"), false, cx)),
            UpdateStage::Downloading { .. } | UpdateStage::Installing => actions,
            UpdateStage::Ready => actions.child(kit::primary_button("update-restart", Some(IconName::RefreshCw), self.t("update.restart"), act("update-restart", cx))),
            _ => actions.child(check(self.t("update.check"), false, cx)),
        };

        let header = div()
            .py(px(m.row_pad_y + 8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.))
            .child(brand_mark(36., p))
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("RillSQL"))
                            .child(kit::pill(SharedString::from(format!("v{}", crate::release::PRODUCT_VERSION)), p.text_muted, p.hover)),
                    )
                    .child(
                        div()
                            .id("update-status")
                            .test_support()
                            .role(if matches!(update.stage, UpdateStage::Failed { .. }) { gpui_kit::Role::Alert } else { gpui_kit::Role::Status })
                            .text_size(px(TypeScale::SM))
                            .text_color(tone)
                            .child(status),
                    )
                    .when_some(hint, |this, hint| this.child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(hint))),
            )
            .child(actions);

        let progress = match update.stage {
            UpdateStage::Downloading { done, total } => {
                let percent = update.percent();
                let label = match total {
                    Some(total) => format!("{} / {}", crate::app::shell::update::megabytes(done), crate::app::shell::update::megabytes(total)),
                    None => crate::app::shell::update::megabytes(done),
                };
                Some(
                    div()
                        .id("update-progress")
                        .test_support()
                        .role(gpui_kit::Role::ProgressIndicator)
                        .pb(px(12.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .h(px(6.))
                                .rounded(px(Radius::TAG))
                                .bg(p.hover)
                                .overflow_hidden()
                                // 总长未知时画一段固定宽度，表示仍在进行。
                                .child(div().h_full().rounded(px(Radius::TAG)).bg(p.accent).w(gpui_kit::relative(percent.map(|value| value as f32 / 100.).unwrap_or(0.3)))),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_muted)
                                .child(SharedString::from(match percent {
                                    Some(percent) => format!("{label}  {percent}%"),
                                    None => label,
                                })),
                        ),
                )
            }
            _ => None,
        };

        // 更新说明：有新版本、下载中或待重启时显示；纯文本行，标题加粗，长说明在框内滚动。
        let show_notes = matches!(update.stage, UpdateStage::Available | UpdateStage::Downloading { .. } | UpdateStage::Installing | UpdateStage::Ready | UpdateStage::Failed { .. });
        let notes = offer.filter(|offer| show_notes && !offer.notes.is_empty()).map(|offer| {
            let mut body = div().id("update-notes-body").flex().flex_col().gap(px(2.)).max_h(px(220.)).scroll_area_y();
            for (heading, line) in crate::app::shell::update::notes_lines(&offer.notes) {
                body = body.child(if line.is_empty() {
                    div().h(px(6.))
                } else if heading {
                    div().pt(px(4.)).text_size(px(TypeScale::SM)).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(SharedString::from(line))
                } else {
                    div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(SharedString::from(line))
                });
            }
            let date = offer.pub_date.as_deref().and_then(|date| date.get(..10)).unwrap_or_default().to_owned();
            div()
                .id("update-notes")
                .test_support()
                                .mb(px(14.))
                .p(px(12.))
                .rounded(px(Radius::PANEL))
                .bg(p.sunken)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(kit::icon(IconName::Sparkles, 13., p.accent_text))
                        .child(div().text_size(px(TypeScale::SM)).font_weight(FontWeight::SEMIBOLD).child(fill("update.notes", &[("version", &version)])))
                        .child(div().flex_1())
                        .child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(date))),
                )
                .child(body)
        });

        let auto = div()
            .py(px(m.row_pad_y + 5.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(16.))
            .border_t_1()
            .border_color(p.line_soft)
            .child(
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().font_weight(FontWeight::MEDIUM).child(self.t("shell.update.autoCheck")))
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.text_faint).child(self.t("shell.update.autoCheckHint"))),
            )
            .child(auto_switch);

        div()
            .id("settings-group-update")
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("update.title"))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(kit::title(self.t("update.title"), TypeScale::MD, p))
            .child(div().flex().flex_col().child(header).children(progress).children(notes).child(auto))
            .into_any_element()
    }

    /// 设置写盘的可见结果：失败给原因与就地重试，不把错误吞在后台任务里。
    /// 设置页“数据”分区的索引命名模板：普通、唯一、连接符三个输入框，下方实时预览示例名字。
    fn index_naming_rows(
        &mut self,
        naming: &crate::ddl::naming::IndexNaming,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Option<SharedString>, AnyElement)> {
        let input_w = kit::ControlSize::PICKER_MIN_W;
        let normal = self.input_for(DraftField::IndexNamingNormal, crate::ddl::naming::DEFAULT_NORMAL, false, window, cx);
        let unique = self.input_for(DraftField::IndexNamingUnique, crate::ddl::naming::DEFAULT_UNIQUE, false, window, cx);
        let joiner = self.input_for(DraftField::IndexNamingJoiner, crate::ddl::naming::DEFAULT_JOINER, false, window, cx);
        let sample = ["user_id", "created_at"];
        let preview = |unique: bool| naming.render("orders", unique, &sample);
        let preview_line = div()
            .id("settings-index-naming-preview")
            .test_support()
            .flex()
            .flex_col()
            .gap(px(kit::Space::XS))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(TypeScale::SM))
            .text_color(p.text_muted)
            .child(SharedString::from(preview(false)))
            .child(SharedString::from(preview(true)));
        vec![
            (self.t("ui.settings.indexNormal"), Some(self.t("ui.settings.indexPlaceholders")), div().w(px(input_w)).child(normal).into_any_element()),
            (self.t("ui.settings.indexUnique"), None, div().w(px(input_w)).child(unique).into_any_element()),
            (self.t("ui.settings.indexJoiner"), None, div().w(px(input_w)).child(joiner).into_any_element()),
            (self.t("ui.settings.indexPreview"), Some(self.t("ui.settings.indexPreviewHint")), preview_line.into_any_element()),
        ]
    }

    fn settings_save_row(&self, p: &Palette, m: &kit::Metrics, cx: &mut Context<Self>) -> AnyElement {
        match self.model.settings_save.clone() {
            SaveState::Idle => div().into_any_element(),
            SaveState::Saving => div()
                .id("settings-save-state")
                .test_support()
                .child(crate::ui::loading::inline_loading(self.spinners.element("settings-saving", Size::Small, Some(p.accent), cx), self.t("ui.settings.saving"), m, p))
                .into_any_element(),
            SaveState::Saved => div()
                .id("settings-save-state")
                .test_support()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(kit::icon(IconName::Check, 14., p.ok))
                .child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(self.t("ui.settings.saved")))
                .into_any_element(),
            SaveState::Failed { detail } => {
                let hint = self.t("ui.settings.saveFailedHint");
                let detail = if detail.trim().is_empty() { hint } else { SharedString::from(format!("{hint} {detail}")) };
                kit::banner_selectable(
                    kit::BannerTone::Danger,
                    IconName::CircleAlert,
                    "settings-save-failure-detail",
                    SharedString::from(format!("{} · {detail}", self.t("ui.settings.saveFailed"))),
                    Some(
                        kit::secondary_button("settings-retry-save", Some(IconName::RefreshCw), self.t("ui.settings.retrySave"), act("settings-retry-save", cx))
                            .small()
                            .into_any_element(),
                    ),
                    p,
                )
                .into_any_element()
            }
        }
    }
}

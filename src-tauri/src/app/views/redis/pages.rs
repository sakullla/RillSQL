//! 顶栏（连接/逻辑库或集群 + 页签）与诊断页：慢日志、信息、大键、客户端、Pub/Sub、节点。

use super::view::{action, cmd_click, icon_btn, Kind};
use crate::ui::kit::{ControlSize, IconSize, ScrollAreaExt as _, Space};
use crate::ui::read_table::{ReadColumn, ReadTable};
use super::*;

/// 信息表的分组列与指标列宽。
const INFO_GROUP_W: f32 = 120.;
const INFO_KEY_W: f32 = 260.;

impl RedisPane {
    // ------------------------------------------------------------------ 顶栏

    pub(super) fn render_top_bar(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>) -> AnyElement {
        // 连接名与环境在上方的上下文栏；这里只留逻辑库选择（集群时是主节点数）。
        let scope = if self.topology.cluster {
            let masters = self.topology.masters().len();
            div()
                .id("redis-cluster-chip")
                .test_support()
                .h(px(m.chip_h()))
                .px(px(Space::SM))
                .flex()
                .items_center()
                .gap(px(Space::XS))
                .rounded(px(Radius::TAG))
                .bg(p.accent_soft)
                .text_color(p.accent_text)
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .child(kit::icon(IconName::Network, IconSize::INLINE, p.accent_text))
                .child(SharedString::from(i18n::fill(&self.text("redis.cluster.chip"), &[("n", &masters.to_string())])))
                .into_any_element()
        } else {
            self.render_db_button(p, m, entity)
        };
        let identity = div().id("redis-identity").test_support().flex_none().h(px(m.bar_h())).flex().items_center().child(scope);
        let tab_scroll = self.tab_scroll.clone();
        let mut tabs = div()
            .id("redis-page-tabs")
            .test_support()
            .role(gpui_kit::Role::TabList)
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .items_end()
            .gap(px(Space::XXS))
            // 滚动条例外：页签条高度只够一行页签，不画横向滚动条；溢出靠滚轮/触控板横滑与当前页签自动滚入视野。
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .on_scroll(move |event: &gpui_kit::ScrollEvent, _, _| {
                let (dx, dy) = match event.delta {
                    gpui_kit::ScrollDelta::Pixels(pt) => (f32::from(pt.x), f32::from(pt.y)),
                    gpui_kit::ScrollDelta::Lines(pt) => (pt.x * 32., pt.y * 32.),
                };
                // 桌面鼠标只有纵向滚轮时也映射为页签条横向滚动，避免窄屏页签难以横移。
                if dx.abs() < 0.01 && dy.abs() >= 0.01 {
                    let max_x = f32::from(tab_scroll.max_offset().x);
                    if max_x > 0.5 {
                        let offset = tab_scroll.offset();
                        let next_x = (f32::from(offset.x) + dy).clamp(-max_x, 0.);
                        tab_scroll.set_offset(gpui_kit::point(px(next_x), offset.y));
                    }
                }
            });
        let mut active_index = None;
        let mut rendered_index = 0usize;
        for page in Page::ALL {
            if page == Page::Nodes && !self.topology.cluster {
                continue;
            }
            let id = format!("redis-page:{}", page.id());
            let active = self.page == page;
            if active {
                active_index = Some(rendered_index);
            }
            rendered_index += 1;
            let live_dot = match page {
                Page::PubSub if self.diag.sub_running => Some(if self.diag.sub_ready { p.ok } else { p.warn }),
                Page::BigKeys if self.diag.big_running => Some(p.warn),
                _ => None,
            };
            let badge_count = match page {
                Page::Slowlog if self.diag.slow_loaded && !self.diag.slowlog.is_empty() => Some(self.diag.slowlog.len()),
                Page::Clients if self.diag.clients_loaded && !self.diag.clients.is_empty() => Some(self.diag.clients.len()),
                Page::PubSub if !self.diag.messages.is_empty() => Some(self.diag.messages.len()),
                _ => None,
            };
            tabs = tabs.child(
                kit::underline_tab(SharedString::from(id.clone()), SharedString::from(self.text(page.label_key())), active, m, p)
                    .when_some(live_dot, |this, color| this.child(kit::status_dot(color)))
                    .when_some(badge_count, |this, n| {
                        this.child(
                            div()
                                .text_size(px(TypeScale::XS))
                                .font_features(kit::tabular_figures())
                                .text_color(if active { p.accent_text } else { p.text_faint })
                                .child(SharedString::from(n.to_string())),
                        )
                    })
                    .on_click(cmd_click(entity, id)),
            );
        }
        if self.last_scrolled_page != self.page {
            if let Some(index) = active_index {
                self.tab_scroll.scroll_to_item(index);
            }
            self.last_scrolled_page = self.page;
        }
        let (overflow_left, overflow_right) = crate::ui::tabs::tab_overflow(&self.tab_scroll);
        let tabs_wrap = div()
            .relative()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .overflow_hidden()
            .flex()
            .items_end()
            .child(tabs)
            .when(overflow_left, |this| {
                this.child(
                    div()
                        .id("redis-tabs-overflow-left")
                        .test_support()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(Space::LG))
                        .bg(p.surface.opacity(0.85)),
                )
            })
            .when(overflow_right, |this| {
                this.child(
                    div()
                        .id("redis-tabs-overflow-right")
                        .test_support()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(Space::LG))
                        .bg(p.surface.opacity(0.85)),
                )
            });
        div()
            .id("redis-top-bar")
            .test_support()
            .flex_none()
            .h(px(m.bar_h() + Space::SM))
            .px(px(m.pane_pad()))
            .flex()
            .items_center()
            .gap(px(Space::MD))
            .border_b_1()
            .border_color(p.line_soft)
            .bg(p.surface)
            .child(identity)
            .when(self.topology.fallback.is_some(), |this| {
                this.child(div().id("redis-cluster-fallback").test_support().child(kit::pill(SharedString::from(self.text("redis.cluster.fallbackChip")), p.warn, p.warn_soft)))
            })
            .child(tabs_wrap)
            .when(self.page == Page::Keys && self.viewport_w < kit::NARROW_PAGE_WIDTH, |this| {
                let (icon, label) = if self.keys_visible(self.viewport_w) {
                    (IconName::ChevronRight, self.text("redis.nav.value"))
                } else {
                    (IconName::ChevronLeft, self.text("redis.nav.keys"))
                };
                this.child(
                    div()
                        .id("redis-nav-strip")
                        .test_support()
                        .flex_none()
                        .child(action("redis-nav-toggle", Some(icon), &label, Kind::Tool, entity).small()),
                )
            })
            .child(self.render_status(p))
            .into_any_element()
    }

    // ------------------------------------------------------------------ 诊断页

    pub(super) fn render_diag_page(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let body = match self.page {
            Page::Slowlog => self.render_slowlog(p, m, entity, window, cx),
            Page::Info => self.render_info(p, m, entity, window, cx),
            Page::BigKeys => self.render_big_keys(p, m, entity, window, cx),
            Page::Clients => self.render_clients(p, m, entity, window, cx),
            Page::PubSub => self.render_pubsub(p, m, entity, &mono, window, cx),
            Page::Nodes => self.render_nodes(p, m, entity, window, cx),
            Page::Console => self.render_console(p, m, entity, window, cx),
            Page::Keys => div().into_any_element(),
        };
        // 还没有读到过内容时失败：整页说明原因并给重试，不画成“没有数据”。已有内容时保留内容，上面加一条提示。
        let failed = !self.diag.error.is_empty();
        let blank = failed && !self.diag.busy && self.diag_unread();
        let retry = |primary: bool| {
            let command = if self.page == Page::BigKeys { "redis-big-start" } else { "redis-diag-refresh" };
            let entity = entity.clone();
            let click = move |_: &ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(command, cx));
            let label = SharedString::from(self.text("common.retry"));
            if primary {
                kit::secondary_button("redis-diag-retry", Some(IconName::RefreshCw), label, click).into_any_element()
            } else {
                kit::tool_button("redis-diag-retry", Some(IconName::RefreshCw), label, click).small().into_any_element()
            }
        };
        let body = if blank {
            let reason = SharedString::from(self.diag.error.clone());
            div()
                .flex_1()
                .min_h(px(0.))
                .p(px(m.pane_pad()))
                .child(kit::error_state_with_action(SharedString::from(self.text("redis.diag.failed")), reason, retry(true), p))
                .into_any_element()
        } else {
            body
        };
        let error = (failed && !blank).then(|| {
            // 订阅、发布与控制台各有自己的按钮，不在提示里再放一个重试。
            let action = (!matches!(self.page, Page::PubSub | Page::Console)).then(|| retry(false));
            div().px(px(m.pane_pad())).pt(px(Space::MD)).child(kit::banner(kit::BannerTone::Danger, IconName::CircleAlert, self.diag.error.clone(), action, p))
        });
        div()
            .id(SharedString::from(format!("redis-diag-{}", self.page.id())))
            .test_support()
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .flex()
            .flex_col()
            .bg(p.surface)
            .children(error)
            .child(body)
            .into_any_element()
    }

    /// 当前诊断页还没有读到过内容。
    fn diag_unread(&self) -> bool {
        match self.page {
            Page::Slowlog => !self.diag.slow_loaded,
            Page::Info => !self.diag.info_loaded,
            Page::Clients => !self.diag.clients_loaded,
            Page::Nodes => !self.diag.nodes_loaded,
            Page::BigKeys => self.diag.big.is_empty(),
            Page::PubSub | Page::Console | Page::Keys => false,
        }
    }

    /// 场景与测试等真实数据读完：当前诊断页已经读到内容，且没有还在进行的读取。
    #[cfg(test)]
    pub(crate) fn diag_ready(&self) -> bool {
        !self.diag.busy && !self.diag.big_running && self.diag.error.is_empty() && !self.diag_unread()
    }

    /// 读完但没有内容：说明 + 刷新，代替一张空表。
    fn diag_empty(&self, id: &'static str, icon: IconName, heading: &str, detail: &str, p: &Palette, m: &kit::Metrics) -> AnyElement {
        div()
            .id(id)
            .test_support()
            .flex_1()
            .min_h(px(0.))
            .p(px(m.pane_pad()))
            .child(kit::empty_state(icon, SharedString::from(self.text(heading)), SharedString::from(self.text(detail)), p))
            .into_any_element()
    }

    /// 页内工具条：左边是这一页的用法提示（页签已经写了页名，不再重复标题）和集群节点选择，右边是操作。
    pub(super) fn diag_toolbar(&self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, hint: Option<String>, node_all: bool, actions: Vec<AnyElement>) -> gpui_kit::Div {
        let mut nodes = div().flex().items_center().gap(px(Space::XS)).flex_wrap();
        if self.topology.cluster {
            if node_all {
                nodes = nodes.child(kit::filter_chip(
                    "redis-diag-node:*",
                    self.text("redis.diag.allNodes"),
                    None,
                    None,
                    None,
                    self.diag.node.is_empty(),
                    p,
                    cmd_click(entity, "redis-diag-node:*"),
                ));
            }
            for (index, node) in self.topology.masters().into_iter().enumerate() {
                let addr = node.addr();
                let id = format!("redis-diag-node:{addr}");
                let selected = self.diag.node == addr || (!node_all && self.diag.node.is_empty() && index == 0);
                nodes = nodes.child(kit::filter_chip(SharedString::from(id.clone()), addr, None, None, None, selected, p, cmd_click(entity, id)));
            }
        }
        let mut bar = div()
            .flex_none()
            .min_h(px(m.bar_h() + Space::SM))
            .px(px(m.pane_pad()))
            .py(px(Space::XS))
            .flex()
            .items_center()
            .gap(px(Space::MD))
            .when_some(hint, |this, hint| {
                let full = SharedString::from(hint);
                this.child(div().id("redis-diag-hint").min_w(px(0.)).flex_shrink(1.).truncate().text_size(px(TypeScale::SM)).text_color(p.text_muted).tooltip_text(full.clone()).child(full))
            })
            .child(div().flex_1().min_w(px(0.)).child(nodes))
            .when(self.diag.busy, |this| this.child(kit::inline_loading(SharedString::from(self.text("redis.diag.loading")), m, p)));
        for item in actions {
            bar = bar.child(item);
        }
        bar
    }

    /// 一张诊断表里可伸缩那一列的宽度：其余各列合计 `fixed`，剩下的都给它。
    /// 按 40 一档变化：拖动窗口时不必每一帧都换列。
    fn stretch_col(&self, fixed: f32, min: f32, max: f32) -> f32 {
        let room = self.viewport_w - fixed - Space::XXL - kit::SCROLLBAR_GUTTER;
        ((room / 40.).floor() * 40.).clamp(min, max)
    }

    /// 一张诊断表占满剩余高度。
    fn table_area(id: &'static str, table: Entity<ReadTable>) -> AnyElement {
        div().id(id).test_support().flex_1().min_h(px(0.)).child(table).into_any_element()
    }

    fn render_slowlog(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let arrow = |by_time: bool| {
            if self.diag.slow_by_time == by_time {
                if self.diag.slow_asc { " ↑" } else { " ↓" }
            } else {
                ""
            }
        };
        let sort_time = action("redis-slow-sort:time", Some(IconName::Clock), &format!("{}{}", self.text("redis.slowlog.time"), arrow(true)), Kind::Tool, entity)
            .small()
            .selected(self.diag.slow_by_time)
            .into_any_element();
        let sort_duration =
            action("redis-slow-sort:duration", Some(IconName::Timer), &format!("{}{}", self.text("redis.slowlog.duration"), arrow(false)), Kind::Tool, entity)
                .small()
                .selected(!self.diag.slow_by_time)
                .into_any_element();
        let reset = action("redis-slow-reset", Some(IconName::Trash), &self.text("redis.slowlog.reset"), Kind::DangerSoft, entity).small().into_any_element();
        let refresh = icon_btn("redis-diag-refresh", IconName::RefreshCw, &self.text("redis.tab.refresh"), entity).into_any_element();
        let hint = if !self.diag.slowlog.is_empty() {
            let max_us = self.diag.slowlog.iter().map(|e| e.micros).max().unwrap_or(0);
            let max_str = format!("{:.2} ms", max_us as f64 / 1000.);
            let summary = i18n::fill(&self.text("redis.slowlog.summary"), &[("n", &self.diag.slowlog.len().to_string()), ("max", &max_str)]);
            format!("{summary} · {}", self.text("redis.slowlog.hint"))
        } else {
            self.text("redis.slowlog.hint")
        };
        let toolbar = self.diag_toolbar(p, m, entity, Some(hint), true, vec![sort_time, sort_duration, refresh, reset]);
        if !self.diag.slow_loaded {
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(div().p(px(m.pane_pad())).child(kit::skeleton_state(6, m, p))).into_any_element();
        }
        let cluster = self.topology.cluster;
        // 集群里客户端后面还跟着节点地址。
        let client_w = if cluster { 260. } else { 150. };
        let command_w = self.stretch_col(48. + 130. + 90. + client_w, 120., f32::MAX);
        let stamp = {
            let rows: Vec<(i64, i64, i64, &str, &str, &str)> =
                self.diag.slowlog.iter().map(|e| (e.id, e.at, e.micros, e.command.as_str(), e.client.as_str(), e.node.as_str())).collect();
            hash_of(&(rows, cluster, self.diag.slow_loaded, command_w as i32))
        };
        if self.diag.slowlog.is_empty() {
            let empty = self.diag_empty("redis-slowlog-rows", IconName::Clock, "redis.slowlog.empty", "redis.slowlog.emptyHint", p, m);
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(empty).into_any_element();
        }
        let table = self.table_slot(
            "slowlog",
            stamp,
            move |this| {
                let columns = vec![
                    ReadColumn::new("#").width(48.).right(),
                    ReadColumn::new(this.text("redis.slowlog.time")).width(130.),
                    ReadColumn::new(this.text("redis.slowlog.duration")).width(90.).right(),
                    ReadColumn::new(this.text("redis.slowlog.command")).width(command_w).mono(),
                    ReadColumn::new(this.text("redis.slowlog.client")).width(client_w),
                ];
                let rows = this
                    .diag
                    .slowlog
                    .iter()
                    .map(|entry| {
                        let at = chrono::DateTime::from_timestamp(entry.at, 0).map(|time| time.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S").to_string()).unwrap_or_default();
                        let client = if cluster { format!("{} · {}", entry.client, entry.node) } else { entry.client.clone() };
                        vec![entry.id.to_string(), at, format!("{:.2} ms", entry.micros as f64 / 1000.), entry.command.clone(), client].into_iter().map(SharedString::from).collect()
                    })
                    .collect();
                (columns, rows)
            },
            None,
            window,
            cx,
        );
        div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(Self::table_area("redis-slowlog-rows", table)).into_any_element()
    }

    fn render_info(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let refresh = icon_btn("redis-diag-refresh", IconName::RefreshCw, &self.text("redis.tab.refresh"), entity).into_any_element();
        let toolbar = self.diag_toolbar(p, m, entity, None, false, vec![refresh]);
        if !self.diag.info_loaded && self.diag.info.is_empty() {
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(div().p(px(m.pane_pad())).child(kit::skeleton_state(8, m, p))).into_any_element();
        }
        let metrics = crate::adapters::redis::diag::key_metrics(&self.diag.info);
        if self.diag.info.is_empty() {
            let empty = self.diag_empty("redis-info-empty", IconName::Gauge, "redis.info.empty", "redis.info.emptyHint", p, m);
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(empty).into_any_element();
        }
        // 关键指标：键值行排成几列（异常指标用警告色提醒，如碎片率 > 1.5 或驱逐键 > 0）。
        let facts = metrics
            .into_iter()
            .map(|(label, value)| {
                let warn = (label == "redis.info.evicted" && value.parse::<u64>().is_ok_and(|n| n > 0))
                    || (label == "redis.info.fragmentation" && value.parse::<f64>().is_ok_and(|r| r > 1.5));
                (SharedString::from(self.text(label)), SharedString::from(value), warn.then_some(p.warn))
            })
            .collect();
        let facts = div().id("redis-info-facts").test_support().flex_none().px(px(m.pane_pad())).pb(px(Space::LG)).child(kit::fact_grid(facts, self.viewport_w, p));
        // 分组筛选芯片 + 搜索框。
        let hint = self.text("redis.info.filter");
        let query_input = self.redis_input(Field::InfoQuery, "redis-info-filter", "redis.info.filter", &hint, window, cx);
        let section_names: Vec<String> = self.diag.info.iter().filter(|s| !s.name.is_empty()).map(|s| s.name.clone()).collect();
        let active_section = self.diag.info_section.clone();
        let mut section_chips = div().flex().items_center().flex_wrap().gap(px(Space::XS));
        if section_names.len() > 1 {
            section_chips = section_chips.child(kit::filter_chip(
                "redis-info-section:*",
                self.text("redis.info.allSections"),
                None,
                None,
                None,
                active_section.is_empty(),
                p,
                cmd_click(entity, "redis-info-section:*"),
            ));
            for name in &section_names {
                let id = format!("redis-info-section:{name}");
                section_chips = section_chips.child(kit::filter_chip(
                    SharedString::from(id.clone()),
                    name.clone(),
                    None,
                    None,
                    None,
                    active_section == *name,
                    p,
                    cmd_click(entity, id),
                ));
            }
        }
        // 下方是一张虚拟化的只读表（分组 / 指标 / 值）：只有这一层滚动，滚轮不会被嵌套表格截走。
        let query = self.info_query.trim().to_lowercase();
        let rows: Vec<Vec<SharedString>> = self
            .diag
            .info
            .iter()
            .filter(|section| active_section.is_empty() || section.name == active_section)
            .flat_map(|section| {
                let group = if section.name.is_empty() { "—".to_owned() } else { section.name.clone() };
                section.items.iter().map(move |(key, value)| (group.clone(), key.clone(), value.clone()))
            })
            .filter(|(group, key, value)| query.is_empty() || [group, key, value].iter().any(|text| text.to_lowercase().contains(&query)))
            .map(|(group, key, value)| vec![SharedString::from(group), SharedString::from(key), SharedString::from(value)])
            .collect();
        let empty = Some(SharedString::from(self.text("redis.info.noMatch")));
        // 值列占满剩余宽度：放得下就不出横向滚动条。
        let value_w = self.stretch_col(INFO_GROUP_W + INFO_KEY_W, 160., f32::MAX);
        let table = self.table_slot(
            "info",
            hash_of(&(&rows, value_w as i32)),
            move |this| {
                let columns = vec![
                    ReadColumn::new(this.text("redis.info.group")).width(INFO_GROUP_W),
                    ReadColumn::new(this.text("redis.info.key")).width(INFO_KEY_W).mono(),
                    ReadColumn::new(this.text("redis.info.value")).width(value_w).mono(),
                ];
                (columns, rows)
            },
            empty,
            window,
            cx,
        );
        let filter = div()
            .flex_none()
            .px(px(m.pane_pad()))
            .pb(px(Space::SM))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::SM))
            .child(
                div().w(px(ControlSize::PICKER_MIN_W)).max_w_full().child(
                    kit::text_input("redis-info-filter", &query_input, self.text("redis.info.filter"))
                        .small()
                        .cleanable(true)
                        .prefix(kit::input_prefix(IconName::Search, IconSize::INLINE, p.text_faint)),
                ),
            )
            .when(section_names.len() > 1, |this| this.child(section_chips));
        div()
            .id("redis-info-scroll")
            .test_support()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(toolbar)
            .child(facts)
            .child(filter)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .child(table),
            )
            .into_any_element()
    }

    fn render_big_keys(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut actions = vec![
            kit::switch("redis-big-memory", self.text("redis.bigkeys.memory"), self.diag.big_memory, p, cmd_click(entity, "redis-big-memory")).into_any_element(),
        ];
        if self.diag.big_running {
            actions.push(action("redis-big-cancel", Some(IconName::CircleStop), &self.text("common.cancel"), Kind::Secondary, entity).small().into_any_element());
        } else if !self.diag.big.is_empty() {
            // 还没有结果时“开始扫描”在正文的说明下面，工具条不重复放。
            actions.push(action("redis-big-start", Some(IconName::RefreshCw), &self.text("redis.bigkeys.start"), Kind::Secondary, entity).small().into_any_element());
        }
        let hint = (!self.diag.big.is_empty()).then(|| self.text("redis.bigkeys.openHint"));
        let toolbar = self.diag_toolbar(p, m, entity, hint, false, actions);
        let progress = (self.diag.big_running || self.diag.big_scanned > 0).then(|| {
            let text = match self.diag.big_total {
                Some(total) => i18n::fill(&self.text("redis.scan.progress"), &[("n", &self.diag.big_scanned.to_string()), ("total", &total.to_string())]),
                None => i18n::fill(&self.text("redis.scan.read"), &[("n", &self.diag.big_scanned.to_string())]),
            };
            let ratio = self.diag.big_total.filter(|total| *total > 0).map(|total| (self.diag.big_scanned as f32 / total as f32).min(1.)).unwrap_or(0.);
            div().px(px(m.pane_pad())).py(px(Space::SM)).child(progress_bar(&text, ratio, self.diag.big_running, p))
        });
        if self.diag.big.is_empty() && !self.diag.big_running {
            let heading = self.text(if self.diag.big_done { "redis.bigkeys.emptyDone" } else { "redis.bigkeys.empty" });
            let start = action("redis-big-start-empty", Some(IconName::Play), &self.text("redis.bigkeys.start"), Kind::Primary, entity).into_any_element();
            let empty = kit::empty_state_with_action(IconName::ChartBar, SharedString::from(heading), SharedString::from(self.text("redis.bigkeys.hint")), start, p);
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).children(progress).child(div().id("redis-big-rows").test_support().flex_1().child(empty)).into_any_element();
        }
        let key_w = self.stretch_col(44. + 70. + 110. + 100., 200., 480.);
        let stamp = hash_of(&(self.diag.big.iter().map(|item| (item.key.as_str(), item.key_type.as_str(), item.size, item.memory)).collect::<Vec<_>>(), key_w as i32));
        let table = self.table_slot(
            "bigkeys",
            stamp,
            move |this| {
                let columns = vec![
                    ReadColumn::new("#").width(44.).right(),
                    ReadColumn::new(this.text("redis.key.name")).width(key_w).mono(),
                    ReadColumn::new(this.text("redis.new.type")).width(70.),
                    ReadColumn::new(this.text("redis.bigkeys.size")).width(110.).right(),
                    ReadColumn::new(this.text("redis.bigkeys.memoryCol")).width(100.).right(),
                ];
                let rows = this
                    .diag
                    .big
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let size = if item.key_type == "string" { keyspace::human_bytes(item.size) } else { item.size.to_string() };
                        let memory = item.memory.map(keyspace::human_bytes).unwrap_or_else(|| "—".to_owned());
                        vec![(index + 1).to_string(), item.key.clone(), item.key_type.clone(), size, memory].into_iter().map(SharedString::from).collect()
                    })
                    .collect();
                (columns, rows)
            },
            None,
            window,
            cx,
        );
        div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).children(progress).child(Self::table_area("redis-big-rows", table)).into_any_element()
    }

    fn render_clients(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let query = self.diag.clients_query.trim().to_lowercase();
        let matching: Vec<usize> = self
            .diag
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                query.is_empty()
                    || [&c.id, &c.addr, &c.name, &c.cmd, &c.db, &c.node].iter().any(|field| field.to_lowercase().contains(&query))
            })
            .map(|(ix, _)| ix)
            .collect();
        self.diag.clients_rows = matching;
        let selected = self
            .table_focus_row("clients", cx)
            .and_then(|row| self.diag.clients_rows.get(row).copied())
            .filter(|index| *index < self.diag.clients.len());
        let refresh = icon_btn("redis-diag-refresh", IconName::RefreshCw, &self.text("redis.tab.refresh"), entity).into_any_element();
        let kill = action(
            match selected {
                Some(index) => format!("redis-client-kill:{index}"),
                None => "redis-client-kill-none".to_owned(),
            },
            Some(IconName::Unplug),
            &self.text("redis.clients.kill"),
            Kind::DangerSoft,
            entity,
        )
        .small()
        .disabled(selected.is_none())
        .into_any_element();
        let toolbar = self.diag_toolbar(p, m, entity, Some(self.text("redis.clients.hint")), true, vec![refresh, kill]);
        if !self.diag.clients_loaded && self.diag.clients.is_empty() {
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(div().p(px(m.pane_pad())).child(kit::skeleton_state(6, m, p))).into_any_element();
        }
        if self.diag.clients.is_empty() {
            let empty = self.diag_empty("redis-client-rows", IconName::Unplug, "redis.clients.empty", "redis.clients.emptyHint", p, m);
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(empty).into_any_element();
        }
        let filter_hint = self.text("redis.clients.filter");
        let query_input = self.redis_input(Field::ClientsQuery, "redis-clients-filter", "redis.clients.filter", &filter_hint, window, cx);
        let count_note = i18n::fill(&self.text("redis.clients.count"), &[("shown", &self.diag.clients_rows.len().to_string()), ("total", &self.diag.clients.len().to_string())]);
        let filter_bar = div()
            .flex_none()
            .px(px(m.pane_pad()))
            .pb(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .child(
                div().w(px(ControlSize::PICKER_MIN_W)).max_w_full().child(
                    kit::text_input("redis-clients-filter", &query_input, self.text("redis.clients.filter"))
                        .small()
                        .cleanable(true)
                        .prefix(kit::input_prefix(IconName::Search, IconSize::INLINE, p.text_faint)),
                ),
            )
            .child(div().text_size(px(TypeScale::XS)).font_features(kit::tabular_figures()).text_color(p.text_muted).child(SharedString::from(count_note)));
        let cluster = self.topology.cluster;
        // 窄窗口收一收名称与命令列，一屏放得下就不出横向滚动条；只在跨过这一档时换列宽，不打断选中。
        let narrow = self.viewport_w < 800.;
        let format_secs = |raw: &str| match raw.parse::<i64>() {
            Ok(secs) if secs >= 60 => short_ttl(secs.saturating_mul(1000)),
            _ => format!("{raw}s"),
        };
        // 最后一列占满剩余宽度，命令名不必截断。
        let cmd_w = self.stretch_col(if narrow { 56. + 144. + 100. + 76. + 60. + 40. } else { 56. + 170. + 120. + 76. + 60. + 40. }, 84., if cluster { 480. } else { 320. });
        let stamp = hash_of(&(
            self.diag
                .clients_rows
                .iter()
                .filter_map(|&ix| self.diag.clients.get(ix))
                .map(|c| (c.id.as_str(), c.addr.as_str(), c.name.as_str(), c.age.as_str(), c.idle.as_str(), c.db.as_str(), c.cmd.as_str(), c.node.as_str()))
                .collect::<Vec<_>>(),
            cluster,
            self.diag.clients_loaded,
            narrow,
            cmd_w as i32,
        ));
        let empty = Some(SharedString::from(self.text("redis.clients.noMatch")));
        let table = self.table_slot(
            "clients",
            stamp,
            move |this| {
                let columns = vec![
                    ReadColumn::new("id").width(56.).right(),
                    ReadColumn::new(this.text("redis.clients.addr")).width(if narrow { 144. } else { 170. }).mono(),
                    ReadColumn::new(this.text("redis.clients.name")).width(if narrow { 100. } else { 120. }),
                    ReadColumn::new(this.text("redis.clients.age")).width(76.).right(),
                    ReadColumn::new(this.text("redis.clients.idle")).width(60.).right(),
                    ReadColumn::new("db").width(40.).right(),
                    ReadColumn::new(this.text("redis.clients.cmd")).width(cmd_w).mono(),
                ];
                let rows = this
                    .diag
                    .clients_rows
                    .iter()
                    .filter_map(|&ix| this.diag.clients.get(ix))
                    .map(|client| {
                        let cmd = if cluster { format!("{} · {}", client.cmd, client.node) } else { client.cmd.clone() };
                        vec![client.id.clone(), client.addr.clone(), client.name.clone(), format_secs(&client.age), format_secs(&client.idle), client.db.clone(), cmd]
                            .into_iter()
                            .map(SharedString::from)
                            .collect()
                    })
                    .collect();
                (columns, rows)
            },
            empty,
            window,
            cx,
        );
        div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(filter_bar).child(Self::table_area("redis-client-rows", table)).into_any_element()
    }

    /// Pub/Sub：上面订阅（专用连接），中间是收到的消息，下面发布。没有消息时给出下一步，而不是一个空框。
    fn render_pubsub(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, mono: &SharedString, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let channels_hint = self.text("redis.pubsub.channelsHint");
        let channel_hint = self.text("redis.pubsub.channel");
        let message_hint = self.text("redis.pubsub.message");
        let channels = self.redis_input(Field::SubChannels, "redis-sub-channels", "redis.pubsub.channels", &channels_hint, window, cx);
        let pub_channel = self.redis_input(Field::PubChannel, "redis-pub-channel", "redis.pubsub.channel", &channel_hint, window, cx);
        let pub_message = self.redis_input(Field::PubMessage, "redis-pub-message", "redis.pubsub.message", &message_hint, window, cx);
        let (status_text, status_color) = if self.diag.sub_running && self.diag.sub_ready {
            (i18n::fill(&self.text("redis.pubsub.listening"), &[("n", &self.diag.messages.len().to_string())]), p.ok)
        } else if self.diag.sub_running {
            (self.text("redis.pubsub.connecting"), p.warn)
        } else {
            (self.text("redis.pubsub.idle"), p.text_faint)
        };
        let status = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(Space::XS))
            .text_size(px(TypeScale::XS))
            .text_color(p.text_muted)
            .child(div().size(px(8.)).rounded_full().bg(status_color))
            .child(SharedString::from(status_text));
        let subscribe = div()
            .flex_none()
            .px(px(m.pane_pad()))
            .py(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .border_b_1()
            .border_color(p.line_soft)
            .child(div().flex_1().min_w(px(160.)).child(kit::text_input("redis-sub-channels", &channels, self.text("redis.pubsub.channels")).small().prefix(kit::input_prefix(IconName::Radio, IconSize::INLINE, p.text_faint))))
            .child(if self.diag.sub_running {
                action("redis-sub-stop", Some(IconName::CircleStop), &self.text("redis.pubsub.stop"), Kind::Secondary, entity).small()
            } else {
                action("redis-sub-start", Some(IconName::Radio), &self.text("redis.pubsub.subscribe"), Kind::Primary, entity).small()
            })
            .child(status)
            .child(div().flex_1())
            .child(icon_btn("redis-sub-clear", IconName::Trash, &self.text("redis.console.clear"), entity).disabled(self.diag.messages.is_empty()));
        let body = if self.diag.messages.is_empty() {
            div()
                .id("redis-pubsub-messages")
                .test_support()
                .flex_1()
                .min_h(px(0.))
                .p(px(m.pane_pad() * 2.))
                .child(kit::empty_state(
                    IconName::Radio,
                    SharedString::from(self.text(if self.diag.sub_running { "redis.pubsub.waiting" } else { "redis.pubsub.emptyHeading" })),
                    SharedString::from(self.text("redis.pubsub.emptyDetail")),
                    p,
                ))
                .into_any_element()
        } else {
            let mut list = div().id("redis-pubsub-messages").test_support().flex_1().min_h(px(0.)).scroll_area_y().flex().flex_col().px(px(m.pane_pad())).py(px(Space::XS));
            for (index, message) in self.diag.messages.iter().enumerate() {
                let group = SharedString::from(format!("redis-pubsub-row-{index}"));
                let fill_id = format!("redis-pubsub-fill-channel:{index}");
                list = list.child(
                    div()
                        .id(SharedString::from(format!("redis-pubsub-msg:{index}")))
                        .group(group.clone())
                        .flex_none()
                        .py(px(Space::XS))
                        .flex()
                        .items_center()
                        .gap(px(Space::MD))
                        .when(index > 0, |this| this.border_t_1().border_color(p.line_soft))
                        .font_family(mono.clone())
                        .text_size(px(TypeScale::SM))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(TypeScale::XS))
                                .font_features(kit::tabular_figures())
                                .text_color(p.text_faint)
                                .child(SharedString::from(message.at.clone())),
                        )
                        .child(
                            kit::interactive_states(div().id(SharedString::from(fill_id.clone())), p, false)
                                .test_support()
                                .role(gpui_kit::Role::Button)
                                .aria_label(SharedString::from(message.channel.clone()))
                                .tooltip_text(SharedString::from(self.text("redis.pubsub.replyChannel")))
                                .flex_none()
                                .max_w(px(ControlSize::PICKER_MIN_W * 0.75))
                                .truncate()
                                .px(px(Space::SM))
                                .py(px(Space::XXS))
                                .rounded(px(Radius::TAG))
                                .bg(p.accent_soft)
                                .text_size(px(TypeScale::XS))
                                .text_color(p.accent_text)
                                .hover(|s| s.opacity(0.85))
                                .child(SharedString::from(message.channel.clone()))
                                .on_click(cmd_click(entity, fill_id)),
                        )
                        .child(div().flex_1().min_w(px(0.)).text_color(p.text).child(SharedString::from(one_line(&message.payload))))
                        .child(
                            div()
                                .flex_none()
                                .invisible()
                                .group_hover(group, |s| s.visible())
                                .child(icon_btn(format!("redis-pubsub-copy:{index}"), IconName::Copy, &self.text("redis.pubsub.copyPayload"), entity).xsmall()),
                        ),
                );
            }
            list.into_any_element()
        };
        let publish = div()
            .flex_none()
            .px(px(m.pane_pad()))
            .py(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .border_t_1()
            .border_color(p.line_soft)
            .child(div().w(px(180.)).child(kit::text_input("redis-pub-channel", &pub_channel, self.text("redis.pubsub.channel")).small()))
            .child(div().flex_1().min_w(px(160.)).child(kit::text_input("redis-pub-message", &pub_message, self.text("redis.pubsub.message")).small()))
            .child(action("redis-pub-send", Some(IconName::Send), &self.text("redis.pubsub.publish"), if self.diag.sub_running { Kind::Primary } else { Kind::Secondary }, entity).small());
        div().flex_1().min_h(px(0.)).flex().flex_col().child(subscribe).child(body).child(publish).into_any_element()
    }

    fn render_nodes(&mut self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let refresh = icon_btn("redis-diag-refresh", IconName::RefreshCw, &self.text("redis.tab.refresh"), entity).into_any_element();
        let toolbar = self.diag_toolbar(p, m, entity, None, false, vec![refresh]);
        let total_nodes = self.topology.nodes.len();
        let masters = self.topology.nodes.iter().filter(|n| n.master).count();
        let replicas = total_nodes.saturating_sub(masters);
        let covered_slots: usize = self.topology.nodes.iter().filter(|n| n.master).map(|n| n.slot_total() as usize).sum();
        let total_keys: Option<u64> = (!self.diag.node_sizes.is_empty()).then(|| self.diag.node_sizes.iter().map(|(_, n)| *n).sum());
        let slot_warn = masters > 0 && covered_slots < 16384;
        if self.topology.nodes.is_empty() && !self.diag.nodes_loaded {
            return div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(div().p(px(m.pane_pad())).child(kit::skeleton_state(6, m, p))).into_any_element();
        }
        let fact = |key: &str, value: String, tone: Option<gpui_kit::Hsla>| (SharedString::from(self.text(key)), SharedString::from(value), tone);
        let facts = vec![
            fact("redis.nodes.summaryNodes", total_nodes.to_string(), None),
            fact("redis.nodes.summaryMasters", format!("{masters} / {replicas}"), None),
            fact("redis.nodes.summarySlots", format!("{covered_slots} / 16384"), slot_warn.then_some(p.warn)),
            fact("redis.nodes.summaryKeys", total_keys.map(|n| n.to_string()).unwrap_or_else(|| "—".to_owned()), None),
        ];
        let summary = div().flex_none().px(px(m.pane_pad())).pb(px(Space::LG)).child(kit::fact_grid(facts, self.viewport_w, p));
        let rows: Vec<Vec<String>> = self
            .topology
            .nodes
            .iter()
            .map(|node| {
                let keys = self.diag.node_sizes.iter().find(|(addr, _)| *addr == node.addr()).map(|(_, n)| n.to_string()).unwrap_or_else(|| "—".to_owned());
                let role = if node.master { self.text("redis.nodes.master") } else { self.text("redis.nodes.replica") };
                vec![node.addr(), role, node.status().to_owned(), node.slot_text(), node.slot_total().to_string(), keys]
            })
            .collect();
        let stamp = hash_of(&rows);
        let table = self.table_slot(
            "nodes",
            stamp,
            move |this| {
                let columns = vec![
                    ReadColumn::new(this.text("redis.nodes.addr")).width(170.).mono(),
                    ReadColumn::new(this.text("redis.nodes.role")).width(80.),
                    ReadColumn::new(this.text("redis.nodes.status")).width(90.),
                    ReadColumn::new(this.text("redis.nodes.slots")).width(240.).mono(),
                    ReadColumn::new(this.text("redis.nodes.slotCount")).width(80.).right(),
                    ReadColumn::new(this.text("redis.nodes.keys")).width(90.).right(),
                ];
                (columns, rows.into_iter().map(|row| row.into_iter().map(SharedString::from).collect()).collect())
            },
            None,
            window,
            cx,
        );
        div().flex_1().min_h(px(0.)).flex().flex_col().child(toolbar).child(summary).child(Self::table_area("redis-node-rows", table)).into_any_element()
    }
}

fn hash_of<T: std::hash::Hash>(value: &T) -> u64 {
    use std::hash::Hasher as _;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// 进度条：说明文字 + 细条（未知总数时只显示文字）。
pub(super) fn progress_bar(text: &str, ratio: f32, running: bool, p: &Palette) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(Space::XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .text_size(px(TypeScale::XS))
                .font_features(kit::tabular_figures())
                .text_color(p.text_muted)
                .child(kit::status_dot(if running { p.warn } else { p.ok }))
                .child(div().min_w(px(0.)).truncate().child(SharedString::from(text.to_owned()))),
        )
        // 进度条只在读取时画；读完后文字已经写明结果。
        .when(running, |this| {
            this.child(
                div()
                    .h(px(3.))
                    .w_full()
                    .rounded_full()
                    .bg(p.sunken)
                    .child(div().h_full().rounded_full().bg(p.accent).w(gpui_kit::relative(ratio.clamp(0., 1.)))),
            )
        })
        .into_any_element()
}

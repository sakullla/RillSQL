//! 正在改的值或条目还没保存时要去别处：先问保存、放弃还是留下。
//!
//! 换键、换库、换条目、打开别的条目来改，都从这里过。保存走原来的核对与确认，写进去之后才离开。

use super::*;
use gpui_kit::App;

/// 要去的地方。按键名记，不按列表下标记：等用户回答的时候列表可能还在变。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LeaveTo {
    Key(String),
    /// 在新标签里打开；当前视图同时选中它。
    Tab(String),
    Db(u8),
    Entry(usize),
    /// 会冲掉条目表单或查看器内容的命令（改另一条、新建键）。
    Command(String),
}

/// 哪一处有没保存的内容。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Draft {
    Value,
    Entry,
    Form,
}

impl RedisPane {
    fn form_fields(&self) -> [String; 8] {
        [
            self.entry_field.clone(),
            self.entry_value.clone(),
            self.entry_member.clone(),
            self.entry_score.clone(),
            self.entry_index.clone(),
            self.stream_id.clone(),
            self.stream_field.clone(),
            self.stream_value.clone(),
        ]
    }

    fn draft(&self, cx: &App) -> Option<Draft> {
        let detail = self.detail.as_deref()?;
        if self.entry_form_open && self.form_fields() != self.entry_baseline {
            return Some(Draft::Form);
        }
        let dirty = |viewer: &Option<Entity<FormatViewer>>| viewer.as_ref().is_some_and(|viewer| viewer.read(cx).dirty());
        match detail.value {
            RedisValue::String { .. } | RedisValue::Json { .. } if self.viewer_key == self.detail_key && dirty(&self.string_viewer) => Some(Draft::Value),
            RedisValue::Hash { .. } | RedisValue::List { .. } if self.entry_target.is_some() && dirty(&self.entry_viewer) => Some(Draft::Entry),
            _ => None,
        }
    }

    /// 有没保存的内容就先问，返回 true 表示这次先不走。
    pub(super) fn leave_first(&mut self, to: LeaveTo, cx: &mut Context<Self>) -> bool {
        let asks = match (&to, self.draft(cx)) {
            (_, None) => false,
            // 换条目不动表单；改另一条只冲掉表单。
            (LeaveTo::Entry(_), Some(draft)) => draft == Draft::Entry,
            (LeaveTo::Command(id), Some(draft)) => draft == Draft::Form || creates_key(id),
            _ => true,
        };
        if asks {
            self.context_menu = None;
            self.leaving = Some(to);
        }
        asks
    }

    /// 选中另一条；正在改的那一条有草稿时先问，返回 false。
    pub(super) fn focus_entry(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if self.entry_focus != Some(index) && self.leave_first(LeaveTo::Entry(index), cx) {
            return false;
        }
        self.entry_focus = Some(index);
        true
    }

    /// 离开确认自己的三个按钮，以及会冲掉草稿的命令。返回 true 表示已经处理。
    pub(super) fn leave_command(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match id {
            "redis-leave-stay" => self.leaving = None,
            "redis-leave-discard" => {
                if let Some(to) = self.leaving.take() {
                    self.go(to, cx);
                }
            }
            "redis-leave-save" => self.save_then_leave(cx),
            // 问题还没回答：别的命令先不做。
            _ if self.leaving.is_some() => {}
            _ => {
                let opens_form = ["redis-hash-edit:", "redis-list-edit:", "redis-zset-edit:"].iter().any(|prefix| id.starts_with(prefix)) || (id == "redis-entry-form" && !self.entry_form_open);
                if !(opens_form || (creates_key(id) && !self.new_open)) {
                    return false;
                }
                if !self.leave_first(LeaveTo::Command(id.to_owned()), cx) {
                    self.run_unguarded(id, cx);
                }
            }
        }
        true
    }

    /// 执行一条打开表单的命令，并记下表单一开始的内容。
    fn run_unguarded(&mut self, id: &str, cx: &mut Context<Self>) {
        self.run_command(id, cx);
        if self.entry_form_open && !creates_key(id) {
            self.entry_baseline = self.form_fields();
        }
    }

    /// 放弃草稿，去原来要去的地方。
    pub(super) fn go(&mut self, to: LeaveTo, cx: &mut Context<Self>) {
        self.entry_form_open = false;
        self.clear_entry_drafts();
        match to {
            LeaveTo::Entry(index) => {
                self.entry_focus = Some(index);
                // 表里的选中跟过去。
                self.entry_rows_detail = None;
            }
            to => {
                // 查看器下一次显示时重新装内容，不把草稿带走。
                self.string_viewer = None;
                self.string_sub = None;
                self.viewer_key.clear();
                self.entry_viewer = None;
                self.entry_viewer_sub = None;
                self.entry_viewer_position = None;
                self.entry_target = None;
                match to {
                    LeaveTo::Key(name) => {
                        self.page = Page::Keys;
                        self.select_key(name, cx);
                    }
                    LeaveTo::Tab(name) => self.request_open_tab(&name, cx),
                    LeaveTo::Db(db) => self.switch_db(db, cx),
                    LeaveTo::Command(id) => self.run_unguarded(&id, cx),
                    LeaveTo::Entry(_) => {}
                }
            }
        }
    }

    /// 走平时的保存：核对、确认、写入。写成之后 `finish_mutate` 再接着离开；没写成就留在原处。
    fn save_then_leave(&mut self, cx: &mut Context<Self>) {
        let Some(to) = self.leaving.take() else { return };
        let Some(draft) = self.draft(cx) else {
            self.go(to, cx);
            return;
        };
        self.error.clear();
        self.after_save = Some(to);
        match draft {
            Draft::Value | Draft::Entry => {
                let viewer = if draft == Draft::Value { self.string_viewer.clone() } else { self.entry_viewer.clone() };
                let blocked = viewer.is_none_or(|viewer| viewer.update(cx, |viewer, cx| matches!(viewer.commit(cx), CommitResult::Blocked { .. })));
                if blocked {
                    self.after_save = None;
                }
            }
            Draft::Form => {
                let id = match self.detail.as_deref().map(|detail| &detail.value) {
                    Some(RedisValue::Hash { .. }) => "redis-hash-add".to_owned(),
                    Some(RedisValue::List { .. }) if self.entry_index.trim().is_empty() => "redis-list-rpush".to_owned(),
                    Some(RedisValue::List { .. }) => format!("redis-list-set:{}", self.entry_index.trim()),
                    Some(RedisValue::Set { .. }) => "redis-set-add".to_owned(),
                    Some(RedisValue::ZSet { .. }) => "redis-zadd".to_owned(),
                    Some(RedisValue::Stream { .. }) => "redis-xadd".to_owned(),
                    _ => return,
                };
                self.run_command(&id, cx);
                if self.confirm.is_none() {
                    self.after_save = None;
                }
            }
        }
    }

    /// 等用户回答的弹窗。
    pub(super) fn render_leaving(&self, focus: &gpui_kit::FocusHandle, p: &Palette, entity: &Entity<Self>) -> AnyElement {
        let target = format!("{} · {}", self.target_text(self.current_db()), self.detail_key);
        let button = |id: &'static str, icon: Option<IconName>, key: &str, primary: bool| {
            let label = SharedString::from(self.text(key));
            let entity = entity.clone();
            let click = move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| entity.update(cx, |pane, cx| pane.command(id, cx));
            if primary { kit::primary_button(id, icon, label, click) } else { kit::secondary_button(id, icon, label, click) }
        };
        let body = i18n::fill(&self.text("redis.leave.detail"), &[("target", &target)]);
        let card = kit::modal_card("redis-leave", IconName::TriangleAlert, p.warn, self.text("redis.leave.title").into(), body.into(), p).child(
            kit::modal_actions()
                .child(button("redis-leave-stay", None, "mongo.leave.stay", false))
                .child(button("redis-leave-discard", None, "mongo.leave.discard", false))
                .child(button("redis-leave-save", Some(IconName::Check), "mongo.leave.save", true)),
        );
        let entity = entity.clone();
        kit::page_dialog("redis-leave", card, focus, move |_, cx| entity.update(cx, |pane, cx| pane.command("redis-leave-stay", cx)), p)
    }
}

fn creates_key(id: &str) -> bool {
    id == "redis-new-key" || id == "redis-new-key-value" || id.starts_with("redis-folder-new:")
}

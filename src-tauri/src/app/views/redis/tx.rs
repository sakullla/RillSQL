//! 控制台事务在页面上的样子，以及结果未知的写入该去哪里核对。
//!
//! 事务归这个标签（工作项加代次）。键列表、详情与诊断页里的修改不会排进去，事务期间一律先拦下：
//! 它们会立即执行，既不在 EXEC 的范围里，又可能改到自己 WATCH 的键，让 EXEC 作废。

use super::*;
use crate::ui::kit::ScrollAreaExt as _;
use crate::adapters::redis::transactions::{TxView, BREAKS_TRANSACTION, TRANSACTION_COMMANDS};

/// 一次写入落在哪里：核对时回到那里再读。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WrittenAt {
    Keys { db: u8 },
    Slowlog { node: String },
    Clients { node: String },
    /// 发布的消息读不回来。
    Nowhere,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Written {
    pub connection: String,
    pub at: WrittenAt,
}

/// 正在为核对而读的那一次：扫描按代数认，诊断页按页认。别的读取完成了不算核对过。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verifying {
    Scan(u64),
    Page(Page),
}

impl RedisPane {
    /// 这个标签在控制台里打开的事务。
    pub fn transaction(&self) -> Option<TxView> {
        self.services.connections.redis_transactions().view(&self.connection_id, &self.item)
    }

    /// 绑着的工作项（`标签#代次`），也是事务的归属。
    pub fn item(&self) -> &str {
        &self.item
    }

    /// 外壳取走“离开当前库”的请求：事务还开着，要先问用户。
    pub fn take_leave_request(&mut self) -> Option<u8> {
        self.leave.take()
    }

    /// 事务期间不接受控制台以外的写入；返回 true 表示已拦下并说明。
    pub(super) fn browse_blocked(&mut self) -> bool {
        let Some(tx) = self.transaction() else { return self.write_blocked() };
        self.show_error(self.text(if tx.lost { "redis.tx.browseLost" } else { "redis.tx.browseBlocked" }));
        true
    }

    /// 控制台命令因为事务或集群不能发出：原因写在这条命令下面。`SELECT` 交给外壳先问。
    pub(super) fn console_refused(&mut self, command: &str, args: &[String], line: &str) -> bool {
        let (word, args) = exec::expand_command(command, args);
        let word = word.to_ascii_uppercase();
        let reason = if self.topology.cluster && TRANSACTION_COMMANDS.contains(&word.as_str()) {
            i18n::fill(&self.text("redis.tx.cluster"), &[("word", &word)])
        } else {
            match self.transaction() {
                Some(tx) if tx.lost => self.lost_text(&tx),
                Some(_) if BREAKS_TRANSACTION.contains(&word.as_str()) => i18n::fill(&self.text("redis.tx.breaks"), &[("word", &word)]),
                Some(tx) if word == "SELECT" => {
                    if let Some(db) = args.first().and_then(|arg| arg.trim().parse::<u8>().ok()).filter(|db| *db != tx.db) {
                        self.leave = Some(db);
                    }
                    i18n::fill(&self.text("redis.tx.select"), &[("db", &tx.db.to_string())])
                }
                _ => return false,
            }
        };
        self.note.clear();
        self.push_console(line.to_owned(), reason, false, None);
        true
    }

    pub(super) fn lost_text(&self, tx: &TxView) -> String {
        i18n::fill(&self.text("redis.tx.lost"), &[("n", &tx.queued.len().to_string())])
    }

    pub(super) fn transaction_command(&mut self, id: &str) -> bool {
        let Some(tx) = self.transaction() else { return matches!(id, "redis-tx-exec" | "redis-tx-discard" | "redis-tx-ack") };
        let word = match id {
            // 等回执的时候，谁也不能再结束它一次。
            "redis-tx-exec" | "redis-tx-discard" | "redis-tx-ack" if tx.executing => return true,
            "redis-tx-exec" if tx.multi && !tx.lost => "EXEC",
            "redis-tx-discard" if !tx.lost => if tx.multi { "DISCARD" } else { "UNWATCH" },
            "redis-tx-ack" => {
                if tx.lost {
                    self.services.connections.redis_transactions().take(&self.connection_id, &self.item);
                    self.note = self.text("redis.tx.acknowledged");
                    self.error.clear();
                }
                return true;
            }
            "redis-tx-exec" | "redis-tx-discard" => return true,
            _ => return false,
        };
        self.confirm_prompt = danger_prompt(self.locale, word);
        self.ask(Confirm::Exec { command: word.to_owned(), args: Vec::new(), line: word.to_owned() });
        true
    }

    /// 命令只是排进了事务：条数写在事务条上，这里不留带对勾的说明，键列表也不重读。
    pub(super) fn note_queued(&mut self) {
        self.note.clear();
        self.error.clear();
        self.queued_only = true;
    }

    /// 重新读取那次写入所在的地方；读到之后才解除限制。
    pub(crate) fn reload_to_verify(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.runs.unverified().map(|run| run.target.clone()) else { return };
        self.verifying = None;
        let written = self.written.clone().filter(|written| written.connection == self.connection_id);
        match written.map(|written| written.at) {
            Some(WrittenAt::Keys { db }) => {
                if self.current_db() != db {
                    self.enter_db(db);
                }
                // 带着筛选去扫，看不全那个库。
                self.pattern.clear();
                self.type_filter.clear();
                self.scan_from_start(cx);
                self.verifying = self.scan.running.then_some(Verifying::Scan(self.scan.epoch));
                if !self.selected.is_empty() {
                    let name = self.selected.clone();
                    self.select_key(name, cx);
                }
            }
            Some(WrittenAt::Slowlog { node }) => self.reload_page_to_verify(Page::Slowlog, node, cx),
            Some(WrittenAt::Clients { node }) => self.reload_page_to_verify(Page::Clients, node, cx),
            Some(WrittenAt::Nowhere) => self.show_error(self.text("writes.unreadable")),
            None => self.show_error(i18n::fill(&self.text("writes.elsewhere"), &[("target", &target)])),
        }
    }

    fn reload_page_to_verify(&mut self, page: Page, node: String, cx: &mut Context<Self>) {
        self.page = page;
        self.diag.node = node;
        self.load_page(page, true, cx);
        self.verifying = Some(Verifying::Page(page));
    }

    /// 一次读取有了结果：正是为核对而读的那一次、而且读到了，才算核对过。
    pub(super) fn read_back(&mut self, read: Verifying, ok: bool) {
        if self.verifying == Some(read) {
            self.verifying = None;
            if ok {
                self.verified();
            }
        }
    }

    /// 事务条：每一页都在最上面，说明状态、排了多少条，以及怎么结束。
    pub(super) fn render_transaction(&self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>) -> Option<AnyElement> {
        let tx = self.transaction()?;
        let count = tx.queued.len().to_string();
        let db = tx.db.to_string();
        let fill = |key: &str| i18n::fill(&self.text(key), &[("db", &db), ("n", &count)]);
        let button = |id: &'static str, key: &str, primary: bool| {
            let entity = entity.clone();
            let click = move |_: &ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(id, cx));
            let label = SharedString::from(self.text(key));
            if primary { kit::primary_button(id, None, label, click) } else { kit::secondary_button(id, None, label, click) }
        };
        let (tone, text) = if tx.executing {
            // 会话断开了也一样：可能已经执行，只有最终回执说了算。
            (kit::BannerTone::Warn, fill("redis.tx.executing"))
        } else if tx.lost {
            (kit::BannerTone::Danger, self.lost_text(&tx))
        } else if tx.multi {
            let refused = if tx.refused { format!("\n{}", self.text("redis.tx.refused")) } else { String::new() };
            (kit::BannerTone::Warn, format!("{}\n{}{refused}", fill("redis.tx.open"), self.text("redis.tx.scope")))
        } else {
            (kit::BannerTone::Warn, format!("{}\n{}", fill("redis.tx.watching"), self.text("redis.tx.scope")))
        };
        let queued = (!tx.lost && !tx.executing && !tx.queued.is_empty()).then(|| {
            div()
                .id("redis-tx-queued")
                .test_support()
                .max_h(px(m.bar_h() * 2.))
                .scroll_area_y()
                .px(px(kit::Space::LG))
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(SharedString::from(tx.queued.iter().enumerate().map(|(index, line)| format!("{}. {line}", index + 1)).collect::<Vec<_>>().join("\n")))
        });
        let buttons = (!tx.executing).then(|| div().flex().flex_wrap().gap(px(kit::Space::SM)).map(|row| {
            if tx.lost {
                row.child(button("redis-tx-ack", "redis.tx.ack", true))
            } else if tx.multi {
                row.child(button("redis-tx-exec", "redis.tx.exec", true)).child(button("redis-tx-discard", "redis.tx.discard", false))
            } else {
                row.child(button("redis-tx-discard", "redis.tx.unwatch", false))
            }
        }));
        Some(
            div()
                .id("redis-transaction")
                .test_support()
                .aria_label(SharedString::from(text.clone()))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(kit::Space::SM))
                .px(px(m.pane_pad()))
                .pt(px(kit::Space::SM))
                .child(kit::banner(tone, if tx.lost { IconName::CircleAlert } else { IconName::Clock }, text, None, p))
                .children(queued)
                .children(buttons)
                .into_any_element(),
        )
    }
}

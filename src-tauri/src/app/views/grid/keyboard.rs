//! 键盘焦点画没画在界面上的核对，查询页与表数据页共用。

use gpui_kit::{App, WeakFocusHandle, Window};

/// 键盘丢了最多安排几次；仍画不出来就停手，不逐帧重试。
const TRIES: u8 = 3;

/// 焦点画在界面上的记录。
#[derive(Default)]
pub struct KeyboardWatch {
    /// 上一帧没画出来的焦点。连续两帧都是它才算丢了：焦点可能刚交给下一帧才画的控件。
    missing: Option<Option<WeakFocusHandle>>,
    /// 这次丢失之后已经安排过几次。
    tries: u8,
}

impl KeyboardWatch {
    /// 焦点这一帧画出来了，或者还不该管。
    pub fn settled(&mut self) {
        *self = Self::default();
    }

    /// 焦点这一帧没画出来。真的丢了时返回这是第几次安排（从 0 起），由调用方给它找落点。
    pub fn lost(&mut self, window: &mut Window, cx: &App) -> Option<u8> {
        let missing = Some(window.focused(cx).map(|focus| focus.downgrade()));
        if self.missing != missing {
            self.missing = missing;
            window.refresh();
            return None;
        }
        let tries = self.tries;
        self.tries = (tries + 1).min(TRIES);
        (tries < TRIES).then_some(tries)
    }
}

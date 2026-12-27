//! Spinner 隔离视图。
//!
//! 组件库的 `Spinner` 用 `with_animation` 转圈，动画每一帧都会通知“正在渲染它的那个视图”。
//! 直接画在工作台或列表里时，每一帧都通知那个大视图（触发它的观察者，并让它缓存的子树失效）。
//! 这里把它包成一个独立的小实体：动画帧只通知这个小视图，用 `.cached()` 挂的兄弟视图不重绘。
//! 注意：gpui 会把被通知视图的祖先一并标脏，祖先视图的 render 仍会执行；空闲时要停用或卸掉 Spinner，
//! 祖先的 render 也应只构建元素。停用（`set_active(false)`）后不再请求动画帧。
#![allow(dead_code)] // 共享底座：本任务只建组件，各页面在后续任务里接入。

use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Sizable as _, Size};
use gpui_kit::{div, App, AppContext as _, Context, Entity, Hsla, IntoElement, ParentElement as _, Render, Styled as _, Window};

use super::kit::Palette;

pub struct SpinnerView {
    size: Size,
    color: Option<Hsla>,
    active: bool,
}

impl SpinnerView {
    pub fn new(size: Size) -> Self {
        Self { size, color: None, active: true }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// 停用后渲染为空，不再请求动画帧；值没变时不重绘。
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            cx.notify();
        }
    }

    /// 颜色；None 跟随色板的强调色。
    pub fn set_color(&mut self, color: Option<Hsla>, cx: &mut Context<Self>) {
        if self.color != color {
            self.color = color;
            cx.notify();
        }
    }
}

impl Render for SpinnerView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.active {
            return div();
        }
        let color = self.color.unwrap_or_else(|| Palette::of(cx).accent);
        div().flex_none().child(Spinner::new().with_size(self.size).color(color))
    }
}

/// 新建一个隔离的 Spinner 实体（默认激活）。父视图持有它并在 render 里 `.child(entity.clone())`。
pub fn spinner_view(size: Size, color: Option<Hsla>, cx: &mut App) -> Entity<SpinnerView> {
    cx.new(|_| SpinnerView { size, color, active: true })
}

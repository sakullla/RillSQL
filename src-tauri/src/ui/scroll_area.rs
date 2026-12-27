//! 带可见滚动条的滚动区域（ADR-8 滚动条部分）。
//!
//! 原生 `overflow_*_scroll` 只滚不画条：长列表、表单、预览一眼看不出还能往哪儿滚。
//! `scroll_area_y/x` 把原元素原样留作滚动容器（元素 id、焦点、测试查询都不变），
//! 外面套一层只负责占位的包装，在包装上叠一条组件库的滚动条。
//!
//! 与组件库 `overflow_y_scrollbar` 的区别：那个包装会把原元素改名成内部内容 id，
//! 测试按 id 查不到它；这里元素本身就是滚动视口，不改 id、不多套内容层，
//! 子元素的 flex 布局与原生 `overflow_y_scroll` 时完全一样。

use gpui_kit::component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarHandle};
use gpui_kit::{
    div, relative, AnyElement, App, Element, ElementId, InteractiveElement, Interactivity, IntoElement, Length, Overflow, ParentElement,
    PointRefinement, Refineable as _, RenderOnce, ScrollHandle, SizeRefinement, StatefulInteractiveElement, StyleRefinement, Styled, Window,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::TestSupportExt as _;

/// 一个带可见滚动条的滚动区域。由 [`ScrollAreaExt::scroll_area_y`] / [`ScrollAreaExt::scroll_area_x`] 构造。
///
/// 外层布局（尺寸、最小/最大尺寸、flex 伸缩、外边距、定位）在渲染时从原元素挪到包装上；
/// 原元素填满包装并在滚动轴上 `overflow: scroll`，内边距、边框、底色、子元素都留在原元素上。
#[derive(IntoElement)]
pub struct ScrollArea<E: StatefulInteractiveElement + Styled + ParentElement + Element> {
    element: E,
    axis: ScrollbarAxis,
    handle: Option<ScrollHandle>,
}

impl<E> ScrollArea<E>
where
    E: StatefulInteractiveElement + Styled + ParentElement + Element,
{
    fn new(element: E, axis: ScrollbarAxis) -> Self {
        Self { element, axis, handle: None }
    }

    /// 让滚动容器跟踪调用方自己的滚动句柄（虚拟化、滚到某行等需要读写偏移时）。
    /// 不给时按元素 id 在窗口状态里保存一个句柄，跨帧保持滚动位置。
    pub fn scroll_handle(mut self, handle: &ScrollHandle) -> Self {
        self.handle = Some(handle.clone());
        self
    }
}

/// 给任何带 id 的元素加 `scroll_area_y/x`：替代原生 `overflow_y_scroll/overflow_x_scroll`。
pub trait ScrollAreaExt: StatefulInteractiveElement + Styled + ParentElement + Element + Sized {
    /// 纵向滚动，右侧常驻可见滚动条。
    fn scroll_area_y(self) -> ScrollArea<Self> {
        ScrollArea::new(self, ScrollbarAxis::Vertical)
    }

    /// 横向滚动，底部常驻可见滚动条；鼠标滚轮的纵向增量也能推动它。
    /// 目前唯一的横向原生滚动是页签条（注明的例外），这里先供新横向区域使用并由测试覆盖。
    #[cfg_attr(not(test), allow(dead_code))]
    fn scroll_area_x(self) -> ScrollArea<Self> {
        ScrollArea::new(self, ScrollbarAxis::Horizontal)
    }

    /// 两个方向都能滚，右侧与底部各一条滚动条。
    fn scroll_area_xy(self) -> ScrollArea<Self> {
        ScrollArea::new(self, ScrollbarAxis::Both)
    }
}

impl<E: StatefulInteractiveElement + Styled + ParentElement + Element> ScrollAreaExt for E {}

impl<E> Styled for ScrollArea<E>
where
    E: StatefulInteractiveElement + Styled + ParentElement + Element,
{
    fn style(&mut self) -> &mut StyleRefinement {
        self.element.style()
    }
}

impl<E> ParentElement for ScrollArea<E>
where
    E: StatefulInteractiveElement + Styled + ParentElement + Element,
{
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.element.extend(elements)
    }
}

impl<E> InteractiveElement for ScrollArea<E>
where
    E: StatefulInteractiveElement + Styled + ParentElement + Element,
{
    fn interactivity(&mut self) -> &mut Interactivity {
        self.element.interactivity()
    }

    fn track_focus(mut self, focus: &gpui_kit::FocusHandle) -> Self {
        self.element = self.element.track_focus(focus);
        self
    }
}

impl<E> StatefulInteractiveElement for ScrollArea<E> where E: StatefulInteractiveElement + Styled + ParentElement + Element {}

/// 从原元素拆出外层布局：包装按它在父容器里占位，原元素改为填满包装。
///
/// 滚动轴上的 `overflow: hidden` 放在包装上：flex 子项只有 overflow 不是 visible 时才会
/// 把自动最小尺寸降到 0，否则内容会把包装撑开、把兄弟元素挤出去，而不是滚动。
///
/// 外投影也挪到包装上：包装的 `overflow: hidden` 会把子元素画出边界的投影裁掉，
/// 浮动菜单因此失去层次。包装同时拿一份圆角，投影形状与原元素一致；内投影画在原元素里面，留在原处。
pub(crate) fn split_outer_style(style: &mut StyleRefinement, axis: ScrollbarAxis) -> StyleRefinement {
    let (drop_shadows, inset_shadows) = match style.box_shadow.take() {
        Some(shadows) => {
            let (inset, drop): (Vec<_>, Vec<_>) = shadows.into_iter().partition(|shadow| shadow.inset);
            (Some(drop), (!inset.is_empty()).then_some(inset))
        }
        None => (None, None),
    };
    style.box_shadow = inset_shadows;
    let outer = StyleRefinement {
        box_shadow: drop_shadows,
        corner_radii: style.corner_radii.clone(),
        position: style.position.take(),
        inset: std::mem::take(&mut style.inset),
        size: std::mem::take(&mut style.size),
        min_size: std::mem::take(&mut style.min_size),
        max_size: std::mem::take(&mut style.max_size),
        margin: std::mem::take(&mut style.margin),
        flex_grow: style.flex_grow.take(),
        flex_shrink: style.flex_shrink.take(),
        flex_basis: style.flex_basis.take(),
        align_self: style.align_self.take(),
        overflow: PointRefinement {
            x: axis.has_horizontal().then_some(Overflow::Hidden),
            y: axis.has_vertical().then_some(Overflow::Hidden),
        },
        ..Default::default()
    };
    style.size = SizeRefinement { width: Some(Length::Definite(relative(1.))), height: Some(Length::Definite(relative(1.))) };
    // 视口必须能缩到包装大小：滚动容器的自动最小尺寸本就是 0，这里只保证可收缩。
    style.flex_shrink = Some(1.);
    style.min_size = SizeRefinement { width: Some(Length::Definite(px0())), height: Some(Length::Definite(px0())) };
    if axis.has_vertical() {
        style.overflow.y = Some(Overflow::Scroll);
    }
    if axis.has_horizontal() {
        style.overflow.x = Some(Overflow::Scroll);
    }
    outer
}

fn px0() -> gpui_kit::DefiniteLength {
    gpui_kit::px(0.).into()
}

impl<E> RenderOnce for ScrollArea<E>
where
    E: StatefulInteractiveElement + Styled + ParentElement + Element + 'static,
{
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = Element::id(&self.element).unwrap_or_else(|| ElementId::Name("scroll-area".into()));
        let handle = match self.handle.take() {
            Some(handle) => handle,
            None => window.use_keyed_state((id.clone(), "scroll-area-handle"), cx, |_, _| ScrollHandle::default()).read(cx).clone(),
        };
        let outer = split_outer_style(self.element.style(), self.axis);
        let axis = self.axis;
        // 不锁滚动轴：与原生 overflow_*_scroll 一样，横向区域仍可用普通鼠标滚轮推动。
        let viewport = self.element.track_scroll(&handle);
        let mut wrapper = div().relative().flex().map(|this| if axis == ScrollbarAxis::Horizontal { this.flex_row() } else { this.flex_col() });
        wrapper.style().refine(&outer);
        wrapper
            .child(viewport)
            .when(!window.is_inspector_picking(cx), |this| {
                this.child(
                    div()
                        .id((id.clone(), "scroll-area-bar"))
                        .test_support()
                        .absolute()
                        .inset_0()
                        .child(Scrollbar::new(&handle).id((id, "scrollbar")).axis(axis).viewport_from_layout()),
                )
            })
    }
}

/// 浮动滚动条拇指占视口右缘（下缘）往里 4–12px：内边距小的滚动区在这一侧补到这个宽度，
/// 末列文字与长行不被拇指压住（ADR-8）。
pub const SCROLLBAR_GUTTER: f32 = 12.;

/// 给已有滚动句柄的虚拟列表（`uniform_list` 等）叠一条可见滚动条：
/// 放进与列表同大小、`relative` 的父容器里，绝对定位铺满，只在条所在的边缘接收指针。
/// 叠层本身带 `id`（测试可按它找到），里面的条为 `(id, "scrollbar")`。
pub fn scrollbar_overlay<H: ScrollbarHandle + Clone>(id: impl Into<ElementId>, handle: &H, axis: ScrollbarAxis) -> impl IntoElement {
    let id = id.into();
    div().id(id.clone()).test_support().absolute().inset_0().child(Scrollbar::new(handle).id((id, "scrollbar")).axis(axis).viewport_from_layout())
}

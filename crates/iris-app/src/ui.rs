//! Colours and the few controls every view shares.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    anchored, deferred, div, point, prelude::*, pulsating_between, px, rgb, rgba, svg,
    AccessibleAction, Anchor, Animation, AnimationExt, App, ClickEvent, Context, Div, ElementId,
    FocusHandle, FontWeight, KeyDownEvent, Role, SharedString, Stateful, Svg, Window,
};

use crate::icons;

pub mod theme {
    pub const BACKGROUND: u32 = 0x0B0D12;
    pub const SURFACE: u32 = 0x12151E;
    pub const RAISED: u32 = 0x181C27;
    /// What is [`RAISED`], under the pointer.
    pub const RAISED_HOVER: u32 = 0x1F2433;
    pub const BORDER: u32 = 0x242A3A;
    /// For edges and tracks that must stand out from [`BORDER`].
    pub const BORDER_STRONG: u32 = 0x3A4258;
    pub const TEXT: u32 = 0xF3F5FA;
    pub const MUTED: u32 = 0x9AA4BA;
    pub const FAINT: u32 = 0x6E7891;
    pub const ACCENT: u32 = 0x7C5CFC;
    pub const ACCENT_BRIGHT: u32 = 0x957BFF;
    pub const ONLINE: u32 = 0x22C55E;
    pub const WARNING: u32 = 0xF59E0B;
    pub const DANGER: u32 = 0xEF4444;
    /// With alpha, for what floats over the remote picture.
    pub const GLASS: u32 = 0x10131BE6;
    pub const GLASS_BORDER: u32 = 0xFFFFFF18;
}

/// For what is compared or copied letter by letter.
pub const MONOSPACE: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else {
    "Consolas"
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    /// A toggle that is on.
    On,
    Warning,
    Danger,
}

impl ButtonKind {
    /// Background, background under the pointer, border and text.
    fn colors(self) -> (u32, u32, u32, u32) {
        match self {
            Self::Primary => (theme::ACCENT, theme::ACCENT_BRIGHT, theme::ACCENT, 0xFFFFFF),
            Self::Secondary => (
                theme::RAISED,
                theme::RAISED_HOVER,
                theme::BORDER,
                theme::TEXT,
            ),
            Self::On => (0x2A2450, 0x352D66, theme::ACCENT, 0xD6CCFF),
            Self::Warning => (theme::WARNING, 0xFBBF24, theme::WARNING, theme::BACKGROUND),
            Self::Danger => (0x33191E, 0x4A2026, 0x6B2A31, 0xFCA5A5),
        }
    }
}

/// Fills a window and sets its text style.
pub fn window_frame() -> Div {
    text_style(div()).size_full().bg(rgb(theme::BACKGROUND))
}

fn text_style(div: Div) -> Div {
    div.text_color(rgb(theme::TEXT))
        .text_size(px(14.))
        .font_family(if cfg!(target_os = "macos") {
            ".SystemUIFont"
        } else {
            "Segoe UI"
        })
}

/// Moves the focus with Tab and Shift+Tab.
pub fn navigate_focus(event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
    if event.keystroke.key != "tab" {
        return;
    }
    if event.keystroke.modifiers.shift {
        window.focus_prev(cx);
    } else {
        window.focus_next(cx);
    }
    cx.stop_propagation();
}

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        text_style(div())
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::RAISED))
            .shadow_md()
            .text_size(px(12.))
            .child(self.0.clone())
    }
}

pub fn with_tooltip(element: Stateful<Div>, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    element.tooltip(move |_, cx| cx.new(|_| Tooltip(text.clone())).into())
}

/// `path` is one of [`crate::icons`].
pub fn icon(path: &'static str, size: f32, color: u32) -> Svg {
    svg()
        .path(path)
        .flex_none()
        .size(px(size))
        .text_color(rgb(color))
}

/// A button for the session toolbar, named by its tooltip. It grows with children added to it.
pub fn icon_button(
    id: impl Into<ElementId>,
    path: &'static str,
    name: impl Into<SharedString>,
    kind: ButtonKind,
) -> Stateful<Div> {
    let (id, name) = (id.into(), name.into());
    let opaque = |color: u32| rgba((color << 8) | 0xFF);
    let clear = rgba(0);
    let (background, hover, border, text) = match kind {
        ButtonKind::Secondary => (clear, rgba(0xFFFFFF18), clear, theme::TEXT),
        ButtonKind::Danger => (clear, rgba(0xEF444440), clear, 0xFCA5A5),
        _ => {
            let (background, hover, border, text) = kind.colors();
            (opaque(background), opaque(hover), opaque(border), text)
        }
    };
    let selector = id.to_string();
    let button = div()
        .id(id)
        .debug_selector(|| selector)
        .role(Role::Button)
        .aria_label(name.clone())
        .tab_index(0)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1()
        .h(px(28.))
        .min_w(px(28.))
        .px(px(5.))
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(background)
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(text))
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .active(|style| style.opacity(0.8))
        .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
        .child(icon(path, 16., text));
    with_tooltip(button, name)
}

/// Callers of a disabled button must not attach a click handler.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    enabled: bool,
) -> Stateful<Div> {
    let label = label.into();
    let (background, hover, border, text) = kind.colors();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(32.))
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(background))
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(text))
        .whitespace_nowrap()
        .child(label)
        .map(|button| {
            if enabled {
                button
                    .tab_index(0)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(hover)))
                    .active(|style| style.opacity(0.8))
                    .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
            } else {
                button.opacity(0.45)
            }
        })
}

pub fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .rounded_lg()
        .border_1()
        .border_color(rgb(theme::BORDER))
        .bg(rgb(theme::SURFACE))
}

/// One line in a card's list.
pub fn row(first: bool) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .when(!first, |row| {
            row.border_t_1().border_color(rgb(theme::BORDER))
        })
}

/// A line in a card's list that names what is added to it.
pub fn setting(first: bool, label: &'static str, detail: Option<&'static str>) -> Div {
    row(first).min_h(px(54.)).child(
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_0p5()
            .child(div().text_size(px(15.)).child(label))
            .children(detail.map(muted)),
    )
}

/// A setting in a card's list. The whole line turns it on and off.
/// As with [`button`], a disabled one must not get a click handler.
pub fn switch_row(
    id: impl Into<ElementId>,
    first: bool,
    label: &'static str,
    detail: Option<&'static str>,
    on: bool,
    enabled: bool,
) -> Stateful<Div> {
    setting(first, label, detail)
        .id(id)
        .role(Role::Switch)
        .aria_label(label)
        .aria_toggled(on.into())
        .when_some(detail, |row, detail| row.aria_description(detail))
        .map(|row| {
            if enabled {
                row.tab_index(0)
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::RAISED)))
                    .focus_visible(|style| style.bg(rgb(theme::RAISED)))
            } else {
                row.opacity(0.45)
            }
        })
        .child(switch(on))
}

/// Shows whether the row that it is in is on.
pub fn switch(on: bool) -> Div {
    let track = if on {
        theme::ACCENT
    } else {
        theme::BORDER_STRONG
    };
    div()
        .flex()
        .flex_none()
        .when(on, |track| track.justify_end())
        .w(px(34.))
        .h(px(20.))
        .p(px(3.))
        .rounded_full()
        .bg(rgb(track))
        .child(div().size(px(14.)).rounded_full().bg(rgb(theme::TEXT)))
}

/// What scrolls next to the sidebar. `header` holds its [`page_title`].
pub fn page(id: &'static str, header: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .px(px(PAGE_PADDING))
        .py_6()
        .flex()
        .flex_col()
        .gap_5()
        .child(header)
}

/// On each side of a [`page`].
pub const PAGE_PADDING: f32 = 32.;

pub fn page_title(title: &'static str) -> Div {
    div()
        .flex_none()
        .text_size(px(24.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title)
}

/// Keeps the ends of a page's lines close enough to read them together.
pub fn column() -> Div {
    div()
        .flex()
        .flex_none()
        .flex_col()
        .gap_6()
        .w_full()
        .max_w(px(760.))
}

pub fn section(title: &'static str) -> Div {
    div().flex().flex_none().flex_col().gap_3().child(
        div()
            .text_size(px(15.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(title),
    )
}

/// Name above a quieter detail line, taking the free width.
pub fn title_and_detail(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .truncate()
                .text_size(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .child(title.into()),
        )
        .child(muted(detail).truncate())
}

pub fn muted(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .text_color(rgb(theme::MUTED))
        .child(text.into())
}

pub fn empty(text: &'static str) -> Div {
    card().px_4().py_5().child(muted(text))
}

/// Fills the place of a picture that is not there. `path` is an icon, or `None` while Iris is
/// at work. `ids` are to be compared with those that another device shows.
pub fn status(
    path: Option<&'static str>,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    ids: Vec<(SharedString, String)>,
) -> Div {
    let mark = match path {
        Some(path) => icon(path, 40., theme::BORDER_STRONG).into_any_element(),
        None => div()
            .size(px(40.))
            .rounded_full()
            .border(px(8.))
            .border_color(rgb(theme::ACCENT))
            .with_animation(
                "working",
                Animation::new(Duration::from_millis(1400))
                    .repeat()
                    .with_easing(pulsating_between(0.35, 1.)),
                |ring, opacity| ring.opacity(opacity),
            )
            .into_any_element(),
    };
    let rows = ids.into_iter().enumerate().map(|(index, (name, id))| {
        row(index == 0)
            .gap_6()
            .child(muted(name).flex_1().min_w_0().truncate())
            .child(
                div()
                    .flex_none()
                    .font_family(MONOSPACE)
                    .text_size(px(18.))
                    .child(id),
            )
    });
    let rows: Vec<_> = rows.collect();
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .p_4()
        .child(mark)
        .child(
            div()
                .mt_4()
                .text_size(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_center()
                .child(title.into()),
        )
        .child(muted(detail).max_w(px(520.)).text_center())
        .when(!rows.is_empty(), |status| {
            status.child(card().mt_4().min_w(px(380.)).children(rows))
        })
}

pub fn badge(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .bg(rgb(theme::RAISED))
        .text_size(px(11.))
        .text_color(rgb(theme::MUTED))
        .child(text.into())
}

pub fn dot(color: u32) -> Div {
    div().flex_none().size(px(8.)).rounded_full().bg(rgb(color))
}

pub fn notice(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .flex_none()
        .px_4()
        .py_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(color))
        .bg(rgb(theme::SURFACE))
        .text_size(px(13.))
        .child(text.into())
}

/// The frame around [`segment`]s.
pub fn segments() -> Div {
    div()
        .flex()
        .flex_none()
        .gap_1()
        .p(px(3.))
        .rounded_lg()
        .border_1()
        .border_color(rgb(theme::BORDER))
        .bg(rgb(theme::SURFACE))
}

/// One of a few choices next to each other. Callers set its role.
pub fn segment(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    count: Option<usize>,
    selected: bool,
) -> Stateful<Div> {
    let (id, label) = (id.into(), label.into());
    let selector = id.to_string();
    let (background, text) = if selected {
        (theme::BORDER, theme::TEXT)
    } else {
        (theme::SURFACE, theme::MUTED)
    };
    div()
        .id(id)
        .debug_selector(|| selector)
        .aria_label(label.clone())
        .tab_index(0)
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .h(px(30.))
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(background))
        .bg(rgb(background))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(text))
        .cursor_pointer()
        .hover(|style| style.text_color(rgb(theme::TEXT)))
        .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
        .child(label)
        .children(count.map(|count| {
            div()
                .text_size(px(13.))
                .text_color(rgb(theme::MUTED))
                .child(count.to_string())
        }))
}

type OnClick = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

pub struct MenuItem {
    id: ElementId,
    label: SharedString,
    danger: bool,
    on_click: OnClick,
}

impl MenuItem {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            danger: false,
            on_click: Rc::new(on_click),
        }
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

struct MenuState {
    open: bool,
    trigger: FocusHandle,
    /// One for each item.
    items: Vec<FocusHandle>,
}

/// A button with three dots that opens a menu about `subject`. `id` must stand for the same
/// thing, not for its place in a list that may change while the menu is open.
pub fn overflow_menu(
    id: impl Into<ElementId>,
    subject: &str,
    items: Vec<MenuItem>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let id = id.into();
    let state = window.use_keyed_state(id.clone(), cx, |_, cx| MenuState {
        open: false,
        trigger: cx.focus_handle(),
        items: Vec::new(),
    });
    let (open, trigger, handles) = state.update(cx, |state, cx| {
        state.items.resize_with(items.len(), || cx.focus_handle());
        (state.open, state.trigger.clone(), state.items.clone())
    });
    let set_open = {
        let (trigger, first) = (trigger.clone(), handles.first().cloned());
        Rc::new(move |open: bool, window: &mut Window, cx: &mut App| {
            state.update(cx, |state, cx| {
                state.open = open;
                cx.notify();
            });
            let focused = first.as_ref().filter(|_| open).unwrap_or(&trigger);
            focused.focus(window, cx);
            // What is behind the menu or around its button may take clicks too.
            cx.stop_propagation();
        })
    };
    let button = icon_button(
        id,
        icons::MORE,
        format!("Options for {subject}"),
        ButtonKind::Secondary,
    )
    .track_focus(&trigger)
    .aria_expanded(open)
    // A screen reader has no other actions for what can expand.
    .on_a11y_action(AccessibleAction::Expand, {
        let set_open = set_open.clone();
        move |_, window, cx| set_open(true, window, cx)
    })
    .on_a11y_action(AccessibleAction::Collapse, {
        let set_open = set_open.clone();
        move |_, window, cx| set_open(false, window, cx)
    })
    .on_click({
        let set_open = set_open.clone();
        move |_, window, cx| set_open(true, window, cx)
    });
    let wrapper = div().relative().flex_none().child(button);
    if !open {
        return wrapper;
    }

    let on_key = {
        let choices = handles.clone();
        let set_open = set_open.clone();
        move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
            let count = choices.len();
            let current = choices.iter().position(|choice| choice.is_focused(window));
            let next = match event.keystroke.key.as_str() {
                "escape" => return set_open(false, window, cx),
                "tab" if event.keystroke.modifiers.shift => current.map_or(0, |i| i + count - 1),
                "up" => current.map_or(0, |i| i + count - 1),
                "down" | "tab" => current.map_or(0, |i| i + 1),
                "home" => 0,
                "end" => count.saturating_sub(1),
                _ => return,
            };
            if let Some(choice) = choices.get(next % count.max(1)) {
                choice.focus(window, cx);
            }
            cx.stop_propagation();
        }
    };
    let rows = items.into_iter().zip(handles).map({
        let set_open = set_open.clone();
        move |(item, handle)| {
            let (text, hover) = if item.danger {
                (0xFCA5A5, 0x33191E)
            } else {
                (theme::TEXT, theme::BORDER)
            };
            let selector = item.id.to_string();
            let row = div()
                .id(item.id)
                .debug_selector(|| selector)
                .role(Role::MenuItem)
                .aria_label(item.label.clone())
                .flex()
                .flex_none()
                .items_center()
                .h(px(34.))
                .px_3()
                .rounded_md()
                .text_color(rgb(text))
                .whitespace_nowrap()
                .child(div().truncate().child(item.label));
            let on_click = item.on_click;
            let set_open = set_open.clone();
            row.track_focus(&handle)
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(hover)))
                .focus_visible(move |style| style.bg(rgb(hover)))
                .on_click(move |event, window, cx| {
                    // First, because the item may move the focus.
                    set_open(false, window, cx);
                    on_click(event, window, cx);
                })
        }
    });
    let popover = div()
        .id("menu")
        .debug_selector(|| "menu".into())
        .role(Role::Menu)
        .occlude()
        .flex()
        .flex_col()
        .min_w(px(184.))
        .max_w(px(320.))
        .p(px(5.))
        .rounded_lg()
        .border_1()
        .border_color(rgb(theme::BORDER_STRONG))
        .bg(rgb(theme::RAISED))
        .shadow_lg()
        .text_size(px(14.))
        .font_weight(FontWeight::NORMAL)
        .children(rows);
    // Takes the click that closes the menu, so that it does not also connect to a device.
    let backdrop = div()
        .id("menu-backdrop")
        .size_full()
        .occlude()
        .on_any_mouse_down(move |_, window, cx| set_open(false, window, cx));
    let backdrop = div()
        .w(window.viewport_size().width)
        .h(window.viewport_size().height)
        .child(backdrop);
    wrapper
        .on_key_down(on_key)
        .child(deferred(anchored().position(point(px(0.), px(0.))).child(backdrop)).priority(1))
        .child(
            div()
                .absolute()
                .top(px(36.))
                .right_0()
                .child(deferred(anchored().anchor(Anchor::TopRight).child(popover)).priority(2)),
        )
}

/// A notice floating over the session, with a button that takes it away.
pub fn banner(
    dismiss_id: &'static str,
    text: impl Into<SharedString>,
    color: u32,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    notice(text, color)
        .occlude()
        .flex()
        .items_center()
        .gap_3()
        .child(button(dismiss_id, "Dismiss", ButtonKind::Secondary, true).on_click(on_dismiss))
}

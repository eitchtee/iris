//! Colours and the few controls every view shares.

use gpui::{
    div, prelude::*, px, rgb, rgba, svg, App, ClickEvent, Context, Div, ElementId, FontWeight,
    KeyDownEvent, Role, SharedString, Stateful, Svg, Window,
};

pub mod theme {
    pub const BACKGROUND: u32 = 0x0D0F14;
    pub const SURFACE: u32 = 0x151922;
    pub const RAISED: u32 = 0x1C212E;
    pub const BORDER: u32 = 0x262D3D;
    pub const TEXT: u32 = 0xE6E9F0;
    pub const MUTED: u32 = 0x98A1B5;
    pub const FAINT: u32 = 0x6F7990;
    pub const ACCENT: u32 = 0x7C5CFC;
    pub const ACCENT_BRIGHT: u32 = 0x957BFF;
    pub const ONLINE: u32 = 0x22C55E;
    pub const WARNING: u32 = 0xF59E0B;
    pub const DANGER: u32 = 0xEF4444;
    /// With alpha, for what floats over the remote picture.
    pub const GLASS: u32 = 0x10131BE6;
    pub const GLASS_BORDER: u32 = 0xFFFFFF18;
}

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
            Self::Secondary => (theme::RAISED, theme::BORDER, theme::BORDER, theme::TEXT),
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

/// A setting in a card's list. The whole line turns it on and off.
pub fn switch_row(
    id: impl Into<ElementId>,
    first: bool,
    label: &'static str,
    on: bool,
) -> Stateful<Div> {
    let track = if on { theme::ACCENT } else { theme::BORDER };
    row(first)
        .id(id)
        .role(Role::Switch)
        .aria_label(label)
        .aria_toggled(on.into())
        .tab_index(0)
        .cursor_pointer()
        .hover(|style| style.bg(rgb(theme::RAISED)))
        .focus_visible(|style| style.bg(rgb(theme::RAISED)))
        .child(div().flex_1().child(label))
        .child(
            div()
                .flex()
                .flex_none()
                .when(on, |track| track.justify_end())
                .w(px(34.))
                .h(px(20.))
                .p(px(3.))
                .rounded_full()
                .bg(rgb(track))
                .child(div().size(px(14.)).rounded_full().bg(rgb(theme::TEXT))),
        )
}

pub fn page(title: &'static str) -> Stateful<Div> {
    div()
        .id(title)
        .size_full()
        .overflow_y_scroll()
        .px_8()
        .py_6()
        .flex()
        .flex_col()
        .gap_6()
        .child(
            div()
                .text_size(px(22.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
}

pub fn section(title: &'static str) -> Div {
    div().flex().flex_none().flex_col().gap_2().child(
        div()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme::MUTED))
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
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(title.into()),
        )
        .child(muted(detail).truncate())
}

pub fn muted(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .text_color(rgb(theme::MUTED))
        .child(text.into())
}

pub fn empty(text: &'static str) -> Div {
    card().px_4().py_5().child(muted(text))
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

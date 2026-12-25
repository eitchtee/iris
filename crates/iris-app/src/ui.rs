//! Colours and the few controls every view shares.

use gpui::{
    div, prelude::*, px, rgb, App, ClickEvent, Div, ElementId, FontWeight, Role, SharedString,
    Stateful, Window,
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    /// A toggle that is on.
    On,
    Danger,
}

/// Callers of a disabled button must not attach a click handler.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    enabled: bool,
) -> Stateful<Div> {
    let label = label.into();
    let (background, hover, border, text) = match kind {
        ButtonKind::Primary => (theme::ACCENT, theme::ACCENT_BRIGHT, theme::ACCENT, 0xFFFFFF),
        ButtonKind::Secondary => (theme::RAISED, theme::BORDER, theme::BORDER, theme::TEXT),
        ButtonKind::On => (0x2A2450, 0x352D66, theme::ACCENT, 0xD6CCFF),
        ButtonKind::Danger => (0x33191E, 0x4A2026, 0x6B2A31, 0xFCA5A5),
    };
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

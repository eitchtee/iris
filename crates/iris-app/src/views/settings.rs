//! Settings of the session toolbar. Open sessions follow them at once.

use gpui::{div, prelude::*, px, rgb, Context, Div, Entity, Role, Stateful, Subscription, Window};

use crate::toolbar_prefs::{CollapsedItems, ToolbarEdge, ToolbarPrefs, ToolbarPrefsStore, CENTER};
use crate::ui::{self, button, card, notice, row, theme, ButtonKind};

const EDGES: [(&str, ToolbarEdge); 4] = [
    ("Top", ToolbarEdge::Top),
    ("Bottom", ToolbarEdge::Bottom),
    ("Left", ToolbarEdge::Left),
    ("Right", ToolbarEdge::Right),
];

type Item = fn(&mut CollapsedItems) -> &mut bool;

const ITEMS: [(&str, Item); 4] = [
    ("Monitor switchers (1, 2, 3…)", |items| {
        &mut items.monitors
    }),
    ("FPS & latency readout", |items| &mut items.stats),
    ("Capture / Lock status badge", |items| {
        &mut items.capture_status
    }),
    ("Quick disconnect button", |items| &mut items.disconnect),
];

pub struct SettingsView {
    toolbar: Entity<ToolbarPrefsStore>,
    error: Option<String>,
    _subscription: Subscription,
}

impl SettingsView {
    pub fn new(toolbar: Entity<ToolbarPrefsStore>, cx: &mut Context<Self>) -> Self {
        Self {
            // Dragging the toolbar in a session changes them too.
            _subscription: cx.observe(&toolbar, |_, _, cx| cx.notify()),
            toolbar,
            error: None,
        }
    }

    fn change(&mut self, change: impl FnOnce(&mut ToolbarPrefs), cx: &mut Context<Self>) {
        let saved = self.toolbar.update(cx, |toolbar, cx| {
            let mut prefs = toolbar.prefs();
            change(&mut prefs);
            toolbar.save(prefs, cx)
        });
        self.error = saved
            .err()
            .map(|error| format!("Could not save settings: {error}"));
        cx.notify();
    }

    fn position(&self, prefs: ToolbarPrefs, cx: &mut Context<Self>) -> Div {
        let edges = EDGES.map(|(label, edge)| {
            let selected = prefs.edge == edge;
            let kind = if selected {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            };
            button(label, label, kind, true)
                .debug_selector(|| format!("edge-{label}"))
                .role(Role::RadioButton)
                .aria_toggled(selected.into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|prefs| prefs.edge = edge, cx);
                }))
        });
        let off_center = prefs.position != CENTER;
        card().child(
            row(true)
                .child(
                    div()
                        .id("border")
                        .role(Role::RadioGroup)
                        .aria_label("Border")
                        .flex()
                        .gap_1()
                        .children(edges),
                )
                .child(div().flex_1())
                .child(
                    button(
                        "center",
                        "Reset position to center",
                        ButtonKind::Secondary,
                        off_center,
                    )
                    .debug_selector(|| "center".into())
                    .when(off_center, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            this.change(|prefs| prefs.position = CENTER, cx);
                        }))
                    }),
                ),
        )
    }

    fn items(&self, prefs: ToolbarPrefs, cx: &mut Context<Self>) -> Div {
        let mut items = prefs.collapsed_items;
        let rows = ITEMS.into_iter().enumerate().map(|(index, (label, item))| {
            let on = *item(&mut items);
            switch_row(index, label, on).on_click(cx.listener(move |this, _, _, cx| {
                this.change(|prefs| *item(&mut prefs.collapsed_items) = !on, cx);
            }))
        });
        card().children(rows)
    }
}

fn switch_row(index: usize, label: &'static str, on: bool) -> Stateful<Div> {
    let track = if on { theme::ACCENT } else { theme::BORDER };
    row(index == 0)
        .id(("item", index))
        .debug_selector(|| format!("item-{index}"))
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

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prefs = self.toolbar.read(cx).prefs();
        let position = self.position(prefs, cx);
        let items = self.items(prefs, cx);
        ui::page("Settings")
            .children(self.error.clone().map(|error| notice(error, theme::DANGER)))
            .child(
                ui::section("Session toolbar position")
                    .child(position)
                    .child(ui::muted(
                        "You can also drag the toolbar by its grip to any border of a session.",
                    )),
            )
            .child(
                ui::section("Collapsed toolbar mini-items")
                    .child(items)
                    .child(ui::muted(
                        "When all items are turned off, the collapsed bar shrinks to a minimal \
                         handle bar.",
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;

    #[gpui::test]
    fn every_control_is_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let (_view, cx) = cx.add_window_view(|_, cx| SettingsView::new(toolbar.clone(), cx));
        // As a drag leaves it.
        let dragged = ToolbarPrefs {
            position: 0.2,
            ..Default::default()
        };
        toolbar.update(cx, |toolbar, cx| toolbar.save(dragged, cx).unwrap());
        let click = |selector: &'static str, cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            ToolbarPrefsStore::load(dir.path()).prefs()
        };

        assert_eq!(
            click("edge-Left", cx),
            ToolbarPrefs {
                edge: ToolbarEdge::Left,
                ..dragged
            }
        );
        assert_eq!(click("center", cx).position, CENTER);

        let on = |items: CollapsedItems| {
            [
                items.monitors,
                items.stats,
                items.capture_status,
                items.disconnect,
            ]
        };
        for (item, expected) in [
            ("item-0", [false, true, true, false]),
            ("item-1", [false, false, true, false]),
            ("item-2", [false, false, false, false]),
            ("item-3", [false, false, false, true]),
            ("item-0", [true, false, false, true]),
        ] {
            assert_eq!(on(click(item, cx).collapsed_items), expected);
        }
    }
}

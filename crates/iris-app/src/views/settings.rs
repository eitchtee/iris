//! Settings of the app and of the session toolbar. Open sessions follow them at once.

use std::io;

use gpui::{
    div, prelude::*, px, rgb, Context, Div, ElementId, Entity, Role, Stateful, Subscription, Window,
};

use crate::state::Store;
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
    store: Store,
    close_to_tray: bool,
    toolbar: Entity<ToolbarPrefsStore>,
    error: Option<String>,
    _subscription: Subscription,
}

impl SettingsView {
    pub fn new(store: Store, toolbar: Entity<ToolbarPrefsStore>, cx: &mut Context<Self>) -> Self {
        Self {
            // The host page reports a file that cannot be read.
            close_to_tray: store.load_config().unwrap_or_default().close_to_tray,
            store,
            // Dragging the toolbar in a session changes them too.
            _subscription: cx.observe(&toolbar, |_, _, cx| cx.notify()),
            toolbar,
            error: None,
        }
    }

    pub fn close_to_tray(&self) -> bool {
        self.close_to_tray
    }

    fn toggle_close_to_tray(&mut self, cx: &mut Context<Self>) {
        let on = !self.close_to_tray;
        // Stays in use even if it cannot be saved, as the toolbar's settings do.
        self.close_to_tray = on;
        let saved = self.store.update_config(|config| config.close_to_tray = on);
        self.show_result(saved, cx);
    }

    fn show_result(&mut self, saved: io::Result<()>, cx: &mut Context<Self>) {
        self.error = saved
            .err()
            .map(|error| format!("Could not save settings: {error}"));
        cx.notify();
    }

    fn change(&mut self, change: impl FnOnce(&mut ToolbarPrefs), cx: &mut Context<Self>) {
        let saved = self.toolbar.update(cx, |toolbar, cx| {
            let mut prefs = toolbar.prefs();
            change(&mut prefs);
            toolbar.save(prefs, cx)
        });
        self.show_result(saved, cx);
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
            switch_row(("item", index), index == 0, label, on)
                .debug_selector(|| format!("item-{index}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|prefs| *item(&mut prefs.collapsed_items) = !on, cx);
                }))
        });
        card().children(rows)
    }
}

fn switch_row(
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

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prefs = self.toolbar.read(cx).prefs();
        let position = self.position(prefs, cx);
        let items = self.items(prefs, cx);
        let tray = switch_row(
            "close-to-tray",
            true,
            "Close to system tray",
            self.close_to_tray,
        )
        .debug_selector(|| "close-to-tray".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_close_to_tray(cx)));
        ui::page("Settings")
            .children(self.error.clone().map(|error| notice(error, theme::DANGER)))
            .child(
                ui::section("Main window")
                    .child(card().child(tray))
                    .child(ui::muted(
                        "Closing the window keeps Iris running, and sharing if that is on. Quit \
                         from the tray icon.",
                    )),
            )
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
    use crate::state::AppConfig;

    #[gpui::test]
    fn every_control_is_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let store = Store::at(dir.path().into());
        store
            .update_config(|config| config.host_port = 9000)
            .unwrap();
        let views = store.clone();
        let (_view, cx) = cx.add_window_view(|_, cx| SettingsView::new(views, toolbar.clone(), cx));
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

        for close_to_tray in [false, true] {
            click("close-to-tray", cx);
            let expected = AppConfig {
                host_port: 9000,
                close_to_tray,
                ..Default::default()
            };
            assert_eq!(store.load_config().unwrap(), expected);
        }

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

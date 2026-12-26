//! Settings of the app and of the session toolbar. Open sessions follow them at once.

use std::io;

use gpui::{div, prelude::*, Context, Div, Entity, EventEmitter, Role, Subscription, Window};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::autostart;
use crate::state::Store;
use crate::toolbar_prefs::{CollapsedItems, ToolbarEdge, ToolbarPrefs, ToolbarPrefsStore, CENTER};
use crate::ui::{self, button, card, notice, row, switch_row, theme, ButtonKind};
use crate::updater::{self, Launch, Update};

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

/// The update is in place. Iris has to quit, and then start this.
pub struct UpdateReady(pub Launch);

impl EventEmitter<UpdateReady> for SettingsView {}

pub struct SettingsView {
    store: Store,
    close_to_tray: bool,
    start_on_login: bool,
    /// `autostart::set_enabled`, except in tests.
    set_autostart: fn(bool) -> Result<(), String>,
    check_for_updates: bool,
    update: Option<Update>,
    /// How the last check or installation went.
    update_status: Option<String>,
    /// Whether a check or an installation is running.
    updating: bool,
    runtime: Handle,
    toolbar: Entity<ToolbarPrefsStore>,
    error: Option<String>,
    _subscription: Subscription,
}

impl SettingsView {
    pub fn new(
        store: Store,
        toolbar: Entity<ToolbarPrefsStore>,
        runtime: Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        // The host page reports a file that cannot be read.
        let config = store.load_config().unwrap_or_default();
        Self {
            close_to_tray: config.close_to_tray,
            start_on_login: config.start_on_login,
            set_autostart: autostart::set_enabled,
            check_for_updates: config.check_for_updates,
            update: None,
            update_status: None,
            updating: false,
            runtime,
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

    pub fn update(&self) -> Option<&Update> {
        self.update.as_ref()
    }

    pub fn check_on_launch(&mut self, cx: &mut Context<Self>) {
        if self.check_for_updates {
            self.check(false, cx);
        }
    }

    /// `asked` if the user wants to know how it went.
    fn check(&mut self, asked: bool, cx: &mut Context<Self>) {
        if self.updating {
            return;
        }
        self.updating = true;
        self.update_status = asked.then(|| "Checking for updates…".into());
        cx.notify();
        let check = self.runtime.spawn(updater::check());
        cx.spawn(async move |this, cx| {
            let found = check.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = this.update(cx, |this, cx| this.checked(found, asked, cx));
        })
        .detach();
    }

    pub(crate) fn checked(
        &mut self,
        found: Result<Option<Update>, String>,
        asked: bool,
        cx: &mut Context<Self>,
    ) {
        self.updating = false;
        let status = match found {
            Ok(update) => {
                self.update = update;
                match &self.update {
                    Some(update) => format!("v{} is available", update.version()),
                    None => format!("You're up to date (v{})", updater::CURRENT),
                }
            }
            Err(error) => error,
        };
        self.update_status = (asked || self.update.is_some()).then_some(status);
        cx.notify();
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        let Some(update) = self.update.clone().filter(|_| !self.updating) else {
            return;
        };
        self.updating = true;
        self.update_status = Some("Downloading…".into());
        cx.notify();
        let (progress, mut downloaded) = mpsc::unbounded_channel();
        let install = self.runtime.spawn(updater::install(update, move |percent| {
            let _ = progress.send(percent);
        }));
        cx.spawn(async move |this, cx| {
            while let Some(percent) = downloaded.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.update_status = Some(match percent {
                        100 => "Installing…".into(),
                        percent => format!("Downloading… {percent}%"),
                    });
                    cx.notify();
                });
            }
            let installed = install.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = this.update(cx, |this, cx| {
                match installed {
                    // Nothing else may start until Iris has quit.
                    Ok(launch) => cx.emit(UpdateReady(launch)),
                    Err(error) => {
                        this.updating = false;
                        this.update_status = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_check_for_updates(&mut self, cx: &mut Context<Self>) {
        let on = !self.check_for_updates;
        self.check_for_updates = on;
        let saved = self
            .store
            .update_config(|config| config.check_for_updates = on);
        self.show_result(saved, cx);
    }

    fn toggle_close_to_tray(&mut self, cx: &mut Context<Self>) {
        let on = !self.close_to_tray;
        // Stays in use even if it cannot be saved, as the toolbar's settings do.
        self.close_to_tray = on;
        let saved = self.store.update_config(|config| config.close_to_tray = on);
        self.show_result(saved, cx);
    }

    fn toggle_start_on_login(&mut self, cx: &mut Context<Self>) {
        let on = !self.start_on_login;
        if let Err(error) = (self.set_autostart)(on) {
            self.error = Some(format!("Could not change Start on login: {error}"));
            cx.notify();
            return;
        }
        let saved = self
            .store
            .update_config(|config| config.start_on_login = on);
        if saved.is_ok() {
            self.start_on_login = on;
        } else {
            // The system must not do what the settings do not show.
            let _ = (self.set_autostart)(!on);
        }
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

    fn updates(&self, cx: &mut Context<Self>) -> Div {
        let idle = !self.updating;
        let automatic = switch_row(
            "check-for-updates",
            true,
            "Check for updates automatically",
            self.check_for_updates,
        )
        .debug_selector(|| "check-for-updates".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_check_for_updates(cx)));
        let status = self.update_status.clone();
        let version = div()
            .flex_1()
            .min_w_0()
            .child(format!("Iris v{}", updater::CURRENT))
            .children(status.map(ui::muted));
        let check = button(
            "check-now",
            "Check for updates",
            ButtonKind::Secondary,
            idle,
        )
        .when(idle, |button| {
            button.on_click(cx.listener(|this, _, _, cx| this.check(true, cx)))
        });
        let install = self.update.as_ref().map(|update| {
            let label = format!("Download & Install v{}", update.version());
            button("install-update", label, ButtonKind::Primary, idle)
                .debug_selector(|| "install-update".into())
                .when(idle, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.install(cx)))
                })
        });
        card()
            .child(automatic)
            .child(row(false).child(version).child(check).children(install))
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

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prefs = self.toolbar.read(cx).prefs();
        let position = self.position(prefs, cx);
        let items = self.items(prefs, cx);
        let updates = self.updates(cx);
        let tray = switch_row(
            "close-to-tray",
            true,
            "Close to system tray",
            self.close_to_tray,
        )
        .debug_selector(|| "close-to-tray".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_close_to_tray(cx)));
        let login = switch_row(
            "start-on-login",
            false,
            "Start on login",
            self.start_on_login,
        )
        .debug_selector(|| "start-on-login".into())
        .flex_wrap()
        .gap_y_1()
        // As wide as the row, so that it gets a line of its own.
        .child(ui::muted("Launch Iris in the background when you sign in").w_full())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_start_on_login(cx)));
        ui::page("Settings")
            .children(self.error.clone().map(|error| notice(error, theme::DANGER)))
            .child(
                ui::section("Main window")
                    .child(card().child(tray).child(login))
                    .child(ui::muted(
                        "Closing the window keeps Iris running, and sharing if that is on. Quit \
                         from the tray icon.",
                    )),
            )
            .child(ui::section("Updates").child(updates))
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
    fn start_on_login_is_saved_only_if_the_system_takes_it(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let store = Store::at(dir.path().into());
        let views = store.clone();
        let (view, cx) = cx.add_window_view(|_, cx| {
            SettingsView::new(views, toolbar, runtime.handle().clone(), cx)
        });
        let refuse: fn(bool) -> Result<(), String> = |_| Err("Move Iris".into());
        for (set_autostart, on) in [(refuse, false), (|_| Ok(()), true), (refuse, true)] {
            view.update(cx, |view, _| view.set_autostart = set_autostart);
            cx.run_until_parked();
            let bounds = cx.debug_bounds("start-on-login").unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            assert_eq!(store.load_config().unwrap().start_on_login, on);
            view.read_with(cx, |view, _| {
                assert_eq!(view.start_on_login, on);
                let refused = set_autostart(on).is_err();
                assert_eq!(view.error.is_some(), refused);
            });
        }
    }

    #[gpui::test]
    fn only_a_check_that_was_asked_for_reports_failure(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let store = Store::at(dir.path().into());
        let view = cx.new(|cx| SettingsView::new(store, toolbar, runtime.handle().clone(), cx));
        view.update(cx, |view, cx| {
            view.checked(Err("offline".into()), false, cx);
            assert_eq!((&view.update_status, &view.error), (&None, &None));
            view.checked(Err("offline".into()), true, cx);
            assert_eq!(view.update_status.as_deref(), Some("offline"));
            view.checked(Ok(None), true, cx);
            assert!(view.update_status.as_ref().unwrap().contains("up to date"));
            view.checked(Ok(Some(updater::tests::update("v9.9.9"))), false, cx);
            // An update that was found stays, even if the next check fails.
            view.checked(Err("offline".into()), true, cx);
            assert_eq!(view.update().unwrap().version(), "9.9.9");
        });
    }

    #[gpui::test]
    fn every_control_is_saved(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let toolbar = cx.new(|_| ToolbarPrefsStore::load(dir.path()));
        let store = Store::at(dir.path().into());
        store
            .update_config(|config| config.host_port = 9000)
            .unwrap();
        let views = store.clone();
        let (_view, cx) = cx.add_window_view(|_, cx| {
            SettingsView::new(views, toolbar.clone(), runtime.handle().clone(), cx)
        });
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

        for on in [false, true] {
            click("check-for-updates", cx);
            assert_eq!(store.load_config().unwrap().check_for_updates, on);
        }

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

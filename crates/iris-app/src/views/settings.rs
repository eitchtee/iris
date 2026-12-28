//! Settings of the app and of the session toolbar. Open sessions follow them at once.

use std::io;

use gpui::{
    div, prelude::*, px, rgb, Context, Div, Entity, EventEmitter, Role, Subscription, Window,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::autostart;
use crate::state::Store;
use crate::toolbar_prefs::{CollapsedItems, ToolbarEdge, ToolbarPrefs, ToolbarPrefsStore, CENTER};
use crate::ui::{
    self, button, card, notice, row, segment, segments, setting, switch_row, theme, ButtonKind,
};
use crate::updater::{self, Launch, Update};

const EDGES: [(&str, &str, ToolbarEdge); 4] = [
    ("edge-Top", "Top", ToolbarEdge::Top),
    ("edge-Bottom", "Bottom", ToolbarEdge::Bottom),
    ("edge-Left", "Left", ToolbarEdge::Left),
    ("edge-Right", "Right", ToolbarEdge::Right),
];

type Item = fn(&mut CollapsedItems) -> &mut bool;

const ITEMS: [(&str, Item); 3] = [
    ("Monitor switchers", |items| &mut items.monitors),
    ("Capture status", |items| &mut items.capture_status),
    ("Disconnect button", |items| &mut items.disconnect),
];

/// The update is in place. Iris has to quit, and then start this.
pub struct UpdateReady(pub Launch);

impl EventEmitter<UpdateReady> for SettingsView {}

pub struct SettingsView {
    store: Store,
    close_to_tray: bool,
    start_minimized: bool,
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
            start_minimized: config.start_minimized,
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
        let data_dir = self.store.dir().into();
        let install = self
            .runtime
            .spawn(updater::install(update, data_dir, move |percent| {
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

    fn toggle_start_minimized(&mut self, cx: &mut Context<Self>) {
        let on = !self.start_minimized;
        self.start_minimized = on;
        let saved = self
            .store
            .update_config(|config| config.start_minimized = on);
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
            false,
            "Check for updates automatically",
            None,
            self.check_for_updates,
            true,
        )
        .debug_selector(|| "check-for-updates".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_check_for_updates(cx)));
        let status = self.update_status.clone();
        let version = div()
            .flex_1()
            .min_w_0()
            .text_size(px(15.))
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
            let label = format!("Install v{}", update.version());
            button("install-update", label, ButtonKind::Primary, idle)
                .debug_selector(|| "install-update".into())
                .when(idle, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.install(cx)))
                })
        });
        card()
            .child(row(true).child(version).child(check).children(install))
            .child(automatic)
    }

    fn session_toolbar(&self, prefs: ToolbarPrefs, cx: &mut Context<Self>) -> Div {
        let edges = EDGES.map(|(id, label, edge)| {
            let selected = prefs.edge == edge;
            segment(id, label, None, selected)
                .role(Role::RadioButton)
                .aria_toggled(selected.into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|prefs| prefs.edge = edge, cx);
                }))
        });
        // Only a drag in a session moves it along the edge.
        let center = (prefs.position != CENTER).then(|| {
            button("center", "Center", ButtonKind::Secondary, true)
                .debug_selector(|| "center".into())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.change(|prefs| prefs.position = CENTER, cx);
                }))
        });
        let position = setting(true, "Position", None).children(center).child(
            segments()
                .id("edges")
                .role(Role::RadioGroup)
                .aria_label("Position")
                .children(edges),
        );
        let mut items = prefs.collapsed_items;
        let rows = ITEMS.into_iter().enumerate().map(|(index, (label, item))| {
            let on = *item(&mut items);
            switch_row(("item", index), index == 0, label, None, on, true)
                .debug_selector(|| format!("item-{index}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|prefs| *item(&mut prefs.collapsed_items) = !on, cx);
                }))
        });
        card()
            .child(position)
            .child(
                ui::muted("Shown while collapsed")
                    .px_4()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(theme::BORDER)),
            )
            .children(rows)
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prefs = self.toolbar.read(cx).prefs();
        let toolbar = self.session_toolbar(prefs, cx);
        let updates = self.updates(cx);
        let tray = switch_row(
            "close-to-tray",
            false,
            "Close to system tray",
            Some("Closing the window keeps Iris and sharing running"),
            self.close_to_tray,
            true,
        )
        .debug_selector(|| "close-to-tray".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_close_to_tray(cx)));
        let minimized = switch_row(
            "start-minimized",
            false,
            "Start minimized to tray",
            None,
            self.start_minimized,
            true,
        )
        .debug_selector(|| "start-minimized".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_start_minimized(cx)));
        let login = switch_row(
            "start-on-login",
            true,
            "Start on login",
            None,
            self.start_on_login,
            true,
        )
        .debug_selector(|| "start-on-login".into())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_start_on_login(cx)));
        let sections = ui::column()
            .children(self.error.clone().map(|error| notice(error, theme::DANGER)))
            .child(ui::section("App").child(card().child(login).child(minimized).child(tray)))
            .child(ui::section("Session toolbar").child(toolbar))
            .child(ui::section("Updates").child(updates));
        ui::page("settings", ui::page_title("Settings")).child(sections)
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

        for on in [true, false] {
            click("start-minimized", cx);
            assert_eq!(store.load_config().unwrap().start_minimized, on);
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

        let on = |items: CollapsedItems| [items.monitors, items.capture_status, items.disconnect];
        for (item, expected) in [
            ("item-0", [false, true, false]),
            ("item-1", [false, false, false]),
            ("item-2", [false, false, true]),
            ("item-0", [true, false, true]),
        ] {
            assert_eq!(on(click(item, cx).collapsed_items), expected);
        }
    }
}

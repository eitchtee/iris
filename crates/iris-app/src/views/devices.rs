//! Client home: quick connect, saved devices and hosts found on the network.

use std::io;

use gpui::{
    div, prelude::*, rgb, Context, Entity, EntityInputHandler, EventEmitter, Focusable,
    KeyDownEvent, Subscription, Task, Window,
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::client::{normalize_address, ConnectedHost};
use crate::integration::DiscoveredHostInfo;
use crate::state::{upsert_device, HostOs, HostSessionPrefs, SavedDevice, Store};
use crate::text_input::{Submitted, TextInput};
use crate::ui::{self, badge, button, card, dot, notice, row, theme, title_and_detail, ButtonKind};
use iris_proto::protocol::Capabilities;

#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub name: String,
    pub address: String,
    pub pinned_cert: Option<[u8; 32]>,
}

pub struct ConnectRequested(pub SessionTarget);

/// The name of one row being edited in place.
pub(super) struct Rename<K> {
    pub key: K,
    input: Entity<TextInput>,
    _submit: Subscription,
}

impl<K> Rename<K> {
    pub fn start<V: 'static>(
        key: K,
        name: &str,
        save: fn(&mut V, &mut Context<V>),
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let input = cx.new(|cx| TextInput::new("Name", "", "", cx));
        input.update(cx, |input, cx| {
            // Leaves the cursor at the end. The other device chose the name, and the field shows
            // a single line.
            input.replace_text_in_range(None, &name.replace('\n', " "), window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        Self {
            key,
            _submit: cx.subscribe(&input, move |view, _, _: &Submitted, cx| save(view, cx)),
            input,
        }
    }

    pub fn name(&self, cx: &gpui::App) -> String {
        self.input.read(cx).text().trim().to_owned()
    }

    /// Fills the row.
    pub fn editor<V: 'static>(
        &self,
        save: fn(&mut V, &mut Context<V>),
        cancel: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_3()
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cancel(view, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().flex_1().min_w_0().child(self.input.clone()))
            .child(
                button("rename-cancel", "Cancel", ButtonKind::Secondary, true)
                    .debug_selector(|| "rename-cancel".into())
                    .on_click(cx.listener(move |view, _, _, cx| cancel(view, cx))),
            )
            .child(
                button("rename-save", "Save", ButtonKind::Primary, true)
                    .debug_selector(|| "rename-save".into())
                    .on_click(cx.listener(move |view, _, _, cx| save(view, cx))),
            )
    }
}

pub struct DevicesView {
    store: Store,
    address: Entity<TextInput>,
    saved: Vec<SavedDevice>,
    /// `None` when this build has no discovery.
    discovered: Option<Vec<DiscoveredHostInfo>>,
    /// By address.
    rename: Option<Rename<String>>,
    error: Option<String>,
    _discovery: Task<()>,
    _submit: Subscription,
}

impl EventEmitter<ConnectRequested> for DevicesView {}

impl DevicesView {
    pub fn new(
        store: Store,
        discovery: Option<UnboundedReceiver<Vec<DiscoveredHostInfo>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let address = cx.new(|cx| {
            TextInput::new(
                "Host address",
                "192.168.1.50:7890 or a Tailscale name",
                "",
                cx,
            )
        });
        let (saved, error) = match store.load_devices() {
            Ok(saved) => (saved, None),
            Err(error) => (
                Vec::new(),
                Some(format!("Could not load saved devices: {error}")),
            ),
        };
        Self {
            _submit: cx.subscribe(&address, |this, _, _: &Submitted, cx| {
                this.quick_connect(cx);
            }),
            discovered: discovery.is_some().then(Vec::new),
            _discovery: cx.spawn(async move |this, cx| {
                let Some(mut discovery) = discovery else {
                    return;
                };
                while let Some(hosts) = discovery.recv().await {
                    let update = this.update(cx, |this, cx| {
                        this.discovered = Some(hosts);
                        cx.notify();
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
            store,
            address,
            saved,
            rename: None,
            error,
        }
    }

    /// Remembers a host that accepted this device.
    pub fn remember(&mut self, address: String, host: &ConnectedHost, cx: &mut Context<Self>) {
        let discovered = self.discovered.iter().flatten();
        let os = discovered
            .filter(|found| found.address == address)
            .find_map(|found| found.os)
            // Only Windows hosts can raise Ctrl+Alt+Del.
            .or_else(|| {
                host.capabilities
                    .contains(Capabilities::REMOTE_UNLOCK_SAS)
                    .then_some(HostOs::Windows)
            });
        let device = SavedDevice {
            name: host.name.clone(),
            os,
            address,
            cert_sha256: host.cert_sha256,
            prefs: HostSessionPrefs::default(),
            custom_name: false,
        };
        // Pins the certificate for this run even if saving fails.
        upsert_device(&mut self.saved, device.clone());
        let saved = self.store.update_devices(|devices| {
            upsert_device(devices, device);
            Ok(())
        });
        self.show_saved(saved, cx);
    }

    pub(crate) fn show_saved(
        &mut self,
        saved: io::Result<Vec<SavedDevice>>,
        cx: &mut Context<Self>,
    ) {
        self.error = match saved {
            Ok(saved) => {
                self.saved = saved;
                None
            }
            Err(error) => Some(format!("Could not save devices: {error}")),
        };
        cx.notify();
    }

    fn save_name(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = &self.rename else {
            return;
        };
        let saved = self.store.rename_device(&rename.key, &rename.name(cx));
        if saved.is_ok() {
            self.rename = None;
        }
        self.show_saved(saved, cx);
    }

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        self.rename = None;
        cx.notify();
    }

    pub fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    pub fn saved(&self) -> &[SavedDevice] {
        &self.saved
    }

    fn quick_connect(&mut self, cx: &mut Context<Self>) {
        let address = self.address.read(cx).text().to_owned();
        self.connect(&address, None, cx);
    }

    pub fn connect(&mut self, address: &str, name: Option<String>, cx: &mut Context<Self>) {
        match normalize_address(address) {
            Ok(address) => {
                self.error = None;
                let known = self.saved.iter().find(|device| device.address == address);
                cx.emit(ConnectRequested(SessionTarget {
                    name: known
                        .map(|device| device.name.clone())
                        .or(name)
                        .unwrap_or_else(|| address.clone()),
                    pinned_cert: known.map(|device| device.cert_sha256),
                    address,
                }));
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    fn saved_devices(&self, cx: &mut Context<Self>) -> gpui::Div {
        if self.saved.is_empty() {
            return ui::empty("Hosts you connect to are saved here.");
        }
        let visible = |device: &SavedDevice| {
            let mut discovered = self.discovered.iter().flatten();
            discovered.any(|found| found.address == device.address)
        };
        card().children(self.saved.iter().enumerate().map(|(index, device)| {
            let address = device.address.clone();
            let removed = device.address.clone();
            let renamed = device.address.clone();
            let name = device.name.clone();
            let mut rename = self.rename.iter();
            if let Some(rename) = rename.find(|rename| rename.key == device.address) {
                return row(index == 0).child(rename.editor(
                    Self::save_name,
                    Self::cancel_rename,
                    cx,
                ));
            }
            row(index == 0)
                .when(visible(device), |row| row.child(dot(theme::ONLINE)))
                .child(title_and_detail(
                    device.name.clone(),
                    device.address.clone(),
                ))
                .children(device.os.map(|os| badge(os.label())))
                .child(
                    button(("rename", index), "Rename", ButtonKind::Secondary, true)
                        .debug_selector(|| format!("rename-{index}"))
                        .aria_description(device.name.clone())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let key = renamed.clone();
                            let rename = Rename::start(key, &name, Self::save_name, window, cx);
                            this.rename = Some(rename);
                            cx.notify();
                        })),
                )
                .child(
                    button(("remove", index), "Remove", ButtonKind::Secondary, true)
                        .aria_description(device.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let saved = this.store.update_devices(|devices| {
                                devices.retain(|device| device.address != removed);
                                Ok(())
                            });
                            this.show_saved(saved, cx);
                        })),
                )
                .child(
                    button(("connect", index), "Connect", ButtonKind::Primary, true)
                        .aria_description(device.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect(&address, None, cx);
                        })),
                )
        }))
    }

    fn discovered_hosts(&self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(discovered) = &self.discovered else {
            return ui::empty("Network discovery is not available in this build.");
        };
        let new: Vec<_> = discovered
            .iter()
            .filter(|found| self.saved.iter().all(|d| d.address != found.address))
            .collect();
        if new.is_empty() {
            return ui::empty("Looking for other hosts on this network…");
        }
        card().children(new.into_iter().enumerate().map(|(index, found)| {
            let host = found.clone();
            row(index == 0)
                .child(dot(theme::ONLINE))
                .child(title_and_detail(found.name.clone(), found.address.clone()))
                .children(found.os.map(|os| badge(os.label())))
                .child(
                    button(("discovered", index), "Connect", ButtonKind::Primary, true)
                        .aria_description(found.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect(&host.address, Some(host.name.clone()), cx);
                        })),
                )
        }))
    }
}

impl Render for DevicesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let saved = self.saved_devices(cx);
        let discovered = self.discovered_hosts(cx);
        ui::page("Devices")
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(self.address.clone()))
                    .child(
                        button("quick-connect", "Connect", ButtonKind::Primary, true)
                            .h(gpui::px(36.))
                            .on_click(cx.listener(|this, _, _, cx| this.quick_connect(cx))),
                    ),
            )
            .children(self.error.clone().map(|e| notice(e, theme::DANGER)))
            .child(ui::section("Saved devices").child(saved))
            .child(ui::section("On this network").child(discovered))
            .text_color(rgb(theme::TEXT))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use iris_proto::auth::DeviceIdentity;

    use super::*;
    use crate::text_input::bind_keys;

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_chosen_name_and_prefs_outlive_reconnecting(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let host = |name: &str, cert| ConnectedHost {
            name: name.into(),
            device_id: DeviceIdentity::generate().device_id(),
            capabilities: Capabilities::default(),
            cert_sha256: [cert; 32],
            session_token: None,
        };
        let (view, cx) = cx.add_window_view(|_, cx| DevicesView::new(store.clone(), None, cx));
        let connect = |cx: &mut VisualTestContext, name, cert| {
            view.update(cx, |view, cx| {
                view.remember("a:1".into(), &host(name, cert), cx);
            });
        };
        let saved = || store.load_devices().unwrap().remove(0);
        connect(cx, "DESKTOP-1", 1);
        connect(cx, "DESKTOP-2", 1);
        assert_eq!(saved().name, "DESKTOP-2");

        click(cx, "rename-0");
        cx.simulate_input(" x");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("rename-save").is_none());
        assert_eq!(saved().name, "DESKTOP-2");

        click(cx, "rename-0");
        cx.simulate_input(" x");
        click(cx, "rename-cancel");
        assert_eq!(saved().name, "DESKTOP-2");

        click(cx, "rename-0");
        cx.simulate_input(" attic ");
        cx.simulate_keystrokes("enter");
        assert_eq!(saved().name, "DESKTOP-2 attic");

        // An empty name is refused and the field stays.
        click(cx, "rename-0");
        for _ in 0.."DESKTOP-2 attic".len() {
            cx.simulate_keystrokes("backspace");
        }
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.error.is_some()));
        assert_eq!(saved().name, "DESKTOP-2 attic");
        cx.simulate_input("Studio");
        click(cx, "rename-save");
        assert!(view.read_with(cx, |view, _| view.error.is_none()));

        // As a session does, behind the back of this view.
        let prefs = HostSessionPrefs {
            audio_muted: true,
            ..Default::default()
        };
        store.save_host_prefs("a:1", &prefs).unwrap();
        connect(cx, "DESKTOP-3", 2);
        let device = saved();
        assert_eq!((device.name.as_str(), device.prefs), ("Studio", prefs));
        assert_eq!(device.cert_sha256, [2; 32]);
    }
}

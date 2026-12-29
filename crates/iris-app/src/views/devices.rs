//! Client home: quick connect, saved devices and hosts found on the network.

use std::{io, time::Duration};

use gpui::{
    div, linear_color_stop, linear_gradient, prelude::*, px, rgb, rgba, ClipboardItem, Context,
    Div, ElementId, Entity, EntityInputHandler, EventEmitter, Focusable, FontWeight, KeyDownEvent,
    Role, Subscription, Task, Window,
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::app::RAIL_WIDTH;
use crate::client::{normalize_address, ConnectedHost};
use crate::icons;
use crate::integration::DiscoveredHostInfo;
use crate::state::{resolve_typed, upsert_device, HostOs, HostSessionPrefs, SavedDevice, Store};
use crate::text_input::{Submitted, TextInput};
use crate::ui::{
    self, button, dot, icon, icon_button, notice, overflow_menu, theme, title_and_detail,
    ButtonKind, MenuItem,
};
use crate::wol;
use iris_proto::protocol::Capabilities;

/// How long the word that a host was sent a wake-up shows.
const NOTICE_TIME: Duration = Duration::from_secs(5);
/// The least that a card takes, as the cards of a line share its width.
const CARD_WIDTH: f32 = 220.;
const CARD_GAP: f32 = 14.;

#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub name: String,
    /// Identifies the saved device, if there is one.
    pub address: String,
    /// Where to try to reach the host, in this order.
    pub candidates: Vec<String>,
    pub pinned_cert: Option<[u8; 32]>,
}

pub struct ConnectRequested(pub SessionTarget);

/// For the host's cameras and microphone.
pub struct MonitorRequested(pub SessionTarget);

/// A name or another short text being edited in place. `key` tells which.
pub(super) struct InlineEdit<K> {
    pub key: K,
    input: Entity<TextInput>,
    _submit: Subscription,
}

impl<K> InlineEdit<K> {
    pub fn start<V: 'static>(
        key: K,
        label: &'static str,
        text: &str,
        save: fn(&mut V, &mut Context<V>),
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let input = cx.new(|cx| TextInput::new(label, "", "", cx));
        input.update(cx, |input, cx| {
            // Leaves the cursor at the end. The other device chose the name, and the field shows
            // a single line.
            input.replace_text_in_range(None, &text.replace('\n', " "), window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        Self {
            key,
            _submit: cx.subscribe(&input, move |view, _, _: &Submitted, cx| save(view, cx)),
            input,
        }
    }

    pub fn text(&self, cx: &gpui::App) -> String {
        self.input.read(cx).text().trim().to_owned()
    }

    /// Fills the row it is in.
    pub fn editor<V: 'static>(
        &self,
        save: fn(&mut V, &mut Context<V>),
        cancel: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> Div {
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
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("edit-cancel", "Cancel", ButtonKind::Secondary, true)
                            .debug_selector(|| "edit-cancel".into())
                            .on_click(cx.listener(move |view, _, _, cx| cancel(view, cx))),
                    )
                    .child(
                        button("edit-save", "Save", ButtonKind::Primary, true)
                            .debug_selector(|| "edit-save".into())
                            .on_click(cx.listener(move |view, _, _, cx| save(view, cx))),
                    ),
            )
    }
}

/// What a card shows of a saved or discovered device.
struct Listed {
    name: String,
    address: String,
    os: Option<HostOs>,
    online: bool,
    saved: bool,
    can_wake: bool,
}

pub struct DevicesView {
    store: Store,
    address: Entity<TextInput>,
    saved: Vec<SavedDevice>,
    /// `None` when this build has no discovery.
    discovered: Option<Vec<DiscoveredHostInfo>>,
    /// By address.
    rename: Option<InlineEdit<String>>,
    error: Option<String>,
    /// What went well, for a moment.
    done: Option<String>,
    _waking: Option<Task<()>>,
    _discovery: Task<()>,
    _submit: Subscription,
}

impl EventEmitter<ConnectRequested> for DevicesView {}

impl EventEmitter<MonitorRequested> for DevicesView {}

impl DevicesView {
    pub fn new(
        store: Store,
        discovery: Option<UnboundedReceiver<Vec<DiscoveredHostInfo>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let address =
            cx.new(|cx| TextInput::new("Host address", "Address or Tailscale name", "", cx));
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
            done: None,
            _waking: None,
        }
    }

    /// Remembers a host that accepted this device, and where it answered.
    pub fn remember(&mut self, address: String, host: &ConnectedHost, cx: &mut Context<Self>) {
        let discovered = self.discovered.iter().flatten();
        let os = discovered
            .filter(|found| [&address, &host.address].contains(&&found.address))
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
            alternate_addresses: std::iter::once(&host.address)
                .chain(&host.advertised_addresses)
                .filter(|other| **other != address)
                .cloned()
                .collect(),
            mac_addresses: host.mac_addresses.clone(),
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
        let saved = self.store.rename_device(&rename.key, &rename.text(cx));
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
        if let Some(target) = self.target(address, name, cx) {
            cx.emit(ConnectRequested(target));
        }
    }

    fn target(
        &mut self,
        address: &str,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<SessionTarget> {
        cx.notify();
        let port_typed = address.contains(':');
        match normalize_address(address) {
            Ok(address) => {
                self.error = None;
                let discovered = self.discovered.as_deref().unwrap_or_default();
                let (known, candidates) =
                    resolve_typed(&address, port_typed, &self.saved, discovered);
                Some(SessionTarget {
                    name: known
                        .map(|device| device.name.clone())
                        .or(name)
                        .unwrap_or_else(|| address.clone()),
                    pinned_cert: known.map(|device| device.cert_sha256),
                    candidates,
                    address: known.map_or(address, |device| device.address.clone()),
                })
            }
            Err(error) => {
                self.error = Some(error.to_string());
                None
            }
        }
    }

    /// The hosts on the network that are not saved.
    fn nearby(&self) -> impl Iterator<Item = &DiscoveredHostInfo> {
        // One that only shares its name with a saved host may be another.
        let new = |found: &&DiscoveredHostInfo| {
            let mut saved = self.saved.iter();
            saved.all(|device| !device.has_address(&found.address))
        };
        self.discovered.iter().flatten().filter(new)
    }

    /// The saved devices, and then those that are only nearby.
    fn listed(&self) -> [Vec<Listed>; 2] {
        let saved = self.saved.iter().map(|device| Listed {
            name: device.name.clone(),
            address: device.address.clone(),
            os: device.os,
            online: self
                .discovered
                .iter()
                .flatten()
                .any(|found| device.matches(found)),
            saved: true,
            can_wake: !device.mac_addresses.is_empty(),
        });
        let nearby = self.nearby().map(|found| Listed {
            name: found.name.clone(),
            address: found.address.clone(),
            os: found.os,
            online: true,
            saved: false,
            can_wake: false,
        });
        [saved.collect(), nearby.collect()]
    }

    fn remove(&mut self, address: &str, cx: &mut Context<Self>) {
        let saved = self.store.update_devices(|devices| {
            devices.retain(|device| device.address != address);
            Ok(())
        });
        self.show_saved(saved, cx);
    }

    fn wake(&mut self, address: &str, cx: &mut Context<Self>) {
        let Some(device) = self.saved.iter().find(|device| device.address == address) else {
            return;
        };
        let device = device.clone();
        let name = device.name.clone();
        let sent = cx
            .background_executor()
            .spawn(async move { wol::wake(&device) });
        self._waking = Some(cx.spawn(async move |this, cx| {
            let sent = sent.await;
            let shown = this.update(cx, |this, cx| {
                (this.done, this.error) = match sent {
                    Ok(()) => (Some(format!("Sent Wake-on-LAN packet to {name}")), None),
                    Err(error) => (None, Some(format!("Could not wake {name}: {error}"))),
                };
                cx.notify();
            });
            if shown.is_err() {
                return;
            }
            cx.background_executor().timer(NOTICE_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.done = None;
                cx.notify();
            });
        }));
    }

    fn menu_items(device: &Listed, cx: &mut Context<Self>) -> Vec<MenuItem> {
        let Listed { name, address, .. } = device;
        let copy = {
            let address = address.clone();
            move |_: &_, _: &mut _, cx: &mut gpui::App| {
                cx.write_to_clipboard(ClipboardItem::new_string(address.clone()));
            }
        };
        let mut items = vec![MenuItem::new("copy-address", "Copy address", copy)];
        if device.saved {
            let (name, renamed, removed) = (name.clone(), address.clone(), address.clone());
            let rename = cx.listener(move |this, _, window, cx| {
                let key = renamed.clone();
                let edit = InlineEdit::start(key, "Name", &name, Self::save_name, window, cx);
                this.rename = Some(edit);
                cx.notify();
            });
            let remove = cx.listener(move |this, _, _, cx| this.remove(&removed, cx));
            items.insert(0, MenuItem::new("rename", "Rename", rename));
            items.push(MenuItem::new("remove", "Remove", remove).danger());
        }
        items
    }

    /// What else a saved device can do, without a menu.
    fn quick_actions(index: usize, device: &Listed, cx: &mut Context<Self>) -> Div {
        let Listed { name, address, .. } = device;
        let action = |id: &str, path, label: &'static str| {
            let selector = format!("{id}-{index}");
            icon_button(
                format!("{id}-{address}"),
                path,
                label,
                ButtonKind::Secondary,
            )
            .debug_selector(|| selector)
            .aria_label(format!("{label}, {name}"))
        };
        let (monitored, woken) = (address.clone(), address.clone());
        let monitor = action("camera-mic", icons::VIDEO, "Camera & Mic").on_click(cx.listener(
            move |this, _, _, cx| {
                // The card would connect.
                cx.stop_propagation();
                if let Some(target) = this.target(&monitored, None, cx) {
                    cx.emit(MonitorRequested(target));
                }
            },
        ));
        let wake = device.can_wake.then(|| {
            action("wake", icons::POWER, "Wake (WoL)").on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.wake(&woken, cx);
                },
            ))
        });
        div()
            .flex()
            .flex_none()
            .gap_1()
            .h(px(32.))
            .pl_1()
            .child(monitor)
            .children(wake)
    }

    fn device_card(
        &self,
        index: usize,
        device: Listed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let frame = div()
            .flex()
            .flex_col()
            .h(px(if device.saved { 216. } else { 184. }))
            .min_w_0()
            .p(px(6.))
            .rounded_xl()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::SURFACE));
        let mut rename = self.rename.iter().filter(|_| device.saved);
        if let Some(rename) = rename.find(|rename| rename.key == device.address) {
            let editor = rename.editor(Self::save_name, Self::cancel_rename, cx);
            return frame
                .p_3()
                .child(editor.flex_col().items_stretch().justify_center())
                .into_any_element();
        }
        let (path, glow, shade, lit) = match device.os {
            Some(HostOs::MacOs) => (icons::OS_APPLE, 0x35598F, 0x16233A, 0xE3ECFB),
            Some(HostOs::Windows) => (icons::OS_WINDOWS, 0x25705C, 0x122B25, 0xD5F2E8),
            None => (icons::OS_GENERIC, 0x5243A8, 0x1E1A3A, 0xE4DEFF),
        };
        let items = Self::menu_items(&device, cx);
        let menu = overflow_menu(
            format!("menu-{}", device.address),
            &device.name,
            items,
            window,
            cx,
        )
        .debug_selector(|| format!("device-menu-{index}"));
        let actions = device
            .saved
            .then(|| Self::quick_actions(index, &device, cx));
        let Listed {
            name,
            address,
            online,
            ..
        } = device;
        // Lit like the screen of a device that is on. Others may still answer, so nothing says
        // that they are off.
        let screen = div()
            .relative()
            .flex()
            .flex_1()
            .items_center()
            .justify_center()
            .rounded_lg()
            .map(|screen| {
                if online {
                    let top = linear_color_stop(rgb(glow), 0.);
                    let bottom = linear_color_stop(rgb(shade), 1.);
                    screen
                        .bg(linear_gradient(160., top, bottom))
                        .child(icon(path, 38., lit))
                        .child(
                            div()
                                .absolute()
                                .top_2()
                                .left_2()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .py_0p5()
                                .rounded_full()
                                .bg(rgba(0x00000059))
                                .text_size(px(11.))
                                .child(dot(theme::ONLINE).size(px(6.)))
                                .child("Online"),
                        )
                } else {
                    screen
                        .bg(rgb(theme::BACKGROUND))
                        .child(icon(path, 38., theme::BORDER_STRONG))
                }
            });
        let description = if online {
            format!("{address}, online")
        } else {
            address.clone()
        };
        frame
            .id(ElementId::Name(format!("device-{address}").into()))
            .debug_selector(|| format!("device-{index}"))
            .role(Role::Button)
            .aria_label(format!("Connect to {name}"))
            .aria_description(description)
            .tab_index(0)
            .cursor_pointer()
            .hover(|style| {
                style
                    .bg(rgb(theme::RAISED))
                    .border_color(rgb(theme::BORDER_STRONG))
            })
            .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
            .child(screen)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(px(58.))
                    .pl_2()
                    .child(title_and_detail(name.clone(), address.clone()))
                    .child(menu),
            )
            .children(actions)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.connect(&address, Some(name.clone()), cx);
            }))
            .into_any_element()
    }

    /// What to do without any device.
    fn no_devices(&self) -> Div {
        let how = if self.discovered.is_some() {
            "Open Iris on another computer and start sharing there. If it is on this network, it \
             appears here by itself. Otherwise, type its address above."
        } else {
            "Open Iris on another computer, start sharing there, and type its address above."
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .child(icon(icons::MONITOR, 40., theme::BORDER_STRONG))
            .child(
                div()
                    .mt_2()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("No devices yet"),
            )
            .child(ui::muted(how).max_w(px(380.)).text_center())
    }
}

impl Render for DevicesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let [saved, nearby] = self.listed();
        let empty = (saved.is_empty() && nearby.is_empty()).then(|| self.no_devices());
        let width = f32::from(window.viewport_size().width) - RAIL_WIDTH - 2. * ui::PAGE_PADDING;
        let columns = ((width + CARD_GAP) / (CARD_WIDTH + CARD_GAP)).max(1.) as u16;
        let grid = |cards: Vec<_>| {
            div()
                .grid()
                .flex_none()
                .grid_cols(columns)
                .gap(px(CARD_GAP))
                .children(cards)
        };
        let mut cards: Vec<_> = saved
            .into_iter()
            .chain(nearby)
            .enumerate()
            .map(|(index, device)| self.device_card(index, device, window, cx))
            .collect();
        let nearby = cards.split_off(self.saved.len());
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(ui::page_title("Devices"))
            .child(div().flex_1())
            .child(div().w(px(300.)).child(self.address.clone()))
            .child(
                button("quick-connect", "Connect", ButtonKind::Primary, true)
                    .h(px(40.))
                    .px_4()
                    .text_size(px(14.))
                    .on_click(cx.listener(|this, _, _, cx| this.quick_connect(cx))),
            );
        ui::page("devices", header)
            .children(self.error.clone().map(|e| notice(e, theme::DANGER)))
            .children(self.done.clone().map(|done| notice(done, theme::ONLINE)))
            .children(empty)
            .when(!cards.is_empty(), |page| page.child(grid(cards)))
            .when(!nearby.is_empty(), |page| {
                page.child(ui::section("Nearby").child(grid(nearby)))
            })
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
            address: "a:1".into(),
            advertised_addresses: Vec::new(),
            mac_addresses: Vec::new(),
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

        click(cx, "device-menu-0");
        click(cx, "rename");
        cx.simulate_input(" x");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("edit-save").is_none());
        assert_eq!(saved().name, "DESKTOP-2");

        click(cx, "device-menu-0");
        click(cx, "rename");
        cx.simulate_input(" x");
        click(cx, "edit-cancel");
        assert_eq!(saved().name, "DESKTOP-2");

        click(cx, "device-menu-0");
        click(cx, "rename");
        cx.simulate_input(" attic ");
        cx.simulate_keystrokes("enter");
        assert_eq!(saved().name, "DESKTOP-2 attic");

        // An empty name is refused and the field stays.
        click(cx, "device-menu-0");
        click(cx, "rename");
        for _ in 0.."DESKTOP-2 attic".len() {
            cx.simulate_keystrokes("backspace");
        }
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.error.is_some()));
        assert_eq!(saved().name, "DESKTOP-2 attic");
        cx.simulate_input("Studio");
        click(cx, "edit-save");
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

    #[gpui::test]
    fn a_saved_host_is_reached_wherever_it_is_seen(cx: &mut TestAppContext) {
        let (lan, tailnet) = ("192.168.1.50:7890", "100.64.0.2:7890");
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let (hosts, discovery) = tokio::sync::mpsc::unbounded_channel();
        let view = cx.new(|cx| DevicesView::new(store.clone(), Some(discovery), cx));
        let host = |address: &str| ConnectedHost {
            name: "Desk".into(),
            address: address.into(),
            advertised_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            device_id: DeviceIdentity::generate().device_id(),
            capabilities: Capabilities::default(),
            cert_sha256: [1; 32],
            session_token: None,
        };
        view.update(cx, |view, cx| view.remember(lan.into(), &host(lan), cx));
        assert!(store.load_devices().unwrap()[0]
            .alternate_addresses
            .is_empty());
        let found = DiscoveredHostInfo {
            name: "desk (Tailscale)".into(),
            os: None,
            address: tailnet.into(),
        };
        hosts.send(vec![found]).unwrap();
        cx.run_until_parked();

        let targets = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requested = targets.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&view, move |_, ConnectRequested(target), _| {
                requested.borrow_mut().push(target.clone());
            })
        });
        view.update(cx, |view, cx| {
            view.connect(lan, None, cx);
            view.remember(lan.into(), &host(tailnet), cx);
            view.connect(tailnet, None, cx);
        });
        cx.run_until_parked();
        assert_eq!(targets.borrow().len(), 2);
        for target in targets.borrow().iter() {
            assert_eq!(target.address, lan);
            assert_eq!(target.candidates, [tailnet, lan]);
            assert_eq!(target.pinned_cert, Some([1; 32]));
        }
        let saved = store.load_devices().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].alternate_addresses, [tailnet]);

        let second = "10.0.0.2:7890";
        let told = ConnectedHost {
            advertised_addresses: [second, lan, tailnet].map(String::from).into(),
            ..host(lan)
        };
        view.update(cx, |view, cx| view.remember(lan.into(), &told, cx));
        let saved = store.load_devices().unwrap();
        assert_eq!(saved[0].address, lan);
        assert_eq!(saved[0].alternate_addresses, [tailnet, second]);
    }

    #[gpui::test]
    fn a_typed_name_leads_to_the_machine(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let device = |name: &str, address: &str, cert| SavedDevice {
            name: name.into(),
            os: None,
            address: address.into(),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [cert; 32],
            prefs: HostSessionPrefs::default(),
            custom_name: false,
        };
        let saved = [
            device("Desk", "192.168.1.50:7890", 1),
            // The user's name for the host that announces itself as "attic".
            device("Studio", "192.168.1.60:7890", 2),
            device("Office", "office.example.com:7890", 3),
        ];
        store.save_devices(&saved).unwrap();
        let (hosts, discovery) = tokio::sync::mpsc::unbounded_channel();
        let view = cx.new(|cx| DevicesView::new(store, Some(discovery), cx));
        let found = |name: &str, address: &str| DiscoveredHostInfo {
            name: name.into(),
            os: None,
            address: address.into(),
        };
        hosts
            .send(vec![
                found("MONOLITH (Tailscale)", "100.105.161.17:7890"),
                found("desk (Tailscale)", "100.64.0.2:7890"),
                found("attic", "192.168.1.60:7890"),
                found("laptop", "192.168.1.70:7900"),
                found("six", "[fd00::2]:7890"),
            ])
            .unwrap();
        cx.run_until_parked();
        let targets = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requested = targets.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&view, move |_, ConnectRequested(target), _| {
                requested.borrow_mut().push(target.clone());
            })
        });

        let cases: [(&str, &[&str], Option<u8>); 14] = [
            ("monolith", &["100.105.161.17:7890", "monolith:7890"], None),
            (
                "Monolith:9000",
                &["100.105.161.17:9000", "monolith:9000"],
                None,
            ),
            (
                "monolith.local",
                &["100.105.161.17:7890", "monolith.local:7890"],
                None,
            ),
            (
                "monolith.tail123.ts.net:7891",
                &["100.105.161.17:7891", "monolith.tail123.ts.net:7891"],
                None,
            ),
            (
                "desk",
                &["100.64.0.2:7890", "192.168.1.50:7890", "desk:7890"],
                Some(1),
            ),
            (
                "desk:9000",
                &["100.64.0.2:9000", "192.168.1.50:9000", "desk:9000"],
                Some(1),
            ),
            ("studio", &["192.168.1.60:7890", "studio:7890"], Some(2)),
            ("attic", &["192.168.1.60:7890", "attic:7890"], Some(2)),
            // The port that the host announces, unless the user chose the default.
            ("laptop", &["192.168.1.70:7900", "laptop:7890"], None),
            ("laptop:7890", &["192.168.1.70:7890", "laptop:7890"], None),
            (
                "192.168.1.70",
                &["192.168.1.70:7900", "192.168.1.70:7890"],
                None,
            ),
            ("six:9000", &["[fd00::2]:9000", "six:9000"], None),
            // May be another machine, whose certificate differs.
            (
                "office.example.com:9000",
                &["office.example.com:9000"],
                None,
            ),
            ("unknown", &["unknown:7890"], None),
        ];
        for (typed, candidates, cert) in cases {
            view.update(cx, |view, cx| view.connect(typed, None, cx));
            cx.run_until_parked();
            let target = targets.borrow_mut().pop().unwrap();
            assert_eq!(target.candidates, candidates, "{typed}");
            assert_eq!(target.pinned_cert, cert.map(|cert| [cert; 32]), "{typed}");
        }
    }

    #[gpui::test]
    fn only_a_host_that_told_its_mac_address_can_be_woken(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let host = |name: &str, cert, macs: &[&str]| ConnectedHost {
            name: name.into(),
            address: format!("{name}:7890"),
            advertised_addresses: Vec::new(),
            mac_addresses: macs.iter().map(|mac| mac.to_string()).collect(),
            device_id: DeviceIdentity::generate().device_id(),
            capabilities: Capabilities::default(),
            cert_sha256: [cert; 32],
            session_token: None,
        };
        let (view, cx) = cx.add_window_view(|_, cx| DevicesView::new(store, None, cx));
        view.update(cx, |view, cx| {
            for host in [host("old", 1, &[]), host("desk", 2, &["02:00:00:00:00:01"])] {
                view.remember(host.address.clone(), &host, cx);
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("camera-mic-0").is_some());
        assert!(cx.debug_bounds("wake-0").is_none());
        click(cx, "wake-1");
        // Machines without a network cannot send.
        let told = |view: &DevicesView| (view.done.clone(), view.error.clone());
        let (done, error) = view.read_with(cx, |view, _| told(view));
        match error {
            Some(error) => assert!(error.starts_with("Could not wake desk: "), "{error}"),
            None => assert_eq!(done.as_deref(), Some("Sent Wake-on-LAN packet to desk")),
        }
        cx.executor().advance_clock(NOTICE_TIME);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.done.clone()), None);
    }

    #[gpui::test]
    fn a_card_connects_and_its_menu_does_the_rest(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().into());
        let device = |name: &str| SavedDevice {
            name: name.into(),
            os: None,
            address: format!("{name}:7890"),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [0; 32],
            prefs: HostSessionPrefs::default(),
            custom_name: false,
        };
        let saved = [device("desk"), device("attic")];
        store.save_devices(&saved).unwrap();
        let (hosts, discovery) = tokio::sync::mpsc::unbounded_channel();
        let views = store.clone();
        let (view, cx) = cx.add_window_view(|_, cx| DevicesView::new(views, Some(discovery), cx));
        let targets = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requested = targets.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ConnectRequested(target), _| {
                requested.borrow_mut().push(target.name.clone());
            })
        });
        let press = |cx: &mut VisualTestContext, key: &'static str| {
            cx.simulate_keystrokes(key);
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
            cx.run_until_parked();
        };

        click(cx, "device-1");
        assert_eq!(*targets.borrow(), ["attic"]);

        // The buttons on a card do only what they say.
        let monitored = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requested = monitored.clone();
        let _monitored = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, MonitorRequested(target), _| {
                requested.borrow_mut().push(target.name.clone());
            })
        });
        click(cx, "camera-mic-0");
        assert_eq!(*monitored.borrow(), ["desk"]);
        assert_eq!(targets.borrow().len(), 1);

        // Neither the button nor the click that closes the menu connects.
        click(cx, "device-menu-0");
        assert!(cx.debug_bounds("menu").is_some());
        click(cx, "device-1");
        assert!(cx.debug_bounds("menu").is_none());
        click(cx, "device-menu-0");
        press(cx, "escape");
        assert!(cx.debug_bounds("menu").is_none());
        assert_eq!(targets.borrow().len(), 1);

        // Escape gave the focus back to the button. The last item comes before the first.
        press(cx, "enter");
        assert!(cx.debug_bounds("menu").is_some());
        press(cx, "down");
        press(cx, "enter");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("desk:7890"));
        press(cx, "enter");
        press(cx, "up");
        press(cx, "enter");
        assert_eq!(store.load_devices().unwrap(), [device("attic")]);

        // Those nearby come after the saved ones, and can only be connected to.
        let found = DiscoveredHostInfo {
            name: "laptop".into(),
            os: None,
            address: "laptop:7890".into(),
        };
        hosts.send(vec![found]).unwrap();
        click(cx, "device-1");
        assert_eq!(targets.borrow().last().unwrap(), "laptop");
        click(cx, "device-menu-0");
        click(cx, "remove");
        assert!(cx.debug_bounds("camera-mic-0").is_none());
        click(cx, "device-menu-0");
        assert!(cx.debug_bounds("copy-address").is_some());
        assert!(cx.debug_bounds("remove").is_none());
        assert!(cx.debug_bounds("device-1").is_none());
        assert_eq!(*targets.borrow(), ["attic", "laptop"]);
    }
}

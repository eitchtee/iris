//! Client home: quick connect, saved devices and hosts found on the network.

use gpui::{div, prelude::*, rgb, Context, Entity, EventEmitter, Subscription, Task, Window};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::client::{normalize_address, ConnectedHost};
use crate::integration::DiscoveredHostInfo;
use crate::state::{upsert_device, HostOs, SavedDevice, Store};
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

pub struct DevicesView {
    store: Store,
    address: Entity<TextInput>,
    saved: Vec<SavedDevice>,
    /// `None` when this build has no discovery.
    discovered: Option<Vec<DiscoveredHostInfo>>,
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
        };
        upsert_device(&mut self.saved, device);
        self.save(cx);
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        self.error = self
            .store
            .save_devices(&self.saved)
            .err()
            .map(|error| format!("Could not save devices: {error}"));
        cx.notify();
    }

    pub fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    fn quick_connect(&mut self, cx: &mut Context<Self>) {
        let address = self.address.read(cx).text().to_owned();
        self.connect(&address, None, cx);
    }

    fn connect(&mut self, address: &str, name: Option<String>, cx: &mut Context<Self>) {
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
            row(index == 0)
                .when(visible(device), |row| row.child(dot(theme::ONLINE)))
                .child(title_and_detail(
                    device.name.clone(),
                    device.address.clone(),
                ))
                .children(device.os.map(|os| badge(os.label())))
                .child(
                    button(("remove", index), "Remove", ButtonKind::Secondary, true)
                        .aria_description(device.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.saved.retain(|device| device.address != removed);
                            this.save(cx);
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

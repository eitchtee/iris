//! The window that asks whether an unknown device may connect.

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, Window};

use crate::host_windows::ProtectedWindow;
use crate::state::PeerInfo;
use crate::ui::{self, button, card, navigate_focus, ButtonKind};
use crate::views::host::HostView;

pub struct PairingPopup {
    host: Entity<HostView>,
    peer: PeerInfo,
    _protected: ProtectedWindow,
}

impl PairingPopup {
    pub fn new(host: Entity<HostView>, peer: PeerInfo, window: &Window) -> Self {
        Self {
            host,
            peer,
            _protected: ProtectedWindow::new(window),
        }
    }

    /// Answering closes the window.
    fn decide(&mut self, accepted: bool, cx: &mut Context<Self>) {
        let key = self.peer.public_key;
        self.host
            .update(cx, |host, cx| host.decide(key, accepted, cx));
    }

    fn block(&mut self, cx: &mut Context<Self>) {
        self.decide(false, cx);
        let peer = &self.peer;
        self.host.read(cx).block(peer.public_key, peer.name.clone());
    }
}

impl Render for PairingPopup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.peer.device_id().to_string();
        // Nothing has the focus at first, so that a key typed just now can't answer.
        ui::window_frame()
            .on_key_down(navigate_focus)
            .p_5()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Allow this device to connect?"),
            )
            .child(
                card().p_4().gap_1().child(ui::muted(self.peer.name.clone()).truncate()).child(
                    div()
                        .font_family(ui::MONOSPACE)
                        .text_size(px(22.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(id),
                ),
            )
            .child(ui::muted(
                "Allow it only if that device shows the same ID. It can then connect again without \
                 asking.",
            ))
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("block", "Block", ButtonKind::Danger, true)
                            .debug_selector(|| "block".into())
                            .on_click(cx.listener(|this, _, _, cx| this.block(cx))),
                    )
                    // Away from the answers, because it lasts.
                    .child(div().flex_1())
                    .child(
                        button("decline", "Decline", ButtonKind::Secondary, true)
                            .debug_selector(|| "decline".into())
                            .on_click(cx.listener(|this, _, _, cx| this.decide(false, cx))),
                    )
                    .child(
                        button("allow", "Allow", ButtonKind::Primary, true)
                            .debug_selector(|| "allow".into())
                            .on_click(cx.listener(|this, _, _, cx| this.decide(true, cx))),
                    ),
            )
    }
}

//! The window that shows a remote user who is connected to this device, and what they may do.

use gpui::{div, prelude::*, Context, Entity, Subscription, Window};
use iris_host::SessionPermissions;

use crate::host_windows::ProtectedWindow;
use crate::ui::{
    self, button, card, dot, navigate_focus, row, switch_row, theme, title_and_detail, ButtonKind,
};
use crate::views::host::HostView;

type Permission = fn(&mut SessionPermissions) -> &mut bool;

const PERMISSIONS: [(&str, Permission); 4] = [
    ("Keyboard & mouse", |allowed| &mut allowed.input),
    ("Clipboard", |allowed| &mut allowed.clipboard),
    ("Audio", |allowed| &mut allowed.audio),
    ("File transfer", |allowed| &mut allowed.files),
];

/// Their places in [`PERMISSIONS`].
const INPUT: usize = 0;
const AUDIO: usize = 2;

pub struct HostSessionView {
    host: Entity<HostView>,
    session_id: u64,
    _protected: ProtectedWindow,
    _subscription: Subscription,
}

impl HostSessionView {
    pub fn new(
        host: Entity<HostView>,
        session_id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            _protected: ProtectedWindow::new(window),
            _subscription: cx.observe(&host, |_, _, cx| cx.notify()),
            host,
            session_id,
        }
    }
}

impl Render for HostSessionView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.session_id;
        let mut sessions = self.host.read(cx).state().sessions.iter();
        let session = sessions.find(|session| session.session_id == id).cloned();
        // The window closes once the session is gone.
        let content = session.map(|session| {
            let mut allowed = session.permissions;
            // All that sessions of these kinds have anything to do with.
            let (only, kind) = if session.camera_monitor {
                (Some(AUDIO), Some("Camera & Mic"))
            } else if session.remote_control {
                (Some(INPUT), Some("Remote"))
            } else {
                (None, None)
            };
            let switches = PERMISSIONS.into_iter().enumerate();
            let switches = switches.filter(|(index, _)| only.is_none_or(|only| *index == only));
            let switches = switches.map(|(index, (label, permission))| {
                let on = *permission(&mut allowed);
                let first = index == 0 || only.is_some();
                switch_row(("permission", index), first, label, None, on, true)
                    .debug_selector(|| format!("permission-{index}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut permissions = session.permissions;
                        *permission(&mut permissions) = !on;
                        this.host.update(cx, |host, cx| {
                            host.set_permissions(id, permissions, cx);
                        });
                    }))
            });
            let switches = card().children(switches);
            let name = title_and_detail(session.device_name, session.device_id);
            [
                card().child(
                    row(true)
                        .child(dot(theme::ONLINE))
                        .child(name)
                        .children(kind.map(ui::muted)),
                ),
                switches,
                div().flex().justify_end().child(
                    button("disconnect", "Disconnect", ButtonKind::Danger, true)
                        .debug_selector(|| "disconnect".into())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.host.read(cx).disconnect(id)),
                        ),
                ),
            ]
        });
        ui::window_frame()
            .on_key_down(navigate_focus)
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .children(content.into_iter().flatten())
    }
}

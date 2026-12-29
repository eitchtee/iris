//! The window that shows the cameras of a host and plays its microphone.

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, prelude::*, px, rgb, size, AnyElement, Context, Div, ObjectFit, Role, Stateful,
    Subscription, Task, Window,
};
use iris_proto::protocol::CameraInfo;
use tokio::sync::mpsc;

use crate::audio::Sound;
use crate::client::{ClientCommand, ClientEvent, ConnectOptions, IrisClient};
use crate::icons;
use crate::recorder;
use crate::state::MediaTransportPref;
use crate::ui::{self, button, dot, muted, navigate_focus, theme, with_tooltip, ButtonKind};
use crate::video_surface::VideoFrameSurface;
use crate::views::devices::SessionTarget;
use crate::views::session::SessionEnv;

/// Few, so that a slow window or connection skips pictures instead of falling behind.
const BUFFER: usize = 8;
const TOAST_TIME: Duration = Duration::from_secs(4);
/// The host sends 50 packets of sound a second.
const SILENT_AFTER: Duration = Duration::from_secs(1);
/// Longer than the host needs to open a camera again in another size.
const STILL_AFTER: Duration = Duration::from_secs(5);

pub fn monitor_title(host_name: &str) -> String {
    format!("Camera & Mic — {host_name}")
}

enum Phase {
    Connecting,
    AwaitingApproval {
        host_name: String,
    },
    /// `None` until the host has listed its cameras.
    Live(Option<Vec<Camera>>),
    Reconnecting {
        attempt: u32,
        reason: String,
    },
    Ended(String),
}

struct Camera {
    info: CameraInfo,
    /// The newest, and when it came.
    picture: Option<(VideoFrameSurface, Instant)>,
}

/// From the decoding thread to the UI.
enum Update {
    Client(ClientEvent),
    Picture(u8, VideoFrameSurface),
    /// Some sound was played.
    Heard,
    SoundError(String),
}

pub struct CameraMonitorView {
    env: Rc<SessionEnv>,
    target: SessionTarget,
    phase: Phase,
    client: IrisClient,
    /// IDs of the cameras that the user turned off. They stay so when the connection comes back.
    off: HashSet<String>,
    /// ID of the camera that is shown alone.
    solo: Option<String>,
    /// Followed by the thread that plays the sound.
    muted: Arc<AtomicBool>,
    /// When there was sound last.
    heard: Option<Instant>,
    toast: Option<(String, Task<()>)>,
    _updates: Task<()>,
    _closed: Subscription,
    _sleep: Subscription,
}

impl CameraMonitorView {
    pub fn new(
        env: Rc<SessionEnv>,
        target: SessionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let muted = Arc::default();
        let connection = connect(&env, &target, &muted, window, cx);
        Self::with_connection(env, target, muted, connection, window, cx)
    }

    fn with_connection(
        env: Rc<SessionEnv>,
        target: SessionTarget,
        muted: Arc<AtomicBool>,
        (client, updates): (IrisClient, Task<()>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            env,
            target,
            phase: Phase::Connecting,
            client,
            off: HashSet::new(),
            solo: None,
            muted,
            heard: None,
            toast: None,
            _updates: updates,
            // Not left to the release of the view, which waits for the OS to let go of the window.
            _closed: cx.on_window_closed({
                let (view, window) = (cx.weak_entity(), window.window_handle().window_id());
                move |cx, closed| {
                    if closed == window {
                        let _ = view.update(cx, |this, cx| {
                            this.client.send(ClientCommand::Disconnect);
                            this.set_phase(Phase::Ended("Closed".into()), None, cx);
                        });
                    }
                }
            }),
            // As in a session.
            _sleep: cx.on_system_sleep({
                let view = cx.weak_entity();
                move |cx| {
                    let _ = view.update(cx, |this, _| this.client.send(ClientCommand::Disconnect));
                }
            }),
        }
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        (self.client, self._updates) = connect(&self.env, &self.target, &self.muted, window, cx);
        self.set_phase(Phase::Connecting, Some(window), cx);
    }

    fn cameras(&self) -> &[Camera] {
        match &self.phase {
            Phase::Live(Some(cameras)) => cameras,
            _ => &[],
        }
    }

    /// Frees the pictures of the phase before.
    fn set_phase(&mut self, phase: Phase, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.heard = None;
        if let Phase::Live(Some(cameras)) = std::mem::replace(&mut self.phase, phase) {
            for (picture, _) in cameras.into_iter().filter_map(|camera| camera.picture) {
                picture.drop_in(window.as_deref_mut(), cx);
            }
        }
        cx.notify();
    }

    fn handle_update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let phase = match update {
            Update::Picture(index, picture) => return self.show(index, picture, window, cx),
            Update::Heard => {
                // The one before the user muted it may come late.
                if !self.muted.load(Relaxed) && self.heard.replace(Instant::now()).is_none() {
                    cx.notify();
                }
                return;
            }
            Update::SoundError(error) => return self.show_toast(error, cx),
            Update::Client(ClientEvent::Pong { .. }) => return self.forget_old(window, cx),
            Update::Client(ClientEvent::AwaitingApproval { host_name, .. }) => {
                Phase::AwaitingApproval { host_name }
            }
            Update::Client(ClientEvent::Connected(host)) => {
                window.set_window_title(&monitor_title(&host.name));
                self.target.name = host.name;
                // A later reconnect must reach this same host.
                self.target.pinned_cert = Some(host.cert_sha256);
                Phase::Live(None)
            }
            Update::Client(ClientEvent::Cameras(cameras)) => {
                let cameras = cameras.into_iter().map(|info| Camera {
                    info,
                    picture: None,
                });
                Phase::Live(Some(cameras.collect()))
            }
            Update::Client(ClientEvent::Reconnecting { attempt, reason }) => {
                Phase::Reconnecting { attempt, reason }
            }
            Update::Client(ClientEvent::Disconnected(reason)) => Phase::Ended(reason),
            Update::Client(_) => return,
        };
        self.set_phase(phase, Some(window), cx);
        self.watch();
    }

    /// Tells the host what to send, once it has said what there is.
    fn watch(&self) {
        let Phase::Live(Some(cameras)) = &self.phase else {
            return;
        };
        let ids = cameras.iter().map(|camera| &camera.info.id);
        self.client.send(ClientCommand::SetCameraMonitor {
            camera_ids: ids.filter(|id| !self.off.contains(*id)).cloned().collect(),
            listen_mic: !self.muted.load(Relaxed),
        });
    }

    fn show(
        &mut self,
        index: u8,
        picture: VideoFrameSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Phase::Live(Some(cameras)) = &mut self.phase else {
            return;
        };
        let camera = cameras.get_mut(usize::from(index));
        // One that was turned off may still have had a picture on its way.
        let Some(camera) = camera.filter(|camera| !self.off.contains(&camera.info.id)) else {
            return;
        };
        if let Some((old, _)) = camera.picture.replace((picture, Instant::now())) {
            old.drop_in(Some(window), cx);
        }
        cx.notify();
    }

    /// What has stopped must not look live. Runs every second.
    fn forget_old(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.heard.take_if(|last| last.elapsed() > SILENT_AFTER);
        if let Phase::Live(Some(cameras)) = &mut self.phase {
            for camera in cameras {
                let old = camera
                    .picture
                    .take_if(|(_, came)| came.elapsed() > STILL_AFTER);
                if let Some((old, _)) = old {
                    old.drop_in(Some(window), cx);
                }
            }
        }
        cx.notify();
    }

    fn toggle_camera(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.off.remove(id) {
            self.off.insert(id.into());
            self.solo.take_if(|solo| solo == id);
            if let Phase::Live(Some(cameras)) = &mut self.phase {
                let mut cameras = cameras.iter_mut();
                let camera = cameras.find(|camera| camera.info.id == id);
                if let Some((old, _)) = camera.and_then(|camera| camera.picture.take()) {
                    old.drop_in(Some(window), cx);
                }
            }
        }
        self.watch();
        cx.notify();
    }

    fn toggle_solo(&mut self, id: &str, cx: &mut Context<Self>) {
        self.solo = match self.solo.take() {
            None => Some(id.into()),
            Some(_) => None,
        };
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        self.muted.fetch_not(Relaxed);
        self.heard = None;
        self.watch();
        cx.notify();
    }

    /// The camera that is alone, or all that are on.
    fn visible(&self) -> Vec<&Camera> {
        let on = |camera: &&Camera| !self.off.contains(&camera.info.id);
        let on: Vec<_> = self.cameras().iter().filter(on).collect();
        let solo = on
            .iter()
            .find(|camera| self.solo.as_ref() == Some(&camera.info.id));
        solo.map_or(on.clone(), |camera| vec![*camera])
    }

    fn picture_to_save(&self) -> Option<&VideoFrameSurface> {
        let mut pictures = self.visible().into_iter();
        pictures.find_map(|camera| Some(&camera.picture.as_ref()?.0))
    }

    fn take_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(picture) = self.picture_to_save().cloned() else {
            return;
        };
        let saving = cx.background_executor().spawn(async move {
            recorder::save_screenshot(&picture.to_rgba()?, &recorder::screenshot_folder()?)
        });
        cx.spawn(async move |this, cx| {
            let text = match saving.await {
                Ok(path) => {
                    let name = path.file_name().unwrap_or_default();
                    format!("Saved snapshot: {}", name.to_string_lossy())
                }
                Err(error) => format!("Could not save the snapshot: {error}"),
            };
            let _ = this.update(cx, |this, cx| this.show_toast(text, cx));
        })
        .detach();
    }

    fn show_toast(&mut self, text: String, cx: &mut Context<Self>) {
        let hide = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.toast = None;
                cx.notify();
            });
        });
        self.toast = Some((text, hide));
        cx.notify();
    }

    /// What the user waits for, or why there is nothing to see.
    fn status(&self, cx: &mut Context<Self>) -> Option<Div> {
        let name = &self.target.name;
        let mut ids = Vec::new();
        let (title, detail) = match &self.phase {
            Phase::Connecting | Phase::Live(None) => (
                format!("Connecting to {name}…"),
                self.target.address.clone(),
            ),
            Phase::AwaitingApproval { host_name } => {
                let id = self.env.identity.device_id().to_string();
                ids.push(("This device's ID".into(), id));
                (
                    format!("Approve this device on {host_name}"),
                    "The request there must show the same ID.".into(),
                )
            }
            Phase::Reconnecting { attempt, reason } => (
                format!("Reconnecting to {name}… (attempt {attempt})"),
                reason.clone(),
            ),
            Phase::Ended(reason) => (format!("Not connected to {name}"), reason.clone()),
            Phase::Live(Some(cameras)) if cameras.is_empty() => {
                ("No webcams found on this host".into(), String::new())
            }
            Phase::Live(_) if self.visible().is_empty() => {
                ("All cameras are off".into(), String::new())
            }
            Phase::Live(_) => return None,
        };
        let ended = matches!(self.phase, Phase::Ended(_));
        let actions = div()
            .flex()
            .gap_2()
            .mt_4()
            .when(ended, |actions| {
                let reconnect = cx.listener(|this, _, window, cx| this.reconnect(window, cx));
                actions.child(
                    button("reconnect", "Reconnect", ButtonKind::Primary, true)
                        .debug_selector(|| "reconnect".into())
                        .on_click(reconnect),
                )
            })
            .child(
                button(
                    "leave",
                    if ended { "Close" } else { "Cancel" },
                    ButtonKind::Secondary,
                    true,
                )
                .on_click(|_, window, _| window.remove_window()),
            );
        let live = matches!(self.phase, Phase::Live(Some(_)));
        let path = match self.phase {
            Phase::Ended(_) => Some(icons::UNPLUG),
            Phase::Live(Some(_)) => Some(icons::CAMERA),
            _ => None,
        };
        // The bar below has its own actions while live.
        Some(ui::status(path, title, detail, ids).when(!live, |status| status.child(actions)))
    }

    fn grid(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let visible = self.visible();
        let room = window.viewport_size();
        let side = (visible.len() as f32).sqrt();
        let columns = if room.width > room.height {
            side.ceil()
        } else {
            side.floor()
        };
        let mut tiles = visible.into_iter().map(|camera| self.tile(camera, cx));
        let mut rows = Vec::new();
        loop {
            let row: Vec<_> = tiles.by_ref().take(columns.max(1.) as usize).collect();
            if row.is_empty() {
                break;
            }
            rows.push(div().flex().flex_1().min_h_0().gap_2().children(row));
        }
        div().flex().flex_col().size_full().gap_2().children(rows)
    }

    fn tile(&self, camera: &Camera, cx: &mut Context<Self>) -> Stateful<Div> {
        let CameraInfo { id, name, .. } = &camera.info;
        let picture = camera.picture.as_ref().map(|(picture, _)| picture.clone());
        let content = match picture {
            Some(picture) => canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let (width, height) = picture.size();
                    let picture_size = size((width as i32).into(), (height as i32).into());
                    let target = ObjectFit::Contain.get_bounds(bounds, picture_size);
                    picture.paint(target, window);
                },
            )
            .size_full()
            .into_any_element(),
            None => muted("Waiting for the picture…").into_any_element(),
        };
        let clicked = id.clone();
        div()
            .id(format!("camera-{id}"))
            .debug_selector(|| format!("camera-{id}"))
            .role(Role::Button)
            .aria_label(name.clone())
            .aria_description(if self.solo.is_some() {
                "Show all cameras"
            } else {
                "Show only this camera"
            })
            .tab_index(0)
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded_lg()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(0x000000))
            .cursor_pointer()
            .focus_visible(|style| style.border_color(rgb(0xFFFFFF)))
            .child(content)
            .child(
                div()
                    .absolute()
                    .left_2()
                    .bottom_2()
                    .child(ui::badge(name.clone())),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_solo(&clicked, cx)))
    }

    fn bar(&self, cx: &mut Context<Self>) -> Div {
        let chips = self.cameras().iter().map(|camera| {
            let CameraInfo { id, name, .. } = &camera.info;
            let on = !self.off.contains(id);
            let clicked = id.clone();
            chip(format!("chip-{id}"), name.clone(), None, on).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.toggle_camera(&clicked, window, cx);
                },
            ))
        });
        let listening = !self.muted.load(Relaxed);
        let (state, color) = match (listening, self.heard) {
            (false, _) => ("Host Mic", theme::FAINT),
            (true, None) => ("Host Mic: no sound yet", theme::WARNING),
            (true, Some(_)) => ("Host Mic: live", theme::ONLINE),
        };
        let color = listening.then_some(color);
        let mic = chip("host-mic".into(), state.into(), color, listening)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mic(cx)));
        let can_save = self.picture_to_save().is_some();
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().flex().flex_1().flex_wrap().gap_2().children(chips))
            .child(mic)
            .child(
                button("snapshot", "Snapshot", ButtonKind::Secondary, can_save)
                    .h(px(36.))
                    .debug_selector(|| "snapshot".into())
                    .when(can_save, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| this.take_snapshot(cx)))
                    }),
            )
            .child(
                button("disconnect", "Disconnect", ButtonKind::Danger, true)
                    .h(px(36.))
                    .debug_selector(|| "disconnect".into())
                    .on_click(|_, window, _| window.remove_window()),
            )
    }
}

/// Something that the user turns on and off. `status` is the color of a dot.
fn chip(id: String, label: String, status: Option<u32>, on: bool) -> Stateful<Div> {
    let (text, hint) = if on {
        (theme::TEXT, "Turn off")
    } else {
        (theme::MUTED, "Turn on")
    };
    let chip = button(id.clone(), label, ButtonKind::Secondary, true)
        .debug_selector(|| id)
        .role(Role::Switch)
        .aria_toggled(on.into())
        .h(px(36.))
        .gap_2()
        .text_color(rgb(text))
        .children(status.map(dot))
        .child(ui::switch(on));
    with_tooltip(chip, hint)
}

impl Render for CameraMonitorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyElement = match self.status(cx) {
            Some(status) => status.into_any_element(),
            None => self.grid(window, cx).into_any_element(),
        };
        let bar = matches!(self.phase, Phase::Live(Some(_))).then(|| self.bar(cx));
        let toast = self.toast.as_ref().map(|(text, _)| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(64.))
                .flex()
                .justify_center()
                .child(ui::notice(text.clone(), theme::BORDER))
        });
        ui::window_frame()
            .on_key_down(navigate_focus)
            .relative()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(div().flex_1().min_h_0().child(content))
            .children(bar)
            .children(toast)
    }
}

fn connect(
    env: &SessionEnv,
    target: &SessionTarget,
    muted: &Arc<AtomicBool>,
    window: &mut Window,
    cx: &mut Context<CameraMonitorView>,
) -> (IrisClient, Task<()>) {
    let (events, received) = mpsc::channel(BUFFER);
    let (updates, mut pending) = mpsc::channel(BUFFER);
    let options = ConnectOptions {
        addresses: target.candidates.clone(),
        identity: env.identity.clone(),
        device_name: env.device_name.clone(),
        pinned_cert: target.pinned_cert,
        media_transport: MediaTransportPref::Tcp,
        camera_monitor: true,
    };
    let client = IrisClient::connect(&env.runtime, options, events);
    let muted = muted.clone();
    std::thread::spawn(move || pump(received, &muted, &updates));
    let updates = cx.spawn_in(window, async move |this, cx| {
        while let Some(update) = pending.recv().await {
            let handled = this.update_in(cx, |this, window, cx| {
                this.handle_update(update, window, cx);
            });
            if handled.is_err() {
                return;
            }
        }
    });
    (client, updates)
}

/// Decodes pictures and plays sound, and passes everything else on.
fn pump(
    mut events: mpsc::Receiver<ClientEvent>,
    muted: &Arc<AtomicBool>,
    updates: &mpsc::Sender<Update>,
) {
    let mut sound = Sound::new(muted.clone());
    while let Some(event) = events.blocking_recv() {
        let update = match event {
            ClientEvent::CameraFrame { index, jpeg } => {
                // Skipped if the window is busy, and if it is damaged. The next one comes soon.
                if updates.capacity() > 0 {
                    if let Ok(picture) = decode(&jpeg) {
                        let _ = updates.try_send(Update::Picture(index, picture));
                    }
                }
                continue;
            }
            ClientEvent::HostMic(pcm) => match sound.play(&to_packet(&pcm)) {
                Ok(()) => {
                    let _ = updates.try_send(Update::Heard);
                    continue;
                }
                Err(error) => Update::SoundError(error),
            },
            event => Update::Client(event),
        };
        if updates.blocking_send(update).is_err() {
            return;
        }
    }
}

fn decode(jpeg: &[u8]) -> Result<VideoFrameSurface, String> {
    let picture = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg);
    let mut picture = picture.map_err(|error| error.to_string())?.into_rgba8();
    for pixel in picture.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    VideoFrameSurface::from_bgra(picture.width(), picture.height(), picture.into_raw())
}

/// Mono samples as a packet of uncompressed stereo, which [`Sound`] takes.
fn to_packet(mono: &[u8]) -> Vec<u8> {
    let samples = mono.as_chunks::<2>().0;
    let stereo = samples.iter().flat_map(|&[a, b]| [a, b, a, b]);
    std::iter::once(1).chain(stereo).collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use iris_proto::auth::DeviceIdentity;

    use super::*;
    use crate::state::Store;
    use crate::toolbar_prefs::ToolbarPrefsStore;

    type Commands = mpsc::UnboundedReceiver<ClientCommand>;

    /// A view without a connection.
    fn open(
        cx: &mut TestAppContext,
    ) -> (Entity<CameraMonitorView>, Commands, &mut VisualTestContext) {
        // Nothing runs on it.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        // There is no such folder.
        let folder = Path::new("no-such-folder");
        let env = Rc::new(SessionEnv {
            runtime: runtime.handle().clone(),
            identity: DeviceIdentity::generate(),
            device_name: "laptop".into(),
            decoder: None,
            files: None,
            toolbar: cx.new(|_| ToolbarPrefsStore::load(folder)),
            store: Store::at(folder.into()),
        });
        let target = SessionTarget {
            name: "desk".into(),
            address: "desk:7890".into(),
            candidates: Vec::new(),
            pinned_cert: None,
        };
        let (client, commands) = IrisClient::for_test();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let connection = (client, Task::ready(()));
            CameraMonitorView::with_connection(env, target, Arc::default(), connection, window, cx)
        });
        (view, commands, cx)
    }

    fn update(view: &Entity<CameraMonitorView>, update: Update, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.handle_update(update, window, cx)
        });
        cx.run_until_parked();
    }

    fn list(ids: &[&str]) -> Update {
        let cameras = ids.iter().map(|id| CameraInfo {
            id: id.to_string(),
            name: id.to_string(),
            width: 0,
            height: 0,
        });
        Update::Client(ClientEvent::Cameras(cameras.collect()))
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    /// What the host was told last.
    fn watched(commands: &mut Commands) -> (Vec<String>, bool) {
        let mut last = None;
        while let Ok(command) = commands.try_recv() {
            last = Some(command);
        }
        match last {
            Some(ClientCommand::SetCameraMonitor {
                camera_ids,
                listen_mic,
            }) => (camera_ids, listen_mic),
            other => panic!("{other:?}"),
        }
    }

    fn picture() -> VideoFrameSurface {
        VideoFrameSurface::from_bgra(1, 1, vec![0, 0, 0, 255]).unwrap()
    }

    #[gpui::test]
    fn cameras_show_together_or_alone_and_turn_off(cx: &mut TestAppContext) {
        let (view, mut commands, cx) = open(cx);
        update(&view, list(&["a", "b"]), cx);
        assert_eq!(watched(&mut commands), (vec!["a".into(), "b".into()], true));
        assert!(!view.read_with(cx, |view, _| view.picture_to_save().is_some()));
        for index in [0, 1, 7] {
            update(&view, Update::Picture(index, picture()), cx);
        }
        assert!(cx.debug_bounds("camera-a").is_some() && cx.debug_bounds("camera-b").is_some());

        click("camera-b", cx);
        assert!(cx.debug_bounds("camera-a").is_none());
        click("camera-b", cx);
        assert!(cx.debug_bounds("camera-a").is_some());

        // The one that was alone.
        click("camera-a", cx);
        click("chip-a", cx);
        assert!(cx.debug_bounds("camera-a").is_none());
        assert!(cx.debug_bounds("camera-b").is_some());
        assert_eq!(watched(&mut commands), (vec!["b".into()], true));
        // It was on its way.
        update(&view, Update::Picture(0, picture()), cx);
        view.read_with(cx, |view, _| assert!(view.cameras()[0].picture.is_none()));

        click("host-mic", cx);
        assert_eq!(watched(&mut commands), (vec!["b".into()], false));
        update(&view, Update::Heard, cx);
        assert!(view.read_with(cx, |view, _| view.heard.is_none()));

        // The host has forgotten it, and now has another camera.
        let reason = "gone".into();
        let lost = ClientEvent::Reconnecting { attempt: 1, reason };
        update(&view, Update::Client(lost), cx);
        assert!(cx.debug_bounds("host-mic").is_none());
        update(&view, list(&["c", "a", "b"]), cx);
        assert_eq!(
            watched(&mut commands),
            (vec!["c".into(), "b".into()], false)
        );
    }

    #[gpui::test]
    fn hosts_without_cameras_can_still_be_heard_until_the_window_closes(cx: &mut TestAppContext) {
        let (view, mut commands, cx) = open(cx);
        update(&view, list(&[]), cx);
        assert_eq!(watched(&mut commands), (vec![], true));
        update(&view, Update::Heard, cx);
        assert!(view.read_with(cx, |view, _| view.heard.is_some()));
        click("disconnect", cx);
        assert!(cx.windows().is_empty());
        assert_eq!(commands.try_recv(), Ok(ClientCommand::Disconnect));
    }

    #[test]
    fn pictures_and_sound_become_what_the_app_paints_and_plays() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&[255, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let red = decode(&jpeg).unwrap().to_rgba().unwrap();
        let [r, g, b, a] = red.get_pixel(0, 0).0;
        assert!(r > 250 && g < 5 && b < 5 && a == 255);
        assert!(decode(b"no picture").is_err());

        let mut decoder = iris_decode::audio::PacketDecoder::default();
        let pcm = decoder.decode(&to_packet(&[0, 0x40, 0, 0xC0])).unwrap();
        assert_eq!(pcm, [0.5, 0.5, -0.5, -0.5]);
    }
}

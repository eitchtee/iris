//! A connection that gets this computer's cameras and microphone, and nothing else.

use std::{
    any::Any,
    collections::BTreeMap,
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError},
        Arc, Weak,
    },
    time::{Duration, Instant},
};

use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures_util::StreamExt;
use iris_proto::{
    frame::BinaryFrame,
    protocol::{AuthStatus, CameraInfo, ClientHello, ControlMessage},
};
use tokio::{
    sync::{mpsc, watch},
    time::{interval, timeout},
};

use crate::{
    server::Host,
    session::{json, register, unregister, write, Ended, PAUSED, SILENCE_TIMEOUT, TICK},
    HostBackend, SessionPermissions,
};

const DISABLED: &str = "Camera and microphone monitoring is disabled on this host.";
/// How long to leave a camera or microphone alone that doesn't work.
const RETRY: Duration = Duration::from_secs(10);
/// The most pixels of one camera, and of each if there are more.
const ONE: (u32, u32) = (1280, 720);
const SEVERAL: (u32, u32) = (640, 480);

/// What the client wants to see and hear.
#[derive(Clone, Default)]
struct Wish {
    camera_ids: Vec<String>,
    mic: bool,
}

enum Order {
    List,
    Watch(Wish),
}

/// Unlisted, and its devices released, however the session ends.
struct Monitor {
    id: u64,
    host: Arc<Host>,
    allowed: watch::Receiver<SessionPermissions>,
    out: mpsc::Sender<Message>,
    /// To the thread that has the devices. It releases them once this is dropped.
    orders: Sender<Order>,
    started: bool,
    wish: Wish,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        unregister(&self.host, self.id);
    }
}

pub(crate) async fn serve(host: Arc<Host>, socket: WebSocket, client: ClientHello) -> Ended {
    let (sink, mut incoming) = socket.split();
    let (out, out_rx) = mpsc::channel(64);
    // Short, so that a slow connection skips pictures and sound instead of piling them up.
    // shortcut: the cameras share it, so one can crowd out others on a slow connection. Give each its
    // own place if that shows.
    let (video, video_rx) = mpsc::channel(4);
    let (audio, audio_rx) = mpsc::channel(10);
    // The rest never applies here, and the token for files is never sent.
    let (permissions, mut allowed) = watch::channel(SessionPermissions {
        input: false,
        clipboard: false,
        audio: true,
        files: false,
    });
    let (id, _) = register(&host, &client, permissions, mpsc::channel(1).0, true);
    let (orders, taken) = channel();
    let mut monitor = Monitor {
        id,
        host: host.clone(),
        allowed: allowed.clone(),
        out,
        orders,
        started: false,
        wish: Wish::default(),
    };
    let backend = host.backend.clone();
    // Weak, because the writer finishes once the session has dropped its sender.
    let answers = monitor.out.downgrade();
    tokio::task::spawn_blocking(move || {
        Devices {
            backend: &*backend,
            answers,
            video,
            audio,
            cameras: Vec::new(),
            wish: Wish::default(),
            running: BTreeMap::new(),
            failed: BTreeMap::new(),
        }
        .run(taken);
    });
    let writer = tokio::spawn(write(
        sink,
        out_rx,
        Some(audio_rx),
        video_rx,
        Arc::default(),
        allowed.clone(),
        watch::channel(Default::default()).1,
        Arc::default(),
    ));

    let mut permitted = host.camera_monitor.subscribe();
    let why: Result<(), Ended> = async {
        // Either may have changed between the handshake and becoming live.
        if !host.trust.is_trusted(&client.public_key) {
            return Err("unpaired".into());
        }
        if !host.is_sharing() {
            return Err(PAUSED.into());
        }
        monitor.send(&ControlMessage::AuthResult {
            status: AuthStatus::Accepted,
            session_token: None,
            reason: None,
        })?;
        let mut tick = interval(TICK);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                biased;
                _ = host.cancel.cancelled() => return Err("the host is stopping".into()),
                changed = allowed.changed() => {
                    changed.map_err(|_| "disconnected by the user")?;
                    monitor.watch();
                }
                // Not before the client has asked, or it could miss the answer.
                _ = permitted.wait_for(|on| !on), if monitor.started => {
                    monitor.send(&ControlMessage::Error { message: DISABLED.into() })?;
                    return Err(DISABLED.into());
                }
                _ = tick.tick() => {
                    if heard.elapsed() > SILENCE_TIMEOUT {
                        return Err("the connection was lost".into());
                    }
                    if !host.trust.is_trusted(&client.public_key) {
                        return Err("unpaired".into());
                    }
                }
                message = incoming.next() => {
                    heard = Instant::now();
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            monitor.control(serde_json::from_str(&text).map_err(|e| e.to_string())?)?;
                        }
                        // Input, which nobody here takes.
                        Some(Ok(_)) => {}
                        Some(Err(e)) => return Err(e.to_string()),
                        None => return Err("closed by the client".into()),
                    }
                }
            }
        }
    }
    .await;
    // Closes the channels, after which the writer says goodbye.
    drop(monitor);
    let abort = writer.abort_handle();
    if timeout(Duration::from_secs(1), writer).await.is_err() {
        abort.abort();
    }
    // Hanging up with something unread would take the last message from the client.
    let rest = async { while let Some(Ok(_)) = incoming.next().await {} };
    let _ = timeout(Duration::from_secs(1), rest).await;
    why.err().unwrap_or_default()
}

impl Monitor {
    fn send(&self, message: &ControlMessage) -> Result<(), Ended> {
        self.out
            .try_send(Message::Text(json(message)?.into()))
            .map_err(|_| "the client stopped reading".into())
    }

    fn control(&mut self, message: ControlMessage) -> Result<(), Ended> {
        match message {
            ControlMessage::Ping { client_ts_us } => self.send(&ControlMessage::Pong {
                client_ts_us,
                server_ts_us: self.host.started.elapsed().as_micros() as u64,
            })?,
            ControlMessage::StartCameraMonitor => {
                self.started = true;
                self.order(Order::List);
            }
            ControlMessage::SetCameraMonitor {
                camera_ids,
                listen_mic,
            } if self.started => {
                self.wish = Wish {
                    camera_ids,
                    mic: listen_mic,
                };
                self.watch();
            }
            _ => log::debug!("ignored a message that is not for a camera monitor"),
        }
        Ok(())
    }

    fn watch(&self) {
        let mut wish = self.wish.clone();
        wish.mic &= self.allowed.borrow().audio;
        self.order(Order::Watch(wish));
    }

    fn order(&self, order: Order) {
        // The session is about to end otherwise.
        if *self.host.camera_monitor.borrow() {
            let _ = self.orders.send(order);
        }
    }
}

/// The microphone, or the camera at this place in the list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Mic,
    Camera(u8),
}

struct Running {
    /// Of a camera.
    max: (u32, u32),
    /// Gone once the device has stopped by itself.
    alive: Weak<()>,
    _device: Box<dyn Any + Send>,
}

/// Opens and closes devices on a thread of its own, because that takes a while.
struct Devices<'a> {
    backend: &'a dyn HostBackend,
    answers: mpsc::WeakSender<Message>,
    video: mpsc::Sender<BinaryFrame>,
    audio: mpsc::Sender<BinaryFrame>,
    cameras: Vec<CameraInfo>,
    wish: Wish,
    running: BTreeMap<Source, Running>,
    /// What could not be opened, and when.
    failed: BTreeMap<Source, Instant>,
}

impl Devices<'_> {
    fn run(mut self, orders: Receiver<Order>) {
        loop {
            // Looks for orders after each device, so that the end of the session is noticed in between.
            let more = self.open_next();
            let order = if more {
                orders
                    .try_recv()
                    .map_err(|e| e == TryRecvError::Disconnected)
            } else {
                let order = orders.recv_timeout(RETRY);
                order.map_err(|e| e == RecvTimeoutError::Disconnected)
            };
            match order {
                Ok(Order::List) => self.list(),
                Ok(Order::Watch(wish)) => {
                    self.wish = wish;
                    self.failed.clear();
                }
                Err(true) => return,
                Err(false) => {}
            }
        }
    }

    fn list(&mut self) {
        // They are known by their places in the list before.
        self.running.clear();
        self.cameras = self.backend.cameras().unwrap_or_else(|e| {
            log::warn!("cannot list the cameras: {e}");
            Vec::new()
        });
        self.cameras.truncate(usize::from(u8::MAX) + 1);
        let message = json(&ControlMessage::Cameras {
            cameras: self.cameras.clone(),
        });
        if let (Some(out), Ok(text)) = (self.answers.upgrade(), message) {
            let _ = out.try_send(Message::Text(text.into()));
        }
    }

    /// What should run now, with the size of its pictures.
    fn wanted(&self) -> BTreeMap<Source, (u32, u32)> {
        let watched = (0..=u8::MAX)
            .zip(&self.cameras)
            .filter(|(_, camera)| self.wish.camera_ids.contains(&camera.id));
        let watched: Vec<_> = watched.map(|(index, _)| Source::Camera(index)).collect();
        let max = if watched.len() > 1 { SEVERAL } else { ONE };
        let mic = self.wish.mic.then_some(Source::Mic);
        mic.into_iter().chain(watched).map(|s| (s, max)).collect()
    }

    /// Closes what is not wanted, and opens one device that is. Returns whether there may be more.
    fn open_next(&mut self) -> bool {
        let wanted = self.wanted();
        self.running.retain(|source, running| {
            running.alive.strong_count() > 0
                && wanted
                    .get(source)
                    .is_some_and(|max| *source == Source::Mic || *max == running.max)
        });
        self.failed.retain(|_, since| since.elapsed() < RETRY);
        let next = wanted.into_iter().find(|(source, _)| {
            !self.running.contains_key(source) && !self.failed.contains_key(source)
        });
        let Some((source, max)) = next else {
            return false;
        };
        let token = Arc::new(());
        let alive = Arc::downgrade(&token);
        let opened = match source {
            Source::Mic => {
                let audio = self.audio.clone();
                self.backend.open_host_mic(Box::new(move |data: Bytes| {
                    let _alive = &token;
                    let _ = audio.try_send(BinaryFrame::HostMic { data });
                }))
            }
            Source::Camera(index) => {
                let video = self.video.clone();
                let on_frame = Box::new(move |jpeg: Bytes| {
                    let _alive = &token;
                    let _ = video.try_send(BinaryFrame::CameraFrame { index, jpeg });
                });
                let id = &self.cameras[usize::from(index)].id;
                self.backend.open_camera(id, max, on_frame)
            }
        };
        match opened {
            Ok(device) => {
                let running = Running {
                    max,
                    alive,
                    _device: device,
                };
                self.running.insert(source, running);
            }
            Err(e) => {
                log::warn!("cannot open a camera or the microphone: {e}");
                self.failed.insert(source, Instant::now());
            }
        }
        true
    }
}

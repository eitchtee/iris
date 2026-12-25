//! The seam between the server and the machine it runs on.

use std::{
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use iris_proto::protocol::{Capabilities, ClipboardContent, DisplayInfo, FollowMode, InputEvent};
use iris_voxl::encoder_trait::FrameFormat;

/// What sessions do to the host machine. Sessions share one backend.
///
/// Every method except [`open_display`](Self::open_display) is called from async code, so it
/// must return quickly.
pub trait HostBackend: Send + Sync {
    /// The features this backend makes work, on top of those the server provides itself.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// The displays to offer, the primary one first.
    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        iris_voxl::displays::list_displays()
    }

    /// Starts capturing a display. Runs on a thread of its own.
    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String>;

    /// The ID of the display `mode` points at now, if the backend can tell.
    fn followed_display(&self, _mode: FollowMode) -> Option<String> {
        None
    }

    /// Applies input that the session's input mode allows. `display` is the streamed one, which
    /// absolute positions (already clamped) refer to.
    fn input(&self, event: InputEvent, display: Option<&DisplayInfo>);

    fn set_clipboard(&self, content: ClipboardContent);

    fn send_sas(&self);

    fn wake_display(&self);
}

/// A picture of the display. Both sides must be even.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub format: FrameFormat,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<CapturedPlane>,
    pub timestamp_us: u64,
}

#[derive(Debug, Clone)]
pub struct CapturedPlane {
    pub data: Bytes,
    /// Bytes from one row to the next.
    pub stride: usize,
}

pub trait FrameSource: Send {
    /// Waits for the next frame. `None` means nothing changed for a while; return it at least
    /// every few hundred milliseconds, so that an unwanted stream can stop.
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String>;
}

/// Lists the real displays, but streams a grey picture and only logs everything else: OS
/// capture and input injection are not connected yet.
#[derive(Debug, Default)]
pub struct DefaultBackend;

impl HostBackend for DefaultBackend {
    fn open_display(&self, display: &DisplayInfo) -> Result<Box<dyn FrameSource>, String> {
        log::warn!("no screen capture: streaming a blank {}", display.name);
        Ok(Box::new(BlankSource::new(display.width, display.height)))
    }

    fn input(&self, event: InputEvent, _: Option<&DisplayInfo>) {
        // Not the event itself, which may be part of a password.
        log::trace!("ignored {:?}", std::mem::discriminant(&event));
    }

    fn set_clipboard(&self, _: ClipboardContent) {
        log::debug!("ignored a clipboard update");
    }

    fn send_sas(&self) {
        log::warn!("Ctrl+Alt+Del requested, which this host cannot send yet");
    }

    fn wake_display(&self) {
        log::warn!("display wake requested, which this host cannot do yet");
    }
}

/// A grey picture, 30 times a second.
struct BlankSource {
    frame: CapturedFrame,
    started: Instant,
}

impl BlankSource {
    fn new(width: u32, height: u32) -> Self {
        let (width, height) = ((width & !1).max(2), (height & !1).max(2));
        let (w, h) = (width as usize, height as usize);
        let plane = |stride: usize, rows: usize| CapturedPlane {
            data: vec![128; stride * rows].into(),
            stride,
        };
        Self {
            frame: CapturedFrame {
                format: FrameFormat::I420,
                width,
                height,
                planes: vec![plane(w, h), plane(w / 2, h / 2), plane(w / 2, h / 2)],
                timestamp_us: 0,
            },
            started: Instant::now(),
        }
    }
}

impl FrameSource for BlankSource {
    fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        thread::sleep(Duration::from_millis(33));
        self.frame.timestamp_us = self.started.elapsed().as_micros() as u64;
        Ok(Some(self.frame.clone()))
    }
}

//! The machine's clipboard, as clients see it: text or a PNG image.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use iris_proto::protocol::ClipboardContent;

#[cfg(target_os = "macos")]
use crate::mac::desktop as os;
#[cfg(windows)]
use crate::win::desktop as os;

const POLL: Duration = Duration::from_millis(250);
/// As for images: what fits in one message to a client.
const MAX_TEXT: usize = 15 << 20;

/// Watches the clipboard on a thread of its own, until the returned sender is dropped.
///
/// Content sent to it goes on the clipboard. `on_change` gets everything that lands there
/// afterwards, including what was sent; whoever sent it can tell by comparing.
pub fn sync(
    on_change: impl Fn(ClipboardContent) + Send + 'static,
) -> std::io::Result<mpsc::Sender<ClipboardContent>> {
    let (sender, incoming) = mpsc::channel();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let mut seen = os::clipboard_change_count();
            loop {
                match incoming.recv_timeout(POLL) {
                    Ok(content) => {
                        if os::write_clipboard(&to_os(&content)) {
                            seen = os::clipboard_change_count();
                            on_change(content);
                        } else {
                            log::warn!("the clipboard is busy; an update was dropped");
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        let count = os::clipboard_change_count();
                        if count != seen {
                            seen = count;
                            match os::read_clipboard() {
                                Some(os::ClipContent::Text(t)) if t.len() > MAX_TEXT => {
                                    log::info!("not sharing {} bytes of copied text", t.len());
                                }
                                Some(content) => on_change(from_os(content)),
                                None => {}
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        })?;
    Ok(sender)
}

fn to_os(content: &ClipboardContent) -> os::ClipContent {
    match content {
        ClipboardContent::Text(text) => os::ClipContent::Text(text.clone()),
        ClipboardContent::ImagePng(png) => os::ClipContent::Image(png.clone()),
    }
}

fn from_os(content: os::ClipContent) -> ClipboardContent {
    match content {
        os::ClipContent::Text(text) => ClipboardContent::Text(text),
        os::ClipContent::Image(png) => ClipboardContent::ImagePng(png),
    }
}

/// Platforms without clipboard support here.
#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    pub enum ClipContent {
        Text(String),
        Image(Vec<u8>),
    }

    pub fn clipboard_change_count() -> u32 {
        0
    }

    pub fn read_clipboard() -> Option<ClipContent> {
        None
    }

    pub fn write_clipboard(_: &ClipContent) -> bool {
        false
    }
}

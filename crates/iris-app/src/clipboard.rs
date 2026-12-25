//! Keeps the clipboards of this device and the host the same.

use std::borrow::Cow;
use std::io::Cursor;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use arboard::{Clipboard, ImageData};
use image::{ImageFormat, RgbaImage};
use iris_proto::auth::content_sha256;
use iris_proto::protocol::ClipboardContent;
use tokio::sync::mpsc::UnboundedSender;

use crate::client::ClientCommand;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// What a host accepts. It ends the session over anything much larger.
const MAX_CONTENT: usize = 15 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardUpdate {
    pub sequence: u64,
    pub content_hash: [u8; 32],
    pub content: ClipboardContent,
}

/// Decides what crosses the connection, so that nothing is sent back to where it came from.
#[derive(Debug)]
pub struct ClipboardSyncGuard {
    pub enabled: bool,
    /// At most one hash is set: that of the last content that crossed, by where it came from.
    /// An older one would stop the user from copying the same thing again.
    last_remote_hash: Option<[u8; 32]>,
    last_local_hash: Option<[u8; 32]>,
    sequence: u64,
}

impl ClipboardSyncGuard {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_remote_hash: None,
            last_local_hash: None,
            sequence: 0,
        }
    }

    /// Returns what to send to the host.
    pub fn on_local_change(&mut self, content: ClipboardContent) -> Option<ClipboardUpdate> {
        if !self.enabled {
            return None;
        }
        let content_hash = hash(&content);
        if self.is_current(content_hash) {
            return None;
        }
        self.last_local_hash = Some(content_hash);
        self.last_remote_hash = None;
        self.sequence += 1;
        Some(ClipboardUpdate {
            sequence: self.sequence,
            content_hash,
            content,
        })
    }

    /// Returns what to put on this device's clipboard.
    pub fn on_remote_update(&mut self, update: ClipboardUpdate) -> Option<ClipboardContent> {
        if !self.enabled {
            return None;
        }
        let content_hash = hash(&update.content);
        if content_hash != update.content_hash || self.is_current(content_hash) {
            return None;
        }
        self.last_remote_hash = Some(content_hash);
        self.last_local_hash = None;
        Some(update.content)
    }

    fn is_current(&self, hash: [u8; 32]) -> bool {
        [self.last_remote_hash, self.last_local_hash].contains(&Some(hash))
    }
}

fn hash(content: &ClipboardContent) -> [u8; 32] {
    content_sha256(match content {
        ClipboardContent::Text(text) => text.as_bytes(),
        ClipboardContent::ImagePng(png) => png,
    })
}

/// Shared by the toolbar's toggle and the clipboard thread.
pub type SharedGuard = Arc<Mutex<ClipboardSyncGuard>>;

pub fn lock(guard: &SharedGuard) -> MutexGuard<'_, ClipboardSyncGuard> {
    guard.lock().unwrap_or_else(|error| error.into_inner())
}

/// Watches and writes the OS clipboard until dropped. It has a thread of its own because large
/// images take long to convert.
pub struct ClipboardSync(mpsc::Sender<ClipboardUpdate>);

impl ClipboardSync {
    pub fn start(guard: SharedGuard, commands: UnboundedSender<ClientCommand>) -> Self {
        let (sender, updates) = mpsc::channel();
        std::thread::spawn(move || run(&guard, &commands, &updates));
        Self(sender)
    }

    pub fn apply(&self, update: ClipboardUpdate) {
        let _ = self.0.send(update);
    }
}

fn run(
    guard: &SharedGuard,
    commands: &UnboundedSender<ClientCommand>,
    updates: &mpsc::Receiver<ClipboardUpdate>,
) {
    let Ok(mut clipboard) = Clipboard::new() else {
        return;
    };
    let mut seen = None;
    loop {
        match updates.recv_timeout(POLL_INTERVAL) {
            Ok(update) => {
                let content = lock(guard).on_remote_update(update);
                if content.is_some_and(|content| write(&mut clipboard, content)) {
                    // The OS may store other bytes than it was given, so the hash is not enough.
                    seen = change_count();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // What was copied meanwhile is sent when the user turns syncing on.
                if !lock(guard).enabled {
                    continue;
                }
                let count = change_count();
                if count.is_some() && count == seen {
                    continue;
                }
                let Ok(content) = read(&mut clipboard) else {
                    continue;
                };
                seen = count;
                let update = content.and_then(|content| lock(guard).on_local_change(content));
                if let Some(update) = update {
                    let _ = commands.send(ClientCommand::SendClipboard(update));
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Another program has the clipboard open. Trying again helps.
struct Busy;

/// `None` if there is nothing that can be sent.
fn read(clipboard: &mut Clipboard) -> Result<Option<ClipboardContent>, Busy> {
    match clipboard.get_text() {
        Ok(text) if !text.is_empty() => {
            return Ok((text.len() <= MAX_CONTENT).then_some(ClipboardContent::Text(text)));
        }
        Err(arboard::Error::ClipboardOccupied) => return Err(Busy),
        _ => {}
    }
    match clipboard.get_image() {
        Ok(image) => Ok(encode_png(image)
            .filter(|png| png.len() <= MAX_CONTENT)
            .map(ClipboardContent::ImagePng)),
        Err(arboard::Error::ClipboardOccupied) => Err(Busy),
        Err(_) => Ok(None),
    }
}

/// Returns whether the clipboard has the content now.
fn write(clipboard: &mut Clipboard, content: ClipboardContent) -> bool {
    match content {
        ClipboardContent::Text(text) => clipboard.set_text(text).is_ok(),
        ClipboardContent::ImagePng(png) => {
            decode_png(&png).is_some_and(|image| clipboard.set_image(image).is_ok())
        }
    }
}

fn encode_png(image: ImageData) -> Option<Vec<u8>> {
    let (width, height) = (image.width.try_into().ok()?, image.height.try_into().ok()?);
    let pixels = RgbaImage::from_raw(width, height, image.bytes.into_owned())?;
    let mut png = Cursor::new(Vec::new());
    pixels.write_to(&mut png, ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

/// The `image` crate limits how much memory a picture may take.
fn decode_png(png: &[u8]) -> Option<ImageData<'static>> {
    let image = image::load_from_memory_with_format(png, ImageFormat::Png).ok()?;
    let pixels = image.into_rgba8();
    Some(ImageData {
        width: pixels.width() as usize,
        height: pixels.height() as usize,
        bytes: Cow::Owned(pixels.into_raw()),
    })
}

/// Differs after every change of the clipboard. Unlike reading, this never gets in the way of
/// other programs. `None` if the OS cannot tell.
fn change_count() -> Option<i64> {
    #[cfg(windows)]
    return clipboard_win::raw::seq_num().map(|count| count.get().into());
    #[cfg(target_os = "macos")]
    return Some(objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as i64);
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> ClipboardContent {
        ClipboardContent::Text(text.into())
    }

    fn update(content: ClipboardContent) -> ClipboardUpdate {
        ClipboardUpdate {
            sequence: 1,
            content_hash: hash(&content),
            content,
        }
    }

    #[test]
    fn local_changes_are_sent_once() {
        let mut guard = ClipboardSyncGuard::new(true);
        let sent = guard.on_local_change(text("a")).unwrap();
        assert_eq!((sent.sequence, &sent.content), (1, &text("a")));
        assert_eq!(sent.content_hash, content_sha256(b"a"));
        assert_eq!(guard.on_local_change(text("a")), None);
        assert_eq!(guard.on_local_change(text("b")).unwrap().sequence, 2);
        assert_eq!(guard.on_local_change(text("a")).unwrap().sequence, 3);
    }

    #[test]
    fn neither_side_gets_its_own_content_back() {
        let mut guard = ClipboardSyncGuard::new(true);
        assert_eq!(guard.on_remote_update(update(text("a"))), Some(text("a")));
        assert_eq!(guard.on_local_change(text("a")), None);

        guard.on_local_change(text("b")).unwrap();
        assert_eq!(guard.on_remote_update(update(text("b"))), None);

        // The clipboards have "b" by now, so an older text is news again, whoever copies it.
        assert_eq!(guard.on_remote_update(update(text("a"))), Some(text("a")));
        assert!(guard.on_local_change(text("b")).is_some());
        assert!(guard.on_local_change(text("a")).is_some());
    }

    #[test]
    fn nothing_crosses_while_disabled() {
        let mut guard = ClipboardSyncGuard::new(false);
        assert_eq!(guard.on_local_change(text("a")), None);
        assert_eq!(guard.on_remote_update(update(text("b"))), None);

        // What was dropped does not count as already synced.
        guard.enabled = true;
        assert_eq!(guard.on_local_change(text("a")).unwrap().sequence, 1);
        assert_eq!(guard.on_remote_update(update(text("b"))), Some(text("b")));
    }

    #[test]
    fn content_that_does_not_match_its_hash_is_dropped() {
        let mut guard = ClipboardSyncGuard::new(true);
        let damaged = ClipboardUpdate {
            content_hash: [0; 32],
            ..update(text("a"))
        };
        assert_eq!(guard.on_remote_update(damaged), None);
    }

    #[test]
    fn images_survive_png_and_are_recognized() {
        let image = ImageData {
            width: 2,
            height: 1,
            bytes: Cow::Borrowed(&[255, 0, 0, 255, 0, 0, 255, 128]),
        };
        let png = encode_png(image.clone()).unwrap();
        let mut guard = ClipboardSyncGuard::new(true);
        let content = ClipboardContent::ImagePng(png.clone());
        assert!(guard.on_remote_update(update(content)).is_some());

        let written = decode_png(&png).unwrap();
        assert_eq!((written.width, written.height), (2, 1));
        assert_eq!(written.bytes, image.bytes);
        let read_back = ClipboardContent::ImagePng(encode_png(written).unwrap());
        assert_eq!(guard.on_local_change(read_back), None);
        assert!(decode_png(b"not a PNG").is_none());
    }
}

//! Decides what clipboard content crosses the connection, so that nothing goes back to where it came
//! from.

use iris_proto::auth::content_sha256;
use iris_proto::protocol::ClipboardContent;

/// What a host accepts. It ends the session over anything much larger.
const MAX_CONTENT: usize = 15 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardUpdate {
    pub sequence: u64,
    pub content_hash: [u8; 32],
    pub content: ClipboardContent,
}

#[derive(Default)]
pub struct ClipboardGuard {
    /// Of the last content that crossed, in either direction. An older one would stop the user from
    /// copying the same thing again.
    current: Option<[u8; 32]>,
    sequence: u64,
}

impl ClipboardGuard {
    /// Returns what to send to the host.
    pub fn local(&mut self, content: ClipboardContent) -> Option<ClipboardUpdate> {
        let bytes = bytes(&content);
        let content_hash = content_sha256(bytes);
        if bytes.len() > MAX_CONTENT || self.current == Some(content_hash) {
            return None;
        }
        self.current = Some(content_hash);
        self.sequence += 1;
        Some(ClipboardUpdate {
            sequence: self.sequence,
            content_hash,
            content,
        })
    }

    /// Returns what to put on this device's clipboard.
    pub fn remote(&mut self, update: ClipboardUpdate) -> Option<ClipboardContent> {
        let content_hash = content_sha256(bytes(&update.content));
        if content_hash != update.content_hash || self.current == Some(content_hash) {
            return None;
        }
        self.current = Some(content_hash);
        Some(update.content)
    }
}

fn bytes(content: &ClipboardContent) -> &[u8] {
    match content {
        ClipboardContent::Text(text) => text.as_bytes(),
        ClipboardContent::ImagePng(png) => png,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_does_not_echo_but_can_be_copied_again() {
        let text = |text: &str| ClipboardContent::Text(text.into());
        let mut host = ClipboardGuard::default();
        let mut client = ClipboardGuard::default();

        let update = host.local(text("a")).unwrap();
        assert_eq!(client.remote(update.clone()), Some(text("a")));
        assert_eq!(client.local(text("a")), None);
        assert_eq!(client.local(text("b")).unwrap().sequence, 1);
        assert_eq!(client.local(text("a")).unwrap().sequence, 2);

        let forged = ClipboardUpdate {
            content: text("c"),
            ..update
        };
        assert_eq!(client.remote(forged), None);
        assert_eq!(client.local(text(&"x".repeat(MAX_CONTENT + 1))), None);
    }
}

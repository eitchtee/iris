//! Sends the default microphone to the host.

use iris_voxl::host_mic::MicCapturer;
use tokio::sync::mpsc::WeakUnboundedSender;

use crate::client::ClientCommand;

/// Records until it is dropped.
pub struct Microphone {
    _capturer: Option<MicCapturer>,
}

impl Microphone {
    /// Returns at once. `failed` gets the reason if it ends by itself.
    pub fn start(
        commands: WeakUnboundedSender<ClientCommand>,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Self {
        let send = move |pcm| {
            if let Some(commands) = commands.upgrade() {
                let _ = commands.send(ClientCommand::SendMic(pcm));
            }
        };
        Self {
            _capturer: Some(MicCapturer::start(send, failed)),
        }
    }

    /// Records nothing.
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self { _capturer: None }
    }
}

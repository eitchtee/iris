//! The thread that owns every hook, event tap and cursor lock.

use std::ops::ControlFlow;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use crate::platform::{self, Session, Waker};
use crate::state::CaptureState;
use crate::{CaptureError, WindowHandle};

const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) type Shared = Arc<Mutex<CaptureState>>;

/// Ignores poisoning: a panic elsewhere must not stop us from releasing the input.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct SyncRequest {
    window: WindowHandle,
    reply: SyncSender<Result<(), CaptureError>>,
}

pub(crate) struct Worker {
    /// `None` only while dropping: closing the channel tells the thread to quit.
    requests: Option<Sender<SyncRequest>>,
    waker: Waker,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(shared: Shared) -> Result<Self, CaptureError> {
        let (requests, receiver) = channel();
        let (ready, started) = sync_channel(1);
        let thread = Builder::new()
            .name("iris-input-capture".into())
            .spawn(move || platform::run(shared, receiver, ready))?;
        let waker = started
            .recv()
            .map_err(|_| CaptureError::WorkerNotResponding)??;
        Ok(Self {
            requests: Some(requests),
            waker,
            thread: Some(thread),
        })
    }

    /// Makes the OS hooks and locks match the shared state, and waits until they do.
    pub fn sync(&self, window: WindowHandle) -> Result<(), CaptureError> {
        let (reply, result) = sync_channel(1);
        self.requests
            .as_ref()
            .and_then(|requests| requests.send(SyncRequest { window, reply }).ok())
            .ok_or(CaptureError::WorkerNotResponding)?;
        self.waker.wake();
        result
            .recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| CaptureError::WorkerNotResponding)?
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.requests = None;
        self.waker.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Handles pending requests on the worker thread, then re-applies the state, which the escape
/// chord may have changed. Breaks when the worker is being dropped.
pub(crate) fn service(requests: &Receiver<SyncRequest>, session: &mut Session) -> ControlFlow<()> {
    loop {
        match requests.try_recv() {
            Ok(request) => {
                session.window = request.window;
                let _ = request.reply.send(session.apply());
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => return ControlFlow::Break(()),
        }
    }
    let _ = session.apply();
    ControlFlow::Continue(())
}

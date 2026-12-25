//! `IrisHostService`, which makes the lock screen and UAC prompts reachable.
//!
//! Services live in a session without a screen. So this one, as `LocalSystem`, starts a worker
//! (this program with `--worker`) in the session that the monitor and keyboard belong to, and
//! replaces it when that session changes or the worker ends. See `docs/WINDOWS_UNLOCK.md`.

use std::{
    ffi::{c_void, OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, PipeWriter},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use iris_voxl::win_desktop;
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            SetHandleInformation, ERROR_SERVICE_DOES_NOT_EXIST, HANDLE, HANDLE_FLAG_INHERIT,
            WAIT_FAILED, WAIT_OBJECT_0,
        },
        Security::{
            DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary,
            TokenSessionId, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
        },
        System::{
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Threading::{
                CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenEventW,
                OpenProcessToken, SetEvent, TerminateProcess, WaitForMultipleObjects,
                WaitForSingleObject, CREATE_NO_WINDOW, EVENT_MODIFY_STATE, PROCESS_INFORMATION,
                STARTF_USESTDHANDLES, STARTUPINFOW,
            },
        },
    },
};
use windows_service::{
    define_windows_service,
    service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
        ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

use crate::cli::Options;

pub const SERVICE_NAME: &str = "IrisHostService";

/// Workers ask the service for Ctrl+Alt+Del with this event, because Windows expects it from a
/// service. Only `LocalSystem` may signal it.
const SAS_EVENT: PCWSTR = w!(r"Global\IrisHostSendSas");

/// How often the console session is looked up.
const POLL: Duration = Duration::from_secs(1);
/// From one start of a worker to the next.
const RESTART_DELAY: Duration = Duration::from_secs(3);
/// For a worker to end its sessions and release what clients hold down.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// While the console session is being switched.
const NO_SESSION: u32 = u32::MAX;
const MAX_LOG: u64 = 10 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatusSummary {
    pub installed: bool,
    pub running: bool,
}

/// Needs no special rights.
pub fn query_service_status() -> Result<ServiceStatusSummary, String> {
    let manager = ServiceManager::local_computer(None::<&OsStr>, ServiceManagerAccess::CONNECT)
        .map_err(|e| describe(&e))?;
    let state = manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        .and_then(|service| service.query_status());
    match state {
        Ok(status) => Ok(ServiceStatusSummary {
            installed: true,
            running: status.current_state == ServiceState::Running,
        }),
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
        {
            Ok(ServiceStatusSummary {
                installed: false,
                running: false,
            })
        }
        Err(e) => Err(describe(&e)),
    }
}

/// The crate's own messages leave out the cause.
fn describe(error: &windows_service::Error) -> String {
    match error {
        windows_service::Error::Winapi(e) => e.to_string(),
        e => e.to_string(),
    }
}

/// `%ProgramData%\Iris`, which `install-service.ps1` creates for administrators only.
pub fn shared_data_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("ProgramData")?).join("Iris"))
}

/// The log that the service and its workers share. Doesn't create `data_dir`, because by default
/// every user could write to it.
pub fn open_log(data_dir: &Path) -> io::Result<File> {
    let path = data_dir.join("host.log");
    // shortcut: starts over instead of rotating, keep an old file if more history is needed.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        // Emptied, not removed, because another process may be writing to it.
        OpenOptions::new().write(true).truncate(true).open(&path)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Asks the service for Ctrl+Alt+Del, or sends it from here if there is no service.
pub(crate) fn send_sas() -> Result<(), String> {
    if win_desktop::is_running_as_system() {
        // SAFETY: a new handle, which nothing else owns.
        let event = unsafe {
            OpenEventW(EVENT_MODIFY_STATE, false, SAS_EVENT)
                .map(|e| OwnedHandle::from_raw_handle(e.0))
        };
        if let Ok(event) = event {
            return unsafe { SetEvent(raw(&event)) }.map_err(|e| format!("SetEvent: {e}"));
        }
    }
    win_desktop::send_sas()
}

static OPTIONS: OnceLock<Options> = OnceLock::new();

define_windows_service!(service_entry, service_main);

/// Runs the service until Windows stops it. Fails unless Windows started this process as one.
pub fn run(options: Options) -> Result<(), String> {
    OPTIONS
        .set(options)
        .map_err(|_| "the service is already running")?;
    service_dispatcher::start(SERVICE_NAME, service_entry).map_err(|e| describe(&e))
}

fn service_main(_: Vec<OsString>) {
    if let Err(e) = serve() {
        log::error!("the service failed: {e}");
    }
}

fn serve() -> Result<(), String> {
    let options = OPTIONS.get().ok_or("started without options")?;
    let stop = Arc::new(event(PCWSTR::null())?);
    let on_stop = stop.clone();
    let status = service_control_handler::register(SERVICE_NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = unsafe { SetEvent(raw(&on_stop)) };
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })
    .map_err(|e| describe(&e))?;
    let report = |state, exit_code| {
        let running = state == ServiceState::Running;
        status
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: if running {
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
                } else {
                    ServiceControlAccept::empty()
                },
                exit_code,
                checkpoint: 0,
                wait_hint: if state == ServiceState::StopPending {
                    STOP_TIMEOUT * 3
                } else {
                    Duration::ZERO
                },
                process_id: None,
            })
            .map_err(|e| describe(&e))
    };

    let fine = ServiceExitCode::NO_ERROR;
    report(ServiceState::Running, fine)?;
    log::info!("the service has started");
    let mut worker = None;
    let result = supervise(options, &stop, &mut worker);
    log::info!("the service is stopping");
    report(ServiceState::StopPending, fine)?;
    drop(worker);
    let exit_code = match result {
        Ok(()) => fine,
        // Makes Windows restart the service.
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    report(ServiceState::Stopped, exit_code)?;
    result
}

/// Keeps a worker in the console session until `stop`, and leaves the last one running.
fn supervise(
    options: &Options,
    stop: &OwnedHandle,
    worker: &mut Option<Worker>,
) -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = command_line(program.as_os_str(), &options.worker_args());
    let sas = event(SAS_EVENT)?;
    let mut start_at = Instant::now();
    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(old) = &*worker {
            let ended = is_set(&old.process);
            if ended || old.session != session {
                let why = if ended {
                    "it ended"
                } else {
                    "the console moved"
                };
                log::info!("replacing the worker in session {}: {why}", old.session);
                *worker = None;
            }
        }
        if worker.is_none() && session != NO_SESSION && Instant::now() >= start_at {
            start_at = Instant::now() + RESTART_DELAY;
            match Worker::start(&command, session) {
                Ok(new) => *worker = Some(new),
                Err(e) => log::error!("cannot start a worker in session {session}: {e}"),
            }
        }

        let mut events = vec![raw(stop), raw(&sas)];
        events.extend(worker.as_ref().map(|w| raw(&w.process)));
        let woken = unsafe { WaitForMultipleObjects(&events, false, POLL.as_millis() as u32) };
        if woken == WAIT_OBJECT_0 {
            return Ok(());
        } else if woken.0 == WAIT_OBJECT_0.0 + 1 {
            match win_desktop::send_sas() {
                Ok(()) => log::info!("sent Ctrl+Alt+Del"),
                Err(e) => log::warn!("cannot send Ctrl+Alt+Del: {e}"),
            }
        } else if woken == WAIT_FAILED {
            return Err(format!("waiting: {}", io::Error::last_os_error()));
        }
    }
}

/// A host in a user's session that runs as `LocalSystem`. Dropping it stops it.
struct Worker {
    session: u32,
    process: OwnedHandle,
    /// The worker's standard input. It stops once this closes, also if the service crashes.
    alive: Option<PipeWriter>,
}

impl Worker {
    fn start(command: &[u16], session: u32) -> Result<Self, String> {
        let token = session_token(session)?;
        let (stdin, alive) = io::pipe().map_err(|e| format!("pipe: {e}"))?;
        let input = HANDLE(stdin.as_raw_handle());
        // `CreateProcessAsUser` may write to it.
        let mut command = command.to_vec();
        let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: input,
            ..Default::default()
        };
        let mut started = PROCESS_INFORMATION::default();
        // SAFETY: the strings end with a zero and outlive the call, and the handles in `started`
        // are new and belong to nobody else.
        let process = unsafe {
            SetHandleInformation(input, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
                .map_err(|e| format!("SetHandleInformation: {e}"))?;
            CreateProcessAsUserW(
                Some(raw(&token)),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &startup,
                &mut started,
            )
            .map_err(|e| format!("CreateProcessAsUser: {e}"))?;
            drop(OwnedHandle::from_raw_handle(started.hThread.0));
            OwnedHandle::from_raw_handle(started.hProcess.0)
        };
        log::info!("worker {} runs in session {session}", started.dwProcessId);
        Ok(Self {
            session,
            process,
            alive: Some(alive),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.alive = None;
        let timeout = STOP_TIMEOUT.as_millis() as u32;
        unsafe {
            if WaitForSingleObject(raw(&self.process), timeout) != WAIT_OBJECT_0 {
                log::warn!("the worker does not stop; ending it");
                let _ = TerminateProcess(raw(&self.process), 1);
                // The next one needs its port.
                WaitForSingleObject(raw(&self.process), timeout);
            }
        }
    }
}

/// This process's own token, moved to another session.
fn session_token(session: u32) -> Result<OwnedHandle, String> {
    // SAFETY: both handles are new and belong to nobody else, and `session` is the `u32` that
    // `TokenSessionId` takes.
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut own)
            .map_err(|e| format!("OpenProcessToken: {e}"))?;
        let own = OwnedHandle::from_raw_handle(own.0);
        let mut token = HANDLE::default();
        DuplicateTokenEx(
            raw(&own),
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )
        .map_err(|e| format!("DuplicateTokenEx: {e}"))?;
        let token = OwnedHandle::from_raw_handle(token.0);
        SetTokenInformation(
            raw(&token),
            TokenSessionId,
            (&session as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
        .map_err(|e| format!("SetTokenInformation: {e}"))?;
        Ok(token)
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// An event that resets once someone has waited for it.
fn event(name: PCWSTR) -> Result<OwnedHandle, String> {
    // SAFETY: a new handle, which nothing else owns.
    unsafe { CreateEventW(None, false, false, name).map(|e| OwnedHandle::from_raw_handle(e.0)) }
        .map_err(|e| format!("CreateEvent: {e}"))
}

fn is_set(handle: &OwnedHandle) -> bool {
    unsafe { WaitForSingleObject(raw(handle), 0) == WAIT_OBJECT_0 }
}

/// Quotes each part the way `CommandLineToArgvW` and Rust take them apart, and ends with a zero.
fn command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    let [quote, backslash, space] = ['"', '\\', ' '].map(|c| c as u16);
    let mut line = Vec::new();
    for part in std::iter::once(program).chain(args.iter().map(OsString::as_os_str)) {
        if !line.is_empty() {
            line.push(space);
        }
        line.push(quote);
        // Backslashes are doubled, but only in front of a quote.
        let mut backslashes = 0;
        for c in part.encode_wide() {
            if c == quote {
                line.extend(std::iter::repeat_n(backslash, backslashes + 1));
            }
            backslashes = if c == backslash { backslashes + 1 } else { 0 };
            line.push(c);
        }
        line.extend(std::iter::repeat_n(backslash, backslashes));
        line.push(quote);
    }
    line.push(0);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_with_spaces_quotes_and_backslashes_survive() {
        let program = OsStr::new(r"C:\Program Files\Iris\iris-host.exe");
        let args = [r"D:\", r#"the "big" one"#, r#"a\"b"#, ""].map(OsString::from);
        let line = command_line(program, &args);
        let expected = concat!(
            r#""C:\Program Files\Iris\iris-host.exe" "D:\\" "#,
            r#""the \"big\" one" "a\\\"b" """#,
            "\0"
        );
        assert_eq!(String::from_utf16_lossy(&line), expected);
    }

    #[test]
    fn anyone_can_ask_about_the_service() {
        let status = query_service_status().unwrap();
        assert!(status.installed || !status.running, "{status:?}");
    }
}

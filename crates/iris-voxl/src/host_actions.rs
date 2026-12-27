//! What a client can have this computer do with one click.

use iris_proto::protocol::HostAction;

use crate::live_input::LiveInput;

/// Starts `action` and returns at once. Programs that fail later only log it.
pub fn run_host_action(action: HostAction, input: &LiveInput) -> Result<(), String> {
    platform::run(action, input)
}

#[cfg(any(windows, target_os = "macos"))]
fn start(mut command: std::process::Command) -> Result<(), String> {
    use std::process::Stdio;

    let name = command.get_program().to_string_lossy().into_owned();
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    std::thread::spawn(move || match child.wait_with_output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let why = String::from_utf8_lossy(&output.stderr);
            log::warn!("{name}: {}, {}", output.status, why.trim());
        }
        Err(e) => log::warn!("{name}: {e}"),
    });
    Ok(())
}

#[cfg(windows)]
mod platform {
    use std::{env, os::windows::process::CommandExt, path::PathBuf, process::Command};

    use iris_proto::{hid::HidUsage, protocol::DesktopState};
    use windows::Win32::System::{
        RemoteDesktop::{WTSDisconnectSession, WTS_CURRENT_SESSION},
        Shutdown::LockWorkStation,
        Threading::CREATE_NO_WINDOW,
    };

    use super::*;
    use crate::win_desktop::{is_running_as_system, query_desktop_state};

    const ESCAPE: u32 = 0xff1b;

    pub fn run(action: HostAction, input: &LiveInput) -> Result<(), String> {
        match action {
            HostAction::Lock => lock(),
            // Unlike the program, this opens as the user also when this is the service.
            HostAction::TaskManager => {
                input.shortcut(&[HidUsage::LEFT_CTRL, HidUsage::LEFT_SHIFT], ESCAPE);
                Ok(())
            }
            HostAction::Restart => {
                // With its path, because Windows would look next to this program first.
                let windows = env::var_os("SystemRoot").ok_or("no SystemRoot")?;
                let program = PathBuf::from(windows).join("System32").join("shutdown.exe");
                let mut command = Command::new(program);
                command
                    .args(["/r", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW.0);
                start(command)
            }
        }
    }

    fn lock() -> Result<(), String> {
        if query_desktop_state() == DesktopState::LockScreen {
            return Ok(());
        }
        let Err(e) = (unsafe { LockWorkStation() }) else {
            return Ok(());
        };
        if !is_running_as_system() {
            return Err(format!("LockWorkStation: {e}"));
        }
        // Also ends at the lock screen. Second choice, because the console gets a new session.
        log::warn!("LockWorkStation: {e}, so the session is disconnected instead");
        unsafe { WTSDisconnectSession(None, WTS_CURRENT_SESSION, false) }
            .map_err(|e| format!("WTSDisconnectSession: {e}"))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    use iris_proto::hid::HidUsage;

    use super::*;

    pub fn run(action: HostAction, input: &LiveInput) -> Result<(), String> {
        match action {
            HostAction::Lock => {
                input.shortcut(&[HidUsage::LEFT_CTRL, HidUsage::LEFT_META], 'q'.into());
                Ok(())
            }
            HostAction::TaskManager => {
                let mut command = Command::new("/usr/bin/open");
                command.args(["-a", "Activity Monitor"]);
                start(command)
            }
            HostAction::Restart => {
                let mut command = Command::new("/usr/bin/osascript");
                command.args(["-e", "tell application \"System Events\" to restart"]);
                start(command)
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;

    pub fn run(_: HostAction, _: &LiveInput) -> Result<(), String> {
        Err("not supported on this OS".into())
    }
}

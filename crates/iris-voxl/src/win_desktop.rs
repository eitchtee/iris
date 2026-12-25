//! Windows' desktops: the user's, and the secure one of the lock screen and of UAC prompts, which
//! only `LocalSystem` may see and control.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;

use iris_proto::protocol::DesktopState;
use windows::core::{s, w, BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, TokenUser, WinLocalSystemSid, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SESSION,
    WTS_SESSIONSTATE_LOCK,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken};

use crate::win::from_wide;

/// What the desktop that receives input means to a client.
pub fn classify_desktop_name(name: &str, session_locked: bool) -> DesktopState {
    match name {
        // The picture in front of the password prompt is still on the user's desktop.
        "Default" if session_locked => DesktopState::LockScreen,
        "Default" => DesktopState::UserDesktop,
        "Winlogon" if session_locked => DesktopState::LockScreen,
        "Winlogon" => DesktopState::SecureUac,
        "Screen-saver" => DesktopState::LockScreen,
        _ => DesktopState::Unknown,
    }
}

/// What this session shows now. `Unknown` when this process may not look, which is the case for
/// everyone but `LocalSystem` while the secure desktop is up.
pub fn query_desktop_state() -> DesktopState {
    match InputDesktop::open(DESKTOP_READOBJECTS).and_then(|d| name(d.0)) {
        Ok(name) => classify_desktop_name(&name, session_locked()),
        Err(_) => DesktopState::Unknown,
    }
}

/// Whether the session is locked, or waits for someone to sign in.
fn session_locked() -> bool {
    let mut info = PWSTR::null();
    let mut len = 0;
    // SAFETY: on success, `info` is a buffer of `len` bytes that is ours to free.
    unsafe {
        let queried = WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut info,
            &mut len,
        );
        if queried.is_err() || info.is_null() {
            return false;
        }
        let ex = info.0.cast::<WTSINFOEXW>();
        let locked = len as usize >= size_of::<WTSINFOEXW>() && (*ex).Level == 1 && {
            let session = (*ex).Data.WTSInfoExLevel1;
            session.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK || session.UserName[0] == 0
        };
        WTSFreeMemory(info.0.cast());
        locked
    }
}

struct InputDesktop(HDESK);

impl InputDesktop {
    fn open(access: DESKTOP_ACCESS_FLAGS) -> Result<Self, String> {
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }
            .map(Self)
            .map_err(|e| format!("OpenInputDesktop: {e}"))
    }
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        let _ = unsafe { CloseDesktop(self.0) };
    }
}

fn name(desktop: HDESK) -> Result<String, String> {
    let mut name = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    }
    .map_err(|e| format!("GetUserObjectInformation: {e}"))?;
    Ok(from_wide(&name))
}

/// Puts this thread on the desktop that receives input, so that it can capture and control it.
/// Returns whether that is another one than before.
///
/// Fails for normal users while the secure desktop is up, and on threads that have windows.
pub fn follow_input_desktop() -> Result<bool, String> {
    thread_local! {
        /// Must stay open while the thread is on it.
        static CURRENT: Cell<Option<InputDesktop>> = const { Cell::new(None) };
    }
    const GENERIC_ALL: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);

    let input = InputDesktop::open(GENERIC_ALL)?;
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .map_err(|e| format!("GetThreadDesktop: {e}"))?;
    if name(input.0)? == name(current)? {
        return Ok(false);
    }
    unsafe { SetThreadDesktop(input.0) }.map_err(|e| format!("SetThreadDesktop: {e}"))?;
    CURRENT.set(Some(input));
    Ok(true)
}

/// Raises Ctrl+Alt+Del on the console session.
pub fn send_sas() -> Result<(), String> {
    // `SendSAS` itself reports nothing.
    if !is_running_as_system() {
        return Err("only a host that runs as LocalSystem can send Ctrl+Alt+Del".into());
    }
    if !sas_allowed() {
        return Err("the SoftwareSASGeneration policy does not let services send it".into());
    }
    // SAFETY: this is the signature of `SendSAS`, and the library stays loaded during the call.
    unsafe {
        let library = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|e| format!("sas.dll: {e}"))?;
        let found = GetProcAddress(library, s!("SendSAS"));
        if let Some(address) = found {
            let send: unsafe extern "system" fn(BOOL) = std::mem::transmute(address);
            send(false.into());
        }
        let _ = FreeLibrary(library);
        found.map(drop).ok_or("sas.dll has no SendSAS".into())
    }
}

/// Whether the policy includes services. Without it, only accessibility programs may.
fn sas_allowed() -> bool {
    const SERVICES: u32 = 1;
    let mut policy = 0u32;
    let mut len = size_of::<u32>() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut policy as *mut u32).cast()),
            Some(&mut len),
        )
    };
    read.is_ok() && policy & SERVICES != 0
}

/// Whether this process is `LocalSystem`, which may use every desktop.
pub fn is_running_as_system() -> bool {
    static SYSTEM: OnceLock<bool> = OnceLock::new();
    *SYSTEM.get_or_init(|| {
        token_is_system().unwrap_or_else(|e| {
            log::warn!("cannot tell which account this is: {e}");
            false
        })
    })
}

fn token_is_system() -> windows::core::Result<bool> {
    // Room for the struct and the longest SID (68 bytes), aligned for its pointer.
    let mut user = [0u64; 16];
    let mut len = 0;
    // SAFETY: on success, `user` holds a `TOKEN_USER` that points to a SID in the same buffer.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let read = GetTokenInformation(
            token,
            TokenUser,
            Some(user.as_mut_ptr().cast::<c_void>()),
            size_of_val(&user) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        read?;
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        Ok(IsWellKnownSid(sid, WinLocalSystemSid).as_bool())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktops_are_told_apart_by_name_and_lock() {
        use DesktopState::*;
        for (name, unlocked, locked) in [
            ("Default", UserDesktop, LockScreen),
            ("Winlogon", SecureUac, LockScreen),
            ("Screen-saver", LockScreen, LockScreen),
            ("", Unknown, Unknown),
            ("Sysinternals 1", Unknown, Unknown),
        ] {
            assert_eq!(classify_desktop_name(name, false), unlocked, "{name}");
            assert_eq!(classify_desktop_name(name, true), locked, "{name}");
        }
    }

    #[test]
    fn a_normal_user_is_refused_what_needs_the_system() {
        if is_running_as_system() {
            return; // Would really raise Ctrl+Alt+Del.
        }
        assert!(send_sas().unwrap_err().contains("LocalSystem"));
    }

    #[test]
    #[ignore = "needs a desktop that is not locked"]
    fn sees_the_users_desktop_and_is_already_on_it() {
        assert_eq!(query_desktop_state(), DesktopState::UserDesktop);
        assert_eq!(follow_input_desktop(), Ok(false));
    }
}

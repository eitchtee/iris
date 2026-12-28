//! Installs this program as the service that keeps the lock screen reachable, without scripts.
//! `docs/WINDOWS_UNLOCK.md` and `docs/MACOS_UNLOCK.md` say how that works.
//!
//! The `prompt_` functions ask the user for administrator rights and run this program again with
//! `--install-service` or `--uninstall-service`, which call the other two.

use std::path::{Path, PathBuf};

pub use platform::{
    install_remote_unlock, prompt_install_remote_unlock, prompt_uninstall_remote_unlock,
    uninstall_remote_unlock,
};

#[cfg(target_os = "macos")]
pub use platform::status;

use crate::{storage, tls, trust, HostError};

/// The service that can show and control the lock screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    Running,
    Stopped,
    NotInstalled,
}

/// What a host needs for its clients to recognize it, and to recognize them.
const PAIRING_FILES: [&str; 3] = ["identity.key", "tls.pem", "trusted_clients.json"];
/// Missing until a client is blocked.
const BLOCKED_FILE: &str = "blocked_clients.json";

type Pairings = Vec<(&'static str, Vec<u8>)>;

/// Reads everything before anything is changed.
fn read_pairings(dir: Option<&Path>) -> Result<Pairings, String> {
    let Some(dir) = dir else {
        return Ok(Vec::new());
    };
    let blocked = match std::fs::read(dir.join(BLOCKED_FILE)) {
        // Replaces what the service has, as the other files do.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => b"[]".to_vec(),
        read => read.map_err(|e| format!("{}: {e}", dir.join(BLOCKED_FILE).display()))?,
    };
    PAIRING_FILES
        .into_iter()
        .map(|name| {
            let path = dir.join(name);
            let data = std::fs::read(&path).map_err(|e| {
                let path = path.display();
                format!("{path}: {e}. Start sharing in Iris and approve a device first")
            })?;
            Ok((name, data))
        })
        .chain([Ok((BLOCKED_FILE, blocked))])
        .collect()
}

/// Creates what a new installation of the app does not have yet, with no paired clients.
///
/// Called before the administrator prompt, so that the files belong to the user and not to root.
fn create_missing_pairings(dir: &Path) -> Result<(), String> {
    let create = || -> Result<(), HostError> {
        trust::load_or_create_identity(dir)?;
        tls::load_or_create(dir, &[])?;
        storage::read_or_create(&dir.join("trusted_clients.json"), || Ok(b"[]".to_vec()))?;
        Ok(())
    };
    create().map_err(|e| e.to_string())
}

/// Where the service keeps its data, whether it is installed or not.
pub fn service_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return crate::win_service::shared_data_dir();
    #[cfg(target_os = "macos")]
    return Some(platform::DATA_DIR.into());
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

fn current_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))
}

#[cfg(any(windows, target_os = "macos"))]
pub use platform::installed_service_needs_update;
#[cfg(all(test, windows))]
pub(crate) use platform::security;
#[cfg(windows)]
pub(crate) use platform::show_error;
#[cfg(windows)]
pub use platform::{install_parameters, start_elevated_script};

#[cfg(windows)]
mod platform {
    use std::{
        ffi::{OsStr, OsString},
        fs, io,
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        path::{Path, PathBuf},
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    use sha2::{Digest, Sha256};
    use windows::{
        core::{w, GUID, HSTRING, PCWSTR, PWSTR},
        Win32::{
            Foundation::{LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertSecurityDescriptorToStringSecurityDescriptorW,
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                    SDDL_REVISION_1, SE_FILE_OBJECT,
                },
                DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
                SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::CreateDirectoryW,
            System::{
                Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED},
                Console::GetConsoleWindow,
                Registry::{RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_DWORD},
                Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
            },
            UI::{
                Shell::{
                    FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_System,
                    SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DEFAULT, SEE_MASK_NOASYNC,
                    SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                },
                WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_SETFOREGROUND, SW_SHOWNORMAL},
            },
        },
    };
    use windows_service::{
        service::{
            Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl,
            ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType,
            ServiceState, ServiceType,
        },
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    use super::{create_missing_pairings, current_exe, read_pairings, Pairings};
    use crate::{
        cli::Options,
        storage,
        win_service::{query_service_status, SERVICE_NAME},
    };

    /// Also of the rules that `install-service.ps1` makes.
    const FIREWALL_RULE: &str = "name=Iris Host";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const STOP_TIMEOUT: Duration = Duration::from_secs(30);
    /// For Windows to let go of a program that has just ended.
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
    /// Owned by administrators. Only they and `LocalSystem` get in, and nothing is inherited.
    const PRIVATE: PCWSTR = w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");

    /// Installs `exe_path` as `IrisHostService`, or updates it. Needs administrator rights.
    ///
    /// The service refuses clients that are not in `import_pairings_from`, a data directory whose
    /// identity and pairings replace the service's.
    pub fn install_remote_unlock(
        exe_path: &Path,
        import_pairings_from: Option<&Path>,
    ) -> Result<(), String> {
        let pairings = read_pairings(import_pairings_from)?;
        let was_running = query_service_status()?.running;
        // First, because it fails without administrator rights.
        let manager =
            manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
        let access = ServiceAccess::QUERY_STATUS
            | ServiceAccess::STOP
            | ServiceAccess::START
            | ServiceAccess::CHANGE_CONFIG;
        let installed = open(&manager, access)?;
        let result = replace_service(&manager, access, installed.as_ref(), exe_path, pairings);
        if let (Err(_), true, Some(service)) = (&result, was_running, &installed) {
            // A failed update must not take the lock screen away. Fails if it still runs.
            let _ = service.start::<&OsStr>(&[]);
        }
        result
    }

    fn replace_service(
        manager: &ServiceManager,
        access: ServiceAccess,
        installed: Option<&Service>,
        exe_path: &Path,
        pairings: Pairings,
    ) -> Result<(), String> {
        if let Some(service) = installed {
            stop(service)?;
        }

        let data_dir = known_folder(&FOLDERID_ProgramData)?.join("Iris");
        prepare_data_dir(&data_dir)?;
        for (name, data) in pairings {
            storage::replace(&data_dir.join(name), &data).map_err(|e| e.to_string())?;
        }

        // Not run from where it is: whoever can replace the file becomes LocalSystem.
        let exe = installed_exe()?;
        copy_program(exe_path, &exe)?;
        allow_sas()?;

        let info = ServiceInfo {
            name: SERVICE_NAME.into(),
            display_name: "Iris Host".into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe.clone(),
            launch_arguments: vec!["--service".into(), "--data-dir".into(), data_dir.into()],
            dependencies: Vec::new(),
            // LocalSystem.
            account_name: None,
            account_password: None,
        };
        let created;
        let service = match installed {
            Some(service) => {
                service
                    .change_config(&info)
                    .map_err(describe("changing the service"))?;
                service
            }
            None => {
                created = manager
                    .create_service(&info, access)
                    .map_err(describe("creating the service"))?;
                &created
            }
        };
        let restart = |seconds| ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: Duration::from_secs(seconds),
        };
        let day = Duration::from_secs(24 * 60 * 60);
        service
            .set_description(
                "Lets paired Iris clients control this computer, including the lock screen.",
            )
            .and_then(|()| {
                service.update_failure_actions(ServiceFailureActions {
                    reset_period: ServiceFailureResetPeriod::After(day),
                    reboot_msg: None,
                    command: None,
                    actions: Some(vec![restart(5), restart(5), restart(60)]),
                })
            })
            .and_then(|()| service.set_failure_actions_on_non_crash_failures(true))
            .map_err(describe("setting up the service"))?;

        allow_in_firewall(&exe)?;
        service
            .start::<&OsStr>(&[])
            .map_err(describe("starting the service"))
    }

    /// Removes the service, its program and its firewall rules. Needs administrator rights.
    ///
    /// Keeps `%ProgramData%\Iris`, with pairings and shared files, and the policy that lets
    /// services send Ctrl+Alt+Del, which other programs may rely on.
    pub fn uninstall_remote_unlock() -> Result<(), String> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
        if let Some(service) = open(&manager, access)? {
            stop(&service)?;
            service.delete().map_err(describe("removing the service"))?;
        }
        // Fails if there is no such rule.
        let _ = firewall(&["delete", "rule", FIREWALL_RULE]);
        let exe = installed_exe()?;
        match when_released(|| fs::remove_file(&exe)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(format!("removing {}: {e}", exe.display()))
            }
            _ => Ok(()),
        }
    }

    /// Installs this program after asking the user with a UAC prompt. Blocks until that is done, so
    /// don't call it on the UI thread. Stop sharing first: the service uses the same port.
    pub fn prompt_install_remote_unlock(import_pairings_from: &Path) -> Result<(), String> {
        create_missing_pairings(import_pairings_from)?;
        elevate(&install_parameters(import_pairings_from))
    }

    /// Like [`prompt_install_remote_unlock`].
    pub fn prompt_uninstall_remote_unlock() -> Result<(), String> {
        elevate(OsStr::new("--uninstall-service"))
    }

    /// The arguments that make this program install itself when it runs as administrator.
    pub fn install_parameters(import_pairings_from: &Path) -> OsString {
        let mut parameters = OsString::from("--install-service --import-pairings-from \"");
        // Paths have no quotes, and with the dot no backslash that would escape the last one.
        parameters.push(import_pairings_from.join("."));
        parameters.push("\"");
        parameters
    }

    fn elevate(parameters: &OsStr) -> Result<(), String> {
        let process = start_elevated(&current_exe()?, parameters)?;
        let process = HANDLE(process.as_raw_handle());
        let mut code = 0;
        // SAFETY: the handle is open until the end of this function.
        unsafe {
            WaitForSingleObject(process, INFINITE);
            GetExitCodeProcess(process, &mut code).map_err(|e| e.message())?;
        }
        match code {
            0 => Ok(()),
            code => Err(format!("Remote unlock was not changed (exit code {code})")),
        }
    }

    /// Runs a PowerShell script after asking the user with a UAC prompt. Blocks until that is
    /// answered, but not until the script ends.
    pub fn start_elevated_script(script: &str) -> Result<(), String> {
        // With its path, because Windows would look next to this program first.
        let powershell =
            known_folder(&FOLDERID_System)?.join(r"WindowsPowerShell\v1.0\powershell.exe");
        start_elevated(&powershell, script_parameters(script).as_ref()).map(drop)
    }

    /// No backslash may come right before a quote in `script`.
    pub(super) fn script_parameters(script: &str) -> String {
        let script = script.replace('"', "\\\"");
        format!("-NoProfile -NonInteractive -WindowStyle Hidden -Command \"{script}\"")
    }

    /// Returns once the user has answered the UAC prompt.
    fn start_elevated(program: &Path, parameters: &OsStr) -> Result<OwnedHandle, String> {
        let program = HSTRING::from(program.as_os_str());
        let parameters = HSTRING::from(parameters);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(program.as_ptr()),
            lpParameters: PCWSTR(parameters.as_ptr()),
            // Hiding it would also hide what `show_error` shows.
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: the strings outlive the call, and the process handle is new and ours.
        unsafe {
            // Shell extensions may need it. Fails harmlessly if the thread has chosen already.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            ShellExecuteExW(&mut info).map_err(|e| e.message())?;
            Ok(OwnedHandle::from_raw_handle(info.hProcess.0))
        }
    }

    /// Tells the user why an elevated copy of the app failed, which has no console to print to.
    pub(crate) fn show_error(error: &str) {
        unsafe {
            if GetConsoleWindow().is_invalid() {
                let style = MB_ICONERROR | MB_SETFOREGROUND;
                MessageBoxW(None, &HSTRING::from(error), w!("Iris"), style);
            }
        }
    }

    /// The crate's own messages leave out the cause.
    fn describe(doing: &str) -> impl Fn(windows_service::Error) -> String + '_ {
        move |error| match error {
            windows_service::Error::Winapi(e) => format!("{doing}: {e}"),
            e => format!("{doing}: {e}"),
        }
    }

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
        ServiceManager::local_computer(None::<&OsStr>, access)
            .map_err(describe("opening the service manager"))
    }

    /// `None` if the service is not installed.
    fn open(manager: &ServiceManager, access: ServiceAccess) -> Result<Option<Service>, String> {
        if !query_service_status()?.installed {
            return Ok(None);
        }
        manager
            .open_service(SERVICE_NAME, access)
            .map(Some)
            .map_err(describe("opening the service"))
    }

    fn stop(service: &Service) -> Result<(), String> {
        let stopping = describe("stopping the service");
        let state = || service.query_status().map(|s| s.current_state);
        let deadline = Instant::now() + STOP_TIMEOUT;
        let mut asked = false;
        loop {
            match state().map_err(&stopping)? {
                ServiceState::Stopped => return Ok(()),
                ServiceState::Running if !asked => {
                    service.stop().map_err(&stopping)?;
                    asked = true;
                }
                _ if Instant::now() > deadline => return Err("the service does not stop".into()),
                _ => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// Asks Windows, because users can change the environment variables that also tell.
    fn known_folder(id: &GUID) -> Result<PathBuf, String> {
        // SAFETY: the path is a string that ends with a zero and is ours to free.
        unsafe {
            let path =
                SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
            let copy = path.to_string();
            CoTaskMemFree(Some(path.0.cast()));
            copy.map(PathBuf::from).map_err(|e| e.to_string())
        }
    }

    fn installed_exe() -> Result<PathBuf, String> {
        Ok(known_folder(&FOLDERID_ProgramFiles)?.join(r"Iris\iris-host.exe"))
    }

    fn when_released<T>(mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            match action() {
                Err(e) if e.kind() != io::ErrorKind::NotFound && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(200));
                }
                result => return result,
            }
        }
    }

    /// Whether the service runs another version of this program. `false` if there is none, or if
    /// nothing can tell. Reads both programs whole, so don't call it on the UI thread.
    pub fn installed_service_needs_update() -> bool {
        match (current_exe(), installed_exe()) {
            (Ok(current), Ok(installed)) => differs(&current, &installed).unwrap_or(false),
            _ => false,
        }
    }

    pub(super) fn differs(current: &Path, installed: &Path) -> io::Result<bool> {
        if same_file(current, installed) {
            return Ok(false);
        }
        if fs::metadata(current)?.len() != fs::metadata(installed)?.len() {
            return Ok(true);
        }
        let hash = |path| fs::read(path).map(Sha256::digest);
        Ok(hash(current)? != hash(installed)?)
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }

    pub(super) fn copy_program(from: &Path, to: &Path) -> Result<(), String> {
        if same_file(from, to) {
            return Ok(());
        }
        // Whole before it takes the place of the old one, which stays if anything fails.
        let staged = to.with_extension("new");
        to.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::copy(from, &staged))
            .and_then(|_| when_released(|| fs::rename(&staged, to)))
            .map_err(|e| {
                let _ = fs::remove_file(&staged);
                format!("copying {} to {}: {e}", from.display(), to.display())
            })
    }

    /// Every user may create folders in ProgramData. One that somebody else prepared could hold
    /// pairings of theirs, so only a folder that an installer of Iris made is used again.
    fn prepare_data_dir(dir: &Path) -> Result<(), String> {
        let failed = |e: windows::core::Error| format!("{}: {e}", dir.display());
        match create_private(dir) {
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => {}
            result => return result.map_err(failed),
        }
        let link = fs::symlink_metadata(dir).map_or(true, |m| !m.is_dir());
        if link || !is_private(&security(dir).map_err(failed)?) {
            return Err(format!(
                "{} was not made by Iris. Check what is in it, remove it, and try again",
                dir.display()
            ));
        }
        Ok(())
    }

    /// Private from the start, so that nobody can put files in it first.
    pub(super) fn create_private(dir: &Path) -> windows::core::Result<()> {
        // SAFETY: the descriptor is made by the first call and freed after its last use.
        unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PRIVATE,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let created = CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&attributes));
            LocalFree(Some(HLOCAL(descriptor.0)));
            created
        }
    }

    /// The owner and access rules in Windows' text form.
    pub(crate) fn security(path: &Path) -> windows::core::Result<String> {
        let parts = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut text = PWSTR::null();
        // SAFETY: Windows allocates both results, which are freed after their last use.
        unsafe {
            GetNamedSecurityInfoW(
                &HSTRING::from(path.as_os_str()),
                SE_FILE_OBJECT,
                parts,
                None,
                None,
                None,
                None,
                &mut descriptor,
            )
            .ok()?;
            let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                parts,
                &mut text,
                None,
            );
            LocalFree(Some(HLOCAL(descriptor.0)));
            converted?;
            let copy = String::from_utf16_lossy(text.as_wide());
            LocalFree(Some(HLOCAL(text.0.cast())));
            Ok(copy)
        }
    }

    /// Whether administrators own it and it inherits no access rules.
    pub(super) fn is_private(sddl: &str) -> bool {
        sddl.strip_prefix("O:BAD:")
            .and_then(|rules| rules.split('(').next())
            .is_some_and(|flags| flags.contains('P'))
    }

    /// Lets services and accessibility programs send Ctrl+Alt+Del.
    fn allow_sas() -> Result<(), String> {
        let value = 3u32;
        // SAFETY: the value is as long as said.
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
                w!("SoftwareSASGeneration"),
                REG_DWORD.0,
                Some((&raw const value).cast()),
                size_of::<u32>() as u32,
            )
        }
        .ok()
        .map_err(|e| format!("setting SoftwareSASGeneration: {e}"))
    }

    fn allow_in_firewall(exe: &Path) -> Result<(), String> {
        // Rules with the same name add up, and are deleted together.
        let _ = firewall(&["delete", "rule", FIREWALL_RULE]);
        // A rule for a port needs a protocol.
        for protocol in ["protocol=TCP", "protocol=UDP"] {
            firewall(&[
                "add",
                "rule",
                FIREWALL_RULE,
                "dir=in",
                "action=allow",
                protocol,
                &format!("localport={}", Options::default().port),
                &format!("program={}", exe.display()),
                "profile=domain,private",
            ])?;
        }
        Ok(())
    }

    fn firewall(args: &[&str]) -> Result<(), String> {
        // With its path, because Windows would look next to this program first.
        let output = Command::new(known_folder(&FOLDERID_System)?.join("netsh.exe"))
            .args(["advfirewall", "firewall"])
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("netsh: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&output.stdout);
        Err(format!("changing the firewall: {}", said.trim()))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        fs::{self, Permissions},
        io::{self, Write},
        os::unix::fs::{fchown, lchown, DirBuilderExt, MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
        process::{Command, Output},
        thread,
        time::Duration,
    };

    use tempfile::NamedTempFile;

    use super::{
        agent_state, app_arguments, create_missing_pairings, current_exe, read_pairings,
        ServiceState, AGENTS, HOST_ARGUMENT, SESSION_AGENT,
    };

    /// What the login window's job runs, as root. Not the app, which its user can replace.
    const PROGRAM: &str = "/usr/local/bin/iris-host";
    pub(super) const DATA_DIR: &str = "/Library/Application Support/Iris";
    const LAUNCH_AGENTS: &str = "/Library/LaunchAgents";
    /// Belongs to the user in front of the Mac.
    const CONSOLE: &str = "/dev/console";
    const ROOT: Owner = (0, 0);

    /// User and group.
    type Owner = (u32, u32);

    /// Installs `exe_path`, which must be `iris-host`, for the login window and for the session of
    /// the user who owns `import_pairings_from`, or who is logged in. Needs root.
    ///
    /// The service refuses clients that are not in `import_pairings_from`, a data directory whose
    /// identity and pairings replace the service's.
    ///
    /// The session's job runs the app that `exe_path` comes with, and so has its permissions. The
    /// login window's has only those that the user gives to `/usr/local/bin/iris-host`.
    pub fn install_remote_unlock(
        exe_path: &Path,
        import_pairings_from: Option<&Path>,
    ) -> Result<(), String> {
        let pairings = read_pairings(import_pairings_from)?;
        let program = fs::read(exe_path).map_err(|e| format!("{}: {e}", exe_path.display()))?;
        let session = session_arguments(exe_path)?;
        let user = owner(import_pairings_from.unwrap_or(Path::new(CONSOLE)))?;

        // Files first: without root they fail before anything has changed.
        place(Path::new(PROGRAM), &program, 0o755, ROOT)?;
        // The session's iris-host runs as the user.
        let data_dir = Path::new(DATA_DIR);
        private_dir(data_dir, user)?;
        private_dir(&data_dir.join("files"), user)?;
        for (name, data) in pairings {
            place(&data_dir.join(name), &data, 0o600, user)?;
        }
        for (label, plist) in AGENTS {
            let plist = match label {
                SESSION_AGENT => plist.replace(HOST_ARGUMENT, &session),
                _ => plist.into(),
            };
            place(&plist_path(label), plist.as_bytes(), 0o644, ROOT)?;
        }

        // macOS starts the login window's the next time that appears.
        let domain = format!("gui/{}", user.0);
        stop_agent(user.0)?;
        if launchctl(&["print", &domain])?.status.success() {
            let plist = plist_path(SESSION_AGENT).display().to_string();
            let started = launchctl(&["bootstrap", &domain, &plist])?;
            if !started.status.success() {
                return Err(format!("starting {SESSION_AGENT}: {}", said(&started)));
            }
        }
        Ok(())
    }

    /// Removes both jobs and their program. Needs root. Keeps the data directory, with pairings and
    /// shared files.
    pub fn uninstall_remote_unlock() -> Result<(), String> {
        let mut files = vec![PathBuf::from(PROGRAM)];
        files.extend(AGENTS.map(|(label, _)| plist_path(label)));
        for file in files {
            match fs::remove_file(&file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(format!("{}: {e}", file.display()));
                }
                _ => {}
            }
        }
        let user = owner(Path::new(DATA_DIR)).or_else(|_| owner(Path::new(CONSOLE)))?;
        stop_agent(user.0)
    }

    /// Whether the session's job runs. Needs no special rights, but must run in that session.
    pub fn status() -> Result<ServiceState, String> {
        let job = launchctl(&["list", SESSION_AGENT])?;
        let listed = String::from_utf8_lossy(&job.stdout);
        Ok(agent_state(
            job.status.success().then_some(&*listed),
            plist_path(SESSION_AGENT).exists(),
        ))
    }

    /// Whether the jobs run another program than this app would install. `false` if nothing can
    /// tell. Reads both programs whole, so don't call it on the UI thread.
    pub fn installed_service_needs_update() -> bool {
        let differs = || -> Result<bool, String> {
            let host = host_program()?;
            let session = session_arguments(&host)?;
            let program = fs::read(&host).map_err(|e| e.to_string())?;
            // Not the whole list, to which users may have added options.
            let same_session = fs::read_to_string(plist_path(SESSION_AGENT))
                .is_ok_and(|plist| plist.contains(&session));
            let same_program = fs::read(PROGRAM).is_ok_and(|installed| installed == program);
            Ok(!same_session || !same_program)
        };
        differs().unwrap_or(false)
    }

    /// Installs the `iris-host` that comes with the app after macOS asks for a password or Touch
    /// ID. Blocks until that is done, so don't call it on the UI thread. Stop sharing first: the
    /// service uses the same port.
    pub fn prompt_install_remote_unlock(import_pairings_from: &Path) -> Result<(), String> {
        create_missing_pairings(import_pairings_from)?;
        // Fails before anyone has to enter a password.
        session_arguments(&host_program()?)?;
        elevate(&[
            "--install-service".as_ref(),
            "--import-pairings-from".as_ref(),
            import_pairings_from,
        ])
    }

    /// Like [`prompt_install_remote_unlock`].
    pub fn prompt_uninstall_remote_unlock() -> Result<(), String> {
        elevate(&["--uninstall-service".as_ref()])
    }

    fn elevate(args: &[&Path]) -> Result<(), String> {
        // AppleScript does the quoting.
        let output = Command::new("/usr/bin/osascript")
            .args(["-e", "on run argv"])
            .args(["-e", "set command to \"\""])
            .args(["-e", "repeat with arg in argv"])
            .args(["-e", "set command to command & quoted form of arg & \" \""])
            .args(["-e", "end repeat"])
            .args([
                "-e",
                "do shell script command with administrator privileges",
            ])
            .args(["-e", "end run"])
            .arg(host_program()?)
            .args(args)
            .output()
            .map_err(|e| format!("osascript: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(said(&output))
        }
    }

    /// `iris-host` itself, or the one that comes with the app: in Iris.app's `Resources`, or next to
    /// the app in a build directory.
    pub fn host_program() -> Result<PathBuf, String> {
        let exe = current_exe()?;
        if exe.file_name().is_some_and(|name| name == "iris-host") {
            return Ok(exe);
        }
        let dir = exe.parent().unwrap_or(Path::new("/"));
        [dir.join("../Resources/iris-host"), dir.join("iris-host")]
            .into_iter()
            .find(|path| path.is_file())
            .ok_or_else(|| format!("no iris-host comes with {}", exe.display()))
    }

    /// How the session's job starts the app that `host` comes with, or a copy of `host` if it comes
    /// with none.
    fn session_arguments(host: &Path) -> Result<String, String> {
        let dir = host.parent().unwrap_or(Path::new("/"));
        let app = [dir.join("../MacOS/iris-app"), dir.join("iris-app")]
            .into_iter()
            .find(|path| path.is_file());
        let Some(app) = app else {
            return Ok(HOST_ARGUMENT.into());
        };
        let app = app
            .canonicalize()
            .map_err(|e| format!("{}: {e}", app.display()))?;
        app_arguments(&app)
    }

    fn plist_path(label: &str) -> PathBuf {
        Path::new(LAUNCH_AGENTS).join(format!("{label}.plist"))
    }

    fn owner(path: &Path) -> Result<Owner, String> {
        fs::metadata(path)
            .map(|m| (m.uid(), m.gid()))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Replaces a file as a whole. A link in its place is replaced too, not followed.
    fn place(path: &Path, data: &[u8], mode: u32, (user, group): Owner) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new("/"));
        let write = || -> io::Result<()> {
            fs::create_dir_all(dir)?;
            let mut file = NamedTempFile::new_in(dir)?;
            file.write_all(data)?;
            fchown(file.as_file(), Some(user), Some(group))?;
            // After the owner, whose change may clear bits.
            file.as_file()
                .set_permissions(Permissions::from_mode(mode))?;
            file.as_file().sync_all()?;
            file.persist(path)?;
            Ok(())
        };
        write().map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Creates a directory that only `user` can open, or makes an existing one that.
    fn private_dir(path: &Path, (user, group): Owner) -> Result<(), String> {
        let make = || -> io::Result<()> {
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::other("not a directory"));
            }
            // While it still belongs to root, if it is new.
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
            lchown(path, Some(user), Some(group))
        };
        make().map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Ends the session's job, if it runs, and waits until its port is free.
    fn stop_agent(uid: u32) -> Result<(), String> {
        let job = format!("gui/{uid}/{SESSION_AGENT}");
        launchctl(&["bootout", &job])?;
        for _ in 0..50 {
            if !launchctl(&["print", &job])?.status.success() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(format!("{SESSION_AGENT} does not stop"))
    }

    fn launchctl(args: &[&str]) -> Result<Output, String> {
        Command::new("/bin/launchctl")
            .args(args)
            .output()
            .map_err(|e| format!("launchctl: {e}"))
    }

    fn said(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).trim().into()
    }
}

#[cfg(target_os = "macos")]
pub(crate) use platform::host_program;

/// Any program but the app's own, see the one for macOS.
#[cfg(not(target_os = "macos"))]
pub(crate) fn host_program() -> Result<PathBuf, String> {
    current_exe()
}

#[cfg(any(target_os = "macos", test))]
const SESSION_AGENT: &str = "com.iris.host.agent";

/// The launchd jobs and their property lists. Both are in `/Library/LaunchAgents`, see
/// `docs/MACOS_UNLOCK.md`.
#[cfg(any(target_os = "macos", test))]
const AGENTS: [(&str, &str); 2] = [
    (
        "com.iris.host.daemon",
        include_str!("../../../scripts/macos/com.iris.host.daemon.plist"),
    ),
    (
        SESSION_AGENT,
        include_str!("../../../scripts/macos/com.iris.host.agent.plist"),
    ),
];

/// The program in [`AGENTS`].
#[cfg(any(target_os = "macos", test))]
const HOST_ARGUMENT: &str = "<string>/usr/local/bin/iris-host</string>";

/// What takes the place of [`HOST_ARGUMENT`] in the session's job. macOS gives permissions to the
/// app's bundle, so only a program in it has them.
#[cfg(any(target_os = "macos", test))]
fn app_arguments(app: &Path) -> Result<String, String> {
    let path = app
        .to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", app.display()))?;
    // From the disk image, or where macOS runs a downloaded app that was not moved. Both go away.
    if path.starts_with("/Volumes/") || path.contains("/AppTranslocation/") {
        return Err("Move Iris to the Applications folder and open it there first".into());
    }
    let path = path.replace('&', "&amp;").replace('<', "&lt;");
    Ok(format!(
        "<string>{path}</string>\n\t\t<string>--host</string>"
    ))
}

/// Reads what `launchctl list` prints about a job, `None` if it is not loaded.
#[cfg(any(target_os = "macos", test))]
fn agent_state(listed: Option<&str>, installed: bool) -> ServiceState {
    let has_process = |job: &str| {
        job.lines()
            .any(|line| line.trim_start().starts_with("\"PID\" = "))
    };
    if listed.is_some_and(has_process) {
        ServiceState::Running
    } else if installed || listed.is_some() {
        ServiceState::Stopped
    } else {
        ServiceState::NotInstalled
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use std::path::Path;

    const UNSUPPORTED: &str = "remote unlock needs Windows or macOS";

    pub fn install_remote_unlock(_: &Path, _: Option<&Path>) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn uninstall_remote_unlock() -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn prompt_install_remote_unlock(_: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn prompt_uninstall_remote_unlock() -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairings_are_read_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_pairings(None), Ok(Vec::new()));
        for name in ["identity.key", "tls.pem"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let error = read_pairings(Some(dir.path())).unwrap_err();
        assert!(error.contains("trusted_clients.json"), "{error}");

        std::fs::write(dir.path().join("trusted_clients.json"), "[]").unwrap();
        let pairings = read_pairings(Some(dir.path())).unwrap();
        assert_eq!(pairings.len(), 4);
        assert_eq!(pairings[2], ("trusted_clients.json", b"[]".to_vec()));
        assert_eq!(pairings[3], ("blocked_clients.json", b"[]".to_vec()));

        std::fs::write(dir.path().join("blocked_clients.json"), "blocked").unwrap();
        let pairings = read_pairings(Some(dir.path())).unwrap();
        assert_eq!(pairings[3].1, b"blocked");
    }

    #[test]
    fn a_new_installation_gets_an_identity_and_no_trusted_clients() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("Iris");
        create_missing_pairings(&data).unwrap();
        let created = read_pairings(Some(&data)).unwrap();
        assert_eq!(created[2].1, b"[]");
        assert!(trust::TrustStore::load(&data)
            .unwrap()
            .list_trusted()
            .is_empty());

        // What is there already stays.
        let trusted = trust::TrustStore::load(&data).unwrap();
        trusted.add_trusted(&[7; 32], "laptop").unwrap();
        let before = read_pairings(Some(&data)).unwrap();
        create_missing_pairings(&data).unwrap();
        assert_eq!(read_pairings(Some(&data)).unwrap(), before);
        assert_eq!(before[..2], created[..2]);
    }

    #[test]
    fn agent_state_comes_from_launchctl() {
        let job = |pid| {
            format!(
                "{{\n\t\"LimitLoadToSessionType\" = \"Aqua\";\n\t\"Label\" = \"{SESSION_AGENT}\";\n\t\
                 \"LastExitStatus\" = 256;\n{pid}\t\"Program\" = \"/usr/local/bin/iris-host\";\n}};\n"
            )
        };
        let running = job("\t\"PID\" = 4242;\n");
        assert_eq!(agent_state(Some(&running), true), ServiceState::Running);
        // Between two attempts to start.
        assert_eq!(agent_state(Some(&job("")), true), ServiceState::Stopped);
        assert_eq!(agent_state(None, true), ServiceState::Stopped);
        assert_eq!(agent_state(None, false), ServiceState::NotInstalled);
    }

    #[test]
    fn the_session_runs_the_app_from_where_it_stays() {
        let app = "/Applications/R&D <1>/Iris.app/Contents/MacOS/iris-app";
        let arguments = app_arguments(Path::new(app)).unwrap();
        for (_, plist) in AGENTS {
            assert_eq!(plist.matches(HOST_ARGUMENT).count(), 1);
        }
        let plist = AGENTS[1].1.replace(HOST_ARGUMENT, &arguments);
        let options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let xml = roxmltree::Document::parse_with_options(&plist, options).unwrap();
        let array = xml.descendants().find(|n| n.has_tag_name("array")).unwrap();
        let program: Vec<_> = array
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.text().unwrap())
            .collect();
        assert_eq!(
            program,
            [
                app,
                "--host",
                "--data-dir",
                "/Library/Application Support/Iris"
            ]
        );

        for temporary in [
            "/Volumes/Iris/Iris.app/Contents/MacOS/iris-app",
            "/private/var/folders/ab/T/AppTranslocation/1F/d/Iris.app/Contents/MacOS/iris-app",
        ] {
            assert!(app_arguments(Path::new(temporary)).is_err(), "{temporary}");
        }
    }

    #[test]
    fn launchd_jobs_are_valid_xml_and_start_the_host_in_their_session() {
        for ((label, plist), session) in AGENTS.into_iter().zip(["LoginWindow", "Aqua"]) {
            let options = roxmltree::ParsingOptions {
                allow_dtd: true,
                ..Default::default()
            };
            let xml = roxmltree::Document::parse_with_options(plist, options).unwrap();
            let value = |key: &str| {
                let key = xml
                    .descendants()
                    .find(|n| n.has_tag_name("key") && n.text() == Some(key))
                    .unwrap();
                key.next_sibling_element().unwrap()
            };
            assert_eq!(value("Label").text(), Some(label));
            assert_eq!(value("LimitLoadToSessionType").text(), Some(session));
            assert!(value("RunAtLoad").has_tag_name("true"));
            let program: Vec<_> = value("ProgramArguments")
                .children()
                .filter(|n| n.is_element())
                .map(|n| n.text().unwrap())
                .collect();
            assert_eq!(
                program,
                [
                    "/usr/local/bin/iris-host",
                    "--data-dir",
                    "/Library/Application Support/Iris"
                ]
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_service_with_another_program_is_updated() {
        let dir = tempfile::tempdir().unwrap();
        let [app, installed] = ["app.exe", r"Iris\iris-host.exe"].map(|name| dir.path().join(name));
        std::fs::write(&app, "new 1").unwrap();
        assert!(platform::differs(&app, &installed).is_err());

        platform::copy_program(&app, &installed).unwrap();
        assert!(!platform::differs(&app, &installed).unwrap());
        assert!(!platform::differs(&app, &dir.path().join(r"Iris\..\APP.exe")).unwrap());
        // The same size, then another.
        for old in ["old 1", "oldest"] {
            std::fs::write(&installed, old).unwrap();
            assert!(platform::differs(&app, &installed).unwrap(), "{old}");
        }

        platform::copy_program(&app, &installed).unwrap();
        assert_eq!(std::fs::read(&installed).unwrap(), b"new 1");
        let files = std::fs::read_dir(installed.parent().unwrap()).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn powershell_gets_the_script_as_it_is() {
        use std::os::windows::process::CommandExt;

        let script = r#"[Console]::Write('/i "C:\Ana O''Neil\Iris.msi" /passive'); exit 7"#;
        let output = std::process::Command::new("powershell.exe")
            .raw_arg(platform::script_parameters(script))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert_eq!(said, r#"/i "C:\Ana O'Neil\Iris.msi" /passive"#);
        assert_eq!(output.status.code(), Some(7));
    }

    #[cfg(windows)]
    #[test]
    fn elevated_copy_gets_the_folder_whole() {
        use windows::{core::HSTRING, Win32::UI::Shell::CommandLineToArgvW};

        for dir in [r"C:\Users\Ana Lima\AppData\Roaming\Iris", r"D:\"] {
            let mut line = std::ffi::OsString::from("iris-app.exe ");
            line.push(platform::install_parameters(Path::new(dir)));
            let args: Vec<String> = unsafe {
                let mut count = 0;
                let args = CommandLineToArgvW(&HSTRING::from(&line), &mut count);
                (1..count as usize)
                    .map(|i| (*args.add(i)).to_string().unwrap())
                    .collect()
            };
            let options = crate::cli::Options::parse(args).unwrap().unwrap();
            assert_eq!(options.mode, crate::cli::Mode::InstallService);
            // Paths compare without the dot.
            assert_eq!(
                options.import_pairings_from.as_deref(),
                Some(Path::new(dir))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn only_folders_that_administrators_made_private_are_reused() {
        use windows::Win32::Foundation::ERROR_INVALID_OWNER;

        // As `install-service.ps1` makes them.
        assert!(platform::is_private("O:BAD:PAI(A;OICI;FA;;;SY)"));
        assert!(!platform::is_private(
            "O:BAD:AI(A;OICIID;FA;;;SY)(A;;FA;;;PU)"
        ));

        let dir = tempfile::tempdir().unwrap();
        assert!(!platform::is_private(
            &platform::security(dir.path()).unwrap()
        ));
        let private = dir.path().join("private");
        match platform::create_private(&private) {
            Ok(()) => assert!(platform::is_private(&platform::security(&private).unwrap())),
            // Without administrator rights.
            Err(e) => assert_eq!(e.code(), ERROR_INVALID_OWNER.to_hresult()),
        }
    }
}

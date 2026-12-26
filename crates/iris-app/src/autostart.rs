//! Starts the app in the background when the user signs in.

use std::path::Path;

/// Tells the app to start without its main window.
pub const MINIMIZED: &str = "--minimized";

/// Makes signing in start this program, or no longer.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if !enabled {
        return platform::unregister();
    }
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    platform::register(&program)
}

/// Whether signing in starts Iris: `false` too if the program was moved since.
pub fn is_enabled() -> bool {
    platform::registered_program().is_some_and(|program| Path::new(&program).exists())
}

#[cfg(any(windows, target_os = "macos", test))]
fn unicode(program: &Path) -> Result<&str, String> {
    program
        .to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", program.display()))
}

#[cfg(any(windows, test))]
fn run_command(program: &Path) -> Result<String, String> {
    Ok(format!("\"{}\" {MINIMIZED}", unicode(program)?))
}

#[cfg(any(windows, test))]
fn program_in_command(command: &str) -> Option<String> {
    let (program, _) = command.strip_prefix('"')?.split_once('"')?;
    Some(program.into())
}

#[cfg(any(target_os = "macos", test))]
const LABEL: &str = "com.iris.app.autostart";

#[cfg(any(target_os = "macos", test))]
fn launch_agent(program: &Path) -> Result<String, String> {
    let program = unicode(program)?;
    // From the disk image, or where macOS runs a downloaded app that was not moved. Both go away.
    if program.starts_with("/Volumes/") || program.contains("/AppTranslocation/") {
        return Err("Move Iris to the Applications folder first".into());
    }
    let program = program
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>{MINIMIZED}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
    ))
}

/// Reads what [`launch_agent`] writes.
#[cfg(any(target_os = "macos", test))]
fn program_in_launch_agent(plist: &str) -> Option<String> {
    let (_, arguments) = plist.split_once("<array>")?;
    let (_, program) = arguments.split_once("<string>")?;
    let (program, _) = program.split_once("</string>")?;
    let program = program.replace("&lt;", "<").replace("&gt;", ">");
    Some(program.replace("&amp;", "&"))
}

#[cfg(windows)]
mod platform {
    use std::path::Path;

    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };

    const KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const NAME: PCWSTR = w!("Iris");

    pub fn register(program: &Path) -> Result<(), String> {
        let command = HSTRING::from(super::run_command(program)?);
        // The end of the text has to be stored too.
        let size = (command.len() + 1) * size_of::<u16>();
        // SAFETY: an `HSTRING` that is not empty ends with a zero, so it is as long as said.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                KEY,
                NAME,
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                size as u32,
            )
        }
        .ok()
        .map_err(|error| error.to_string())
    }

    pub fn unregister() -> Result<(), String> {
        // SAFETY: only constants.
        let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, NAME) };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        result.ok().map_err(|error| error.to_string())
    }

    pub fn registered_program() -> Option<String> {
        let read = |data: Option<*mut u16>, size: &mut u32| {
            // SAFETY: `data` has room for `size` bytes, or is absent to ask for the size.
            unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    KEY,
                    NAME,
                    RRF_RT_REG_SZ,
                    None,
                    data.map(|data| data.cast()),
                    Some(size),
                )
            }
            .ok()
            .ok()
        };
        let mut size = 0;
        read(None, &mut size)?;
        let mut command = vec![0u16; size as usize / size_of::<u16>()];
        read(Some(command.as_mut_ptr()), &mut size)?;
        super::program_in_command(&String::from_utf16(&command).ok()?)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    fn file() -> Option<PathBuf> {
        let name = format!("Library/LaunchAgents/{}.plist", super::LABEL);
        Some(dirs::home_dir()?.join(name))
    }

    /// launchd reads the file at the next login. Loading it now would start a second Iris.
    pub fn register(program: &Path) -> Result<(), String> {
        let agent = super::launch_agent(program)?;
        let file = file().ok_or("no home directory")?;
        file.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&file, agent))
            .map_err(|error| format!("{}: {error}", file.display()))
    }

    /// Leaves a loaded job alone: ending it would end the Iris that it started.
    pub fn unregister() -> Result<(), String> {
        let file = file().ok_or("no home directory")?;
        match fs::remove_file(&file) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(format!("{}: {error}", file.display()))
            }
            _ => Ok(()),
        }
    }

    pub fn registered_program() -> Option<String> {
        super::program_in_launch_agent(&fs::read_to_string(file()?).ok()?)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use std::path::Path;

    pub fn register(_: &Path) -> Result<(), String> {
        Err("starting on login needs Windows or macOS".into())
    }

    pub fn unregister() -> Result<(), String> {
        Ok(())
    }

    pub fn registered_program() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_path_with_spaces_stays_one_argument() {
        let program = r"C:\Program Files\Iris\iris-app.exe";
        let command = run_command(Path::new(program)).unwrap();
        assert_eq!(
            command,
            r#""C:\Program Files\Iris\iris-app.exe" --minimized"#
        );
        assert_eq!(program_in_command(&command).as_deref(), Some(program));
    }

    #[test]
    fn the_launch_agent_escapes_the_path() {
        let program = "/Applications/R&D <1> &lt;/Iris.app/Contents/MacOS/iris-app";
        let agent = launch_agent(Path::new(program)).unwrap();
        assert!(agent.contains(
            "<array>\n\t\t<string>/Applications/R&amp;D &lt;1&gt; &amp;lt;/Iris.app/Contents/MacOS/iris-app</string>\n\t\t<string>--minimized</string>\n\t</array>"
        ));
        for setting in [
            "<key>Label</key>\n\t<string>com.iris.app.autostart</string>",
            "<key>RunAtLoad</key>\n\t<true/>",
            "<key>LimitLoadToSessionType</key>\n\t<string>Aqua</string>",
            "<key>ProcessType</key>\n\t<string>Interactive</string>",
        ] {
            assert!(agent.contains(setting), "{setting}");
        }
        assert_eq!(program_in_launch_agent(&agent).as_deref(), Some(program));
    }

    #[test]
    fn a_mac_app_that_will_go_away_is_refused() {
        for temporary in [
            "/Volumes/Iris/Iris.app/Contents/MacOS/iris-app",
            "/private/var/folders/ab/T/AppTranslocation/1F/d/Iris.app/Contents/MacOS/iris-app",
        ] {
            let error = launch_agent(Path::new(temporary)).unwrap_err();
            assert_eq!(error, "Move Iris to the Applications folder first");
        }
    }
}

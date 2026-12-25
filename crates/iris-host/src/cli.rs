//! The command line of `iris-host`.

use std::{ffi::OsString, path::PathBuf};

pub const USAGE: &str = "\
Usage: iris-host [options]
  --port <port>            TCP port to listen on (default: 7890)
  --name <name>            Name shown to clients (default: the computer's)
  --data-dir <dir>         Where the identity, certificate and pairings are kept
  --files-root <dir>       Folder shared with clients (default: files in the data directory)
  --auto-approve-pairing   Pair with every client that asks. Anyone who can reach the
                           port then controls this computer: use it for testing only.

Windows only, see docs/WINDOWS_UNLOCK.md:
  --service                Run as IrisHostService. Only Windows can start this.
  --worker                 The host that the service starts in the console session.
                           It stops when its standard input closes.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// In the foreground, as the user who started it.
    #[default]
    User,
    Service,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub port: u16,
    pub name: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub files_root: Option<PathBuf>,
    pub auto_approve_pairing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::User,
            port: 7890,
            name: None,
            data_dir: None,
            files_root: None,
            auto_approve_pairing: false,
        }
    }
}

impl Options {
    /// Reads the arguments after the program's name. `None` if they ask for help.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Self>, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value\n{USAGE}"));
            match arg.as_str() {
                "--port" => {
                    let port = value()?;
                    options.port = port.parse().map_err(|_| format!("bad port {port:?}"))?;
                }
                "--name" => options.name = Some(value()?),
                "--data-dir" => options.data_dir = Some(value()?.into()),
                "--files-root" => options.files_root = Some(value()?.into()),
                "--auto-approve-pairing" => options.auto_approve_pairing = true,
                "--service" | "--worker" if options.mode != Mode::User => {
                    return Err("use only one of --service and --worker".into());
                }
                "--service" => options.mode = Mode::Service,
                "--worker" => options.mode = Mode::Worker,
                "--help" | "-h" => return Ok(None),
                _ => return Err(format!("unknown option {arg}\n{USAGE}")),
            }
        }
        Ok(Some(options))
    }

    /// The arguments that make a worker do what this service was told to.
    pub fn worker_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--worker".into(), "--port".into()];
        args.push(self.port.to_string().into());
        for (flag, value) in [
            ("--data-dir", self.data_dir.as_ref().map(OsString::from)),
            ("--files-root", self.files_root.as_ref().map(OsString::from)),
            ("--name", self.name.as_ref().map(OsString::from)),
        ] {
            if let Some(value) = value {
                args.extend([flag.into(), value]);
            }
        }
        if self.auto_approve_pairing {
            args.push("--auto-approve-pairing".into());
        }
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Option<Options>, String> {
        Options::parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn flags_choose_the_mode_port_and_folder() {
        assert_eq!(parse(""), Ok(Some(Options::default())));
        let options = |mode| Options {
            mode,
            port: 8000,
            data_dir: Some(r"C:\ProgramData\Iris".into()),
            ..Options::default()
        };
        let rest = r"--port 8000 --data-dir C:\ProgramData\Iris";
        for (flag, mode) in [
            ("", Mode::User),
            ("--service", Mode::Service),
            ("--worker", Mode::Worker),
        ] {
            assert_eq!(parse(&format!("{flag} {rest}")), Ok(Some(options(mode))));
            assert_eq!(parse(&format!("{rest} {flag}")), Ok(Some(options(mode))));
        }
        assert_eq!(parse("--port 1 --help"), Ok(None));
        for bad in [
            "--service --worker",
            "--worker --service",
            "--port",
            "--port 65536",
            "--data-dir",
            "--serve",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn worker_gets_everything_the_service_was_told() {
        let service = Options {
            mode: Mode::Service,
            port: 8000,
            name: Some("Front desk".into()),
            data_dir: Some(r"C:\Program Data\Iris".into()),
            files_root: Some(r"D:\Shared".into()),
            auto_approve_pairing: true,
        };
        let args = service.worker_args().into_iter();
        let worker = Options::parse(args.map(|a| a.into_string().unwrap()));
        let mode = Mode::Worker;
        assert_eq!(worker, Ok(Some(Options { mode, ..service })));
    }
}

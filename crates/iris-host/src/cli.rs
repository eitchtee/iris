//! The command line of `iris-host`, part of which the app takes too.

use std::{error::Error, ffi::OsString, path::PathBuf};

use tokio::sync::{mpsc, oneshot};

use crate::{control_ipc, default_data_dir, self_install, HostConfig, HostServer};

pub const USAGE: &str = "\
Usage: iris-host [options]
  --port <port>            TCP port to listen on (default: 7890)
  --name <name>            Name shown to clients (default: the computer's)
  --data-dir <dir>         Where the identity, certificate and pairings are kept
  --files-root <dir>       Limit file transfer to this folder (default: the whole system)
  --auto-approve-pairing   Pair with every client that asks. Anyone who can reach the
                           port then controls this computer: use it for testing only.

Remote unlock, see docs/WINDOWS_UNLOCK.md and docs/MACOS_UNLOCK.md. Both need
administrator rights:
  --install-service        Install or update the service that keeps the lock screen reachable
  --import-pairings-from <dir>
                           With --install-service: take over the identity and the paired
                           clients in this data directory. The service refuses all others.
  --uninstall-service      Remove the service, but keep its data

Windows only:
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
    InstallService,
    UninstallService,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub port: u16,
    pub name: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub files_root: Option<PathBuf>,
    pub auto_approve_pairing: bool,
    pub import_pairings_from: Option<PathBuf>,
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
            import_pairings_from: None,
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
                "--import-pairings-from" => options.import_pairings_from = Some(value()?.into()),
                "--help" | "-h" => return Ok(None),
                _ => match subcommand(&arg) {
                    Some(_) if options.mode != Mode::User => {
                        return Err(format!("{arg} cannot be used with another subcommand"));
                    }
                    Some(mode) => options.mode = mode,
                    None => return Err(format!("unknown option {arg}\n{USAGE}")),
                },
            }
        }
        if options.import_pairings_from.is_some() && options.mode != Mode::InstallService {
            return Err("--import-pairings-from needs --install-service".into());
        }
        // The service has fixed settings, so ignoring other options would surprise.
        let alone = Self {
            mode: options.mode,
            import_pairings_from: options.import_pairings_from.clone(),
            ..Self::default()
        };
        if matches!(options.mode, Mode::InstallService | Mode::UninstallService) && options != alone
        {
            return Err("the service cannot be installed or removed with other options".into());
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

    /// Does what the command line asks for, until it is done or told to stop.
    #[cfg_attr(not(windows), allow(unused_mut))]
    pub fn run(mut self) -> Result<(), Box<dyn Error>> {
        let mut log =
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
        #[cfg(windows)]
        if matches!(self.mode, Mode::Service | Mode::Worker) {
            // Nobody sees their output.
            let dir = self
                .data_dir
                .take()
                .or_else(crate::win_service::shared_data_dir);
            let dir = dir.ok_or("no ProgramData directory: use --data-dir")?;
            let file = crate::win_service::open_log(&dir)
                .map_err(|e| format!("cannot write a log to {}: {e}", dir.display()))?;
            log.target(env_logger::Target::Pipe(Box::new(file)));
            self.data_dir = Some(dir);
        }
        log.init();

        let mode = self.mode;
        let result = match mode {
            Mode::InstallService => self_install::host_program()
                .and_then(|program| {
                    let pairings = self.import_pairings_from.as_deref();
                    self_install::install_remote_unlock(&program, pairings)
                })
                .map_err(Into::into),
            Mode::UninstallService => self_install::uninstall_remote_unlock().map_err(Into::into),
            #[cfg(windows)]
            Mode::Service => crate::win_service::run(self).map_err(Into::into),
            #[cfg(not(windows))]
            Mode::Service | Mode::Worker => Err("--service and --worker need Windows".into()),
            // AppKit, which the privacy screen needs, works only on the main thread.
            #[cfg(target_os = "macos")]
            _ => iris_voxl::mac::run_beside_appkit(|| serve(self).map_err(|e| e.to_string()))
                .map_err(Into::into),
            #[cfg(not(target_os = "macos"))]
            _ => serve(self),
        };
        if let Err(e) = &result {
            match mode {
                Mode::Service | Mode::Worker => log::error!("{e}"),
                #[cfg(windows)]
                Mode::InstallService | Mode::UninstallService => {
                    self_install::show_error(&e.to_string());
                }
                _ => {}
            }
        }
        result
    }
}

fn subcommand(arg: &str) -> Option<Mode> {
    Some(match arg {
        "--service" => Mode::Service,
        "--worker" => Mode::Worker,
        "--install-service" => Mode::InstallService,
        "--uninstall-service" => Mode::UninstallService,
        _ => return None,
    })
}

/// Lets the app stand in for `iris-host`: runs the subcommand that this process was started with, or
/// returns `None` if there is none and the app should open.
pub fn try_run_subcommand_from_args() -> Option<Result<(), Box<dyn Error>>> {
    std::env::args_os()
        .skip(1)
        .any(|arg| arg.to_str().and_then(subcommand).is_some())
        .then(|| match Options::parse(std::env::args().skip(1))? {
            Some(options) => options.run(),
            None => Err(USAGE.into()),
        })
}

#[tokio::main]
async fn serve(options: Options) -> Result<(), Box<dyn Error>> {
    let (pairing, prompts) = mpsc::channel(8);
    let (session_events, sessions) = mpsc::unbounded_channel();
    let data_dir = options
        .data_dir
        .or_else(default_data_dir)
        .ok_or("no home directory: use --data-dir")?;
    iris_voxl::display_mode::recover_stale_modes(&data_dir);
    let mut config = HostConfig::new(data_dir.clone(), pairing);
    config.sessions = Some(session_events);
    config.bind_addr.set_port(options.port);
    // On macOS, only the folder tells the service's jobs from an `iris-host` that a user started.
    config.require_app_connected = options.mode == Mode::Worker
        || self_install::service_data_dir().is_some_and(|dir| dir == data_dir);
    if let Some(name) = options.name {
        config.device_name = name;
    }
    if let Some(files_root) = options.files_root {
        config.files = crate::FileAccess::Jailed(files_root);
    }

    let host = HostServer::start(config).await?;
    let status = host.status();
    println!("Listening on {}", status.bind_addr);
    println!("Device ID:   {}", status.device_id);
    println!("Certificate: {}", host.tls_fingerprint());

    let stop = async {
        if options.mode == Mode::Worker {
            service_gone().await;
            Ok(())
        } else {
            tokio::signal::ctrl_c().await
        }
    };
    let auto_approve = options.auto_approve_pairing;
    tokio::select! {
        stopped = stop => stopped?,
        () = control_ipc::serve(&host, &data_dir, prompts, sessions, auto_approve) => {}
    }
    host.shutdown().await;
    Ok(())
}

/// The service holds the other end of standard input for as long as it wants this worker.
async fn service_gone() {
    let (gone, wait) = oneshot::channel();
    // Not tokio's, which would keep the runtime from ending.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        let _ = gone.send(());
    });
    let _ = wait.await;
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
    fn installer_takes_only_pairings() {
        let install = Options {
            mode: Mode::InstallService,
            import_pairings_from: Some(r"C:\Users\Ana\Iris".into()),
            ..Options::default()
        };
        let pairings = r"--import-pairings-from C:\Users\Ana\Iris";
        assert_eq!(
            parse(&format!("--install-service {pairings}")),
            Ok(Some(install.clone()))
        );
        assert_eq!(
            parse(&format!("{pairings} --install-service")),
            Ok(Some(install))
        );
        let uninstall = Options {
            mode: Mode::UninstallService,
            ..Options::default()
        };
        assert_eq!(parse("--uninstall-service"), Ok(Some(uninstall)));
        for bad in [
            "--install-service --uninstall-service",
            "--install-service --service",
            "--install-service --auto-approve-pairing",
            "--install-service --port 8000",
            "--install-service --import-pairings-from",
            "--uninstall-service --import-pairings-from a",
            "--service --import-pairings-from a",
            "--import-pairings-from a",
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
            import_pairings_from: None,
        };
        let args = service.worker_args().into_iter();
        let worker = Options::parse(args.map(|a| a.into_string().unwrap()));
        let mode = Mode::Worker;
        assert_eq!(worker, Ok(Some(Options { mode, ..service })));
    }
}

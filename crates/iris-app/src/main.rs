#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iris_host::cli::{Options, USAGE};

/// Shares this device without a window, as `iris-host` with the options after `--host` does. On
/// macOS, the service for remote unlock starts the app like this to have its permissions.
fn run_host_from_args() -> Option<Result<(), Box<dyn std::error::Error>>> {
    (std::env::args_os().nth(1)? == "--host").then(|| {
        match Options::parse(std::env::args().skip(2))? {
            Some(options) => options.run(),
            None => Err(USAGE.into()),
        }
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(result) = run_host_from_args() {
        return result;
    }
    // The service and its installer, for which the app alone is enough on Windows.
    if let Some(result) = iris_host::cli::try_run_subcommand_from_args() {
        return result;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let store = iris_app::Store::open_default()?;
    iris_host::recover_stale_modes(store.dir());
    let integrations = iris_app::backends::all(&store, runtime.handle());
    let minimized = std::env::args_os().any(|arg| arg == iris_app::autostart::MINIMIZED);
    iris_app::run(store, runtime.handle().clone(), integrations, minimized);
    Ok(())
}

//! Runs a host without a user interface.

use iris_host::{
    cli::{Mode, Options, USAGE},
    default_data_dir, FileAccess, HostConfig, HostServer,
};
use tokio::sync::{mpsc, oneshot};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let Some(mut options) = Options::parse(std::env::args().skip(1))?
    else {
        println!("{USAGE}");
        return Ok(());
    };
    let mut log =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    #[cfg(windows)]
    if options.mode != Mode::User {
        // Nobody sees their output.
        let dir = options
            .data_dir
            .take()
            .or_else(iris_host::win_service::shared_data_dir);
        let dir = dir.ok_or("no ProgramData directory: use --data-dir")?;
        let file = iris_host::win_service::open_log(&dir)
            .map_err(|e| format!("cannot write a log to {}: {e}", dir.display()))?;
        log.target(env_logger::Target::Pipe(Box::new(file)));
        options.data_dir = Some(dir);
    }
    log.init();

    let mode = options.mode;
    let result = match mode {
        #[cfg(windows)]
        Mode::Service => iris_host::win_service::run(options).map_err(Into::into),
        #[cfg(not(windows))]
        Mode::Service | Mode::Worker => Err("--service and --worker need Windows".into()),
        _ => run(options),
    };
    if let (Err(e), Mode::Service | Mode::Worker) = (&result, mode) {
        log::error!("{e}");
    }
    result
}

#[tokio::main]
async fn run(options: Options) -> Result<()> {
    let (pairing, mut prompts) = mpsc::channel(8);
    let data_dir = options
        .data_dir
        .or_else(default_data_dir)
        .ok_or("no home directory: use --data-dir")?;
    let mut config = HostConfig::new(data_dir, pairing);
    config.bind_addr.set_port(options.port);
    if let Some(name) = options.name {
        config.device_name = name;
    }
    if let Some(files_root) = options.files_root {
        config.files = FileAccess::Jailed(files_root);
    }

    let host = HostServer::start(config).await?;
    let status = host.status();
    println!("Listening on {}", status.bind_addr);
    println!("Device ID:   {}", status.device_id);
    println!("Certificate: {}", host.tls_fingerprint());

    let auto_approve = options.auto_approve_pairing;
    tokio::spawn(async move {
        while let Some(prompt) = prompts.recv().await {
            let (name, id) = (&prompt.device_name, &prompt.device_id);
            if auto_approve {
                log::warn!("pairing with {name} ({id}) without asking");
            } else {
                log::warn!("refused to pair with {name} ({id}): --auto-approve-pairing is off");
            }
            let _ = prompt.responder.send(auto_approve);
        }
    });

    if options.mode == Mode::Worker {
        service_gone().await;
    } else {
        tokio::signal::ctrl_c().await?;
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

//! Runs a host without a user interface.

use std::path::PathBuf;

use iris_host::{default_data_dir, HostConfig, HostServer};
use tokio::sync::mpsc;

const USAGE: &str = "\
Usage: iris-host [options]
  --port <port>            TCP port to listen on (default: 7890)
  --name <name>            Name shown to clients (default: the computer's)
  --data-dir <dir>         Where the identity, certificate and pairings are kept
  --files-root <dir>       Folder shared with clients (default: files in the data directory)
  --auto-approve-pairing   Pair with every client that asks. Anyone who can reach the
                           port then controls this computer: use it for testing only.";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let (pairing, mut prompts) = mpsc::channel(8);
    let mut config = HostConfig::new(PathBuf::new(), pairing);
    let (mut data_dir, mut files_root, mut auto_approve) = (None, None, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value\n{USAGE}"));
        match arg.as_str() {
            "--port" => {
                let port = value()?;
                let port = port.parse().map_err(|_| format!("bad port {port:?}"))?;
                config.bind_addr.set_port(port);
            }
            "--name" => config.device_name = value()?,
            "--data-dir" => data_dir = Some(PathBuf::from(value()?)),
            "--files-root" => files_root = Some(PathBuf::from(value()?)),
            "--auto-approve-pairing" => auto_approve = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(format!("unknown option {arg}\n{USAGE}").into()),
        }
    }
    config.data_dir = data_dir
        .or_else(default_data_dir)
        .ok_or("no home directory: use --data-dir")?;
    config.files_root = files_root.unwrap_or_else(|| config.data_dir.join("files"));

    let host = HostServer::start(config).await?;
    let status = host.status();
    println!("Listening on {}", status.bind_addr);
    println!("Device ID:   {}", status.device_id);
    println!("Certificate: {}", host.tls_fingerprint());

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

    tokio::signal::ctrl_c().await?;
    host.shutdown().await;
    Ok(())
}

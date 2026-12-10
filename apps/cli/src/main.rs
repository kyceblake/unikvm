mod clipboard;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod file_drop;
mod identity;

use std::env;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use tokio::time::timeout;
use unikvm_platform::local::{Endpoint, STATUS_TIMEOUT};
use unikvm_protocol::local::{Status, query};

use crate::identity::{USAGE, identity_command, verify_command};

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("unikvm: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match command.as_deref().and_then(|arg| arg.to_str()) {
        Some("status") if args.next().is_none() => {}
        Some("connect") if args.next().is_none() => {
            return desktop_command(unikvm_protocol::tray::Command::Connect);
        }
        Some("disconnect") if args.next().is_none() => {
            return desktop_command(unikvm_protocol::tray::Command::Disconnect);
        }
        Some("clipboard") if args.next().is_none() => return clipboard::open(false),
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        Some("drag-receive") => return file_drop::receive(args),
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        Some("drag-receive") => bail!("native file drops require Windows or macOS"),
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        Some("drag-source") => return file_drop::source(args),
        Some("tray") => {
            let agent_owned = match args.next().as_deref().and_then(|value| value.to_str()) {
                None => false,
                Some("--agent") => true,
                _ => bail!(USAGE),
            };
            anyhow::ensure!(args.next().is_none(), USAGE);
            return clipboard::open(agent_owned);
        }
        Some("clipboard-approval") => {
            let id = args
                .next()
                .and_then(|value| value.to_str()?.parse::<u64>().ok())
                .context("expected a clipboard approval identifier")?;
            anyhow::ensure!(args.next().is_none(), USAGE);
            return clipboard::prompt(id);
        }
        Some("identity") => return identity_command(args),
        Some("peer") => return verify_command(args),
        Some("-h" | "--help") if args.next().is_none() => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => bail!(USAGE),
    }

    let status = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(read_status())?;
    println!(
        "Agent ready (PID {}, up {}s)",
        status.pid, status.uptime_secs
    );
    Ok(())
}

async fn read_status() -> Result<Status> {
    let endpoint = Endpoint::for_current_user().context("locate local agent endpoint")?;
    timeout(STATUS_TIMEOUT, async {
        let mut stream = endpoint.connect().await.context("connect to local agent")?;
        query(&mut stream).await.context("read local agent status")
    })
    .await
    .context("local agent status timed out")?
}

fn desktop_command(command: unikvm_protocol::tray::Command) -> Result<()> {
    let endpoint = Endpoint::for_current_user().context("locate local agent endpoint")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            timeout(STATUS_TIMEOUT, async {
                let mut stream = endpoint.connect().await.context("connect to local agent")?;
                anyhow::ensure!(
                    unikvm_protocol::local::tray_command(&mut stream, command).await?,
                    "agent rejected the command in its current state"
                );
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("local agent command timed out")?
        })
}

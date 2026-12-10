#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
use {
    tokio::sync::{mpsc, watch},
    unikvm_config::ClipboardConfig,
    unikvm_network::PeerEndpoint,
    unikvm_protocol::local::{Approval, ApprovalDecision, ClipboardStatus},
};

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub fn start(
    _: &ClipboardConfig,
    _: Option<&PeerEndpoint>,
    _: watch::Sender<ClipboardStatus>,
    _: watch::Sender<Option<Approval>>,
    _: mpsc::Receiver<ApprovalDecision>,
    _: bool,
) -> anyhow::Result<()> {
    anyhow::bail!("clipboard sharing is available on Windows and macOS");
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod approval;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod staging;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod sync;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub use sync::start;

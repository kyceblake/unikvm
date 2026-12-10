//! Wayland compositor owns presentation pacing; submit input without a second timer.
use std::{
    io,
    time::{Duration, Instant},
};
#[derive(Default)]
pub(super) struct PointerDisplay {
    pub period: Option<Duration>,
}
impl PointerDisplay {
    pub fn update(&mut self) {}
}
pub(super) struct FrameTimer;
impl FrameTimer {
    pub fn new() -> io::Result<Self> {
        Ok(Self)
    }
    pub async fn wait_until(&mut self, due: Instant) -> io::Result<()> {
        tokio::time::sleep_until(due.into()).await;
        Ok(())
    }
}

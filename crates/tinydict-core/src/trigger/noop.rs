//! Trigger stub for platforms without global hooks (Linux/dev).

use super::{StopState, TriggerInner};

pub struct NoopTrigger {
    stop: std::sync::Arc<StopState>,
}

impl NoopTrigger {
    pub fn new(stop: std::sync::Arc<StopState>) -> Self {
        Self { stop }
    }
}

impl TriggerInner for NoopTrigger {
    fn run(&mut self) {
        // Platform not supported: wait until stopped.
        while self.stop.is_alive() {
            std::thread::park_timeout(std::time::Duration::from_millis(100));
        }
    }
}
//! Records the server's actions on the host instead of performing them.

use std::sync::{Arc, Mutex};

use brownout::shutdown::{Host, KillPowerFlag};

/// One action that the server took on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    WroteFlag(KillPowerFlag),
    PoweredOff,
}

/// A host that records each step, so that a test can read the steps after `run` returns.
#[derive(Clone, Default)]
pub struct RecordingHost {
    pub steps: Arc<Mutex<Vec<Step>>>,
    pub shutdown_in_progress: bool,
}

impl Host for RecordingHost {
    fn shutdown_in_progress(&self) -> bool {
        self.shutdown_in_progress
    }

    fn write_kill_power_flag(&mut self, flag: &KillPowerFlag) {
        self.steps
            .lock()
            .unwrap()
            .push(Step::WroteFlag(flag.clone()));
    }

    fn power_off(&mut self) {
        self.steps.lock().unwrap().push(Step::PoweredOff);
    }
}

//! Runs server mode end to end against the simulator.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use brownout::config::ServerConfig;
use brownout::server::{self, Options, ServerError};
use brownout::shutdown::{Host, KillPowerFlag};

const OPTIONS: Options = Options {
    poll_interval: Duration::from_millis(5),
    stop_after_power_off: true,
    socket: None,
};

/// One action that the server took on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    WroteFlag(KillPowerFlag),
    PoweredOff,
}

/// A host that records each step, so that a test can read the steps after `run` returns.
#[derive(Clone, Default)]
struct RecordingHost {
    steps: Arc<Mutex<Vec<Step>>>,
    shutdown_in_progress: bool,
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

fn config(scenario: &str, triggers: &str) -> ServerConfig {
    format!(
        r#"
        [ups.rack]
        name = "Rack UPS"
        driver = "sim"
        scenario = "{}/tests/scenarios/{scenario}.toml"

        [shutdown]
        {triggers}
        client_grace = "50ms"
        outlet_off_after = "60s"
        "#,
        env!("CARGO_MANIFEST_DIR")
    )
    .parse()
    .unwrap()
}

/// Runs the server, and fails the test if the server is still running after five seconds.
async fn run(config: ServerConfig, host: RecordingHost) -> Result<(), ServerError> {
    tokio::time::timeout(Duration::from_secs(5), server::run(config, OPTIONS, host))
        .await
        .expect("the server didn't stop")
}

#[tokio::test]
async fn the_server_writes_the_flag_and_then_powers_the_host_off_in_an_outage() {
    let host = RecordingHost::default();

    run(
        config("long-outage", r#"on_battery_for = "50ms""#),
        host.clone(),
    )
    .await
    .unwrap();

    let steps = host.steps.lock().unwrap();
    let [Step::WroteFlag(flag), Step::PoweredOff] = steps.as_slice() else {
        panic!("unexpected steps: {steps:?}");
    };
    assert_eq!(flag.outlet_off_after, Duration::from_secs(60));
    assert_eq!(flag.identity.model, "Simulated UPS");
}

#[tokio::test]
async fn a_resumed_shutdown_powers_the_host_off_after_client_grace() {
    let host = RecordingHost {
        shutdown_in_progress: true,
        ..RecordingHost::default()
    };

    run(
        config("no-runtime", r#"on_battery_for = "1h""#),
        host.clone(),
    )
    .await
    .unwrap();

    assert_eq!(*host.steps.lock().unwrap(), [Step::PoweredOff]);
}

#[tokio::test]
async fn the_server_stops_when_the_ups_does_not_report_a_reading_that_a_trigger_needs() {
    let result = run(
        config("no-runtime", r#"runtime_below = "5m""#),
        RecordingHost::default(),
    )
    .await;

    assert!(
        matches!(result, Err(ServerError::MissingReading(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_resumed_shutdown_continues_when_the_ups_does_not_report_a_reading_that_a_trigger_needs()
{
    let host = RecordingHost {
        shutdown_in_progress: true,
        ..RecordingHost::default()
    };

    run(
        config("no-runtime", r#"runtime_below = "5m""#),
        host.clone(),
    )
    .await
    .unwrap();

    assert_eq!(*host.steps.lock().unwrap(), [Step::PoweredOff]);
}

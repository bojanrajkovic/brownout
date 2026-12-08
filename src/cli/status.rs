//! Prints what the `status` command reads from the server.

use std::fmt::{self, Write as _};
use std::io::Write;
use std::time::{Duration, SystemTime};

use anyhow::{Context, anyhow, bail};
use brownout::grpc::proto::WatchRequest;
use brownout::grpc::proto::ups_client::UpsClient;
use brownout::grpc::proto::watch_event::Event;
use brownout::model::{
    Alarms, ChargeState, DeviceIdentity, PowerSource, Reading, RealPowerSource, SelfTestResult,
    Snapshot, UpsState,
};
use brownout::policy::{State, Trigger};
use tonic::Status;
use tonic::transport::Channel;

/// The shutdown policy's state, and the trigger that started the shutdown, if a shutdown has
/// started.
type Policy = (State, Option<Trigger>);

/// Prints the UPS's state and the policy's state to `out`. With `follow`, it then prints a line
/// each time either one changes, until the server closes the stream.
///
/// # Errors
///
/// Returns an error if the call fails, if the server sends a message that this version of
/// brownout can't read, or if writing to `out` fails.
pub async fn run(
    mut client: UpsClient<Channel>,
    follow: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let mut stream = client
        .watch(WatchRequest::default())
        .await
        .map_err(|status| anyhow!("the `Watch` call failed: {}", failure(&status)))?
        .into_inner();
    let mut reading: Option<Reading> = None;
    let mut policy: Option<Policy> = None;
    let mut printed_report = false;
    // The last line for the UPS and the last line for the policy. The server sends a snapshot at
    // each poll, so `--follow` prints a snapshot's line only when it differs from the previous
    // snapshot's line.
    let mut last_ups_line = String::new();
    let mut last_policy_line = String::new();

    while let Some(event) = stream.message().await.context("the stream failed")? {
        let (line, last_line) = match event.event {
            Some(Event::Snapshot(snapshot)) => {
                let snapshot = Snapshot::try_from(snapshot)?;
                let line = snapshot_line(&snapshot.state);
                reading = Some(Reading::Live(snapshot));
                (line, &mut last_ups_line)
            }
            Some(Event::Lost(lost)) => {
                reading = Some(lost.try_into()?);
                ("the server lost the UPS".to_owned(), &mut last_ups_line)
            }
            Some(Event::Policy(event)) => {
                let new: Policy = event.try_into()?;
                policy = Some(new);
                (
                    format!("policy {}", policy_text(new)),
                    &mut last_policy_line,
                )
            }
            Some(Event::Shutdown(_)) | None => continue,
        };
        let changed = line != *last_line;
        *last_line = line;

        if printed_report {
            if changed {
                writeln!(out, "{} {last_line}", timestamp(SystemTime::now()))?;
                out.flush()?;
            }
        } else if let (Some(reading), Some(policy)) = (&reading, policy) {
            write!(out, "{}", Report { reading, policy })?;
            out.flush()?;
            if !follow {
                return Ok(());
            }
            printed_report = true;
        }
    }

    if follow {
        bail!("the server closed the stream");
    }
    bail!("the server closed the stream before it sent the UPS's state");
}

/// The full report that `status` prints first.
struct Report<'a> {
    reading: &'a Reading,
    policy: Policy,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut row = |label: &str, value: &dyn fmt::Display| writeln!(f, "{label:<17}{value}");

        row("Policy:", &policy_text(self.policy))?;
        let Some(Snapshot {
            at,
            identity,
            state,
        }) = self.reading.snapshot()
        else {
            return row("UPS:", &"the server has never read it");
        };
        if let Reading::Lost { since, .. } = self.reading {
            row("UPS:", &format!("lost since {}", timestamp(*since)))?;
            row("Last reading:", &timestamp(*at))?;
        }

        write!(f, "{}", UpsReport { identity, state })
    }
}

/// The rows that describe a UPS and one set of its readings.
pub struct UpsReport<'a> {
    pub identity: &'a DeviceIdentity,
    pub state: &'a UpsState,
}

impl fmt::Display for UpsReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut row = |label: &str, value: &dyn fmt::Display| writeln!(f, "{label:<17}{value}");
        let Self { identity, state } = *self;

        row("Model:", identity)?;
        row("Power source:", &power_source(state.power_source))?;
        row("Battery:", &battery(state))?;
        if let Some(runtime) = state.runtime {
            row("Runtime:", &duration(runtime))?;
        }
        if let Some(load) = load(state) {
            row("Load:", &load)?;
        }
        if let Some(nominal) = state.nominal_real_power {
            row("Nominal power:", &format!("{:.0} W", nominal.get()))?;
        }
        let volts = [
            ("Input voltage:", state.input_voltage),
            ("Output voltage:", state.output_voltage),
            ("Battery voltage:", state.battery_voltage),
            ("Low transfer:", state.low_transfer_voltage),
            ("High transfer:", state.high_transfer_voltage),
        ];
        for (label, value) in volts {
            if let Some(value) = value {
                row(label, &format!("{:.1} V", value.get()))?;
            }
        }
        if let Some(result) = state.self_test_result {
            row("Self-test:", &self_test(result))?;
        }
        if let Some(enabled) = state.beeper_enabled {
            row("Beeper:", &if enabled { "on" } else { "off" })?;
        }
        row("Alarms:", &alarms(state))
    }
}

/// Formats a snapshot as one line for `--follow`. The line omits the voltages, because they
/// change with almost every poll.
fn snapshot_line(state: &UpsState) -> String {
    let mut line = format!(
        "{}, battery {}",
        power_source(state.power_source),
        battery(state)
    );
    if let Some(runtime) = state.runtime {
        write!(line, ", runtime {}", duration(runtime)).unwrap();
    }
    if let Some(load) = load(state) {
        write!(line, ", load {load}").unwrap();
    }
    if let Some(result) = state.self_test_result {
        write!(line, ", self-test {}", self_test(result)).unwrap();
    }
    if let Some(enabled) = state.beeper_enabled {
        write!(line, ", beeper {}", if enabled { "on" } else { "off" }).unwrap();
    }
    let alarms = alarms(state);
    if alarms != "none" {
        write!(line, ", alarms: {alarms}").unwrap();
    }

    line
}

/// Describes the policy's state, and the trigger if a shutdown has started.
fn policy_text((state, trigger): Policy) -> String {
    let state = match state {
        State::Online => "online",
        State::OnBattery => "on battery",
        State::ShuttingDown => "shutting down",
        State::PoweringOff => "powering off",
    };
    let trigger = match trigger {
        Some(Trigger::OnBatteryFor) => " (the UPS was on battery for `on_battery_for`)",
        Some(Trigger::RuntimeBelow) => " (the runtime fell below `runtime_below`)",
        Some(Trigger::LostOnBattery) => " (the server lost the UPS while it was on battery)",
        None => "",
    };

    format!("{state}{trigger}")
}

fn power_source(source: PowerSource) -> &'static str {
    match source {
        PowerSource::Mains => "mains",
        PowerSource::Battery => "battery",
        PowerSource::Bypass => "bypass",
    }
}

/// Returns the charge and the charge state, such as `87%, discharging`.
fn battery(state: &UpsState) -> String {
    let charge_state = match state.charge_state {
        ChargeState::Charging => "charging",
        ChargeState::Discharging => "discharging",
        ChargeState::Resting => "resting",
    };

    match state.battery_charge {
        Some(charge) => format!("{:.0}%, {charge_state}", charge.get()),
        None => charge_state.to_owned(),
    }
}

/// Combines the load and the real power, such as `35% (315 W, estimated)`.
fn load(state: &UpsState) -> Option<String> {
    let power = state.real_power.map(|power| {
        let source = match power.source {
            RealPowerSource::Measured => "measured",
            RealPowerSource::Estimated => "estimated",
        };
        format!("{:.0} W, {source}", power.watts.get())
    });

    match (state.load, power) {
        (Some(load), Some(power)) => Some(format!("{:.0}% ({power})", load.get())),
        (Some(load), None) => Some(format!("{:.0}%", load.get())),
        (None, Some(power)) => Some(power),
        (None, None) => None,
    }
}

fn self_test(result: SelfTestResult) -> &'static str {
    match result {
        SelfTestResult::Passed => "passed",
        SelfTestResult::Warning => "passed with a warning",
        SelfTestResult::Failed => "failed",
        SelfTestResult::Aborted => "aborted",
        SelfTestResult::InProgress => "in progress",
        SelfTestResult::NotRun => "not run",
    }
}

fn alarms(state: &UpsState) -> String {
    let names = [
        (
            state.alarms.contains(Alarms::REPLACE_BATTERY),
            "replace battery",
        ),
        (state.alarms.contains(Alarms::OVERLOAD), "overload"),
        (state.ups_low_battery, "low battery"),
    ];
    let set: Vec<&str> = names
        .into_iter()
        .filter_map(|(set, name)| set.then_some(name))
        .collect();

    if set.is_empty() {
        "none".to_owned()
    } else {
        set.join(", ")
    }
}

/// Truncates a duration to whole seconds and formats it, such as `8m 12s`.
fn duration(duration: Duration) -> impl fmt::Display {
    humantime::format_duration(Duration::from_secs(duration.as_secs()))
}

/// Formats a time in UTC, such as `2026-01-02T03:04:05Z`.
fn timestamp(time: SystemTime) -> String {
    /// The first second of the year 10000. RFC 3339 can't represent that year.
    const END: u64 = 253_402_300_800;

    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since_epoch) if since_epoch.as_secs() < END => {
            humantime::format_rfc3339_seconds(time).to_string()
        }
        _ => "an invalid time".to_owned(),
    }
}

/// Formats a failed call's gRPC code and message, such as `PermissionDenied: the caller needs
/// the command permission`.
pub fn failure(status: &Status) -> String {
    format!("{:?}: {}", status.code(), status.message())
}

#[cfg(test)]
mod tests {
    use brownout::model::{DeviceIdentity, Load, Percent, RealPower, Volts, Watts};

    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            at: SystemTime::UNIX_EPOCH,
            identity: DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "CP1500PFCLCD".to_owned(),
                serial: Some("ABC123".to_owned()),
            },
            state: UpsState {
                power_source: PowerSource::Battery,
                charge_state: ChargeState::Discharging,
                ups_low_battery: false,
                alarms: Alarms::REPLACE_BATTERY,
                battery_charge: Some(Percent::new(87.0).unwrap()),
                runtime: Some(Duration::from_secs(492)),
                battery_voltage: None,
                load: Some(Load::new(35.0).unwrap()),
                real_power: Some(RealPower::estimate(
                    Load::new(35.0).unwrap(),
                    Watts::new(900.0).unwrap(),
                )),
                nominal_real_power: Some(Watts::new(900.0).unwrap()),
                input_voltage: Some(Volts::new(0.0).unwrap()),
                output_voltage: Some(Volts::new(120.0).unwrap()),
                low_transfer_voltage: None,
                high_transfer_voltage: None,
                self_test_result: Some(SelfTestResult::Passed),
                beeper_enabled: Some(true),
            },
        }
    }

    #[test]
    fn the_report_has_a_row_for_each_value_that_the_ups_reports() {
        let reading = Reading::Live(snapshot());
        let report = Report {
            reading: &reading,
            policy: (State::ShuttingDown, Some(Trigger::RuntimeBelow)),
        };

        assert_eq!(
            report.to_string(),
            "\
Policy:          shutting down (the runtime fell below `runtime_below`)
Model:           0764:0501 CP1500PFCLCD (serial ABC123)
Power source:    battery
Battery:         87%, discharging
Runtime:         8m 12s
Load:            35% (315 W, estimated)
Nominal power:   900 W
Input voltage:   0.0 V
Output voltage:  120.0 V
Self-test:       passed
Beeper:          on
Alarms:          replace battery
"
        );
    }

    #[test]
    fn the_report_for_a_lost_ups_has_the_last_reading() {
        let reading = Reading::Lost {
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(60),
            last: Some(snapshot()),
        };
        let report = Report {
            reading: &reading,
            policy: (State::OnBattery, None),
        }
        .to_string();

        assert!(report.starts_with(
            "\
Policy:          on battery
UPS:             lost since 1970-01-01T00:01:00Z
Last reading:    1970-01-01T00:00:00Z
Model:           0764:0501 CP1500PFCLCD (serial ABC123)
"
        ));
    }

    #[test]
    fn the_report_for_a_ups_that_the_server_has_never_read_has_no_values() {
        let reading = Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: None,
        };
        let report = Report {
            reading: &reading,
            policy: (State::Online, None),
        };

        assert_eq!(
            report.to_string(),
            "\
Policy:          online
UPS:             the server has never read it
"
        );
    }

    #[test]
    fn the_follow_line_has_the_values_that_change_in_an_outage() {
        assert_eq!(
            snapshot_line(&snapshot().state),
            "battery, battery 87%, discharging, runtime 8m 12s, load 35% (315 W, estimated), \
             self-test passed, beeper on, alarms: replace battery"
        );
    }

    #[test]
    fn timestamp_returns_an_invalid_time_for_a_time_before_1970() {
        let before_1970 = SystemTime::UNIX_EPOCH - Duration::from_secs(1);

        assert_eq!(timestamp(before_1970), "an invalid time");
    }
}

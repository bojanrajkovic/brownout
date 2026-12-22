//! The shutdown policy is a state machine that decides when the hosts on a UPS must shut down.
//!
//! The caller does all the I/O. It passes each event to the machine with the current time, and
//! carries out the actions that the machine returns.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::model::{Capabilities, PowerSource, Reading};

/// How long the runtime must stay below `runtime_below` before the trigger fires. One low reading
/// isn't enough, because a UPS can report a single wrong value and a shutdown can't be cancelled.
const LOW_RUNTIME_FOR: Duration = Duration::from_secs(3);

/// The conditions that start a shutdown while the UPS is on battery. A policy has at least one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Triggers {
    /// Shut down after the UPS has been on battery this long.
    OnBatteryFor(Duration),
    /// Shut down when the UPS reports less runtime than this.
    RuntimeBelow(Duration),
    /// Shut down when either condition is met.
    Both {
        on_battery_for: Duration,
        runtime_below: Duration,
    },
}

impl Triggers {
    fn on_battery_for(self) -> Option<Duration> {
        match self {
            Self::OnBatteryFor(limit)
            | Self::Both {
                on_battery_for: limit,
                ..
            } => Some(limit),
            Self::RuntimeBelow(_) => None,
        }
    }

    fn runtime_below(self) -> Option<Duration> {
        match self {
            Self::RuntimeBelow(threshold)
            | Self::Both {
                runtime_below: threshold,
                ..
            } => Some(threshold),
            Self::OnBatteryFor(_) => None,
        }
    }
}

/// When to start a shutdown, and how long to wait for clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownPolicy {
    pub triggers: Triggers,
    /// Shut down when the UPS has been lost this long and its last reading was on battery.
    pub lost_on_battery_for: Duration,
    /// How long the server waits for clients to disconnect before it powers itself off.
    pub client_grace: Duration,
}

/// A trigger is configured, but the UPS doesn't report the reading the trigger needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the `{trigger}` trigger is set, but the UPS doesn't report {reading}")]
pub struct MissingReading {
    trigger: &'static str,
    reading: &'static str,
}

impl ShutdownPolicy {
    /// Checks that the UPS reports every reading that the configured triggers need. The caller runs
    /// this on the first reading.
    ///
    /// # Errors
    ///
    /// Returns [`MissingReading`] if `runtime_below` is set and the UPS doesn't report its
    /// runtime, because the trigger could never fire.
    pub fn check_readings(&self, capabilities: Capabilities) -> Result<(), MissingReading> {
        if self.triggers.runtime_below().is_some() && !capabilities.reports_runtime {
            return Err(MissingReading {
                trigger: "runtime_below",
                reading: "its runtime",
            });
        }
        Ok(())
    }
}

/// Identifies one client stream that asked for shutdown orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClientId(pub u64);

/// Something that happened, which the machine may need to act on.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The driver published a new reading. The reading is boxed because it's far larger than the
    /// other events.
    Reading(Box<Reading>),
    /// Time passed. The caller sends this regularly so that timers fire without a new reading.
    Tick,
    /// A client connected and asked for shutdown orders.
    ClientJoined(ClientId),
    /// A client's stream closed.
    ClientLeft(ClientId),
}

/// The machine's state, as other parts of brownout report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Online,
    OnBattery,
    ShuttingDown,
    PoweringOff,
}

/// Why a shutdown started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    OnBatteryFor,
    RuntimeBelow,
    LostOnBattery,
}

/// Something the caller must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Tell consumers that the machine changed state. `trigger` is set when a shutdown starts.
    StateChanged {
        state: State,
        trigger: Option<Trigger>,
    },
    /// Record that a shutdown has started, so that the shutdown hook cuts power to the outlets and
    /// a restarted brownout resumes the shutdown.
    WriteKillPowerFlag,
    /// Send this client a shutdown order.
    OrderShutdown(ClientId),
    /// Power this host off.
    PowerOffSelf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Online,
    OnBattery {
        since: Instant,
        /// When the runtime went below `runtime_below`, or `None` if the last reported runtime
        /// wasn't below it.
        low_runtime_since: Option<Instant>,
        /// When the UPS stopped responding, or `None` if it's responding.
        lost_since: Option<Instant>,
    },
    ShuttingDown {
        since: Instant,
        /// Whether the machine has sent an order to every client that should shut down. It's false
        /// only in a resumed shutdown, until the first client reconnects.
        clients_were_ordered: bool,
    },
    PoweringOff,
}

/// The shutdown state machine.
#[derive(Debug)]
pub struct Machine {
    policy: ShutdownPolicy,
    phase: Phase,
    /// Clients that asked for shutdown orders and are still connected.
    clients: BTreeSet<ClientId>,
}

impl Machine {
    #[must_use]
    pub fn new(policy: ShutdownPolicy) -> Self {
        Self {
            policy,
            phase: Phase::Online,
            clients: BTreeSet::new(),
        }
    }

    /// Builds a machine that is already shutting down. brownout uses this when it starts and
    /// finds the kill-power flag from a shutdown that an earlier process began.
    ///
    /// No client is connected yet, so the machine waits up to `client_grace` for clients to
    /// reconnect before it powers the server off.
    #[must_use]
    pub fn resume_shutdown(policy: ShutdownPolicy, now: Instant) -> Self {
        Self {
            policy,
            phase: Phase::ShuttingDown {
                since: now,
                clients_were_ordered: false,
            },
            clients: BTreeSet::new(),
        }
    }

    #[must_use]
    pub fn state(&self) -> State {
        match self.phase {
            Phase::Online => State::Online,
            Phase::OnBattery { .. } => State::OnBattery,
            Phase::ShuttingDown { .. } => State::ShuttingDown,
            Phase::PoweringOff => State::PoweringOff,
        }
    }

    /// Applies one event and returns what the caller must do, in order.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        match event {
            Event::Reading(reading) => self.on_reading(&reading, now, &mut actions),
            Event::Tick => {}
            Event::ClientJoined(client) => {
                self.clients.insert(client);
                // A client that connects after the shutdown started still has to shut down. The
                // server can stay in `PoweringOff` for a while, so the machine also orders clients
                // that join in that phase.
                match &mut self.phase {
                    Phase::ShuttingDown {
                        clients_were_ordered,
                        ..
                    } => {
                        *clients_were_ordered = true;
                        actions.push(Action::OrderShutdown(client));
                    }
                    Phase::PoweringOff => actions.push(Action::OrderShutdown(client)),
                    Phase::Online | Phase::OnBattery { .. } => {}
                }
            }
            Event::ClientLeft(client) => {
                self.clients.remove(&client);
            }
        }
        self.check_timers(now, &mut actions);
        actions
    }

    fn on_reading(&mut self, reading: &Reading, now: Instant, actions: &mut Vec<Action>) {
        // A `Lost` reading includes the last snapshot. The machine reads the power source from that
        // snapshot, because the caller sees only the latest reading and can miss the `Live` reading
        // that came before it.
        let snapshot = reading.snapshot();
        let lost = matches!(reading, Reading::Lost { .. });
        // `None` when the driver has never read the UPS, because then the power source is unknown.
        let on_battery = snapshot.map(|s| s.state.power_source == PowerSource::Battery);

        match (self.phase, on_battery) {
            (Phase::Online, Some(true)) => {
                self.phase = Phase::OnBattery {
                    since: now,
                    low_runtime_since: None,
                    lost_since: None,
                };
                actions.push(Action::StateChanged {
                    state: State::OnBattery,
                    trigger: None,
                });
            }
            (Phase::OnBattery { .. }, Some(false)) => {
                self.phase = Phase::Online;
                actions.push(Action::StateChanged {
                    state: State::Online,
                    trigger: None,
                });
            }
            _ => {}
        }

        let Phase::OnBattery {
            since,
            low_runtime_since,
            lost_since,
        } = self.phase
        else {
            return;
        };
        if lost {
            self.phase = Phase::OnBattery {
                since,
                // The runtime is unknown while the UPS is lost.
                low_runtime_since: None,
                lost_since: lost_since.or(Some(now)),
            };
            return;
        }
        let runtime = snapshot.and_then(|s| s.state.runtime);
        let is_low = matches!(
            (self.policy.triggers.runtime_below(), runtime),
            (Some(threshold), Some(runtime)) if runtime < threshold
        );
        let low_runtime_since = match runtime {
            Some(_) if is_low => low_runtime_since.or(Some(now)),
            Some(_) => None,
            // A reading without a runtime doesn't show whether the runtime is still low.
            None => low_runtime_since,
        };
        self.phase = Phase::OnBattery {
            since,
            low_runtime_since,
            lost_since: None,
        };
        // Only a low reading fires the trigger, so one wrong value can't fire it by itself.
        if is_low
            && low_runtime_since.is_some_and(|since| now.duration_since(since) >= LOW_RUNTIME_FOR)
        {
            self.start_shutdown(Trigger::RuntimeBelow, now, actions);
        }
    }

    fn check_timers(&mut self, now: Instant, actions: &mut Vec<Action>) {
        if let Phase::OnBattery {
            since, lost_since, ..
        } = self.phase
        {
            let on_battery_too_long = self
                .policy
                .triggers
                .on_battery_for()
                .is_some_and(|limit| now.duration_since(since) >= limit);
            let lost_too_long = lost_since
                .is_some_and(|lost| now.duration_since(lost) >= self.policy.lost_on_battery_for);
            if on_battery_too_long {
                self.start_shutdown(Trigger::OnBatteryFor, now, actions);
            } else if lost_too_long {
                self.start_shutdown(Trigger::LostOnBattery, now, actions);
            }
        }
        if let Phase::ShuttingDown {
            since,
            clients_were_ordered,
        } = self.phase
        {
            let grace_is_over = now.duration_since(since) >= self.policy.client_grace;
            let clients_are_gone = clients_were_ordered && self.clients.is_empty();
            if clients_are_gone || grace_is_over {
                self.phase = Phase::PoweringOff;
                actions.push(Action::StateChanged {
                    state: State::PoweringOff,
                    trigger: None,
                });
                actions.push(Action::PowerOffSelf);
            }
        }
    }

    fn start_shutdown(&mut self, trigger: Trigger, now: Instant, actions: &mut Vec<Action>) {
        self.phase = Phase::ShuttingDown {
            since: now,
            clients_were_ordered: true,
        };
        actions.push(Action::StateChanged {
            state: State::ShuttingDown,
            trigger: Some(trigger),
        });
        // The caller writes the flag before it sends any order, so a brownout that crashes right
        // after an order still resumes the shutdown.
        actions.push(Action::WriteKillPowerFlag);
        actions.extend(self.clients.iter().copied().map(Action::OrderShutdown));
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::model::{Alarms, ChargeState, DeviceIdentity, Snapshot, UpsState};

    const CLIENT: ClientId = ClientId(1);

    fn policy() -> ShutdownPolicy {
        ShutdownPolicy {
            triggers: Triggers::Both {
                on_battery_for: Duration::from_secs(120),
                runtime_below: Duration::from_secs(300),
            },
            lost_on_battery_for: Duration::from_secs(30),
            client_grace: Duration::from_secs(90),
        }
    }

    fn state(power_source: PowerSource, runtime_secs: Option<u64>) -> UpsState {
        UpsState {
            power_source,
            charge_state: ChargeState::Resting,
            ups_low_battery: false,
            alarms: Alarms::empty(),
            battery_charge: None,
            runtime: runtime_secs.map(Duration::from_secs),
            battery_voltage: None,
            load: None,
            real_power: None,
            nominal_real_power: None,
            input_voltage: None,
            output_voltage: None,
            low_transfer_voltage: None,
            high_transfer_voltage: None,
            self_test_result: None,
            beeper_enabled: None,
        }
    }

    fn snapshot(power_source: PowerSource, runtime_secs: Option<u64>) -> Snapshot {
        Snapshot {
            at: SystemTime::UNIX_EPOCH,
            identity: DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "CP1500PFCLCD".to_owned(),
                serial: None,
            },
            state: state(power_source, runtime_secs),
        }
    }

    fn live(power_source: PowerSource, runtime_secs: u64) -> Event {
        Event::Reading(Box::new(Reading::Live(snapshot(
            power_source,
            Some(runtime_secs),
        ))))
    }

    fn lost() -> Event {
        Event::Reading(Box::new(Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: None,
        }))
    }

    /// Builds a `Lost` reading whose last snapshot has the power source `last`.
    fn lost_after(last: PowerSource) -> Event {
        Event::Reading(Box::new(Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: Some(snapshot(last, Some(900))),
        }))
    }

    fn live_without_runtime() -> Event {
        Event::Reading(Box::new(Reading::Live(snapshot(
            PowerSource::Battery,
            None,
        ))))
    }

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// Builds a machine that went on battery at `start` with 900 seconds of runtime.
    fn on_battery(start: Instant) -> Machine {
        let mut machine = Machine::new(policy());
        machine.handle(live(PowerSource::Battery, 900), start);
        machine
    }

    fn shutdown_started(trigger: Trigger) -> Action {
        Action::StateChanged {
            state: State::ShuttingDown,
            trigger: Some(trigger),
        }
    }

    #[test]
    fn going_on_battery_changes_state_without_starting_a_shutdown() {
        let mut machine = Machine::new(policy());

        let actions = machine.handle(live(PowerSource::Battery, 900), Instant::now());

        assert_eq!(
            actions,
            [Action::StateChanged {
                state: State::OnBattery,
                trigger: None
            }]
        );
    }

    #[test]
    fn the_machine_goes_back_online_when_mains_returns_before_a_trigger() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        let actions = machine.handle(live(PowerSource::Mains, 900), start + secs(60));

        assert_eq!(
            actions,
            [Action::StateChanged {
                state: State::Online,
                trigger: None
            }]
        );
        // The next outage restarts the on-battery timer.
        machine.handle(live(PowerSource::Battery, 900), start + secs(100));
        assert_eq!(machine.handle(Event::Tick, start + secs(130)), []);
    }

    #[test]
    fn on_battery_for_fires_when_its_time_is_up() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);

        assert_eq!(machine.handle(Event::Tick, start + secs(119)), []);
        let actions = machine.handle(Event::Tick, start + secs(120));

        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag,
                Action::OrderShutdown(CLIENT),
            ]
        );
    }

    #[test]
    fn runtime_below_fires_when_the_runtime_stays_low_for_3_seconds() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);
        let mut low_at =
            |seconds| machine.handle(live(PowerSource::Battery, 299), start + secs(seconds));

        assert_eq!(low_at(10), []);
        assert_eq!(low_at(12), []);
        let actions = low_at(13);

        assert_eq!(actions[0], shutdown_started(Trigger::RuntimeBelow));
    }

    #[test]
    fn a_burst_of_low_readings_does_not_start_a_shutdown() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        for _ in 0..10 {
            assert_eq!(machine.handle(live(PowerSource::Battery, 299), start), []);
        }
    }

    #[test]
    fn a_single_low_reading_does_not_start_a_shutdown() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(live(PowerSource::Battery, 299), start);

        assert_eq!(machine.handle(Event::Tick, start + secs(10)), []);
        assert_eq!(machine.handle(live_without_runtime(), start + secs(10)), []);
    }

    #[test]
    fn a_normal_runtime_restarts_the_low_runtime_timer() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(live(PowerSource::Battery, 299), start);
        machine.handle(live(PowerSource::Battery, 300), start + secs(2));
        machine.handle(live(PowerSource::Battery, 299), start + secs(4));

        assert_eq!(
            machine.handle(live(PowerSource::Battery, 299), start + secs(6)),
            []
        );
    }

    #[test]
    fn the_first_on_battery_reading_starts_the_low_runtime_timer() {
        let start = Instant::now();
        let mut machine = Machine::new(policy());
        machine.handle(Event::ClientJoined(CLIENT), start);

        machine.handle(live(PowerSource::Battery, 10), start);
        let actions = machine.handle(live(PowerSource::Battery, 10), start + secs(3));

        assert_eq!(actions[0], shutdown_started(Trigger::RuntimeBelow));
    }

    #[test]
    fn low_runtime_on_mains_does_not_start_a_shutdown() {
        let start = Instant::now();
        let mut machine = Machine::new(policy());

        for seconds in 0..5 {
            assert_eq!(
                machine.handle(live(PowerSource::Mains, 10), start + secs(seconds)),
                []
            );
        }
    }

    #[test]
    fn a_ups_lost_on_battery_starts_a_shutdown_after_lost_on_battery_for() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);

        machine.handle(lost(), start + secs(10));
        // A repeated `Lost` doesn't restart the timer.
        machine.handle(lost(), start + secs(25));
        assert_eq!(machine.handle(Event::Tick, start + secs(39)), []);
        let actions = machine.handle(Event::Tick, start + secs(40));

        assert_eq!(actions[0], shutdown_started(Trigger::LostOnBattery));
    }

    #[test]
    fn a_ups_that_answers_again_clears_the_lost_timer() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(lost(), start + secs(10));
        machine.handle(live(PowerSource::Battery, 900), start + secs(20));

        assert_eq!(machine.handle(Event::Tick, start + secs(60)), []);
    }

    #[test]
    fn a_ups_lost_on_mains_does_not_start_a_shutdown() {
        let start = Instant::now();
        let mut machine = Machine::new(policy());
        machine.handle(live(PowerSource::Mains, 900), start);

        machine.handle(lost(), start);

        assert_eq!(machine.handle(Event::Tick, start + secs(3600)), []);
    }

    #[test]
    fn a_lost_reading_whose_last_snapshot_was_on_battery_starts_the_lost_timer() {
        let start = Instant::now();
        let mut machine = Machine::new(policy());

        // The machine never saw the `Live` reading that showed the UPS on battery.
        machine.handle(lost_after(PowerSource::Battery), start);

        assert_eq!(machine.state(), State::OnBattery);
        let actions = machine.handle(Event::Tick, start + secs(30));
        assert_eq!(actions[0], shutdown_started(Trigger::LostOnBattery));
    }

    #[test]
    fn a_lost_reading_whose_last_snapshot_was_on_mains_puts_the_machine_back_online() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(lost_after(PowerSource::Mains), start + secs(10));

        assert_eq!(machine.state(), State::Online);
        assert_eq!(machine.handle(Event::Tick, start + secs(3600)), []);
    }

    #[test]
    fn a_reading_without_a_runtime_does_not_restart_the_low_runtime_timer() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(live(PowerSource::Battery, 299), start);
        machine.handle(live_without_runtime(), start + secs(2));
        let actions = machine.handle(live(PowerSource::Battery, 299), start + secs(4));

        assert_eq!(actions[0], shutdown_started(Trigger::RuntimeBelow));
    }

    #[test]
    fn losing_the_ups_restarts_the_low_runtime_timer() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        machine.handle(live(PowerSource::Battery, 299), start);
        machine.handle(lost(), start + secs(2));

        assert_eq!(
            machine.handle(live(PowerSource::Battery, 299), start + secs(4)),
            []
        );
    }

    #[test]
    fn shutdown_continues_when_mains_returns() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);
        machine.handle(Event::Tick, start + secs(120));

        let actions = machine.handle(live(PowerSource::Mains, 900), start + secs(121));

        assert_eq!(actions, []);
        assert_eq!(machine.state(), State::ShuttingDown);
    }

    #[test]
    fn the_server_powers_off_when_the_last_client_leaves() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);
        machine.handle(Event::ClientJoined(ClientId(2)), start);
        machine.handle(Event::Tick, start + secs(120));

        assert_eq!(
            machine.handle(Event::ClientLeft(CLIENT), start + secs(121)),
            []
        );
        let actions = machine.handle(Event::ClientLeft(ClientId(2)), start + secs(122));

        assert_eq!(
            actions,
            [
                Action::StateChanged {
                    state: State::PoweringOff,
                    trigger: None
                },
                Action::PowerOffSelf,
            ]
        );
    }

    #[test]
    fn the_server_powers_off_when_client_grace_runs_out() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);
        machine.handle(Event::Tick, start + secs(120));

        assert_eq!(machine.handle(Event::Tick, start + secs(209)), []);
        let actions = machine.handle(Event::Tick, start + secs(210));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn with_no_clients_the_server_powers_off_at_once() {
        let start = Instant::now();
        let mut machine = on_battery(start);

        let actions = machine.handle(Event::Tick, start + secs(120));

        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag,
                Action::StateChanged {
                    state: State::PoweringOff,
                    trigger: None
                },
                Action::PowerOffSelf,
            ]
        );
    }

    #[test]
    fn the_machine_orders_a_client_that_joins_during_a_shutdown() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::ClientJoined(CLIENT), start);
        machine.handle(Event::Tick, start + secs(120));

        let actions = machine.handle(Event::ClientJoined(ClientId(2)), start + secs(125));

        assert_eq!(actions, [Action::OrderShutdown(ClientId(2))]);
    }

    #[test]
    fn the_machine_requests_power_off_only_once() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::Tick, start + secs(120));

        assert_eq!(machine.handle(Event::Tick, start + secs(121)), []);
        assert_eq!(machine.state(), State::PoweringOff);
    }

    #[test]
    fn a_resumed_shutdown_orders_clients_that_reconnect() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), start);

        let actions = machine.handle(Event::ClientJoined(CLIENT), start);

        assert_eq!(actions, [Action::OrderShutdown(CLIENT)]);
        assert_eq!(machine.state(), State::ShuttingDown);
    }

    #[test]
    fn a_resumed_shutdown_waits_for_clients_to_reconnect() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), start);

        assert_eq!(machine.handle(Event::Tick, start + secs(89)), []);
        let actions = machine.handle(Event::Tick, start + secs(90));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn a_resumed_shutdown_powers_off_when_its_reconnected_client_leaves() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), start);
        machine.handle(Event::ClientJoined(CLIENT), start + secs(2));

        let actions = machine.handle(Event::ClientLeft(CLIENT), start + secs(5));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn the_machine_orders_a_client_that_joins_while_the_server_powers_off() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::Tick, start + secs(120));
        assert_eq!(machine.state(), State::PoweringOff);

        let actions = machine.handle(Event::ClientJoined(CLIENT), start + secs(122));

        assert_eq!(actions, [Action::OrderShutdown(CLIENT)]);
    }

    const WITHOUT_RUNTIME: Capabilities = Capabilities {
        can_cut_outlets: true,
        reports_runtime: false,
    };

    #[test]
    fn check_readings_rejects_a_ups_without_runtime_when_runtime_below_is_set() {
        let error = policy().check_readings(WITHOUT_RUNTIME).unwrap_err();

        assert_eq!(
            error.to_string(),
            "the `runtime_below` trigger is set, but the UPS doesn't report its runtime"
        );
    }

    #[test]
    fn check_readings_accepts_a_ups_without_runtime_when_runtime_below_is_unset() {
        let policy = ShutdownPolicy {
            triggers: Triggers::OnBatteryFor(secs(120)),
            ..policy()
        };

        assert_eq!(policy.check_readings(WITHOUT_RUNTIME), Ok(()));
    }

    /// Checks the machine against a small model of the shutdown rules, over generated sequences
    /// of events.
    mod properties {
        use proptest::prelude::*;

        use super::*;

        #[derive(Debug, Clone)]
        enum Step {
            /// A reading from a UPS on battery or on mains, with an optional runtime in seconds.
            Live {
                on_battery: bool,
                runtime: Option<u64>,
            },
            /// A lost UPS whose last reading was on battery or on mains. `last_on_battery` is
            /// `None` when the UPS was lost before its first reading.
            Lost {
                last_on_battery: Option<bool>,
            },
            Tick,
            Joined(ClientId),
            Left(ClientId),
        }

        impl Step {
            fn event(&self) -> Event {
                let source = |on_battery| {
                    if on_battery {
                        PowerSource::Battery
                    } else {
                        PowerSource::Mains
                    }
                };

                match *self {
                    Self::Live {
                        on_battery,
                        runtime,
                    } => Event::Reading(Box::new(Reading::Live(snapshot(
                        source(on_battery),
                        runtime,
                    )))),
                    Self::Lost { last_on_battery } => Event::Reading(Box::new(Reading::Lost {
                        since: SystemTime::UNIX_EPOCH,
                        last: last_on_battery.map(|on_battery| snapshot(source(on_battery), None)),
                    })),
                    Self::Tick => Event::Tick,
                    Self::Joined(client) => Event::ClientJoined(client),
                    Self::Left(client) => Event::ClientLeft(client),
                }
            }
        }

        /// Generates one step. The UPS is on battery in most readings, and three clients join and
        /// leave. A runtime is 100 or 400 seconds, one on each side of the policy's 300-second
        /// threshold.
        fn step() -> impl Strategy<Value = Step> {
            let on_battery = || prop::bool::weighted(0.85);
            let runtime = prop::option::weighted(0.8, prop_oneof![Just(100u64), Just(400)]);
            let client = || (0..3u64).prop_map(ClientId);

            prop_oneof![
                5 => (on_battery(), runtime).prop_map(|(on_battery, runtime)| Step::Live {
                    on_battery,
                    runtime
                }),
                2 => prop::option::of(on_battery())
                    .prop_map(|last_on_battery| Step::Lost { last_on_battery }),
                2 => Just(Step::Tick),
                1 => client().prop_map(Step::Joined),
                1 => client().prop_map(Step::Left),
            ]
        }

        /// Generates a sequence of steps, each with the seconds that pass before it. The gaps are
        /// shorter than the policy's timers, so a sequence reaches every state.
        fn steps() -> impl Strategy<Value = Vec<(u64, Step)>> {
            prop::collection::vec((0..25u64, step()), 0..80)
        }

        /// Tracks the inputs to the shutdown triggers from the events so far. It models the
        /// machine only until a shutdown starts.
        #[derive(Default)]
        struct Model {
            on_battery_since: Option<Instant>,
            lost_since: Option<Instant>,
            low_runtime_since: Option<Instant>,
            /// Whether the latest step was a reading with a low runtime.
            runtime_is_low: bool,
            clients: BTreeSet<ClientId>,
        }

        impl Model {
            fn apply(&mut self, step: &Step, now: Instant) {
                self.runtime_is_low = false;
                let known_source = match *step {
                    Step::Live { on_battery, .. } => Some(on_battery),
                    Step::Lost { last_on_battery } => last_on_battery,
                    Step::Tick => return,
                    Step::Joined(client) => {
                        self.clients.insert(client);
                        return;
                    }
                    Step::Left(client) => {
                        self.clients.remove(&client);
                        return;
                    }
                };
                match known_source {
                    Some(true) => {
                        self.on_battery_since.get_or_insert(now);
                    }
                    Some(false) => {
                        *self = Self {
                            clients: std::mem::take(&mut self.clients),
                            ..Self::default()
                        }
                    }
                    None => {}
                }
                if self.on_battery_since.is_none() {
                    return;
                }
                if let Step::Live { runtime, .. } = *step {
                    self.lost_since = None;
                    match runtime {
                        Some(runtime) if runtime < 300 => {
                            self.runtime_is_low = true;
                            self.low_runtime_since.get_or_insert(now);
                        }
                        Some(_) => self.low_runtime_since = None,
                        None => {}
                    }
                } else {
                    self.lost_since.get_or_insert(now);
                    self.low_runtime_since = None;
                }
            }

            /// Returns the triggers that are due.
            fn due(&self, now: Instant) -> Vec<Trigger> {
                let elapsed = |since: Option<Instant>, limit| {
                    since.is_some_and(|since| now.duration_since(since) >= secs(limit))
                };
                let mut due = Vec::new();
                if elapsed(self.on_battery_since, 120) {
                    due.push(Trigger::OnBatteryFor);
                }
                if self.runtime_is_low && elapsed(self.low_runtime_since, 3) {
                    due.push(Trigger::RuntimeBelow);
                }
                if elapsed(self.lost_since, 30) {
                    due.push(Trigger::LostOnBattery);
                }

                due
            }
        }

        fn orders(actions: &[Action]) -> Vec<ClientId> {
            actions
                .iter()
                .filter_map(|action| match action {
                    Action::OrderShutdown(client) => Some(*client),
                    _ => None,
                })
                .collect()
        }

        proptest! {
            #[test]
            fn a_shutdown_starts_exactly_when_a_trigger_is_due(steps in steps()) {
                let mut machine = Machine::new(policy());
                let mut model = Model::default();
                let mut now = Instant::now();

                for (gap, step) in steps {
                    now += secs(gap);
                    model.apply(&step, now);
                    let actions = machine.handle(step.event(), now);

                    let due = model.due(now);
                    let started = actions.iter().find_map(|action| match action {
                        Action::StateChanged {
                            state: State::ShuttingDown,
                            trigger,
                        } => Some(trigger.unwrap()),
                        _ => None,
                    });
                    if let Some(trigger) = started {
                        prop_assert!(due.contains(&trigger), "{trigger:?} isn't due: {due:?}");
                        prop_assert!(actions.contains(&Action::WriteKillPowerFlag));
                        // The machine orders every connected client to shut down.
                        let clients: Vec<ClientId> = model.clients.iter().copied().collect();
                        prop_assert_eq!(orders(&actions), clients);
                        return Ok(());
                    }
                    prop_assert_eq!(due, []);
                    prop_assert_eq!(orders(&actions), []);
                    prop_assert!(!actions.contains(&Action::WriteKillPowerFlag));
                    prop_assert!(!actions.contains(&Action::PowerOffSelf));
                }
            }

            #[test]
            fn a_shutdown_powers_off_once_and_never_reverts(steps in steps()) {
                let start = Instant::now();
                let mut machine = Machine::resume_shutdown(policy(), start);
                let mut now = start;
                let mut clients = BTreeSet::new();
                let mut any_client_joined = false;
                let mut power_offs = 0;

                for (gap, step) in steps {
                    now += secs(gap);
                    let was_powering_off = machine.state() == State::PoweringOff;
                    let actions = machine.handle(step.event(), now);

                    match step {
                        Step::Joined(client) => {
                            clients.insert(client);
                            any_client_joined = true;
                            // The machine orders a client that joins during a shutdown.
                            prop_assert_eq!(orders(&actions), [client]);
                        }
                        Step::Left(client) => {
                            clients.remove(&client);
                            prop_assert_eq!(orders(&actions), []);
                        }
                        _ => prop_assert_eq!(orders(&actions), []),
                    }
                    prop_assert!(!actions.contains(&Action::WriteKillPowerFlag));

                    // The server powers off when the grace period ends, or sooner when every
                    // client that it ordered has left.
                    let grace_is_over = now.duration_since(start) >= secs(90);
                    let clients_are_gone = any_client_joined && clients.is_empty();
                    let expected = if grace_is_over || clients_are_gone || was_powering_off {
                        State::PoweringOff
                    } else {
                        State::ShuttingDown
                    };
                    prop_assert_eq!(machine.state(), expected);

                    power_offs += actions
                        .iter()
                        .filter(|action| **action == Action::PowerOffSelf)
                        .count();
                    prop_assert_eq!(power_offs, usize::from(expected == State::PoweringOff));
                }
            }
        }
    }
}

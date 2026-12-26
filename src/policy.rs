//! The shutdown policy is a state machine that decides when the hosts on a UPS must shut down.
//!
//! The caller does all the I/O. It passes each event to the machine with the current time, and
//! carries out the actions that the machine returns.

use std::collections::BTreeMap;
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
    /// How long the server waits for each group's clients to disconnect.
    pub client_grace: Duration,
    /// The time on battery after which each group shuts down early, indexed by group. Each time is
    /// equal to or longer than the time before it. A group without an entry shuts down only when a
    /// trigger fires.
    pub early: Vec<Duration>,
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

/// A shutdown group's position in the shutdown order. Group 0 shuts down first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Group(pub usize);

/// Something that happened, which the machine may need to act on.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The driver published a new reading. The reading is boxed because it's far larger than the
    /// other events.
    Reading(Box<Reading>),
    /// Time passed. The caller sends this regularly so that timers fire without a new reading.
    Tick,
    /// A client connected and asked for shutdown orders. `group` is `None` if the client is in no
    /// group.
    ClientJoined {
        client: ClientId,
        group: Option<Group>,
    },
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
    /// Record that a shutdown has reached this group, so that the shutdown hook cuts power to the
    /// outlets and a restarted brownout resumes the shutdown from the same group.
    WriteKillPowerFlag(Group),
    /// Send this client a shutdown order.
    OrderShutdown(ClientId),
    /// Log that this client was still connected when `client_grace` ran out.
    ClientTimedOut(ClientId),
    /// Power this host off.
    PowerOffSelf,
}

/// The group that the machine is shutting down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Step {
    group: Group,
    /// When the machine reached `group`.
    since: Instant,
    /// Whether the machine has sent an order to every client in `group`. It's false only in a
    /// resumed shutdown, until the first client in the group reconnects.
    clients_were_ordered: bool,
}

impl Step {
    /// Returns the step for a group that the machine orders to shut down at `now`.
    fn ordered(group: Group, now: Instant) -> Self {
        Self {
            group,
            since: now,
            clients_were_ordered: true,
        }
    }

    fn next_group(self) -> Group {
        Group(self.group.0 + 1)
    }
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
        /// The last group that shut down early, or `None` if no group has.
        early: Option<Step>,
    },
    ShuttingDown(Step),
    PoweringOff,
}

/// The shutdown state machine.
#[derive(Debug)]
pub struct Machine {
    policy: ShutdownPolicy,
    phase: Phase,
    /// Clients that asked for shutdown orders and are still connected. A client in no group has
    /// `None` until a shutdown starts.
    clients: BTreeMap<ClientId, Option<Group>>,
}

impl Machine {
    #[must_use]
    pub fn new(policy: ShutdownPolicy) -> Self {
        Self {
            policy,
            phase: Phase::Online,
            clients: BTreeMap::new(),
        }
    }

    /// Builds a machine whose shutdown has already reached `group`. brownout uses this when it
    /// starts and finds the kill-power flag from a shutdown that an earlier process began.
    ///
    /// No client is connected yet, so the machine waits up to `client_grace` for the group's
    /// clients to reconnect before it moves on.
    #[must_use]
    pub fn resume_shutdown(policy: ShutdownPolicy, group: Group, now: Instant) -> Self {
        Self {
            policy,
            phase: Phase::ShuttingDown(Step {
                group,
                since: now,
                clients_were_ordered: false,
            }),
            clients: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn state(&self) -> State {
        match self.phase {
            Phase::Online => State::Online,
            Phase::OnBattery { .. } => State::OnBattery,
            Phase::ShuttingDown(_) => State::ShuttingDown,
            Phase::PoweringOff => State::PoweringOff,
        }
    }

    /// Applies one event and returns what the caller must do, in order.
    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        match event {
            Event::Reading(reading) => self.on_reading(&reading, now, &mut actions),
            Event::Tick => {}
            Event::ClientJoined { client, group } => self.on_joined(client, group, &mut actions),
            Event::ClientLeft(client) => {
                self.clients.remove(&client);
            }
        }
        self.check_timers(now, &mut actions);
        actions
    }

    /// Sends the client a shutdown order immediately if the machine has already reached the client's
    /// group. A client in no group receives an immediate order only if a shutdown has started and
    /// has moved past the groups that can shut down early.
    ///
    /// If the client's own group has finished, the machine waits for the client along with the
    /// current group.
    fn on_joined(&mut self, client: ClientId, group: Option<Group>, actions: &mut Vec<Action>) {
        let (group, reached) = match &mut self.phase {
            Phase::Online => (group, false),
            Phase::OnBattery { early, .. } => match (group, early) {
                (Some(group), Some(step)) if group <= step.group => (Some(step.group), true),
                _ => (group, false),
            },
            Phase::ShuttingDown(step) => {
                let group = group.unwrap_or(if step.group.0 < self.policy.early.len() {
                    step.next_group()
                } else {
                    step.group
                });
                step.clients_were_ordered |= group == step.group;
                (Some(group.max(step.group)), group <= step.group)
            }
            // The server can stay in this phase for a while. A client that joins during this phase
            // must also shut down.
            Phase::PoweringOff => (group, true),
        };
        self.clients.insert(client, group);
        if reached {
            actions.push(Action::OrderShutdown(client));
        }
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
                    early: None,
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
            early,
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
                early,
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
            early,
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
            } else {
                self.order_early_groups(now, actions);
            }
        }
        if let Phase::ShuttingDown(step) = self.phase
            && self.is_finished(step, now)
        {
            actions.extend(self.clients_in(step.group).map(Action::ClientTimedOut));
            self.finish_group(step.group, now, actions);
        }
    }

    /// Orders a group to shut down early after the group's `on_battery_for` has passed and the group
    /// before it has finished.
    fn order_early_groups(&mut self, now: Instant, actions: &mut Vec<Action>) {
        while let Phase::OnBattery { since, early, .. } = self.phase {
            let next = early.map_or(Group(0), Step::next_group);
            let is_due = self
                .policy
                .early
                .get(next.0)
                .is_some_and(|&limit| now.duration_since(since) >= limit);
            if !is_due || early.is_some_and(|step| !self.is_finished(step, now)) {
                return;
            }

            if let Some(step) = early {
                actions.extend(self.clients_in(step.group).map(Action::ClientTimedOut));
            }
            actions.extend(self.clients_in(next).map(Action::OrderShutdown));
            if let Phase::OnBattery { early, .. } = &mut self.phase {
                *early = Some(Step::ordered(next, now));
            }
        }
    }

    /// Returns `true` if every client in the step's group has disconnected, or if `client_grace`
    /// has run out.
    fn is_finished(&self, step: Step, now: Instant) -> bool {
        let clients_are_gone =
            step.clients_were_ordered && self.clients_in(step.group).next().is_none();

        clients_are_gone || now.duration_since(step.since) >= self.policy.client_grace
    }

    fn clients_in(&self, group: Group) -> impl Iterator<Item = ClientId> {
        self.clients
            .iter()
            .filter(move |&(_, &in_group)| in_group == Some(group))
            .map(|(&client, _)| client)
    }

    /// Moves to the next group that has a connected client. If all the later groups are empty,
    /// powers the server off.
    fn finish_group(&mut self, finished: Group, now: Instant, actions: &mut Vec<Action>) {
        let groups = self.clients.values().copied().flatten();
        if let Some(group) = groups.filter(|&group| group > finished).min() {
            self.order_group(group, now, actions);
        } else {
            self.phase = Phase::PoweringOff;
            actions.push(Action::StateChanged {
                state: State::PoweringOff,
                trigger: None,
            });
            actions.push(Action::PowerOffSelf);
        }
    }

    fn start_shutdown(&mut self, trigger: Trigger, now: Instant, actions: &mut Vec<Action>) {
        let early = match self.phase {
            Phase::OnBattery { early, .. } => early,
            _ => None,
        };
        // Clients in no group shut down with the first group that didn't shut down early.
        let next = early.map_or(Group(0), Step::next_group);
        for group in self.clients.values_mut() {
            group.get_or_insert(next);
        }

        actions.push(Action::StateChanged {
            state: State::ShuttingDown,
            trigger: Some(trigger),
        });
        if let Some(step) = early {
            // The clients in this group already have their orders. The machine waits for them if
            // they're still connected, and then moves on.
            self.phase = Phase::ShuttingDown(step);
            actions.push(Action::WriteKillPowerFlag(step.group));
        } else {
            let first = self.clients.values().copied().flatten().min();
            self.order_group(first.unwrap_or_default(), now, actions);
        }
    }

    fn order_group(&mut self, group: Group, now: Instant, actions: &mut Vec<Action>) {
        self.phase = Phase::ShuttingDown(Step::ordered(group, now));
        // The caller writes the flag before it sends any order, so a brownout that crashes right
        // after an order still resumes the shutdown.
        actions.push(Action::WriteKillPowerFlag(group));
        actions.extend(self.clients_in(group).map(Action::OrderShutdown));
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::model::{Alarms, ChargeState, DeviceIdentity, Snapshot, UpsState};

    const CLIENT: ClientId = ClientId(1);
    const FIRST: Group = Group(0);
    const SECOND: Group = Group(1);
    const THIRD: Group = Group(2);

    fn joined(client: ClientId, group: Group) -> Event {
        Event::ClientJoined {
            client,
            group: Some(group),
        }
    }

    fn policy() -> ShutdownPolicy {
        ShutdownPolicy {
            triggers: Triggers::Both {
                on_battery_for: Duration::from_secs(120),
                runtime_below: Duration::from_secs(300),
            },
            lost_on_battery_for: Duration::from_secs(30),
            client_grace: Duration::from_secs(90),
            early: Vec::new(),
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
        machine.handle(joined(CLIENT, FIRST), start);

        assert_eq!(machine.handle(Event::Tick, start + secs(119)), []);
        let actions = machine.handle(Event::Tick, start + secs(120));

        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag(FIRST),
                Action::OrderShutdown(CLIENT),
            ]
        );
    }

    #[test]
    fn runtime_below_fires_when_the_runtime_stays_low_for_3_seconds() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(joined(CLIENT, FIRST), start);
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
        machine.handle(joined(CLIENT, FIRST), start);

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
        machine.handle(joined(CLIENT, FIRST), start);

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
        machine.handle(joined(CLIENT, FIRST), start);
        machine.handle(Event::Tick, start + secs(120));

        let actions = machine.handle(live(PowerSource::Mains, 900), start + secs(121));

        assert_eq!(actions, []);
        assert_eq!(machine.state(), State::ShuttingDown);
    }

    #[test]
    fn the_server_powers_off_when_the_last_client_leaves() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(joined(CLIENT, FIRST), start);
        machine.handle(joined(ClientId(2), FIRST), start);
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
        machine.handle(joined(CLIENT, FIRST), start);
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
                Action::WriteKillPowerFlag(FIRST),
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
        machine.handle(joined(CLIENT, FIRST), start);
        machine.handle(Event::Tick, start + secs(120));

        let actions = machine.handle(joined(ClientId(2), FIRST), start + secs(125));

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

    /// Returns a machine that has been on battery since `start`, with these clients:
    ///
    /// - Client 1 is in the first group, which shuts down after 30 seconds.
    /// - Client 2 is in the second group, which shuts down after 40 seconds.
    /// - Client 3 is in the third group, which shuts down only when a trigger fires.
    /// - Client 4 is in no group.
    fn on_battery_with_early_groups(start: Instant) -> Machine {
        let mut machine = Machine::new(ShutdownPolicy {
            early: vec![secs(30), secs(40)],
            ..policy()
        });
        machine.handle(joined(ClientId(1), FIRST), start);
        machine.handle(joined(ClientId(2), SECOND), start);
        machine.handle(joined(ClientId(3), THIRD), start);
        machine.handle(
            Event::ClientJoined {
                client: ClientId(4),
                group: None,
            },
            start,
        );
        machine.handle(live(PowerSource::Battery, 900), start);

        machine
    }

    #[test]
    fn a_group_shuts_down_early_without_starting_the_full_shutdown() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);

        assert_eq!(machine.handle(Event::Tick, start + secs(29)), []);
        assert_eq!(
            machine.handle(Event::Tick, start + secs(30)),
            [Action::OrderShutdown(ClientId(1))]
        );
        assert_eq!(machine.handle(Event::Tick, start + secs(31)), []);
        assert_eq!(machine.state(), State::OnBattery);
    }

    #[test]
    fn an_early_group_waits_for_the_group_before_it() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        machine.handle(Event::Tick, start + secs(30));

        assert_eq!(machine.handle(Event::Tick, start + secs(40)), []);
        assert_eq!(
            machine.handle(Event::ClientLeft(ClientId(1)), start + secs(45)),
            [Action::OrderShutdown(ClientId(2))]
        );
    }

    #[test]
    fn the_early_timers_restart_after_mains_returns() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        machine.handle(live(PowerSource::Mains, 900), start + secs(20));
        machine.handle(live(PowerSource::Battery, 900), start + secs(25));

        assert_eq!(machine.handle(Event::Tick, start + secs(54)), []);
        assert_eq!(
            machine.handle(Event::Tick, start + secs(55)),
            [Action::OrderShutdown(ClientId(1))]
        );
    }

    #[test]
    fn a_client_that_reconnects_after_its_group_shut_down_early_receives_an_order_at_once() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        machine.handle(Event::Tick, start + secs(30));

        let early = machine.handle(joined(ClientId(5), FIRST), start + secs(35));
        let later = machine.handle(joined(ClientId(6), THIRD), start + secs(35));

        assert_eq!(early, [Action::OrderShutdown(ClientId(5))]);
        assert_eq!(later, []);
    }

    #[test]
    fn a_shutdown_continues_after_the_groups_that_shut_down_early() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        machine.handle(Event::Tick, start + secs(30));
        machine.handle(Event::ClientLeft(ClientId(1)), start + secs(35));
        machine.handle(Event::Tick, start + secs(40));
        machine.handle(Event::ClientLeft(ClientId(2)), start + secs(45));

        let actions = machine.handle(Event::Tick, start + secs(120));

        // Client 4 is in no group, so it shuts down with the third group.
        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag(SECOND),
                Action::WriteKillPowerFlag(THIRD),
                Action::OrderShutdown(ClientId(3)),
                Action::OrderShutdown(ClientId(4)),
            ]
        );
    }

    #[test]
    fn a_shutdown_waits_for_the_rest_of_an_early_groups_client_grace() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        // The machine orders client 1 at 30 seconds, and client 2 at 119, when client 1 leaves. The
        // shutdown starts at 120, and client 2's `client_grace` runs out at 209.
        machine.handle(Event::Tick, start + secs(30));
        machine.handle(Event::ClientLeft(ClientId(1)), start + secs(119));

        let actions = machine.handle(Event::Tick, start + secs(120));
        let before = machine.handle(Event::Tick, start + secs(208));
        let after = machine.handle(Event::Tick, start + secs(209));

        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag(SECOND),
            ]
        );
        assert_eq!(before, []);
        assert_eq!(
            after,
            [
                Action::ClientTimedOut(ClientId(2)),
                Action::WriteKillPowerFlag(THIRD),
                Action::OrderShutdown(ClientId(3)),
                Action::OrderShutdown(ClientId(4)),
            ]
        );
    }

    #[test]
    fn a_client_in_no_group_that_joins_during_a_shutdown_waits_for_the_early_group_to_finish() {
        let start = Instant::now();
        let mut machine = on_battery_with_early_groups(start);
        // Client 2's group is still shutting down early when the shutdown starts at 120 seconds.
        machine.handle(Event::Tick, start + secs(30));
        machine.handle(Event::ClientLeft(ClientId(1)), start + secs(119));
        machine.handle(Event::Tick, start + secs(120));

        let join = Event::ClientJoined {
            client: ClientId(5),
            group: None,
        };
        let on_join = machine.handle(join, start + secs(121));
        let after = machine.handle(Event::ClientLeft(ClientId(2)), start + secs(125));

        assert_eq!(on_join, []);
        assert!(after.contains(&Action::OrderShutdown(ClientId(5))));
    }

    /// Starts a shutdown 120 seconds after `start`, with client 1 in the first group and client 3
    /// in the third.
    fn shutting_down_in_groups(start: Instant) -> (Machine, Vec<Action>) {
        let mut machine = on_battery(start);
        machine.handle(joined(ClientId(3), THIRD), start);
        machine.handle(joined(ClientId(1), FIRST), start);
        let actions = machine.handle(Event::Tick, start + secs(120));

        (machine, actions)
    }

    #[test]
    fn a_shutdown_orders_only_the_first_group() {
        let (_, actions) = shutting_down_in_groups(Instant::now());

        assert_eq!(
            actions,
            [
                shutdown_started(Trigger::OnBatteryFor),
                Action::WriteKillPowerFlag(FIRST),
                Action::OrderShutdown(ClientId(1)),
            ]
        );
    }

    #[test]
    fn the_machine_orders_the_next_group_with_clients_when_the_current_group_has_left() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);

        let actions = machine.handle(Event::ClientLeft(ClientId(1)), start + secs(125));

        // The second group has no clients, so the machine skips it.
        assert_eq!(
            actions,
            [
                Action::WriteKillPowerFlag(THIRD),
                Action::OrderShutdown(ClientId(3)),
            ]
        );
        assert_eq!(machine.state(), State::ShuttingDown);
    }

    #[test]
    fn a_client_that_never_leaves_delays_only_its_own_group() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);

        assert_eq!(machine.handle(Event::Tick, start + secs(209)), []);
        assert_eq!(
            machine.handle(Event::Tick, start + secs(210)),
            [
                Action::ClientTimedOut(ClientId(1)),
                Action::WriteKillPowerFlag(THIRD),
                Action::OrderShutdown(ClientId(3)),
            ]
        );
        // Client 1 is still connected, but the server powers off when client 3 leaves.
        let actions = machine.handle(Event::ClientLeft(ClientId(3)), start + secs(215));
        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn client_grace_restarts_for_each_group() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);
        machine.handle(Event::Tick, start + secs(210));

        assert_eq!(machine.handle(Event::Tick, start + secs(299)), []);
        let actions = machine.handle(Event::Tick, start + secs(300));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn a_client_that_joins_during_a_shutdown_waits_for_its_group() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);

        let joins = machine.handle(joined(ClientId(2), SECOND), start + secs(121));
        let actions = machine.handle(Event::ClientLeft(ClientId(1)), start + secs(125));

        assert_eq!(joins, []);
        assert_eq!(
            actions,
            [
                Action::WriteKillPowerFlag(SECOND),
                Action::OrderShutdown(ClientId(2)),
            ]
        );
    }

    #[test]
    fn a_client_that_joins_after_its_group_shut_down_receives_an_order_at_once() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);
        machine.handle(Event::ClientLeft(ClientId(1)), start + secs(125));

        let actions = machine.handle(joined(ClientId(2), SECOND), start + secs(126));

        assert_eq!(actions, [Action::OrderShutdown(ClientId(2))]);
    }

    #[test]
    fn the_current_group_waits_for_a_late_client_from_an_earlier_group() {
        let start = Instant::now();
        let (mut machine, _) = shutting_down_in_groups(start);
        machine.handle(Event::ClientLeft(ClientId(1)), start + secs(125));
        machine.handle(joined(ClientId(2), SECOND), start + secs(126));

        let third_group_left = machine.handle(Event::ClientLeft(ClientId(3)), start + secs(127));
        let late_client_left = machine.handle(Event::ClientLeft(ClientId(2)), start + secs(130));

        assert_eq!(third_group_left, []);
        assert_eq!(late_client_left.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn a_resumed_shutdown_continues_from_its_group() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), SECOND, start);

        let later = machine.handle(joined(ClientId(3), THIRD), start + secs(1));
        let earlier = machine.handle(joined(ClientId(1), FIRST), start + secs(2));
        // Client 1 is in an earlier group, so the machine still waits for the second group.
        let left = machine.handle(Event::ClientLeft(ClientId(1)), start + secs(3));
        let grace_is_over = machine.handle(Event::Tick, start + secs(90));

        assert_eq!(later, []);
        assert_eq!(earlier, [Action::OrderShutdown(ClientId(1))]);
        assert_eq!(left, []);
        assert_eq!(
            grace_is_over,
            [
                Action::WriteKillPowerFlag(THIRD),
                Action::OrderShutdown(ClientId(3)),
            ]
        );
    }

    #[test]
    fn a_resumed_shutdown_orders_clients_that_reconnect() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), FIRST, start);

        let actions = machine.handle(joined(CLIENT, FIRST), start);

        assert_eq!(actions, [Action::OrderShutdown(CLIENT)]);
        assert_eq!(machine.state(), State::ShuttingDown);
    }

    #[test]
    fn a_resumed_shutdown_waits_for_clients_to_reconnect() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), FIRST, start);

        assert_eq!(machine.handle(Event::Tick, start + secs(89)), []);
        let actions = machine.handle(Event::Tick, start + secs(90));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn a_resumed_shutdown_powers_off_when_its_reconnected_client_leaves() {
        let start = Instant::now();
        let mut machine = Machine::resume_shutdown(policy(), FIRST, start);
        machine.handle(joined(CLIENT, FIRST), start + secs(2));

        let actions = machine.handle(Event::ClientLeft(CLIENT), start + secs(5));

        assert_eq!(actions.last(), Some(&Action::PowerOffSelf));
    }

    #[test]
    fn the_machine_orders_a_client_that_joins_while_the_server_powers_off() {
        let start = Instant::now();
        let mut machine = on_battery(start);
        machine.handle(Event::Tick, start + secs(120));
        assert_eq!(machine.state(), State::PoweringOff);

        let actions = machine.handle(joined(CLIENT, FIRST), start + secs(122));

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
        use std::collections::BTreeSet;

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
                    Self::Joined(client) => joined(client, group(client)),
                    Self::Left(client) => Event::ClientLeft(client),
                }
            }
        }

        /// Returns the client's group. Clients 0 and 1 are in the first group, and client 2 is in
        /// the second.
        fn group(client: ClientId) -> Group {
            if client.0 < 2 { FIRST } else { SECOND }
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

        /// Returns the groups that the actions write to the kill-power flag.
        fn flags(actions: &[Action]) -> Vec<Group> {
            actions
                .iter()
                .filter_map(|action| match action {
                    Action::WriteKillPowerFlag(group) => Some(*group),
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
                        // The machine orders every client in the first group that has a connected
                        // client.
                        let first = model.clients.iter().map(|&client| group(client)).min();
                        let clients: Vec<ClientId> = model
                            .clients
                            .iter()
                            .copied()
                            .filter(|&client| Some(group(client)) == first)
                            .collect();
                        prop_assert!(
                            actions.contains(&Action::WriteKillPowerFlag(first.unwrap_or(FIRST)))
                        );
                        prop_assert_eq!(orders(&actions), clients);
                        return Ok(());
                    }
                    prop_assert_eq!(due, []);
                    prop_assert_eq!(orders(&actions), []);
                    prop_assert_eq!(flags(&actions), []);
                    prop_assert!(!actions.contains(&Action::PowerOffSelf));
                }
            }

            #[test]
            fn a_shutdown_orders_one_group_at_a_time_and_powers_off_once(steps in steps()) {
                let start = Instant::now();
                let mut machine = Machine::resume_shutdown(policy(), FIRST, start);
                let mut now = start;
                // Maps each connected client to its group. If that group had already finished when the
                // client joined, the value is the group that was current at that time.
                let mut clients = BTreeMap::new();
                // `current` is the group that the shutdown has reached, and `since` is when the
                // shutdown reached that group. `ordered` is `true` if the machine has sent an order
                // to a client in that group.
                let (mut current, mut since, mut ordered) = (FIRST, start, false);
                let mut powering_off = false;

                for (gap, step) in steps {
                    now += secs(gap);
                    let actions = machine.handle(step.event(), now);

                    let mut expected_orders = Vec::new();
                    match step {
                        Step::Joined(client) => {
                            clients.insert(client, group(client).max(current));
                            if powering_off || group(client) <= current {
                                expected_orders.push(client);
                            }
                            ordered |= group(client) == current;
                        }
                        Step::Left(client) => {
                            clients.remove(&client);
                        }
                        _ => {}
                    }

                    let members = |wanted| {
                        clients
                            .iter()
                            .filter(move |&(_, &group)| group == wanted)
                            .map(|(&client, _)| client)
                            .collect::<Vec<_>>()
                    };
                    let grace_is_over = now.duration_since(since) >= secs(90);
                    let finished = grace_is_over || (ordered && members(current).is_empty());
                    let mut expected_flags = Vec::new();
                    let mut expected_power_offs = 0;
                    if finished && !powering_off {
                        if current == FIRST && !members(SECOND).is_empty() {
                            (current, since, ordered) = (SECOND, now, true);
                            expected_flags.push(SECOND);
                            expected_orders.extend(members(SECOND));
                        } else {
                            powering_off = true;
                            expected_power_offs = 1;
                        }
                    }

                    let power_offs = actions
                        .iter()
                        .filter(|action| **action == Action::PowerOffSelf)
                        .count();
                    prop_assert_eq!(orders(&actions), expected_orders);
                    prop_assert_eq!(flags(&actions), expected_flags);
                    prop_assert_eq!(power_offs, expected_power_offs);
                    let expected = if powering_off {
                        State::PoweringOff
                    } else {
                        State::ShuttingDown
                    };
                    prop_assert_eq!(machine.state(), expected);
                }
            }
        }
    }
}

//! Decides what brownout sends to the broker. The caller does the I/O, so a test can drive this
//! module without a broker.

use std::time::{Duration, Instant};

use tracing::warn;

use super::state::StateMessage;
use super::{OFFLINE, ONLINE, Topics, discovery};
use crate::config::UpsKey;
use crate::model::{BatteryTest, Command, Reading};
use crate::policy::State;

/// The shortest time between two state messages that differ only in their measurements. Without
/// this limit, brownout would publish on almost every poll, because runtime and load change that
/// often.
const MIN_STATE_INTERVAL: Duration = Duration::from_secs(10);

/// Something that happened on the connection or in the server.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// The broker accepted the connection.
    Connected,
    Disconnected,
    Reading(Box<Reading>),
    Policy(State),
    /// A message arrived on a topic that the session subscribes to.
    Message {
        topic: String,
        payload: Vec<u8>,
    },
}

/// Something that the caller must do.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Subscribe(String),
    /// Publish a retained message.
    Publish {
        topic: String,
        payload: String,
    },
    /// Send a command to the UPS.
    Command(Command),
}

/// Tracks the connection to the broker and the messages that brownout has published for one UPS.
#[derive(Debug)]
pub struct Session {
    topics: Topics,
    key: UpsKey,
    /// The UPS's display name.
    name: String,
    connected: bool,
    reading: Option<Reading>,
    policy: State,
    /// The availability that the session last published on this connection, or `None` if it hasn't
    /// published one.
    available: Option<bool>,
    /// The discovery message that the session last published. It's `None` after a new connection
    /// or a Home Assistant restart, so the session publishes the message again.
    discovery: Option<String>,
    /// The last state message and when the session published it.
    last_state: Option<(Instant, StateMessage)>,
}

impl Session {
    #[must_use]
    pub fn new(topics: Topics, key: UpsKey, name: String, policy: State) -> Self {
        Self {
            topics,
            key,
            name,
            connected: false,
            reading: None,
            policy,
            available: None,
            discovery: None,
            last_state: None,
        }
    }

    /// Makes the session publish every message again at the next input. The caller calls
    /// this when it fails to send a message, because the session records a message as published as
    /// soon as `handle` returns it.
    pub fn forget_published(&mut self) {
        self.available = None;
        self.discovery = None;
        self.last_state = None;
    }

    /// Records `input` and returns what the caller must do about it.
    pub fn handle(&mut self, input: Input, now: Instant) -> Vec<Output> {
        let mut outputs = Vec::new();

        match input {
            Input::Connected => {
                self.connected = true;
                // The broker may have lost its retained messages.
                self.forget_published();
                outputs.push(Output::Subscribe(self.topics.command.clone()));
                if let Some(discovery) = &self.topics.discovery {
                    outputs.push(Output::Subscribe(discovery.home_assistant_status.clone()));
                }
            }
            Input::Disconnected => self.connected = false,
            Input::Reading(reading) => self.reading = Some(*reading),
            Input::Policy(policy) => self.policy = policy,
            Input::Message { topic, payload } => {
                if topic == self.topics.command {
                    if let Some(command) = command(&payload) {
                        outputs.push(Output::Command(command));
                    } else {
                        warn!(
                            payload = %String::from_utf8_lossy(&payload),
                            "ignoring an unknown command from MQTT"
                        );
                    }
                } else if let Some(discovery) = &self.topics.discovery
                    && topic == discovery.home_assistant_status
                    && payload == b"online"
                {
                    // Home Assistant restarted and may have lost the device.
                    self.discovery = None;
                }
            }
        }
        // The session publishes only while it's connected. After it reconnects, it publishes the
        // latest reading.
        if self.connected {
            self.publish(now, &mut outputs);
        }

        outputs
    }

    /// Adds to `outputs` each message that differs from the one that the session last published.
    fn publish(&mut self, now: Instant, outputs: &mut Vec<Output>) {
        let Some(reading) = &self.reading else {
            return;
        };

        let available = matches!(reading, Reading::Live(_));
        if self.available != Some(available) {
            self.available = Some(available);
            outputs.push(Output::Publish {
                topic: self.topics.availability.clone(),
                payload: if available { ONLINE } else { OFFLINE }.to_owned(),
            });
        }

        // Without a snapshot, the session doesn't know the model or which values the UPS reports.
        let Some(snapshot) = reading.snapshot() else {
            return;
        };
        if let Some(topics) = &self.topics.discovery {
            // The message changes when the UPS starts to report a value, such as the self-test
            // result after its first test.
            let message =
                discovery::message(&self.topics, &self.key, &self.name, snapshot).to_string();
            if self.discovery.as_ref() != Some(&message) {
                self.discovery = Some(message.clone());
                outputs.push(Output::Publish {
                    topic: topics.config.clone(),
                    payload: message,
                });
            }
        }

        let state = StateMessage::new(&snapshot.state, self.policy);
        let due = match &self.last_state {
            None => true,
            Some((_, last)) if *last == state => false,
            Some((at, last)) => {
                state.differs_beyond_measurements(last)
                    || now.duration_since(*at) >= MIN_STATE_INTERVAL
            }
        };
        if due {
            outputs.push(Output::Publish {
                topic: self.topics.state.clone(),
                payload: serde_json::to_string(&state).expect("a state message always serializes"),
            });
            self.last_state = Some((now, state));
        }
    }
}

/// Parses a payload from the command topic.
fn command(payload: &[u8]) -> Option<Command> {
    match payload {
        b"battery_test_quick" => Some(Command::BatteryTest(BatteryTest::Quick)),
        b"battery_test_deep" => Some(Command::BatteryTest(BatteryTest::Deep)),
        b"beeper_on" => Some(Command::Beeper(true)),
        b"beeper_off" => Some(Command::Beeper(false)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::model::{Percent, PowerSource};
    use crate::mqtt::testing;

    fn session() -> Session {
        Session::new(
            testing::topics(),
            testing::key(),
            "Rack UPS".to_owned(),
            State::Online,
        )
    }

    fn reading(reading: Reading) -> Input {
        Input::Reading(Box::new(reading))
    }

    fn live() -> Input {
        reading(Reading::Live(testing::snapshot()))
    }

    /// Returns the topics of the messages in `outputs`.
    fn published(outputs: &[Output]) -> Vec<&str> {
        outputs
            .iter()
            .filter_map(|output| match output {
                Output::Publish { topic, .. } => Some(topic.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Returns a connected session that has published its first reading.
    fn connected(start: Instant) -> Session {
        let mut session = session();
        session.handle(Input::Connected, start);
        session.handle(live(), start);
        session
    }

    #[test]
    fn a_session_without_discovery_publishes_only_availability_and_state() {
        let start = Instant::now();
        let topics = Topics {
            discovery: None,
            ..testing::topics()
        };
        let mut session =
            Session::new(topics, testing::key(), "Rack UPS".to_owned(), State::Online);
        session.handle(live(), start);

        let outputs = session.handle(Input::Connected, start);

        assert_eq!(
            outputs[0],
            Output::Subscribe("brownout/rack/command".to_owned())
        );
        assert_eq!(
            published(&outputs),
            ["brownout/rack/availability", "brownout/rack/state"]
        );
    }

    #[test]
    fn connecting_subscribes_and_publishes_availability_discovery_and_state() {
        let start = Instant::now();
        let mut session = session();
        session.handle(live(), start);

        let outputs = session.handle(Input::Connected, start);

        assert_eq!(
            outputs[..2],
            [
                Output::Subscribe("brownout/rack/command".to_owned()),
                Output::Subscribe("homeassistant/status".to_owned()),
            ]
        );
        assert_eq!(
            published(&outputs),
            [
                "brownout/rack/availability",
                "homeassistant/device/brownout_rack/config",
                "brownout/rack/state",
            ]
        );
    }

    #[test]
    fn a_disconnected_session_publishes_nothing() {
        let mut session = session();

        assert_eq!(session.handle(live(), Instant::now()), []);
    }

    #[test]
    fn a_repeated_reading_publishes_nothing() {
        let start = Instant::now();
        let mut session = connected(start);

        assert_eq!(session.handle(live(), start + MIN_STATE_INTERVAL), []);
    }

    #[test]
    fn a_change_to_a_measurement_waits_for_the_interval() {
        let start = Instant::now();
        let mut session = connected(start);
        let mut snapshot = testing::snapshot();
        snapshot.state.battery_charge = Some(Percent::new(50.0).unwrap());
        let changed = reading(Reading::Live(snapshot));

        let early = session.handle(changed.clone(), start + Duration::from_secs(9));
        let late = session.handle(changed, start + Duration::from_secs(10));

        assert_eq!(early, []);
        assert_eq!(published(&late), ["brownout/rack/state"]);
    }

    #[test]
    fn a_status_change_publishes_at_once() {
        let start = Instant::now();
        let mut session = connected(start);
        let mut snapshot = testing::snapshot();
        snapshot.state.power_source = PowerSource::Battery;

        let outputs = session.handle(reading(Reading::Live(snapshot)), start);

        assert_eq!(published(&outputs), ["brownout/rack/state"]);
    }

    #[test]
    fn a_policy_change_publishes_at_once() {
        let start = Instant::now();
        let mut session = connected(start);

        let outputs = session.handle(Input::Policy(State::ShuttingDown), start);

        let [Output::Publish { topic, payload }] = outputs.as_slice() else {
            panic!("unexpected outputs: {outputs:?}");
        };
        assert_eq!(topic, "brownout/rack/state");
        assert!(payload.contains(r#""policy_state":"shutting_down""#));
    }

    #[test]
    fn a_lost_ups_publishes_offline() {
        let start = Instant::now();
        let mut session = connected(start);
        let lost = Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: Some(testing::snapshot()),
        };

        let outputs = session.handle(reading(lost), start);

        assert_eq!(
            outputs,
            [Output::Publish {
                topic: "brownout/rack/availability".to_owned(),
                payload: "offline".to_owned(),
            }]
        );
    }

    #[test]
    fn a_ups_that_the_server_has_never_read_publishes_only_offline() {
        let start = Instant::now();
        let mut session = session();
        session.handle(Input::Connected, start);
        let lost = Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: None,
        };

        let outputs = session.handle(reading(lost), start);

        assert_eq!(published(&outputs), ["brownout/rack/availability"]);
    }

    #[test]
    fn home_assistant_starting_publishes_discovery_again() {
        let start = Instant::now();
        let mut session = connected(start);
        let birth = Input::Message {
            topic: "homeassistant/status".to_owned(),
            payload: b"online".to_vec(),
        };

        let outputs = session.handle(birth, start);

        assert_eq!(
            published(&outputs),
            ["homeassistant/device/brownout_rack/config"]
        );
    }

    #[test]
    fn a_value_that_the_ups_starts_to_report_publishes_discovery_again() {
        let start = Instant::now();
        let mut session = session();
        session.handle(Input::Connected, start);
        let mut without_beeper = testing::snapshot();
        without_beeper.state.beeper_enabled = None;
        session.handle(reading(Reading::Live(without_beeper)), start);

        let outputs = session.handle(live(), start);

        assert_eq!(
            published(&outputs),
            [
                "homeassistant/device/brownout_rack/config",
                "brownout/rack/state",
            ]
        );
    }

    #[test]
    fn forgetting_what_was_published_publishes_every_message_again() {
        let start = Instant::now();
        let mut session = connected(start);

        session.forget_published();

        assert_eq!(published(&session.handle(live(), start)).len(), 3);
    }

    #[test]
    fn a_command_message_becomes_a_command_for_the_ups() {
        let start = Instant::now();
        let mut session = connected(start);
        let message = |payload: &[u8]| Input::Message {
            topic: "brownout/rack/command".to_owned(),
            payload: payload.to_vec(),
        };

        assert_eq!(
            session.handle(message(b"battery_test_deep"), start),
            [Output::Command(Command::BatteryTest(BatteryTest::Deep))]
        );
        assert_eq!(
            session.handle(message(b"beeper_off"), start),
            [Output::Command(Command::Beeper(false))]
        );
        assert_eq!(session.handle(message(b"kill_power"), start), []);
    }

    #[test]
    fn reconnecting_publishes_every_message_again() {
        let start = Instant::now();
        let mut session = connected(start);
        session.handle(Input::Disconnected, start);

        let outputs = session.handle(Input::Connected, start);

        assert_eq!(published(&outputs).len(), 3);
    }
}

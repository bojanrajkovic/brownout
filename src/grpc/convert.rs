//! Converts between the UPS model and the generated gRPC messages.
//!
//! A conversion to a message always succeeds. A conversion from a message can fail, because
//! proto3 lets a sender leave any field unset and send any number for an enum.

use std::time::{Duration, SystemTime};

use thiserror::Error;

use super::proto;
use crate::model::{
    Alarms, BatteryTest, ChargeState, Command, DeviceIdentity, Load, OutOfRange, Percent,
    PowerSource, Reading, RealPower, RealPowerSource, SelfTestResult, Snapshot, UpsState, Volts,
    Watts,
};
use crate::policy::{State, Trigger};

/// The reason a gRPC message failed to convert to a model value.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ConvertError {
    #[error("`{0}` is unset")]
    Missing(&'static str),
    #[error("`{0}` has an enum value that this version of brownout doesn't define")]
    UnknownEnum(&'static str),
    #[error("`{field}` is invalid: {reason}")]
    Invalid { field: &'static str, reason: String },
}

fn invalid(field: &'static str, reason: &dyn ToString) -> ConvertError {
    ConvertError::Invalid {
        field,
        reason: reason.to_string(),
    }
}

/// Implements both conversions for a model enum whose variants match a proto enum's variants one
/// to one.
macro_rules! enum_conversions {
    ($model:ty, $proto:ty, $field:literal, { $($variant:ident),+ $(,)? }) => {
        impl From<$model> for $proto {
            fn from(value: $model) -> Self {
                match value {
                    $(<$model>::$variant => Self::$variant,)+
                }
            }
        }

        impl TryFrom<i32> for $model {
            type Error = ConvertError;

            /// Converts the number that a message stores in an enum field. Returns `Missing` for
            /// 0, and `UnknownEnum` for any number that the proto enum doesn't define.
            fn try_from(number: i32) -> Result<Self, ConvertError> {
                match <$proto>::try_from(number) {
                    $(Ok(<$proto>::$variant) => Ok(Self::$variant),)+
                    Ok(<$proto>::Unspecified) => Err(ConvertError::Missing($field)),
                    Err(_) => Err(ConvertError::UnknownEnum($field)),
                }
            }
        }
    };
}

enum_conversions!(PowerSource, proto::PowerSource, "UpsState.power_source", {
    Mains, Battery, Bypass,
});
enum_conversions!(ChargeState, proto::ChargeState, "UpsState.charge_state", {
    Charging, Discharging, Resting,
});
enum_conversions!(SelfTestResult, proto::SelfTestResult, "UpsState.self_test_result", {
    Passed, Warning, Failed, Aborted, InProgress, NotRun,
});
enum_conversions!(RealPowerSource, proto::RealPowerSource, "RealPower.source", {
    Measured, Estimated,
});
enum_conversions!(BatteryTest, proto::BatteryTest, "RunCommandRequest.battery_test", {
    Quick, Deep,
});
enum_conversions!(State, proto::PolicyState, "PolicyEvent.state", {
    Online, OnBattery, ShuttingDown, PoweringOff,
});
enum_conversions!(Trigger, proto::ShutdownTrigger, "PolicyEvent.trigger", {
    OnBatteryFor, RuntimeBelow, LostOnBattery,
});

const ALARMS: [(Alarms, proto::Alarm); 2] = [
    (Alarms::REPLACE_BATTERY, proto::Alarm::ReplaceBattery),
    (Alarms::OVERLOAD, proto::Alarm::Overload),
];

/// The longest duration that the protobuf specification allows in a message, about 10,000 years.
#[expect(
    clippy::duration_suboptimal_units,
    reason = "the specification states the limit in seconds"
)]
const MAX_PROTO_DURATION: Duration = Duration::from_secs(315_576_000_000);

/// Converts `duration` to a message, and clamps it to the longest duration that a message can
/// store.
fn duration_to_proto(duration: Duration) -> prost_types::Duration {
    let duration = duration.min(MAX_PROTO_DURATION);
    prost_types::Duration {
        seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        nanos: i32::try_from(duration.subsec_nanos()).unwrap_or(0),
    }
}

fn time_from_proto(
    field: &'static str,
    time: Option<prost_types::Timestamp>,
) -> Result<SystemTime, ConvertError> {
    let time = time.ok_or(ConvertError::Missing(field))?;
    SystemTime::try_from(time).map_err(|error| invalid(field, &error))
}

/// Converts an optional number to a unit type by calling `new`, the unit type's constructor.
fn unit<T>(
    field: &'static str,
    value: Option<f64>,
    new: fn(f64) -> Result<T, OutOfRange>,
) -> Result<Option<T>, ConvertError> {
    value
        .map(|value| new(value).map_err(|error| invalid(field, &error)))
        .transpose()
}

fn usb_id(field: &'static str, id: u32) -> Result<u16, ConvertError> {
    u16::try_from(id).map_err(|_| invalid(field, &format!("{id} is larger than 65535")))
}

impl From<&DeviceIdentity> for proto::DeviceIdentity {
    fn from(identity: &DeviceIdentity) -> Self {
        Self {
            vendor_id: identity.vendor_id.into(),
            product_id: identity.product_id.into(),
            model: identity.model.clone(),
            serial: identity.serial.clone(),
        }
    }
}

impl TryFrom<proto::DeviceIdentity> for DeviceIdentity {
    type Error = ConvertError;

    fn try_from(identity: proto::DeviceIdentity) -> Result<Self, ConvertError> {
        Ok(Self {
            vendor_id: usb_id("DeviceIdentity.vendor_id", identity.vendor_id)?,
            product_id: usb_id("DeviceIdentity.product_id", identity.product_id)?,
            model: identity.model,
            serial: identity.serial,
        })
    }
}

impl From<&UpsState> for proto::UpsState {
    fn from(state: &UpsState) -> Self {
        Self {
            power_source: proto::PowerSource::from(state.power_source).into(),
            charge_state: proto::ChargeState::from(state.charge_state).into(),
            ups_low_battery: state.ups_low_battery,
            alarms: ALARMS
                .iter()
                .filter(|(flag, _)| state.alarms.contains(*flag))
                .map(|(_, alarm)| (*alarm).into())
                .collect(),
            battery_charge_percent: state.battery_charge.map(Percent::get),
            runtime: state.runtime.map(duration_to_proto),
            battery_volts: state.battery_voltage.map(Volts::get),
            load_percent: state.load.map(Load::get),
            real_power: state.real_power.map(|power| proto::RealPower {
                watts: power.watts.get(),
                source: proto::RealPowerSource::from(power.source).into(),
            }),
            nominal_real_power_watts: state.nominal_real_power.map(Watts::get),
            input_volts: state.input_voltage.map(Volts::get),
            output_volts: state.output_voltage.map(Volts::get),
            low_transfer_volts: state.low_transfer_voltage.map(Volts::get),
            high_transfer_volts: state.high_transfer_voltage.map(Volts::get),
            self_test_result: state
                .self_test_result
                .map(|result| proto::SelfTestResult::from(result).into()),
            beeper_enabled: state.beeper_enabled,
        }
    }
}

impl TryFrom<proto::UpsState> for UpsState {
    type Error = ConvertError;

    fn try_from(state: proto::UpsState) -> Result<Self, ConvertError> {
        // An alarm that this version doesn't define is skipped, so that a newer server can add
        // alarms without breaking this client.
        let alarms = ALARMS
            .iter()
            .filter(|(_, alarm)| state.alarms.contains(&i32::from(*alarm)))
            .fold(Alarms::empty(), |alarms, (flag, _)| alarms | *flag);

        Ok(Self {
            power_source: state.power_source.try_into()?,
            charge_state: state.charge_state.try_into()?,
            ups_low_battery: state.ups_low_battery,
            alarms,
            battery_charge: unit(
                "UpsState.battery_charge_percent",
                state.battery_charge_percent,
                Percent::new,
            )?,
            runtime: state
                .runtime
                .map(|runtime| {
                    Duration::try_from(runtime).map_err(|error| invalid("UpsState.runtime", &error))
                })
                .transpose()?,
            battery_voltage: unit("UpsState.battery_volts", state.battery_volts, Volts::new)?,
            load: unit("UpsState.load_percent", state.load_percent, Load::new)?,
            real_power: state
                .real_power
                .map(|power| {
                    Ok(RealPower {
                        watts: Watts::new(power.watts)
                            .map_err(|error| invalid("RealPower.watts", &error))?,
                        source: power.source.try_into()?,
                    })
                })
                .transpose()?,
            nominal_real_power: unit(
                "UpsState.nominal_real_power_watts",
                state.nominal_real_power_watts,
                Watts::new,
            )?,
            input_voltage: unit("UpsState.input_volts", state.input_volts, Volts::new)?,
            output_voltage: unit("UpsState.output_volts", state.output_volts, Volts::new)?,
            low_transfer_voltage: unit(
                "UpsState.low_transfer_volts",
                state.low_transfer_volts,
                Volts::new,
            )?,
            high_transfer_voltage: unit(
                "UpsState.high_transfer_volts",
                state.high_transfer_volts,
                Volts::new,
            )?,
            self_test_result: state.self_test_result.map(TryInto::try_into).transpose()?,
            beeper_enabled: state.beeper_enabled,
        })
    }
}

impl From<&Snapshot> for proto::Snapshot {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            at: Some(snapshot.at.into()),
            identity: Some((&snapshot.identity).into()),
            state: Some((&snapshot.state).into()),
        }
    }
}

impl TryFrom<proto::Snapshot> for Snapshot {
    type Error = ConvertError;

    fn try_from(snapshot: proto::Snapshot) -> Result<Self, ConvertError> {
        Ok(Self {
            at: time_from_proto("Snapshot.at", snapshot.at)?,
            identity: snapshot
                .identity
                .ok_or(ConvertError::Missing("Snapshot.identity"))?
                .try_into()?,
            state: snapshot
                .state
                .ok_or(ConvertError::Missing("Snapshot.state"))?
                .try_into()?,
        })
    }
}

impl From<&Reading> for proto::watch_event::Event {
    fn from(reading: &Reading) -> Self {
        match reading {
            Reading::Live(snapshot) => Self::Snapshot(snapshot.into()),
            Reading::Lost { since, last } => Self::Lost(proto::UpsLost {
                since: Some((*since).into()),
                last: last.as_ref().map(Into::into),
            }),
        }
    }
}

impl TryFrom<proto::UpsLost> for Reading {
    type Error = ConvertError;

    fn try_from(lost: proto::UpsLost) -> Result<Self, ConvertError> {
        Ok(Self::Lost {
            since: time_from_proto("UpsLost.since", lost.since)?,
            last: lost.last.map(TryInto::try_into).transpose()?,
        })
    }
}

/// Builds the message that reports a policy state change.
#[must_use]
pub fn policy_event(state: State, trigger: Option<Trigger>) -> proto::PolicyEvent {
    proto::PolicyEvent {
        state: proto::PolicyState::from(state).into(),
        trigger: trigger.map(|trigger| proto::ShutdownTrigger::from(trigger).into()),
    }
}

impl TryFrom<proto::PolicyEvent> for (State, Option<Trigger>) {
    type Error = ConvertError;

    fn try_from(event: proto::PolicyEvent) -> Result<Self, ConvertError> {
        Ok((
            event.state.try_into()?,
            event.trigger.map(TryInto::try_into).transpose()?,
        ))
    }
}

impl TryFrom<proto::RunCommandRequest> for Command {
    type Error = ConvertError;

    fn try_from(request: proto::RunCommandRequest) -> Result<Self, ConvertError> {
        use proto::run_command_request::Command as Requested;

        match request
            .command
            .ok_or(ConvertError::Missing("RunCommandRequest.command"))?
        {
            Requested::BatteryTest(test) => Ok(Self::BatteryTest(test.try_into()?)),
            Requested::Beeper(enabled) => Ok(Self::Beeper(enabled)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_007),
            identity: DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "CP1500PFCLCD".to_owned(),
                serial: Some("ABC123".to_owned()),
            },
            state: UpsState {
                power_source: PowerSource::Battery,
                charge_state: ChargeState::Discharging,
                ups_low_battery: true,
                alarms: Alarms::REPLACE_BATTERY | Alarms::OVERLOAD,
                battery_charge: Some(Percent::new(48.0).unwrap()),
                runtime: Some(Duration::from_secs(280)),
                battery_voltage: Some(Volts::new(23.4).unwrap()),
                load: Some(Load::new(112.0).unwrap()),
                real_power: Some(RealPower {
                    watts: Watts::new(315.0).unwrap(),
                    source: RealPowerSource::Estimated,
                }),
                nominal_real_power: Some(Watts::new(900.0).unwrap()),
                input_voltage: Some(Volts::new(0.0).unwrap()),
                output_voltage: Some(Volts::new(120.0).unwrap()),
                low_transfer_voltage: Some(Volts::new(88.0).unwrap()),
                high_transfer_voltage: Some(Volts::new(139.0).unwrap()),
                self_test_result: Some(SelfTestResult::Passed),
                beeper_enabled: Some(false),
            },
        }
    }

    /// Converts the snapshot to a message, lets `change` edit the message, and converts it back.
    fn convert_changed(
        change: impl FnOnce(&mut proto::Snapshot),
    ) -> Result<Snapshot, ConvertError> {
        let mut message = proto::Snapshot::from(&snapshot());
        change(&mut message);
        message.try_into()
    }

    fn state(message: &mut proto::Snapshot) -> &mut proto::UpsState {
        message.state.as_mut().unwrap()
    }

    #[test]
    fn a_snapshot_round_trips() {
        assert_eq!(convert_changed(|_| {}), Ok(snapshot()));
    }

    #[test]
    fn a_snapshot_without_optional_readings_round_trips() {
        let mut sparse = snapshot();
        sparse.identity.serial = None;
        sparse.state = UpsState {
            alarms: Alarms::empty(),
            battery_charge: None,
            runtime: None,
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
            ..sparse.state
        };

        assert_eq!(proto::Snapshot::from(&sparse).try_into(), Ok(sparse));
    }

    #[test]
    fn a_lost_reading_round_trips() {
        let reading = Reading::Lost {
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_067),
            last: Some(snapshot()),
        };

        let proto::watch_event::Event::Lost(message) = (&reading).into() else {
            panic!("a lost reading didn't convert to an `UpsLost` message");
        };

        assert_eq!(message.try_into(), Ok(reading));
    }

    #[test]
    fn a_policy_event_round_trips() {
        let event = (State::ShuttingDown, Some(Trigger::RuntimeBelow));

        assert_eq!(policy_event(event.0, event.1).try_into(), Ok(event));
    }

    #[test]
    fn an_unset_message_field_is_an_error() {
        assert_eq!(
            convert_changed(|message| message.state = None),
            Err(ConvertError::Missing("Snapshot.state"))
        );
    }

    #[test]
    fn an_unspecified_enum_value_is_an_unset_field() {
        assert_eq!(
            convert_changed(|message| state(message).power_source = 0),
            Err(ConvertError::Missing("UpsState.power_source"))
        );
    }

    #[test]
    fn an_enum_value_that_this_version_does_not_define_is_an_error() {
        assert_eq!(
            convert_changed(|message| state(message).power_source = 99),
            Err(ConvertError::UnknownEnum("UpsState.power_source"))
        );
    }

    #[test]
    fn an_alarm_that_this_version_does_not_define_is_skipped() {
        assert_eq!(
            convert_changed(|message| state(message).alarms.push(99)),
            Ok(snapshot())
        );
    }

    #[test]
    fn every_alarm_has_a_message_value() {
        let covered = ALARMS
            .iter()
            .fold(Alarms::empty(), |alarms, (flag, _)| alarms | *flag);

        assert_eq!(covered, Alarms::all());
    }

    #[test]
    fn a_runtime_longer_than_a_message_can_store_is_clamped() {
        assert_eq!(duration_to_proto(Duration::MAX).seconds, 315_576_000_000);
    }

    #[test]
    fn an_out_of_range_reading_is_an_error() {
        let error = convert_changed(|message| state(message).battery_charge_percent = Some(140.0))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "`UpsState.battery_charge_percent` is invalid: 140 is not a valid percentage: expected \
             0 to 100"
        );
    }

    #[test]
    fn a_negative_runtime_is_an_error() {
        let result = convert_changed(|message| {
            state(message).runtime = Some(prost_types::Duration {
                seconds: -5,
                nanos: 0,
            });
        });

        assert!(
            matches!(
                result,
                Err(ConvertError::Invalid {
                    field: "UpsState.runtime",
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_usb_id_above_65535_is_an_error() {
        let result =
            convert_changed(|message| message.identity.as_mut().unwrap().vendor_id = 70_000);

        assert_eq!(
            result.unwrap_err().to_string(),
            "`DeviceIdentity.vendor_id` is invalid: 70000 is larger than 65535"
        );
    }

    #[test]
    fn a_command_request_converts_to_a_command() {
        use proto::run_command_request::Command as Requested;
        let request = |command| proto::RunCommandRequest { command };

        assert_eq!(
            request(Some(Requested::BatteryTest(
                proto::BatteryTest::Deep.into()
            )))
            .try_into(),
            Ok(Command::BatteryTest(BatteryTest::Deep))
        );
        assert_eq!(
            request(Some(Requested::Beeper(true))).try_into(),
            Ok(Command::Beeper(true))
        );
        assert_eq!(
            Command::try_from(request(None)),
            Err(ConvertError::Missing("RunCommandRequest.command"))
        );
        assert_eq!(
            Command::try_from(request(Some(Requested::BatteryTest(0)))),
            Err(ConvertError::Missing("RunCommandRequest.battery_test"))
        );
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        fn ups_state() -> impl Strategy<Value = UpsState> {
            let amount = || prop::option::of(0.0..1e6f64);
            let volts = || amount().prop_map(|volts| volts.map(|volts| Volts::new(volts).unwrap()));
            let watts = || amount().prop_map(|watts| watts.map(|watts| Watts::new(watts).unwrap()));
            let status = (
                prop_oneof![
                    Just(PowerSource::Mains),
                    Just(PowerSource::Battery),
                    Just(PowerSource::Bypass),
                ],
                prop_oneof![
                    Just(ChargeState::Charging),
                    Just(ChargeState::Discharging),
                    Just(ChargeState::Resting),
                ],
                any::<bool>(),
                (0..4u8).prop_map(Alarms::from_bits_truncate),
                prop::option::of(prop_oneof![
                    Just(SelfTestResult::Passed),
                    Just(SelfTestResult::Warning),
                    Just(SelfTestResult::Failed),
                    Just(SelfTestResult::Aborted),
                    Just(SelfTestResult::InProgress),
                    Just(SelfTestResult::NotRun),
                ]),
                prop::option::of(any::<bool>()),
            );
            let battery = (
                prop::option::of(0.0..=100.0f64),
                prop::option::of((0..1_000_000u64, 0..1_000_000_000u32)),
                volts(),
            );
            let power = (amount(), watts(), prop::option::of(any::<bool>()), watts());
            let voltages = (volts(), volts(), volts(), volts());

            (status, battery, power, voltages).prop_map(|(status, battery, power, voltages)| {
                let (power_source, charge_state, ups_low_battery, alarms, self_test, beeper) =
                    status;
                let (charge, runtime, battery_voltage) = battery;
                let (load, real_power, is_measured, nominal_real_power) = power;
                let (input_voltage, output_voltage, low_transfer_voltage, high_transfer_voltage) =
                    voltages;

                UpsState {
                    power_source,
                    charge_state,
                    ups_low_battery,
                    alarms,
                    battery_charge: charge.map(|charge| Percent::new(charge).unwrap()),
                    runtime: runtime.map(|(seconds, nanos)| Duration::new(seconds, nanos)),
                    battery_voltage,
                    load: load.map(|load| Load::new(load).unwrap()),
                    real_power: real_power
                        .zip(is_measured)
                        .map(|(watts, is_measured)| RealPower {
                            watts,
                            source: if is_measured {
                                RealPowerSource::Measured
                            } else {
                                RealPowerSource::Estimated
                            },
                        }),
                    nominal_real_power,
                    input_voltage,
                    output_voltage,
                    low_transfer_voltage,
                    high_transfer_voltage,
                    self_test_result: self_test,
                    beeper_enabled: beeper,
                }
            })
        }

        proptest! {
            #[test]
            fn a_ups_state_is_unchanged_after_conversion_to_its_grpc_message_and_back(
                state in ups_state(),
            ) {
                let wire = proto::UpsState::from(&state);

                prop_assert_eq!(UpsState::try_from(wire), Ok(state));
            }
        }
    }
}

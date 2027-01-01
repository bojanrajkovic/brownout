//! Fixes for UPSes that don't follow the HID Power Device spec.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::layout::Key;
use crate::model::DeviceIdentity;

/// The fixes for the UPSes that match a vendor ID, and optionally a product ID and a model.
///
/// A quirk can match on the model because a vendor can use one product ID for many models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawQuirk")]
pub struct Quirk {
    pub vendor_id: u16,
    pub product_id: Option<u16>,
    /// A quirk with a model matches only a UPS that reports exactly this model string.
    pub model: Option<String>,
    /// At most one fix for each value. A `[[quirk]]` entry with an empty list turns off an
    /// equally specific built-in quirk.
    pub fixes: Vec<Fix>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQuirk {
    vendor_id: u16,
    product_id: Option<u16>,
    model: Option<String>,
    fixes: Vec<Fix>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InvalidQuirk {
    #[error("a quirk has two fixes for one value")]
    TwoFixesForOneValue,
}

impl TryFrom<RawQuirk> for Quirk {
    type Error = InvalidQuirk;

    fn try_from(raw: RawQuirk) -> Result<Self, InvalidQuirk> {
        let values: BTreeSet<Key> = raw.fixes.iter().map(|fix| fix.key()).collect();
        if values.len() != raw.fixes.len() {
            return Err(InvalidQuirk::TwoFixesForOneValue);
        }

        Ok(Self {
            vendor_id: raw.vendor_id,
            product_id: raw.product_id,
            model: raw.model,
            fixes: raw.fixes,
        })
    }
}

impl Quirk {
    /// Returns how specific this quirk is, or `None` if the quirk doesn't match the UPS. The
    /// values order by specificity: a quirk with a model is more specific than a quirk with only
    /// a product ID.
    fn specificity(&self, identity: &DeviceIdentity) -> Option<(bool, bool)> {
        let matches = self.vendor_id == identity.vendor_id
            && self.product_id.is_none_or(|id| id == identity.product_id)
            && self
                .model
                .as_ref()
                .is_none_or(|model| *model == identity.model);

        matches.then_some((self.model.is_some(), self.product_id.is_some()))
    }
}

/// One correction that a quirk applies to a UPS's readings or commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fix", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fix {
    /// Multiplies a voltage by `factor`, for a UPS whose descriptor specifies the wrong scale.
    Scale { value: Voltage, factor: Factor },
    /// Treats a runtime of zero as missing, for a UPS that reports zero for a few seconds while
    /// it switches between mains and battery.
    ZeroRuntimeIsUnknown,
    /// Removes the shutdown and startup delays from the layout, for a UPS that accepts writes to
    /// them and then ignores them. With the fix, the outlet command fails as unsupported. Without
    /// it, the command succeeds and the UPS keeps its outlets on.
    NoOutletControl,
    /// Sends a startup delay of zero with the outlet command, for a UPS that restores its outlets
    /// when a startup delay above zero ends, even while it's on battery.
    ZeroStartupDelay,
}

impl Fix {
    /// Returns the value that this fix changes.
    pub(super) fn key(self) -> Key {
        match self {
            Self::Scale { value, .. } => value.key(),
            Self::ZeroRuntimeIsUnknown => Key::RunTimeToEmpty,
            Self::NoOutletControl => Key::DelayBeforeShutdown,
            Self::ZeroStartupDelay => Key::DelayBeforeStartup,
        }
    }
}

/// A voltage that a UPS reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Voltage {
    BatteryVoltage,
    InputVoltage,
    OutputVoltage,
    LowTransferVoltage,
    HighTransferVoltage,
}

impl Voltage {
    fn key(self) -> Key {
        match self {
            Self::BatteryVoltage => Key::BatteryVoltage,
            Self::InputVoltage => Key::InputVoltage,
            Self::OutputVoltage => Key::OutputVoltage,
            Self::LowTransferVoltage => Key::LowVoltageTransfer,
            Self::HighTransferVoltage => Key::HighVoltageTransfer,
        }
    }
}

/// A finite number above zero that a `scale` fix multiplies a reading by.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64")]
pub struct Factor(f64);

// A factor is never NaN, so equality is reflexive.
impl Eq for Factor {}

impl Factor {
    #[must_use]
    pub fn get(self) -> f64 {
        self.0
    }
}

#[derive(Debug, thiserror::Error, PartialEq)]
#[error("a factor must be a finite number above zero, but it is {0}")]
pub struct InvalidFactor(f64);

impl TryFrom<f64> for Factor {
    type Error = InvalidFactor;

    fn try_from(factor: f64) -> Result<Self, InvalidFactor> {
        if factor.is_finite() && factor > 0.0 {
            Ok(Self(factor))
        } else {
            Err(InvalidFactor(factor))
        }
    }
}

/// Returns the quirks that ship with brownout.
///
/// Each quirk has a test that reads recorded reports from the UPS it matches.
fn built_in() -> Vec<Quirk> {
    vec![
        // This entry matches every CyberPower UPS, because several models, such as the
        // CP1500PFCRM2U, restore their outlets when the startup delay ends, even while they're on
        // battery.
        Quirk {
            vendor_id: 0x0764,
            product_id: None,
            model: None,
            fixes: vec![Fix::ZeroStartupDelay],
        },
        // Goldenmate UPS-1500VA-10BKW01-UG. Other UPSes may share its generic product ID or its
        // generic model string, so the entry matches on both.
        Quirk {
            vendor_id: 0x06da,
            product_id: Some(0xffff),
            model: Some("Smart-Battery".to_owned()),
            fixes: vec![Fix::ZeroRuntimeIsUnknown, Fix::NoOutletControl],
        },
    ]
}

/// Returns the built-in quirks followed by `configured`, which are the `[[quirk]]` entries of the
/// config file. When two entries are equally specific, [`select`] uses only the later one, so a
/// configured entry replaces a built-in entry.
#[must_use]
pub fn table(configured: &[Quirk]) -> Vec<Quirk> {
    let mut table = built_in();
    table.extend_from_slice(configured);

    table
}

/// Returns the combined fixes of the entries that match the UPS. If two entries fix the same
/// value, the fix of the more specific entry applies. If several entries are equally specific,
/// only the last one applies.
#[must_use]
pub fn select(table: &[Quirk], identity: &DeviceIdentity) -> Vec<Fix> {
    // Collecting into a map keeps only the last of several equally specific entries.
    let by_specificity: BTreeMap<_, _> = table
        .iter()
        .filter_map(|quirk| Some((quirk.specificity(identity)?, quirk)))
        .collect();
    // The entries are sorted from least to most specific, so a fix from a more specific entry
    // replaces a fix for the same value from a less specific entry.
    let by_value: BTreeMap<Key, Fix> = by_specificity
        .into_values()
        .flat_map(|quirk| &quirk.fixes)
        .map(|fix| (fix.key(), *fix))
        .collect();

    by_value.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> DeviceIdentity {
        DeviceIdentity {
            vendor_id: 0x0764,
            product_id: 0x0501,
            model: "CP1500PFCLCD".to_owned(),
            serial: None,
        }
    }

    fn scale(factor: f64) -> Vec<Fix> {
        vec![Fix::Scale {
            value: Voltage::BatteryVoltage,
            factor: Factor::try_from(factor).unwrap(),
        }]
    }

    fn quirk(product_id: Option<u16>, model: Option<&str>, factor: f64) -> Quirk {
        Quirk {
            vendor_id: 0x0764,
            product_id,
            model: model.map(str::to_owned),
            fixes: scale(factor),
        }
    }

    #[test]
    fn a_vendor_entry_and_a_model_entry_that_fix_different_values_both_apply() {
        let model = quirk(None, Some("CP1500PFCLCD"), 1.5);

        let fixes = select(&table(&[model]), &identity());

        assert_eq!(fixes.len(), 2);
        assert!(fixes.contains(&Fix::ZeroStartupDelay));
        assert!(fixes.contains(&scale(1.5)[0]));
    }

    #[test]
    fn the_most_specific_fix_for_a_value_applies_wherever_it_is_in_the_table() {
        let vendor = quirk(None, None, 2.0);
        let product = quirk(Some(0x0501), None, 3.0);
        let model = quirk(Some(0x0501), Some("CP1500PFCLCD"), 4.0);

        for table in [
            [vendor.clone(), product.clone(), model.clone()],
            [model, product, vendor],
        ] {
            assert_eq!(select(&table, &identity()), scale(4.0));
        }
    }

    #[test]
    fn the_last_of_two_equally_specific_entries_applies() {
        let table = [
            quirk(Some(0x0501), None, 2.0),
            quirk(Some(0x0501), None, 3.0),
        ];

        assert_eq!(select(&table, &identity()), scale(3.0));
    }

    #[test]
    fn an_entry_for_another_vendor_product_or_model_is_skipped() {
        let other_vendor = Quirk {
            vendor_id: 0x051D,
            ..quirk(None, None, 2.0)
        };
        let table = [
            other_vendor,
            quirk(Some(0x0601), None, 3.0),
            quirk(Some(0x0501), Some("CP1000PFCLCD"), 4.0),
        ];

        assert_eq!(select(&table, &identity()), []);
    }

    #[test]
    fn a_quirk_with_two_fixes_for_one_value_is_invalid() {
        let fix = r#"{ fix = "scale", value = "battery_voltage", factor = 2 }"#;

        let error = toml::from_str::<Quirk>(&format!(
            "vendor_id = 0x0764
fixes = [{fix}, {fix}]"
        ))
        .unwrap_err();

        assert_eq!(error.message(), "a quirk has two fixes for one value");
    }

    #[test]
    fn an_entry_without_fixes_overrides_an_equally_specific_built_in_quirk() {
        let configured: Quirk = toml::from_str(
            r#"
            vendor_id = 0x06DA
            product_id = 0xFFFF
            model = "Smart-Battery"
            fixes = []
            "#,
        )
        .unwrap();
        let goldenmate = DeviceIdentity {
            vendor_id: 0x06da,
            product_id: 0xffff,
            model: "Smart-Battery".to_owned(),
            serial: None,
        };

        assert_ne!(select(&table(&[]), &goldenmate), []);
        assert_eq!(select(&table(&[configured]), &goldenmate), []);
    }

    #[test]
    fn a_fix_without_keys_parses_from_its_name() {
        let quirk: Quirk = toml::from_str(
            r#"
            vendor_id = 0x06DA
            fixes = [{ fix = "zero_runtime_is_unknown" }, { fix = "no_outlet_control" }]
            "#,
        )
        .unwrap();

        assert_eq!(
            quirk.fixes,
            [Fix::ZeroRuntimeIsUnknown, Fix::NoOutletControl]
        );
    }

    #[test]
    fn a_factor_is_a_finite_number_above_zero() {
        assert!(Factor::try_from(1.5).is_ok());
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(Factor::try_from(invalid).is_err());
        }
    }
}

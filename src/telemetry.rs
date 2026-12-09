//! Sets up logging and metrics.
//!
//! Logs go to journald when systemd runs brownout, and to stderr otherwise. brownout exports
//! metrics over OTLP/gRPC when an OTLP endpoint variable is set.

use std::os::unix::fs::MetadataExt;
use std::sync::{LazyLock, OnceLock};
use std::{env, fs, thread};

use opentelemetry::metrics::{Counter, Meter, UpDownCounter};
use opentelemetry::{KeyValue, global};
use opentelemetry_otlp::{MetricExporter, WithTonicConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use tokio::sync::watch;
use tonic::transport::ClientTlsConfig;
use tracing::level_filters::LevelFilter;
use tracing::warn;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::UpsKey;
use crate::model::{Load, Percent, PowerSource, Reading, UpsState, Volts};

/// The name of the meter that creates every brownout instrument.
const METER: &str = "brownout";

/// The provider that [`init_metrics`] started.
static PROVIDER: OnceLock<SdkMeterProvider> = OnceLock::new();

/// Starts logging. If systemd connected stderr to journald, brownout sends structured logs to
/// journald. Otherwise it prints text to stderr.
///
/// For some events, such as a failed export, the OpenTelemetry SDK logs fields without a message.
/// journald would store those events with an empty message, and `journalctl` would print each
/// one as an empty line. Under journald, brownout prints the SDK's events to stderr as text
/// instead, with their fields.
pub fn init_logging() {
    if stderr_is_journald()
        && let Ok(journald) = tracing_journald::layer()
    {
        let sdk_events = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .without_time()
            .with_filter(filter_fn(|metadata| is_sdk_target(metadata.target())));
        tracing_subscriber::registry()
            .with(journald.with_filter(filter_fn(|metadata| !is_sdk_target(metadata.target()))))
            .with(sdk_events)
            .with(LevelFilter::INFO)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .init();
    }
}

/// Returns whether `target` is the name of an OpenTelemetry crate. Each of those crates logs its
/// events with the crate's name as the target.
fn is_sdk_target(target: &str) -> bool {
    target.starts_with("opentelemetry")
}

/// Returns whether stderr is the stream that systemd connected to journald.
///
/// systemd sets `JOURNAL_STREAM` to that stream's device and inode numbers. A shell that a systemd
/// unit started inherits the variable, so the variable alone doesn't show where stderr goes.
fn stderr_is_journald() -> bool {
    let Ok(journal_stream) = env::var("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stderr) = fs::metadata("/dev/stderr") else {
        return false;
    };

    journal_stream == format!("{}:{}", stderr.dev(), stderr.ino())
}

/// Starts exporting metrics if `OTEL_EXPORTER_OTLP_ENDPOINT` or
/// `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` is set and not empty. The exporter reads those two
/// variables and the other standard `OTEL_EXPORTER_OTLP_*` variables itself. If neither endpoint
/// variable is set, brownout runs without an exporter and the instruments discard every
/// measurement.
///
/// If a variable is invalid, this function logs a warning and brownout runs without metrics,
/// because shutting the hosts down matters more than exporting metrics.
///
/// Call this before any other function in this module.
pub fn init_metrics() {
    let has_endpoint = [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    ]
    .iter()
    .any(|variable| env::var_os(variable).is_some_and(|value| !value.is_empty()));
    if !has_endpoint {
        return;
    }

    // Without this config, the exporter trusts no certificate authority and rejects every HTTPS
    // endpoint. An `http://` endpoint ignores it.
    let tls = ClientTlsConfig::new().with_native_roots();
    let exporter = match MetricExporter::builder()
        .with_tonic()
        .with_tls_config(tls)
        .build()
    {
        Ok(exporter) => exporter,
        Err(error) => {
            warn!(%error, "can't start the metrics exporter; brownout is running without metrics");
            return;
        }
    };
    // The SDK reads the service name from `OTEL_SERVICE_NAME`. If the variable is unset, brownout
    // sets the name to `brownout`.
    let mut resource = Resource::builder();
    if env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name("brownout");
    }
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource.build())
        .build();
    global::set_meter_provider(provider.clone());
    let _ = PROVIDER.set(provider);
}

/// Spawns a thread that sends the metrics collected since the last export. This function returns
/// immediately, so an unresponsive collector can't delay a power-off.
pub fn flush() {
    if let Some(provider) = PROVIDER.get() {
        thread::spawn(|| {
            if let Err(error) = provider.force_flush() {
                warn!(%error, "can't send the latest metrics");
            }
        });
    }
}

/// The instruments that count events.
#[derive(Debug)]
pub struct Counters {
    /// Failed reads of the UPS.
    pub driver_errors: Counter<u64>,
    /// Times the UPS responded again after one or more failed reads.
    pub driver_reconnects: Counter<u64>,
    /// MQTT messages that brownout couldn't queue for the broker.
    pub mqtt_queue_failures: Counter<u64>,
    /// Open `Watch` calls.
    pub grpc_clients: UpDownCounter<i64>,
}

/// Returns the counters. They record only if [`init_metrics`] started an exporter first.
#[must_use]
pub fn counters() -> &'static Counters {
    static COUNTERS: LazyLock<Counters> = LazyLock::new(|| {
        let meter = global::meter(METER);

        Counters {
            driver_errors: meter
                .u64_counter("brownout.driver.errors")
                .with_description("Failed reads of the UPS")
                .build(),
            driver_reconnects: meter
                .u64_counter("brownout.driver.reconnects")
                .with_description("Times the UPS responded again after one or more failed reads")
                .build(),
            mqtt_queue_failures: meter
                .u64_counter("brownout.mqtt.queue_failures")
                .with_description("MQTT messages that brownout couldn't queue for the broker")
                .build(),
            grpc_clients: meter
                .i64_up_down_counter("brownout.grpc.clients")
                .with_description("Open Watch calls")
                .build(),
        }
    });

    &COUNTERS
}

/// A gauge for one value of a snapshot.
struct Gauge {
    name: &'static str,
    unit: &'static str,
    description: &'static str,
    value: fn(&UpsState) -> Option<f64>,
}

const GAUGES: [Gauge; 7] = [
    Gauge {
        name: "brownout.ups.battery.charge",
        unit: "%",
        description: "Battery charge",
        value: |ups| ups.battery_charge.map(Percent::get),
    },
    Gauge {
        name: "brownout.ups.battery.voltage",
        unit: "V",
        description: "Battery voltage",
        value: |ups| ups.battery_voltage.map(Volts::get),
    },
    Gauge {
        name: "brownout.ups.runtime",
        unit: "s",
        description: "Estimated runtime on battery at the present load",
        value: |ups| ups.runtime.map(|runtime| runtime.as_secs_f64()),
    },
    Gauge {
        name: "brownout.ups.load",
        unit: "%",
        description: "Output load as a percentage of the rated capacity",
        value: |ups| ups.load.map(Load::get),
    },
    Gauge {
        name: "brownout.ups.input.voltage",
        unit: "V",
        description: "Input voltage",
        value: |ups| ups.input_voltage.map(Volts::get),
    },
    Gauge {
        name: "brownout.ups.output.voltage",
        unit: "V",
        description: "Output voltage",
        value: |ups| ups.output_voltage.map(Volts::get),
    },
    Gauge {
        name: "brownout.ups.on_battery",
        unit: "1",
        description: "1 while the UPS runs on battery, otherwise 0",
        value: |ups| {
            Some(f64::from(u8::from(
                ups.power_source == PowerSource::Battery,
            )))
        },
    },
];

/// Registers the gauges that report the latest reading of the UPS whose config key is `key`.
///
/// The real power gauge has a `source` attribute that says whether the UPS measured the value or
/// brownout estimated it. While the UPS is lost, only `brownout.ups.reachable` reports, and its
/// value is 0. The other gauges stop reporting because the last values are stale.
pub fn register_ups_gauges(meter: &Meter, key: &UpsKey, readings: &watch::Receiver<Reading>) {
    let attributes = [KeyValue::new("ups", key.to_string())];

    for gauge in GAUGES {
        let readings = readings.clone();
        let attributes = attributes.clone();
        meter
            .f64_observable_gauge(gauge.name)
            .with_unit(gauge.unit)
            .with_description(gauge.description)
            .with_callback(move |observer| {
                if let Reading::Live(snapshot) = &*readings.borrow()
                    && let Some(value) = (gauge.value)(&snapshot.state)
                {
                    observer.observe(value, &attributes);
                }
            })
            .build();
    }

    let power_readings = readings.clone();
    let power_attributes = attributes.clone();
    meter
        .f64_observable_gauge("brownout.ups.real_power")
        .with_unit("W")
        .with_description("Real power that the UPS delivers")
        .with_callback(move |observer| {
            if let Reading::Live(snapshot) = &*power_readings.borrow()
                && let Some(power) = snapshot.state.real_power
            {
                let source = power.source.as_str();
                let mut attributes = power_attributes.to_vec();
                attributes.push(KeyValue::new("source", source));
                observer.observe(power.watts.get(), &attributes);
            }
        })
        .build();

    let readings = readings.clone();
    meter
        .u64_observable_gauge("brownout.ups.reachable")
        .with_unit("1")
        .with_description("1 while brownout can read the UPS, otherwise 0")
        .with_callback(move |observer| {
            let reachable = matches!(&*readings.borrow(), Reading::Live(_));
            observer.observe(u64::from(reachable), &attributes);
        })
        .build();
}

/// Registers the UPS gauges with the meter provider that [`init_metrics`] started.
pub fn observe_ups(key: &UpsKey, readings: &watch::Receiver<Reading>) {
    register_ups_gauges(&global::meter(METER), key, readings);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::SystemTime;

    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, GaugeDataPoint, MetricData, ScopeMetrics,
    };

    use super::*;
    use crate::mqtt::testing;

    /// Registers the gauges for `reading`, and returns the value that each gauge exports.
    fn exported(reading: Reading) -> BTreeMap<String, f64> {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let (_sender, readings) = watch::channel(reading);
        register_ups_gauges(&provider.meter("test"), &testing::key(), &readings);

        provider.force_flush().unwrap();

        let mut values = BTreeMap::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for metric in resource.scope_metrics().flat_map(ScopeMetrics::metrics) {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "the test's integer values are 0 and 1"
                )]
                let value = match metric.data() {
                    AggregatedMetrics::F64(MetricData::Gauge(gauge)) => {
                        gauge.data_points().next().map(GaugeDataPoint::value)
                    }
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                        gauge.data_points().next().map(|point| point.value() as f64)
                    }
                    _ => None,
                };
                if let Some(value) = value {
                    values.insert(metric.name().to_owned(), value);
                }
            }
        }

        values
    }

    #[tokio::test]
    async fn the_gauges_report_the_latest_snapshot() {
        let values = exported(Reading::Live(testing::snapshot()));

        assert_eq!(values["brownout.ups.battery.charge"], 100.0);
        assert_eq!(values["brownout.ups.runtime"], 600.0);
        assert_eq!(values["brownout.ups.real_power"], 315.0);
        assert_eq!(values["brownout.ups.on_battery"], 0.0);
        assert_eq!(values["brownout.ups.reachable"], 1.0);
    }

    #[tokio::test]
    async fn only_the_reachable_gauge_reports_while_the_ups_is_lost() {
        let values = exported(Reading::Lost {
            since: SystemTime::UNIX_EPOCH,
            last: Some(testing::snapshot()),
        });

        assert_eq!(
            values,
            BTreeMap::from([("brownout.ups.reachable".to_owned(), 0.0)])
        );
    }
}

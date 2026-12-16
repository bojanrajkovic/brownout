//! Publishes a simulated UPS's state to a real MQTT broker.
//!
//! These tests need a broker that accepts anonymous clients. Set `MQTT_TEST_BROKER` to its URL,
//! such as `mqtt://127.0.0.1:1883`, and run them with `cargo test --test mqtt -- --ignored`. With
//! an `mqtts://` URL, the broker's certificate must chain to one of the system's root certificates.

#[path = "common/host.rs"]
mod host;

use std::sync::Arc;
use std::time::Duration;

use brownout::config::ServerConfig;
use brownout::mqtt::BrokerUrl;
use brownout::server::{self, Options};
use host::RecordingHost;
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Packet, PublishOptions, QoS, TlsConfiguration,
    Transport,
};
use rustls::crypto::aws_lc_rs;
use rustls::{ClientConfig, RootCertStore};
use serde_json::Value;

/// Returns the config key of the UPS on the server that `test` starts.
fn ups_key(test: &str) -> String {
    format!("{test}_{}", std::process::id())
}

/// Starts a server that publishes the on-mains scenario under topics that only this test uses,
/// and returns the URL of the broker and the two topic prefixes.
///
/// The server derives its MQTT client ID from the UPS's config key, and a broker disconnects a
/// client when another client connects with the same ID. `ups_key` gives each test a different
/// key, so a test's server doesn't disconnect another test's server or a real brownout server on
/// the same broker.
fn start_server(test: &str) -> (BrokerUrl, String, String) {
    let url = std::env::var("MQTT_TEST_BROKER").expect("set MQTT_TEST_BROKER to a broker's URL");
    let key = ups_key(test);
    let topic_prefix = format!("brownout-test/{}/{test}", std::process::id());
    let discovery_prefix = format!("{topic_prefix}/discovery");
    let config: ServerConfig = format!(
        r#"
        [ups.{key}]
        name = "Rack UPS"
        driver = "sim"
        scenario = "{}/tests/scenarios/on-mains.toml"

        [shutdown]
        on_battery_for = "1h"
        client_grace = "90s"
        outlet_off_after = "60s"

        [mqtt]
        url = "{url}"
        topic_prefix = "{topic_prefix}"
        discovery_prefix = "{discovery_prefix}"
        "#,
        env!("CARGO_MANIFEST_DIR")
    )
    .parse()
    .unwrap();
    let options = Options {
        poll_interval: Duration::from_millis(5),
        stop_after_power_off: true,
        socket: None,
    };
    tokio::spawn(server::run(config, options, RecordingHost::default()));

    (url.try_into().unwrap(), topic_prefix, discovery_prefix)
}

/// Connects a second client to the broker and subscribes it to every topic under `prefix`.
async fn subscribe(url: &BrokerUrl, test: &str, prefix: &str) -> (AsyncClient, EventLoop) {
    let id = format!("brownout-test-{}-{test}", std::process::id());
    let mut options = MqttOptions::new(id, (url.host.clone(), url.port));
    if url.tls {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        options.set_transport(Transport::Tls(TlsConfiguration::Rustls(Arc::new(config))));
    }
    let (client, event_loop) = AsyncClient::builder(options).capacity(16).build();
    client
        .subscribe(format!("{prefix}/#"), QoS::AtLeastOnce)
        .await
        .unwrap();

    (client, event_loop)
}

/// Reads messages until `wanted` returns a value, and returns that value. Panics if `wanted`
/// returns no value within ten seconds.
async fn next_matching<T>(
    event_loop: &mut EventLoop,
    mut wanted: impl FnMut(&str, &[u8]) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::Incoming(Packet::Publish(message)) = event_loop.poll().await.unwrap()
                && let Some(value) =
                    wanted(str::from_utf8(&message.topic).unwrap(), &message.payload)
            {
                return value;
            }
        }
    })
    .await
    .expect("the message didn't arrive")
}

#[tokio::test]
#[ignore = "needs an MQTT broker"]
async fn the_server_publishes_availability_discovery_and_state() {
    let (url, prefix, discovery_prefix) = start_server("publishes");
    let (_client, mut event_loop) = subscribe(&url, "publishes", &prefix).await;
    let key = ups_key("publishes");
    let mut available = false;
    let mut discovered = false;
    let mut state: Option<Value> = None;

    // The messages are retained, so the subscriber receives each one whenever it connects, in
    // an order that the broker chooses.
    let state = next_matching(&mut event_loop, |topic, payload| {
        if topic == format!("{prefix}/{key}/availability") {
            available = payload == b"online";
        } else if topic == format!("{discovery_prefix}/device/brownout_{key}/config") {
            let message: Value = serde_json::from_slice(payload).unwrap();
            discovered =
                message["components"]["status"]["state_topic"] == format!("{prefix}/{key}/state");
        } else if topic == format!("{prefix}/{key}/state") {
            state = Some(serde_json::from_slice(payload).unwrap());
        }

        state.clone().filter(|_| available && discovered)
    })
    .await;

    assert_eq!(state["status"], "online");
    assert_eq!(state["policy_state"], "online");
    assert_eq!(state["battery_charge"], 100.0);
}

#[tokio::test]
#[ignore = "needs an MQTT broker"]
async fn a_command_message_reaches_the_ups() {
    let (url, prefix, _) = start_server("command");
    let (client, mut event_loop) = subscribe(&url, "command", &prefix).await;
    let key = ups_key("command");
    let state_topic = format!("{prefix}/{key}/state");
    // The server subscribes to the command topic before it publishes the state, so the test waits
    // for the state before it sends a command.
    next_matching(&mut event_loop, |topic, _| {
        (topic == state_topic).then_some(())
    })
    .await;

    client
        .publish(
            format!("{prefix}/{key}/command"),
            "beeper_off",
            PublishOptions::at_least_once(),
        )
        .await
        .unwrap();

    next_matching(&mut event_loop, |topic, payload| {
        let state: Value = serde_json::from_slice(payload).ok()?;
        (topic == state_topic && state["beeper_enabled"] == false).then_some(())
    })
    .await;
}

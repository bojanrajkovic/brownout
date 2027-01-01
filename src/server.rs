//! Server mode reads the UPS, runs the shutdown policy, and carries out the policy's actions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

use thiserror::Error;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use crate::config::{DriverConfig, Grpc, Mqtt, ServerConfig, Shutdown, ShutdownOrder, UpsKey};
use crate::driver::hid::quirk::Quirk;
use crate::driver::hid::{self, hotplug, quirk};
use crate::driver::sim::{Scenario, SimDriver};
use crate::driver::thread::{self, Handle};
use crate::grpc::listen::{self, TlsReloader};
use crate::grpc::service::{Channels, ClientEvent, UpsService};
use crate::model::{Capabilities, DeviceIdentity};
use crate::mqtt;
use crate::policy::{
    Action, ClientId, Event, Group, Machine, MissingReading, ShutdownPolicy, State, Trigger,
};
use crate::shutdown::{Host, KillPowerFlag, StartedShutdown};
use crate::telemetry;

/// The longest time between two checks of the policy's timers.
const MAX_TICK: Duration = Duration::from_secs(1);

/// Settings for [`run`] that don't come from the config file.
#[derive(Debug, Clone)]
pub struct Options {
    /// How often the driver reads the UPS.
    pub poll_interval: Duration,
    /// Whether [`run`] returns after the policy powers the host off. A dry run sets this, because
    /// the host stays up and `run` would otherwise loop forever.
    pub stop_after_power_off: bool,
    /// Where the server creates the local socket for the CLI. If this is `None`, the server runs
    /// without a socket.
    pub socket: Option<PathBuf>,
}

/// Why server mode stopped.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("can't read the scenario file {}", path.display())]
    ReadScenario { path: PathBuf, source: io::Error },
    #[error("the scenario file {} is invalid", path.display())]
    ParseScenario {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("another brownout server is using the local socket {}", path.display())]
    SocketInUse { path: PathBuf },
    #[error("can't start the network listener")]
    Listen(#[from] listen::ListenError),
    #[error("can't listen for SIGHUP")]
    Signal(#[source] io::Error),
    #[error("can't start the MQTT task")]
    Mqtt(#[from] mqtt::task::MqttError),
    #[error("can't start the driver thread")]
    StartThread(#[source] io::Error),
    #[error(transparent)]
    MissingReading(#[from] MissingReading),
    #[error("the driver thread stopped")]
    DriverStopped,
}

/// Runs server mode. If `options.stop_after_power_off` is set, it returns `Ok` after the policy
/// powers the host off.
///
/// # Errors
///
/// Returns [`ServerError`] if the driver can't start or stops, or if the UPS doesn't report a
/// reading that a configured trigger needs.
pub async fn run(
    config: ServerConfig,
    options: Options,
    mut host: impl Host,
) -> Result<(), ServerError> {
    let Shutdown {
        policy,
        outlet_off_after,
        order: shutdown_order,
    } = config.shutdown;
    let Handle {
        mut readings,
        commands,
        capabilities,
    } = start_driver(&config.ups.driver, &config.quirks, options.poll_interval)?;

    telemetry::observe_ups(&config.ups_key, &readings);

    let mut machine = start_machine(policy.clone(), &shutdown_order, host.started_shutdown());
    let mut tick = tokio::time::interval(options.poll_interval.min(MAX_TICK));
    let mut identity = None;

    let (policy_state, policy_states) = watch::channel((machine.state(), None));
    let (client_events, mut clients) = mpsc::unbounded_channel();
    // Maps each connected client to the sender that orders it to shut down.
    let mut orders = BTreeMap::new();
    let channels = Channels {
        readings: readings.clone(),
        policy: policy_states,
        commands,
        clients: client_events,
    };
    if let Some(mqtt) = &config.mqtt {
        start_mqtt(mqtt, &config.ups_key, &config.ups.name, &channels)?;
    }
    let service = UpsService::new(channels);
    start_network(config.grpc.as_ref(), &service)?;
    if let Some(path) = &options.socket {
        start_local_socket(path, service)?;
    }

    loop {
        let event = tokio::select! {
            changed = readings.changed() => {
                changed.map_err(|_| ServerError::DriverStopped)?;
                let reading = readings.borrow_and_update().clone();
                // A `Lost` reading can be the first reading with a snapshot, because the channel
                // stores only the latest reading.
                if let Some(snapshot) = reading.snapshot()
                    && identity.is_none()
                {
                    info!(ups = %snapshot.identity, "reading the UPS");
                    identity = Some(snapshot.identity.clone());
                    check_ups(&policy, capabilities.get(), &snapshot.identity, machine.state())?;
                }
                Event::Reading(Box::new(reading))
            }
            // The service holds a sender for as long as the server runs, so `recv` never returns
            // `None`.
            Some(client) = clients.recv() => match client {
                ClientEvent::Joined { id, dns_names, order } => {
                    orders.insert(id, order);
                    client_joined(id, &dns_names, &shutdown_order)
                }
                ClientEvent::Left(id) => {
                    info!(client = ?id, "a client disconnected");
                    orders.remove(&id);
                    Event::ClientLeft(id)
                }
            },
            _ = tick.tick() => Event::Tick,
        };

        for action in machine.handle(event, Instant::now()) {
            match action {
                Action::StateChanged { state, trigger } => {
                    info!(?state, ?trigger, "the policy changed state");
                    let started_by = policy_state.borrow().1;
                    policy_state
                        .send_replace((state, shutdown_trigger(state, trigger, started_by)));
                }
                Action::WriteKillPowerFlag(group) => write_kill_power_flag(
                    &mut host,
                    outlet_off_after,
                    identity.as_ref(),
                    capabilities.get(),
                    shutdown_order.name(group),
                    shutdown_order.names(machine.ordered_early()),
                    &config.quirks,
                ),
                Action::OrderShutdown(client) => {
                    info!(?client, "ordering a client to shut down");
                    if let Some(order) = orders.remove(&client) {
                        // The client may have disconnected since it joined.
                        let _ = order.send(());
                    }
                }
                Action::ClientTimedOut(client) => {
                    warn!(
                        ?client,
                        "a client was still connected when `client_grace` ran out"
                    );
                }
                Action::PowerOffSelf => {
                    // The exporter sends metrics on a timer, and the host may be off before the
                    // next export.
                    telemetry::flush();
                    host.power_off();
                    if options.stop_after_power_off {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Builds the policy's state machine. If an earlier process started a shutdown, the machine
/// continues it from the group that the shutdown had reached.
fn start_machine(
    policy: ShutdownPolicy,
    order: &ShutdownOrder,
    started: Option<StartedShutdown>,
) -> Machine {
    let Some(started) = started else {
        return Machine::new(policy);
    };
    let (group, ordered_early) = match &started {
        StartedShutdown::InGroup {
            group,
            ordered_early,
        } => (
            // If the config no longer has the group, the shutdown starts again from the first
            // group.
            order.find(group).unwrap_or_default(),
            ordered_early.as_slice(),
        ),
        StartedShutdown::AfterLastGroup => (order.after_last_group(), [].as_slice()),
        StartedShutdown::Unknown => (Group::default(), [].as_slice()),
    };
    let ordered_early: Vec<Group> = ordered_early
        .iter()
        .filter_map(|name| order.find(name))
        .collect();
    warn!(
        ?started,
        group = order.name(group),
        "resuming the shutdown that an earlier brownout process started"
    );

    Machine::resume_shutdown(policy, group, ordered_early, Instant::now())
}

/// Finds the shutdown group of a client that asked for shutdown orders.
fn client_joined(client: ClientId, dns_names: &[String], order: &ShutdownOrder) -> Event {
    let group = order.group_of(dns_names);
    info!(
        ?client,
        ?dns_names,
        group = group.and_then(|group| order.name(group)),
        "a client asked for shutdown orders"
    );

    Event::ClientJoined { client, group }
}

/// Starts the task that publishes the UPS's state to the broker in `mqtt`.
fn start_mqtt(
    mqtt: &Mqtt,
    key: &UpsKey,
    name: &str,
    channels: &Channels,
) -> Result<(), ServerError> {
    let channels = mqtt::task::Channels {
        readings: channels.readings.clone(),
        policy: channels.policy.clone(),
        commands: channels.commands.clone(),
    };
    mqtt::task::start(mqtt, key, name, channels)?;

    Ok(())
}

/// Starts the network listener if the config has a `[grpc]` table, and starts the task that
/// handles SIGHUP.
fn start_network(grpc: Option<&Grpc>, service: &UpsService) -> Result<(), ServerError> {
    // `signal` installs the handler before the listener accepts connections, so a SIGHUP can't
    // terminate a server that has connected clients.
    let hangups = signal(SignalKind::hangup()).map_err(ServerError::Signal)?;
    let reloader = grpc
        .map(|grpc| start_network_listener(grpc, service))
        .transpose()?;
    tokio::spawn(reload_on_hangup(hangups, reloader));

    Ok(())
}

/// Binds the address in `grpc` and serves `service` on it over mTLS. Returns the handle that
/// reloads the listener's TLS files.
fn start_network_listener(grpc: &Grpc, service: &UpsService) -> Result<TlsReloader, ServerError> {
    let (listener, reloader) = listen::bind_network(grpc)?;
    let service = service.for_network(grpc.clients.clone());
    info!(address = %grpc.listen, "serving clients over mTLS");
    tokio::spawn(async move {
        if let Err(error) = listen::serve_network(listener, service).await {
            error!(%error, "the network listener stopped");
        }
    });

    Ok(reloader)
}

/// Reloads the network listener's TLS files each time the process receives SIGHUP.
///
/// The task also runs without a network listener, because an unhandled SIGHUP terminates the
/// process.
async fn reload_on_hangup(mut hangups: Signal, reloader: Option<TlsReloader>) {
    while hangups.recv().await.is_some() {
        let Some(reloader) = &reloader else {
            info!(
                "received SIGHUP, but the config has no `[grpc]` table, so there are no TLS files to reload"
            );
            continue;
        };
        match reloader.reload() {
            Ok(()) => info!("reloaded the gRPC TLS files"),
            Err(error) => error!(
                error = &error as &dyn std::error::Error,
                "can't reload the gRPC TLS files, so new connections use the TLS settings from the last successful read"
            ),
        }
    }
}

/// Returns the trigger to publish with `state`: the one that started the shutdown, for as long
/// as the shutdown lasts.
///
/// `PoweringOff` follows `ShuttingDown` at once when no client is connected, and a `Watch` caller
/// sees only the latest state. Keeping the trigger lets that caller still learn why the host shut
/// down.
fn shutdown_trigger(
    state: State,
    trigger: Option<Trigger>,
    started_by: Option<Trigger>,
) -> Option<Trigger> {
    match state {
        State::ShuttingDown | State::PoweringOff => trigger.or(started_by),
        State::Online | State::OnBattery => None,
    }
}

/// Starts the gRPC server on the local socket at `path`.
///
/// A socket that can't be created is only logged, because the server protects the host without
/// it. A socket that another server is using is an error, because two servers must not run.
fn start_local_socket(path: &Path, service: UpsService) -> Result<(), ServerError> {
    match listen::bind_local(path) {
        Ok(listener) => {
            tokio::spawn(async move {
                if let Err(error) = listen::serve_local(listener, service).await {
                    error!(%error, "the gRPC server on the local socket stopped");
                }
            });
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => Err(ServerError::SocketInUse {
            path: path.to_owned(),
        }),
        Err(error) => {
            error!(
                path = %path.display(),
                %error,
                "can't create the local socket, so the CLI can't reach this server"
            );
            Ok(())
        }
    }
}

/// Writes the kill-power flag for the UPS that the server reads.
fn write_kill_power_flag(
    host: &mut impl Host,
    outlet_off_after: Duration,
    identity: Option<&DeviceIdentity>,
    capabilities: Option<&Capabilities>,
    group: Option<&str>,
    ordered_early: Vec<String>,
    quirks: &[Quirk],
) {
    let Some(identity) = identity else {
        // A resumed shutdown can reach another group before the first reading. The flag from the
        // earlier process then stays in place.
        error!("no reading has identified the UPS, so brownout can't write the kill-power flag");
        return;
    };

    info!(group, "the shutdown reached a group");
    host.write_kill_power_flag(&KillPowerFlag {
        outlet_off_after,
        identity: identity.clone(),
        // The driver thread sets the capabilities before it publishes a snapshot, so they're
        // missing only if no reading has identified the UPS.
        can_cut_outlets: capabilities.is_none_or(|capabilities| capabilities.can_cut_outlets),
        group: group.map(str::to_owned),
        ordered_early,
        quirks: quirks.to_vec(),
    });
}

/// Checks the UPS when the server first reads it. It logs a warning if the UPS can't cut its
/// outlets, and returns an error if the UPS doesn't report a reading that a configured trigger
/// needs. Once a shutdown has started, it logs a missing reading and returns `Ok`, because the
/// host must still power off.
fn check_ups(
    policy: &ShutdownPolicy,
    capabilities: Option<&Capabilities>,
    ups: &DeviceIdentity,
    state: State,
) -> Result<(), MissingReading> {
    // The driver thread sets the capabilities before it publishes a snapshot.
    let Some(&capabilities) = capabilities else {
        error!(%ups, "the UPS's capabilities are unknown, so brownout skipped its startup checks");
        return Ok(());
    };
    if !capabilities.can_cut_outlets {
        warn!(
            %ups,
            "the UPS can't cut power to its outlets, so after a shutdown it keeps powering the \
             hosts until mains returns or its battery runs out"
        );
    }

    match (policy.check_readings(capabilities), state) {
        (Err(error), State::ShuttingDown | State::PoweringOff) => {
            error!(%error, "continuing the shutdown");
            Ok(())
        }
        (result, _) => result,
    }
}

fn start_driver(
    driver: &DriverConfig,
    quirks: &[Quirk],
    poll_interval: Duration,
) -> Result<Handle, ServerError> {
    match driver {
        DriverConfig::Hid => {
            let quirks = quirk::table(quirks);
            let open = move || hid::usb::find()?.into_driver(&quirks);
            // brownout listens for udev events before the driver thread first opens the UPS. In the
            // opposite order, brownout would miss an event that arrived between the two steps.
            let events = hotplug::listen();
            let handle = thread::spawn(open, poll_interval).map_err(ServerError::StartThread)?;
            hotplug::start(events, handle.commands.clone());

            Ok(handle)
        }
        DriverConfig::Sim { scenario: path } => {
            let text = fs::read_to_string(path).map_err(|source| ServerError::ReadScenario {
                path: path.clone(),
                source,
            })?;
            let scenario: Scenario = text.parse().map_err(|source| ServerError::ParseScenario {
                path: path.clone(),
                source: Box::new(source),
            })?;
            // Every driver that the thread opens measures time from `start`, so a reopened driver
            // continues the scenario instead of restarting it.
            let start = Instant::now();
            let open = move || Ok(SimDriver::new(scenario.clone(), move || start.elapsed()));

            thread::spawn(open, poll_interval).map_err(ServerError::StartThread)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shutdown_trigger_stays_published_while_the_host_powers_off() {
        let started_by = Some(Trigger::RuntimeBelow);

        assert_eq!(
            shutdown_trigger(State::ShuttingDown, started_by, None),
            started_by
        );
        assert_eq!(
            shutdown_trigger(State::PoweringOff, None, started_by),
            started_by
        );
    }

    /// Resumes a shutdown that reaches the `lab` group before the `databases` group. Returns whether
    /// a client in `databases` receives its order as soon as it reconnects.
    fn resumed_shutdown_orders_databases(started: StartedShutdown) -> bool {
        let shutdown: Shutdown = toml::from_str(
            r#"
            on_battery_for = "2m"
            client_grace = "90s"
            outlet_off_after = "60s"
            order = ["lab", "databases"]

            [groups.lab]
            clients = ["lab.example.internal"]

            [groups.databases]
            clients = ["db.example.internal"]
            "#,
        )
        .unwrap();
        let mut machine = start_machine(shutdown.policy, &shutdown.order, Some(started));
        let client = ClientId(1);
        let joined = client_joined(client, &["db.example.internal".to_owned()], &shutdown.order);

        machine.handle(joined, Instant::now()) == [Action::OrderShutdown(client)]
    }

    fn in_group(group: &str, ordered_early: &[&str]) -> StartedShutdown {
        StartedShutdown::InGroup {
            group: group.to_owned(),
            ordered_early: ordered_early.iter().map(|&name| name.to_owned()).collect(),
        }
    }

    #[test]
    fn a_resumed_shutdown_continues_from_the_group_it_had_reached() {
        assert!(!resumed_shutdown_orders_databases(in_group("lab", &[])));
        assert!(resumed_shutdown_orders_databases(in_group(
            "databases",
            &[]
        )));
        // `databases` shut down early, so its clients don't wait for `lab`.
        assert!(resumed_shutdown_orders_databases(in_group(
            "lab",
            &["databases"]
        )));
        assert!(resumed_shutdown_orders_databases(
            StartedShutdown::AfterLastGroup
        ));
    }

    #[test]
    fn a_resumed_shutdown_starts_from_the_first_group_if_the_flag_is_damaged_or_the_group_was_removed()
     {
        assert!(!resumed_shutdown_orders_databases(StartedShutdown::Unknown));
        assert!(!resumed_shutdown_orders_databases(in_group("removed", &[])));
    }

    /// A host that records each kill-power flag that the server writes.
    #[derive(Default)]
    struct FlagHost(Vec<KillPowerFlag>);

    impl Host for FlagHost {
        fn started_shutdown(&self) -> Option<StartedShutdown> {
            None
        }

        fn write_kill_power_flag(&mut self, flag: &KillPowerFlag) {
            self.0.push(flag.clone());
        }

        fn power_off(&mut self) {}
    }

    #[test]
    fn the_flag_records_a_ups_that_cannot_cut_its_outlets() {
        let mut host = FlagHost::default();
        let identity = DeviceIdentity {
            vendor_id: 0x06DA,
            product_id: 0xFFFF,
            model: "Smart-Battery".to_owned(),
            serial: None,
        };
        let capabilities = Capabilities {
            can_cut_outlets: false,
            reports_runtime: true,
        };
        let quirks = [Quirk {
            vendor_id: 0x06DA,
            product_id: None,
            model: None,
            fixes: vec![quirk::Fix::NoOutletControl],
        }];

        write_kill_power_flag(
            &mut host,
            Duration::from_mins(1),
            Some(&identity),
            Some(&capabilities),
            Some("databases"),
            vec!["lab".to_owned()],
            &quirks,
        );

        assert_eq!(
            host.0,
            [KillPowerFlag {
                outlet_off_after: Duration::from_mins(1),
                identity,
                can_cut_outlets: false,
                group: Some("databases".to_owned()),
                ordered_early: vec!["lab".to_owned()],
                quirks: quirks.to_vec(),
            }]
        );
    }

    #[test]
    fn a_state_before_the_shutdown_has_no_trigger() {
        assert_eq!(
            shutdown_trigger(State::Online, None, Some(Trigger::RuntimeBelow)),
            None
        );
    }
}

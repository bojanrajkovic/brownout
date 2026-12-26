//! Streams readings and policy events to callers, and passes commands to the driver thread.

use std::future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;

use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use tracing::debug;
use x509_parser::extensions::GeneralName;

use super::convert::policy_event;
use super::permissions::{PermissionMap, Permissions};
use super::proto::watch_event::Event;
use super::proto::{
    RunCommandRequest, RunCommandResponse, ShutdownOrder, WatchEvent, WatchRequest, ups_server,
};
use crate::driver::thread;
use crate::model::{Command, Reading};
use crate::policy::{ClientId, State, Trigger};
use crate::telemetry;

/// How many events a `Watch` stream buffers for a caller that reads slowly.
const STREAM_BUFFER: usize = 16;

/// An event that the service sends to the server about a client that asked for shutdown orders.
#[derive(Debug)]
pub enum ClientEvent {
    /// A client connected. The server sends on `order` when the client must shut down.
    Joined {
        id: ClientId,
        /// The DNS names in the client's certificate.
        dns_names: Vec<String>,
        order: oneshot::Sender<()>,
    },
    /// The client's stream closed.
    Left(ClientId),
}

/// The channels that connect the service to the server and the driver thread.
#[derive(Debug, Clone)]
pub struct Channels {
    pub readings: watch::Receiver<Reading>,
    /// The policy's state, and the trigger that started the shutdown if one has started.
    pub policy: watch::Receiver<(State, Option<Trigger>)>,
    pub commands: std_mpsc::Sender<thread::Request>,
    pub clients: mpsc::UnboundedSender<ClientEvent>,
}

/// The way the service determines a caller's permissions.
#[derive(Debug, Clone)]
enum Access {
    /// Callers connect through the local socket, and all have [`Permissions::LOCAL`].
    Local,
    /// Callers connect over mTLS, and the map lists the permissions for each DNS name in a
    /// certificate.
    Network(Arc<PermissionMap>),
}

/// The implementation of the `brownout.v1.Ups` service.
#[derive(Debug, Clone)]
pub struct UpsService {
    channels: Channels,
    access: Access,
    next_client: Arc<AtomicU64>,
}

impl UpsService {
    /// Builds the service for callers on the local socket.
    #[must_use]
    pub fn new(channels: Channels) -> Self {
        Self {
            channels,
            access: Access::Local,
            next_client: Arc::default(),
        }
    }

    /// Returns a copy of the service for callers that connect over mTLS. The copy shares the
    /// original's client ID counter, so an ID identifies one client across both listeners.
    #[must_use]
    pub fn for_network(&self, clients: PermissionMap) -> Self {
        Self {
            access: Access::Network(Arc::new(clients)),
            ..self.clone()
        }
    }

    /// Returns the caller's permissions.
    fn granted<T>(&self, request: &Request<T>) -> Permissions {
        match &self.access {
            Access::Local => Permissions::LOCAL,
            Access::Network(clients) => {
                let names = caller_names(request);
                let granted = clients.granted_to(names.iter().map(String::as_str));
                if granted.is_empty() {
                    debug!(
                        ?names,
                        "the names in the caller's certificate aren't in `[grpc.clients]`"
                    );
                }

                granted
            }
        }
    }
}

/// Returns the DNS names in the caller's certificate. Returns an empty list for a caller on
/// the local socket.
fn caller_names<T>(request: &Request<T>) -> Vec<String> {
    // The first certificate is the caller's own. The rest are its CA chain.
    let certificates = request.peer_certs();
    certificates
        .as_deref()
        .and_then(|certificates| certificates.first())
        .map_or_else(Vec::new, |certificate| dns_names(certificate))
}

/// Returns the DNS names in a certificate's subject alternative name extension. Returns an empty
/// list if it can't parse the certificate, and the server then denies every call from that caller.
fn dns_names(certificate: &[u8]) -> Vec<String> {
    let Ok((_, certificate)) = x509_parser::parse_x509_certificate(certificate) else {
        return Vec::new();
    };
    let Ok(Some(names)) = certificate.subject_alternative_name() else {
        return Vec::new();
    };

    names
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some((*name).to_owned()),
            _ => None,
        })
        .collect()
}

fn check(granted: Permissions, required: Permissions) -> Result<(), Status> {
    granted
        .check(required)
        .map_err(|denied| Status::permission_denied(denied.to_string()))
}

#[tonic::async_trait]
impl ups_server::Ups for UpsService {
    type WatchStream = ReceiverStream<Result<WatchEvent, Status>>;

    async fn watch(
        &self,
        request: Request<WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let receive_shutdown_orders = request.get_ref().receive_shutdown_orders;
        let required = if receive_shutdown_orders {
            Permissions::READ | Permissions::SHUTDOWN
        } else {
            Permissions::READ
        };
        check(self.granted(&request), required)?;

        let client = receive_shutdown_orders.then(|| {
            let id = ClientId(self.next_client.fetch_add(1, Ordering::Relaxed));
            (id, caller_names(&request))
        });
        let (events, stream) = mpsc::channel(STREAM_BUFFER);
        tokio::spawn(stream_events(self.channels.clone(), client, events));

        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn run_command(
        &self,
        request: Request<RunCommandRequest>,
    ) -> Result<Response<RunCommandResponse>, Status> {
        check(self.granted(&request), Permissions::COMMAND)?;
        let command = Command::try_from(request.into_inner())
            .map_err(|error| Status::invalid_argument(error.to_string()))?;

        let (reply, result) = oneshot::channel();
        let driver_stopped = || Status::unavailable("the driver thread stopped");
        self.channels
            .commands
            .send(thread::Request::Command { command, reply })
            .map_err(|_| driver_stopped())?;

        match result.await {
            Ok(Ok(())) => Ok(Response::new(RunCommandResponse {})),
            Ok(Err(error)) => Err(Status::unavailable(error.to_string())),
            Err(_) => Err(driver_stopped()),
        }
    }
}

/// Sends events to one `Watch` caller until the caller disconnects.
///
/// The first events are the current reading and then the current policy state. If `client` is
/// set, the caller asked for shutdown orders. The function then sends the server a `ClientEvent`
/// when the caller joins and when it leaves, and forwards the server's shutdown order to the
/// caller.
async fn stream_events(
    channels: Channels,
    client: Option<(ClientId, Vec<String>)>,
    events: mpsc::Sender<Result<WatchEvent, Status>>,
) {
    let Channels {
        mut readings,
        mut policy,
        clients,
        ..
    } = channels;

    telemetry::counters().grpc_clients.add(1, &[]);

    let mut order = None;
    let mut joined = None;
    if let Some((id, dns_names)) = client {
        joined = Some(id);
        let (send_order, receive_order) = oneshot::channel();
        order = Some(receive_order);
        // The send fails only if the server has stopped, and then the caller's stream ends too.
        let _ = clients.send(ClientEvent::Joined {
            id,
            dns_names,
            order: send_order,
        });
    }

    let current_reading = Event::from(&*readings.borrow_and_update());
    let (state, trigger) = *policy.borrow_and_update();
    let current_policy = Event::Policy(policy_event(state, trigger));
    let mut open = send(&events, current_reading).await && send(&events, current_policy).await;

    while open {
        open = tokio::select! {
            // The branches run in this order, so a shutdown order never waits behind readings.
            biased;
            () = events.closed() => false,
            ordered = async {
                match order.as_mut() {
                    Some(order) => order.await,
                    None => future::pending().await,
                }
            } => {
                // Polling a oneshot receiver after it completes panics.
                order = None;
                ordered.is_err() || send(&events, Event::Shutdown(ShutdownOrder {})).await
            }
            changed = policy.changed() => {
                let (state, trigger) = *policy.borrow_and_update();
                changed.is_ok() && send(&events, Event::Policy(policy_event(state, trigger))).await
            }
            changed = readings.changed() => {
                // A full buffer means the caller reads slowly. The stream skips this reading
                // instead of waiting, so that it can still pass on a shutdown order.
                let event = Event::from(&*readings.borrow_and_update());
                changed.is_ok()
                    && !matches!(
                        events.try_send(Ok(WatchEvent { event: Some(event) })),
                        Err(mpsc::error::TrySendError::Closed(_))
                    )
            }
        };
    }

    telemetry::counters().grpc_clients.add(-1, &[]);
    if let Some(id) = joined {
        let _ = clients.send(ClientEvent::Left(id));
    }
}

/// Sends one event to the caller, and waits for room in the buffer. Returns `false` if the
/// caller has disconnected.
async fn send(events: &mpsc::Sender<Result<WatchEvent, Status>>, event: Event) -> bool {
    events
        .send(Ok(WatchEvent { event: Some(event) }))
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    struct Fixture {
        events: mpsc::Receiver<Result<WatchEvent, Status>>,
        clients: mpsc::UnboundedReceiver<ClientEvent>,
        policy: watch::Sender<(State, Option<Trigger>)>,
        readings: watch::Sender<Reading>,
    }

    impl Fixture {
        /// Starts a stream for a caller, which asks for shutdown orders if `client` is set.
        fn start(client: Option<ClientId>) -> Self {
            let (readings_tx, readings) = watch::channel(Reading::Lost {
                since: SystemTime::UNIX_EPOCH,
                last: None,
            });
            let (policy_tx, policy) = watch::channel((State::Online, None));
            let (commands, _) = std_mpsc::channel();
            let (clients_tx, clients) = mpsc::unbounded_channel();
            let (events_tx, events) = mpsc::channel(STREAM_BUFFER);
            let channels = Channels {
                readings,
                policy,
                commands,
                clients: clients_tx,
            };
            let client = client.map(|id| (id, vec!["client.test".to_owned()]));
            tokio::spawn(stream_events(channels, client, events_tx));

            Self {
                events,
                clients,
                policy: policy_tx,
                readings: readings_tx,
            }
        }

        async fn next_event(&mut self) -> Event {
            tokio::time::timeout(Duration::from_secs(5), self.events.recv())
                .await
                .expect("timed out waiting for a stream event")
                .expect("the stream ended")
                .unwrap()
                .event
                .unwrap()
        }

        async fn next_client_event(&mut self) -> ClientEvent {
            tokio::time::timeout(Duration::from_secs(5), self.clients.recv())
                .await
                .expect("timed out waiting for a client event")
                .expect("the service dropped the client channel")
        }
    }

    #[tokio::test]
    async fn a_stream_starts_with_the_current_reading_and_then_the_policy_state() {
        let mut fixture = Fixture::start(None);

        assert!(matches!(fixture.next_event().await, Event::Lost(_)));
        assert!(matches!(fixture.next_event().await, Event::Policy(_)));
    }

    #[tokio::test]
    async fn a_shutdown_order_reaches_a_caller_whose_buffer_is_full_of_readings() {
        let mut fixture = Fixture::start(Some(ClientId(7)));
        let ClientEvent::Joined { order, .. } = fixture.next_client_event().await else {
            panic!("the first client event wasn't a join");
        };
        for second in 0..(STREAM_BUFFER as u64 * 2) {
            fixture
                .readings
                .send(Reading::Lost {
                    since: SystemTime::UNIX_EPOCH + Duration::from_secs(second),
                    last: None,
                })
                .unwrap();
            tokio::task::yield_now().await;
        }

        order.send(()).unwrap();
        let mut events = Vec::new();
        while !matches!(events.last(), Some(Event::Shutdown(_))) {
            events.push(fixture.next_event().await);
        }

        // The order arrived although the caller read nothing while the readings came in.
        assert!(events.len() <= STREAM_BUFFER + 1, "{}", events.len());
    }

    #[tokio::test]
    async fn a_stream_sends_each_policy_state_change() {
        let mut fixture = Fixture::start(None);
        fixture.next_event().await;
        fixture.next_event().await;

        fixture
            .policy
            .send((State::ShuttingDown, Some(Trigger::OnBatteryFor)))
            .unwrap();

        assert_eq!(
            fixture.next_event().await,
            Event::Policy(policy_event(
                State::ShuttingDown,
                Some(Trigger::OnBatteryFor)
            ))
        );
    }

    #[tokio::test]
    async fn a_client_that_asks_for_orders_joins_receives_the_order_and_leaves() {
        let mut fixture = Fixture::start(Some(ClientId(7)));
        fixture.next_event().await;
        fixture.next_event().await;

        let ClientEvent::Joined { id, order, .. } = fixture.next_client_event().await else {
            panic!("the first client event wasn't a join");
        };
        assert_eq!(id, ClientId(7));

        order.send(()).unwrap();
        assert_eq!(
            fixture.next_event().await,
            Event::Shutdown(ShutdownOrder {})
        );

        fixture.events.close();
        assert!(matches!(
            fixture.next_client_event().await,
            ClientEvent::Left(ClientId(7))
        ));
    }

    #[tokio::test]
    async fn a_caller_that_does_not_ask_for_orders_never_joins() {
        let mut fixture = Fixture::start(None);
        fixture.next_event().await;

        fixture.events.close();

        // The stream task drops its sender when it ends, without sending a client event.
        assert!(fixture.clients.recv().await.is_none());
    }
}

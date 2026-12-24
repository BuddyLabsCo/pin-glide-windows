use std::{
    sync::{Arc, Mutex, OnceLock, atomic::AtomicBool},
    time::Duration,
};

use pin_glide_wss::Receipt;
use serde::Deserialize;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::{Service, SubscriptionError, websocket::Socket};
use crate::{
    DeliveryStatus,
    delivery::{Arrival, usable_correlation},
    process::{Commands, LockedDelivery},
    registration::{CredentialRejection, ReceiverCredential, pending_add::AddSenderAttempt},
    settings::ExtractionSettings,
};

mod processing;
mod reconciliation;
mod reconnect;
#[cfg(test)]
mod tests;
mod transport;
use processing::DeliveryRegistration;
pub use processing::OriginalTarget;
pub use reconnect::{ConnectionLoop, Connectivity, ConnectivityEvents, ConnectivitySource};
use transport::Transport;

const WRITE_LIMIT: Duration = Duration::from_secs(5);
const HEARTBEAT_LIMIT: Duration = Duration::from_secs(20);
const MAX_PENDING_DELIVERIES: usize = 32;
const MAX_HELD_DELIVERIES: usize = 32;

#[derive(Debug)]
pub struct ConnectionLoss {
    pub status: DeliveryStatus,
    pub resume_failed: bool,
}

pub(super) struct IncomingDelivery {
    text: Utf8Bytes,
    arrival: Arrival,
    hold_capacity: Option<OwnedSemaphorePermit>,
    pending_add: Option<Arc<AddSenderAttempt>>,
    extraction: Option<ExtractionSettings>,
    locked: Option<LockedDelivery>,
}

pub struct QueuedDelivery {
    incoming: IncomingDelivery,
    _capacity: OwnedSemaphorePermit,
}

impl QueuedDelivery {
    fn text(&self) -> &str {
        &self.incoming.text
    }

    fn arrival(&self) -> Arrival {
        self.incoming.arrival
    }
}

pub struct DeliveryQueue {
    send: mpsc::Sender<QueuedDelivery>,
    delivery_capacity: Arc<Semaphore>,
    hold_capacity: Arc<Semaphore>,
    readiness: OnceLock<Readiness>,
    cancellation: OnceLock<DeliveryCancellation>,
    commands: Option<Arc<Commands>>,
    registration: Option<Arc<DeliveryRegistration>>,
    reconciliation_jobs: Mutex<JoinSet<()>>,
    replay_cleanup: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Readiness {
    changes: watch::Receiver<u64>,
    requests: watch::Sender<u64>,
    status: watch::Receiver<(u64, u64, DeliveryStatus)>,
}

impl Readiness {
    fn current(&self) -> DeliveryStatus {
        let (revision, request, status) = *self.status.borrow();
        if request != *self.requests.borrow() {
            DeliveryStatus::Connecting
        } else if revision != *self.changes.borrow() {
            DeliveryStatus::Unregistered
        } else {
            status
        }
    }

    async fn changed(&mut self) -> bool {
        tokio::select! {
            changed = self.changes.changed() => changed.is_ok(),
            changed = self.status.changed() => changed.is_ok(),
        }
    }
}

pub struct Deliveries(mpsc::Receiver<QueuedDelivery>);

impl Deliveries {
    pub async fn recv(&mut self) -> Option<QueuedDelivery> {
        self.0.recv().await
    }
}

impl DeliveryQueue {
    pub fn channel() -> (Self, Deliveries) {
        let (send, receive) = mpsc::channel(MAX_PENDING_DELIVERIES + MAX_HELD_DELIVERIES);
        (
            Self {
                send,
                delivery_capacity: Arc::new(Semaphore::new(MAX_PENDING_DELIVERIES)),
                hold_capacity: Arc::new(Semaphore::new(MAX_HELD_DELIVERIES)),
                readiness: OnceLock::new(),
                cancellation: OnceLock::new(),
                commands: None,
                registration: None,
                reconciliation_jobs: Mutex::new(JoinSet::new()),
                replay_cleanup: Arc::default(),
            },
            Deliveries(receive),
        )
    }

    fn connected_status(&self) -> DeliveryStatus {
        self.readiness
            .get()
            .map_or(DeliveryStatus::Unregistered, Readiness::current)
    }

    fn refresh_readiness(&self) -> DeliveryStatus {
        if let Some(readiness) = self.readiness.get() {
            readiness
                .requests
                .send_modify(|request| *request = request.wrapping_add(1));
            DeliveryStatus::Connecting
        } else {
            DeliveryStatus::Unregistered
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation
            .get()
            .is_some_and(DeliveryCancellation::is_cancelled)
    }

    async fn cancelled(&self) {
        if let Some(cancellation) = self.cancellation.get() {
            cancellation.cancelled().await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    async fn reconciliation_job<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (send, receive) = oneshot::channel();
        {
            let mut jobs = self.reconciliation_jobs.lock().unwrap();
            while jobs.try_join_next().is_some() {}
            jobs.spawn_blocking(move || {
                if !send.is_closed() {
                    let _ = send.send(work());
                }
            });
        }
        receive.await.ok()
    }
}

pub struct DeliveryWorker {
    queue: OnceLock<DeliveryQueue>,
    task: Mutex<Option<JoinHandle<()>>>,
    cancelled: DeliveryCancellation,
    reconciliation_jobs: JoinSet<()>,
}

#[derive(Clone)]
pub struct DeliveryCancellation(watch::Sender<bool>);

impl DeliveryCancellation {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let _ = self.0.subscribe().wait_for(|stop| *stop).await;
    }
}

impl Default for DeliveryWorker {
    fn default() -> Self {
        Self {
            queue: OnceLock::new(),
            task: Mutex::new(None),
            cancelled: DeliveryCancellation(watch::channel(false).0),
            reconciliation_jobs: JoinSet::new(),
        }
    }
}

impl DeliveryWorker {
    fn start<F: Future<Output = ()> + 'static>(
        &self,
        commands: Option<Arc<Commands>>,
        registration: Option<Arc<DeliveryRegistration>>,
        process: impl FnOnce(Deliveries, DeliveryCancellation) -> F + Send + 'static,
    ) -> &DeliveryQueue {
        let mut task = self.task.lock().unwrap();
        assert!(
            task.is_none(),
            "one authentication worker per delivery operation"
        );
        let (mut queue, deliveries) = DeliveryQueue::channel();
        queue.commands = commands;
        queue.registration = registration;
        assert!(queue.cancellation.set(self.cancelled.clone()).is_ok());
        assert!(self.queue.set(queue).is_ok());
        let cancelled = self.cancelled.clone();
        let runtime = tokio::runtime::Handle::current();
        *task = Some(tokio::task::spawn_blocking(move || {
            runtime.block_on(process(deliveries, cancelled));
        }));
        self.queue.get().unwrap()
    }

    pub fn cancellation(&self) -> DeliveryCancellation {
        self.cancelled.clone()
    }

    pub fn cancel(&self) {
        self.cancelled.cancel();
    }

    pub async fn finish(&mut self, cancel: impl Future<Output = ()>) {
        if let Some(queue) = self.queue.take() {
            self.reconciliation_jobs = queue.reconciliation_jobs.into_inner().unwrap();
        }
        if let Some(task) = self.task.get_mut().unwrap().as_mut() {
            // A denied reconnect may still have accepted deliveries to drain.
            tokio::select! {
                _ = &mut *task => {}
                () = cancel, if !self.cancelled.is_cancelled() => {
                    self.cancelled.cancel();
                    let _ = task.await;
                }
            }
            self.task.get_mut().unwrap().take();
        }
        self.reconciliation_jobs.shutdown().await;
    }
}

impl Drop for DeliveryWorker {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl crate::Core {
    pub async fn stop_delivery_when(
        &self,
        cancellation: &DeliveryCancellation,
        stopping: impl Future<Output = ()>,
    ) {
        tokio::select! {
            () = self.stopped() => {}
            () = stopping => {}
        }
        cancellation.cancel();
    }
}

pub trait DeliveryHost {
    fn unlocked_epoch(&self) -> Option<u64>;
    fn delivery_status(&self, status: DeliveryStatus);
    fn registration_changed(&self) {}
}

pub trait Power {
    fn current(&self) -> (bool, u64);
    fn changed(&mut self, suspended: bool, resumes: u64) -> impl Future<Output = ()>;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventHeader {
    version: i64,
    #[serde(rename = "type")]
    kind: String,
    sender_id: Option<String>,
    message_id: Option<String>,
}

pub struct DeliveryConnection {
    socket: Socket,
    credential: Option<CredentialRejection>,
}

impl ReceiverCredential {
    pub async fn connect(
        &self,
        service: &Service,
    ) -> Result<DeliveryConnection, SubscriptionError> {
        match self.is_unavailable() {
            Ok(true) => return Err(SubscriptionError::CredentialUnavailable),
            Ok(false) => {}
            Err(_) => return Err(SubscriptionError::Transport),
        }
        let result = DeliveryConnection::open(service, &self.token).await;
        if matches!(
            result,
            Err(SubscriptionError::Rejected {
                status: 401 | 403,
                ..
            })
        ) {
            self.reject();
        }
        result.map(|mut connection| {
            connection.credential = self.rejection();
            connection
        })
    }
}

impl DeliveryConnection {
    pub async fn open(service: &Service, token: &str) -> Result<Self, SubscriptionError> {
        service.delivery_events(token).await.map(|socket| Self {
            socket,
            credential: None,
        })
    }

    pub async fn run(
        self,
        host: &impl DeliveryHost,
        power: &mut impl Power,
        queue: &DeliveryQueue,
    ) -> ConnectionLoss {
        self.run_reconciling(host, power, queue, None).await
    }

    async fn run_reconciling(
        self,
        host: &impl DeliveryHost,
        power: &mut impl Power,
        queue: &DeliveryQueue,
        reconciliation: Option<(&Service, &ReceiverCredential)>,
    ) -> ConnectionLoss {
        let mut transport = Transport::new(self.socket, host, queue);
        transport.credential = self.credential;
        transport.reconciliation = reconciliation;
        transport.run(power).await
    }
}

fn receipt(header: &EventHeader) -> Result<Option<String>, SubscriptionError> {
    if header.version != 2 {
        return Err(SubscriptionError::Protocol);
    }
    match header.kind.as_str() {
        "delivery" => {}
        "error" | "pairing_removed" | "device_revoked" => return Ok(None),
        _ => return Err(SubscriptionError::Protocol),
    }
    let receipt = Receipt {
        sender_id: correlation(header.sender_id.as_deref())?.into(),
        message_id: correlation(header.message_id.as_deref())?.into(),
        reserved_type: "receipt".into(),
        version: 2,
    };
    serde_json::to_string(&receipt)
        .map(Some)
        .map_err(|_| SubscriptionError::Protocol)
}

fn correlation(value: Option<&str>) -> Result<&str, SubscriptionError> {
    value
        .filter(|id| usable_correlation(id))
        .ok_or(SubscriptionError::Protocol)
}

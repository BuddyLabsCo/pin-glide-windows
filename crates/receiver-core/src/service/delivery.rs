use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use pin_glide_wss::Receipt;
use serde::Deserialize;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::{Service, SubscriptionError, websocket::Socket};
use crate::{DeliveryStatus, delivery::Arrival, registration::ReceiverCredential};

mod processing;
mod reconnect;
#[cfg(test)]
mod tests;
mod transport;
pub use processing::hold_pending_delivery;
pub use reconnect::{ConnectionLoop, Connectivity};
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
}

pub struct QueuedDelivery {
    incoming: IncomingDelivery,
    held_capacity: bool,
    _capacity: OwnedSemaphorePermit,
}

impl QueuedDelivery {
    pub fn text(&self) -> &str {
        &self.incoming.text
    }

    pub fn arrival(&self) -> Arrival {
        self.incoming.arrival
    }

    pub fn held(&self) -> bool {
        self.held_capacity
    }
}

pub struct DeliveryQueue {
    send: mpsc::Sender<QueuedDelivery>,
    delivery_capacity: Arc<Semaphore>,
    hold_capacity: Arc<Semaphore>,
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
            },
            Deliveries(receive),
        )
    }
}

pub struct DeliveryWorker {
    queue: OnceLock<DeliveryQueue>,
    task: Mutex<Option<JoinHandle<()>>>,
    cancelled: watch::Sender<bool>,
}

impl Default for DeliveryWorker {
    fn default() -> Self {
        Self {
            queue: OnceLock::new(),
            task: Mutex::new(None),
            cancelled: watch::channel(false).0,
        }
    }
}

impl DeliveryWorker {
    pub fn start<F: Future<Output = ()> + 'static>(
        &self,
        process: impl FnOnce(Deliveries, watch::Receiver<bool>) -> F + Send + 'static,
    ) -> &DeliveryQueue {
        let mut task = self.task.lock().unwrap();
        assert!(
            task.is_none(),
            "one authentication worker per delivery operation"
        );
        let (queue, deliveries) = DeliveryQueue::channel();
        assert!(self.queue.set(queue).is_ok());
        let cancelled = self.cancelled.subscribe();
        let runtime = tokio::runtime::Handle::current();
        *task = Some(tokio::task::spawn_blocking(move || {
            runtime.block_on(process(deliveries, cancelled));
        }));
        self.queue.get().unwrap()
    }

    pub fn cancellation(&self) -> watch::Sender<bool> {
        self.cancelled.clone()
    }

    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    pub async fn finish(&mut self, cancel: impl Future<Output = ()>) {
        self.queue.take();
        if let Some(task) = self.task.get_mut().unwrap().as_mut() {
            // A denied reconnect may still have accepted deliveries to drain.
            tokio::select! {
                _ = &mut *task => {}
                () = cancel, if !*self.cancelled.borrow() => {
                    self.cancelled.send_replace(true);
                    let _ = task.await;
                }
            }
            self.task.get_mut().unwrap().take();
        }
    }
}

pub trait DeliveryHost {
    fn unlocked_epoch(&self) -> Option<u64>;
    fn delivery_status(&self, status: DeliveryStatus);
    fn control(&self, kind: &str, text: &str) -> Result<(), DeliveryStatus>;
    fn hold(&self, text: &str, sender_id: Option<&str>) -> bool;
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
}

impl ReceiverCredential {
    pub async fn connect(
        &self,
        service: &Service,
    ) -> Result<DeliveryConnection, SubscriptionError> {
        DeliveryConnection::open(service, &self.token).await
    }
}

impl DeliveryConnection {
    pub async fn open(service: &Service, token: &str) -> Result<Self, SubscriptionError> {
        service
            .delivery_events(token)
            .await
            .map(|socket| Self { socket })
    }

    pub async fn run(
        self,
        host: &impl DeliveryHost,
        power: &mut impl Power,
        queue: &DeliveryQueue,
    ) -> ConnectionLoss {
        Transport::new(self.socket, host, queue).run(power).await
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
        .filter(|id| !id.trim().is_empty())
        .ok_or(SubscriptionError::Protocol)
}

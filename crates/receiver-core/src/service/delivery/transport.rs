use std::{collections::VecDeque, future::poll_fn, pin::Pin, task::Poll};

use crate::delivery::Arrival;
use futures_util::{Sink, SinkExt, Stream};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::tungstenite::{
    Error as SocketError, Message,
    error::ProtocolError,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

use super::{
    ConnectionLoss, DeliveryHost, DeliveryQueue, DeliveryStatus, EventHeader, HEARTBEAT_LIMIT,
    IncomingDelivery, MAX_PENDING_DELIVERIES, Power, QueuedDelivery, ReceiverCredential, Service,
    WRITE_LIMIT, receipt,
    reconciliation::{Reconciliation, reconcile},
};

pub(super) struct Transport<'a, Socket> {
    socket: Socket,
    pub(super) credential: Option<crate::registration::CredentialRejection>,
    pub(super) reconciliation: Option<(&'a Service, &'a ReceiverCredential)>,
    updates: &'a dyn DeliveryHost,
    queue: &'a DeliveryQueue,
    outbound: VecDeque<(Message, Option<IncomingDelivery>)>,
    flushing: bool,
    write_deadline: Option<Instant>,
    heartbeat: Instant,
    probe: Option<([u8; 8], Instant)>,
}

enum SocketEvent {
    Incoming(Option<Result<Message, SocketError>>),
    Outgoing(Result<(), SocketError>, Option<IncomingDelivery>),
}

impl<'a, Socket> Transport<'a, Socket>
where
    Socket:
        Sink<Message, Error = SocketError> + Stream<Item = Result<Message, SocketError>> + Unpin,
{
    pub(super) fn new(
        socket: Socket,
        updates: &'a dyn DeliveryHost,
        queue: &'a DeliveryQueue,
    ) -> Self {
        Self {
            socket,
            credential: None,
            reconciliation: None,
            updates,
            queue,
            outbound: VecDeque::new(),
            flushing: false,
            write_deadline: None,
            heartbeat: Instant::now() + HEARTBEAT_LIMIT,
            probe: None,
        }
    }

    pub(super) async fn run(&mut self, state: &mut impl Power) -> ConnectionLoss {
        let queue = self.queue;
        let status = tokio::select! {
            biased;
            () = queue.cancelled() => DeliveryStatus::Disconnected,
            status = self.drive(state) => status,
        };
        let resume_failed = self.probe.is_some();
        if status == DeliveryStatus::Protocol && !resume_failed {
            let _ = timeout(
                WRITE_LIMIT,
                self.socket.send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Protocol,
                    reason: "invalid_delivery_event".into(),
                }))),
            )
            .await;
        }
        ConnectionLoss {
            status,
            resume_failed,
        }
    }

    async fn drive(&mut self, state: &mut impl Power) -> DeliveryStatus {
        let authenticate = &self.queue.send;
        let reconciliation = self.reconciliation;
        let (lifetime, current) = tokio::sync::watch::channel(());
        let mut lifetime = Some(lifetime);
        let (queue, host) = (self.queue, self.updates);
        let mut reconciled = false;
        // Hold Receipts until recovery decides which existing keys can be used.
        let mut awaiting_recovery =
            reconciliation.is_some_and(|(_, credential)| credential.recovery_refresh_pending());
        let mut snapshot = std::pin::pin!(async move {
            if let Some((service, credential)) = reconciliation {
                reconcile(service, credential, queue, host, current).await
            } else {
                Reconciliation::Complete
            }
        });
        let mut readiness = self.queue.readiness.get().cloned();
        self.updates.delivery_status(self.queue.refresh_readiness());
        let mut resumes = state.current().1;
        let mut capacity = None;
        loop {
            let (suspended, current) = state.current();
            if suspended {
                self.updates.delivery_status(DeliveryStatus::Suspended);
                state.changed(true, resumes).await;
                continue;
            }
            if resumes != current {
                resumes = current;
                self.start_probe(resumes);
            }
            let deadline = [
                self.write_deadline,
                self.probe.map(|(_, deadline)| deadline),
            ]
            .into_iter()
            .flatten()
            .fold(self.heartbeat, Instant::min);
            if Instant::now() >= deadline {
                return DeliveryStatus::Heartbeat;
            }
            let receipt_capacity = self
                .outbound
                .front()
                .and_then(|(_, incoming)| incoming.as_ref())
                .map(|incoming| incoming.hold_capacity.is_some());
            let event = tokio::select! {
                biased;
                _ = state.changed(false, resumes) => continue,
                observed = async {
                    if let Some(readiness) = &mut readiness {
                        readiness.changed().await
                    } else {
                        std::future::pending::<bool>().await
                    }
                }, if self.probe.is_none() => {
                    if !observed {
                        return DeliveryStatus::Disconnected;
                    }
                    self.updates.delivery_status(self.queue.connected_status());
                    continue;
                },
                permit = async {
                    let queue = authenticate.reserve().await.ok()?;
                    let delivery = if receipt_capacity == Some(false) {
                        Some(self.queue.delivery_capacity.clone().acquire_owned().await.ok()?)
                    } else {
                        None
                    };
                    Some((queue, delivery))
                }, if !awaiting_recovery && capacity.is_none() && !self.flushing && receipt_capacity.is_some() => {
                    match permit {
                        Some(permit) => capacity = Some(permit),
                        None => return DeliveryStatus::Disconnected,
                    }
                    continue;
                }
                event = timeout_at(deadline, self.next_event(capacity.is_some())) => event,
                result = &mut snapshot, if !reconciled => {
                    reconciled = true;
                    if awaiting_recovery && matches!(result, Reconciliation::CredentialRejected) {
                        return DeliveryStatus::Credential;
                    }
                    awaiting_recovery = false;
                    if matches!(result, Reconciliation::CredentialRejected) {
                        if self.probe.is_none() {
                            self.updates.delivery_status(self.queue.connected_status());
                        }
                        self.updates.registration_changed();
                    }
                    continue;
                }
            };
            let result = match event {
                Ok(SocketEvent::Incoming(frame)) => {
                    if matches!(&frame, Some(Ok(Message::Close(_)))) {
                        lifetime.take();
                    }
                    self.handle_frame(frame).await
                }
                Ok(SocketEvent::Outgoing(result, incoming)) => {
                    if let Some(mut incoming) = incoming {
                        let (queue, capacity) = capacity.take().expect("Receipt requires capacity");
                        let permit = incoming.hold_capacity.take().or(capacity);
                        queue.send(QueuedDelivery {
                            incoming,
                            _capacity: permit.expect("Receipt requires delivery capacity"),
                        });
                    }
                    result.map_err(|_| DeliveryStatus::Disconnected)
                }
                Err(_) => Err(DeliveryStatus::Heartbeat),
            };
            if let Err(status) = result {
                return status;
            }
        }
    }

    fn start_probe(&mut self, resumes: u64) {
        let now = Instant::now();
        let payload = resumes.to_le_bytes();
        self.heartbeat = now + HEARTBEAT_LIMIT;
        self.write_deadline = self.write_deadline.map(|_| now + WRITE_LIMIT);
        self.probe = Some((payload, now + WRITE_LIMIT));
        self.outbound.retain(|(_, incoming)| incoming.is_some());
        self.outbound
            .push_front((Message::Ping(payload.to_vec().into()), None));
        self.updates.delivery_status(DeliveryStatus::Connecting);
    }

    async fn handle_frame(
        &mut self,
        frame: Option<Result<Message, SocketError>>,
    ) -> Result<(), DeliveryStatus> {
        match frame {
            Some(Ok(Message::Text(text))) => {
                let extraction = self
                    .queue
                    .commands
                    .as_ref()
                    .and_then(|core| core.settings.extraction());
                let unlocked_epoch = || self.updates.unlocked_epoch();
                let (arrival, locked) = match &self.queue.commands {
                    Some(core) => core.capture_delivery(
                        unlocked_epoch,
                        extraction.as_ref().map(|settings| settings.revision),
                    ),
                    None => (Arrival::capture(unlocked_epoch()), None),
                };
                let header: EventHeader =
                    serde_json::from_str(&text).map_err(|_| DeliveryStatus::Protocol)?;
                if let Some(reply) = receipt(&header).map_err(|_| DeliveryStatus::Protocol)? {
                    let pending_add = self.queue.pending_add(&text, header.sender_id.as_deref());
                    let hold_capacity = if pending_add.is_some() {
                        let Ok(permit) = self.queue.hold_capacity.clone().try_acquire_owned()
                        else {
                            return Ok(());
                        };
                        Some(permit)
                    } else {
                        None
                    };
                    if hold_capacity.is_none()
                        && self
                            .outbound
                            .iter()
                            .filter(|(_, incoming)| {
                                incoming
                                    .as_ref()
                                    .is_none_or(|delivery| delivery.hold_capacity.is_none())
                            })
                            .count()
                            >= MAX_PENDING_DELIVERIES
                    {
                        return Err(DeliveryStatus::Disconnected);
                    }
                    let incoming = IncomingDelivery {
                        text,
                        arrival,
                        hold_capacity,
                        pending_add,
                        extraction,
                        locked,
                    };
                    self.outbound
                        .push_back((Message::text(reply), Some(incoming)));
                } else if self.queue.apply_control(&header.kind, &text)? {
                    self.updates.registration_changed();
                }
            }
            Some(Ok(Message::Ping(_))) => {
                self.heartbeat = Instant::now() + HEARTBEAT_LIMIT;
                self.flushing = true;
                self.set_write_deadline();
            }
            Some(Ok(Message::Pong(payload))) => {
                if self
                    .probe
                    .is_some_and(|(expected, _)| payload.as_ref() == expected)
                {
                    self.probe = None;
                    self.updates.delivery_status(self.queue.refresh_readiness());
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let status = if frame.is_some_and(|frame| frame.code == CloseCode::Policy) {
                    if let Some(credential) = self.credential.take() {
                        credential.reject();
                    }
                    DeliveryStatus::Credential
                } else {
                    DeliveryStatus::Disconnected
                };
                if self.probe.is_none() {
                    let _ = timeout(WRITE_LIMIT, self.socket.flush()).await;
                }
                return Err(status);
            }
            Some(Err(SocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => {
                return Err(DeliveryStatus::Disconnected);
            }
            Some(
                Ok(_)
                | Err(SocketError::Protocol(_) | SocketError::Utf8(_) | SocketError::Capacity(_)),
            ) => {
                return Err(DeliveryStatus::Protocol);
            }
            _ => return Err(DeliveryStatus::Disconnected),
        }
        Ok(())
    }

    fn set_write_deadline(&mut self) {
        self.write_deadline
            .get_or_insert_with(|| Instant::now() + WRITE_LIMIT);
    }

    async fn next_event(&mut self, has_capacity: bool) -> SocketEvent {
        poll_fn(|context| {
            let can_write = self
                .outbound
                .front()
                .is_some_and(|(_, incoming)| incoming.is_none() || has_capacity);
            let mut socket = Pin::new(&mut self.socket);
            if self.flushing {
                match socket.as_mut().poll_flush(context) {
                    Poll::Ready(Ok(())) => {
                        self.flushing = false;
                        self.write_deadline = None;
                        return Poll::Ready(SocketEvent::Outgoing(Ok(()), None));
                    }
                    Poll::Ready(Err(error)) => {
                        return Poll::Ready(SocketEvent::Outgoing(Err(error), None));
                    }
                    Poll::Pending => {}
                }
            }
            if !self.flushing && can_write {
                if self.write_deadline.is_none() {
                    self.set_write_deadline();
                    return Poll::Ready(SocketEvent::Outgoing(Ok(()), None));
                }
                let Poll::Ready(ready) = socket.as_mut().poll_ready(context) else {
                    return socket.poll_next(context).map(SocketEvent::Incoming);
                };
                let (message, incoming) = self.outbound.pop_front().unwrap();
                let sent = ready
                    .and_then(|()| socket.as_mut().start_send(message))
                    .and_then(|()| match socket.as_mut().poll_flush(context) {
                        Poll::Ready(result) => result,
                        Poll::Pending => {
                            self.flushing = true;
                            Ok(())
                        }
                    });
                if !self.flushing {
                    self.write_deadline = None;
                }
                return Poll::Ready(SocketEvent::Outgoing(sent, incoming));
            }
            socket.poll_next(context).map(SocketEvent::Incoming)
        })
        .await
    }
}

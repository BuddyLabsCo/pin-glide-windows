use std::{sync::atomic::Ordering, time::Duration};

use tokio::{
    sync::watch,
    time::{Instant, sleep_until, timeout},
};

use super::{
    DeliveryConnection, DeliveryHost, DeliveryQueue, Power, ReceiverCredential, Service,
    reconciliation::{Reconciliation, reconcile},
};
use crate::{DeliveryStatus, service::SubscriptionError};

const BACKOFF: [u64; 6] = [1, 2, 4, 8, 16, 30];

#[derive(Clone, Copy, Default)]
pub struct Connectivity {
    pub suspended: bool,
    pub resumes: u64,
    pub improvements: u64,
}

#[derive(Clone)]
pub struct ConnectivitySource(watch::Sender<Connectivity>);

pub struct ConnectivityEvents(watch::Receiver<Connectivity>);

impl Default for ConnectivitySource {
    fn default() -> Self {
        Self::new(Connectivity::default())
    }
}

impl ConnectivitySource {
    pub fn new(initial: Connectivity) -> Self {
        Self(watch::channel(initial).0)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe(&self) -> ConnectivityEvents {
        self.events()
    }

    pub(crate) fn events(&self) -> ConnectivityEvents {
        ConnectivityEvents(self.0.subscribe())
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.0.send_if_modified(|state| {
            if suspended == state.suspended {
                return false;
            }
            state.suspended = suspended;
            if !suspended {
                state.resumes += 1;
            }
            true
        });
    }

    pub fn improved(&self) {
        self.0.send_modify(|state| state.improvements += 1);
    }
}

impl Power for ConnectivityEvents {
    fn current(&self) -> (bool, u64) {
        let state = self.0.borrow();
        (state.suspended, state.resumes)
    }

    async fn changed(&mut self, suspended: bool, resumes: u64) {
        if self
            .0
            .wait_for(|state| {
                state.suspended != suspended || (!suspended && state.resumes != resumes)
            })
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }
}

pub struct ConnectionLoop {
    state: ConnectivityEvents,
    backoff: usize,
}

impl ConnectionLoop {
    pub fn new(state: ConnectivityEvents) -> Self {
        Self { state, backoff: 0 }
    }

    pub async fn open<F: Future<Output = Result<DeliveryConnection, SubscriptionError>>>(
        &mut self,
        enrolling: bool,
        connect: impl Fn() -> F,
        status: impl Fn(DeliveryStatus),
    ) -> Result<DeliveryConnection, SubscriptionError> {
        loop {
            let power = *self.state.0.borrow_and_update();
            if power.suspended {
                status(DeliveryStatus::Suspended);
                if self
                    .state
                    .0
                    .wait_for(|state| !state.suspended)
                    .await
                    .is_err()
                {
                    return Err(SubscriptionError::Transport);
                }
                continue;
            }
            if self.backoff == 0 {
                status(DeliveryStatus::Connecting);
            }
            let result = tokio::select! {
                biased;
                changed = self.state.0.wait_for(|state| state.suspended || state.resumes != power.resumes) => {
                    if changed.is_err() {
                        return Err(SubscriptionError::Transport);
                    }
                    continue;
                },
                result = timeout(Duration::from_secs(15), connect()) => result.unwrap_or(Err(SubscriptionError::Transport)),
            };
            match result {
                Ok(socket) => {
                    self.backoff = 0;
                    return Ok(socket);
                }
                Err(error) => {
                    let (failure, terminal) = upgrade_failure(&error, enrolling);
                    status(failure);
                    if terminal {
                        return Err(error);
                    }
                    self.delay(power).await;
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn receive<F: Future<Output = Result<DeliveryConnection, SubscriptionError>>>(
        &mut self,
        connection: DeliveryConnection,
        host: &impl DeliveryHost,
        queue: &DeliveryQueue,
        connect: impl Fn() -> F,
    ) {
        self.receive_loop(connection, host, queue, connect, None)
            .await;
    }

    pub async fn receive_registered(
        &mut self,
        service: &Service,
        credential: &ReceiverCredential,
        host: &impl DeliveryHost,
        queue: &DeliveryQueue,
    ) {
        queue.replay_cleanup.store(true, Ordering::Release);
        let connection = {
            let (_lifetime, current) = watch::channel(());
            let open = self.open(
                false,
                || credential.connect(service),
                |status| {
                    host.delivery_status(status);
                },
            );
            let mut open = std::pin::pin!(open);
            let refresh_after_upgrade = credential.recovery_refresh_pending();
            tokio::select! {
                biased;
                snapshot = reconcile(service, credential, queue, host, current), if !refresh_after_upgrade => {
                    match snapshot {
                        Reconciliation::CredentialRejected => {
                            host.delivery_status(DeliveryStatus::Credential);
                            host.registration_changed();
                            return;
                        }
                        Reconciliation::Complete => {}
                    }
                    open.await
                }
                connection = &mut open => connection,
            }
        };
        if let Ok(connection) = connection {
            self.receive_authenticated(service, credential, connection, host, queue)
                .await;
        }
    }

    pub async fn receive_authenticated(
        &mut self,
        service: &Service,
        credential: &ReceiverCredential,
        connection: DeliveryConnection,
        host: &impl DeliveryHost,
        queue: &DeliveryQueue,
    ) {
        self.receive_loop(
            connection,
            host,
            queue,
            || credential.connect(service),
            Some((service, credential)),
        )
        .await;
    }

    async fn receive_loop<F: Future<Output = Result<DeliveryConnection, SubscriptionError>>>(
        &mut self,
        mut connection: DeliveryConnection,
        host: &impl DeliveryHost,
        queue: &DeliveryQueue,
        connect: impl Fn() -> F,
        reconciliation: Option<(&Service, &ReceiverCredential)>,
    ) {
        loop {
            let loss = connection
                .run_reconciling(host, &mut self.state, queue, reconciliation)
                .await;
            host.delivery_status(loss.status);
            if matches!(
                loss.status,
                DeliveryStatus::Credential | DeliveryStatus::Revoked
            ) || queue.is_cancelled()
            {
                return;
            }
            if !loss.resume_failed {
                let power = *self.state.0.borrow_and_update();
                tokio::select! {
                    () = queue.cancelled() => return,
                    () = self.delay(power) => {}
                }
            }
            let Ok(next) = (tokio::select! {
                () = queue.cancelled() => return,
                next = self.open(false, &connect, |status| host.delivery_status(status)) => next,
            }) else {
                return;
            };
            connection = next;
        }
    }

    async fn delay(&mut self, previous: Connectivity) {
        let wait = backoff_delay(&mut self.backoff);
        tokio::select! {
            _ = sleep_until(Instant::now() + wait) => {}
            _ = self.state.0.wait_for(|state| {
                state.suspended || state.resumes != previous.resumes
                    || state.improvements != previous.improvements
            }) => {}
        }
    }
}

pub(super) fn backoff_delay(attempt: &mut usize) -> Duration {
    let base = BACKOFF[*attempt];
    *attempt = (*attempt + 1).min(BACKOFF.len() - 1);
    let mut jitter = [128];
    let _ = getrandom::fill(&mut jitter);
    Duration::from_millis(base * (800 + u64::from(jitter[0]) * 400 / 255))
}

fn upgrade_failure(error: &SubscriptionError, enrolling: bool) -> (DeliveryStatus, bool) {
    match error {
        SubscriptionError::Rejected { status: 409, code }
            if code.as_deref() == Some("receiver_already_connected") =>
        {
            (DeliveryStatus::Occupied, false)
        }
        SubscriptionError::CredentialUnavailable
        | SubscriptionError::Rejected {
            status: 401 | 403, ..
        } => (DeliveryStatus::Credential, true),
        SubscriptionError::Rejected { status, .. } => (
            DeliveryStatus::Disconnected,
            enrolling && (400..500).contains(status) && !matches!(status, 408 | 409 | 429),
        ),
        SubscriptionError::Protocol => (DeliveryStatus::Protocol, false),
        _ => (DeliveryStatus::Disconnected, false),
    }
}

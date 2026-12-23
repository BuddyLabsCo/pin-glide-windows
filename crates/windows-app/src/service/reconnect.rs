use std::sync::LazyLock;

use receiver_core::{
    DeliveryStatus,
    registration::ReceiverCredential,
    service::{
        SubscriptionError,
        delivery::{ConnectionLoop, Connectivity, DeliveryConnection},
    },
};
use tokio::sync::watch;

use super::{Service, delivery::start_processing, pairing_operation::ProgressUpdates};
use crate::storage::RegistrationStore;

#[cfg(test)]
mod tests;

static CONNECTIVITY: LazyLock<watch::Sender<Connectivity>> =
    LazyLock::new(|| watch::channel(Connectivity::default()).0);

#[cfg(windows)]
pub(crate) fn power_changed(suspended: bool) {
    CONNECTIVITY.send_if_modified(|state| {
        if state.suspended == suspended {
            return false;
        }
        state.suspended = suspended;
        if !suspended {
            state.resumes += 1;
        }
        true
    });
}

#[cfg(windows)]
pub(crate) fn connectivity_improved() {
    CONNECTIVITY.send_modify(|state| state.improvements += 1);
}

pub(super) struct Reconnect<'a> {
    service: &'a Service,
    credential: ReceiverCredential,
    updates: &'a ProgressUpdates,
    connection_loop: ConnectionLoop,
}

impl<'a> Reconnect<'a> {
    pub(super) fn new(
        service: &'a Service,
        credential: ReceiverCredential,
        updates: &'a ProgressUpdates,
    ) -> Self {
        Self {
            service,
            credential,
            updates,
            connection_loop: ConnectionLoop::new(CONNECTIVITY.subscribe()),
        }
    }

    pub(super) async fn open(
        &mut self,
        enrolling: bool,
    ) -> Result<DeliveryConnection, SubscriptionError> {
        let credential = &self.credential;
        let service = self.service;
        let updates = self.updates;
        self.connection_loop
            .open(
                enrolling,
                || credential.connect(service),
                |status| updates.delivery_status(status),
            )
            .await
    }

    pub(super) async fn receive(
        &mut self,
        store: &RegistrationStore,
        connection: DeliveryConnection,
    ) {
        let authenticate = start_processing(
            store,
            self.updates,
            self.credential.receiver_id().to_owned(),
        );
        let credential = &self.credential;
        let service = self.service;
        self.connection_loop
            .receive(connection, &authenticate, authenticate.queue, || {
                credential.connect(service)
            })
            .await;
    }
}

pub(super) fn connected_status(store: &RegistrationStore) -> DeliveryStatus {
    match store.has_pairings() {
        Ok(true) => DeliveryStatus::Ready,
        Ok(false) => DeliveryStatus::Unregistered,
        Err(_) => DeliveryStatus::Credential,
    }
}

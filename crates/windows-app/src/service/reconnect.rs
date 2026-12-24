use std::sync::LazyLock;

use super::{Service, delivery::start_processing, pairing_operation::ProgressUpdates};
use crate::storage::RegistrationStore;
use receiver_core::{
    registration::ReceiverCredential,
    service::{
        SubscriptionError,
        delivery::{ConnectionLoop, ConnectivitySource, DeliveryConnection},
    },
};

#[cfg(test)]
mod tests;

static CONNECTIVITY: LazyLock<ConnectivitySource> = LazyLock::new(ConnectivitySource::default);

#[cfg(all(test, windows))]
pub(crate) fn connectivity_events_for_test() -> receiver_core::service::delivery::ConnectivityEvents
{
    CONNECTIVITY.subscribe()
}

#[cfg(windows)]
pub(crate) fn power_changed(suspended: bool) {
    CONNECTIVITY.set_suspended(suspended);
}

#[cfg(windows)]
pub(crate) fn connectivity_improved() {
    CONNECTIVITY.improved();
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
        self.connection_loop
            .receive_authenticated(
                self.service,
                &self.credential,
                connection,
                &authenticate,
                authenticate.queue,
            )
            .await;
    }

    pub(super) async fn receive_registered(&mut self, store: &RegistrationStore) {
        let authenticate = start_processing(
            store,
            self.updates,
            self.credential.receiver_id().to_owned(),
        );
        self.connection_loop
            .receive_registered(
                self.service,
                &self.credential,
                &authenticate,
                authenticate.queue,
            )
            .await;
    }
}

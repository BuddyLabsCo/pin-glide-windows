use std::sync::{Arc, Mutex};

use super::{
    ConnectionLoop, ConnectivityEvents, DeliveryConnection, DeliveryHost, DeliveryWorker,
    OriginalTarget, ReceiverCredential, Service, SubscriptionError,
};
use crate::{
    DeliveryStatus, delivery::Inbox, process::DeliveryObserver, registration::RegistrationStore,
};

pub struct Reception {
    pub(crate) observer: Option<Arc<DeliveryObserver>>,
    service: Service,
    credential: ReceiverCredential,
    connections: ConnectionLoop,
    test_code: fn() -> Option<&'static str>,
}

impl Reception {
    pub fn new(
        service: &Service,
        credential: ReceiverCredential,
        connectivity: ConnectivityEvents,
        test_code: fn() -> Option<&'static str>,
    ) -> Self {
        Self {
            observer: None,
            service: service.clone(),
            credential,
            connections: ConnectionLoop::new(connectivity),
            test_code,
        }
    }

    /// Open the first connection while enrollment is still pending promotion.
    pub async fn open_enrollment(
        &mut self,
        status: impl Fn(DeliveryStatus),
    ) -> Result<DeliveryConnection, SubscriptionError> {
        self.connections
            .open(true, || self.credential.connect(&self.service), status)
            .await
    }

    /// Run registered reception, or continue on the socket admitted during enrollment.
    /// The stop signal stays armed while accepted work drains after a denied reconnect.
    pub async fn receive(
        &mut self,
        store: &RegistrationStore,
        first: Option<DeliveryConnection>,
        host: &impl DeliveryHost,
        inbox: Arc<Mutex<Inbox>>,
        target: OriginalTarget,
        stopping: impl Future<Output = ()>,
    ) {
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            store,
            self.credential.receiver_id(),
            inbox,
            target,
            Some((&self.service, &self.credential)),
            self.test_code,
        );
        if let Some(observer) = &self.observer {
            assert!(queue.observer.set(observer.clone()).is_ok());
        }
        let mut stopping = std::pin::pin!(stopping);
        let receive = async {
            if let Some(socket) = first {
                self.connections
                    .receive_authenticated(&self.service, &self.credential, socket, host, queue)
                    .await;
            } else {
                self.connections
                    .receive_registered(&self.service, &self.credential, host, queue)
                    .await;
            }
        };
        tokio::select! {
            biased;
            () = &mut stopping => {
                worker.cancel();
                host.delivery_status(DeliveryStatus::Disconnected);
            }
            () = receive => {}
        }
        worker.finish(stopping).await;
    }
}

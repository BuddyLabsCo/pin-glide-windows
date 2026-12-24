use super::{RegistrationStore, Service};
use receiver_core::{
    DeliveryStatus,
    delivery::Inbox,
    registration::ReceiverCredential,
    service::delivery::{ConnectivitySource, DeliveryHost, OriginalTarget, Reception},
};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub(in crate::service) async fn with_enrollment_reception(
    service: &Service,
    credential: ReceiverCredential,
    power: &ConnectivitySource,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    verify: impl AsyncFnOnce(watch::Receiver<DeliveryStatus>),
) {
    let status = updates.delivery.subscribe();
    let mut receiver = Reception::new(service, credential, power.subscribe(), || None);
    let socket = receiver
        .open_enrollment(|status| updates.delivery_status(status))
        .await
        .unwrap();
    let (end, ending) = tokio::sync::oneshot::channel();
    tokio::join!(
        receiver.receive(
            store,
            Some(socket),
            updates,
            updates.inbox.clone(),
            updates.original_target.clone(),
            async {
                let _ = ending.await;
            }
        ),
        async {
            verify(status).await;
            end.send(()).unwrap();
        },
    );
}

#[cfg(windows)]
#[test]
fn registered_start_without_storage_reports_missing_credential_before_connecting() {
    use super::{PairingOperation, PairingStart};

    let (connected, attempts) = std::sync::mpsc::channel();
    let operation = PairingOperation::spawn(
        move || {
            connected.send(()).unwrap();
            None
        },
        || {},
        None,
        PairingStart::Registered,
        drop,
    );
    crate::startup_tests::wait_for(|| operation.worker_finished(), "registered startup");
    let status = operation.delivery_status();
    operation.shutdown();
    assert_eq!(status, DeliveryStatus::MissingCredential);
    assert!(attempts.try_recv().is_err());
}

pub(in crate::service) struct ProgressUpdates {
    delivery: watch::Sender<DeliveryStatus>,
    pub(in crate::service) inbox: Arc<Mutex<Inbox>>,
    pub(in crate::service) original_target: OriginalTarget,
}

impl DeliveryHost for ProgressUpdates {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(0)
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        self.delivery.send_if_modified(|current| {
            if *current == status {
                return false;
            }
            *current = status;
            true
        });
    }
}

pub(in crate::service) fn progress_channel() -> ProgressUpdates {
    ProgressUpdates {
        delivery: watch::channel(DeliveryStatus::Unregistered).0,
        inbox: Default::default(),
        original_target: OriginalTarget::Host(Arc::new(drop)),
    }
}

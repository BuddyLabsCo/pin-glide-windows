use super::{OriginalTarget, PairingProgress, Progress, ProgressUpdates, watch};

#[cfg(windows)]
#[test]
fn registered_start_without_storage_reports_missing_credential_before_connecting() {
    use super::{DeliveryStatus, PairingOperation, PairingStart};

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

pub(in crate::service) fn progress_channel() -> (ProgressUpdates, watch::Receiver<Progress>) {
    let (snapshot, progress) = watch::channel(Progress::Display(PairingProgress::Preparing));
    (
        ProgressUpdates {
            snapshot,
            delivery: watch::channel(super::DeliveryStatus::Unregistered).0,
            delivery_observer: None,
            notify: std::sync::Arc::new(|| {}),
            inbox: Default::default(),
            original_target: OriginalTarget::Host(std::sync::Arc::new(drop)),
            unlocked_epoch: || Some(0),
            authentication: Default::default(),
        },
        progress,
    )
}

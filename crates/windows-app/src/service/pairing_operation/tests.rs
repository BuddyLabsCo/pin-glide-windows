use super::{PairingProgress, Progress, ProgressUpdates, watch};

pub(in crate::service) fn progress_channel() -> (ProgressUpdates, watch::Receiver<Progress>) {
    let (snapshot, progress) = watch::channel(Progress::Display(PairingProgress::Preparing));
    (
        ProgressUpdates {
            snapshot,
            delivery: watch::channel(super::DeliveryStatus::Unregistered).0,
            notify: std::sync::Arc::new(|| {}),
            inbox: Default::default(),
            notify_sms: std::sync::Arc::new(drop),
            unlocked_epoch: || Some(0),
            authentication: Default::default(),
            cancel_authentication: watch::channel(false).0,
        },
        progress,
    )
}

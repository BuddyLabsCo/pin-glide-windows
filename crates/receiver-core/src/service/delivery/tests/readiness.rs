use super::*;

#[test]
fn replaced_connection_ignores_a_late_ready_result() {
    let (queue, _deliveries) = DeliveryQueue::channel();
    let (_changes, changes) = tokio::sync::watch::channel(7);
    let (requests, requested) = tokio::sync::watch::channel(0);
    let (ready, status) = tokio::sync::watch::channel((7, 0, DeliveryStatus::Unregistered));
    assert!(
        queue
            .readiness
            .set(Readiness {
                changes,
                requests,
                status
            })
            .is_ok()
    );

    queue.refresh_readiness();
    let previous = *requested.borrow();
    queue.refresh_readiness();
    let replacement = *requested.borrow();
    assert_ne!(previous, replacement);

    ready.send_replace((7, previous, DeliveryStatus::Ready));
    assert_eq!(queue.connected_status(), DeliveryStatus::Connecting);
    ready.send_replace((7, replacement, DeliveryStatus::Unregistered));
    assert_eq!(queue.connected_status(), DeliveryStatus::Unregistered);
}

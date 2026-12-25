use super::*;

#[test]
fn revocation_at_promotion_discards_a_fully_confirmed_sender_and_held_delivery() {
    let (mut receiver, paused, release) =
        pause_add_sender(AddSenderCheckpoint::Promote, "revoked-before-promotion");
    let mut candidate = receiver.claim("revoked-before-promotion", "new-pairing", "new-sender");
    receiver.deliver("new-pairing", "new-sender", &candidate.key, 1, "Held");
    receiver.deliver(
        "old-pairing",
        "old-sender",
        &OLD_KEY,
        2,
        "Active during confirmation",
    );
    receiver.expect_original("old-pairing", "Original", "Active during confirmation");
    receiver.assert_no_originals();

    candidate.report_receiver();
    candidate.report_sender();
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    receiver.assert_no_originals();
    receiver
        .core
        .commands
        .submit(receiver_core::Command::Delivery(DeliveryStatus::Connecting))
        .unwrap();
    send_event(
        &mut receiver.live,
        json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
    );
    wait_for(
        || receiver.core.snapshot().delivery == DeliveryStatus::Revoked,
        "Delivery accepted revocation",
    );
    assert_eq!(candidate.operation.progress(), PairingProgress::Confirming);
    let pending = state_events(&receiver.core);
    assert!(
        pending
            .iter()
            .skip_while(|state| state.delivery != DeliveryStatus::Connecting)
            .any(|state| state.delivery == DeliveryStatus::Revoked)
    );
    assert!(
        pending.iter().all(|state| state.pairing.is_none()),
        "{pending:?}"
    );
    assert_eq!(receiver.core.snapshot().pairing, None);

    release.send(()).unwrap();
    candidate.expect(PairingProgress::Finished(PairingOutcome::Canceled));
    assert_delete(receiver.request(), "revoked-before-promotion");
    assert!(
        state_events(&receiver.core).contains(&receiver_core::Snapshot {
            delivery: DeliveryStatus::Revoked,
            pairing: Some(PairingStatus::Finished(PairingOutcome::Canceled)),
        })
    );
    receiver.core.stop();

    let reopened = Core::start(test_storage::storage(&receiver.directory), true, || {}).unwrap();
    let saved = reopened.receiver_registration().snapshot();
    assert_eq!(saved.status, receiver_core::RegistrationStatus::Revoked);
    assert!(saved.pairings.is_empty());
    assert!(read_registration(&receiver.path)["provisional_pairing"].is_null());
}

fn state_events(core: &Core) -> Vec<receiver_core::Snapshot> {
    let mut states = Vec::new();
    while let Some(event) = core.next_event() {
        match event {
            Event::State(state) => states.push(state),
            Event::Original(_) => panic!("a held message became visible after revocation"),
            _ => {}
        }
    }
    states
}

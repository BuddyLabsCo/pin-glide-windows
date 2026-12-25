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
    send_event(
        &mut receiver.live,
        json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
    );
    wait_for(
        || receiver.core.snapshot().delivery == DeliveryStatus::Revoked,
        "Delivery accepted revocation",
    );
    assert_eq!(candidate.operation.progress(), PairingProgress::Confirming);

    release.send(()).unwrap();
    candidate.expect(PairingProgress::Finished(PairingOutcome::Canceled));
    assert_delete(receiver.request(), "revoked-before-promotion");
    for event in std::iter::from_fn(|| receiver.core.next_event()) {
        match event {
            Event::State(state) if state.delivery == DeliveryStatus::Revoked => {
                assert!(matches!(
                    state.pairing,
                    None | Some(PairingStatus::Finished(PairingOutcome::Canceled))
                ));
            }
            Event::Original(_) => panic!("a held message became visible after revocation"),
            _ => {}
        }
    }
    receiver.core.stop();

    let reopened = Core::start(test_storage::storage(&receiver.directory), true, || {}).unwrap();
    let saved = reopened.receiver_registration().snapshot();
    assert_eq!(saved.status, receiver_core::RegistrationStatus::Revoked);
    assert!(saved.pairings.is_empty());
    assert!(read_registration(&receiver.path)["provisional_pairing"].is_null());
}

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::*;

#[test]
fn cancellation_releases_the_staged_sender_before_notifying_the_host() {
    let armed = Arc::new(AtomicBool::new(false));
    let gate = armed.clone();
    let (saved, at_wake) = mpsc::channel();
    let mut receiver = Receiver::start(move |path| {
        if gate.swap(false, Ordering::Relaxed) {
            saved.send(read_registration(path)).unwrap();
        }
    });
    let previous = read_registration(&receiver.path);
    let Claimed {
        operation,
        events: _events,
        state: _state,
        report: _report,
        key,
    } = receiver.claim("canceled", "new-pairing", "old-sender");
    receiver.deliver("new-pairing", "old-sender", &key, 1, "Held");
    receiver.deliver(
        "spare-pairing",
        "spare-sender",
        &SPARE_KEY,
        2,
        "Still receiving",
    );
    receiver.expect_original("spare-pairing", "Spare", "Still receiving");
    receiver.assert_no_originals();
    armed.store(true, Ordering::Relaxed);
    operation.cancel();
    assert_delete(receiver.request(), "canceled");
    assert_eq!(
        operation.progress(),
        PairingProgress::Finished(PairingOutcome::Canceled)
    );
    let notified = at_wake.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(notified["provisional_pairing"].is_null());
    assert_eq!(notified["active_pairings"], previous["active_pairings"]);
    assert_eq!(
        notified["protected_receiver_token"],
        previous["protected_receiver_token"]
    );
    receiver.deliver(
        "old-pairing",
        "old-sender",
        &OLD_KEY,
        3,
        "Original still works",
    );
    receiver.expect_original("old-pairing", "Original", "Original still works");
    receiver.assert_no_originals();
}

#[test]
fn expiry_or_removal_discards_held_messages_without_interrupting_other_senders() {
    for removed in [false, true] {
        let mut receiver = Receiver::start(|_| {});
        let previous = read_registration(&receiver.path);
        let mut claimed = receiver.claim("retired", "new-pairing", "old-sender");
        claimed.report_receiver();
        receiver.deliver("new-pairing", "old-sender", &claimed.key, 1, "Discarded");
        let outcome = if removed {
            send_event(
                &mut receiver.live,
                json!({
                    "type":"pairing_removed","version":2,"pairingId":"new-pairing","senderId":"old-sender"
                }),
            );
            assert_delete(receiver.request(), "retired");
            PairingOutcome::Canceled
        } else {
            claimed.state["state"] = json!("expired");
            send_state(&mut claimed.events, &claimed.state);
            PairingOutcome::Expired
        };
        claimed.expect(PairingProgress::Finished(outcome));
        wait_for(
            || read_registration(&receiver.path)["provisional_pairing"].is_null(),
            "staged key removed",
        );
        receiver.assert_registration(&previous);
        receiver.deliver(
            "spare-pairing",
            "spare-sender",
            &SPARE_KEY,
            2,
            "Spare stays online",
        );
        receiver.deliver(
            "old-pairing",
            "old-sender",
            &OLD_KEY,
            3,
            "Old association stays online",
        );
        receiver.expect_original("spare-pairing", "Spare", "Spare stays online");
        receiver.expect_original("old-pairing", "Original", "Old association stays online");
        receiver.assert_no_originals();
    }
}

#[test]
fn failed_promotion_rolls_back_the_candidate_and_keeps_the_original_association() {
    let mut receiver = Receiver::start(|_| {});
    let mut expected = read_registration(&receiver.path);
    let mut claimed = receiver.claim("conflict", "new-pairing", "old-sender");
    claimed.report_receiver();
    receiver.deliver(
        "new-pairing",
        "old-sender",
        &claimed.key,
        1,
        "Discarded on promotion failure",
    );

    // A competing registration change reserved the Pairing ID after confirmation began.
    let conflict = json!({"sender_id":"other-sender","name":"Conflict","protected_key":[]});
    expected["active_pairings"]["new-pairing"] = conflict.clone();
    let mut staged = read_registration(&receiver.path);
    staged["active_pairings"]["new-pairing"] = conflict;
    fs::write(&receiver.path, staged.to_string()).unwrap();
    claimed.report_sender();
    assert_delete(receiver.request(), "conflict");
    claimed.expect(PairingProgress::Finished(PairingOutcome::Failed));
    receiver.assert_registration(&expected);
    receiver.deliver(
        "old-pairing",
        "old-sender",
        &OLD_KEY,
        2,
        "Original after failed promotion",
    );
    receiver.expect_original("old-pairing", "Original", "Original after failed promotion");
    receiver.assert_no_originals();
}

#[test]
fn a_superseded_session_cannot_change_the_newer_attempt_while_its_delete_is_pending() {
    let mut receiver = Receiver::start(|_| {});
    let mut old = receiver.claim("superseded", "old-candidate", "old-sender");
    old.report_receiver();
    receiver.deliver(
        "old-candidate",
        "old-sender",
        &old.key,
        1,
        "Superseded message",
    );
    let current = receiver.start_add();
    let mut first = BufReader::new(receiver.request());
    let second = BufReader::new(receiver.request());
    let (creation, mut deletion) = if first.fill_buf().unwrap().starts_with(b"DELETE ") {
        (second, first)
    } else {
        (first, second)
    };
    let (request, headers, _) = read_request_parts(&mut deletion);
    assert_eq!(
        request,
        "DELETE /v2/pairing-sessions/superseded HTTP/1.1\r\n"
    );
    assert_bearer(&headers, TOKEN);
    old.expect(PairingProgress::Finished(PairingOutcome::Superseded));

    let mut current =
        receiver.accept_claim(current, creation, "current", "new-pairing", "old-sender");
    current.report_receiver();
    let staged = read_registration(&receiver.path);
    no_content(deletion.get_mut());
    wait_for(
        || old.operation.worker_finished(),
        "superseded operation exited",
    );
    assert_eq!(read_registration(&receiver.path), staged);
    receiver.deliver(
        "spare-pairing",
        "spare-sender",
        &SPARE_KEY,
        2,
        "Spare during supersession",
    );
    receiver.expect_original("spare-pairing", "Spare", "Spare during supersession");
    current.report_sender();
    current.expect(PairingProgress::Completed {
        pairing_id: "new-pairing".into(),
    });
    receiver.deliver(
        "new-pairing",
        "old-sender",
        &current.key,
        3,
        "Only the current Sender",
    );
    receiver.expect_original("new-pairing", "Original", "Only the current Sender");
    receiver.assert_no_originals();
}

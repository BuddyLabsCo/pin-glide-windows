#[cfg(feature = "test-support")]
use receiver_core::registration::AddSenderCheckpoint;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::*;

#[cfg(feature = "test-support")]
#[path = "retirement/revocation.rs"]
mod revocation;

enum RetirementEvent {
    Original,
    Finished(PairingOutcome, Value),
}

fn observe_retirement() -> (Receiver, Arc<AtomicBool>, mpsc::Receiver<RetirementEvent>) {
    let (saved, at_wake) = mpsc::channel();
    let armed = Arc::new(AtomicBool::new(false));
    let capture = armed.clone();
    let draining = Mutex::new(());
    let receiver = Receiver::start(move |core| {
        let _draining = draining.lock().unwrap();
        while capture.load(Ordering::Acquire) {
            let Some(event) = core.next_event() else {
                break;
            };
            match event {
                Event::Original(_) => {
                    let _ = saved.send(RetirementEvent::Original);
                }
                Event::State(receiver_core::Snapshot {
                    pairing: Some(PairingStatus::Finished(outcome)),
                    ..
                }) => {
                    capture.store(false, Ordering::Release);
                    let _ = saved.send(RetirementEvent::Finished(
                        outcome,
                        read_registration(core.registration().path()),
                    ));
                }
                _ => {}
            }
        }
    });
    (receiver, armed, at_wake)
}

fn assert_retirement(
    at_wake: mpsc::Receiver<RetirementEvent>,
    expected: PairingOutcome,
    previous: &Value,
) {
    let RetirementEvent::Finished(outcome, notified) =
        at_wake.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("a held message reached the host before the terminal event");
    };
    assert_eq!(outcome, expected);
    assert!(notified["provisional_pairing"].is_null());
    assert_eq!(notified["active_pairings"], previous["active_pairings"]);
    assert_eq!(
        notified["protected_receiver_token"],
        previous["protected_receiver_token"]
    );
}

#[test]
fn cancellation_releases_the_staged_sender_before_notifying_the_host() {
    let (mut receiver, armed, at_wake) = observe_retirement();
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
    armed.store(true, Ordering::Release);
    operation.cancel();
    assert_delete(receiver.request(), "canceled");
    assert_eq!(
        operation.progress(),
        PairingProgress::Finished(PairingOutcome::Canceled)
    );
    assert_retirement(at_wake, PairingOutcome::Canceled, &previous);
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
        let (mut receiver, armed, at_wake) = observe_retirement();
        let previous = read_registration(&receiver.path);
        let mut claimed = receiver.claim("retired", "new-pairing", "old-sender");
        claimed.report_receiver();
        receiver.deliver("new-pairing", "old-sender", &claimed.key, 1, "Discarded");
        receiver.assert_no_originals();
        armed.store(true, Ordering::Release);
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
        // The accepted removal journal can already hide the key from effective reads.
        assert_retirement(at_wake, outcome, &previous);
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
#[cfg(feature = "test-support")]
fn local_cancellation_at_staging_deletes_the_unreported_session() {
    let (receiver, paused, release) = pause_add_sender(AddSenderCheckpoint::Stage, "staging");
    let operation = receiver.start_add();
    let (_events, _, _) = receiver.scan(
        &operation,
        BufReader::new(receiver.request()),
        "staging",
        "new-pairing",
        "old-sender",
    );
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    operation.cancel();
    release.send(()).unwrap();
    assert_delete(receiver.request(), "staging");
    assert_eq!(
        operation.progress(),
        PairingProgress::Finished(PairingOutcome::Canceled)
    );
    assert!(read_registration(&receiver.path)["provisional_pairing"].is_null());
}

#[test]
#[cfg(windows)]
fn rollback_waits_for_registration_writes_to_recover() {
    rollback_with_locked_registration(false);
}

#[test]
#[cfg(windows)]
fn stopping_with_locked_registration_cancels_progress_and_replays_rollback_on_restart() {
    rollback_with_locked_registration(true);
}

#[cfg(windows)]
fn rollback_with_locked_registration(restart: bool) {
    use std::os::windows::fs::OpenOptionsExt;

    let (mut receiver, armed, at_wake) = observe_retirement();
    let inbox = Arc::new(Mutex::new(Default::default()));
    let senders = receiver
        .core
        .registration()
        .watch_pairing_senders("receiver-1", &inbox)
        .unwrap();
    let previous = read_registration(&receiver.path);
    let mut claimed = receiver.claim("locked", "new-pairing", "old-sender");
    assert_eq!(
        senders.matches("new-pairing", "old-sender").unwrap(),
        Some(true)
    );
    claimed.report_receiver();
    receiver.deliver(
        "new-pairing",
        "old-sender",
        &claimed.key,
        1,
        "Discarded after retry",
    );
    receiver.assert_no_originals();
    armed.store(true, Ordering::Release);
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&receiver.path)
        .unwrap();
    claimed.report_sender();
    let mut deletion = BufReader::new(receiver.request());
    let (request, headers, _) = read_request_parts(&mut deletion);
    assert_eq!(request, "DELETE /v2/pairing-sessions/locked HTTP/1.1\r\n");
    assert_bearer(&headers, TOKEN);
    let journal = receiver.path.with_extension("cleanup.json");
    wait_for(
        || journal.is_file(),
        "rollback obligation is durable despite the file lock",
    );
    assert_eq!(claimed.operation.progress(), PairingProgress::Confirming);
    assert!(matches!(at_wake.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert_eq!(
        read_registration(&receiver.path)["provisional_pairing"]["session_id"],
        "locked"
    );

    if restart {
        no_content(deletion.get_mut());
        receiver.core.stop();
        assert!(claimed.operation.worker_finished());
        assert_eq!(
            claimed.operation.progress(),
            PairingProgress::Finished(PairingOutcome::Canceled)
        );
        assert!(journal.is_file());
        assert_eq!(
            read_registration(&receiver.path)["provisional_pairing"]["session_id"],
            "locked"
        );
        drop(lock);

        let restarted =
            Core::start(test_storage::storage(&receiver.directory), true, || {}).unwrap();
        wait_for(|| !journal.exists(), "restart completed the saved rollback");
        receiver.assert_registration(&previous);
        assert_eq!(senders.matches("new-pairing", "old-sender").unwrap(), None);
        restarted.stop();
        return;
    }

    drop(lock);
    assert_retirement(at_wake, PairingOutcome::Failed, &previous);
    assert_eq!(
        claimed.operation.progress(),
        PairingProgress::Finished(PairingOutcome::Failed)
    );
    let reopened = RegistrationStore::from_storage(test_storage::storage(&receiver.directory));
    assert_eq!(reopened.snapshot().unwrap().pairings.len(), 2);
    assert_eq!(
        reopened.receiver_credential().unwrap().receiver_id(),
        "receiver-1"
    );
    receiver.assert_registration(&previous);
    assert_eq!(senders.matches("new-pairing", "old-sender").unwrap(), None);
    receiver.deliver(
        "old-pairing",
        "old-sender",
        &OLD_KEY,
        2,
        "Original after retry",
    );
    receiver.expect_original("old-pairing", "Original", "Original after retry");
    receiver.assert_no_originals();
    no_content(deletion.get_mut());
}

#[test]
#[cfg(feature = "test-support")]
fn cancel_at_promotion_discards_a_fully_confirmed_sender() {
    let (receiver, paused, release) = pause_add_sender(AddSenderCheckpoint::Promote, "confirmed");
    let committed = read_registration(&receiver.path);
    let mut candidate = receiver.claim("confirmed", "new-pairing", "new-sender");
    candidate.report_receiver();
    candidate.report_sender();
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(candidate.operation.progress(), PairingProgress::Confirming);

    candidate.operation.cancel();
    release.send(()).unwrap();
    assert_delete(receiver.request(), "confirmed");
    candidate.expect(PairingProgress::Finished(PairingOutcome::Canceled));
    wait_for(
        || candidate.operation.worker_finished(),
        "the confirmed attempt retired",
    );
    receiver.assert_registration(&committed);
}

#[test]
#[cfg(feature = "test-support")]
fn superseded_local_work_cannot_commit_or_discard_a_newer_candidate() {
    for checkpoint in [AddSenderCheckpoint::Retire, AddSenderCheckpoint::Promote] {
        supersede_at(checkpoint);
    }
}

#[cfg(feature = "test-support")]
fn supersede_at(checkpoint: AddSenderCheckpoint) {
    let (mut receiver, paused, release) = pause_add_sender(checkpoint, "superseded");
    let previous = read_registration(&receiver.path);
    let mut old = receiver.claim("superseded", "old-candidate", "old-sender");
    old.report_receiver();
    receiver.deliver(
        "old-candidate",
        "old-sender",
        &old.key,
        1,
        "Superseded message",
    );
    if checkpoint == AddSenderCheckpoint::Promote {
        old.report_sender();
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let current = receiver.start_add();
    if checkpoint == AddSenderCheckpoint::Retire {
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(old.operation.progress(), PairingProgress::Confirming);
    assert!(old.operation.qr().is_none());
    assert_eq!(
        read_registration(&receiver.path)["provisional_pairing"]["session_id"],
        "superseded"
    );

    let creation = BufReader::new(receiver.request());
    let deletion = if checkpoint == AddSenderCheckpoint::Promote {
        release.send(()).unwrap();
        let deletion = BufReader::new(receiver.request());
        old.expect(PairingProgress::Finished(PairingOutcome::Superseded));
        receiver.assert_registration(&previous);
        Some(deletion)
    } else {
        None
    };
    let mut current =
        receiver.accept_claim(current, creation, "current", "new-pairing", "old-sender");
    current.report_receiver();
    let staged = read_registration(&receiver.path);
    receiver.deliver(
        "new-pairing",
        "old-sender",
        &current.key,
        2,
        "Held by the current attempt",
    );
    let mut deletion = deletion.unwrap_or_else(|| {
        release.send(()).unwrap();
        BufReader::new(receiver.request())
    });
    let (request, headers, _) = read_request_parts(&mut deletion);
    assert_eq!(
        request,
        "DELETE /v2/pairing-sessions/superseded HTTP/1.1\r\n"
    );
    assert_bearer(&headers, TOKEN);
    old.expect(PairingProgress::Finished(PairingOutcome::Superseded));
    assert!(!old.operation.worker_finished());
    assert_eq!(read_registration(&receiver.path), staged);
    receiver.deliver(
        "spare-pairing",
        "spare-sender",
        &SPARE_KEY,
        3,
        "Spare during supersession",
    );
    receiver.expect_original("spare-pairing", "Spare", "Spare during supersession");
    receiver.assert_no_originals();
    current.report_sender();
    current.expect(PairingProgress::Completed {
        pairing_id: "new-pairing".into(),
    });
    receiver.deliver(
        "new-pairing",
        "old-sender",
        &current.key,
        4,
        "Only the current Sender",
    );
    receiver.expect_original("new-pairing", "Original", "Held by the current attempt");
    receiver.expect_original("new-pairing", "Original", "Only the current Sender");
    receiver.assert_no_originals();
    no_content(deletion.get_mut());
    wait_for(
        || old.operation.worker_finished(),
        "superseded operation exited",
    );
}

#[cfg(feature = "test-support")]
fn pause_add_sender(
    checkpoint: AddSenderCheckpoint,
    id: &'static str,
) -> (Receiver, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (enter, paused) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = std::sync::Mutex::new(resume);
    let receiver = Receiver::start_with(
        |_| {},
        |store| {
            store.before_add_sender_for_test(move |point, session| {
                if point == checkpoint && session == id {
                    enter.send(()).unwrap();
                    resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                }
            });
        },
    );
    (receiver, paused, release)
}

use std::{
    io,
    sync::{Arc, Mutex, TryLockError, mpsc},
    time::Duration,
};

use receiver_core::{
    Command, Core, DeliveryStatus, Event,
    delivery::{Arrival, ExtractionState, Inbox, Original, PopupClose, PopupSource, PopupUpdate},
    registration::DeliveryRejection,
};
#[path = "support/storage.rs"]
mod platform;
use platform::storage;

#[path = "support/original.rs"]
mod original;
use original::queue_original;

#[test]
fn process_owns_state_and_disables_queued_events_on_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(&directory);
    let (wake, notified) = mpsc::channel();
    let core = Core::start(storage, true, move || wake.send(()).unwrap()).unwrap();
    notified.recv_timeout(Duration::from_secs(2)).unwrap();
    let Some(Event::State(initial)) = core.next_event() else {
        panic!("missing initial state");
    };
    assert_eq!(core.snapshot(), initial);
    assert_eq!(initial.delivery, DeliveryStatus::Unregistered);

    let storage = core.storage();
    let path = storage.directory.join("registration.json");
    let protected = (storage.protect)(b"fixture").unwrap();
    receiver_core::storage::replace_json(&path, &protected).unwrap();
    let saved: Vec<u8> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_ne!(saved, b"fixture");
    assert_eq!((storage.unprotect)(&saved).unwrap().as_slice(), b"fixture");

    core.commands
        .submit(Command::Delivery(DeliveryStatus::Connecting))
        .unwrap();
    std::thread::scope(|scope| {
        let (started, running) = mpsc::channel();
        let worker = &core;
        scope.spawn(move || {
            worker.run(async {
                started.send(()).unwrap();
                worker.stopped().await;
            })
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        core.stop();
    });
    assert!(core.next_event().is_none());
    assert_eq!(
        core.commands
            .submit(Command::Delivery(DeliveryStatus::Ready))
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Connecting);
    let unconfigured = Core::start(storage.clone(), false, || {}).unwrap();
    assert_eq!(
        unconfigured.snapshot().delivery,
        DeliveryStatus::Unconfigured
    );
}

#[test]
fn replaced_delivery_observer_cannot_publish_state() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(storage(&directory), true, || {}).unwrap();
    let previous = core.commands.begin_delivery().unwrap();
    previous.publish(DeliveryStatus::Ready);
    let active = core.commands.begin_delivery().unwrap();
    previous.publish(DeliveryStatus::Ready);
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
    active.publish(DeliveryStatus::Credential);
    previous.publish(DeliveryStatus::Disconnected);
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
    core.stop();
    active.publish(DeliveryStatus::Ready);
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
    assert!(core.next_event().is_none());
}

#[test]
fn final_otp_publication_and_cleanup_are_ordered() {
    for revoke in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(storage(&directory), true, || {}).unwrap();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
        let arrival = Arrival::capture(None);
        inbox.lock().unwrap().record_code(
            &Original {
                arrival,
                source_time: arrival.time.into(),
                pairing_id: "phone".into(),
                body: String::new(),
            },
            "482913",
        );
        let copy = core.latest_otp().unwrap();

        std::thread::scope(|threads| {
            let (publishing, publication_started) = mpsc::channel();
            let (lock_attempt, attempted) = mpsc::channel();
            let inbox = &inbox;
            let worker = threads.spawn(move || {
                publication_started
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
                let blocked = matches!(inbox.try_lock(), Err(TryLockError::WouldBlock));
                lock_attempt.send(blocked).unwrap();
                let mut inbox = inbox.lock().unwrap();
                if revoke {
                    inbox.revoke();
                } else {
                    inbox.remove_pairing("phone".into());
                }
            });

            let published = copy.with_current(|| {
                publishing.send(()).unwrap();
                assert!(attempted.recv_timeout(Duration::from_secs(2)).unwrap());
                copy.code()
            });
            assert_eq!(published, Some("482913"));
            worker.join().unwrap();
        });
        assert!(core.latest_otp().is_none());
        assert!(
            copy.with_current(|| panic!("cleanup completed before publication"))
                .is_none()
        );
    }
}

#[test]
fn originals_are_excluded_from_snapshots_and_files_and_locked_arrivals_stay_private() {
    let directory = tempfile::tempdir().unwrap();
    let storage = storage(&directory);
    let key = [7u8; 32];
    let registration = serde_json::json!({
        "version": 4,
        "receiver_id": "fixture-receiver",
        "protected_receiver_token": (storage.protect)(b"fixture-secret-token").unwrap(),
        "active_pairings": {
            "phone": {"sender_id": "fixture-sender", "name": "Phone",
                "protected_key": (storage.protect)(&key).unwrap()}
        }
    })
    .to_string();
    let path = directory.path().join("registration.json");
    std::fs::write(&path, &registration).unwrap();
    let core = Core::start(storage, true, || {}).unwrap();
    let initial = core.snapshot();
    let initial_registration = core.registration().snapshot().unwrap();
    assert!(matches!(core.next_event(), Some(Event::State(_))));
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    queue_original(
        &core,
        &inbox,
        Arrival::capture(Some(2)),
        "phone",
        "Phone",
        "fixture-private-body",
    )
    .unwrap();
    let Some(Event::Original(message)) = core.next_event() else {
        panic!("missing targeted original");
    };
    assert_eq!(message.original.body, "fixture-private-body");
    inbox
        .lock()
        .unwrap()
        .record_code(&message.original, "AB07TEST");
    assert_eq!(inbox.lock().unwrap().latest(), Some("AB07TEST"));
    let live_snapshots = format!(
        "{:?} {:?}",
        core.snapshot(),
        core.registration().snapshot().unwrap()
    );
    core.commands.submit(Command::SessionLocked).unwrap();
    assert!(!message.source.is_active());
    queue_original(
        &core,
        &inbox,
        Arrival::capture(None),
        "phone",
        "Phone",
        "fixture-locked-body",
    )
    .unwrap();
    assert!(core.next_event().is_none());
    assert_eq!(core.snapshot(), initial);
    assert_eq!(
        core.registration().snapshot().unwrap(),
        initial_registration
    );
    core.registration()
        .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
        .unwrap();
    core.stop();
    assert_eq!(std::fs::read_to_string(path).unwrap(), registration);
    let snapshots = format!("{initial:?} {initial_registration:?}");
    let files = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()))
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(files.len(), 2);
    for marker in [
        "fixture-secret-token",
        "fixture-private-body",
        "fixture-locked-body",
        "AB07TEST",
        &format!("{key:?}"),
        &serde_json::to_string(&key).unwrap(),
    ] {
        assert!(!snapshots.contains(marker));
        assert!(!live_snapshots.contains(marker));
        assert!(files.iter().all(|file| !file.contains(marker)));
    }
}

#[test]
fn identical_originals_close_independently_and_lock_releases_queued_displays() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(storage(&directory), true, || {}).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let queue = || {
        queue_original(
            &core,
            &inbox,
            Arrival::capture(Some(2)),
            "phone",
            "Phone",
            "Same text",
        )
        .unwrap()
    };
    let (first, dismissed) = queue();
    let (_, delayed) = queue();
    let (_, pending) = queue();
    assert!(matches!(core.next_event(), Some(Event::State(_))));
    let Some(Event::Original(message)) = core.next_event() else {
        panic!("missing first original");
    };
    assert_eq!(message.original.arrival.order, first);
    let Some(Event::Original(waiting)) = core.next_event() else {
        panic!("missing delayed original");
    };
    let close = |reason| {
        core.commands.submit(Command::PopupClosed {
            order: first,
            reason,
        })
    };
    close(PopupClose::Dismissed).unwrap();
    close(PopupClose::Expired).unwrap();
    assert_eq!(dismissed.closed(), Some(PopupClose::Dismissed));
    assert!(waiting.source.is_active());
    assert_eq!(pending.closed(), None);

    let before_lock = Arc::weak_count(&inbox);
    core.commands.submit(Command::SessionLocked).unwrap();
    assert_eq!(Arc::weak_count(&inbox), before_lock - 1);
    assert_eq!(dismissed.closed(), Some(PopupClose::Dismissed));
    assert_eq!(delayed.closed(), Some(PopupClose::Locked));
    assert!(!waiting.source.is_active());
    assert_eq!(pending.closed(), Some(PopupClose::Locked));
    assert!(core.next_event().is_none());
    assert!(inbox.lock().unwrap().accepts("phone"));
}

#[test]
fn removal_releases_only_its_original_and_revocation_rejects_all_late_results() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(storage(&directory), true, || {}).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let queue = |id: &str| {
        queue_original(
            &core,
            &inbox,
            Arrival::capture(Some(1)),
            id,
            id,
            &format!("From {id}"),
        )
    };
    queue("first").unwrap();
    queue("second").unwrap();
    assert_eq!(Arc::weak_count(&inbox), 2);
    inbox.lock().unwrap().remove_pairing("first".into());
    core.commands.submit(Command::Refresh).unwrap();
    assert_eq!(Arc::weak_count(&inbox), 1);
    assert!(queue("first").is_err());
    let mut originals = std::iter::from_fn(|| core.next_event()).filter_map(|event| match event {
        Event::Original(message) => Some(message.original.body),
        _ => None,
    });
    assert_eq!(originals.next().as_deref(), Some("From second"));
    assert_eq!(originals.next(), None);

    queue("second").unwrap();
    inbox.lock().unwrap().revoke();
    core.commands.submit(Command::Refresh).unwrap();
    assert_eq!(Arc::weak_count(&inbox), 0);
    assert_eq!(originals.next(), None);
    assert!(queue("second").is_err());
}

#[test]
fn extraction_updates_follow_their_original_and_stop_at_popup_close() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(storage(&directory), true, || {}).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let queue = |name| {
        queue_original(
            &core,
            &inbox,
            Arrival::capture(Some(1)),
            name,
            name,
            "Sample",
        )
        .unwrap()
    };
    let (first, phone) = queue("Phone");
    let (second, tablet) = queue("Tablet");
    let update = |source: &PopupSource, state| {
        core.commands.submit(Command::PopupUpdate(PopupUpdate::new(
            source.clone(),
            state,
        )))
    };
    update(&phone, ExtractionState::Pending).unwrap();
    update(&tablet, ExtractionState::Finished(Some("AB07".into()))).unwrap();
    let mut events = std::iter::from_fn(|| core.next_event());
    assert!(matches!(events.next(), Some(Event::State(_))));
    assert!(
        matches!(events.next(), Some(Event::Original(message)) if message.original.arrival.order == first)
    );
    assert!(
        matches!(events.next(), Some(Event::Original(message)) if message.original.arrival.order == second)
    );
    assert!(
        matches!(events.next(), Some(Event::PopupUpdate(update)) if update.source.order() == first && update.state == ExtractionState::Pending)
    );
    assert!(
        matches!(events.next(), Some(Event::PopupUpdate(update)) if update.source.order() == second && update.state == ExtractionState::Finished(Some("AB07".into())))
    );

    update(&phone, ExtractionState::Finished(Some("1234".into()))).unwrap();
    core.commands
        .submit(Command::PopupClosed {
            order: first,
            reason: PopupClose::Dismissed,
        })
        .unwrap();
    assert!(update(&phone, ExtractionState::Pending).is_err());
    assert!(events.next().is_none());
    update(&tablet, ExtractionState::Pending).unwrap();
    inbox.lock().unwrap().remove_pairing("Tablet".into());
    assert!(events.next().is_none());
    assert!(update(&tablet, ExtractionState::Finished(None)).is_err());
}

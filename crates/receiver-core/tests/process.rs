use std::{
    io,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use receiver_core::{
    Command, Core, DeliveryStatus, Event, Storage,
    delivery::{Arrival, Inbox, Original},
};
use zeroize::Zeroizing;

fn storage(directory: &tempfile::TempDir) -> Storage {
    Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.iter().map(|byte| !byte).collect()),
        unprotect: |bytes| Ok(Zeroizing::new(bytes.iter().map(|byte| !byte).collect())),
    }
}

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
fn removal_releases_only_its_original_and_revocation_rejects_all_late_results() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(storage(&directory), true, || {}).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let queue = |id: &str| {
        let arrival = Arrival::capture(Some(1));
        let original = Original {
            source_time: arrival.time,
            arrival,
            pairing_id: id.to_owned(),
            body: format!("From {id}"),
        };
        core.commands
            .submit(Command::Received(original.from_sender(id.into(), &inbox)))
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

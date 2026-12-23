use std::{io, sync::mpsc, time::Duration};

use receiver_core::{Command, Core, DeliveryStatus, Event, Storage};
use zeroize::Zeroizing;

#[test]
fn process_owns_state_and_disables_queued_events_on_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let storage = Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.iter().map(|byte| !byte).collect()),
        unprotect: |bytes| Ok(Zeroizing::new(bytes.iter().map(|byte| !byte).collect())),
    };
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

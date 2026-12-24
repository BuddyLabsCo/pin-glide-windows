use std::{
    fs,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::{Core, Storage};

#[test]
fn a_failed_consent_write_still_cancels_outstanding_extraction() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("core-settings.json");
    let store = super::SettingsStore::open(path.clone());
    store.set_enabled(true).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(path).unwrap();

    let canceled = store.cancellations();
    assert!(store.set_enabled(false).is_err());
    assert!(canceled.has_changed().unwrap());
    assert!(store.snapshot().enabled);
}

#[test]
fn shutdown_waits_for_accepted_save_before_releasing_the_core() {
    let directory = tempfile::tempdir().unwrap();
    let storage = Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    };
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    let path = directory.path().join("core-settings.json");
    core.set_extraction_enabled(false).unwrap();
    let previous = fs::read(&path).unwrap();
    let hold = path.with_extension("hold");
    fs::write(&hold, []).unwrap();

    thread::scope(|scope| {
        let save = scope.spawn(|| core.set_extraction_enabled(true));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.with_extension("accepted").exists() {
            assert!(Instant::now() < deadline, "save never entered the writer");
            thread::sleep(Duration::from_millis(5));
        }
        let (started, starting) = mpsc::channel();
        let (finished, stopped) = mpsc::channel();
        let core_ref = &core;
        let stop = scope.spawn(move || {
            started.send(()).unwrap();
            core_ref.stop();
            finished.send(()).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            stopped.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        assert_eq!(fs::read(&path).unwrap(), previous);
        fs::remove_file(hold).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        // Inspect durable state before joining the writer.
        let restarted = Core::start(storage, false, || {}).unwrap();
        assert!(restarted.settings().enabled);
        assert!(core.set_extraction_enabled(false).is_err());
        save.join().unwrap().unwrap();
        stop.join().unwrap();
    });
}

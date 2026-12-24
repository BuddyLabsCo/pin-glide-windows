use super::*;
use receiver_core::registration::pending_add::AddSenderGuard;

#[test]
fn malformed_successes_preserve_both_keys_until_a_valid_empty_snapshot() {
    for malformed in [
        "[[]]",
        r#"{"items":[],"partial":true}"#,
        r#"{"items":[["fixture-pairing","fixture-sender"]]}"#,
        r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender","partial":true}]}"#,
        r#"{"items":[],"items":[]}"#,
    ] {
        let (_directory, core) = registered_core();
        two_senders(&core);
        let path = core.registration().path();
        let saved = fs::read(path).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (retried, retry) = oneshot::channel();
        let (release, released) = mpsc::channel();
        let peer = thread::spawn(move || {
            let tls = tls::acceptor();
            respond(&listener, &tls, "200 OK", malformed);
            let query = query(&listener, &tls);
            retried.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            reply(query, "200 OK", EMPTY).unwrap();
        });
        run_registered(&core, &service, &offline(), async {
            retry.await.unwrap();
            assert_eq!(
                pairings(&core),
                ["fixture-pairing", "removed-pairing"],
                "{malformed}"
            );
            assert_eq!(fs::read(path).unwrap(), saved);
            release.send(()).unwrap();
            wait_for(|| pairings(&core).is_empty()).await;
        });
        peer.join().unwrap();
    }
}

const PROVISIONAL: &str = r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender"},{"pairingId":"new-pairing","senderId":"new-sender"}]}"#;

#[test]
fn restart_surfaces_an_abandoned_provisional_pairing_without_its_key() {
    let (directory, core) = registered_core();
    let store = core.registration();
    let reference = provisional();
    let guard = AddSenderGuard::new(store, reference.session_id);
    store
        .commit_provisional(&reference, &[9; 32], true)
        .unwrap();
    drop(guard);
    drop(core);
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let peer = thread::spawn(move || respond(&listener, &tls::acceptor(), "200 OK", PROVISIONAL));
    run_registered(&core, &service, &offline(), async {
        wait_for(|| pairings(&core) == ["fixture-pairing", "new-pairing"]).await;
        let snapshot = core.registration().snapshot().unwrap();
        assert!(snapshot.pairings[1].needs_repair);
    });
    peer.join().unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(core.registration().path()).unwrap()).unwrap();
    assert!(saved["provisional_pairing"].is_null());
    assert_eq!(
        saved["active_pairings"]["new-pairing"]["protected_key"],
        json!([])
    );
}

#[test]
fn a_listed_live_provisional_pairing_can_still_promote_its_key() {
    let (_directory, core) = registered_core();
    two_senders(&core);
    let store = core.registration();
    let reference = provisional();
    let _guard = AddSenderGuard::new(store, reference.session_id);
    store
        .commit_provisional(&reference, &[9; 32], true)
        .unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (refreshed, refresh) = oneshot::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        respond(&listener, &tls, "200 OK", PROVISIONAL);
        let _retry = query(&listener, &tls);
        refreshed.send(()).unwrap();
    });
    run_registered(&core, &service, &offline(), async {
        refresh.await.unwrap();
        wait_for(|| pairings(&core) == ["fixture-pairing"]).await;
        assert_eq!(
            store
                .finish_add_sender(reference.session_id, reference.receiver_id, true)
                .unwrap()
                .as_deref(),
            Some("new-pairing")
        );
        let snapshot = store.snapshot().unwrap();
        assert!(!snapshot.pairings[1].needs_repair);
    });
    peer.join().unwrap();
}

fn provisional() -> PairingReference<'static> {
    PairingReference {
        session_id: "add",
        receiver_id: "fixture-receiver",
        pairing_id: "new-pairing",
        sender_id: "new-sender",
    }
}

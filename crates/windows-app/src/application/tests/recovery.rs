use std::{fs, io::BufReader, path::Path, sync::Mutex};

use receiver_core::registration::PairingSenders;
use serde_json::Value;
use slint::Model;
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

use super::*;
use crate::service::PairingProgress;

#[path = "recovery/late_delivery_status.rs"]
mod late_delivery_status;

#[test]
fn recovery_restarts_with_the_same_receiver_and_delivers_only_for_surviving_pairings() {
    in_test_process(|directory| {
        crate::startup_tests::select_test_backend().unwrap();
        for (keep_sender, reject_upgrade) in [(false, false), (true, false), (true, true)] {
            let (path, old) = seed_old_receiver(directory, keep_sender);
            let (listener, service) = listen();
            let tls = acceptor();
            let process = Process::start(Some(service.clone())).unwrap();
            let stale = if keep_sender && !reject_upgrade {
                Some(hold_old_reconciliation(&tls, &listener, service.clone()))
            } else {
                reject_old_upgrade(&tls, &listener);
                None
            };
            let process = if keep_sender {
                process
            } else {
                stage_abandoned_key();
                drop(process);
                Process::start(Some(service.clone())).unwrap()
            };

            let operation = start_operation(PairingStart::RecoverReceiver).unwrap();
            issue_recovery(&tls, &listener, &operation, keep_sender);
            let stalled = accept_request(&tls, &listener, Duration::from_secs(5));
            let mut stalled = BufReader::new(stalled);
            let (line, headers, _) = read_request_parts(&mut stalled);
            assert_eq!(line, "GET /v2/receiver/events HTTP/1.1\r\n");
            assert_bearer(&headers, RECEIVER_TOKEN);
            let staging: Value =
                serde_json::from_slice(&fs::read(path.with_extension("pending.json")).unwrap())
                    .unwrap();
            assert!(staging["provisional_pairing"].is_null());
            assert_eq!(staging["enrollment"]["recovering_receiver"], true);
            let committed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                committed["protected_receiver_token"],
                old["protected_receiver_token"]
            );
            assert_eq!(committed["active_pairings"], old["active_pairings"]);
            if reject_upgrade {
                write_response(stalled.get_mut(), "401 Unauthorized", &json!({}));
                wait_for(
                    || {
                        matches!(
                            operation.current(),
                            PairingProgress::Finished(
                                receiver_core::pairing::PairingOutcome::Failed
                            )
                        )
                    },
                    "the first upgrade rejection reached the recovery operation",
                );
                assert!(
                    !current_core()
                        .unwrap()
                        .registration()
                        .has_pending_enrollment()
                );
                let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(after, committed);
                operation.shutdown();
                drop(process);
                continue;
            }
            operation.shutdown();
            drop(process);

            let process = Process::start(Some(service.clone())).unwrap();
            assert!(ui::start_receiver());
            let mut socket =
                accept_delivery(accept_request(&tls, &listener, Duration::from_secs(5)));
            let first_refresh = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
            assert!(
                current_core()
                    .unwrap()
                    .registration()
                    .recovery_refresh_pending()
                    .unwrap()
            );
            assert_ne!(
                current_core().unwrap().snapshot().delivery,
                DeliveryStatus::Ready
            );
            drop(process);
            assert_peer_left(&mut socket);
            drop(first_refresh);

            let process = Process::start(Some(service.clone())).unwrap();
            assert!(
                !ui::start_receiver(),
                "the replacement R is already committed"
            );
            let mut socket =
                accept_delivery(accept_request(&tls, &listener, Duration::from_secs(5)));
            let mut refresh = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
            let core = current_core().unwrap();
            let store = core.registration();
            let metadata = store.metadata().unwrap();
            assert!(metadata.has_registration);
            assert_eq!(metadata.sender_name("pairing-1"), None);
            assert_eq!(metadata.sender_name("pairing-2"), None);
            assert!(!store.has_pairings().unwrap());
            let inbox = Arc::new(Mutex::new(receiver_core::delivery::Inbox::default()));
            let senders = store.watch_pairing_senders("receiver-1", &inbox).unwrap();
            assert_visible_senders(&senders, false, false);
            let prior_rejections = diagnostic_rejections(&path);
            drop(core);
            send_authenticated_delivery(
                &mut socket,
                "pairing-1",
                "sender-1",
                &[b'K'; 32],
                ("lost", 1),
                json!({"type":"verification_message","smsText":"Removed Sender"}),
            );
            send_authenticated_delivery(
                &mut socket,
                "pairing-2",
                "sender-2",
                &[b'K'; 32],
                ("backup", 2),
                json!({"type":"verification_message","smsText":"Surviving Sender"}),
            );
            socket.send(Message::Ping(vec![9].into())).unwrap();
            assert_eq!(socket.read().unwrap(), Message::Pong(vec![9].into()));
            let items = if keep_sender {
                vec![
                    json!({"pairingId":"pairing-2","senderId":"sender-2"}),
                    json!({"pairingId":"foreign","senderId":"unknown-sender"}),
                ]
            } else {
                vec![]
            };
            write_response(&mut refresh, "200 OK", &json!({"items":items}));
            assert_receipt(&mut socket, "sender-1", "lost");
            assert_receipt(&mut socket, "sender-2", "backup");

            let core = current_core().unwrap();
            let expected_status = if keep_sender {
                DeliveryStatus::Ready
            } else {
                DeliveryStatus::Unregistered
            };
            wait_for(
                || {
                    !core.registration().recovery_refresh_pending().unwrap()
                        && core.snapshot().delivery == expected_status
                },
                "the recovered registration is reconciled",
            );
            assert_visible_senders(&senders, false, keep_sender);
            assert_originals(&core, &path, prior_rejections, keep_sender);
            ui::open();
            assert_recovery_views(&core, &path, keep_sender, expected_status);
            if let Some((old, release)) = stale {
                release.send(()).unwrap();
                old.shutdown();
                ui::refresh_progress();
                assert_recovery_views(&core, &path, keep_sender, expected_status);
            }
            assert!(
                listener.accept().is_err(),
                "one refresh on the recovered connection"
            );
            drop(core);
            drop(process);
            assert_peer_left(&mut socket);
        }
    });
}

fn assert_visible_senders(senders: &PairingSenders, approving: bool, backup: bool) {
    assert_eq!(
        senders.matches("pairing-1", "sender-1").unwrap(),
        approving.then_some(true)
    );
    assert_eq!(
        senders.matches("pairing-2", "sender-2").unwrap(),
        backup.then_some(true)
    );
}

fn seed_old_receiver(directory: &Path, keep_sender: bool) -> (std::path::PathBuf, Value) {
    let path = register(directory, "Approving Sender");
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    old["protected_receiver_token"] =
        json!((crate::platform_storage(directory.into()).protect)(b"old-r").unwrap());
    if keep_sender {
        old["active_pairings"]["pairing-2"] = json!({
            "sender_id":"sender-2", "name":"Backup Sender",
            "protected_key":old["active_pairings"]["pairing-1"]["protected_key"]
        });
    }
    fs::write(&path, old.to_string()).unwrap();
    (path, old)
}

fn reject_old_upgrade(tls: &native_tls::TlsAcceptor, listener: &std::net::TcpListener) {
    let operation = start_operation(PairingStart::Registered).unwrap();
    let mut upgrade = BufReader::new(accept(tls, listener));
    let (line, headers, _) = read_request_parts(&mut upgrade);
    assert_eq!(line, "GET /v2/receiver/events HTTP/1.1\r\n");
    assert_bearer(&headers, "old-r");
    write_response(upgrade.get_mut(), "401 Unauthorized", &json!({}));
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Credential,
        "old R was rejected",
    );
    operation.shutdown();
}

fn stage_abandoned_key() {
    use receiver_core::registration::PairingReference;

    let core = current_core().unwrap();
    let store = core.registration();
    store
        .commit_provisional(
            &PairingReference {
                session_id: "abandoned",
                receiver_id: "abandoned",
                pairing_id: "abandoned",
                sender_id: "sender",
            },
            &[7; 32],
            false,
        )
        .unwrap();
    assert!(store.path().with_extension("pending.json").exists());
    assert!(!store.has_pending_enrollment());
}

fn hold_old_reconciliation(
    tls: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    service: Service,
) -> (PairingOperation, mpsc::Sender<()>) {
    let (entered, waiting) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let mut store = current_core().unwrap().registration().clone();
    store.before_reconcile_for_test(move || {
        entered.send(()).unwrap();
        let _ = proceed
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(45));
    });
    let operation = PairingOperation::spawn(
        move || Some(service),
        || {},
        Some(store),
        PairingStart::Registered,
        drop,
    );
    let mut socket = socket::accept_socket(accept(tls, listener), "/v2/receiver/events", "old-r");
    let mut refresh = accept_pairing_snapshot(tls, listener, "old-r");
    write_response(
        &mut refresh,
        "200 OK",
        &json!({
            "items":[{"pairingId":"pairing-1","senderId":"sender-1"}]
        }),
    );
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    socket
        .close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "credential_invalid".into(),
        }))
        .unwrap();
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Credential,
        "old R was rejected",
    );
    (operation, release)
}

fn diagnostic_rejections(path: &Path) -> usize {
    fs::read_to_string(path.with_file_name("diagnostics.log")).map_or(0, |log| {
        log.lines()
            .filter(|line| line.ends_with(" PairingKeyUnavailable"))
            .count()
    })
}

fn assert_originals(core: &Core, path: &Path, prior_rejections: usize, keep_sender: bool) {
    let expected = if keep_sender {
        vec!["Surviving Sender"]
    } else {
        vec![]
    };
    let mut originals = Vec::new();
    wait_for(
        || {
            while let Some(event) = core.next_event() {
                if let Event::Original(message) = event {
                    originals.push(message.original.body.to_string());
                }
            }
            diagnostic_rejections(path) >= prior_rejections + (2 - expected.len())
                && originals.len() >= expected.len()
        },
        "all synthetic deliveries finished authentication",
    );
    assert_eq!(originals, expected);
}

fn assert_recovery_views(
    core: &Core,
    path: &Path,
    keep_sender: bool,
    expected_status: DeliveryStatus,
) {
    let store = core.registration();
    let metadata = store.metadata().unwrap();
    assert!(metadata.has_registration);
    assert_eq!(metadata.sender_name("pairing-1"), None);
    assert_eq!(
        metadata.sender_name("pairing-2"),
        keep_sender.then_some("Backup Sender")
    );
    assert_eq!(store.has_pairings().unwrap(), keep_sender);
    assert_eq!(
        store.receiver_credential().unwrap().receiver_id(),
        "receiver-1"
    );
    assert_eq!(core.snapshot().delivery, expected_status);
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let pairings = saved["active_pairings"].as_object().unwrap();
    let expected = if keep_sender {
        vec!["pairing-2"]
    } else {
        vec![]
    };
    assert_eq!(
        pairings.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        store.snapshot().unwrap().status,
        receiver_core::registration::RegistrationStatus::Registered
    );
    let main = ui::visible_main().unwrap();
    assert!(!main.get_receiver_credential_missing());
    let rows = main.get_sender_devices();
    assert_eq!(rows.row_count(), expected.len());
    if let Some(row) = rows.row_data(0) {
        assert_eq!(row.pairing_id, "pairing-2");
        assert_eq!(row.name, "Backup Sender");
    }
}

fn issue_recovery(
    tls: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    operation: &PairingOperation,
    keep_sender: bool,
) {
    let mut request = BufReader::new(accept(tls, listener));
    let (line, headers, body) = read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    assert!(
        !headers
            .iter()
            .any(|h| h.to_ascii_lowercase().starts_with("authorization:"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"mode":"recover_receiver","receiverId":"receiver-1"})
    );
    let mut session = snapshot("recovery", "awaiting_authorization", 30);
    session["mode"] = json!("recover_receiver");
    write_response(
        request.get_mut(),
        "201 Created",
        &json!({
            "session":session,"pairingToken":TOKEN,"pairingTokenExpiresAt":session["expiresAt"]
        }),
    );
    let mut events = accept_events(accept(tls, listener), "recovery");
    send_state(&mut events, &session);
    wait_for(
        || matches!(operation.current(), PairingProgress::Waiting { .. }),
        "recovery QR",
    );
    session["state"] = json!("awaiting_confirmation");
    session["senderId"] = json!("sender-1");
    // The approving Sender reported that it lost its key.
    session["senderConfirmed"] = json!(true);
    send_state(&mut events, &session);
    let mut request = BufReader::new(accept(tls, listener));
    let (line, headers, body) = read_request_parts(&mut request);
    assert_eq!(
        line,
        "POST /v2/pairing-sessions/recovery/complete HTTP/1.1\r\n"
    );
    assert_bearer(&headers, TOKEN);
    let retained = if keep_sender {
        vec!["pairing-1", "pairing-2"]
    } else {
        vec!["pairing-1"]
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"keyConfirmation":"confirmed","retainedPairingIds":retained})
    );
    session["state"] = json!("credential_ready");
    session["receiverConfirmed"] = json!(true);
    write_response(request.get_mut(), "200 OK", &session);

    let mut redemption = BufReader::new(accept(tls, listener));
    assert_redeem(&mut redemption, "recovery", 0);
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({"receiverId":"receiver-1","receiverToken":RECEIVER_TOKEN}),
    );
}

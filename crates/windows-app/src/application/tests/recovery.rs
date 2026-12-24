use std::{fs, io::BufReader};

use serde_json::Value;

use super::*;
use crate::service::PairingProgress;

#[test]
fn recovery_restarts_with_the_same_receiver_and_delivers_only_for_surviving_pairings() {
    in_test_process(|directory| {
        for (keep_sender, reject_upgrade) in [(false, false), (true, false), (true, true)] {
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
            let (listener, service) = listen();
            let tls = acceptor();
            let process = Process::start(Some(service.clone())).unwrap();
            let old_credential = current_core()
                .unwrap()
                .registration()
                .receiver_credential()
                .unwrap();
            let old_operation = start_operation(PairingStart::Registered).unwrap();
            let mut upgrade = BufReader::new(accept(&tls, &listener));
            let (line, headers, _) = read_request_parts(&mut upgrade);
            assert_eq!(line, "GET /v2/receiver/events HTTP/1.1\r\n");
            assert_bearer(&headers, "old-r");
            write_response(upgrade.get_mut(), "401 Unauthorized", &json!({}));
            wait_for(
                || old_operation.delivery_status() == DeliveryStatus::Credential,
                "old R was rejected",
            );
            old_operation.shutdown();

            let operation = start_operation(PairingStart::RecoverReceiver).unwrap();
            issue_recovery(&tls, &listener, &operation, keep_sender);
            let stalled = accept_request(&tls, &listener, Duration::from_secs(5));
            let mut stalled = BufReader::new(stalled);
            let (line, headers, _) = read_request_parts(&mut stalled);
            assert_eq!(line, "GET /v2/receiver/events HTTP/1.1\r\n");
            assert_bearer(&headers, RECEIVER_TOKEN);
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
            socket
                .send(tokio_tungstenite::tungstenite::Message::Ping(
                    vec![9].into(),
                ))
                .unwrap();
            assert_eq!(
                socket.read().unwrap(),
                tokio_tungstenite::tungstenite::Message::Pong(vec![9].into())
            );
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
            let stored = core.registration().snapshot().unwrap();
            assert_eq!(
                stored.status,
                receiver_core::registration::RegistrationStatus::Registered
            );
            assert_eq!(stored.pairings.len(), usize::from(keep_sender));
            assert_eq!(
                core.registration()
                    .receiver_credential()
                    .unwrap()
                    .receiver_id(),
                "receiver-1"
            );
            if keep_sender {
                assert_eq!(stored.pairings[0].name, "Backup Sender");
                let mut original = None;
                wait_for(
                    || {
                        original = core.next_event().and_then(|event| match event {
                            Event::Original(message) => Some(message),
                            _ => None,
                        });
                        original.is_some()
                    },
                    "surviving Sender delivered",
                );
                assert_eq!(original.unwrap().original.body, "Surviving Sender");
            }
            core.run(async {
                assert!(matches!(
                    old_credential.connect(&service).await,
                    Err(receiver_core::service::SubscriptionError::CredentialUnavailable)
                ));
            });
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

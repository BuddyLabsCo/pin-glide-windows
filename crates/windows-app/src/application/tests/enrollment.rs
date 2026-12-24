use std::{fs, io::BufReader, os::windows::fs::OpenOptionsExt, rc::Rc, time::Instant};

use receiver_core::{PairingStatus, pairing::PairingOutcome};

use super::*;

#[test]
fn authoritative_empty_pairings_leave_main_registered_and_the_tray_not_ready() {
    main_reflects_snapshot(false);
}

#[test]
fn main_removes_one_of_two_senders_while_the_tray_stays_ready() {
    main_reflects_snapshot(true);
}

#[test]
fn main_refreshes_sender_repair_after_key_loss_and_recovery_on_resume() {
    use slint::Model;

    in_test_process(|directory| {
        crate::startup_tests::select_test_backend().unwrap();
        let path = register(directory, "Phone");
        let saved = fs::read(&path).unwrap();
        let (listener, service) = listen();
        let peer = thread::spawn(move || {
            let tls = acceptor();
            let snapshot = json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]});
            let mut socket = accept_delivery(respond_before_delivery(&tls, &listener, &snapshot));
            write_response(
                &mut accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN),
                "200 OK",
                &snapshot,
            );
            for _ in 0..2 {
                assert!(socket.read().unwrap().is_ping());
                socket.flush().unwrap();
            }
            assert_peer_left(&mut socket);
        });
        let process = Process::start(Some(service)).unwrap();
        assert!(!ui::start_receiver());
        let core = current_core().unwrap();
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "initial Delivery is ready",
        );
        dispatch();
        ui::open();
        let main = ui::visible_main().unwrap();
        let needs_repair = || main.get_sender_devices().row_data(0).unwrap().needs_repair;
        assert!(!needs_repair());
        let mut broken: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        broken["active_pairings"]["pairing-1"]["protected_key"] = json!([]);
        for (bytes, status, repair) in [
            (
                serde_json::to_vec(&broken).unwrap(),
                DeliveryStatus::Unregistered,
                true,
            ),
            (saved, DeliveryStatus::Ready, false),
        ] {
            crate::service::power_changed(true);
            wait_for(
                || core.snapshot().delivery == DeliveryStatus::Suspended,
                "simulated suspension",
            );
            dispatch();
            fs::write(&path, bytes).unwrap();
            crate::service::power_changed(false);
            wait_for(
                || {
                    dispatch();
                    platform::delivery_status() == status && needs_repair() == repair
                },
                "the open Main window reflects the Pairing key after resume",
            );
        }
        drop(process);
        peer.join().unwrap();
    });
}

#[test]
fn repeated_startup_keeps_the_first_enrollment_socket_until_core_stops_it() {
    in_test_process(|directory| {
        let (listener, service) = listen();
        let path = crate::registration_fixture::issued(directory, &listener);
        let process = Process::start(Some(service)).unwrap();
        assert!(ui::start_receiver());
        let core = current_core().unwrap();
        let tls = acceptor();
        let upgrade = accept_request(&tls, &listener, Duration::from_secs(5));
        assert_eq!(
            start_reception(),
            ReceptionStartup::PendingEnrollment {
                recovering_receiver: false
            }
        );
        let mut socket = accept_delivery(upgrade);
        let mut query = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
        write_response(
            &mut query,
            "200 OK",
            &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
        );
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "promoted reception is ready",
        );
        assert!(path.exists() && !path.with_extension("pending.json").exists());
        core.stop_reception();
        assert_peer_left(&mut socket);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        drop(process);
    });
}

fn main_reflects_snapshot(keep_sender: bool) {
    use slint::Model;

    in_test_process(|directory| {
        let path = register(directory, "First Sender");
        let first = json!({"pairingId":"pairing-1","senderId":"sender-1"});
        let mut items = vec![first.clone()];
        if keep_sender {
            let mut saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            saved["active_pairings"]["pairing-2"] = json!({
                "sender_id":"sender-2", "name":"Second Sender",
                "protected_key":saved["active_pairings"]["pairing-1"]["protected_key"]
            });
            fs::write(&path, saved.to_string()).unwrap();
            items.push(json!({"pairingId":"pairing-2","senderId":"sender-2"}));
        }
        let before = items.len();
        let after = usize::from(keep_sender);
        let end_status = if keep_sender {
            DeliveryStatus::Ready
        } else {
            DeliveryStatus::Unregistered
        };
        let initial = json!({"items":items});
        let final_snapshot = json!({"items":if keep_sender { vec![first] } else { vec![] }});
        let (listener, service) = listen();
        let instance = platform::Instance::claim(true).unwrap().unwrap();
        let (visible, ready) = mpsc::channel();
        let server = thread::spawn(move || {
            let tls = acceptor();
            let mut delivery = accept_delivery(respond_before_delivery(&tls, &listener, &initial));
            let mut refresh = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
            ready.recv_timeout(Duration::from_secs(8)).unwrap();
            write_response(&mut refresh, "200 OK", &final_snapshot);
            assert_peer_left(&mut delivery);
        });
        let timer = slint::Timer::default();
        let observed = Rc::new(std::cell::Cell::new(false));
        run_with_connection(
            instance,
            true,
            || {
                crate::startup_tests::select_test_backend()?;
                let observed = observed.clone();
                let visible = visible.clone();
                let started = std::cell::Cell::new(false);
                let deadline = Instant::now() + Duration::from_secs(8);
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(10),
                    move || {
                        if let Some(main) = ui::visible_main() {
                            let rows = main.get_sender_devices().row_count();
                            match (platform::delivery_status(), rows) {
                                (DeliveryStatus::Ready, count)
                                    if count == before && !started.replace(true) =>
                                {
                                    visible.send(()).unwrap();
                                }
                                (status, count)
                                    if status == end_status && count == after && started.get() =>
                                {
                                    assert!(!main.get_receiver_credential_missing());
                                    if keep_sender {
                                        assert_eq!(
                                            main.get_sender_devices().row_data(0).unwrap().name,
                                            "First Sender"
                                        );
                                    }
                                    observed.set(true);
                                }
                                _ => {}
                            }
                        }
                        if observed.get() || Instant::now() >= deadline {
                            slint::quit_event_loop().unwrap();
                        }
                    },
                );
                Ok(())
            },
            platform::Instance::listen,
            move || Some(service),
        )
        .unwrap();
        timer.stop();
        assert!(
            observed.get(),
            "Main and tray never reflected the final snapshot"
        );
        server.join().unwrap();
    });
}

#[test]
fn delayed_backend_attaches_the_rejected_receiver_to_main() {
    use slint::Model;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    in_test_process(|directory| {
        let (listener, service) = listen();
        let _path = crate::registration_fixture::issued(directory, &listener);
        let instance = platform::Instance::claim(true).unwrap().unwrap();
        let (finished, closed) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut socket = accept_delivery(accept(&acceptor(), &listener));
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "policy_violation".into(),
                }))
                .unwrap();
            assert_peer_left(&mut socket);
            closed.recv_timeout(Duration::from_secs(8)).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        });
        run_with_connection(
            instance,
            true,
            || {
                let core = current_core().unwrap();
                wait_for(
                    || core.snapshot().delivery == DeliveryStatus::Credential,
                    "Close 1008 before backend readiness",
                );
                crate::startup_tests::select_test_backend()?;
                slint::invoke_from_event_loop(|| {
                    assert!(ui::visible_pairing().is_none());
                    let main = ui::visible_main().unwrap();
                    assert!(main.get_receiver_credential_missing());
                    assert_eq!(main.get_sender_devices().row_count(), 0);
                    slint::quit_event_loop().unwrap();
                })
                .unwrap();
                Ok(())
            },
            platform::Instance::listen,
            move || Some(service),
        )
        .unwrap();
        finished.send(()).unwrap();
        server.join().unwrap();
    });
}

#[test]
fn application_exit_resumes_redemption_and_then_the_saved_receiver_credential() {
    in_test_process(|_| {
        let (listener, service) = listen();
        let tls = acceptor();
        let process = Process::start(Some(service.clone())).unwrap();
        let original_core = Arc::downgrade(&current_core().unwrap());
        let operation = start_operation(PairingStart::Fresh).unwrap();
        let (mut first, _) = first_redemption(&listener, &operation, "fresh");
        let operation_id = assert_redeem(&mut first, "fresh", 0);
        assert!(!operation_id.is_empty());
        let saved = current_core()
            .unwrap()
            .registration()
            .enrollment()
            .unwrap()
            .unwrap();
        assert_eq!(saved.operation_id, operation_id);
        retire(operation);
        drop(process);
        assert!(original_core.upgrade().is_none());
        drop(first);

        let process = Process::start(Some(service.clone())).unwrap();
        assert!(ui::start_receiver());
        let mut retry = BufReader::new(accept(&tls, &listener));
        assert_eq!(assert_redeem(&mut retry, "fresh", 1), operation_id);
        write_response(
            retry.get_mut(),
            "200 OK",
            &json!({"receiverId":"receiver-1", "receiverToken":RECEIVER_TOKEN}),
        );
        let mut stalled_upgrade = BufReader::new(accept(&tls, &listener));
        let (request, headers, _) = read_request_parts(&mut stalled_upgrade);
        assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
        assert_bearer(&headers, RECEIVER_TOKEN);
        drop(process);
        drop(stalled_upgrade);

        let process = Process::start(Some(service)).unwrap();
        assert!(ui::start_receiver());
        let mut socket = accept_delivery(accept(&tls, &listener));
        wait_for(
            || current_core().unwrap().snapshot().delivery == DeliveryStatus::Ready,
            "saved R did not complete enrollment after exit",
        );
        drop(process);
        assert_peer_left(&mut socket);
        assert_no_request(&listener);
    });
}

#[test]
fn rejected_redemption_is_never_retried_after_blocked_cleanup_and_exit() {
    reject_with_locked_file(true);
}

#[test]
fn denied_legacy_first_upgrade_records_rejection_with_the_journal_blocked() {
    in_test_process(|directory| {
        let (listener, service) = listen();
        let path = crate::registration_fixture::issued(directory, &listener);
        let pending = path.with_extension("pending.json");
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
        legacy["version"] = json!(3);
        let saved = legacy.to_string();
        fs::write(&path, &saved).unwrap();
        fs::remove_file(pending).unwrap();
        let journal = path.with_extension("cleanup.json");
        fs::write(&journal, b"[]").unwrap();
        let lock = |path| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(path)
                .unwrap()
        };
        let registration_locked = lock(&path);
        let journal_locked = lock(&journal);

        let process = Process::start(Some(service.clone())).unwrap();
        assert!(ui::start_receiver());
        let mut upgrade = BufReader::new(accept(&acceptor(), &listener));
        let (request, headers, _) = read_request_parts(&mut upgrade);
        assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
        assert_bearer(&headers, RECEIVER_TOKEN);
        write_response(
            upgrade.get_mut(),
            "401 Unauthorized",
            &json!({"code":"credential_invalid"}),
        );
        wait_for(
            || {
                current_core().unwrap().snapshot().pairing
                    == Some(PairingStatus::Finished(PairingOutcome::Failed))
            },
            "legacy upgrade did not fail",
        );
        assert_eq!(
            fs::read_to_string(path.with_extension("rejected.json")).unwrap(),
            "\"issued\""
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
        drop(process);
        assert_eq!(fs::read(&journal).unwrap(), b"[]");
        drop((registration_locked, journal_locked));

        // Reopen only what survived on disk, without the old process's cleanup queue.
        let reopened = tempfile::tempdir().unwrap();
        for name in ["registration.json", "registration.rejected.json"] {
            fs::copy(directory.join(name), reopened.path().join(name)).unwrap();
        }
        let storage = crate::platform_storage(reopened.path().to_owned());
        let core = Core::start(storage, true, || {}).unwrap();
        assert!(core.registration().enrollment().unwrap().is_none());
        let operation = PairingOperation::start_with_registration(
            move || Some(service),
            || {},
            reopened.path().join("registration.json"),
            PairingStart::Registered,
        );
        wait_for(
            || operation.delivery_status() == DeliveryStatus::MissingCredential,
            "the restored sidecar did not reject legacy enrollment",
        );
        assert_no_request(&listener);
        operation.shutdown();
    });
}

#[test]
fn rejected_redemption_is_never_retried_after_blocked_marker_write_and_exit() {
    reject_with_locked_file(false);
}

fn reject_with_locked_file(lock_pending: bool) {
    in_test_process(|directory| {
        let (listener, service) = listen();
        let process = Process::start(Some(service.clone())).unwrap();
        let operation = start_operation(PairingStart::Fresh).unwrap();
        let (mut redemption, _) = first_redemption(&listener, &operation, "fresh");
        let rejected_id = assert_redeem(&mut redemption, "fresh", 0);
        let path = directory.join("registration.pending.json");
        let marker = path.with_extension("rejected.json");
        let previous = br#""previous-operation""#;
        let lock = if lock_pending {
            &path
        } else {
            fs::write(&marker, previous).unwrap();
            &marker
        };
        // Allow reads while denying deletion or replacement of the selected file.
        let blocked = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(lock)
            .unwrap();
        write_response(
            redemption.get_mut(),
            "409 Conflict",
            &json!({"code":"operation_superseded"}),
        );
        wait_for(
            || {
                current_core().unwrap().snapshot().pairing
                    == Some(PairingStatus::Finished(PairingOutcome::Failed))
            },
            "definitive rejection did not finish enrollment",
        );
        assert_eq!(path.exists(), lock_pending);
        if !lock_pending {
            assert_eq!(fs::read(&marker).unwrap(), previous);
        }
        retire(operation);
        drop(process);
        drop(blocked);

        let process = Process::start(Some(service)).unwrap();
        assert!(
            current_core()
                .unwrap()
                .registration()
                .enrollment()
                .unwrap()
                .is_none()
        );
        assert!(
            !ui::start_receiver(),
            "the rejected operation must not resume"
        );
        assert_no_request(&listener);

        let fresh = start_operation(PairingStart::Fresh).unwrap();
        let (mut next, _) = first_redemption(&listener, &fresh, "next");
        assert_ne!(assert_redeem(&mut next, "next", 0), rejected_id);
        retire(fresh);
        drop(process);
    });
}

fn assert_no_request(listener: &std::net::TcpListener) {
    let until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < until {
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        thread::sleep(Duration::from_millis(10));
    }
}

use std::{fs, io::BufReader, os::windows::fs::OpenOptionsExt, time::Instant};

use receiver_core::{PairingStatus, pairing::PairingOutcome};

use super::*;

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

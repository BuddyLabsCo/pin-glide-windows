use receiver_core::{delivery::Inbox, registration::Cleanup};

use super::*;

#[test]
fn recovered_receiver_ignores_an_old_workers_late_status_on_the_same_core() {
    in_test_process(|directory| {
        crate::startup_tests::select_test_backend().unwrap();
        let (path, saved) = seed_old_receiver(directory, true);
        let (listener, service) = listen();
        let tls = acceptor();
        let process = Process::start(Some(service)).unwrap();
        let core = current_core().unwrap();
        let store = core.registration();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let senders = store.watch_pairing_senders("receiver-1", &inbox).unwrap();
        assert_visible_senders(&senders, true, true);

        let old = start_operation(PairingStart::Registered).unwrap();
        let mut old_socket =
            socket::accept_socket(accept(&tls, &listener), "/v2/receiver/events", "old-r");
        let mut old_refresh = accept_pairing_snapshot(&tls, &listener, "old-r");
        write_response(
            &mut old_refresh,
            "200 OK",
            &json!({"items":[
                {"pairingId":"pairing-1","senderId":"sender-1"},
                {"pairingId":"pairing-2","senderId":"sender-2"}
            ]}),
        );
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "old R is Ready on the application Core",
        );

        store.record_cleanup(Cleanup::CredentialRejected {
            receiver_id: "receiver-1".into(),
            protected_token: serde_json::from_value(saved["protected_receiver_token"].clone())
                .unwrap(),
        });
        let recovery = start_operation(PairingStart::RecoverReceiver).unwrap();
        issue_recovery(&tls, &listener, &recovery, true);
        let mut new_socket =
            accept_delivery(accept_request(&tls, &listener, Duration::from_secs(5)));
        let mut refresh = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
        assert_visible_senders(&senders, false, false);
        write_response(
            &mut refresh,
            "200 OK",
            &json!({"items":[{"pairingId":"pairing-2","senderId":"sender-2"}]}),
        );
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "recovery is Ready on the application Core",
        );
        assert_visible_senders(&senders, false, true);
        ui::open();
        assert_recovery_views(&core, &path, true, DeliveryStatus::Ready);

        assert_ne!(old.delivery_status(), DeliveryStatus::Credential);
        old_socket
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "credential_invalid".into(),
            }))
            .unwrap();
        wait_for(
            || old.delivery_status() == DeliveryStatus::Credential,
            "old worker submitted its late denial",
        );
        old.shutdown();
        dispatch();
        assert_eq!(platform::delivery_status(), DeliveryStatus::Ready);
        assert_recovery_views(&core, &path, true, DeliveryStatus::Ready);

        recovery.shutdown();
        core.stop_reception();
        assert_peer_left(&mut new_socket);
        drop(process);
    });
}

use std::{
    fs,
    io::{BufReader, ErrorKind},
    net::TcpListener,
    os::windows::fs::OpenOptionsExt,
    sync::Arc,
    time::{Duration, SystemTime},
};

use receiver_core::{
    Core, Storage,
    pairing::EnrollmentPhase,
    registration::{Enrollment, PairingReference, ReceiverStartup, RegistrationStore},
};
use serde_json::json;
use windows_app::service::{
    DeliveryStatus, PairingOperation, PairingOutcome, PairingProgress, PairingStart, Service,
};

use super::{
    fixture::*,
    registration_races::{block_reads, test_storage},
    support::wait_for,
};

const OPERATION: &str = "saved-operation";
const PREVIOUS: &[u8] = br#"{"version":4,"active_pairings":{}}"#;
const MALFORMED: &[u8] = br#"{"version":"#;

struct StagedReceiver {
    _directory: tempfile::TempDir,
    storage: Storage,
    listener: TcpListener,
    service: Service,
}

impl StagedReceiver {
    fn new(active: &[u8], issued: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let storage = test_storage::storage(&directory);
        let store = RegistrationStore::from_storage(storage.clone());
        fs::write(store.path(), active).unwrap();
        store
            .commit_provisional(
                &PairingReference {
                    session_id: "resume",
                    receiver_id: "receiver-1",
                    pairing_id: "pairing-1",
                    sender_id: "sender-1",
                },
                &[8; 32],
                false,
            )
            .unwrap();
        let (listener, service) = listen();
        listener.set_nonblocking(true).unwrap();
        let enrollment = Enrollment::new(
            service.origin().into(),
            "resume".into(),
            "receiver-1".into(),
            OPERATION.into(),
            SystemTime::now() + Duration::from_secs(120),
            (storage.protect)(TOKEN.as_bytes()).unwrap(),
        );
        store
            .save_enrollment(&enrollment, &enrollment.phase)
            .unwrap();
        if issued {
            let credential =
                EnrollmentPhase::Issued((storage.protect)(RECEIVER_TOKEN.as_bytes()).unwrap());
            store.save_enrollment(&enrollment, &credential).unwrap();
        }
        Self {
            _directory: directory,
            storage,
            listener,
            service,
        }
    }

    fn open(&self) -> Arc<Core> {
        Arc::new(Core::start(self.storage.clone(), true, || {}).unwrap())
    }

    fn resume(&self, core: &Arc<Core>) -> PairingOperation {
        let service = self.service.clone();
        PairingOperation::start_on(
            core,
            || Some(0),
            move || Some(service),
            PairingStart::ResumePending,
        )
    }

    fn assert_no_request(&self) {
        assert!(
            matches!(self.listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
        );
    }

    fn complete(&self, operation: PairingOperation) {
        let mut delivery = accept_delivery(accept(&acceptor(), &self.listener));
        wait_for(
            || operation.delivery_status() == DeliveryStatus::Ready,
            "the saved enrollment did not finish",
        );
        assert!(
            !self
                .storage
                .directory
                .join("registration.pending.json")
                .exists()
        );
        operation.shutdown();
        assert_peer_left(&mut delivery);
        self.assert_no_request();
    }
}

#[test]
fn terminal_upgrade_rejection_survives_a_locked_committed_record_and_restart() {
    let staged = StagedReceiver::new(PREVIOUS, true);
    let core = staged.open();
    let operation = staged.resume(&core);
    let mut upgrade = BufReader::new(accept(&acceptor(), &staged.listener));
    let (request, headers, _) = read_request_parts(&mut upgrade);
    assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
    assert_bearer(&headers, RECEIVER_TOKEN);
    let blocked = block_reads(core.registration().path());
    let pending = core.registration().path().with_extension("pending.json");
    let held_pending = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&pending)
        .unwrap();
    write_response(
        upgrade.get_mut(),
        "400 Bad Request",
        &json!({"code":"invalid_request"}),
    );

    wait_for(
        || {
            matches!(
                operation.current(),
                PairingProgress::Finished(PairingOutcome::Failed)
            )
        },
        "the staged rejection did not finish while the committed record was locked",
    );
    let marker = pending.with_extension("rejected.json");
    assert!(pending.exists());
    assert_eq!(
        serde_json::from_slice::<String>(&fs::read(marker).unwrap()).unwrap(),
        OPERATION
    );
    operation.shutdown();
    drop((blocked, held_pending));
    assert_eq!(fs::read(core.registration().path()).unwrap(), PREVIOUS);
    drop(core);

    let restarted = staged.open();
    assert!(matches!(
        restarted.registration().startup(),
        ReceiverStartup::Unregistered
    ));
    let operation = staged.resume(&restarted);
    wait_for(
        || {
            matches!(
                operation.current(),
                PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
            )
        },
        "the rejected enrollment was loaded after restart",
    );
    operation.shutdown();
    staged.assert_no_request();
}

#[test]
fn issued_credential_waits_for_enrollment_storage_without_a_second_redemption() {
    for extension in ["json", "pending.json"] {
        let staged = StagedReceiver::new(PREVIOUS, false);
        let core = staged.open();
        let operation = staged.resume(&core);
        let mut redemption = BufReader::new(accept(&acceptor(), &staged.listener));
        assert_eq!(assert_redeem(&mut redemption, "resume", 1), OPERATION);
        let blocked = block_reads(&core.registration().path().with_extension(extension));
        write_response(
            redemption.get_mut(),
            "200 OK",
            &json!({"receiverId":"receiver-1", "receiverToken":RECEIVER_TOKEN}),
        );

        wait_for(
            || operation.delivery_status() == DeliveryStatus::RegistrationUnavailable,
            "the issued credential did not wait for persistence",
        );
        assert!(matches!(operation.current(), PairingProgress::Checking));
        staged.assert_no_request();
        drop(blocked);

        staged.complete(operation);
        assert_eq!(
            core.registration()
                .receiver_credential()
                .unwrap()
                .receiver_id(),
            "receiver-1"
        );
    }
}

#[test]
fn restart_resumes_an_authorized_replacement_of_malformed_registration() {
    let staged = StagedReceiver::new(MALFORMED, true);
    let core = staged.open();
    let path = core.registration().path();
    let pending_path = path.with_extension("pending.json");
    let pending = fs::read(&pending_path).unwrap();
    for unavailable in [None, Some(br#"{"version":99}"#.as_slice())] {
        let blocked = if let Some(unsupported) = unavailable {
            fs::write(path, unsupported).unwrap();
            None
        } else {
            Some(block_reads(path))
        };
        assert!(matches!(
            core.registration().startup(),
            ReceiverStartup::Unavailable
        ));
        let operation = staged.resume(&core);
        wait_for(
            || {
                matches!(
                    operation.current(),
                    PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
                )
            },
            "unsupported or locked storage should leave the enrollment retryable",
        );
        operation.shutdown();
        staged.assert_no_request();
        drop(blocked);
        fs::write(path, MALFORMED).unwrap();
        assert_eq!(fs::read(&pending_path).unwrap(), pending);
    }
    drop(core);

    let restarted = staged.open();
    assert!(matches!(
        restarted.registration().startup(),
        ReceiverStartup::PendingEnrollment { .. }
    ));
    staged.complete(staged.resume(&restarted));
    assert_eq!(
        restarted
            .registration()
            .receiver_credential()
            .unwrap()
            .receiver_id(),
        "receiver-1"
    );
}

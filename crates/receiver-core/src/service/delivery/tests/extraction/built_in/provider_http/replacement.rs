use super::*;
use crate::{
    pairing::EnrollmentPhase,
    registration::{Enrollment, PairingReference},
};

const REPLACEMENT_R: &str = "replacement-receiver-token";
const REPLACEMENT_KEY: &str = "replacement-provider-key";

fn replace_receiver(store: &RegistrationStore, service: &Service) {
    store
        .commit_provisional(
            &PairingReference {
                session_id: "replacement-session",
                receiver_id: "receiver",
                pairing_id: "replacement-pairing",
                sender_id: "replacement-sender",
            },
            &[8; 32],
            false,
        )
        .unwrap();
    let protect = store.storage().protect;
    let enrollment = Enrollment::new(
        service.origin().into(),
        "replacement-session".into(),
        "receiver".into(),
        "replacement-operation".into(),
        std::time::SystemTime::now() + Duration::from_secs(60),
        protect(b"replacement-pairing-token").unwrap(),
    );
    store
        .save_enrollment(&enrollment, &enrollment.phase)
        .unwrap();
    store
        .save_enrollment(
            &enrollment,
            &EnrollmentPhase::Issued(protect(REPLACEMENT_R.as_bytes()).unwrap()),
        )
        .unwrap();
    assert_eq!(
        store
            .finish_enrollment(&enrollment.operation_id, true)
            .unwrap()
            .as_deref(),
        Some("replacement-pairing")
    );
}

#[test]
fn replacing_registration_cancels_each_stage_and_requires_fresh_access() {
    for during_acquisition in [true, false] {
        let (directory, core) = delivery_fixture::extraction_core();
        core.set_extraction_enabled(true).unwrap();
        let (listener, service) = service_peer();
        let provider = provider_peer(&core);
        let (seen, requested) = oneshot::channel();
        let (disconnected, closed) = oneshot::channel();
        let ((service_seen, service_closed), (provider_seen, provider_closed)) =
            if during_acquisition {
                ((Some(seen), Some(disconnected)), (None, None))
            } else {
                ((None, None), (Some(seen), Some(disconnected)))
            };
        let service_thread = thread::spawn(move || {
            let mut old = accept(&listener);
            model_credentials::assert_request(&mut old, RECEIVER_TOKEN);
            if let (Some(seen), Some(closed)) = (service_seen, service_closed) {
                seen.send(()).unwrap();
                model_credentials::assert_disconnected(&mut old);
                closed.send(()).unwrap();
            } else {
                respond(old.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
            }
            let mut fresh = accept(&listener);
            model_credentials::assert_request(&mut fresh, REPLACEMENT_R);
            let mut credentials = bundle("2099-01-01T00:00:00Z");
            credentials["credential"]["apiKey"] = json!(REPLACEMENT_KEY);
            respond(fresh.get_mut(), "200 OK", &credentials);
            listener
        });
        let provider_thread = thread::spawn(move || {
            if let (Some(seen), Some(closed)) = (provider_seen, provider_closed) {
                let mut old = accept(&provider);
                provider_request(&mut old, KEY);
                seen.send(()).unwrap();
                model_credentials::assert_disconnected(&mut old);
                closed.send(()).unwrap();
            }
            let mut fresh = accept(&provider);
            provider_request(&mut fresh, REPLACEMENT_KEY);
            respond(fresh.get_mut(), "200 OK", &otp_reply(r#"{"otp":"0192"}"#));
            provider
        });
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        core.run(async {
            with_model_service(&core, &inbox, Some(&service), async |peer, _| {
                let old = original(&core, peer, 1, "Old AB07", false, false).await;
                update(&core, &old, ExtractionState::Pending).await;
                requested.await.unwrap();
                replace_receiver(core.registration(), &service);
                update(&core, &old, ExtractionState::Finished(None)).await;
                closed.await.unwrap();
                assert!(inbox.lock().unwrap().latest().is_none());

                original(&core, peer, 2, "Old connection 0421", false, false).await;
                assert!(core.next_event().is_none());
            })
            .await;
            with_model_service(&core, &inbox, Some(&service), async |peer, _| {
                let fresh = original(&core, peer, 3, "New connection 0192", false, true).await;
                update(&core, &fresh, ExtractionState::Pending).await;
                update(
                    &core,
                    &fresh,
                    ExtractionState::Finished(Some("0192".into())),
                )
                .await;
            })
            .await;
        });
        assert_idle(&service_thread.join().unwrap());
        assert_idle(&provider_thread.join().unwrap());
        assert_private(core, &directory);
    }
}

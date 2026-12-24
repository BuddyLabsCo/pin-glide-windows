use super::*;
use delivery_fixture::Sender::{self, Phone, Tablet};

fn setup() -> (
    tempfile::TempDir,
    Core,
    Arc<Mutex<Inbox>>,
    mpsc::UnboundedReceiver<Call>,
) {
    let (directory, core) = delivery_fixture::extraction_core();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
    let calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    (directory, core, inbox, calls)
}

async fn finish(
    core: &Core,
    (source, reply): (PopupSource, oneshot::Sender<Result<Option<String>, ()>>),
    code: &str,
) {
    reply.send(Ok(Some(code.into()))).unwrap();
    update(core, &source, ExtractionState::Finished(Some(code.into()))).await;
}

fn assert_latest(core: &Core, expected: &str) {
    assert_eq!(
        core.latest_otp().as_ref().map(crate::LatestOtp::code),
        Some(expected)
    );
}

async fn pending(
    core: &Core,
    peer: &mut Peer,
    calls: &mut mpsc::UnboundedReceiver<Call>,
    (sender, id, body, received_at): (Sender, u8, &str, Option<&str>),
) -> (PopupSource, oneshot::Sender<Result<Option<String>, ()>>) {
    peer.send(delivery_fixture::extraction_message_at(
        id,
        body,
        received_at,
        sender,
    ))
    .await
    .unwrap();
    assert_receipt(peer.next().await.unwrap().unwrap(), &id.to_string());
    let source = read_original(core, body).await;
    update(core, &source, ExtractionState::Pending).await;
    acquire(calls).await.send(Ok(())).unwrap();
    (source, inference(calls, body).await)
}

#[test]
fn latest_uses_source_instants_and_arrival_order_across_senders() {
    let (_directory, core, inbox, mut calls) = setup();
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let historical = pending(
            &core,
            peer,
            &mut calls,
            (Phone, 1, "Phone 1111", Some("1610-01-01T00:00:00Z")),
        )
        .await;
        let earlier_source = pending(
            &core,
            peer,
            &mut calls,
            (Tablet, 2, "Tablet 2222", Some("0001-01-01T00:00:00Z")),
        )
        .await;
        finish(&core, earlier_source, "2222").await;
        assert_latest(&core, "2222");
        finish(&core, historical, "1111").await;
        assert_latest(&core, "1111");

        let mut id = 3;
        for (phone_time, tablet_time, phone_code, tablet_code, expected) in [
            (
                Some("2000-01-01T00:00:00.000000102Z"),
                Some("2000-01-01T00:00:00.000000101Z"),
                "AB07",
                "0192",
                "AB07",
            ),
            (None, Some("malformed"), "3333", "4444", "4444"),
            (
                Some("9999-01-01T00:00:00.123Z"),
                Some("9999-01-01T00:00:00.123000+00:00"),
                "AB07",
                "0192",
                "0192",
            ),
            (None, Some("malformed"), "3333", "4444", "0192"),
        ] {
            let phone_body = format!("Phone {phone_code}");
            let tablet_body = format!("Tablet {tablet_code}");
            let phone = pending(
                &core,
                peer,
                &mut calls,
                (Phone, id, &phone_body, phone_time),
            )
            .await;
            let tablet = pending(
                &core,
                peer,
                &mut calls,
                (Tablet, id + 1, &tablet_body, tablet_time),
            )
            .await;
            finish(&core, tablet, tablet_code).await;
            finish(&core, phone, phone_code).await;
            assert_latest(&core, expected);
            id += 2;
        }
    }));
}

#[test]
fn later_arrival_replaces_the_first_completed_code_at_the_same_instant() {
    let (_directory, core, inbox, mut calls) = setup();
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let stamp = Some("9999-01-01T00:00:00.123Z");
        let phone = pending(&core, peer, &mut calls, (Phone, 1, "Phone AB07", stamp)).await;
        let tablet = pending(&core, peer, &mut calls, (Tablet, 2, "Tablet 0192", stamp)).await;
        finish(&core, phone, "AB07").await;
        assert_latest(&core, "AB07");
        finish(&core, tablet, "0192").await;
        assert_latest(&core, "0192");
    }));
}

#[test]
fn removal_keeps_the_shortcut_empty_when_an_older_sender_finishes() {
    let (_directory, core, inbox, mut calls) = setup();
    core.run(with_delivery(&core, &inbox, async |peer, worker| {
        let senders = core
            .registration()
            .watch_pairing_senders("receiver", &inbox)
            .unwrap();
        let (historical, reply) =
            pending(&core, peer, &mut calls, (Tablet, 1, "Earlier 1111", None)).await;
        reply.send(Ok(Some("1111".into()))).unwrap();
        update(
            &core,
            &historical,
            ExtractionState::Finished(Some("1111".into())),
        )
        .await;
        let (older, older_reply) =
            pending(&core, peer, &mut calls, (Tablet, 2, "Older 2222", None)).await;
        let (owner, reply) = pending(&core, peer, &mut calls, (Phone, 3, "Owner 3333", None)).await;
        reply.send(Ok(Some("3333".into()))).unwrap();
        update(
            &core,
            &owner,
            ExtractionState::Finished(Some("3333".into())),
        )
        .await;
        core.commands
            .submit(Command::PopupClosed {
                order: owner.order(),
                reason: PopupClose::Dismissed,
            })
            .unwrap();
        assert_latest(&core, "3333");
        assert_eq!(
            worker.apply_control(
                core.registration(),
                "receiver",
                Some(&senders),
                &inbox,
                "pairing_removed",
                r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#,
            ),
            Ok(true)
        );
        assert!(core.latest_otp().is_none());
        older_reply.send(Ok(Some("2222".into()))).unwrap();
        update(
            &core,
            &older,
            ExtractionState::Finished(Some("2222".into())),
        )
        .await;
        assert!(core.latest_otp().is_none());

        let (newer, reply) =
            pending(&core, peer, &mut calls, (Tablet, 4, "Newer 4444", None)).await;
        reply.send(Ok(Some("4444".into()))).unwrap();
        update(
            &core,
            &newer,
            ExtractionState::Finished(Some("4444".into())),
        )
        .await;
        assert_latest(&core, "4444");
        core.set_extraction_enabled(false).unwrap();
        assert_latest(&core, "4444");
        assert_eq!(
            worker.apply_control(
                core.registration(),
                "receiver",
                Some(&senders),
                &inbox,
                "device_revoked",
                r#"{"type":"device_revoked","version":2,"receiverId":"receiver"}"#,
            ),
            Err(DeliveryStatus::Revoked)
        );
        assert!(core.latest_otp().is_none());
    }));
}

#[test]
fn stopping_core_clears_a_completed_code_even_while_delivery_holds_the_inbox() {
    let (_directory, core, inbox, mut calls) = setup();
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let (source, reply) = pending(
            &core,
            peer,
            &mut calls,
            (Phone, 1, "Completed 482913", None),
        )
        .await;
        reply.send(Ok(Some("482913".into()))).unwrap();
        update(
            &core,
            &source,
            ExtractionState::Finished(Some("482913".into())),
        )
        .await;
        assert_latest(&core, "482913");
        core.stop();
        assert!(core.latest_otp().is_none());
        assert!(inbox.lock().unwrap().latest().is_none());
    }));
}

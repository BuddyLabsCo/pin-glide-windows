use super::*;

async fn pending(
    core: &Core,
    peer: &mut Peer,
    calls: &mut mpsc::UnboundedReceiver<Call>,
    (id, body, time, other): (u8, &str, Option<&str>, bool),
) -> (PopupSource, oneshot::Sender<Result<Option<String>, ()>>) {
    peer.send(delivery_fixture::extraction_message_at(
        id, body, time, other,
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
    let (_directory, core) = delivery_fixture::extraction_core();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let mut id = 1;
        for (first, second, phone_code, tablet_code, latest) in [
            (
                Some("2000-01-01T00:00:00.000000102Z"),
                Some("2000-01-01T00:00:00.000000101Z"),
                "AB07",
                "0192",
                "AB07",
            ),
            (None, Some("malformed"), "AB07", "0192", "0192"),
            (
                Some("9999-01-01T00:00:00.123Z"),
                Some("9999-01-01T00:00:00.123000+00:00"),
                "0192",
                "AB07",
                "AB07",
            ),
            (
                Some("0001-01-01T00:00:00Z"),
                Some("1610-01-01T00:00:00Z"),
                "0192",
                "0192",
                "AB07",
            ),
            (None, Some("malformed"), "0192", "0192", "AB07"),
        ] {
            let phone_body = format!("Phone {phone_code}");
            let tablet_body = format!("Tablet {tablet_code}");
            let (phone, phone_result) =
                pending(&core, peer, &mut calls, (id, &phone_body, first, false)).await;
            let (tablet, tablet_result) = pending(
                &core,
                peer,
                &mut calls,
                (id + 1, &tablet_body, second, true),
            )
            .await;
            for (source, reply, code) in [
                (tablet, tablet_result, tablet_code),
                (phone, phone_result, phone_code),
            ] {
                reply.send(Ok(Some(code.into()))).unwrap();
                update(&core, &source, ExtractionState::Finished(Some(code.into()))).await;
            }
            assert_eq!(
                core.latest_otp().as_deref().map(String::as_str),
                Some(latest),
                "{first:?}, {second:?}"
            );
            id += 2;
        }
    }));
}

#[test]
fn removal_keeps_the_shortcut_empty_when_an_older_sender_finishes() {
    let (_directory, core) = delivery_fixture::extraction_core();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    core.run(with_delivery(&core, &inbox, async |peer, worker| {
        let senders = core
            .registration()
            .watch_pairing_senders("receiver", &inbox)
            .unwrap();
        let (historical, reply) =
            pending(&core, peer, &mut calls, (1, "Earlier 1111", None, true)).await;
        reply.send(Ok(Some("1111".into()))).unwrap();
        update(
            &core,
            &historical,
            ExtractionState::Finished(Some("1111".into())),
        )
        .await;
        let (older, older_reply) =
            pending(&core, peer, &mut calls, (2, "Older 2222", None, true)).await;
        let (owner, reply) = pending(&core, peer, &mut calls, (3, "Owner 3333", None, false)).await;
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
        assert_eq!(
            core.latest_otp().as_deref().map(String::as_str),
            Some("3333")
        );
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

        let (newer, reply) = pending(&core, peer, &mut calls, (4, "Newer 4444", None, true)).await;
        reply.send(Ok(Some("4444".into()))).unwrap();
        update(
            &core,
            &newer,
            ExtractionState::Finished(Some("4444".into())),
        )
        .await;
        assert_eq!(
            core.latest_otp().as_deref().map(String::as_str),
            Some("4444")
        );
        core.set_extraction_enabled(false).unwrap();
        assert_eq!(
            core.latest_otp().as_deref().map(String::as_str),
            Some("4444")
        );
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
    let (_directory, core) = delivery_fixture::extraction_core();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let (source, reply) = pending(
            &core,
            peer,
            &mut calls,
            (1, "Completed 482913", None, false),
        )
        .await;
        reply.send(Ok(Some("482913".into()))).unwrap();
        update(
            &core,
            &source,
            ExtractionState::Finished(Some("482913".into())),
        )
        .await;
        assert_eq!(
            core.latest_otp().as_deref().map(String::as_str),
            Some("482913")
        );
        core.stop();
        assert!(core.latest_otp().is_none());
        assert!(inbox.lock().unwrap().latest().is_none());
    }));
}

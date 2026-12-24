use super::*;

fn start(
    store: crate::registration::RegistrationStore,
) -> (Core, Arc<Mutex<Inbox>>, mpsc::UnboundedReceiver<Call>) {
    let core = Core::start_with_registration(store, true, || {}).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
    let calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    assert!(matches!(core.next_event(), Some(Event::State(_))));
    (core, inbox, calls)
}

fn lock(core: &Core) {
    core.commands.submit(Command::SessionLocked).unwrap();
}

fn unlock(core: &Core, epoch: u64) {
    core.commands
        .submit(Command::SessionUnlocked { epoch })
        .unwrap();
}

async fn complete_locked(
    core: &Core,
    peer: &mut Peer,
    calls: &mut mpsc::UnboundedReceiver<Call>,
    (id, body, code): (u8, &str, &str),
) {
    send_delivery(peer, id, body, false, false).await;
    acquire(calls).await.send(Ok(())).unwrap();
    inference(calls, body)
        .await
        .send(Ok(Some(code.into())))
        .unwrap();
    wait_latest(core, code).await;
}

async fn wait_latest(core: &Core, code: &str) {
    while core.latest_otp().as_ref().map(crate::LatestOtp::code) != Some(code) {
        tokio::task::yield_now().await;
    }
}

async fn unlock_popup(core: &Core, epoch: u64, body: &str, code: &str) -> PopupSource {
    let Event::Original(locked) = next_sms_event(core).await else {
        panic!("expected the qualifying locked original");
    };
    assert_eq!(locked.original.body, body);
    assert_eq!(locked.original.arrival.unlocked_epoch, None);
    assert_eq!(locked.display_epoch, Some(epoch));
    assert_eq!(locked.otp, code);
    locked.source
}

#[test]
fn unlock_waits_for_locked_work_while_fresh_sms_keeps_its_own_result() {
    let (directory, store) = delivery_fixture::extraction_store();
    let (core, inbox, mut calls) = start(store);
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        lock(&core);
        complete_locked(&core, peer, &mut calls, (1, "Replaced 4444", "4444")).await;
        complete_locked(&core, peer, &mut calls, (2, "Locked AB07", "AB07")).await;
        send_delivery(peer, 3, "Ordinary message", false, true).await;
        send_delivery(peer, 4, "Locked 0192", false, true).await;
        let waiting = acquire(&mut calls).await;
        assert!(core.next_event().is_none());

        let (published, publication) = oneshot::channel();
        let (sent, frame_sent) = std::sync::mpsc::channel();
        let (receipt, acknowledged) = std::sync::mpsc::channel();
        let commands = core.commands.clone();
        let transition = tokio::task::spawn_blocking(move || {
            commands.update_session(|| {
                published.send(()).unwrap();
                frame_sent.recv_timeout(WRITE_LIMIT).unwrap();
                assert_eq!(
                    acknowledged.recv_timeout(Duration::from_millis(150)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                );
                Some(2)
            });
        });
        publication.await.unwrap();
        peer.send(delivery_fixture::extraction_message(
            5,
            "Fresh 3333",
            false,
            true,
        ))
        .await
        .unwrap();
        sent.send(()).unwrap();
        assert_receipt(peer.next().await.unwrap().unwrap(), "5");
        let _ = receipt.send(());
        transition.await.unwrap();
        assert_eq!(core.latest_otp().unwrap().code(), "AB07");
        let Event::Original(fresh) = next_sms_event(&core).await else {
            panic!("expected the fresh original during the unlock wait");
        };
        assert_eq!(fresh.original.body, "Fresh 3333");
        assert_eq!(fresh.original.arrival.unlocked_epoch, Some(2));
        assert_eq!(fresh.display_epoch, Some(2));
        let fresh = fresh.source;
        update(&core, &fresh, ExtractionState::Pending).await;
        acquire(&mut calls).await.send(Ok(())).unwrap();
        inference(&mut calls, "Fresh 3333")
            .await
            .send(Ok(Some("3333".into())))
            .unwrap();
        update(
            &core,
            &fresh,
            ExtractionState::Finished(Some("3333".into())),
        )
        .await;
        assert_eq!(core.latest_otp().unwrap().code(), "3333");
        assert!(core.next_event().is_none());
        core.commands
            .submit(Command::PopupClosed {
                order: fresh.order(),
                reason: PopupClose::Dismissed,
            })
            .unwrap();
        assert!(!fresh.is_active());

        waiting.send(Ok(())).unwrap();
        inference(&mut calls, "Locked 0192")
            .await
            .send(Ok(Some("0192".into())))
            .unwrap();
        let locked = unlock_popup(&core, 2, "Locked AB07", "AB07").await;
        assert_ne!(locked.order(), fresh.order());
        core.commands
            .submit(Command::PopupClosed {
                order: locked.order(),
                reason: PopupClose::Expired,
            })
            .unwrap();
        assert!(!locked.is_active());
        assert_eq!(core.latest_otp().unwrap().code(), "3333");
        assert!(core.next_event().is_none());
    }));
    let snapshots = format!(
        "{:?} {:?} {:?}",
        core.snapshot(),
        core.settings(),
        core.registration().snapshot().unwrap()
    );
    let content = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<Vec<_>>();
    for marker in [
        "Locked AB07",
        "Locked 0192",
        "Fresh 3333",
        "Replaced 4444",
        "AB07",
        "0192",
        "3333",
        "4444",
    ] {
        assert!(!snapshots.contains(marker));
        assert!(content.iter().all(|file| !file.contains(marker)));
    }
}

#[test]
fn unlock_during_acquisition_or_inference_keeps_the_original_deadline() {
    for in_inference in [false, true] {
        let (directory, store) = delivery_fixture::extraction_store();
        let (core, inbox, mut calls) = start(store);
        let clock = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        clock.block_on(with_delivery(&core, &inbox, async |peer, _| {
            lock(&core);
            complete_locked(&core, peer, &mut calls, (1, "Kept AB07", "AB07")).await;
            send_delivery(peer, 2, "Times out 0192", false, true).await;
            let acquisition = acquire(&mut calls).await;
            let (acquisition, inference) = if in_inference {
                acquisition.send(Ok(())).unwrap();
                (None, Some(inference(&mut calls, "Times out 0192").await))
            } else {
                (Some(acquisition), None)
            };
            let canceled = || {
                acquisition.as_ref().is_some_and(oneshot::Sender::is_closed)
                    || inference.as_ref().is_some_and(oneshot::Sender::is_closed)
            };
            tokio::time::advance(Duration::from_secs(2)).await;
            unlock(&core, 2);
            assert!(core.next_event().is_none());
            assert!(!canceled());
            tokio::time::advance(Duration::from_secs(1)).await;
            unlock_popup(&core, 2, "Kept AB07", "AB07").await;
            assert!(canceled());
            assert!(calls.try_recv().is_err());
            assert!(core.next_event().is_none());
        }));
        let category = if in_inference {
            "ModelInferenceTimedOut"
        } else {
            "ModelAcquisitionTimedOut"
        };
        let log = std::fs::read_to_string(directory.path().join("diagnostics.log")).unwrap();
        assert!(log.ends_with(&format!(" {category}\n")));
        assert!(!log.contains("0192"));
    }
}

#[test]
fn authentication_after_unlock_preserves_the_session_at_arrival() {
    for arrived_locked in [false, true] {
        let (_directory, mut store) = delivery_fixture::extraction_store();
        let (entered, paused) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        store.before_parse = Some(super::races::pause_once(entered, wait));
        let (core, inbox, mut calls) = start(store);
        core.run(with_delivery(&core, &inbox, async |peer, _| {
            if arrived_locked {
                lock(&core);
            }
            send_delivery(peer, 1, "Delayed 0192", false, false).await;
            paused.await.unwrap();
            if !arrived_locked {
                lock(&core);
            }
            unlock(&core, 2);
            assert!(core.next_event().is_none());
            release.send(()).unwrap();
            acquire(&mut calls).await.send(Ok(())).unwrap();
            inference(&mut calls, "Delayed 0192")
                .await
                .send(Ok(Some("0192".into())))
                .unwrap();
            wait_latest(&core, "0192").await;
            if arrived_locked {
                unlock_popup(&core, 2, "Delayed 0192", "0192").await;
            }
            original(&core, peer, 2, "After unlock", false, true).await;
            assert!(core.next_event().is_none());
        }));
    }
}

#[test]
fn disabling_ai_releases_the_completed_candidate_and_cancels_pending_work() {
    let (_directory, store) = delivery_fixture::extraction_store();
    let (core, inbox, mut calls) = start(store);
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        lock(&core);
        complete_locked(&core, peer, &mut calls, (1, "Completed AB07", "AB07")).await;
        send_delivery(peer, 2, "Canceled 0192", false, true).await;
        acquire(&mut calls).await.send(Ok(())).unwrap();
        let pending = inference(&mut calls, "Canceled 0192").await;
        unlock(&core, 2);
        core.set_extraction_enabled(false).unwrap();
        unlock_popup(&core, 2, "Completed AB07", "AB07").await;
        while !pending.is_closed() {
            tokio::task::yield_now().await;
        }
        assert!(pending.send(Ok(Some("0192".into()))).is_err());
        assert_eq!(core.latest_otp().unwrap().code(), "AB07");
        assert!(core.next_event().is_none());
    }));
}

#[test]
fn removal_revocation_relock_and_exit_discard_an_undisplayed_candidate() {
    #[derive(Debug, Clone, Copy)]
    enum Interruption {
        Removal,
        Revocation,
        Relock,
        Exit,
    }

    for interruption in [
        Interruption::Removal,
        Interruption::Revocation,
        Interruption::Relock,
        Interruption::Exit,
    ] {
        let (_directory, store) = delivery_fixture::extraction_store();
        let (core, inbox, mut calls) = start(store);
        core.run(with_delivery(&core, &inbox, async |peer, worker| {
            let senders = core.registration().watch_pairing_senders("receiver", &inbox).unwrap();
            lock(&core);
            complete_locked(&core, peer, &mut calls, (1, "Completed AB07", "AB07")).await;
            send_delivery(peer, 2, "Waiting 0192", false, false).await;
            acquire(&mut calls).await.send(Ok(())).unwrap();
            let pending = inference(&mut calls, "Waiting 0192").await;
            unlock(&core, 2);
            assert!(core.next_event().is_none());
            match interruption {
                Interruption::Removal => assert_eq!(worker.apply_control(
                    core.registration(), "receiver", Some(&senders), &inbox, "pairing_removed",
                    r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#,
                ), Ok(true)),
                Interruption::Revocation => assert_eq!(worker.apply_control(
                    core.registration(), "receiver", Some(&senders), &inbox, "device_revoked",
                    r#"{"type":"device_revoked","version":2,"receiverId":"receiver"}"#,
                ), Err(DeliveryStatus::Revoked)),
                Interruption::Relock => {
                    lock(&core);
                    unlock(&core, 4);
                    assert_eq!(core.latest_otp().unwrap().code(), "AB07");
                    pending.send(Ok(Some("0192".into()))).unwrap();
                    wait_latest(&core, "0192").await;
                    original(&core, peer, 3, "Back unlocked", false, true).await;
                    assert!(core.next_event().is_none());
                    return;
                }
                Interruption::Exit => core.stop(),
            }
            assert!(core.latest_otp().is_none());
            while !pending.is_closed() { tokio::task::yield_now().await; }
            assert!(pending.send(Ok(Some("0192".into()))).is_err());
        }));
        assert!(
            core.next_event().is_none(),
            "stale popup after {interruption:?}"
        );
    }
}

use std::{
    io::BufReader,
    path::Path,
    sync::{Arc, mpsc},
};

use receiver_core::{
    Core, Event,
    delivery::{ExtractionState, PopupClose},
};
use serde_json::json;
use slint::ComponentHandle;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

use super::timeout::TimedPopup;
use super::{
    Duration, Instant, STACK, SmsWindow, WORK_AREA, fixture_area, platform, popup_count, until,
};
use crate::{
    application, fixture, registration_fixture,
    service::{PairingOperation, PairingStart, Service},
};

#[path = "../../../../../receiver-core/tests/support/model_credentials.rs"]
mod model_credentials;
#[path = "../../../../../receiver-core/tests/support/extraction.rs"]
#[expect(
    dead_code,
    reason = "only transport-backed acquisition is used in the desktop tests"
)]
mod provider;
use fixture::socket;
use provider::Call;

fn with_desktop_delivery(
    hold_response: bool,
    verify: impl FnOnce(
        &Path,
        Service,
        mpsc::Sender<&'static str>,
        oneshot::Receiver<()>,
        oneshot::Receiver<()>,
    ),
) {
    fixture::run_isolated(
        |command| command.arg("--ignored").status().unwrap(),
        |directory| {
            platform::enable_per_monitor_dpi().unwrap();
            crate::select_backend().unwrap();
            let _tray =
                platform::Tray::new(&platform::wide("Pin Glide extraction fixture")).unwrap();
            platform::set_animation_preference_override(Some(false));
            registration_fixture::register(directory, "Phone");
            let (listener, service) = fixture::listen();
            let model_listener = listener.try_clone().unwrap();
            let (send, bodies) = mpsc::channel();
            let (connected, delivery_connected) = mpsc::channel();
            let (requested, request) = oneshot::channel();
            let (closed, disconnected) = oneshot::channel();
            let peer = std::thread::spawn(move || {
                let mut socket = fixture::accept_delivery(fixture::accept_with_timeout(
                    &fixture::acceptor(),
                    &listener,
                    Duration::from_secs(10),
                ));
                connected.send(()).unwrap();
                for number in 1.. {
                    let body = match bodies.recv_timeout(Duration::from_secs(5)) {
                        Ok(body) => body,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(error) => panic!("missing fixture SMS: {error}"),
                    };
                    let id = number.to_string();
                    fixture::send_authenticated_delivery(
                        &mut socket,
                        "pairing-1",
                        "sender-1",
                        &[b'K'; 32],
                        (&id, number),
                        json!({"type":"verification_message","smsText":body}),
                    );
                    fixture::assert_receipt(&mut socket, "sender-1", &id);
                }
            });
            let model_peer = std::thread::spawn(move || {
                delivery_connected
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                let mut stream =
                    BufReader::new(fixture::accept(&fixture::acceptor(), &model_listener));
                model_credentials::assert_request(&mut stream, fixture::RECEIVER_TOKEN);
                if hold_response {
                    requested.send(()).unwrap();
                    model_credentials::assert_disconnected(&mut stream);
                    closed.send(()).unwrap();
                } else {
                    model_credentials::respond(
                        stream.get_mut(),
                        "200 OK",
                        &model_credentials::bundle("2099-01-01T00:00:00Z"),
                    );
                }
            });
            verify(directory, service, send, request, disconnected);
            peer.join().unwrap();
            model_peer.join().unwrap();
        },
    );
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn authenticated_extraction_follows_the_live_popup_lifetime() {
    with_desktop_delivery(false, |directory, service, send, _, _| {
        let _process = application::Process::start(Some(service)).unwrap();
        let core = application::current_core().unwrap();
        core.set_extraction_enabled(true).unwrap();
        let mut calls = provider::control(&core);
        let operation = application::start_operation(PairingStart::Registered).unwrap();
        let settings_path = directory.join("settings.json");
        slint::spawn_local(async move {
            let (completed, reply) = pending(&send, &mut calls, "First AB07").await;
            reply.send(Ok(Some("AB07".into()))).unwrap();
            until(Duration::from_secs(2), || completed.get_otp() == "AB07").await;
            let (dismissed, reply) = pending(&send, &mut calls, "Dismissed 0192").await;
            dismissed.invoke_dismiss();
            until(Duration::from_secs(2), || reply.is_closed()).await;
            assert!(reply.send(Ok(Some("0192".into()))).is_err());
            assert!(dismissed.get_sms().is_empty());
            core.set_model_source(receiver_core::ModelSource::Custom)
                .unwrap();
            core.save_custom_model(
                "https://fixture.example/v1",
                "fixture-model",
                "",
                Some("fixture-key"),
            )
            .unwrap();
            send.send("Disabled 038271").unwrap();
            let Call::Custom(body, model, key, reply) =
                expect_call(&mut calls, "Custom inference").await
            else {
                panic!("expected Custom inference")
            };
            assert_eq!(
                (body.as_str(), model.model_name.as_str(), key.as_str()),
                ("Disabled 038271", "fixture-model", "fixture-key")
            );
            let disabled = pending_popup("Disabled 038271").await;
            core.set_extraction_enabled(false).unwrap();
            until(Duration::from_secs(2), || {
                !disabled.get_extracting() && reply.is_closed()
            })
            .await;
            assert_eq!(disabled.get_sms(), "Disabled 038271");
            assert!(disabled.get_otp().is_empty());
            assert!(reply.send(Ok(Some("038271".into()))).is_err());
            assert_eq!(completed.get_otp(), "AB07");
            assert_eq!(popup_count(), 2);
            completed.invoke_dismiss();
            disabled.invoke_dismiss();
            core.set_model_source(receiver_core::ModelSource::BuiltIn)
                .unwrap();
            core.set_extraction_enabled(true).unwrap();
            check_growth_cancellation(&send, &mut calls).await;
            check_extraction_deadlines(&settings_path, &send, &mut calls).await;
            drop(send);
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        operation.shutdown();
    });
}

async fn check_extraction_deadlines(
    settings_path: &Path,
    send: &mpsc::Sender<&'static str>,
    calls: &mut UnboundedReceiver<Call>,
) {
    let settings = crate::ui::settings::test_window(settings_path);
    settings.invoke_apply_popup_duration("2".into());
    let first_opened = Instant::now();
    let (first, first_reply) = pending(send, calls, "First deadline AB07").await;
    let first_source = source_for("First deadline AB07");
    let first = TimedPopup::displayed(first, first_source.order(), first_opened);
    super::pause(300).await;
    let second_opened = Instant::now();
    let (second, second_reply) = pending(send, calls, "Second deadline 0192").await;
    let second_source = source_for("Second deadline 0192");
    let second = TimedPopup::displayed(second, second_source.order(), second_opened);
    super::pause(400).await;
    second_reply.send(Ok(Some("0192".into()))).unwrap();
    until(Duration::from_secs(1), || second.window.get_otp() == "0192").await;
    first_reply.send(Ok(Some("AB07".into()))).unwrap();
    until(Duration::from_secs(1), || first.window.get_otp() == "AB07").await;
    first.assert_expiry(2).await;
    assert_eq!(first_source.closed(), Some(PopupClose::Expired));
    assert!(second.window.window().is_visible());
    second.assert_expiry(2).await;
    assert_eq!(second_source.closed(), Some(PopupClose::Expired));
}

fn source_for(text: &str) -> receiver_core::delivery::PopupSource {
    STACK.with_borrow(|stack| {
        stack
            .visible
            .values()
            .find_map(|popup| {
                let source = popup.source.as_ref()?;
                (popup.window.get_sms() == text).then(|| source.clone())
            })
            .unwrap()
    })
}

async fn check_growth_cancellation(
    send: &mpsc::Sender<&'static str>,
    calls: &mut UnboundedReceiver<Call>,
) {
    let began = Instant::now();
    let (oldest, oldest_reply) = pending(send, calls, "Oldest AB07").await;
    WORK_AREA.set(Some(fixture_area(400.0, oldest.window().scale_factor())));
    let (middle, middle_reply) = pending(send, calls, "Middle 0192").await;
    let (newest, newest_reply) = pending(send, calls, "Newest 038271").await;
    assert_eq!(popup_count(), 3);
    assert!(oldest.window().is_visible() && !oldest_reply.is_closed());

    middle_reply.send(Ok(Some("0192".into()))).unwrap();
    until(Duration::from_secs(1), || {
        !oldest.window().is_visible() && oldest_reply.is_closed()
    })
    .await;
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "eviction must cancel before inference times out"
    );
    assert!(oldest_reply.send(Ok(Some("AB07".into()))).is_err());
    assert!(oldest.get_sms().is_empty());
    assert_eq!(popup_count(), 2);
    assert_eq!(middle.get_otp(), "0192");
    assert!(newest.window().is_visible() && newest.get_extracting());
    newest_reply.send(Ok(Some("038271".into()))).unwrap();
    until(Duration::from_secs(1), || newest.get_otp() == "038271").await;
    middle.invoke_dismiss();
    newest.invoke_dismiss();
    WORK_AREA.set(None);
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn disabling_extraction_invalidates_progress_buffered_before_display() {
    with_desktop_delivery(
        true,
        |directory, service, send, mut request, mut disconnected| {
            // Drain Core events explicitly to withhold the cancellation completion until display.
            let core = Arc::new(
                Core::start(
                    crate::storage::platform_storage(directory.into()),
                    true,
                    || {},
                )
                .unwrap(),
            );
            core.set_extraction_enabled(true).unwrap();
            let mut calls = provider::control(&core);
            let operation = PairingOperation::start_on(
                &core,
                platform::popup_epoch,
                move || Some(service),
                PairingStart::Registered,
            );
            slint::spawn_local(async move {
                let text = "Buffered AB07";
                send.send(text).unwrap();
                wait_for_peer(&mut request).await;
                let mut events = std::iter::from_fn(|| core.next_event())
                    .filter(|event| matches!(event, Event::Original(_) | Event::PopupUpdate(_)));
                let Some(Event::Original(original)) = events.next() else {
                    panic!("expected original");
                };
                let order = original.source.order();
                let Some(Event::PopupUpdate(pending)) = events.next() else {
                    panic!("expected extraction progress");
                };
                assert!(matches!(pending.state, ExtractionState::Pending));
                super::super::show_original(original);
                super::super::show_update(pending);
                assert!(STACK.with_borrow(|stack| {
                    stack.displaying.get(&order).is_some_and(Option::is_some)
                }));

                core.set_extraction_enabled(false).unwrap();
                core.set_extraction_enabled(true).unwrap();
                until(Duration::from_secs(2), || {
                    STACK.with_borrow(|stack| stack.visible.contains_key(&order))
                })
                .await;
                let popup = super::original::window(order);
                assert!(popup.window().is_visible());
                assert_eq!(popup.get_sms(), text);
                assert!(
                    !popup.get_extracting(),
                    "stale extraction progress reached the first visible state"
                );
                assert!(popup.get_otp().is_empty());

                until(Duration::from_secs(2), || {
                    std::iter::from_fn(|| core.next_event()).any(|event| {
                        let Event::PopupUpdate(update) = event else {
                            return false;
                        };
                        assert!(matches!(update.state, ExtractionState::Finished(None)));
                        super::super::show_update(update);
                        true
                    })
                })
                .await;
                wait_for_peer(&mut disconnected).await;
                assert!(calls.try_recv().is_err());
                popup.invoke_dismiss();
                drop(send);
                slint::quit_event_loop().unwrap();
            })
            .unwrap();
            slint::run_event_loop_until_quit().unwrap();
            operation.shutdown();
        },
    );
}

async fn pending(
    send: &mpsc::Sender<&'static str>,
    calls: &mut UnboundedReceiver<Call>,
    text: &'static str,
) -> (SmsWindow, oneshot::Sender<Result<Option<String>, ()>>) {
    send.send(text).unwrap();
    let reply = expect_call(calls, "inference").await.expect_built_in(
        text,
        (
            model_credentials::BASE_URL,
            model_credentials::MODEL,
            model_credentials::KEY,
        ),
    );
    (pending_popup(text).await, reply)
}

async fn wait_for_peer(signal: &mut oneshot::Receiver<()>) {
    tokio::select! {
        biased;
        result = signal => result.unwrap(),
        () = super::pause(2_000) => panic!("missing credential peer signal"),
    }
}

async fn expect_call(calls: &mut UnboundedReceiver<Call>, stage: &str) -> Call {
    tokio::select! {
        biased;
        call = calls.recv() => call,
        () = super::pause(2_000) => None,
    }
    .unwrap_or_else(|| panic!("missing provider {stage}"))
}

async fn pending_popup(text: &str) -> SmsWindow {
    let popup = || {
        STACK.with_borrow(|stack| {
            stack
                .visible
                .values()
                .find(|popup| popup.window.get_sms() == text)
                .map(|popup| popup.window.clone_strong())
        })
    };
    until(Duration::from_secs(2), || {
        popup().is_some_and(|popup| popup.get_extracting())
    })
    .await;
    let popup = popup().unwrap();
    assert!(popup.get_otp().is_empty());
    popup
}

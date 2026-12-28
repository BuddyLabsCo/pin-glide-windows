use std::{
    io::BufReader,
    path::Path,
    sync::{Arc, mpsc},
};

use receiver_core::{Core, Event, delivery::ExtractionState};
use serde_json::json;
use slint::ComponentHandle;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        SendMessageW, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    },
};

use super::{
    Duration, Instant, STACK, SmsWindow, WORK_AREA, fixture_area, platform, popup_count, until,
};
use crate::{
    application, fixture, registration_fixture,
    service::{PairingOperation, PairingStart, Service},
};

#[path = "../../../../../../.core/crates/receiver-core/tests/support/model_credentials.rs"]
mod model_credentials;
#[path = "../../../../../../.core/crates/receiver-core/tests/support/extraction.rs"]
#[expect(
    dead_code,
    reason = "only transport-backed acquisition is used in the desktop tests"
)]
mod provider;
use fixture::socket;
use provider::Call;

mod deadlines;

fn with_desktop_delivery(
    hold_response: bool,
    verify: impl FnOnce(
        &Path,
        HWND,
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
            let tray =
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
            verify(
                directory,
                tray.window(),
                service,
                send,
                request,
                disconnected,
            );
            peer.join().unwrap();
            model_peer.join().unwrap();
        },
    );
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn authenticated_extraction_follows_the_live_popup_lifetime() {
    with_desktop_delivery(false, |directory, _, service, send, _, _| {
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
            deadlines::check_extraction_deadlines(&settings_path, &send, &mut calls).await;
            drop(send);
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        operation.shutdown();
    });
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
        |directory, _, service, send, mut request, mut disconnected| {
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

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn simulated_unlock_shows_a_ready_popup_with_its_own_copy_value_and_display_duration() {
    thread_local! {
        static STARTUP_QUERY_RAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    platform::SESSION_QUERY_OVERRIDE.set(Some(|| {
        STARTUP_QUERY_RAN.set(true);
        None
    }));
    with_desktop_delivery(false, |directory, tray, service, send, _, _| {
        assert!(STARTUP_QUERY_RAN.get(), "expected the initial WTS query");
        assert!(platform::popup_epoch().is_none());
        let _process = application::Process::start(Some(service)).unwrap();
        let core = application::current_core().unwrap();
        core.set_extraction_enabled(true).unwrap();
        let mut calls = provider::control(&core);
        let operation = application::start_operation(PairingStart::Registered).unwrap();
        let settings = crate::ui::settings::test_window(&directory.join("settings.json"));
        settings.invoke_apply_popup_duration("1".into());
        platform::set_language(crate::storage::settings::Language::Chinese);
        platform::CAPTURED_WRITES.set(Some(Vec::new()));
        platform::SESSION_QUERY_OVERRIDE.set(Some(|| {
            platform::SESSION_QUERY_OVERRIDE.set(None);
            Some(false)
        }));
        slint::spawn_local(async move {
            until(Duration::from_secs(3), || {
                platform::SESSION_QUERY_OVERRIDE.get().is_none()
            })
            .await;
            let locked_at_start = "Locked at startup 5555";
            send.send(locked_at_start).unwrap();
            infer(&mut calls, locked_at_start)
                .await
                .send(Ok(Some("5555".into())))
                .unwrap();
            until(Duration::from_secs(2), || core.latest_otp().is_some()).await;
            super::pause(1_100).await;
            assert_eq!(popup_count(), 0);
            assert!(platform::copy_latest_otp(tray).is_none());
            let before_appearance = Instant::now();
            signal_session(tray, WTS_SESSION_UNLOCK);
            assert!(platform::copy_latest_otp(tray).is_some());
            let window = find_popup(locked_at_start).await;
            assert_eq!(window.get_otp(), "5555");
            let startup_popup = super::timeout::TimedPopup::displayed(window, before_appearance);
            startup_popup.assert_expiry(1).await;
            assert!(!startup_popup.window.window().is_visible());
            assert!(
                startup_popup.window.get_sms().is_empty()
                    && startup_popup.window.get_otp().is_empty()
            );
            assert_eq!(popup_count(), 0);

            settings.invoke_apply_popup_duration("5".into());
            let (before, reply) = pending(&send, &mut calls, "Before lock 4444").await;
            signal_session(tray, WTS_SESSION_LOCK);
            assert!(!before.window().is_visible());
            reply.send(Ok(Some("4444".into()))).unwrap();
            until(Duration::from_secs(2), || {
                core.latest_otp().unwrap().code() == "4444"
            })
            .await;
            assert!(platform::copy_latest_otp(tray).is_none());

            let locked = "【鸮信】这是一条测试短信，验证码 482913。请勿用于真实登录。";
            send.send(locked).unwrap();
            infer(&mut calls, locked)
                .await
                .send(Ok(Some("482913".into())))
                .unwrap();
            until(Duration::from_secs(2), || {
                core.latest_otp().unwrap().code() == "482913"
            })
            .await;
            send.send("Waiting 0192").unwrap();
            let waiting = infer(&mut calls, "Waiting 0192").await;
            assert_eq!(popup_count(), 0);
            signal_session(tray, WTS_SESSION_UNLOCK);
            assert!(platform::copy_latest_otp(tray).is_some());
            assert_eq!(popup_count(), 0);

            let (fresh, reply) = pending(&send, &mut calls, "Fresh 3333").await;
            reply.send(Ok(Some("3333".into()))).unwrap();
            until(Duration::from_secs(2), || fresh.get_otp() == "3333").await;
            assert!(platform::copy_latest_otp(tray).is_some());

            send.send("Dismissed while waiting").unwrap();
            let dismissed = find_popup("Dismissed while waiting").await;
            dismissed.invoke_dismiss();
            assert!(!dismissed.window().is_visible());

            settings.invoke_apply_popup_duration("1".into());
            send.send("Expires while waiting").unwrap();
            let expiring = find_popup("Expires while waiting").await;
            until(Duration::from_secs(2), || !expiring.window().is_visible()).await;
            assert_eq!(popup_count(), 1);
            waiting.send(Ok(None)).unwrap();
            let popup = find_popup(locked).await;
            assert_eq!(popup_count(), 2);
            assert_eq!(popup.get_otp(), "482913");
            assert!(!popup.get_extracting());
            let size = popup
                .window()
                .size()
                .to_logical(popup.window().scale_factor());
            assert!(
                (size.width - 380.0).abs() <= 1.0 && (size.height - 176.0).abs() <= 1.0,
                "{size:?}"
            );
            popup.invoke_copy_code();
            assert!(!popup.window().is_visible());
            fresh.invoke_copy_code();
            assert!(!fresh.window().is_visible());
            assert_eq!(
                platform::CAPTURED_WRITES.take().unwrap(),
                ["5555", "482913", "3333", "482913", "3333"]
            );
            drop(send);
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        operation.shutdown();
    });
    platform::SESSION_QUERY_OVERRIDE.set(None);
}

fn signal_session(tray: HWND, signal: u32) {
    // SAFETY: the fixture owns the live tray window on this thread.
    unsafe { SendMessageW(tray, WM_WTSSESSION_CHANGE, signal as usize, 0) };
}

async fn pending(
    send: &mpsc::Sender<&'static str>,
    calls: &mut UnboundedReceiver<Call>,
    text: &'static str,
) -> (SmsWindow, oneshot::Sender<Result<Option<String>, ()>>) {
    send.send(text).unwrap();
    let reply = infer(calls, text).await;
    (pending_popup(text).await, reply)
}

async fn infer(
    calls: &mut UnboundedReceiver<Call>,
    text: &str,
) -> oneshot::Sender<Result<Option<String>, ()>> {
    expect_call(calls, "inference").await.expect_built_in(
        text,
        (
            model_credentials::BASE_URL,
            model_credentials::MODEL,
            model_credentials::KEY,
        ),
    )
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
    let popup = find_popup(text).await;
    until(Duration::from_secs(2), || popup.get_extracting()).await;
    assert!(popup.get_otp().is_empty());
    popup
}

async fn find_popup(text: &str) -> SmsWindow {
    let popup = || {
        STACK.with_borrow(|stack| {
            stack
                .visible
                .values()
                .find(|popup| popup.window.get_sms() == text)
                .map(|popup| popup.window.clone_strong())
        })
    };
    until(Duration::from_secs(2), || popup().is_some()).await;
    popup().unwrap()
}

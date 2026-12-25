use std::{
    io::BufReader,
    net::TcpListener,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::json;
use slint::{
    ComponentHandle, Rgb8Pixel, Timer, TimerMode,
    winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, WM_APP, WM_CLOSE, WM_LBUTTONDBLCLK,
};

use super::{PAIRING, PairingStage, ReceiverWindow};
use crate::{
    fixture::{
        accept, accept_creation, accept_events, acceptor, assert_delete, listen,
        read_request_parts, send_state, snapshot,
    },
    startup_tests::select_test_backend,
    ui::{self, HOST, page_visible},
};

enum Step {
    FirstQr,
    Hidden {
        pixels: Vec<Rgb8Pixel>,
        countdown: String,
    },
    Reopened {
        pixels: Vec<Rgb8Pixel>,
        countdown: String,
    },
    Expiry(Vec<Rgb8Pixel>),
    Refreshed(Vec<Rgb8Pixel>),
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn closes_reopens_and_refreshes_the_pairing_view() {
    const CHILD: &str = "PIN_GLIDE_PAIRING_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::Builder::new()
            .prefix("PinGlideTest-")
            .tempdir()
            .unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ui::pairing::tests::closes_reopens_and_refreshes_the_pairing_view",
                "--ignored",
            ])
            .env(CHILD, "1")
            .env("PINGLIDE_TEST_DIRECTORY", directory.path())
            .status()
            .unwrap();
        assert!(
            child.success(),
            "pairing desktop test failed in its child process"
        );
        return;
    }
    select_test_backend().unwrap();
    let instance = crate::platform::Instance::claim(true).unwrap().unwrap();
    let tray = crate::platform::Tray::new(instance.window_name()).unwrap();
    let (listener, service) = listen();
    let process = crate::application::Process::start(Some(service)).unwrap();
    let created = Arc::new(AtomicUsize::new(0));
    let (stop, stopped) = mpsc::channel();
    let fixture = desktop_sessions(listener, Arc::clone(&created), stopped);
    ui::open();
    let window = HOST.with_borrow(|host| host.as_ref().unwrap().clone_strong());
    let mut moved = None;
    let timer = Timer::default();
    let started = Instant::now();
    let mut step = Some(Step::FirstQr);
    let tray_window = tray.window();
    timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "pairing view did not finish the flow"
        );
        let Some((hwnd, position)) = moved else {
            assert!(page_visible(&window, crate::ReceiverPage::Welcome));
            let origin = window.window().position();
            let position = slint::PhysicalPosition::new(origin.x + 31, origin.y - 23);
            window.window().set_position(position);
            assert_eq!(window.window().position(), position);
            moved = Some((window_handle(&window), position));
            window.invoke_start_pairing();
            assert!(ui::visible_pairing().is_some());
            return;
        };
        step = advance(step.take().unwrap(), &window, &created, tray_window);
        assert_eq!(window_handle(&window), hwnd);
        assert_eq!(window.window().position(), position);
        if step.is_none() {
            slint::quit_event_loop().unwrap();
        }
    });
    slint::run_event_loop_until_quit().unwrap();
    timer.stop();
    drop(process);
    stop.send(()).unwrap();
    fixture.join().unwrap();
}

fn advance(
    step: Step,
    window: &ReceiverWindow,
    created: &AtomicUsize,
    tray: windows_sys::Win32::Foundation::HWND,
) -> Option<Step> {
    let stage = window.get_stage();
    Some(match step {
        Step::FirstQr if stage == PairingStage::Waiting => {
            assert!(window.window().is_visible());
            close_window(window);
            Step::Hidden {
                pixels: qr_pixels(window),
                countdown: window.get_remaining().to_string(),
            }
        }
        Step::Hidden { pixels, countdown }
            if !window.window().is_visible()
                && window.get_remaining().as_str() < countdown.as_str() =>
        {
            assert_eq!(stage, PairingStage::Waiting);
            let countdown = window.get_remaining().to_string();
            // SAFETY: deliver the Explorer notification to this fixture's tray window.
            let posted = unsafe { PostMessageW(tray, WM_APP + 1, 1, WM_LBUTTONDBLCLK as _) };
            assert_ne!(posted, 0);
            Step::Reopened { pixels, countdown }
        }
        Step::Reopened { pixels, countdown } if window.window().is_visible() => {
            assert_eq!(window.get_page(), crate::ReceiverPage::Pairing);
            assert_eq!(qr_pixels(window), pixels);
            assert!(window.get_remaining().as_str() <= countdown.as_str());
            assert_eq!(created.load(Ordering::SeqCst), 1);
            Step::Expiry(pixels)
        }
        Step::Expiry(pixels) if stage == PairingStage::Expired => {
            assert!(window.get_qr().to_rgb8().is_none());
            window.invoke_refresh();
            window.invoke_refresh();
            Step::Refreshed(pixels)
        }
        Step::Refreshed(first) if stage == PairingStage::Waiting => {
            let decode = |pixels: &[Rgb8Pixel]| {
                let gray: Vec<_> = pixels.iter().map(|pixel| pixel.r).collect();
                crate::fixture::decode_pixels(160, 160, &gray)
            };
            let first = decode(&first);
            let fresh = decode(&qr_pixels(window));
            assert_eq!(first["sessionId"], "session-1");
            assert_eq!(fresh["sessionId"], "session-2");
            assert_eq!(fresh["receiverId"], "receiver-1");
            assert_eq!(fresh["version"], 1);
            assert_eq!(fresh["cryptoVersion"], 1);
            assert_eq!(fresh.as_object().unwrap().len(), 6);
            assert!(first["recipientPublicKey"] != fresh["recipientPublicKey"]);
            assert!(first["psk"] != fresh["psk"]);
            assert_eq!(created.load(Ordering::SeqCst), 2);
            return None;
        }
        step => step,
    })
}

fn window_handle(window: &ReceiverWindow) -> isize {
    window
        .window()
        .with_winit_window(|native| {
            let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
                panic!("expected a Windows Receiver window");
            };
            handle.hwnd.get()
        })
        .unwrap()
}

fn close_window(window: &ReceiverWindow) {
    // SAFETY: the fixture owns the live HWND returned above.
    let posted = unsafe { PostMessageW(window_handle(window) as _, WM_CLOSE, 0, 0) };
    assert_ne!(posted, 0);
}

fn qr_pixels(window: &ReceiverWindow) -> Vec<Rgb8Pixel> {
    window.get_qr().to_rgb8().unwrap().as_slice().to_vec()
}

fn desktop_sessions(
    listener: TcpListener,
    created: Arc<AtomicUsize>,
    stop: mpsc::Receiver<()>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let acceptor = acceptor();
        for (session, lifetime) in [("session-1", 5), ("session-2", 30)] {
            let state = snapshot(session, "awaiting_authorization", lifetime);
            accept_creation(accept(&acceptor, &listener), &state);
            created.fetch_add(1, Ordering::SeqCst);
            let mut socket = accept_events(accept(&acceptor, &listener), session);
            send_state(&mut socket, state);
            let _ = socket.read();
            if session == "session-2" {
                assert_delete(accept(&acceptor, &listener), session);
            }
        }
        stop.recv_timeout(Duration::from_secs(5)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    })
}

#[cfg(debug_assertions)]
#[test]
fn refresh_starts_a_new_pairing_while_exit_joins_the_previous_cancellation() {
    use crate::{application::Process, fixture as peer};
    peer::in_test_process(|_| {
        select_test_backend().unwrap();
        let (listener, service) = peer::listen();
        let process = Process::start(Some(service)).unwrap();
        super::open(false).unwrap();
        let tls = peer::acceptor();
        let accept = || peer::accept(&tls, &listener);
        let waiting = peer::snapshot("previous", "awaiting_authorization", 30);
        peer::accept_creation(accept(), &waiting);
        let mut events = peer::accept_events(accept(), "previous");
        peer::send_state(&mut events, waiting);
        events.close(None).unwrap();
        let mut delete = BufReader::new(accept());
        let (request, headers, _) = peer::read_request_parts(&mut delete);
        assert_eq!(request, "DELETE /v2/pairing-sessions/previous HTTP/1.1\r\n");
        peer::assert_bearer(&headers, peer::TOKEN);

        let started = Instant::now();
        PAIRING
            .with_borrow(|view| view.as_ref().unwrap().window.clone_strong())
            .invoke_refresh();
        let mut replacement = BufReader::new(accept());
        assert_eq!(
            read_request_parts(&mut replacement).0,
            "POST /v2/pairing-sessions HTTP/1.1\r\n"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "refresh waited for DELETE"
        );

        let (exited, exit) = mpsc::channel();
        let server = thread::spawn(move || {
            let result = exit.recv_timeout(Duration::from_millis(150));
            peer::no_content(delete.get_mut());
            assert_eq!(result, Err(mpsc::RecvTimeoutError::Timeout));
            exit.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        drop(process);
        exited.send(()).unwrap();
        server.join().unwrap();
    });
}

#[cfg(debug_assertions)]
#[test]
fn startup_view_reopens_and_retries_an_unreadable_pending_enrollment() {
    retry_unreadable_pending_enrollment(None);
}

#[cfg(debug_assertions)]
#[test]
fn explicit_replacement_retries_the_pending_enrollment_after_unlocking_storage() {
    retry_unreadable_pending_enrollment(Some(crate::service::PairingStart::Fresh));
}

#[cfg(debug_assertions)]
#[test]
fn explicit_recovery_retries_the_pending_enrollment_after_unlocking_storage() {
    retry_unreadable_pending_enrollment(Some(crate::service::PairingStart::RecoverReceiver));
}

#[cfg(debug_assertions)]
fn retry_unreadable_pending_enrollment(explicit_start: Option<crate::service::PairingStart>) {
    use std::{fs, os::windows::fs::OpenOptionsExt};

    use crate::{application::Process, fixture as peer, startup_tests::wait_for};

    peer::in_test_process(|directory| {
        select_test_backend().unwrap();
        let (listener, service) = peer::listen();
        listener.set_nonblocking(true).unwrap();
        let path = crate::registration_fixture::issued(directory, &listener);
        let pending = path.with_extension("pending.json");
        let saved = fs::read(&pending).unwrap();
        let blocked = fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&pending)
            .unwrap();
        let process = Process::start(Some(service)).unwrap();
        let window = if let Some(start) = explicit_start {
            super::open_from_main(false, std::rc::Rc::new(super::start_operation), start).unwrap()
        } else {
            assert!(ui::start_receiver());
            super::resume_pairing().unwrap();
            assert!(ui::visible_pairing().is_none());
            ui::open();
            ui::visible_pairing().unwrap()
        };
        wait_for(
            || {
                ui::refresh_progress();
                window.get_stage() == PairingStage::EnrollmentUnavailable
            },
            "startup did not show a retryable enrollment failure",
        );
        window.hide().unwrap();
        ui::open();
        assert!(ui::visible_pairing().is_some());
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );

        drop(blocked);
        window.invoke_refresh();
        let first = peer::accept_request(&peer::acceptor(), &listener, Duration::from_secs(5));
        assert!(!first.is_pairing_snapshot());
        assert_eq!(fs::read(&pending).unwrap(), saved);
        let mut delivery = peer::accept_delivery(first);
        wait_for(
            || {
                ui::refresh_progress();
                window.get_stage() == PairingStage::Completed
            },
            "the reopened pairing view did not finish the saved enrollment",
        );
        assert!(!pending.exists());
        drop(process);
        peer::assert_peer_left(&mut delivery);
    });
}

#[cfg(debug_assertions)]
#[test]
fn naming_and_adding_a_sender_keep_the_explicit_receiver_and_service() {
    use crate::{
        application::Process, fixture::*, registration_fixture::register,
        service::PairingOperation, startup_tests::wait_for, storage::registration_at,
    };
    use slint::Model;
    use std::fs;
    in_test_process(|directory| {
        select_test_backend().unwrap();
        let process_path = register(directory, "Phone B");
        let mut other: serde_json::Value =
            serde_json::from_slice(&fs::read(&process_path).unwrap()).unwrap();
        let store = registration_at(process_path.clone());
        other["receiver_id"] = json!("receiver-B");
        other["protected_receiver_token"] = json!((store.storage().protect)(b"token-B").unwrap());
        fs::write(&process_path, other.to_string()).unwrap();
        let (process_listener, process_service) = crate::fixture::listen();
        process_listener.set_nonblocking(true).unwrap();
        let _process = Process::start(Some(process_service)).unwrap();
        let explicit = tempfile::tempdir().unwrap();
        let (listener, service) = crate::fixture::listen();
        let path = crate::registration_fixture::issued(explicit.path(), &listener);
        let pairing = ui::open_pairing(false, move |notify, start| {
            let service = service.clone();
            PairingOperation::start_with_registration(
                move || Some(service),
                notify,
                path.clone(),
                start,
            )
        })
        .unwrap();
        let tls = crate::fixture::acceptor();
        let _delivery = accept_delivery(accept(&tls, &listener));
        wait_for(
            || {
                ui::refresh_progress();
                pairing.get_stage() == crate::PairingStage::Completed
            },
            "explicit receiver did not complete enrollment",
        );
        pairing.set_sender_name("Phone A".into());
        pairing.invoke_finish_naming();
        ui::open();
        let main = ui::visible_main().unwrap();
        assert_eq!(
            main.get_sender_devices().row_data(0).unwrap().name,
            "Phone A"
        );
        main.invoke_open_pairing();
        let mut creation = std::io::BufReader::new(accept(&tls, &listener));
        let (request, headers, body) = read_request_parts(&mut creation);
        assert_eq!(request, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        assert!(headers.iter().any(|header| {
            header
                .trim()
                .eq_ignore_ascii_case(&format!("Authorization: Bearer {RECEIVER_TOKEN}"))
        }));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"mode":"add_sender","receiverId":"receiver-1"})
        );
        assert!(
            matches!(process_listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
}

#[cfg(debug_assertions)]
#[test]
fn the_pairing_view_can_refresh_after_worker_creation_fails() {
    use crate::{
        application::{Process, current_core},
        fixture as peer,
        startup_tests::wait_for,
    };
    use receiver_core::{PairingStatus, pairing::PairingOutcome};

    peer::in_test_process(|_| {
        select_test_backend().unwrap();
        let (listener, service) = listen();
        let process = Process::start(Some(service)).unwrap();
        let core = current_core().unwrap();
        core.fail_next_pairing_spawn_for_test();
        super::open(false).unwrap();
        let window = super::visible_pairing().unwrap();
        assert_eq!(window.get_stage(), PairingStage::CreateFailed);
        assert_eq!(
            core.snapshot().pairing,
            Some(PairingStatus::Finished(PairingOutcome::CreateFailed))
        );
        window.invoke_refresh();
        let tls = acceptor();
        let waiting = snapshot("after-spawn-failure", "awaiting_authorization", 30);
        accept_creation(accept(&tls, &listener), &waiting);
        let mut events = accept_events(accept(&tls, &listener), "after-spawn-failure");
        send_state(&mut events, &waiting);
        wait_for(
            || {
                ui::refresh_progress();
                window.get_stage() == PairingStage::Waiting
            },
            "refresh showed a QR after the failed spawn",
        );
        peer::cancel(&mut events, peer::claim(waiting));
        wait_for(
            || matches!(core.snapshot().pairing, Some(PairingStatus::Finished(_))),
            "peer cancels the fixture",
        );
        drop(process);
    });
}

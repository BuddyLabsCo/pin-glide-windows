use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use receiver_core::{Core, Event, delivery::Sms};
use serde_json::json;
use slint::ComponentHandle;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, SendMessageW, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::{
    fixture::*,
    platform,
    service::{PairingOperation, PairingStart, ReceivedSms},
    startup_tests::{select_test_backend, wait_for},
    storage::RegistrationStore,
    ui,
};

fn next_original(core: &Core) -> Option<ReceivedSms> {
    std::iter::from_fn(|| core.next_event()).find_map(|event| match event {
        Event::Original(message) => Some(message),
        _ => None,
    })
}

fn receive_original(core: &Core) -> ReceivedSms {
    let mut original = None;
    wait_for(
        || {
            original = next_original(core);
            original.is_some()
        },
        "missing authenticated original",
    );
    original.unwrap()
}

#[cfg(debug_assertions)]
#[test]
fn locked_arrivals_are_authenticated_but_only_the_fresh_original_reaches_the_host() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOCKED: AtomicBool = AtomicBool::new(true);
    in_test_process(|directory| {
        registration(directory);
        let storage = crate::platform_storage(directory.to_owned());
        let core = Arc::new(Core::start(storage, true, || {}).unwrap());
        let (listener, service) = listen();
        let operation = PairingOperation::start_on(
            &core,
            || (!LOCKED.load(Ordering::Acquire)).then_some(3),
            move || Some(service),
            PairingStart::Registered,
        );
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        crate::set_next_test_code("654321");
        deliver_sms(&mut socket, 1);
        wait_for(
            || operation.latest_otp().as_deref().map(String::as_str) == Some("654321"),
            "locked delivery did not authenticate",
        );
        assert!(next_original(&core).is_none());
        LOCKED.store(false, Ordering::Release);
        deliver_sms(&mut socket, 2);
        let fresh = receive_original(&core);
        assert_eq!(fresh.original.arrival.unlocked_epoch, Some(3));
        assert_eq!(fresh.original.body, "Synthetic SMS 2");
        assert!(next_original(&core).is_none());
        operation.shutdown();
    });
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn lock_immediately_closes_every_sms_and_unlock_only_shows_new_sms() {
    platform::enable_per_monitor_dpi().unwrap();
    select_test_backend().unwrap();
    let name: Vec<_> = "Pin Glide session fixture"
        .encode_utf16()
        .chain([0])
        .collect();
    let tray = platform::Tray::new(&name).unwrap();
    let handle = tray.window() as usize;
    let (listener, service) = listen();
    let fixture_dir = tempfile::tempdir().unwrap();
    registration(fixture_dir.path());
    let storage = crate::platform_storage(fixture_dir.path().to_owned());
    let core = Arc::new(Core::start(storage, true, || {}).unwrap());
    let (deliver, messages) = mpsc::channel();
    let (ack, receipts) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        while let Ok(sequence) = messages.recv() {
            deliver_sms(&mut socket, sequence);
            if sequence == 2 {
                send_authenticated_delivery(
                    &mut socket,
                    "pairing-1",
                    "sender-1",
                    &[b'K'; 32],
                    ("marker", 4),
                    json!({"type":"verification_message"}),
                );
                assert_receipt(&mut socket, "sender-1", "marker");
            }
            ack.send(sequence).unwrap();
        }
    });
    let operation = PairingOperation::start_on(
        &core,
        platform::popup_epoch,
        move || Some(service),
        PairingStart::Registered,
    );
    slint::spawn_local(async move {
        let first = show_sample(
            "【鹊信】这是一条测试短信，验证码 482913。请勿用于真实登录。",
            "482913",
        )
        .await
        .unwrap();
        let second = show_sample("【鹊信】您的包裹已送达前台。\n请于 20:00 前领取。", "")
            .await
            .unwrap();
        assert!(first.window().is_visible() && second.window().is_visible());
        let signal = |message, event| {
            // SAFETY: the test owns the live tray window on the current thread.
            unsafe { SendMessageW(handle as _, message, event as usize, 0) };
        };
        deliver.send(1).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        ui::receive_sms(receive_original(&core));
        signal(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
        for popup in [&first, &second] {
            assert!(!popup.window().is_visible());
            assert!(popup.get_sms().is_empty() && popup.get_otp().is_empty());
        }
        deliver.send(2).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        let log = fixture_dir.path().join("delivery-rejections.log");
        wait_for(
            || std::fs::read(&log).is_ok_and(|log| log == b"InvalidPlaintext\n"),
            "the authentication queue did not pass the locked arrival",
        );
        assert!(operation.latest_otp().is_none());
        assert!(next_original(&core).is_none());
        signal(WM_POWERBROADCAST, PBT_APMSUSPEND);
        signal(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC);
        assert!(show("SMS received on resume while locked").await.is_none());
        signal(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
        assert!(!first.window().is_visible() && !second.window().is_visible());
        next_gui_turn().await;
        assert_eq!(ui::popup_count(), 0, "queued SMS reappeared after unlock");
        deliver.send(3).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        ui::receive_sms(receive_original(&core));
        next_gui_turn().await;
        assert_eq!(ui::popup_count(), 1);
        ui::close_sms();
        drop(deliver);
        operation.shutdown();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    server.join().unwrap();
    drop(tray);
}

fn registration(directory: &std::path::Path) {
    let path = directory.join("registration.json");
    let store = RegistrationStore::new(path.clone());
    std::fs::write(&path, json!({
        "version": 4,
        "receiver_id": "receiver-1",
        "protected_receiver_token": store.protect_token(RECEIVER_TOKEN).unwrap(),
        "active_pairings": {
            "pairing-1": {
                "sender_id": "sender-1", "protected_key": store.protect_token(&"K".repeat(32)).unwrap(), "name": "我的设备",
            },
        },
    }).to_string()).unwrap();
}

fn deliver_sms(socket: &mut Socket, sequence: u8) {
    let id = sequence.to_string();
    send_authenticated_delivery(
        socket,
        "pairing-1",
        "sender-1",
        &[b'K'; 32],
        (&id, sequence),
        json!({"type":"verification_message","smsText":format!("Synthetic SMS {sequence}")}),
    );
    assert_receipt(socket, "sender-1", &id);
}

async fn next_gui_turn() {
    let (send, mut ready) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(60), move || {
        let _ = send.send(());
    });
    (&mut ready).await.unwrap();
}

async fn show(body: &str) -> Option<crate::SmsWindow> {
    show_sample(body, "123456").await
}

async fn show_sample(body: &str, otp: &str) -> Option<crate::SmsWindow> {
    ui::show_sms(
        Sms {
            body: body.into(),
            otp: otp.into(),
        },
        "我的设备".into(),
        true,
    )
    .await
    .unwrap()
}

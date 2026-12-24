use std::{cell::RefCell, rc::Rc};

use receiver_core::ReceptionStartup;
use receiver_core::registration::{
    RegistrationSnapshot, RegistrationStatus, SenderDevice, SenderNameError,
};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Model, PlatformError, VecModel, Window};

use crate::service::{DeliveryStatus, PairingOperation, PairingStart, Service};
use crate::storage::{RegistrationStore, current_registration, registration_at};
use crate::{MainWindow, SenderRowData, WelcomeWindow, platform};

mod pairing;
mod settings;
mod sms;
#[cfg(all(test, debug_assertions))]
mod test_windows;
#[cfg(test)]
pub(crate) use sms::{popup_count, receive as receive_sms};
#[cfg(all(test, debug_assertions))]
pub(crate) use test_windows::visible_main;

#[cfg(all(test, debug_assertions))]
pub(crate) use pairing::connect_service_at;
pub(crate) use pairing::refresh_progress;
pub(crate) use pairing::{connect_service, resume_pairing};
pub use pairing::{open_pairing, visible_pairing};
pub(crate) use settings::initialize as initialize_preferences;
pub use settings::settings_visible;
pub(crate) use settings::{finish_shortcut_capture, restore_shortcut};
pub use sms::show_sms;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub use sms::synthetic_popup_windows;
pub(crate) use sms::{show_original, show_update};

pub(crate) fn start_receiver() -> bool {
    let (start, recovering) = match crate::application::start_reception() {
        ReceptionStartup::PendingEnrollment {
            recovering_receiver,
        } => (PairingStart::ResumePending, recovering_receiver),
        ReceptionStartup::Unavailable => (PairingStart::StartupUnavailable, false),
        ReceptionStartup::Registered | ReceptionStartup::Unregistered => return false,
    };
    let mut operation = crate::application::start_operation(start);
    if let Some(operation) = &mut operation {
        operation.recovering_receiver = recovering;
    }
    replace_registered(operation);
    true
}

type StartPairing = Rc<dyn Fn(fn(), PairingStart) -> PairingOperation>;

#[derive(Clone)]
struct Receiver {
    store: RegistrationStore,
    start: StartPairing,
}

fn current_receiver() -> Option<Receiver> {
    pairing::receiver()
        .or_else(|| MAIN.with_borrow(|main| Some(main.as_ref()?.1.clone())))
        .or_else(|| {
            Some(Receiver {
                store: current_registration().ok()?,
                start: Rc::new(pairing::start_operation),
            })
        })
}

thread_local! {
    static WELCOME: RefCell<Option<WelcomeWindow>> = const { RefCell::new(None) };
    static MAIN: RefCell<Option<(MainWindow, Receiver)>> = const { RefCell::new(None) };
    static REGISTERED: RefCell<Option<PairingOperation>> = const { RefCell::new(None) };
}

pub fn open() {
    if let Err(error) = show() {
        eprintln!("Could not open Pin Glide: {error}");
    }
}

pub fn open_settings() {
    if let Err(error) = open_settings_with(current_receiver()) {
        eprintln!("Could not open Settings: {error}");
    }
}

fn open_settings_with(receiver: Option<Receiver>) -> Result<(), PlatformError> {
    if let Some(receiver) = receiver
        && let Some(main) = registered_window(&receiver, platform::chinese())?
    {
        settings::show(&main, &receiver.store)?;
        hide_welcome()?;
        return pairing::hide();
    }
    if pairing::reopen_pending_name()? {
        return hide_welcome();
    }
    show_welcome().and_then(|()| pairing::hide())
}

pub fn close() {
    pairing::shutdown();
    if let Some(operation) = REGISTERED.take() {
        operation.shutdown();
    }
    close_sms();
    settings::close();
    WELCOME.with_borrow_mut(|welcome| *welcome = None);
    MAIN.with_borrow_mut(|main| *main = None);
}

pub(crate) fn close_sms() {
    sms::close_all();
}

pub(crate) fn update_delivery_status() {
    if crate::application::current_core().is_some() {
        return;
    }
    let status = REGISTERED
        .with_borrow(|operation| operation.as_ref().map(PairingOperation::delivery_status))
        .or_else(pairing::delivery_status)
        .unwrap_or(DeliveryStatus::Unregistered);
    platform::set_delivery_status(status);
}

fn registration_snapshot(store: &RegistrationStore) -> std::io::Result<RegistrationSnapshot> {
    let revoked = REGISTERED.with_borrow(|operation| {
        operation
            .as_ref()
            .is_some_and(|op| op.delivery_status() == DeliveryStatus::Revoked)
    });
    if revoked
        || crate::application::current_core().is_some_and(|core| {
            core.registration().path() == store.path()
                && core.snapshot().delivery == DeliveryStatus::Revoked
        })
    {
        return Ok(RegistrationSnapshot {
            status: RegistrationStatus::Revoked,
            pairings: Vec::new(),
        });
    }
    store.snapshot()
}

fn notify_progress() {
    let _ = slint::invoke_from_event_loop(refresh_progress);
}

fn refresh_delivery_ui() {
    sms::close_invalid();
    refresh_visible_main();
    update_delivery_status();
}

fn replace_registered(next: Option<PairingOperation>) {
    let previous = REGISTERED.replace(next);
    if let Some(operation) = previous {
        operation.shutdown();
    }
}

pub fn open_registered(
    chinese: bool,
    path: std::path::PathBuf,
    connect: impl Fn() -> Option<Service> + Clone + Send + 'static,
) -> Result<Option<MainWindow>, PlatformError> {
    let store = registration_at(path);
    let registration = store.clone();
    let start: StartPairing = Rc::new(move |notify, start| {
        PairingOperation::spawn(
            connect.clone(),
            notify,
            Some(registration.clone()),
            start,
            sms::receive,
        )
    });
    let window = show_registered(
        &Receiver {
            store,
            start: start.clone(),
        },
        chinese,
    )?;
    if window.is_some() {
        replace_registered(Some(start(notify_progress, PairingStart::Registered)));
        update_delivery_status();
    }
    Ok(window)
}

pub fn delivery_status() -> DeliveryStatus {
    platform::delivery_status()
}

pub fn update_motion() {
    settings::update_motion();
    pairing::update_motion();
    sms::refresh_layout(false);
    WELCOME.with_borrow(|welcome| {
        if let Some(window) = welcome {
            let enabled = platform::animations_enabled();
            if enabled && !window.get_motion_enabled() {
                window.invoke_restart_motion();
            }
            window.set_motion_enabled(enabled);
        }
    });
}

pub(crate) fn refresh_preferences() {
    let chinese = platform::chinese();
    platform::refresh_tooltip();
    WELCOME.with_borrow(|welcome| {
        if let Some(window) = welcome {
            window.set_chinese(chinese);
        }
    });
    MAIN.with_borrow(|main| {
        if let Some((window, _)) = main
            && window.get_chinese() != chinese
        {
            window.set_chinese(chinese);
            window.invoke_clear_editor_error();
        }
    });
    pairing::update_language(chinese);
    sms::update_language(chinese);
    settings::refresh(chinese);
}

pub(crate) fn resize_sms_popups() {
    sms::refresh_layout(true);
}

fn show() -> Result<(), PlatformError> {
    settings::hide()?;
    let main_visible = MAIN.with_borrow(|main| {
        main.as_ref()
            .is_some_and(|(window, _)| window.window().is_visible())
    });
    if !main_visible && pairing::reopen()? {
        return hide_welcome();
    }
    if let Some(receiver) = current_receiver()
        && show_registered(&receiver, platform::chinese())?.is_some()
    {
        return Ok(());
    }
    show_welcome()
}

fn hide_welcome() -> Result<(), PlatformError> {
    WELCOME.with_borrow(|welcome| welcome.as_ref().map_or(Ok(()), ComponentHandle::hide))
}

fn show_registered(
    receiver: &Receiver,
    chinese: bool,
) -> Result<Option<MainWindow>, PlatformError> {
    let window = registered_window(receiver, chinese)?;
    if let Some(window) = &window {
        show_main(window)?;
    }
    Ok(window)
}

fn registered_window(
    receiver: &Receiver,
    chinese: bool,
) -> Result<Option<MainWindow>, PlatformError> {
    let store = &receiver.store;
    let snapshot = registration_snapshot(store).ok();
    if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.status == RegistrationStatus::Unregistered)
    {
        return Ok(None);
    }
    let window = MAIN.with_borrow_mut(|main| {
        if let Some((window, current)) = main {
            *current = receiver.clone();
            return Ok(window.clone_strong());
        }
        let window = MainWindow::new()?;
        window.set_chinese(chinese);
        window
            .window()
            .on_close_requested(|| CloseRequestResponse::HideWindow);
        *main = Some((window.clone_strong(), receiver.clone()));
        Ok::<_, PlatformError>(window)
    })?;
    let start = receiver.start.clone();
    let weak = window.as_weak();
    let pairing_store = store.clone();
    window.on_open_pairing(move || {
        let Some(window) = weak.upgrade() else { return };
        let unavailable = window.get_receiver_credential_missing() || window.get_receiver_revoked();
        let Some(phase) = pairing::main_action(&pairing_store, unavailable) else {
            return;
        };
        let result = pairing::open_from_main(window.get_chinese(), start.clone(), phase);
        match result {
            Ok(pairing) if pairing.window().is_visible() => {
                let _ = window.hide();
            }
            Ok(_) => {}
            Err(error) => eprintln!("Could not open pairing: {error}"),
        }
    });
    let weak = window.as_weak();
    let settings_store = store.clone();
    window.on_open_settings(move || {
        if let Some(main) = weak.upgrade()
            && let Err(error) = settings::show(&main, &settings_store)
        {
            eprintln!("Could not open Settings: {error}");
        }
    });
    if let Some(snapshot) = snapshot {
        refresh_main(&window, snapshot);
    } else if window.get_sender_devices().row_count() == 0
        && !window.get_receiver_revoked()
        && !matches!(
            delivery_status(),
            DeliveryStatus::RegistrationUnavailable | DeliveryStatus::Ready
        )
    {
        window.set_receiver_credential_missing(true);
    }
    register_sender_actions(&window, store.clone());
    Ok(Some(window))
}

fn show_main(window: &MainWindow) -> Result<(), PlatformError> {
    window.show()?;
    platform::configure_main_chrome(window.window());
    focus(window.window());
    Ok(())
}

fn refresh_visible_main() {
    MAIN.with_borrow(|main| {
        if let Some((window, receiver)) = main
            && window.window().is_visible()
            && let Ok(snapshot) = registration_snapshot(&receiver.store)
        {
            refresh_main(window, snapshot);
        }
    });
}

fn refresh_main(window: &MainWindow, snapshot: RegistrationSnapshot) {
    window.set_receiver_revoked(snapshot.status == RegistrationStatus::Revoked);
    window
        .set_receiver_credential_missing(snapshot.status == RegistrationStatus::MissingCredential);
    let devices = if snapshot.status == RegistrationStatus::Registered {
        snapshot.pairings
    } else {
        Vec::new()
    };
    set_sender_devices(window, devices);
}

fn set_sender_devices(window: &MainWindow, devices: Vec<SenderDevice>) {
    let rows = devices
        .into_iter()
        .map(|device| SenderRowData {
            pairing_id: device.pairing_id.into(),
            name: device.name.into(),
            needs_repair: device.needs_repair,
        })
        .collect::<Vec<_>>();
    if !window.get_sender_devices().iter().eq(rows.iter().cloned()) {
        window.invoke_close_editor();
        window.set_sender_devices(VecModel::from_slice(&rows));
    }
}

fn register_sender_actions(window: &MainWindow, store: RegistrationStore) {
    let weak = window.as_weak();
    window.on_read_name_paste(move || {
        weak.upgrade().map_or_else(Default::default, |window| {
            pairing::read_name_paste(window.get_chinese())
        })
    });
    let weak = window.as_weak();
    window.on_insert_name_paste(move |text| {
        if let Some(window) = weak.upgrade() {
            pairing::insert_name_paste(window.window(), text);
        }
    });

    let rename_store = store.clone();
    let weak = window.as_weak();
    window.on_rename_sender(move |index, draft, invalid| {
        let Some(window) = weak.upgrade() else {
            return Default::default();
        };
        let result = (|| {
            if invalid {
                return Err(SenderNameError::InvalidCharacter);
            }
            let rows = window.get_sender_devices();
            let index = index as usize;
            let mut row = rows.row_data(index).ok_or(SenderNameError::Storage)?;
            let name = rename_store
                .rename_sender(&row.pairing_id, &draft.encode_utf16().collect::<Vec<_>>())?;
            row.name = name.into();
            rows.set_row_data(index, row);
            Ok(())
        })();
        result.err().map_or_else(Default::default, |error| {
            pairing::name_error(window.get_chinese(), error).into()
        })
    });

    let weak = window.as_weak();
    window.on_delete_sender(move |index, pointer| {
        let Some(window) = weak.upgrade() else {
            return Default::default();
        };
        if let Some(row) = window.get_sender_devices().row_data(index as usize)
            && store.delete_unreadable_pairing(&row.pairing_id).is_ok()
        {
            window.invoke_close_editor();
            refresh_delivery_ui();
            let weak = window.as_weak();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.invoke_focus_first_sender(pointer);
                }
            });
            return "".into();
        }
        if window.get_chinese() {
            "无法删除设备，请重试。".into()
        } else {
            "Could not delete the device. Try again.".into()
        }
    });
}

fn show_welcome() -> Result<(), PlatformError> {
    let window = WELCOME.with_borrow_mut(|welcome| {
        if let Some(window) = welcome {
            return Ok(window.clone_strong());
        }
        let window = WelcomeWindow::new()?;
        window.set_chinese(platform::chinese());
        window
            .window()
            .on_close_requested(|| CloseRequestResponse::HideWindow);
        let welcome_window = window.as_weak();
        window.on_start_pairing(move || {
            if let Some(window) = welcome_window.upgrade() {
                match pairing::open(window.get_chinese()) {
                    Ok(()) => {
                        let _ = window.hide();
                    }
                    Err(error) => eprintln!("Could not open pairing: {error}"),
                }
            }
        });
        *welcome = Some(window.clone_strong());
        Ok::<_, PlatformError>(window)
    })?;
    if !window.window().is_visible() {
        window.set_motion_enabled(platform::animations_enabled());
        window.invoke_restart_motion();
        window.show()?;
    }
    focus(window.window());
    Ok(())
}

fn focus(window: &Window) {
    platform::configure_taskbar(window);
    window.with_winit_window(|native| {
        if native.is_minimized() == Some(true) {
            native.set_minimized(false);
        }
        native.focus_window();
    });
}

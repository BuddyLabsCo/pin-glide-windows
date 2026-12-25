use std::{cell::RefCell, rc::Rc};

use i_slint_core::window::WindowInner;
use receiver_core::{
    ReceiverRegistration, RegistrationSnapshot, RegistrationStatus, SenderDevice, SenderNameError,
};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Model, PlatformError, VecModel, Window};

use crate::service::{DeliveryStatus, PairingOperation, PairingStart};
use crate::{ReceiverPage, ReceiverWindow, SenderRowData, platform};
#[cfg(feature = "test-support")]
use crate::{service::Service, storage::registration_at};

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
    if pairing::has_enrollment_view() {
        return false;
    }
    if REGISTERED_OPERATION.with_borrow(|registered| {
        registered
            .as_ref()
            .is_some_and(PairingOperation::enrollment_active)
    }) {
        return true;
    }
    let (_, operation) = crate::application::start_receiver();
    if operation.is_none() {
        return false;
    }
    replace_registered(operation);
    true
}

type StartPairing = Rc<dyn Fn(fn(), PairingStart) -> PairingOperation>;

#[derive(Clone)]
struct Receiver {
    store: ReceiverRegistration,
    start: StartPairing,
}

fn current_receiver() -> Option<Receiver> {
    pairing::receiver()
        .or_else(|| REGISTERED_RECEIVER.with_borrow(Clone::clone))
        .or_else(|| {
            Some(Receiver {
                store: crate::application::current_core()?.receiver_registration(),
                start: Rc::new(pairing::start_operation),
            })
        })
}

thread_local! {
    static HOST: RefCell<Option<ReceiverWindow>> = const { RefCell::new(None) };
    static REGISTERED_RECEIVER: RefCell<Option<Receiver>> = const { RefCell::new(None) };
    static REGISTERED_OPERATION: RefCell<Option<PairingOperation>> = const { RefCell::new(None) };
}

pub fn open() {
    if let Err(error) = show() {
        eprintln!("Could not open Pin Glide: {error}");
    }
}

pub fn open_settings() {
    if let Err(error) = try_open_settings() {
        eprintln!("Could not open Settings: {error}");
    }
}

fn try_open_settings() -> Result<(), PlatformError> {
    if let Some(receiver) = current_receiver()
        && let Some(main) = registered_window(&receiver, platform::chinese())?
    {
        return settings::show(&main);
    }
    if !pairing::reopen_pending_name()? {
        show_welcome()?;
    }
    Ok(())
}

pub fn close() {
    pairing::shutdown();
    if let Some(operation) = REGISTERED_OPERATION.take() {
        operation.shutdown();
    }
    close_sms();
    if let Some(window) = HOST.take() {
        settings::leave(&window);
        let _ = window.hide();
    }
    REGISTERED_RECEIVER.take();
}

pub(crate) fn close_sms() {
    sms::close_all();
}

pub(crate) fn update_delivery_status() {
    if crate::application::current_core().is_some() {
        return;
    }
    let status = REGISTERED_OPERATION
        .with_borrow(|operation| operation.as_ref().map(PairingOperation::delivery_status))
        .or_else(pairing::delivery_status)
        .unwrap_or(DeliveryStatus::Unregistered);
    platform::set_delivery_status(status);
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
    let previous = REGISTERED_OPERATION.replace(next);
    if let Some(operation) = previous {
        operation.shutdown();
    }
}

#[cfg(feature = "test-support")]
pub fn open_registered(
    chinese: bool,
    path: std::path::PathBuf,
    connect: impl Fn() -> Option<Service> + Clone + Send + 'static,
) -> Result<Option<ReceiverWindow>, PlatformError> {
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
            store: ReceiverRegistration::for_test(store),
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
    sms::refresh_layout(false);
    HOST.with_borrow(|host| {
        if let Some(window) = host {
            settings::apply_motion(window);
            let enabled = platform::animations_enabled();
            if enabled && !window.get_welcome_motion_enabled() {
                window.invoke_restart_motion();
            }
            window.set_welcome_motion_enabled(enabled);
            window.set_motion_enabled(enabled);
        }
    });
}

pub(crate) fn refresh_preferences() {
    let chinese = platform::chinese();
    platform::refresh_tooltip();
    HOST.with_borrow(|host| {
        if let Some(window) = host
            && window.get_chinese() != chinese
        {
            window.set_chinese(chinese);
            window.invoke_clear_editor_error();
            window.set_name_error(Default::default());
        }
    });
    sms::update_language(chinese);
    settings::refresh(chinese);
}

pub(crate) fn resize_sms_popups() {
    sms::refresh_layout(true);
}

fn show() -> Result<(), PlatformError> {
    let devices_visible = HOST.with_borrow(|host| {
        host.as_ref()
            .is_some_and(|window| page_visible(window, ReceiverPage::Devices))
    });
    if !devices_visible && pairing::reopen()? {
        return Ok(());
    }
    if let Some(receiver) = current_receiver()
        && show_registered(&receiver, platform::chinese())?.is_some()
    {
        return Ok(());
    }
    show_welcome()
}

fn show_registered(
    receiver: &Receiver,
    chinese: bool,
) -> Result<Option<ReceiverWindow>, PlatformError> {
    let window = registered_window(receiver, chinese)?;
    if let Some(window) = &window {
        show_page(window, ReceiverPage::Devices)?;
    }
    Ok(window)
}

fn registered_window(
    receiver: &Receiver,
    chinese: bool,
) -> Result<Option<ReceiverWindow>, PlatformError> {
    let store = &receiver.store;
    let snapshot = store.snapshot();
    if snapshot.status == RegistrationStatus::Unregistered {
        return Ok(None);
    }
    let window = host_window()?;
    window.set_chinese(chinese);
    REGISTERED_RECEIVER.replace(Some(receiver.clone()));
    refresh_main(&window, snapshot);
    Ok(Some(window))
}

fn connect_device_actions(window: &ReceiverWindow) {
    let weak = window.as_weak();
    window.on_open_pairing(move || {
        let Some(window) = weak.upgrade() else { return };
        let Some(receiver) = REGISTERED_RECEIVER.with_borrow(Clone::clone) else {
            return;
        };
        if window.get_registration_unavailable() {
            if let Err(error) = retry_registration(&window, &receiver.store) {
                eprintln!("Could not retry Receiver startup: {error}");
            }
            return;
        }
        if let Some(phase) = receiver.store.pairing_action()
            && let Err(error) = pairing::open_from_main(window.get_chinese(), receiver.start, phase)
        {
            eprintln!("Could not open pairing: {error}");
        }
    });
    let weak = window.as_weak();
    window.on_open_settings(move || {
        if let Some(window) = weak.upgrade()
            && let Err(error) = settings::show(&window)
        {
            eprintln!("Could not open Settings: {error}");
        }
    });
    register_sender_actions(window);
}

fn retry_registration(
    window: &ReceiverWindow,
    store: &ReceiverRegistration,
) -> Result<(), PlatformError> {
    let (startup, operation) = crate::application::start_receiver();
    if let Some(operation) = operation {
        replace_registered(Some(operation));
        pairing::resume_pairing()?;
        pairing::reopen()?;
    } else if startup == receiver_core::ReceptionStartup::Unregistered {
        show_welcome()?;
    } else if startup == receiver_core::ReceptionStartup::Registered {
        refresh_main(window, store.snapshot());
    }
    Ok(())
}

fn refresh_visible_main() {
    HOST.with_borrow(|host| {
        if let Some(window) = host
            && page_visible(window, ReceiverPage::Devices)
            && let Some(receiver) = REGISTERED_RECEIVER.with_borrow(Clone::clone)
        {
            refresh_main(window, receiver.store.snapshot());
        }
    });
}

fn refresh_main(window: &ReceiverWindow, snapshot: RegistrationSnapshot) {
    window.set_receiver_revoked(snapshot.status == RegistrationStatus::Revoked);
    window
        .set_receiver_credential_missing(snapshot.status == RegistrationStatus::MissingCredential);
    window.set_registration_malformed(snapshot.status == RegistrationStatus::Malformed);
    window.set_registration_unavailable(snapshot.status == RegistrationStatus::Unavailable);
    let devices = if snapshot.status == RegistrationStatus::Registered {
        snapshot.pairings
    } else {
        Vec::new()
    };
    set_sender_devices(window, devices);
}

fn set_sender_devices(window: &ReceiverWindow, devices: Vec<SenderDevice>) {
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

fn register_sender_actions(window: &ReceiverWindow) {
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
            let store = REGISTERED_RECEIVER
                .with_borrow(|receiver| receiver.as_ref().map(|receiver| receiver.store.clone()))
                .ok_or(SenderNameError::Storage)?;
            let name =
                store.rename_sender(&row.pairing_id, &draft.encode_utf16().collect::<Vec<_>>())?;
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
            && REGISTERED_RECEIVER.with_borrow(|receiver| {
                receiver.as_ref().is_some_and(|receiver| {
                    receiver
                        .store
                        .delete_unreadable_pairing(&row.pairing_id)
                        .is_ok()
                })
            })
        {
            window.invoke_close_editor();
            refresh_delivery_ui();
            let weak = window.as_weak();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade()
                    && page_visible(&window, ReceiverPage::Devices)
                {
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
    let window = host_window()?;
    window.set_chinese(platform::chinese());
    if !page_visible(&window, ReceiverPage::Welcome) {
        window.set_welcome_motion_enabled(platform::animations_enabled());
        window.invoke_restart_motion();
    }
    show_page(&window, ReceiverPage::Welcome)
}

fn host_window() -> Result<ReceiverWindow, PlatformError> {
    HOST.with_borrow_mut(|host| {
        if let Some(window) = host {
            return Ok(window.clone_strong());
        }
        let window = ReceiverWindow::new()?;
        let weak = window.as_weak();
        window.window().on_close_requested(move || {
            if let Some(window) = weak.upgrade()
                && window.get_page() == ReceiverPage::Settings
            {
                settings::leave(&window);
                window.invoke_focus_page();
            }
            CloseRequestResponse::HideWindow
        });
        let weak = window.as_weak();
        window.on_start_pairing(move || {
            if let Some(window) = weak.upgrade()
                && let Err(error) = pairing::open(window.get_chinese())
            {
                eprintln!("Could not open pairing: {error}");
            }
        });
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
        connect_device_actions(&window);
        pairing::connect(&window);
        settings::connect(&window);
        *host = Some(window.clone_strong());
        Ok(window)
    })
}

fn page_visible(window: &ReceiverWindow, page: ReceiverPage) -> bool {
    window.get_page() == page && window.window().is_visible()
}

fn show_page(window: &ReceiverWindow, page: ReceiverPage) -> Result<(), PlatformError> {
    let previous = window.get_page();
    if previous != page {
        let inner = WindowInner::from_pub(window.window());
        inner.close_all_popups();
        if previous == ReceiverPage::Settings {
            settings::leave(window);
        }
        window.set_page(page);
        window.invoke_reset_focus();
        inner.update_window_properties();
    }
    if !window.window().is_visible() {
        window.show()?;
    }
    platform::configure_host_chrome(window.window(), page == ReceiverPage::Devices);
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

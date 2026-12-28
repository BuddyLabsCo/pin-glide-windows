use std::{cell::RefCell, sync::Arc};

use receiver_core::{Core, Event, ReceptionStartup};

use crate::{
    platform,
    service::{PairingOperation, PairingStart, ReceivedSms, Service},
    ui,
};

#[cfg(all(test, debug_assertions))]
mod tests;

struct Host {
    core: Arc<Core>,
    service: Option<Service>,
    show_original: fn(ReceivedSms),
}

thread_local! {
    static PROCESS: RefCell<Option<Host>> = const { RefCell::new(None) };
}

pub(crate) fn current_core() -> Option<Arc<Core>> {
    PROCESS.with_borrow(|host| Some(host.as_ref()?.core.clone()))
}

pub(crate) fn start_receiver() -> (ReceptionStartup, Option<PairingOperation>) {
    PROCESS.with_borrow(|host| {
        let Some(host) = host.as_ref() else {
            return (ReceptionStartup::Unregistered, None);
        };
        PairingOperation::startup(&host.core, host.service.clone()).unwrap_or_else(|error| {
            eprintln!("Could not start Receiver reception: {error}");
            (ReceptionStartup::Unavailable, None)
        })
    })
}

#[cfg(test)]
pub(crate) fn start_reception() -> ReceptionStartup {
    let Some((core, service)) = PROCESS.with_borrow(|host| {
        let host = host.as_ref()?;
        Some((host.core.clone(), host.service.clone()))
    }) else {
        return ReceptionStartup::Unregistered;
    };
    core.start_reception(
        service,
        crate::service::connectivity_source(),
        Arc::new(platform::popup_epoch),
        crate::service::test_code,
    )
    .unwrap_or_else(|error| {
        eprintln!("Could not start Receiver reception: {error}");
        ReceptionStartup::Unavailable
    })
}

pub(crate) fn start_operation(start: PairingStart) -> Option<PairingOperation> {
    PROCESS.with_borrow(|host| {
        let host = host.as_ref()?;
        let service = host.service.clone();
        #[cfg(test)]
        if start == PairingStart::Registered {
            return Some(PairingOperation::start_on(
                &host.core,
                platform::popup_epoch,
                move || service,
                start,
            ));
        }
        Some(PairingOperation::managed(&host.core, service, start))
    })
}

pub(crate) fn refresh_operation(operation: &PairingOperation) -> Option<PairingOperation> {
    PROCESS.with_borrow(|host| {
        let host = host.as_ref()?;
        operation.refresh(&host.core, host.service.clone())
    })
}

pub(crate) fn dispatch() {
    let Some((core, show_original)) = PROCESS.with_borrow(|host| {
        let host = host.as_ref()?;
        Some((host.core.clone(), host.show_original))
    }) else {
        return;
    };
    let fallback = platform::without_ui();
    while let Some(event) = core.next_event() {
        match event {
            Event::State(snapshot) => {
                platform::set_delivery_status(snapshot.delivery);
                if !fallback {
                    ui::refresh_progress();
                }
            }
            Event::Refresh if fallback => ui::update_delivery_status(),
            Event::Refresh => ui::refresh_progress(),
            Event::Original(message) if fallback => {
                let _ = core
                    .commands
                    .popup_undisplayable(message.original.arrival.order);
            }
            Event::Original(message) => show_original(message),
            Event::PopupUpdate(_) if fallback => {}
            Event::PopupUpdate(update) => ui::show_update(update),
        }
    }
}

pub(crate) struct Process;

impl Process {
    pub(crate) fn start(service: Option<Service>) -> std::io::Result<Self> {
        let core = Core::start(
            crate::storage::current_storage()?,
            service.is_some(),
            || {
                if !platform::wake_fallback() {
                    let _ = slint::invoke_from_event_loop(dispatch);
                }
            },
        )?;
        PROCESS.set(Some(Host {
            core: Arc::new(core),
            service,
            show_original: ui::show_original,
        }));
        platform::synchronize_session();
        Ok(Self)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(core) = current_core() {
            core.stop();
        }
        ui::close();
        PROCESS.take();
    }
}

pub fn launch(explicit: bool) -> Result<(), Box<dyn std::error::Error>> {
    launch_app(explicit, ui::connect_service)
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn launch_with_connection(
    explicit: bool,
    connect: fn() -> Option<crate::service::Service>,
) -> Result<(), Box<dyn std::error::Error>> {
    if crate::test_environment::directory().is_none() {
        return Err(std::io::Error::other("a Pin Glide test directory is required").into());
    }
    launch_app(explicit, connect)
}

fn launch_app(
    explicit: bool,
    connect: fn() -> Option<crate::service::Service>,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::test_environment::validate()?;
    let Some(instance) = platform::Instance::claim(explicit)? else {
        return Ok(());
    };
    if crate::test_environment::directory().is_some() {
        let animation_override = match std::env::var("PINGLIDE_TEST_REDUCED_MOTION").as_deref() {
            Ok("0") => Some(true),
            Ok("1") => Some(false),
            _ => None,
        };
        platform::set_animation_preference_override(animation_override);
    }
    ui::initialize_preferences();
    run_with_connection(
        instance,
        explicit,
        select_backend,
        platform::Instance::listen,
        connect,
    )
}

pub fn select_backend() -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit::{
        event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows, window::WindowButtons,
    };
    let mut backend = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(|attributes| {
            platform::popup_attributes(attributes)
                .with_resizable(false)
                .with_enabled_buttons(WindowButtons::CLOSE)
        });
    if crate::test_environment::directory().is_some() {
        let mut builder = EventLoop::with_user_event();
        builder.with_any_thread(true);
        backend = backend.with_winit_event_loop_builder(builder);
    }
    backend.select()
}

pub(crate) fn run_with_connection(
    instance: platform::Instance,
    mut explicit: bool,
    mut select_backend: impl FnMut() -> Result<(), slint::PlatformError>,
    start_listener: impl FnOnce(
        &platform::Instance,
        windows_sys::Win32::Foundation::HWND,
    ) -> std::io::Result<platform::ActivationListener>,
    connect: impl FnOnce() -> Option<Service>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Err(error) = platform::enable_per_monitor_dpi() {
        eprintln!("Could not set per-monitor DPI awareness: {error}");
    }
    let tray = platform::Tray::new(instance.window_name())?;
    ui::restore_shortcut();
    let _activation = match start_listener(&instance, tray.window()) {
        Ok(listener) => Some(listener),
        Err(error) => {
            eprintln!("Could not listen for another launch: {error}");
            tray.poll_activation(instance.activation_event())?;
            None
        }
    };
    let _process = Process::start(connect())?;
    let mut backend_ready = false;
    let mut show_enrollment = ui::start_receiver();
    loop {
        let ui_result = (|| {
            if !backend_ready {
                select_backend()?;
                backend_ready = true;
            }
            dispatch();
            if show_enrollment {
                ui::resume_pairing()?;
                show_enrollment = false;
            }
            if explicit {
                ui::open();
            }
            slint::run_event_loop_until_quit()
        })();
        match ui_result {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("Could not run the Welcome interface: {error}"),
        }
        if !tray.run_without_ui()? {
            return Ok(());
        }
        explicit = true;
    }
}

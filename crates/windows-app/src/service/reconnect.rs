use std::sync::LazyLock;

use receiver_core::service::delivery::ConnectivitySource;

#[cfg(test)]
mod tests;

static CONNECTIVITY: LazyLock<ConnectivitySource> = LazyLock::new(ConnectivitySource::default);

pub(crate) fn connectivity_source() -> &'static ConnectivitySource {
    &CONNECTIVITY
}

#[cfg(all(test, windows))]
pub(crate) fn connectivity_events_for_test() -> receiver_core::service::delivery::ConnectivityEvents
{
    CONNECTIVITY.subscribe()
}

#[cfg(windows)]
pub(crate) fn power_changed(suspended: bool) {
    CONNECTIVITY.set_suspended(suspended);
}

#[cfg(windows)]
pub(crate) fn connectivity_improved() {
    CONNECTIVITY.improved();
}

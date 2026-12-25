use slint::ComponentHandle;

use super::{HOST, ReceiverPage, ReceiverWindow, page_visible};

pub(crate) fn visible_main() -> Option<ReceiverWindow> {
    HOST.with_borrow(|host| {
        let window = host.as_ref()?;
        page_visible(window, ReceiverPage::Devices).then(|| window.clone_strong())
    })
}

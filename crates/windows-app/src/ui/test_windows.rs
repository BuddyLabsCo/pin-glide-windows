use slint::ComponentHandle;

use super::{MAIN, MainWindow};

pub(crate) fn visible_main() -> Option<MainWindow> {
    MAIN.with_borrow(|main| {
        let window = &main.as_ref()?.0;
        window.window().is_visible().then(|| window.clone_strong())
    })
}

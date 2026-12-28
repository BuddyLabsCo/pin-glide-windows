#![allow(dead_code)]

pub fn has_single_invalid_plaintext(log: &std::path::Path) -> bool {
    std::fs::read_to_string(log)
        .is_ok_and(|log| log.lines().count() == 1 && log.ends_with(" InvalidPlaintext\n"))
}

#[path = "../../../../.core/crates/receiver-core/tests/support/pairing_peer.rs"]
mod peer;
pub use peer::*;

#[cfg(debug_assertions)]
pub fn in_test_process(run: impl FnOnce(&std::path::Path)) {
    run_isolated(|command| command.status().unwrap(), run);
}

#[cfg(debug_assertions)]
pub fn run_isolated(
    launch: impl FnOnce(&mut std::process::Command) -> std::process::ExitStatus,
    run: impl FnOnce(&std::path::Path),
) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("PINGLIDE_ISOLATED_TEST").as_deref() == Ok(name) {
        let directory = std::env::var_os("PINGLIDE_TEST_DIRECTORY").unwrap();
        return run(std::path::Path::new(&directory));
    }
    let directory = tempfile::Builder::new()
        .prefix("PinGlideTest-")
        .tempdir()
        .unwrap();
    let status = launch(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("PINGLIDE_ISOLATED_TEST", name)
            .env("PINGLIDE_TEST_DIRECTORY", directory.path()),
    );
    assert!(status.success(), "{name}");
}

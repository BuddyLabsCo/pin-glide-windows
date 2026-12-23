use std::{io, path::PathBuf};

use receiver_core::Storage;
pub(crate) use receiver_core::registration::{
    Enrollment, PairingReference, PairingSenders, RegistrationStore,
};

pub(crate) use receiver_core::registration::pending_add;
#[cfg(windows)]
pub(crate) mod settings;
#[cfg(all(test, windows))]
mod tests;
#[cfg(windows)]
mod windows;

pub(crate) fn registration_at(path: PathBuf) -> RegistrationStore {
    let directory = path.parent().map(PathBuf::from).unwrap_or_default();
    RegistrationStore::new(path, platform_storage(directory))
}

pub(crate) fn current_registration() -> io::Result<RegistrationStore> {
    #[cfg(windows)]
    {
        match crate::application::current_core() {
            Some(core) => Ok(core.registration().clone()),
            None => current_storage().map(RegistrationStore::from_storage),
        }
    }
    #[cfg(not(windows))]
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
pub(crate) fn current_storage() -> io::Result<Storage> {
    windows::app_data().map(platform_storage)
}

pub fn platform_storage(directory: PathBuf) -> Storage {
    Storage {
        directory,
        protect,
        unprotect,
    }
}

#[cfg(windows)]
use windows::{protect, unprotect};

#[cfg(not(windows))]
fn protect(_: &[u8]) -> io::Result<Vec<u8>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
fn unprotect(_: &[u8]) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    Err(io::ErrorKind::Unsupported.into())
}

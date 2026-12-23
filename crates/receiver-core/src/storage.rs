use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::Serialize;
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Storage {
    pub directory: PathBuf,
    pub protect: fn(&[u8]) -> io::Result<Vec<u8>>,
    pub unprotect: fn(&[u8]) -> io::Result<Zeroizing<Vec<u8>>>,
}

pub fn replace_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    stage_json(path, value)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

pub fn stage_json(path: &Path, value: &impl Serialize) -> io::Result<tempfile::NamedTempFile> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    fs::create_dir_all(directory)?;
    let mut stage = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(stage.as_file_mut(), value).map_err(io::Error::from)?;
    stage.as_file().sync_all()?;
    Ok(stage)
}

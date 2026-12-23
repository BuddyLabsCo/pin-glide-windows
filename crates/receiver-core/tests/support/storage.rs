use receiver_core::Storage;
use zeroize::Zeroizing;

pub fn storage(directory: &tempfile::TempDir) -> Storage {
    Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.iter().map(|byte| !byte).collect()),
        unprotect: |bytes| Ok(Zeroizing::new(bytes.iter().map(|byte| !byte).collect())),
    }
}

use std::{
    fs::OpenOptions,
    io::{self, Write},
    sync::Mutex,
};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::delivery::ReceiveError;

use super::RegistrationStore;

const MAX_LOG_BYTES: u64 = 16 * 1024;
static LOG_WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
pub(crate) enum ExtractionFailure {
    AcquisitionFailed,
    AcquisitionTimedOut,
    InferenceFailed,
    InferenceTimedOut,
}

pub enum DeliveryRejection {
    InvalidEnvelope,
    ReceiverMismatch,
    InboxUnavailable,
    Receive(ReceiveError),
}

impl DeliveryRejection {
    fn category(self) -> &'static str {
        match self {
            Self::InvalidEnvelope => "InvalidEnvelope",
            Self::ReceiverMismatch => "ReceiverMismatch",
            Self::InboxUnavailable => "InboxUnavailable",
            Self::Receive(ReceiveError::UnsupportedCrypto) => "UnsupportedCrypto",
            Self::Receive(ReceiveError::PairingKeyUnavailable) => "PairingKeyUnavailable",
            Self::Receive(ReceiveError::InvalidEncoding) => "InvalidEncoding",
            Self::Receive(ReceiveError::AuthenticationFailed) => "AuthenticationFailed",
            Self::Receive(ReceiveError::InvalidPlaintext) => "InvalidPlaintext",
        }
    }
}

impl RegistrationStore {
    pub fn record_delivery_rejection(&self, rejection: DeliveryRejection) -> io::Result<()> {
        self.record_diagnostic(rejection.category())
    }

    pub(crate) fn record_extraction_failure(&self, failure: ExtractionFailure) -> io::Result<()> {
        let result = self.record_diagnostic(match failure {
            ExtractionFailure::AcquisitionFailed => "ModelAcquisitionFailed",
            ExtractionFailure::AcquisitionTimedOut => "ModelAcquisitionTimedOut",
            ExtractionFailure::InferenceFailed => "ModelInferenceFailed",
            ExtractionFailure::InferenceTimedOut => "ModelInferenceTimedOut",
        });
        #[cfg(test)]
        if let Some(attempt) = &self.extraction_diagnostic {
            let _ = attempt.send(result.is_ok());
        }
        result
    }

    fn record_diagnostic(&self, category: &'static str) -> io::Result<()> {
        let _writer = LOG_WRITER
            .lock()
            .map_err(|_| io::Error::other("diagnostic writer unavailable"))?;
        let timestamp = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .map_err(io::Error::other)?
            .format(&Rfc3339)
            .map_err(io::Error::other)?;
        let record = format!("{timestamp} {category}\n");
        let path = self.path.with_file_name("diagnostics.log");
        let mut log = OpenOptions::new().create(true).append(true).open(&path)?;
        if log.metadata()?.len() > MAX_LOG_BYTES - record.len() as u64 {
            drop(log);
            let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let mut replacement = tempfile::NamedTempFile::new_in(directory)?;
            replacement.write_all(record.as_bytes())?;
            replacement.as_file().sync_all()?;
            replacement.persist(path).map_err(|error| error.error)?;
            return Ok(());
        }
        log.write_all(record.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::UtcOffset;

    fn store(dir: &tempfile::TempDir) -> RegistrationStore {
        RegistrationStore::from_storage(crate::Storage {
            directory: dir.path().into(),
            protect: |_| unreachable!(),
            unprotect: |_| unreachable!(),
        })
    }

    fn assert_record(record: &str, expected: &str) {
        let (timestamp, category) = record.strip_suffix('\n').unwrap().split_once(' ').unwrap();
        assert_eq!(
            OffsetDateTime::parse(timestamp, &Rfc3339).unwrap().offset(),
            UtcOffset::UTC
        );
        assert_eq!(category, expected);
    }

    #[test]
    fn diagnostics_accept_an_exact_fit_and_keep_the_record_that_triggers_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let path = dir.path().join("diagnostics.log");
        store
            .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
            .unwrap();
        let record = std::fs::read_to_string(&path).unwrap();
        assert_record(&record, "InvalidEnvelope");
        let prefix = vec![b'x'; MAX_LOG_BYTES as usize - record.len()];
        std::fs::write(&path, &prefix).unwrap();
        store
            .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
            .unwrap();
        let full = std::fs::read(&path).unwrap();
        assert_eq!(full.len(), MAX_LOG_BYTES as usize);
        assert!(full.starts_with(&prefix));
        assert!(full.ends_with(b" InvalidEnvelope\n"));
        store
            .record_delivery_rejection(DeliveryRejection::ReceiverMismatch)
            .unwrap();
        assert_record(&std::fs::read_to_string(&path).unwrap(), "ReceiverMismatch");
    }

    #[test]
    fn diagnostics_resume_after_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let path = dir.path().join("diagnostics.log");
        std::fs::create_dir(&path).unwrap();
        assert!(
            store
                .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
                .is_err()
        );
        std::fs::remove_dir(&path).unwrap();
        store
            .record_delivery_rejection(DeliveryRejection::ReceiverMismatch)
            .unwrap();
        assert_record(&std::fs::read_to_string(&path).unwrap(), "ReceiverMismatch");
    }
}

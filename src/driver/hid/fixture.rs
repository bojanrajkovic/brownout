//! Writes a UPS's report descriptor and feature reports to files, so that the HID driver's tests
//! can run without a UPS.

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::Transport;
use super::layout::{self, LayoutError};

/// The name of the file that has the report descriptor.
pub const DESCRIPTOR_FILE: &str = "descriptor.bin";

/// Returns the name of the file that has feature report `id`.
#[must_use]
pub fn report_file(id: u8) -> String {
    format!("feature-{id:02x}.bin")
}

/// Why brownout couldn't write a UPS's reports to files.
#[derive(Debug, Error)]
pub enum DumpError {
    #[error("can't use the UPS's report descriptor")]
    Descriptor(#[from] LayoutError),
    #[error("can't write {}", path.display())]
    Write { path: PathBuf, source: io::Error },
}

/// Creates `directory` if it's missing, then writes `descriptor` and every feature report that
/// it describes to files there. Returns the ID and the error for each feature report that
/// `transport` couldn't read.
///
/// # Errors
///
/// Returns [`DumpError`] if brownout can't write a file, or if `descriptor` is invalid. `dump`
/// writes `descriptor` to its file before parsing it, so the file shows what the UPS sent even
/// when the descriptor is invalid.
pub fn dump(
    directory: &Path,
    descriptor: &[u8],
    transport: &mut impl Transport,
) -> Result<Vec<(u8, io::Error)>, DumpError> {
    let write = |name: &str, bytes: &[u8]| {
        let path = directory.join(name);
        std::fs::write(&path, bytes).map_err(|source| DumpError::Write { path, source })
    };

    std::fs::create_dir_all(directory).map_err(|source| DumpError::Write {
        path: directory.to_owned(),
        source,
    })?;
    write(DESCRIPTOR_FILE, descriptor)?;

    let mut missing = Vec::new();
    for (id, length) in layout::feature_report_lengths(descriptor)? {
        match transport.feature_report(id, length) {
            Ok(report) => write(&report_file(id), &report)?,
            Err(error) => missing.push((id, error)),
        }
    }

    Ok(missing)
}

/// Reads the report descriptor and the feature reports that [`dump`] wrote to `directory`.
#[cfg(test)]
pub(super) fn load(directory: &Path) -> (Vec<u8>, layout::Reports) {
    let descriptor = std::fs::read(directory.join(DESCRIPTOR_FILE)).unwrap();
    let reports = (0..=u8::MAX)
        .filter_map(|id| match std::fs::read(directory.join(report_file(id))) {
            Ok(report) => Some((id, report)),
            // `dump` writes a file only for the reports that the UPS has.
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!("can't read report {id:#04x}: {error}"),
        })
        .collect();

    (descriptor, reports)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::driver::hid::testing::{self, FakeTransport};

    #[test]
    fn dump_writes_the_descriptor_and_each_report_that_the_ups_returns() {
        let directory = tempfile::tempdir().unwrap();
        let mut reports = testing::on_mains();
        reports.remove(&testing::LOAD);
        let mut transport = FakeTransport::new(reports);

        let missing = dump(directory.path(), &testing::descriptor(), &mut transport).unwrap();

        let missing: Vec<u8> = missing.into_iter().map(|(id, _)| id).collect();
        assert_eq!(missing, [testing::LOAD]);
        assert_eq!(
            fs::read(directory.path().join(DESCRIPTOR_FILE)).unwrap(),
            testing::descriptor()
        );
        assert_eq!(
            fs::read(directory.path().join("feature-04.bin")).unwrap(),
            [testing::STATUS, testing::AC_PRESENT | testing::CHARGING]
        );
        assert!(!directory.path().join("feature-07.bin").exists());
        // The driver doesn't poll the shutdown delay report, but `dump` still writes it.
        assert!(directory.path().join("feature-09.bin").exists());
    }

    #[test]
    fn dump_writes_a_descriptor_that_it_cannot_parse() {
        let directory = tempfile::tempdir().unwrap();
        let mut transport = FakeTransport::new(testing::on_mains());

        let error = dump(directory.path(), &[0x26, 0xFF], &mut transport).unwrap_err();

        assert!(matches!(error, DumpError::Descriptor(_)));
        assert_eq!(
            fs::read(directory.path().join(DESCRIPTOR_FILE)).unwrap(),
            [0x26, 0xFF]
        );
    }
}

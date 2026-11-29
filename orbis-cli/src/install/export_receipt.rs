use super::super::directory::{DirectoryReport, ExportManifest, VerificationTarget};
use super::*;

/// A completed export, retaining its directory and the manifest built from the
/// copied sources. Verification does not trust a replacement directory or a
/// rewritten manifest found at the destination path.
#[derive(Debug)]
pub struct ExportedDirectory {
    report: ExportReport,
    dir: Dir,
    manifest: ExportManifest,
}

impl ExportedDirectory {
    pub(super) fn new(report: ExportReport, dir: Dir, manifest: ExportManifest) -> Self {
        Self {
            report,
            dir,
            manifest,
        }
    }

    pub fn report(&self) -> &ExportReport {
        &self.report
    }

    pub fn into_report(self) -> ExportReport {
        self.report
    }

    /// Verify the retained directory against this export's expected hashes.
    /// Check the displayed path and persisted manifest before and after hashing
    /// so a concurrent replacement cannot be reported as a verified export.
    pub fn verify(&self, progress: impl ExtractProgress) -> Result<DirectoryReport> {
        VerificationTarget::Published(&self.report.destination).verify(
            &self.dir,
            &self.manifest,
            &progress,
        )
    }
}

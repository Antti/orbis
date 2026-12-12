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
    completion: Option<DirectoryReport>,
}

impl ExportedDirectory {
    pub(super) fn new(report: ExportReport, dir: Dir, manifest: ExportManifest) -> Self {
        Self {
            report,
            dir,
            manifest,
            completion: None,
        }
    }

    pub(super) fn resumed(
        report: ExportReport,
        dir: Dir,
        manifest: ExportManifest,
        verification: DirectoryReport,
    ) -> Self {
        Self {
            report,
            dir,
            manifest,
            completion: Some(verification),
        }
    }

    // Only the immediate export-and-verify operation can reuse the scan. Public
    // verify() must always catch changes made after the caller received a receipt.
    pub(super) fn finish_verification(
        &mut self,
        progress: &impl ExtractProgress,
    ) -> Result<DirectoryReport> {
        if let Some(report) = self.completion.take() {
            VerificationTarget::Published(&self.report.destination).check_destination(
                &self.dir,
                &self.manifest,
                progress,
            )?;
            Ok(report)
        } else {
            self.verify(progress)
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

//! AppKit integration shared by Finder drags and the directory picker.
use block2::RcBlock;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSModalResponseOK, NSOpenPanel, NSView};
use objc2_foundation::{NSString, NSURL};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    task::Poll,
};

pub fn view(frame: &eframe::Frame, _mtm: MainThreadMarker) -> crate::operations::Result<&NSView> {
    let RawWindowHandle::AppKit(handle) = frame.window_handle()?.as_raw() else {
        return Err("Expected an AppKit window".into());
    };
    // SAFETY: eframe owns this view for the lifetime of the borrowed frame,
    // and MainThreadMarker restricts access to the AppKit thread.
    Ok(unsafe { handle.ns_view.cast::<NSView>().as_ref() })
}

pub struct Sheet {
    panel: Retained<NSOpenPanel>,
    accepted: Arc<OnceLock<bool>>,
}

// rfd 0.17 checks starting directories again on the main thread. Mark the
// URL as a directory explicitly so creating it needs no filesystem lookup.

fn directory_url(path: &Path) -> Option<Retained<NSURL>> {
    NSURL::from_directory_path(path)
}

impl Sheet {
    pub fn open(
        frame: &eframe::Frame,
        ctx: &eframe::egui::Context,
        title: &str,
        initial: Option<&Path>,
    ) -> Option<Sheet> {
        let mtm = MainThreadMarker::new()?;
        let window = view(frame, mtm).ok()?.window()?;
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setCanCreateDirectories(true);
        panel.setMessage(Some(&NSString::from_str(title)));
        if let Some(url) = initial.and_then(directory_url) {
            panel.setDirectoryURL(Some(&url));
        }

        let accepted = Arc::new(OnceLock::new());
        let result = accepted.clone();
        let ctx = ctx.clone();
        let complete = RcBlock::new(move |response| {
            let _ = result.set(response == NSModalResponseOK);
            ctx.request_repaint();
        });
        panel.beginSheetModalForWindow_completionHandler(&window, &complete);
        Some(Self { panel, accepted })
    }

    pub fn poll(&self) -> Poll<Option<PathBuf>> {
        match self.accepted.get() {
            None => Poll::Pending,
            Some(false) => Poll::Ready(None),
            Some(true) => Poll::Ready(self.panel.URL().and_then(|url| url.to_file_path())),
        }
    }
}

#[test]
fn a_directory_hint_does_not_have_to_exist_to_form_a_directory_url() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("Missing directory");
    let url = directory_url(&path).unwrap();
    assert!(url.hasDirectoryPath());
    assert_eq!(url.to_file_path().unwrap(), path);
}

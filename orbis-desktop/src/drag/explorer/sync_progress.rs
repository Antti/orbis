//! The source event loop is inside OLE during a synchronous drop. The Shell
//! progress dialog runs its own UI thread, so it can still display progress
//! and accept Cancel while GetData waits for the extraction worker.
use super::{Completion, Receiver, RecvTimeoutError, Session};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, ThreadId},
    time::Duration,
};
use windows::{
    Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::Shell::{CLSID_ProgressDialog, IProgressDialog, PROGDLG_NOTIME},
    },
    core::{Result, w},
};

// Only the source thread changes this flag. A stream factory can run in any
// apartment, including on the source thread after an async drop returns.
pub(super) struct SourceUi {
    owner: ThreadId,
    blocked: AtomicBool,
    open_progress: OpenProgress,
}

pub(super) trait ProgressWindow {
    fn update(&self, done: u64, total: u64) -> Result<bool>;
}

pub(super) type OpenProgress = fn() -> Result<Box<dyn ProgressWindow>>;

impl SourceUi {
    pub(super) fn current() -> Self {
        Self::with_progress(|| Ok(Box::new(Dialog::show()?)))
    }

    pub(super) fn with_progress(open_progress: OpenProgress) -> Self {
        Self {
            owner: thread::current().id(),
            blocked: AtomicBool::new(false),
            open_progress,
        }
    }

    pub(super) fn while_blocked<T>(&self, work: impl FnOnce() -> T) -> T {
        if thread::current().id() != self.owner || self.blocked.swap(true, Ordering::Release) {
            return work();
        }
        struct Unblock<'a>(&'a AtomicBool);
        impl Drop for Unblock<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = Unblock(&self.blocked);
        work()
    }
}

struct Dialog(IProgressDialog);

impl Dialog {
    fn show() -> Result<Self> {
        unsafe {
            let dialog: IProgressDialog =
                CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(w!("Extracting package files"))?;
            dialog.StartProgressDialog(None, None, PROGDLG_NOTIME, None)?;
            let window = Self(dialog);
            window
                .0
                .SetLine(1, w!("Preparing files for File Explorer"), false, None)?;
            Ok(window)
        }
    }
}

impl ProgressWindow for Dialog {
    fn update(&self, done: u64, total: u64) -> Result<bool> {
        unsafe {
            if total != 0 {
                self.0.SetProgress64(done, total)?;
            }
            Ok(self.0.HasUserCancelled().as_bool())
        }
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        let _ = unsafe { self.0.StopProgressDialog() };
    }
}

pub(super) fn wait_for_stage(reply: &Receiver<bool>, session: &Session) -> bool {
    // Give a quick extraction time to finish before opening a window.
    let mut timeout = Duration::from_millis(400);
    let mut window = None;
    loop {
        let ready = match reply.recv_timeout(timeout) {
            Ok(ready) => Some(ready),
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => None,
        };
        if session.is_finished() {
            return false;
        }
        if window.is_none() && ready.is_none() && session.ui.blocked.load(Ordering::Acquire) {
            match (session.ui.open_progress)() {
                Ok(opened) => window = Some(opened),
                Err(error) => {
                    session.finish(Completion::Failed(windows::core::Error::new(
                        error.code(),
                        format!("Could not open the File Explorer progress window: {error}"),
                    )));
                    return false;
                }
            }
        }
        if let Some(window) = &window {
            let (done, total) = session.bytes();
            match window.update(done, total) {
                Ok(false) => {}
                Ok(true) => {
                    session.finish(Completion::Cancelled);
                    return false;
                }
                Err(error) => {
                    session.finish(Completion::Failed(error));
                    return false;
                }
            }
        }
        if let Some(ready) = ready {
            return ready;
        }
        timeout = Duration::from_millis(100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "opens a Shell progress window on an interactive Windows desktop"]
    fn shell_progress_window_reports_its_cancel_button() {
        use std::time::Instant;
        use windows::{
            Win32::{
                Foundation::{LPARAM, WPARAM},
                System::Ole::IOleWindow,
                UI::WindowsAndMessaging::{IDCANCEL, PostMessageW, WM_COMMAND},
            },
            core::Interface,
        };
        let _ole = super::super::OleApartment::enter().unwrap();
        let dialog = Dialog::show().unwrap();
        let owner = dialog.0.cast::<IOleWindow>().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let window = loop {
            if let Ok(window) = unsafe { owner.GetWindow() }
                && !window.is_invalid()
            {
                break window;
            }
            assert!(
                Instant::now() < deadline,
                "Shell did not create a progress window"
            );
            thread::sleep(Duration::from_millis(20));
        };
        unsafe {
            PostMessageW(
                Some(window),
                WM_COMMAND,
                WPARAM(IDCANCEL.0 as usize),
                LPARAM(0),
            )
            .unwrap();
        }
        while !dialog.update(1, 2).unwrap() {
            assert!(
                Instant::now() < deadline,
                "Shell did not report cancellation"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn only_blocking_the_source_thread_takes_away_the_app_progress_ui() {
        let ui = SourceUi::current();
        let check_from_receiver = |expected| {
            thread::scope(|threads| {
                threads.spawn(|| {
                    ui.while_blocked(|| assert_eq!(ui.blocked.load(Ordering::Acquire), expected))
                });
            });
        };
        check_from_receiver(false);
        ui.while_blocked(|| {
            ui.while_blocked(|| check_from_receiver(true));
            check_from_receiver(true);
        });
        check_from_receiver(false);
    }
}

//! The source event loop is inside OLE during a synchronous drop. The Shell
//! progress dialog runs its own UI thread, so it can still display progress
//! and accept Cancel while GetData waits for the extraction worker.
use super::{Completion, Receiver, RecvTimeoutError, Session};
use std::{cell::OnceCell, time::Duration};
use windows::{
    Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::Shell::{CLSID_ProgressDialog, IProgressDialog, PROGDLG_NOTIME},
    },
    core::{Result, w},
};

struct Dialog(IProgressDialog);

impl Dialog {
    fn show() -> Result<Self> {
        unsafe {
            let dialog: IProgressDialog =
                CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(w!("Extracting package files"))?;
            dialog.SetLine(1, w!("Preparing files for File Explorer"), false, None)?;
            dialog.StartProgressDialog(None, None, PROGDLG_NOTIME, None)?;
            Ok(Self(dialog))
        }
    }

    fn update(&self, session: &Session) -> Result<bool> {
        let (done, total) = session.bytes();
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
    // Quick transfers need no additional window. Async targets leave the main
    // Orbis progress view available.
    let mut timeout = Duration::from_millis(400);
    let dialog = OnceCell::new();
    loop {
        let ready = match reply.recv_timeout(timeout) {
            Ok(ready) => Some(ready),
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => None,
        };
        if session.is_finished() {
            return false;
        }
        if ready.is_none() && session.needs_sync_dialog() {
            dialog.get_or_init(|| {
                let dialog = Dialog::show()?;
                #[cfg(test)]
                if let Some(observe) = session.dialog_opened.get() {
                    observe(&dialog.0)?;
                }
                Ok::<_, windows::core::Error>(dialog)
            });
        }
        if let Some(dialog) = dialog.get() {
            match dialog
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|d| d.update(session))
            {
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

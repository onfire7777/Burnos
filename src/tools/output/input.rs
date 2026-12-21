//! A program can block forever on stdin. Never perform writes on the
//! process monitor, voice loop or UI thread. Closing a process group
//! closes the corresponding pipe and wakes a blocked writer.
use super::*;
use std::{
    io::Write,
    process::ChildStdin,
    sync::mpsc::{SyncSender, sync_channel},
};
type Receipt = Box<dyn FnOnce(bool) + Send>;
struct Request {
    data: Option<Vec<u8>>,
    receipt: Receipt,
}
#[derive(Default, Clone)]
pub(super) struct Port(Arc<Mutex<Option<SyncSender<Request>>>>);
impl Port {
    pub(super) fn attach(&self, mut stream: ChildStdin, cancel: Cancel) -> Result<()> {
        let (tx, rx) = sync_channel::<Request>(1);
        let weak = Arc::downgrade(&self.0);
        std::thread::Builder::new()
            .name("burnos-terminal-input".into())
            .spawn(move || {
                while let Ok(Request { data, receipt }) = rx.recv() {
                    if cancel.load(Ordering::Acquire) {
                        receipt(false);
                        break;
                    }
                    let Some(bytes) = data else {
                        drop(stream);
                        receipt(true);
                        return;
                    };
                    let ok = stream
                        .write_all(&bytes)
                        .and_then(|()| stream.flush())
                        .is_ok();
                    receipt(ok);
                    if !ok {
                        break;
                    }
                }
                if let Some(port) = weak.upgrade() {
                    port.lock().unwrap_or_else(|p| p.into_inner()).take();
                }
            })?;
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        Ok(())
    }
}
impl Monitor {
    pub(crate) fn accepts_input(&self) -> bool {
        self.input
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }
    pub(crate) fn submit_input(
        &self,
        data: Option<Vec<u8>>,
        receipt: impl FnOnce(bool) + Send + 'static,
    ) -> Result<()> {
        let mut port = self.input.0.lock().unwrap_or_else(|p| p.into_inner());
        let closing = data.is_none();
        if data.as_ref().is_some_and(|b| b.len() > 513 || b.is_empty()) {
            return Err("Use one short input line.".into());
        }
        let channel = port.as_ref().ok_or("This command has no open input.")?;
        channel
            .try_send(Request {
                data,
                receipt: Box::new(receipt),
            })
            .map_err(|_| "Input is busy or the program ended. Check the terminal.")?;
        if closing {
            *port = None;
        }
        Ok(())
    }
}

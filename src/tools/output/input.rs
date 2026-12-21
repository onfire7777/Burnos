//! A program can block forever on stdin. Never perform writes on the
//! process monitor, voice loop or UI thread. Closing a process group
//! closes the corresponding pipe and wakes a blocked writer.
use super::*;
use std::{
    io::Write,
    sync::mpsc::{SyncSender, sync_channel},
};
type Receipt = Box<dyn FnOnce(bool) + Send>;
pub(super) struct Request {
    data: Option<Vec<u8>>,
    frame: Option<ConsoleFrame>,
    receipt: Receipt,
}
#[derive(Default, Clone)]
pub(super) struct Port(pub(super) Arc<Mutex<Option<SyncSender<Request>>>>);

fn write(stream: &mut impl Write, data: Option<Vec<u8>>, console: bool) -> io::Result<()> {
    match data {
        Some(mut bytes) => {
            if console && bytes.last() == Some(&b'\n') {
                bytes.pop();
                bytes.push(b'\r');
            }
            stream.write_all(&bytes)?;
        }
        None if console => {
            // An input writer shares the terminal with its reader. A
            // line discipline expects an EOF key, not a closed descriptor.
            #[cfg(unix)]
            stream.write_all(b"\x04")?;
            #[cfg(windows)]
            stream.write_all(b"\x1a\r")?;
        }
        None => return Ok(()),
    }
    stream.flush()
}
impl Monitor {
    pub(super) fn attach(
        &self,
        mut stream: impl Write + Send + 'static,
        cancel: Cancel,
    ) -> Result<()> {
        let (tx, rx) = sync_channel::<Request>(1);
        let weak = Arc::downgrade(&self.input.0);
        let view = Arc::downgrade(&self.view);
        std::thread::Builder::new()
            .name("burnos-terminal-input".into())
            .spawn(move || {
                while let Ok(Request {
                    data,
                    frame,
                    receipt,
                }) = rx.recv()
                {
                    if cancel.load(Ordering::Acquire) {
                        receipt(false);
                        break;
                    }
                    if view.upgrade().is_none_or(|v| {
                        v.lock().unwrap_or_else(|p| p.into_inner()).console != frame
                    }) {
                        receipt(false);
                        continue;
                    }
                    let closing = data.is_none();
                    let ok = write(&mut stream, data, frame.is_some()).is_ok();
                    if closing {
                        drop(stream);
                        receipt(ok);
                        return;
                    }
                    receipt(ok);
                    if !ok {
                        break;
                    }
                }
                if let Some(port) = weak.upgrade() {
                    port.lock().unwrap_or_else(|p| p.into_inner()).take();
                }
            })?;
        *self.input.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        Ok(())
    }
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
        frame: Option<ConsoleFrame>,
        receipt: impl FnOnce(bool) + Send + 'static,
    ) -> Result<()> {
        if frame != self.frame() {
            return Err("The terminal changed. Review the current screen first.".into());
        }
        if frame.is_some_and(|f| f.protected) && data.is_some() {
            return Err("I can't send text or keys to a hidden prompt.".into());
        }
        let mut port = self.input.0.lock().unwrap_or_else(|p| p.into_inner());
        let closing = data.is_none();
        if data.as_ref().is_some_and(|b| b.len() > 513 || b.is_empty()) {
            return Err("Use one short input line.".into());
        }
        let channel = port.as_ref().ok_or("This command has no open input.")?;
        channel
            .try_send(Request {
                data,
                frame,
                receipt: Box::new(receipt),
            })
            .map_err(|_| "Input is busy or the program ended. Check the terminal.")?;
        if closing {
            *port = None;
        }
        Ok(())
    }
}

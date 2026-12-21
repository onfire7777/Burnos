//! Resolve consent before starting the device's short hardware timeout.
//! Only the UI thread can act on a decision. Dropping the receiver revokes
//! permission for a pending attempt, even if a callback has already fired.
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

#[derive(Default)]
pub(crate) struct Microphone {
    pending: Option<Receiver<bool>>,
    retried: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Decision {
    Allow,
    Deny,
}

impl Microphone {
    pub fn request(&mut self) {
        self.begin(request_access);
    }
    fn begin(&mut self, request: impl FnOnce(Sender<bool>)) {
        self.retried = false;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        request(tx);
    }
    pub fn cancel(&mut self) {
        self.pending = None;
    }
    pub fn waiting(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(&mut self) -> Option<Decision> {
        let decision = match self.pending.as_ref()?.try_recv() {
            Ok(true) => Decision::Allow,
            Ok(false) | Err(TryRecvError::Disconnected) => Decision::Deny,
            Err(TryRecvError::Empty) => return None,
        };
        self.cancel();
        Some(decision)
    }
    pub fn retry_open(&mut self, kind: capta::ErrorKind, started: bool) -> bool {
        if !started && !self.waiting() && !self.retried && kind == capta::ErrorKind::Stalled {
            self.retried = true;
            return true;
        }
        false
    }
}

#[cfg(windows)]
fn request_access(tx: Sender<bool>) {
    // WASAPI enforces the system's desktop microphone privacy setting on open.
    let _ = tx.send(true);
}

#[cfg(target_os = "macos")]
fn request_access(tx: Sender<bool>) {
    use block2::RcBlock;
    use objc2::{class, msg_send, runtime::Bool};
    use objc2_foundation::NSString;

    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {
        static AVMediaTypeAudio: &'static NSString;
    }
    // SAFETY: Both class selectors are available since macOS 10.14.
    // AVMediaTypeAudio is a framework-owned string constant. The result
    // of the status selector is NSInteger. The escaping void(BOOL) block
    // owns a thread-safe sender and touches no AppKit or capture state.
    unsafe {
        let device = class!(AVCaptureDevice);
        let status: isize = msg_send![device, authorizationStatusForMediaType: AVMediaTypeAudio];
        if status == 0 {
            let done = RcBlock::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });
            let _: () = msg_send![device, requestAccessForMediaType: AVMediaTypeAudio,
                completionHandler: &*done];
        } else {
            // Restricted, denied and unknown statuses fail closed.
            let _ = tx.send(status == 3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delayed_grant_opens_exactly_once() {
        let mut mic = Microphone::default();
        let mut reply = None;
        mic.begin(|tx| reply = Some(tx));
        for _ in 0..1000 {
            assert_eq!(mic.poll(), None);
            assert!(mic.waiting());
        }
        reply.unwrap().send(true).unwrap();
        assert_eq!(mic.poll(), Some(Decision::Allow));
        assert_eq!(mic.poll(), None);
        assert!(!mic.waiting());
    }

    #[test]
    fn cancelling_or_replacing_a_prompt_cannot_reactivate_capture() {
        let mut mic = Microphone::default();
        mic.begin(|tx| tx.send(true).unwrap());
        mic.cancel();
        assert_eq!(mic.poll(), None);
        let mut old = None;
        mic.begin(|tx| old = Some(tx));
        mic.begin(|tx| tx.send(false).unwrap());
        assert!(old.unwrap().send(true).is_err());
        assert_eq!(mic.poll(), Some(Decision::Deny));
        mic.begin(drop);
        assert_eq!(mic.poll(), Some(Decision::Deny));
    }

    #[test]
    fn retry_only_one_open_timeout_per_request() {
        use capta::ErrorKind::*;
        let mut mic = Microphone::default();
        mic.begin(|tx| tx.send(true).unwrap());
        assert!(!mic.retry_open(Stalled, false));
        assert_eq!(mic.poll(), Some(Decision::Allow));
        assert!(!mic.retry_open(PermissionDenied, false));
        assert!(!mic.retry_open(Disconnected, false));
        assert!(!mic.retry_open(Stalled, true));
        assert!(mic.retry_open(Stalled, false));
        assert!(!mic.retry_open(Stalled, false));
    }
}

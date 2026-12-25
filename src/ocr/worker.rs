use super::{Access, Config, Engine, Error, Language, OcrResult, image};
use crate::tools::Cancel;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

type Outcome = Result<OcrResult, Error>;

#[derive(Clone)]
pub struct Control {
    cancel: Cancel,
    epoch: Arc<AtomicU64>,
    generation: u64,
    deadline: Instant,
}

impl Control {
    pub fn check(&self) -> Result<(), Error> {
        if self.cancel.load(Ordering::Acquire)
            || self.epoch.load(Ordering::Acquire) != self.generation
        {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::TimedOut)
        } else {
            Ok(())
        }
    }
}

/// Dropping the ticket cancels the job. Keep the service alive until delivery.
#[must_use]
pub struct Job {
    id: u64,
    control: Control,
    result: Receiver<Outcome>,
}

impl Job {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn cancel(&self) {
        self.control.cancel.store(true, Ordering::Release);
    }

    /// Nonblocking. Discard this ticket on the first `Some`, including errors.
    pub fn try_take(&self) -> Option<Outcome> {
        self.receive(Duration::ZERO)
    }

    /// Blocking convenience for background consumers, never the UI loop.
    pub fn wait(self) -> Outcome {
        loop {
            // Observe stop even when a backend ignores cooperative cancellation.
            if let Some(result) = self.receive(Duration::from_millis(20)) {
                return result;
            }
        }
    }

    fn receive(&self, interval: Duration) -> Option<Outcome> {
        if let Err(e) = self.control.check() {
            return Some(Err(e));
        }
        let wait = self
            .control
            .deadline
            .saturating_duration_since(Instant::now())
            .min(interval);
        let received = self.result.recv_timeout(wait);
        // A stop invalidates buffered successes as well as pending work.
        if let Err(e) = self.control.check() {
            return Some(Err(e));
        }
        match received {
            Ok(outcome) => Some(outcome),
            Err(RecvTimeoutError::Disconnected) => Some(Err(Error::Closed)),
            Err(RecvTimeoutError::Timeout) => None,
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Request {
    id: u64,
    control: Control,
    config: Config,
    bytes: Box<[u8]>,
    reply: SyncSender<Outcome>,
}

impl Request {
    fn run(&self, engine: &mut impl Engine) -> Outcome {
        self.control.check()?;
        if let Language::Tag(tag) = &self.config.language
            && !engine.supports_language(tag)
        {
            return Err(Error::LanguageUnavailable);
        }
        let image = image::decode(&self.bytes)?;
        self.control.check()?;
        let regions = engine.recognize(&image, &self.config.language, &self.control)?;
        self.control.check()?;
        OcrResult::from_lines(self.id, &image, regions)
    }
}

/// Single resident recognizer, with space for two pending images.
pub struct Ocr {
    tx: SyncSender<Request>,
    next: AtomicU64,
    epoch: Arc<AtomicU64>,
}

impl Drop for Ocr {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Ocr {
    pub fn new(mut engine: impl Engine) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Request>(2);
        thread::Builder::new()
            .name("local-ocr".into())
            .spawn(move || {
                for request in rx {
                    let outcome = catch_unwind(AssertUnwindSafe(|| request.run(&mut engine)))
                        .unwrap_or(Err(Error::EngineFailed));
                    if request.control.check().is_ok() {
                        let _ = request.reply.send(outcome);
                    }
                }
            })?;
        Ok(Self {
            tx,
            next: AtomicU64::new(1),
            epoch: Arc::default(),
        })
    }

    /// Invalidate all existing tickets. A new request uses the new generation.
    pub fn stop(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Copy at most 8 MiB. Never wait for queue capacity or run OCR inline.
    /// Cancelled requests are skipped when dequeued; `Busy` is not a retry grant.
    pub fn submit(&self, access: Access, bytes: &[u8], config: Config) -> Result<Job, Error> {
        if access != Access::RequestedNonSensitive {
            return Err(Error::Denied);
        }
        config.validate()?;
        if bytes.is_empty() {
            return Err(Error::InvalidImage);
        }
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        let (reply, result) = mpsc::sync_channel(1);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let control = Control {
            cancel: Cancel::default(),
            epoch: self.epoch.clone(),
            generation: self.epoch.load(Ordering::Acquire),
            deadline: Instant::now() + config.timeout,
        };
        let request = Request {
            id,
            control: control.clone(),
            config,
            bytes: bytes.into(),
            reply,
        };
        self.tx.try_send(request).map_err(|e| match e {
            TrySendError::Full(_) => Error::Busy,
            TrySendError::Disconnected(_) => Error::Closed,
        })?;
        Ok(Job {
            id,
            control,
            result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{GrayImage, Region};

    fn test_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Grayscale);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0, 255]).unwrap();
        }
        bytes
    }

    struct PanicOnceEngine {
        calls: usize,
        panic_on_language: bool,
    }

    impl Engine for PanicOnceEngine {
        fn supports_language(&self, tag: &str) -> bool {
            if self.panic_on_language && tag == "fr-FR" {
                panic!("simulated language check panic");
            }
            tag == "en-US"
        }

        fn recognize(
            &mut self,
            _image: &GrayImage,
            _language: &Language,
            _control: &Control,
        ) -> Result<Vec<Region>, Error> {
            self.calls += 1;
            if self.calls == 1 {
                panic!("simulated recognizer panic");
            }
            Ok(vec![Region {
                text: format!("call {}", self.calls),
                confidence: Some(1.0),
                bounds: None,
            }])
        }
    }

    #[test]
    fn recognizer_panic_returns_engine_failed_and_keeps_worker_alive() {
        let ocr = Ocr::new(PanicOnceEngine {
            calls: 0,
            panic_on_language: false,
        })
        .unwrap();
        let png = test_png();

        let first = ocr
            .submit(Access::RequestedNonSensitive, &png, Config::default())
            .unwrap()
            .wait();
        assert_eq!(first.err(), Some(Error::EngineFailed));

        let second = ocr
            .submit(Access::RequestedNonSensitive, &png, Config::default())
            .unwrap()
            .wait()
            .expect("worker thread must survive prior engine panic");
        assert_eq!(second.text, "call 2");
    }

    #[test]
    fn language_check_panic_returns_engine_failed_and_keeps_worker_alive() {
        let ocr = Ocr::new(PanicOnceEngine {
            calls: 1,
            panic_on_language: true,
        })
        .unwrap();
        let png = test_png();

        let bad_lang = ocr
            .submit(
                Access::RequestedNonSensitive,
                &png,
                Config {
                    language: Language::Tag("fr-FR".into()),
                    ..Config::default()
                },
            )
            .unwrap()
            .wait();
        assert_eq!(bad_lang.err(), Some(Error::EngineFailed));

        let ok_lang = ocr
            .submit(
                Access::RequestedNonSensitive,
                &png,
                Config {
                    language: Language::Tag("en-US".into()),
                    ..Config::default()
                },
            )
            .unwrap()
            .wait()
            .expect("worker thread must survive supports_language panic");
        assert_eq!(ok_lang.text, "call 2");
    }
}

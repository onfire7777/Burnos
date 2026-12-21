//! All GGUF I/O and inference share a bounded, single-resident worker.
//! Selecting a weight is a dry run. Only the voice harness can commit it.
use super::*;
use crate::models::{Candidate, Library, Selection};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc::{self, Receiver, SyncSender},
};

enum Message {
    Prime(Sender<Result<()>>),
    Run(Box<Request>),
    Probe {
        candidate: Candidate,
        cancel: Cancel,
        report: Sender<Result<Selection>>,
    },
}
pub(crate) struct Dispatcher(SyncSender<Message>);

impl Dispatcher {
    pub(crate) fn prime(&self) -> Result<Receiver<Result<()>>> {
        let (tx, rx) = mpsc::channel();
        self.0
            .try_send(Message::Prime(tx))
            .map_err(|_| "Model queue busy")?;
        Ok(rx)
    }
    pub fn submit(&self, req: Request) {
        if let Err(e) = self.0.try_send(Message::Run(Box::new(req))) {
            let msg = match e {
                mpsc::TrySendError::Full(m) | mpsc::TrySendError::Disconnected(m) => m,
            };
            if let Message::Run(req) = msg {
                req.finish(Err("Model queue unavailable".into()), vec![]);
            }
        }
    }
    pub fn probe(
        &self,
        candidate: Candidate,
        cancel: Cancel,
    ) -> Result<Receiver<Result<Selection>>> {
        let (report, ticket) = mpsc::channel();
        self.0
            .try_send(Message::Probe {
                candidate,
                cancel,
                report,
            })
            .map_err(|_| "The model is busy. Try again in a moment.")?;
        Ok(ticket)
    }
    #[cfg(test)]
    pub(crate) fn dormant() -> (Self, impl Sized) {
        let (tx, rx) = mpsc::sync_channel(8);
        (Self(tx), rx)
    }
}

struct Worker {
    library: Library,
    resident: Option<(Selection, Brain)>,
}
impl Worker {
    fn loaded(&self, model: &Selection) -> bool {
        self.resident.as_ref().is_some_and(|(id, _)| id == model)
    }

    fn using<T>(
        &mut self,
        model: &Selection,
        size: Option<u64>,
        cancel: &Cancel,
        run: impl FnOnce(&Selection, &Brain) -> Result<T>,
    ) -> Result<T> {
        catch_unwind(AssertUnwindSafe(|| {
            if cancel.load(Ordering::Acquire) {return Err("Stopped".into())}
            if size.is_some() || !self.loaded(model) {
                let (selected,path)=self.library.resolve(model,size,cancel)
                    .map_err(|_|"That local model is missing or changed. Say show models or use the built-in model.")?;
                if !path.is_file() {
                    return Err("Local chat model missing. Voice controls and tools still work. Say show models.".into());
                }
                // Release the previous decoder before mapping another large
                // weight. A failed switch leaves the saved role unchanged.
                self.resident=None;
                let brain=Brain::load(&path).map_err(|_|"I couldn't load that model. Choose a compatible dense Qwen3 GGUF.")?;
                if cancel.load(Ordering::Acquire) {return Err("Stopped".into())}
                if size.is_some() {
                    // Exercise the decoder before acknowledging the change.
                    let prompt=brain.encode("Hello");
                    let id=*prompt.first().ok_or("Invalid tokenizer")?;
                    let mut cache=brain.model.config.new_kv_caches();
                    let logits=brain.model.forward_token(id,0,&mut cache);
                    if !logits.iter().any(|v|v.is_finite()) {
                        return Err("The model didn't return a prediction.".into())
                    }
                }
                if cancel.load(Ordering::Acquire) {return Err("Stopped".into())}
                self.resident=Some((selected,brain));
            }
            let (id,brain)=self.resident.as_ref().ok_or("Model unavailable")?;
            run(id,brain)
        })).unwrap_or_else(|_|{
            self.resident=None;
            Err("Local inference stopped unexpectedly. Say use the built-in model.".into())
        })
    }

    fn run(&mut self, req: Request) {
        if req.check().is_err() {
            return;
        }
        if !self.loaded(&req.model) {
            req.step("Loading local model")
        }
        let mut trace = Vec::new();
        let result = self.using(&req.model, None, &req.cancel, |_, brain| {
            work(brain, &req, &mut trace)
        });
        if req.check().is_err() {
            return;
        }
        match result {
            Ok(Outcome::Review(tool)) => {
                let _ = req.events.send(Event::Propose {
                    id: req.job.id,
                    run: req.job.run,
                    tool,
                    trace,
                });
            }
            Ok(Outcome::Reply(answer)) => req.finish(Ok(answer), trace),
            Err(e) => req.finish(Err(e), trace),
        }
    }
}

pub(crate) fn start(library: Library) -> Dispatcher {
    let (tx, rx) = mpsc::sync_channel(4);
    std::thread::spawn(move || {
        let mut worker = Worker {
            library,
            resident: None,
        };
        while let Ok(message) = rx.recv() {
            match message {
                Message::Run(req) => worker.run(*req),
                Message::Prime(report) => {
                    let result = if worker.resident.is_none() || worker.loaded(&Selection::BuiltIn)
                    {
                        worker.using(&Selection::BuiltIn, None, &Cancel::default(), |_, m| {
                            m.prime()
                        })
                    } else {
                        Err("Another model is active".into())
                    };
                    let _ = report.send(result);
                }
                Message::Probe {
                    candidate,
                    cancel,
                    report,
                } => {
                    let r =
                        worker.using(&candidate.model, Some(candidate.bytes), &cancel, |id, _| {
                            Ok(id.clone())
                        });
                    let _ = report.send(r);
                }
            }
        }
    });
    Dispatcher(tx)
}

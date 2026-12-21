//! All GGUF I/O and inference share a bounded, single-resident worker.
//! Selecting a weight is a dry run. Only the voice harness can commit it.
use super::*;
use crate::models::{Candidate, Library, Selection};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Condvar, Mutex,
        mpsc::{self, Receiver},
    },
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
// A turn has one reserved slot even if all four background slots are
// occupied. UI submissions never wait for inference, I/O or an empty queue.
#[derive(Default)]
struct Pending {
    turn: Option<Box<Request>>,
    jobs: VecDeque<Message>,
    closed: bool,
}

#[derive(Default)]
struct Inbox {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Inbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn offer(&self, message: Message) -> std::result::Result<(), Message> {
        let mut pending = self.lock();
        if pending.closed {
            return Err(message);
        }
        match message {
            Message::Run(req) if req.job.role == Role::Talk => {
                if pending.turn.as_ref().is_some_and(|old| old.check().is_ok()) {
                    return Err(Message::Run(req));
                }
                pending.turn = Some(req);
            }
            other => {
                pending.jobs.retain(|m| match m {
                    Message::Run(r) => r.check().is_ok(),
                    Message::Probe { cancel, .. } => !cancel.load(Ordering::Acquire),
                    Message::Prime(_) => true,
                });
                if pending.jobs.len() >= 4 {
                    return Err(other);
                }
                pending.jobs.push_back(other);
            }
        }
        self.ready.notify_one();
        Ok(())
    }
    fn next(&self) -> Option<Message> {
        let mut pending = self.lock();
        loop {
            if pending.closed {
                return None;
            }
            if let Some(turn) = pending.turn.take() {
                return Some(Message::Run(turn));
            }
            if let Some(job) = pending.jobs.pop_front() {
                return Some(job);
            }
            pending = self.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
    }

    // Yield at a token or prefill block boundary. Only a same-model voice
    // turn may borrow this decoder. Never run another agent recursively,
    // move model weights, or hold the queue lock across generation.
    fn speak(&self, model: &Selection, brain: &Brain) -> Result<()> {
        let turn = {
            let mut pending = self.lock();
            if pending.closed {
                return Err("Stopped".into());
            }
            pending.turn.take_if(|req| &req.model == model)
        };
        let Some(turn) = turn else { return Ok(()) };
        if turn.check().is_err() {
            return Ok(());
        }
        let mut trace = Vec::new();
        let answer = catch_unwind(AssertUnwindSafe(|| {
            work(brain, &turn, &mut trace, || Ok(()))
        }));
        match answer {
            Ok(result) => turn.resolve(result, trace),
            Err(panic) => {
                turn.finish(Err("Local chat stopped unexpectedly.".into()), trace);
                // Let the outer worker discard this decoder as well.
                std::panic::resume_unwind(panic)
            }
        }
        Ok(())
    }
}

pub(crate) struct Dispatcher(Arc<Inbox>);
impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.ready.notify_one();
    }
}

impl Dispatcher {
    pub(crate) fn prime(&self) -> Result<Receiver<Result<()>>> {
        let (tx, rx) = mpsc::channel();
        self.0
            .offer(Message::Prime(tx))
            .map_err(|_| "Model queue busy")?;
        Ok(rx)
    }
    pub fn submit(&self, req: Request) {
        if let Err(Message::Run(req)) = self.0.offer(Message::Run(Box::new(req))) {
            req.finish(Err("Model queue unavailable".into()), vec![]);
        }
    }
    pub fn probe(
        &self,
        candidate: Candidate,
        cancel: Cancel,
    ) -> Result<Receiver<Result<Selection>>> {
        let (report, ticket) = mpsc::channel();
        self.0
            .offer(Message::Probe {
                candidate,
                cancel,
                report,
            })
            .map_err(|_| "The model is busy. Try again in a moment.")?;
        Ok(ticket)
    }
    #[cfg(test)]
    pub(crate) fn dormant() -> Self {
        Self(Arc::default())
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

    fn run(&mut self, req: Request, inbox: &Inbox) {
        if req.check().is_err() {
            return;
        }
        if !self.loaded(&req.model) {
            req.step("Loading local model")
        }
        let mut trace = Vec::new();
        let result = self.using(&req.model, None, &req.cancel, |id, brain| {
            work(brain, &req, &mut trace, || inbox.speak(id, brain))
        });
        req.resolve(result, trace);
    }
}

pub(crate) fn start(library: Library) -> Dispatcher {
    let inbox = Arc::new(Inbox::default());
    let dispatcher = Dispatcher(inbox.clone());
    std::thread::spawn(move || {
        let mut worker = Worker {
            library,
            resident: None,
        };
        while let Some(message) = inbox.next() {
            match message {
                Message::Run(req) => worker.run(*req, &inbox),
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
    dispatcher
}

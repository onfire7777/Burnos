//! Foreground-bound Windows UI Automation. The COM apartment and live elements
//! stay on one worker, created only for the first explicit desktop request.
#[cfg(test)]
mod fixture;
mod policy;
mod session;
mod win32;

use crate::{
    Result,
    desktop::{Backend, Proposal, Target},
};
pub(super) use policy::{CAPTION, Ticket};
use session::Session;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

type Job = Box<dyn FnOnce(&mut Session) + Send>;

struct Busy(Arc<AtomicBool>);
impl Drop for Busy {
    fn drop(&mut self) {
        // Also releases the reservation when COM initialization fails or an
        // abandoned request is dropped without ever running its closure.
        self.0.store(false, Ordering::Release);
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances one successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() }
    }
}

fn worker() -> Result<SyncSender<Job>> {
    let (send, receive) = mpsc::sync_channel::<Job>(1);
    thread::Builder::new()
        .name("BurnOS UI Automation".into())
        .spawn(move || {
            // SAFETY: fresh thread, no window or other COM apartment. All UIA
            // interfaces are dropped before the apartment guard, including on panic.
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            let _apartment = Apartment;
            let Ok(mut session) = Session::new() else {
                return;
            };
            for job in receive {
                job(&mut session);
            }
        })?;
    Ok(send)
}

#[derive(Default)]
pub struct Native {
    worker: Option<SyncSender<Job>>,
    busy: Arc<AtomicBool>,
}

impl Native {
    const BUDGET: Duration = Duration::from_millis(1800);

    fn call<R: Send + 'static>(
        &mut self,
        operation: impl FnOnce(&mut Session, &Ticket) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        self.call_with_ticket(Ticket::new(Self::BUDGET), operation)
    }

    fn call_with_ticket<R: Send + 'static>(
        &mut self,
        ticket: Ticket,
        operation: impl FnOnce(&mut Session, &Ticket) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        if self.worker.is_none() {
            self.worker = Some(worker()?);
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err("The previous window is still responding. Please wait.".into());
        }
        let (reply, result) = mpsc::sync_channel(1);
        let request = ticket.limited(Self::BUDGET);
        let busy = Busy(self.busy.clone());
        let job: Job = Box::new(move |session| {
            let outcome = if request.pending() {
                operation(session, &request)
            } else {
                Err("Desktop request expired.".into())
            };
            if outcome.is_err() {
                session.clear();
            }
            drop(busy);
            let outcome = outcome.map_err(|error| {
                // A provider can supply arbitrary error text. Keep window data
                // out of spoken errors and logs, even on a failed privacy check.
                if let Some(provider) = error.downcast_ref::<windows::core::Error>() {
                    format!(
                        "Windows could not verify this control ({:?}).",
                        provider.code()
                    )
                    .into()
                } else {
                    error
                }
            });
            let _ = reply.send(outcome);
        });
        let unavailable =
            "Windows UI Automation is unavailable. Check the target app before retrying.";
        if self.worker.as_ref().unwrap().try_send(job).is_err() {
            self.worker = None;
            return Err(unavailable.into());
        }
        match result.recv_timeout(Self::BUDGET) {
            Ok(value) => value,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.worker = None;
                Err(unavailable.into())
            }
            Err(mpsc::RecvTimeoutError::Timeout) if ticket.cancel() => {
                Err("The app took too long to respond. No input sent.".into())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err("The app did not confirm the action in time. Check before retrying.".into())
            }
        }
    }
}

impl Backend for Native {
    fn calculator(
        &mut self,
        step: &crate::desktop::calculator::Step,
    ) -> Result<crate::desktop::calculator::Progress> {
        let step = step.clone();
        self.call(move |session, ticket| session.calculator(ticket, &step))
    }
    fn browser(&self, pid: i32) -> bool {
        win32::browser(pid)
    }
    fn focus(&mut self) -> Result<Target> {
        self.call(Session::focus)
    }
    fn selected_text(&mut self, target: &Target) -> Result<String> {
        let target = target.clone();
        self.call(move |session, ticket| session.selected_text(ticket, &target))
    }
    fn refresh(&mut self, target: &Target) -> Result<Vec<String>> {
        let target = target.clone();
        self.call(move |session, ticket| session.refresh(ticket, &target))
    }
    fn fields(&mut self, target: &Target) -> Result<Vec<String>> {
        let target = target.clone();
        self.call(move |session, ticket| session.fields(ticket, &target))
    }
    fn labels(&mut self, target: &Target) -> Result<Vec<String>> {
        let target = target.clone();
        self.call(move |session, ticket| session.labels(ticket, &target))
    }
    fn window_bounds(&mut self, t: &Target) -> Result<crate::desktop::Bounds> {
        let t = t.clone();
        self.call(move |session, ticket| session.window_bounds(&t, ticket))
    }
    fn pin_point(&mut self, t: &Target, p: crate::desktop::Point) -> Result<()> {
        let t = t.clone();
        self.call(move |session, ticket| session.pin_point(&t, p, ticket))
    }
    fn locations(
        &mut self,
        target: &Target,
        indexes: &[usize],
    ) -> Result<Vec<Option<crate::desktop::Bounds>>> {
        let target = target.clone();
        let indexes = indexes.to_vec();
        self.call(move |session, ticket| session.locations(ticket, &target, &indexes))
    }
    fn focus_for_entry(&mut self, proposal: &Proposal) -> Result<Target> {
        let proposal = proposal.clone();
        self.call(move |session, ticket| session.begin_entry(ticket, &proposal))?;
        // Fresh ticket for the verification. The focus ticket admits just
        // one side effect and can't authorize the subsequent insertion.
        self.call(move |session, ticket| session.entry_target(ticket))
    }
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        let proposal = proposal.clone();
        self.call(move |session, ticket| session.dispatch(ticket, &proposal))
    }
    fn press_key_chord(
        &mut self,
        chord: &crate::desktop::deep_use::KeyChord,
    ) -> std::result::Result<(), String> {
        let chord = chord.clone();
        self.call(move |session, ticket| session.press_key_chord(ticket, &chord))
            .map_err(|e| e.to_string())
    }
}

//! A text of an interactive transaction, checked once every request of the transaction received
//! before it has let go: its check then finds the transaction as those left it. Until then the
//! text counts against the admission bounds and holds no worker.

use std::sync::Arc;
use std::task::Waker;

use adtb_lang::types::Ty;

use crate::api::entered::{Enters, Handle, RETRY};
use crate::exec::{Entry, Priority, Resumable, Step, Stopped, Val};
use crate::runtime::{FatalIo, Runtime};

use super::super::admitted::{CALL_BYTES, Queued};
use super::super::{Closes, Entered, Error, micros};
use super::activity::Facts;
use super::call::{Call, Submission};
use super::gate::{AdmittedAs, unchecked_args};
use super::result::Completion;
use super::session::{RoleSession, text_hash};
use super::tables::{CallOrigin, CallRow};
use super::task::{Ending, Shared, Task, TaskOptions, launch, stop, wake_ended};
use super::transaction::Claim;

/// A parameter of a text.
pub(super) struct NamedParam {
    pub(super) name: String,
    pub(super) ty: Ty,
    pub(super) value: Val,
}

/// A text waiting for its turn on its transaction, then the call it checks as.
struct Unchecked<R: Runtime> {
    session: RoleSession<R>,
    close: Closes,
    shared: Arc<Shared<R>>,
    text: String,
    params: Vec<NamedParam>,
    opts: TaskOptions,
    /// The principal the text runs for.
    caller: Val,
    entry: Entry,
    facts: Arc<Facts>,
    /// `None` once the call holds it or the text has ended.
    claim: Option<Claim<R>>,
    /// Set once the text's audit row is written, or its refusal writes none.
    recorded: bool,
    stopping: Option<Error>,
    checked: Option<Box<Call<R>>>,
}

/// Submit `text` with `params` as a call of the transaction `claim` holds a place on, checked
/// once its turn comes. A refusal of the check is the call's reply.
///
/// Errors:
/// - `Denied` for a role that may send no text.
/// - What the admission queue refuses it with.
pub(super) fn submit<R: Runtime>(
    handle: &Handle<R>,
    session: &RoleSession<R>,
    claim: Claim<R>,
    text: &str,
    params: &[(&str, Ty, Val)],
    opts: TaskOptions,
) -> Result<Task<R>, Error> {
    let assertion = opts.call.assert.as_ref();
    let caller = (session.authority()).admit_caller(session, &text_hash(text), assertion)?;
    let held: usize = params.iter().map(|(n, _, v)| n.len() + v.size()).sum();
    let queued = Queued::new(
        session.live.caller(),
        Priority::AdHoc,
        opts.call.priority,
        opts.call.deadline,
        CALL_BYTES + text.len() + held,
    );
    let (entry, clock, close) = {
        let e = handle.enter();
        (queued.entry(&e.rt), e.clock(), e.close.clone())
    };
    let deadline = opts.call.deadline.map(micros);
    let facts = Facts::new(session.live.clone(), None, clock, entry.priority, deadline);
    let facts = Arc::new(facts);
    let place = claim.place().clone();
    launch(
        handle,
        entry,
        Some(place),
        Some(facts.clone()),
        opts,
        |shared, opts| {
            Box::new(Unchecked {
                session: session.clone(),
                close,
                shared,
                text: text.to_owned(),
                params: (params.iter())
                    .map(|(n, t, v)| NamedParam {
                        name: (*n).to_owned(),
                        ty: t.clone(),
                        value: v.clone(),
                    })
                    .collect(),
                opts,
                caller,
                entry,
                facts,
                claim: Some(claim),
                recorded: false,
                stopping: None,
                checked: None,
            })
        },
    )
}

impl<R: Runtime> Unchecked<R> {
    /// Check the text once its turn comes. Returns the call to run, or `None` with `waker`
    /// registered until then. A transaction that has ended refuses the text before its check.
    fn check(
        &mut self,
        handle: &Handle<R>,
        e: &Entered<'_, R>,
        waker: &Waker,
    ) -> Result<Option<Box<Call<R>>>, Error> {
        let claim = (self.claim.as_ref()).expect("a text not yet checked holds its claim");
        let Some(turn) = claim.turn(waker) else {
            return Ok(None);
        };
        self.shared.requested()?;
        self.opts.call.stops().check(&e.rt)?;
        drop(claim.open().take(e)?);
        let temps = turn.temps();
        let params: Vec<(&str, Ty, Val)> = (self.params.iter())
            .map(
                |NamedParam {
                     name: n,
                     ty: t,
                     value: v,
                 }| (n.as_str(), t.clone(), v.clone()),
            )
            .collect();
        let judged = self.session.admit_text(
            handle,
            &self.text,
            temps.as_ref(),
            false,
            &params,
            &self.opts,
        );
        self.recorded = judged.is_err();
        let AdmittedAs {
            admitted,
            work,
            call: mut role_call,
            entered: _open,
        } = judged?;
        claim.open().admits(admitted.prepared())?;
        role_call.readmission = None;
        let admitted = admitted.queued_since(self.entry.start);
        self.facts.checked(admitted.prepared().fingerprint().1);
        Ok(Some(Box::new(Call::new(
            handle,
            self.shared.clone(),
            Submission {
                admitted,
                work,
                role_call: Some(role_call),
            },
            Some(self.facts.clone()),
            self.opts.clone(),
            self.claim.take(),
            None,
        ))))
    }
}

impl<R: Runtime> Ending<R> for Unchecked<R> {
    fn engine(&self) -> Option<Handle<R>> {
        self.session.engine.upgrade()
    }

    fn close(&self) -> &Closes {
        &self.close
    }

    fn shared(&self) -> &Arc<Shared<R>> {
        &self.shared
    }

    fn stopping(&mut self) -> Option<Error> {
        self.stopping.take()
    }

    fn unrecorded(&self) -> bool {
        !self.recorded
    }

    fn audited(&mut self, e: &Entered<'_, R>, err: Error) -> Error {
        if std::mem::replace(&mut self.recorded, true) {
            return err;
        }
        let shown = self.shared.requested().err().unwrap_or(err);
        let row = CallRow {
            role: &self.session.name,
            caller: &self.caller,
            origin: &CallOrigin::AdHoc(text_hash(&self.text)),
            args: &unchecked_args(e.schema(), &self.text, &self.params),
            failed: Some(&shown),
        };
        e.audit_call(&row, None).err().unwrap_or(shown)
    }

    fn give_back(&mut self, err: Error) {
        self.stopping = Some(err);
        self.claim = None;
    }

    fn fail(&mut self, err: Error) {
        self.claim = None;
        self.shared.defer(|s| {
            s.settle(Completion::Failed(err));
            ((), s.wakers())
        });
    }
}

impl<R: Runtime> Resumable for Unchecked<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        if self.checked.is_none() {
            let done = match self.engine() {
                Some(handle) => match handle.step() {
                    Ok(Some(e)) => match self.stopping.take() {
                        Some(err) => Err(err),
                        None => self.check(&handle, &e, waker),
                    }
                    .map_err(|err| self.audited(&e, err)),
                    Ok(None) => return Step::WaitUntil(self.shared.rt.now() + RETRY),
                    Err(err) => Err(err),
                },
                None => Err(Error::closed()),
            };
            match done {
                Ok(None) => return Step::Wait,
                Ok(checked) => {
                    self.checked = checked;
                    self.text = String::new();
                    self.params = Vec::new();
                }
                Err(err) => {
                    self.fail(err);
                    self.shared.notify();
                    return Step::Done;
                }
            }
        }
        let call = self.checked.as_mut().expect("the text was checked above");
        call.run(waker)
    }

    fn stop(mut self: Box<Self>, why: Stopped) {
        match self.checked.take() {
            Some(call) => call.stop(why),
            None => stop(self, why),
        }
    }

    fn fatal(mut self: Box<Self>, failure: FatalIo) {
        match self.checked.take() {
            Some(call) => call.fatal(failure),
            None => wake_ended(&mut *self, Error::stopped(&failure)),
        }
    }
}

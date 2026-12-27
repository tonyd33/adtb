//! A text of an interactive transaction, checked once every request of the transaction received
//! before it has let go: its check then finds the transaction as those left it. Until then the
//! text counts against the admission bounds and holds no worker.

use std::sync::Arc;
use std::task::Waker;

use adtb_lang::types::Ty;

use crate::api::entered::Handle;
use crate::exec::{Entry, Priority, Step, Val};
use crate::runtime::Runtime;

use super::super::admitted::{CALL_BYTES, Queued};
use super::super::{Entered, Error, micros};
use super::activity::Facts;
use super::call::{Call, Submission};
use super::ending::{CallRow, Doing, Owed, Serving, unjudged};
use super::gate::{AdmittedAs, Coming, unchecked_args};
use super::session::{RoleSession, text_hash};
use super::tables::CallOrigin;
use super::task::{Task, TaskOptions, launch};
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
    /// `None` once the call holds it.
    owed: Option<Owed<R>>,
    text: String,
    params: Vec<NamedParam>,
    opts: TaskOptions,
    entry: Entry,
    facts: Arc<Facts>,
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
    let mut row = CallRow::new(session, CallOrigin::AdHoc(text_hash(text)))?;
    let admitted = (session.authority()).admit_caller(session, &mut row, opts.call.assert.as_ref());
    admitted.map_err(|err| row.refuse(handle, err.into()))?;
    let held: usize = params.iter().map(|(n, _, v)| n.len() + v.size()).sum();
    let queued = Queued::new(
        session.live.caller(),
        Priority::AdHoc,
        opts.call.priority,
        opts.call.deadline,
        CALL_BYTES + text.len() + held,
    );
    let (entry, clock) = {
        let e = handle.enter();
        (queued.entry(&e.rt), e.clock())
    };
    let deadline = opts.call.deadline.map(micros);
    let facts = Facts::new(session.live.clone(), None, clock, entry.priority, deadline);
    let facts = Arc::new(facts);
    let place = claim.place().clone();
    launch(
        handle,
        entry,
        Some(place),
        facts.clone(),
        opts,
        |shared, opts| {
            Serving(Unchecked {
                session: session.clone(),
                owed: Some(Owed::new(handle, shared, Some(row), None, Some(claim))),
                text: text.to_owned(),
                params: (params.iter())
                    .map(|(n, t, v)| NamedParam {
                        name: (*n).to_owned(),
                        ty: t.clone(),
                        value: v.clone(),
                    })
                    .collect(),
                opts,
                entry,
                facts,
                checked: None,
            })
        },
    )
}

impl<R: Runtime> Unchecked<R> {
    /// Check the text once its turn comes. Returns the call to run, or `None` with `waker`
    /// registered until then. A transaction that has ended refuses the text before its check.
    fn check(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Option<Box<Call<R>>>, Error> {
        let handle = &self.session.engine.upgrade().ok_or_else(Error::closed)?;
        let owed = (self.owed.as_mut()).expect("a text not yet checked owes its answer");
        let claim = (owed.claim.as_ref()).expect("a text not yet checked holds its claim");
        let Some(turn) = claim.turn(waker) else {
            return Ok(None);
        };
        owed.shared.passes(|s| s.checking = true)?;
        self.opts.call.stops().check(&e.rt)?;
        drop(owed.lent(e)?);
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
        let AdmittedAs {
            admitted,
            work,
            readmission: _,
            entered: _open,
        } = owed
            .judged(|row| {
                let (session, text, opts) = (&self.session, &self.text, &self.opts);
                let coming = Coming {
                    temps: temps.as_ref(),
                    own: false,
                    args: None,
                };
                session.admit_text(handle, text, coming, &params, opts, row)
            })
            .expect("a text owes its row")
            .map_err(|refused| unjudged(e, refused.error))?;
        let claim = (owed.claim.as_ref()).expect("a text not yet checked holds its claim");
        claim.open().admits(admitted.prepared())?;
        let admitted = admitted.queued_since(self.entry.start);
        self.facts.checked(admitted.prepared().fingerprint().1);
        let owed = self.owed.take().expect("a text is checked once");
        Ok(Some(Box::new(Call::new(
            handle,
            owed,
            Submission { admitted, work },
            None,
            Some(self.facts.clone()),
            self.opts.clone(),
            None,
        ))))
    }
}

impl<R: Runtime> Doing for Unchecked<R> {
    type R = R;

    fn owed(&mut self) -> &mut Owed<R> {
        match &mut self.checked {
            Some(call) => call.owed(),
            None => (self.owed.as_mut()).expect("a text not yet checked owes its answer"),
        }
    }

    fn step(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Step, Error> {
        if self.checked.is_none() {
            self.checked = self.check(e, waker)?;
            if self.checked.is_none() {
                return Ok(Step::Wait);
            }
            self.owed().shared.passes(|s| s.checking = false)?;
            self.text = String::new();
            self.params = Vec::new();
        }
        let call = self.checked.as_mut().expect("the text was checked above");
        call.step(e, waker)
    }

    fn begins(&self) -> bool {
        self.checked.as_ref().is_some_and(|call| call.begins())
    }

    fn release(&mut self) -> Option<Error> {
        self.checked.as_mut()?.release()
    }

    fn shown(&mut self, e: &Entered<'_, R>, err: Error) -> Error {
        if let Some(call) = &mut self.checked {
            return call.shown(e, err);
        }
        let given = (self.params.iter())
            .map(|p| (p.name.as_str(), &p.ty, &p.value))
            .collect();
        let args = || unchecked_args(e.schema(), &self.text, given);
        if let Some(owed) = &mut self.owed {
            owed.judged(|row| {
                row.args.get_or_insert_with(args);
            });
        }
        err
    }
}

//! Steps through a session of a role: ad hoc text sent as a task, calls through a binding,
//! grants and revokes, and the host functions of an open.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::batch::{Batch, BatchBuilder, Schema, Type};
use adtb::key::Scalar;
use adtb::runtime::{ThreadId, Threads};
use adtb::{
    CallOptions, Called, Completion, Database, Determinism, DynRows, Error, Format, InTxn,
    Observation, OpenOptions, Pins, Registered, RequestId, RoleBinding, Task, TaskOptions, Value,
};
use adtb_lang::textual::Form;
use adtb_lang::types::Ty;
use adtb_sim::SimRuntime;
use adtb_testkit::common::sleep;

use crate::parity::{self, Completion as Done, Item, Outcome, Pos};

use super::plan;
use super::session::{Answer, Differs, arguments, call_rows, compare, refused, rejected};
use super::txn::{Txns, asserted, call_options, named, pending};
use super::{Head, Step};

/// The schema owner's role, which a `grant`, `revoke` or `register` step with no `as` prefix
/// acts as.
pub(super) const OWNER: &str = "owner";

/// A handle a `call` with no ordinal kept: the registered handle of the schema owner, or a
/// binding of a role.
pub(super) enum Handle {
    Owner(Registered<SimRuntime>),
    Role(RoleBinding<SimRuntime>),
}

/// The handles kept, by the step's role and the name bound.
pub(super) type Handles = BTreeMap<(Option<String>, String), Handle>;

/// Returns how the call of `step` ended, the arguments the queries of its body evaluate to. With
/// no ordinal, bind the name and keep the handle; else call through the handle kept for the name
/// when there is one. A step with a role binds through a session of it.
pub(super) fn called(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    handles: &mut Handles,
    txns: &mut Txns<'_>,
    step: &Step,
) -> Result<Answer, Differs> {
    let Head::Call {
        name,
        ordinal,
        committed,
        ..
    } = &step.head
    else {
        unreachable!("only a call step calls")
    };
    let args = arguments(db, step)?;
    let authority = db.role_authority();
    let bind = || match &step.role {
        None => db.registered(name).map(Handle::Owner),
        Some(role) => authority
            .session(role)
            .and_then(|s| authority.bind(&s, name, &Pins::default()))
            .map(Handle::Role),
    };
    let key = (step.role.clone(), name.clone());
    let Some(ordinal) = *ordinal else {
        let bound = bind();
        parity::note("Hello", || match &bound {
            Ok(_) => Outcome::Bound,
            Err(e) => parity::unbound(e),
        });
        return Ok(match bound {
            Ok(handle) => {
                handles.insert(key, handle);
                Answer::Bound
            }
            Err(e) => Answer::Refused(refused(&e)),
        });
    };
    let fresh;
    let handle = match handles.get(&key) {
        Some(kept) => kept,
        None => match bind() {
            Ok(handle) => {
                fresh = handle;
                &fresh
            }
            Err(e) => {
                parity::note("Call", || parity::unbound(&e));
                return Ok(Answer::Refused(refused(&e)));
            }
        },
    };
    let opts = asserting(db, step)?;
    let got = match (handle, named(txns, step)?) {
        (Handle::Owner(reg), Some(t)) => {
            let got = t.call(reg, ordinal, &args, &call_options(step));
            parity::note("Call", || in_txn(reg, ordinal, &got));
            got.and_then(pending)
                .map(|(committed, r)| (committed, vec![r]))
        }
        (Handle::Role(_), Some(_)) => unreachable!("a role calls in no transaction"),
        (Handle::Owner(reg), None) => {
            let got = reg.call(ordinal, &args, &opts.call);
            parity::note("Call", || owned(reg, ordinal, &got));
            got.and_then(|c| match c {
                Called::Rows(rows) => typed(rows.value).map(|r| (false, vec![r])),
                Called::Committed(c) => typed(c.value).map(|r| (true, vec![r])),
            })
        }
        (Handle::Role(binding), None) => match binding.submit(ordinal, args, opts) {
            Err(e) => {
                parity::note("Call", || parity::failed(&e));
                Err(e)
            }
            Ok(task) => match drain(rt, &task, "Call", false) {
                Err(e) => return Ok(Answer::Failed(refused(&e))),
                Ok((results, c)) => Ok((matches!(c, Completion::Committed { .. }), results)),
            },
        },
    };
    match got {
        Err(e) => Ok(Answer::Refused(refused(&e))),
        Ok((false, _)) if *committed => Err(Differs::at(step, "the call commits nothing")),
        Ok((true, _)) if !*committed => Err(Differs::at(step, "the call commits")),
        Ok((_, mut results)) => match (results.pop(), results.is_empty()) {
            (
                Some(Typed {
                    form,
                    ordered,
                    rows,
                    ..
                }),
                true,
            ) => Ok(Answer::Rows(form, ordered, rows)),
            _ => Err(Differs::at(step, "the call has other than one result")),
        },
    }
}

/// Returns the outcome of a call of `ordinal` of `reg` in a transaction, which states no
/// completion.
fn in_txn(reg: &Registered<SimRuntime>, ordinal: u32, got: &Result<InTxn, Error>) -> Outcome {
    let rows = match got {
        Err(e) => return parity::failed(e),
        Ok(InTxn::Rows(r)) => &r.value,
        Ok(InTxn::Pending(r)) => r,
    };
    match parity::call_item(reg, ordinal, rows) {
        Err(e) => parity::failed(&e),
        Ok(item) => Outcome::Done {
            items: vec![item],
            completion: None,
            attempts: None,
        },
    }
}

/// Returns the outcome of a call of `ordinal` of `reg` as a transaction of its own.
fn owned(reg: &Registered<SimRuntime>, ordinal: u32, got: &Result<Called, Error>) -> Outcome {
    let (rows, completion, attempts) = match got {
        Err(e) => return parity::failed(e),
        Ok(Called::Rows(r)) => {
            let s = r.snapshot;
            (
                &r.value,
                Done::Read(Pos {
                    epoch: s.epoch,
                    lsn: s.lsn,
                    history: s.history,
                }),
                None,
            )
        }
        Ok(Called::Committed(c)) => {
            let p = c.position;
            let done = Done::Commit(Pos {
                epoch: p.epoch,
                lsn: p.lsn,
                history: p.history,
            });
            (&c.value, done, Some(u64::from(c.attempts)))
        }
    };
    match parity::call_item(reg, ordinal, rows) {
        Err(e) => parity::failed(&e),
        Ok(item) => Outcome::Done {
            items: vec![item],
            completion: Some(completion),
            attempts,
        },
    }
}

struct Unpark {
    rt: SimRuntime,
    thread: ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

/// Returns a waker that unparks the current thread.
pub(super) fn waker(rt: &SimRuntime) -> Waker {
    Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }))
}

fn asserting(db: &Database<SimRuntime>, step: &Step) -> Result<TaskOptions, Differs> {
    Ok(TaskOptions {
        call: CallOptions {
            assert: asserted(db, step)?,
            ..CallOptions::default()
        },
        format: Format::Rows,
        request: requested(step)?,
    })
}

/// Returns the request id of the number a `request` prefix states, of the client every script
/// and the connections of its wire run are.
pub(super) fn requested(step: &Step) -> Result<Option<RequestId>, Differs> {
    (step.request)
        .map(|n| RequestId::new(parity::CLIENT, n))
        .transpose()
        .map_err(|e| Differs::at(step, format!("the request id is refused: {}", refused(&e))))
}

/// One result of a call.
pub(super) struct Typed {
    /// The type of its elements.
    pub(super) ty: Ty,
    pub(super) form: Form,
    /// Whether they come in the order of an `order by`.
    pub(super) ordered: bool,
    pub(super) rows: Vec<Value>,
}

/// Each result of a call, in order.
pub(super) type Results = Vec<Typed>;

/// Returns the type of the elements, form, order and elements of `rows`.
pub(super) fn typed(rows: DynRows) -> Result<Typed, Error> {
    let (ty, form, ordered) = (rows.ty().clone(), rows.form().clone(), rows.ordered());
    Ok(Typed {
        ty,
        form,
        ordered,
        rows: rows.collect::<Result<_, _>>()?,
    })
}

/// Where a task's observations stopped.
pub(super) enum Stop {
    Batch,
    End,
    Done(Completion),
}

/// Take the observations of `task` into `results`, parking while none is ready, up to its end,
/// its completion or, when `at_batch`, its next batch.
pub(super) fn taken(
    rt: &SimRuntime,
    task: &Task<SimRuntime>,
    results: &mut Results,
    at_batch: bool,
) -> Stop {
    let waker = waker(rt);
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(l) => {
                results.push(Typed {
                    ty: l.ty().clone(),
                    form: l.form().clone(),
                    ordered: l.ordered(),
                    rows: Vec::new(),
                });
            }
            Observation::Batch(b) => {
                let rows = b.rows().expect("a task submitted for rows has rows");
                let result = results.last_mut().expect("a layout precedes each batch");
                result.rows.extend(rows.iter().cloned());
                if at_batch {
                    return Stop::Batch;
                }
            }
            Observation::End => return Stop::End,
            Observation::Done(c) => return Stop::Done(c),
        }
    }
}

/// Returns each result of `task` and how it completed, or its failure, noting its outcome as
/// that of operation `op`, with each result's ResultType when `text`.
fn drain(
    rt: &SimRuntime,
    task: &Task<SimRuntime>,
    op: &'static str,
    text: bool,
) -> Result<(Results, Completion), Error> {
    task.supply(usize::MAX);
    let noting = parity::noting();
    let waker = waker(rt);
    let mut results: Results = Vec::new();
    let mut items: Vec<Item> = Vec::new();
    let mut unread = None;
    let mut layout = None;
    let done = loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(l) => {
                results.push(Typed {
                    ty: l.ty().clone(),
                    form: l.form().clone(),
                    ordered: l.ordered(),
                    rows: Vec::new(),
                });
                if noting {
                    items.push(parity::laid(&l, text));
                }
                layout = Some(l);
            }
            Observation::Batch(b) => {
                let rows = b.rows().expect("a task submitted for rows has rows");
                let result = results.last_mut().expect("a layout precedes each batch");
                result.rows.extend(rows.iter().cloned());
                let (Some(l), Some(item)) = (layout.as_ref(), items.last_mut()) else {
                    continue;
                };
                match l.rows(&b) {
                    Ok(encoded) => item.rows.extend(encoded),
                    Err(e) => unread = Some(e),
                }
            }
            Observation::End => task.drained(),
            Observation::Done(c) => break c,
        }
    };
    parity::note(op, || match &unread {
        Some(e) => parity::failed(e),
        None => parity::drained(items, &done),
    });
    match done {
        Completion::Failed(e) => Err(e),
        c => Ok((results, c)),
    }
}

/// How ad hoc text sent as one call ended.
pub(super) enum Sent {
    /// Refused at the submit, the session's included, or by the call in process.
    Refused(Error),
    /// Admitted, and failed when it completed.
    Failed(Error),
    Done(Results),
}

/// Returns how `text` sent as one ad hoc call of a session of `role` ended.
pub(super) fn sent(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    step: &Step,
) -> Result<Sent, Differs> {
    let role = step.role.as_deref().expect("a step sent as a role");
    let opts = asserting(db, step)?;
    let submitted = db
        .role_authority()
        .session(role)
        .and_then(|s| s.submit_text(&step.body, &[], opts));
    if let Err(e) = &submitted {
        parity::note("CallText", || parity::failed(e));
    }
    Ok(match submitted {
        Err(e) => Sent::Refused(e),
        Ok(task) => match drain(rt, &task, "CallText", true) {
            Err(e) => Sent::Failed(e),
            Ok((results, _)) => Sent::Done(results),
        },
    })
}

/// The runtime of the process a script runs, once one runs.
pub(super) type Running = Arc<Mutex<Option<SimRuntime>>>;

/// Supply host function `name`, deterministic, answering its own name as text for each row: of
/// version `V` when `name` is written `NAME@V`, else `1.0`. When `name` is written
/// `NAME:sleeps`, supply instead `NAME` of version `1.0`, volatile, which waits in `running` the
/// milliseconds its one `I64` argument states for each row before it answers.
pub(super) fn host(options: &mut OpenOptions, name: &str, running: &Running) {
    let (name, sleeps) = match name.strip_suffix(":sleeps") {
        Some(name) => (name, Some(running.clone())),
        None => (name, None),
    };
    let (name, version) = name.split_once('@').unwrap_or((name, "1.0"));
    let reply = name.to_owned();
    let det = if sleeps.is_some() {
        Determinism::Volatile
    } else {
        Determinism::Deterministic
    };
    let answer = move |b: &Batch| {
        let mut out = BatchBuilder::new(Schema::new(vec![Type::Scalar(Scalar::Text)]));
        for i in 0..b.len() {
            if let Some(running) = &sleeps {
                let adtb::key::Value::I64(ms) = b.value(0, i) else {
                    panic!("a sleeping host function takes one I64");
                };
                let rt = running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let rt = rt.expect("a host function runs in a process");
                sleep(&rt, Duration::from_millis(ms.unsigned_abs()));
            }
            out.push_row(&[adtb::key::Value::Text(reply.clone())])?;
        }
        Ok(out.finish())
    };
    options.host_fns.register(name, version, det, answer);
}

/// Give or revoke each statement of the step's body in order as its role, the last refusal
/// compared with `want`.
pub(super) fn grant(
    db: &Database<SimRuntime>,
    step: &Step,
    revoke: bool,
    want: Option<&str>,
) -> Result<(), Differs> {
    let authority = db.role_authority();
    let role = step.role.as_deref().unwrap_or(OWNER);
    let lines: Vec<&str> = step.body.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let done = authority.session(role).and_then(|s| match revoke {
            true => authority.revoke(&s, line),
            false => authority.grant(&s, line),
        });
        match done {
            Err(e) if i + 1 == lines.len() => {
                return compare(step, want, Err(refused(&e)));
            }
            Err(e) => {
                let shown = format!("`{line}` is refused: {}", refused(&e));
                return Err(Differs::at(step, shown));
            }
            Ok(()) => {}
        }
    }
    compare(step, want, Ok(Vec::new()))
}

/// Compare how the body of a `run`, `query`, `error` or `failed` step sent as one call ended.
pub(super) fn sent_step(step: &Step, got: Sent) -> Result<(), Differs> {
    match (&step.head, got) {
        (
            Head::Error(reason)
            | Head::Adhoc(reason)
            | Head::Fatal(reason)
            | Head::Retry(reason)
            | Head::Failed(reason),
            got,
        ) => {
            let want = match &step.head {
                Head::Fatal(_) => format!("Fatal {{ reason: {reason} }}"),
                Head::Retry(_) => format!("Retry {{ reason: {reason} }}"),
                _ => rejected(reason),
            };
            let completes = matches!(step.head, Head::Failed(_));
            let (failed, e) = match got {
                Sent::Refused(e) => (false, e),
                Sent::Failed(e) => (true, e),
                Sent::Done(_) => {
                    return Err(Differs::at(step, "succeeds").values(want, "success".into()));
                }
            };
            if failed == completes && refused(&e) == want {
                return Ok(());
            }
            let what = match (completes, failed) {
                (false, false) => "refused otherwise",
                (false, true) => "admitted, and fails at completion",
                (true, true) => "fails otherwise",
                (true, false) => "refused at the submit",
            };
            let differs = Differs::at(step, what);
            Err(if failed == completes {
                differs.refusal(want, refused(&e))
            } else {
                differs.values(want, refused(&e))
            })
        }
        (_, Sent::Refused(e)) => Err(Differs::at(step, format!("refused with {}", refused(&e)))),
        (_, Sent::Failed(e)) => Err(Differs::at(
            step,
            format!("fails at completion with {}", refused(&e)),
        )),
        (Head::Run, Sent::Done(_)) => Ok(()),
        (Head::Query { rowsort } | Head::Command { rowsort }, Sent::Done(mut results)) => {
            match (results.pop(), results.is_empty()) {
                (
                    Some(Typed {
                        form,
                        ordered,
                        rows,
                        ..
                    }),
                    true,
                ) => call_rows(step, &form, ordered, rows, *rowsort),
                _ => Err(Differs::at(step, "a query holds one statement")),
            }
        }
        (Head::Plan, Sent::Done(results)) => plan::compare(step, results),
        (Head::ProbePlan, Sent::Done(results)) => plan::text(step, results),
        _ => unreachable!("only run, query, error and failed steps are sent"),
    }
}

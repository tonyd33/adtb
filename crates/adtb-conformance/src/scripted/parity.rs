//! The parity runs of an engine script: the steps with a wire form, made in process or through
//! the client, and their outcomes.
//!
//! A step with a wire form is `run`, `query`, `error`, `command`, `adhoc error`, `fatal`,
//! `retry`, `plan` and `probe plan` as ad hoc text, `failed` and each of these with `as ROLE`
//! on a connection of ROLE, `begin`, `commit` and `rollback`, and `call`: a bind is a Hello
//! binding, a call with an ordinal a Call. A transaction a later `call` of it names begins on a
//! connection bound to that call's bundle, any other on an ad hoc session. A step stating
//! `assert` has no wire form, nor does a call of a registration that is no bundle.

use std::collections::BTreeMap;

use adtb::runtime::Threads;
use adtb::{
    CallOptions, Called, Completion as Done, Database, Error, InTxn, Observation, Pins,
    RejectReason, TaskOptions, TxnOptions, Value,
};
use adtb_sim::SimRuntime;
use adtb_wire::wire::{self, Bind, Version};

use crate::engine::{deferrable, last_start, name as reason};
use crate::parity::side::{OWNER, Ops, Side, Txns, WireSide};
use crate::parity::{
    Completion, Conn, Item, Message, Outcome, Run, call_item, client, failed, replied,
};

use super::role::{Handle, Handles, waker};
use super::session::{Differs, arguments, hash};
use super::{Head, Step};

/// One parity run of a script.
pub(super) struct Parity {
    side: Side,
    pub(super) run: Run,
}

/// What a step reads of the script around it.
pub(super) struct Around<'s> {
    /// The script's log.
    pub(super) log: &'s [String],
    /// The steps after it.
    pub(super) ahead: &'s [Step],
    /// Every step of the script.
    pub(super) all: &'s [Step],
    /// The positions and ids bound by name, in textual syntax.
    pub(super) positions: &'s mut BTreeMap<String, String>,
}

/// The wire form of a step.
enum Form {
    /// Ad hoc text as one call, of the transaction the step names if any.
    Text,
    /// A `query` with no prefix: one call of a read-only transaction rolled back after it.
    Query,
    /// An `error` with no prefix: its statements in a transaction rolled back after them.
    Error,
    /// Ad hoc text as one call of the step's role.
    Role,
    Begin,
    Commit,
    Rollback,
    Bind,
    Call,
}

impl Parity {
    pub(super) fn new(wire: bool) -> Parity {
        Parity {
            side: if wire {
                Side::Wire(WireSide::default())
            } else {
                Side::Process
            },
            run: Run::default(),
        }
    }

    /// Start the wire run's server over `db`, just opened.
    pub(super) fn opened(&mut self, rt: &SimRuntime, db: &Database<SimRuntime>) {
        if let Side::Wire(w) = &mut self.side {
            w.leg.lost();
            w.txns.clear();
            if let Err(e) = w.leg.opened(rt, db) {
                self.run.stopped.get_or_insert(e);
            }
        }
    }

    /// End the wire run's connections and server before the database closes.
    pub(super) fn closing(&mut self) {
        if let Side::Wire(w) = &mut self.side {
            w.leg.closing();
            w.txns.clear();
        }
    }

    /// Make `step` as its wire form says, in process or over the wire, recording each operation's
    /// outcome. Returns `None`, counting the step by its kind, when it has no wire form.
    pub(super) fn step<'a>(
        &mut self,
        rt: &SimRuntime,
        db: &'a Database<SimRuntime>,
        (txns, handles): (&mut Txns<'a>, &mut Handles),
        step: &Step,
        around: Around<'_>,
    ) -> Option<Result<(), Differs>> {
        let form = match form(step, around.all) {
            Ok(f) => f,
            Err(kind) => {
                self.run.skip(&kind);
                return None;
            }
        };
        let mut ops = Ops {
            rt,
            db,
            side: &mut self.side,
            txns,
            run: &mut self.run,
            line: step.line,
        };
        let txn = step.txn.as_deref();
        Some(match form {
            Form::Text => {
                ops.text(&step.body, txn, step.cancelled);
                Ok(())
            }
            Form::Query if deferrable(&step.body) => {
                ops.text(&step.body, None, false);
                Ok(())
            }
            Form::Query => {
                let ro = TxnOptions {
                    read_only: true,
                    ..TxnOptions::default()
                };
                in_txn(&mut ops, &ro, &[&step.body]);
                Ok(())
            }
            Form::Error => {
                let body = step.body.as_str();
                let parts = match last_start(body) {
                    Some(at) if !body[..at].trim().is_empty() => vec![&body[..at], &body[at..]],
                    Some(at) => vec![&body[at..]],
                    None => vec![body],
                };
                in_txn(&mut ops, &TxnOptions::default(), &parts);
                Ok(())
            }
            Form::Role => {
                role_text(&mut ops, step);
                Ok(())
            }
            Form::Begin | Form::Commit | Form::Rollback => ended(&mut ops, step, around),
            Form::Bind => {
                bind(&mut ops, handles, step, around.log);
                Ok(())
            }
            Form::Call => call(&mut ops, handles, step, around.log),
        })
    }
}

/// Returns the wire form of `step` of the script `all`, or the kind it is counted as when it has
/// none.
fn form(step: &Step, all: &[Step]) -> Result<Form, String> {
    if step.assert.is_some() {
        return Err("assert".into());
    }
    let role = step.role.is_some();
    let prefixed = role || step.txn.is_some();
    Ok(match &step.head {
        Head::Run
        | Head::Command { .. }
        | Head::Adhoc(_)
        | Head::Fatal(_)
        | Head::Retry(_)
        | Head::Plan
        | Head::ProbePlan
            if !role =>
        {
            Form::Text
        }
        Head::Run | Head::Query { .. } | Head::Error(_) | Head::Failed(_) if role => Form::Role,
        Head::Query { .. } | Head::Error(_) if prefixed => Form::Text,
        Head::Query { .. } => Form::Query,
        Head::Error(_) => Form::Error,
        Head::Begin { .. } => Form::Begin,
        Head::Commit { .. } => Form::Commit,
        Head::Rollback { .. } => Form::Rollback,
        Head::Call { name, .. } if loose(all, name) => {
            return Err("call of a registration that is no bundle".into());
        }
        Head::Call { ordinal: None, .. } => Form::Bind,
        Head::Call { .. } => Form::Call,
        head => {
            let shown = format!("{head:?}");
            let kind = shown.split(|c: char| !c.is_alphanumeric()).next();
            return Err(kind.unwrap_or_default().to_owned());
        }
    })
}

/// Returns whether the script `all` registers `name` with no bundle file.
fn loose(all: &[Step], name: &str) -> bool {
    all.iter()
        .any(|s| matches!(&s.head, Head::Loose(n) if n == name))
}

/// Run each of `texts` as one call of a transaction begun with `opts`, up to the first that
/// fails, then roll it back.
fn in_txn(ops: &mut Ops<'_, '_>, opts: &TxnOptions, texts: &[&str]) {
    const TXN: &str = "\0step";
    if ops.begin(TXN, opts, None).0 != Outcome::Opened {
        return;
    }
    for t in texts {
        if matches!(
            ops.text(t, Some(TXN), false),
            Outcome::Failed { .. } | Outcome::Unrun(_)
        ) {
            break;
        }
    }
    ops.rollback(TXN);
}

/// Run the step's body as ad hoc text of the step's role.
fn role_text(ops: &mut Ops<'_, '_>, step: &Step) {
    let role = step.role.as_deref().expect("a step of a role");
    let out = match &mut *ops.side {
        Side::Process => {
            let submitted = (ops.db.role_authority().session(role))
                .and_then(|s| s.submit_text(&step.body, &[], TaskOptions::default()));
            match submitted {
                Err(e) => failed(&e),
                Ok(task) => drained(ops.rt, &task, true),
            }
        }
        Side::Wire(w) => {
            ops.run.messages.insert(Message::CallText);
            match client(
                &mut w.leg,
                (ops.rt, ops.db),
                &Conn::ad_hoc(role),
                None,
                false,
            ) {
                Err(o) => o,
                Ok(c) => replied(
                    c.call_text(&step.body, Vec::new(), wire::CallOptions::default()),
                    None,
                ),
            }
        }
    };
    ops.observed("CallText", out);
}

/// Returns the outcome of `task`, given every capacity, its results' rows in the wire encoding,
/// with their ResultType when `text`.
fn drained(rt: &SimRuntime, task: &adtb::Task<SimRuntime>, text: bool) -> Outcome {
    task.supply(usize::MAX);
    let waker = waker(rt);
    let mut items: Vec<Item> = Vec::new();
    let mut layout = None;
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(l) => {
                let described = l.result_type().map(<[u8]>::to_vec);
                let ty = described.as_deref().and_then(|body| {
                    let limits = wire::Limits {
                        bytes: body.len(),
                        items: body.len() + 1,
                    };
                    wire::ResultType::read(&mut wire::Reader::new(body, limits)).ok()
                });
                items.push(Item {
                    result_type: if text { described } else { None },
                    rows: Vec::new(),
                    ordered: Some(l.ordered()),
                    ty: ty.map(|t| t.ty),
                    unread: None,
                });
                layout = Some(l);
            }
            Observation::Batch(b) => {
                let l = layout.as_ref().expect("a layout precedes each batch");
                match l.rows(&b) {
                    Ok(rows) => items
                        .last_mut()
                        .expect("a layout precedes each batch")
                        .rows
                        .extend(rows),
                    Err(e) => return failed(&e),
                }
            }
            Observation::End => task.drained(),
            Observation::Done(c) => {
                let completion = match c {
                    Done::Failed(e) => return failed(&e),
                    Done::Read { snapshot } => Completion::Read((snapshot.epoch, snapshot.lsn)),
                    Done::Committed { position, .. } => {
                        Completion::Commit((position.epoch, position.lsn))
                    }
                    _ => Completion::Neither,
                };
                let attempts = match c {
                    Done::Committed { attempts, .. } => Some(u64::from(attempts)),
                    _ => Some(1),
                };
                return Outcome::Done {
                    items,
                    completion: Some(completion),
                    attempts,
                };
            }
        }
    }
}

/// Make a `begin`, `commit` or `rollback` step.
fn ended(ops: &mut Ops<'_, '_>, step: &Step, around: Around<'_>) -> Result<(), Differs> {
    match &step.head {
        Head::Begin {
            name,
            read_only,
            deferrable,
            id,
            ..
        } => {
            let opts = TxnOptions {
                read_only: *read_only,
                deferrable: *deferrable,
                ..TxnOptions::default()
            };
            let bundle = called_in(around.ahead, name);
            let bound = bundle.map(|b| (b, bind_of(ops.db, b, around.log)));
            let bound = bound.as_ref().map(|(b, bind)| (*b, bind.clone()));
            let (_, got) = ops.begin(name, &opts, bound);
            if let (Some(i), Some(got)) = (id, got) {
                around.positions.insert(i.clone(), format!("TxnId({got})"));
            }
        }
        Head::Commit { name, position, .. } => {
            let (_, got) = ops.commit(name);
            if let (Some(p), Some((epoch, lsn))) = (position, got) {
                let shown = format!("Position {{ epoch: {epoch}, lsn: {lsn} }}");
                around.positions.insert(p.clone(), shown);
            }
        }
        Head::Rollback { name, .. } => {
            ops.rollback(name);
        }
        _ => unreachable!("only begin, commit and rollback end"),
    }
    Ok(())
}

/// Returns the bundle the first `call` of transaction `txn` among `ahead` names, up to its commit
/// or rollback.
fn called_in<'s>(ahead: &'s [Step], txn: &str) -> Option<&'s str> {
    for s in ahead {
        match &s.head {
            Head::Call {
                name,
                ordinal: Some(_),
                ..
            } if s.txn.as_deref() == Some(txn) => return Some(name),
            Head::Commit { name, .. } | Head::Rollback { name, .. } if name == txn => return None,
            _ => {}
        }
    }
    None
}

/// Returns the binding of a Hello naming bundle `name`: the version its registration pins, with
/// the hash of that many migrations of `log`, or the whole log when it pins none it can tell.
fn bind_of(db: &Database<SimRuntime>, name: &str, log: &[String]) -> Bind {
    let pins = db
        .registered(name)
        .ok()
        .and_then(|r| r.pins())
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= log.len())
        .unwrap_or(log.len());
    let mut bytes = [0; 32];
    if let Ok(h) = hash(&log[..pins]) {
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap_or(0);
        }
    }
    Bind {
        bundle: name.to_owned(),
        version: Version {
            number: pins as u64,
            hash: bytes,
        },
        catalog: None,
    }
}

/// Returns the outcome of a bind refused with `e`, by the reason the table of refusals before
/// Ready names.
fn unbound(e: &Error) -> Outcome {
    Outcome::Unbound(reason(e))
}

/// Make a `call` step with no ordinal: bind the name and keep the handle.
fn bind(ops: &mut Ops<'_, '_>, handles: &mut Handles, step: &Step, log: &[String]) {
    let Head::Call { name, .. } = &step.head else {
        unreachable!("only a call step binds")
    };
    let role = step.role.as_deref().unwrap_or(OWNER);
    let out = match &mut *ops.side {
        Side::Process => match handle(ops.db, step.role.as_deref(), name) {
            Ok(h) => {
                handles.insert((step.role.clone(), name.clone()), h);
                Outcome::Bound
            }
            Err(e) => unbound(&e),
        },
        Side::Wire(w) => {
            ops.run.messages.insert(Message::HelloBinding);
            let conn = Conn {
                role: role.to_owned(),
                bundle: Some(name.clone()),
            };
            let bind = bind_of(ops.db, name, log);
            match client(&mut w.leg, (ops.rt, ops.db), &conn, Some(bind), true) {
                Ok(_) => Outcome::Bound,
                Err(o) => o,
            }
        }
    };
    ops.observed("Hello", out);
}

fn handle(db: &Database<SimRuntime>, role: Option<&str>, name: &str) -> Result<Handle, Error> {
    match role {
        None => db.registered(name).map(Handle::Owner),
        Some(role) => {
            let authority = db.role_authority();
            authority
                .session(role)
                .and_then(|s| authority.bind(&s, name, &Pins::default()))
                .map(Handle::Role)
        }
    }
}

/// Make a `call` step with an ordinal: through the handle or connection a bind kept, or a fresh
/// one.
fn call(
    ops: &mut Ops<'_, '_>,
    handles: &mut Handles,
    step: &Step,
    log: &[String],
) -> Result<(), Differs> {
    let Head::Call {
        name,
        ordinal: Some(ordinal),
        ..
    } = &step.head
    else {
        unreachable!("a call step with an ordinal")
    };
    let args = arguments(ops.db, step)?;
    let out = match &mut *ops.side {
        Side::Process => {
            let key = (step.role.clone(), name.clone());
            match handles.get(&key) {
                Some(h) => called(ops, h, step, *ordinal, args),
                None => match handle(ops.db, step.role.as_deref(), name) {
                    Err(e) => unbound(&e),
                    Ok(h) => called(ops, &h, step, *ordinal, args),
                },
            }
        }
        Side::Wire(_) => wire_call(ops, step, (name, *ordinal), &args, log),
    };
    ops.observed("Call", out);
    Ok(())
}

/// Returns the outcome of a call of `ordinal` through `h` in process.
fn called(
    ops: &mut Ops<'_, '_>,
    h: &Handle,
    step: &Step,
    ordinal: u32,
    args: Vec<Value>,
) -> Outcome {
    match (h, step.txn.as_deref()) {
        (Handle::Owner(reg), Some(name)) => match ops.txns.get_mut(name) {
            None => Outcome::Unrun(format!("no transaction `{name}` is open")),
            Some(t) => {
                let opts = crate::parity::side::txn_options(step.cancelled);
                match t.call(reg, ordinal, &args, &opts) {
                    Err(e) => failed(&e),
                    Ok(InTxn::Rows(r)) => one(call_item(reg, ordinal, &r.value), None),
                    Ok(InTxn::Pending(r)) => one(call_item(reg, ordinal, &r), None),
                }
            }
        },
        (Handle::Role(_), Some(_)) => Outcome::Unrun("a role calls in no transaction".into()),
        (Handle::Owner(reg), None) => match reg.call(ordinal, &args, &CallOptions::default()) {
            Err(e) => failed(&e),
            Ok(Called::Rows(r)) => {
                let s = r.snapshot;
                one(
                    call_item(reg, ordinal, &r.value),
                    Some((Completion::Read((s.epoch, s.lsn)), None)),
                )
            }
            Ok(Called::Committed(c)) => {
                let p = c.position;
                let done = (
                    Completion::Commit((p.epoch, p.lsn)),
                    Some(u64::from(c.attempts)),
                );
                one(call_item(reg, ordinal, &c.value), Some(done))
            }
        },
        (Handle::Role(binding), None) => {
            match binding.submit(ordinal, args, TaskOptions::default()) {
                Err(e) => failed(&e),
                Ok(task) => drained(ops.rt, &task, false),
            }
        }
    }
}

/// Returns the outcome of a call's one result `item`, completing as `done` states.
fn one(item: Result<Item, Error>, done: Option<(Completion, Option<u64>)>) -> Outcome {
    match item {
        Err(e) => failed(&e),
        Ok(item) => Outcome::Done {
            items: vec![item],
            completion: done.map(|d| d.0),
            attempts: done.and_then(|d| d.1),
        },
    }
}

/// Returns the outcome of a call of `ordinal` of bundle `name` with `args` over the wire.
fn wire_call(
    ops: &mut Ops<'_, '_>,
    step: &Step,
    (name, ordinal): (&str, u32),
    args: &[Value],
    log: &[String],
) -> Outcome {
    let Side::Wire(w) = &mut *ops.side else {
        unreachable!("a wire call of the wire run")
    };
    let reg = ops.db.registered(name).ok();
    let encoded = match &reg {
        Some(r) => match r.wire_arguments(ordinal, args) {
            Ok(b) => b,
            Err(Error::Rejected {
                reason: RejectReason::UnknownQuery,
            }) => Vec::new(),
            Err(e) => {
                return Outcome::Unrun(format!(
                    "the arguments do not encode: {}",
                    crate::refusal_text(&e)
                ));
            }
        },
        None => Vec::new(),
    };
    let ty = reg.as_ref().and_then(|r| r.wire_result(ordinal));
    let role = step.role.as_deref().unwrap_or(OWNER);
    let (conn, txn) = match step.txn.as_deref() {
        Some(t) => match w.txns.get(t) {
            Some((id, conn)) => (conn.clone(), Some(*id)),
            None => return Outcome::Unrun(format!("no transaction `{t}` is open")),
        },
        None => (
            Conn {
                role: role.to_owned(),
                bundle: Some(name.to_owned()),
            },
            None,
        ),
    };
    ops.run.messages.insert(if txn.is_some() {
        Message::CallInTxn
    } else {
        Message::Call
    });
    let kept = w.leg.has(&conn);
    if !kept {
        ops.run.messages.insert(Message::HelloBinding);
    }
    let bind = bind_of(ops.db, name, log);
    let c = match client(&mut w.leg, (ops.rt, ops.db), &conn, Some(bind), false) {
        Ok(c) => c,
        Err(o) => return o,
    };
    let opts = wire::CallOptions {
        txn,
        ..wire::CallOptions::default()
    };
    if step.cancelled {
        ops.run.messages.insert(Message::Cancel);
    }
    let sent = c
        .send_call(u64::from(ordinal), encoded, opts)
        .and_then(|s| {
            if step.cancelled {
                c.cancel(s)?;
            }
            c.reply(s)
        });
    let out = replied(sent, ty.as_ref());
    if !kept {
        w.leg.forget(&conn);
    }
    out
}

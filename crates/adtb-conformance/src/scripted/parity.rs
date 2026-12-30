//! The wire run of an engine script: the steps with a wire form, made through the client, and
//! their outcomes.
//!
//! A step with a wire form is `run`, `query`, `error`, `command`, `adhoc error`, `fatal`,
//! `retry`, `plan` and `probe plan` as ad hoc text, `failed` and each of these with `as ROLE`
//! on a connection of ROLE, `begin`, `commit` and `rollback`, and `call`: a bind is a Hello
//! binding, a call with an ordinal a Call. A transaction a later `call` of it names begins on a
//! connection bound to that call's bundle, any other on an ad hoc session. A step stating
//! `assert` has no wire form, nor does a call of a registration that is no bundle.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use adtb::{CallOptions, Database, Error, RejectReason, TxnOptions, Value};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_wire::wire::{self, Bind, Version};

use crate::engine::deferrable;
use serde_json::{Value as Json, json};

use crate::parity::cover::{shape, words};
use crate::parity::side::{OWNER, Ops, WireSide, text_op};
use crate::parity::{
    Conn, Message, Outcome, Run, Sent, client, error_parts, failed, in_txn, open_settings,
    prepared, replied, type_hex,
};

use super::session::{Differs, arguments, hash};
use super::{Head, Step, shown_position};

/// The wire run of a script, or its setup run when `setup`.
#[derive(Default)]
pub(super) struct Parity {
    wire: WireSide,
    pub(super) run: Run,
    /// The wall clock's origin of a setup run, which sets passwords at each close and
    /// keeps the files the run leaves.
    pub(super) setup: Option<SystemTime>,
    /// The text of each step of the whole case, for a setup run.
    bodies: Vec<String>,
    /// The operations of the case's run over the wire, for a setup run.
    sent: Vec<serde_json::Value>,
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
    /// Returns a setup run of the case whose steps are `steps` and whose run over the wire is
    /// `wire`, on a simulator whose wall clock starts at `at`.
    pub(super) fn setup(at: SystemTime, steps: &[Step], wire: &Run) -> Parity {
        Parity {
            setup: Some(at),
            bodies: steps.iter().map(|s| s.body.clone()).collect(),
            sent: wire.sent.clone(),
            ..Parity::default()
        }
    }

    /// Start the server over `db`, just opened.
    pub(super) fn opened(&mut self, rt: &SimRuntime, db: &Database<SimRuntime>) {
        self.wire.leg.lost();
        self.wire.txns.clear();
        if let Err(e) = self.wire.leg.opened(rt, db) {
            self.run.stopped.get_or_insert(e);
        }
    }

    /// End the connections and the server before `db` closes; in a setup run, make it ready to
    /// serve to a replay first.
    pub(super) fn closing(&mut self, db: &Database<SimRuntime>) {
        self.wire.leg.closing();
        self.wire.txns.clear();
        if self.setup.is_some() {
            match prepared(db, &self.bodies, &self.sent).and_then(|r| Ok((r, open_settings(db)?))) {
                Ok((roles, settings)) => (self.run.roles, self.run.settings) = (roles, settings),
                Err(e) => self.run.stopped = Some(e),
            }
        }
    }

    /// Returns the simulator's configuration of this run.
    pub(super) fn config(&self) -> Config {
        Config {
            wall_origin: self.setup.unwrap_or(Config::default().wall_origin),
            ..Config::default()
        }
    }

    /// Keep the files `sim` holds once a setup run ends.
    pub(super) fn ended(&mut self, sim: &Sim) {
        if let Some(origin) = self.setup {
            self.run.files = sim.files();
            self.run.ended = Some(origin + Duration::from_nanos(sim.now().as_nanos()));
        }
    }

    /// Record the bundle file `text`, registered over `log`.
    pub(super) fn registered(&mut self, log: &[String], text: &str) {
        self.run.bundles.push((log.to_vec(), text.to_owned()));
    }

    /// Returns what the run observed, with the operations the client made.
    pub(super) fn finished(self) -> Run {
        Run {
            sent: self.wire.leg.sent,
            stopped: self.run.stopped.or(self.wire.leg.broken),
            ..self.run
        }
    }

    /// Make `step` as its wire form says, recording each operation's outcome. Returns `None`
    /// when it has no wire form.
    pub(super) fn step(
        &mut self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        step: &Step,
        around: Around<'_>,
    ) -> Option<Result<(), Differs>> {
        self.wire.leg.line = step.line;
        let form = form(step, around.all).ok()?;
        let mut ops = Ops {
            rt,
            db,
            wire: &mut self.wire,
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
                in_txn(&mut ops, &TxnOptions::default(), &error_parts(&step.body));
                Ok(())
            }
            Form::Role => {
                role_text(&mut ops, step);
                Ok(())
            }
            Form::Begin | Form::Commit | Form::Rollback => ended(&mut ops, step, around),
            Form::Bind => {
                bind(&mut ops, step, around.log);
                Ok(())
            }
            Form::Call => call(&mut ops, step, around.log),
        })
    }
}

/// Returns what `step` shows of what a wire run sends: the shape of its head with which prefixes it
/// has, and each type a parameter or a result it declares names.
pub(super) fn shows(step: &Step) -> Vec<String> {
    let Step {
        at: _,
        line: _,
        via: _,
        role,
        txn,
        cancelled,
        request,
        assert,
        head,
        body,
        rows: _,
    } = step;
    let prefixes = [
        role.is_some(),
        txn.is_some(),
        *cancelled,
        request.is_some(),
        assert.is_some(),
    ];
    let mut out = vec![format!("a step {} prefixed {prefixes:?}", shape(head))];
    let declares = |l: &&str| ["query ", "txn ", "fn "].iter().any(|k| l.starts_with(k));
    for line in body.lines().map(str::trim_start).filter(declares) {
        let (params, result) = line.split_once("->").unwrap_or((line, ""));
        let result = result.split(" =").next().unwrap_or_default();
        for (of, part) in [("parameter", params), ("result", result)] {
            out.extend(words(part).into_iter().map(|w| format!("a {of} of {w}")));
        }
    }
    out
}

/// Returns the kind of `step` of the script `all` when it has no wire form.
pub(super) fn unformed(step: &Step, all: &[Step]) -> Option<String> {
    form(step, all).err()
}

/// Returns the wire form of `step` of the script `all`, or the kind it is counted as when it has
/// none.
fn form(step: &Step, all: &[Step]) -> Result<Form, String> {
    if step.assert.is_some() {
        return Err("assert".into());
    }
    if ["terminate session ", "cancel call "]
        .iter()
        .any(|c| step.body.contains(c))
    {
        return Err("stop by key".into());
    }
    let role = step.role.is_some();
    let prefixed = role || step.txn.is_some();
    let ends = match &step.head {
        Head::Commit { name, .. } | Head::Rollback { name, .. } => Some(name),
        _ => step.txn.as_ref(),
    };
    let begun = ends.and_then(|t| {
        all.iter()
            .find(|s| matches!(&s.head, Head::Begin { name, .. } if name == t))
    });
    if begun.is_some_and(|b| form(b, all).is_err()) {
        return Err("step of a transaction whose begin has no wire form".into());
    }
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
        Head::Begin { name, .. } if calls_loose(all, name) => {
            return Err("transaction calling a registration that is no bundle".into());
        }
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

/// Returns whether a step of the script `all` in a transaction named `txn` calls a registration
/// with no bundle file.
fn calls_loose(all: &[Step], txn: &str) -> bool {
    all.iter().any(|s| {
        s.txn.as_deref() == Some(txn)
            && matches!(&s.head, Head::Call { name, .. } if loose(all, name))
    })
}

/// Send the step's body as ad hoc text of the step's role.
fn role_text(ops: &mut Ops<'_>, step: &Step) {
    let role = step.role.as_deref().expect("a step of a role");
    ops.run.messages.insert(Message::CallText);
    let conn = Conn::ad_hoc(role);
    let op = text_op(&step.body, None, step.request, false);
    let out = match client(&mut ops.wire.leg, ops.rt, &conn, None, false, Sent::Op(op)) {
        Err(o) => o,
        Ok(c) => {
            let opts = wire::CallOptions {
                request: step.request,
                ..wire::CallOptions::default()
            };
            replied(c.call_text(&step.body, Vec::new(), opts), None)
        }
    };
    ops.observed("CallText", out);
}

/// Make a `begin`, `commit` or `rollback` step.
fn ended(ops: &mut Ops<'_>, step: &Step, around: Around<'_>) -> Result<(), Differs> {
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
            if let (Some(p), Some(at)) = (position, got) {
                let shown = shown_position(at.epoch, at.lsn, at.history);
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

/// Returns the binding of a Hello naming bundle `name`: the version and hash its row of
/// `catalog::bundles` holds, whatever its state, as the client generated for it sends; for a
/// bundle with no row, the whole of `log` and its hash.
fn bind_of(db: &Database<SimRuntime>, name: &str, log: &[String]) -> Bind {
    let text = format!(
        "from b in catalog::bundles where b.name == {name:?} select {{ pins: b.pins, hash: b.hash }}"
    );
    let row = db
        .query_text(&text, &[], &CallOptions::default())
        .ok()
        .and_then(|r| r.items.into_iter().next())
        .and_then(|rows| rows.into_iter().next())
        .and_then(Result::ok);
    let version = match row {
        Some(Value::Record(fs)) => match &fs[..] {
            [Value::Bytes(hash), Value::Int(pins)] => {
                let hash = <[u8; 32]>::try_from(&hash[..]).ok();
                u64::try_from(*pins).ok().zip(hash)
            }
            _ => None,
        },
        _ => None,
    };
    let (number, hash) = version.unwrap_or_else(|| {
        let mut bytes = [0; 32];
        if let Ok(h) = hash(log) {
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap_or(0);
            }
        }
        (log.len() as u64, bytes)
    });
    Bind {
        bundle: name.to_owned(),
        version: Version { number, hash },
        catalog: None,
    }
}

/// Make a `call` step with no ordinal: a Hello binding the name.
fn bind(ops: &mut Ops<'_>, step: &Step, log: &[String]) {
    let Head::Call { name, .. } = &step.head else {
        unreachable!("only a call step binds")
    };
    ops.run.messages.insert(Message::HelloBinding);
    let conn = Conn {
        role: step.role.as_deref().unwrap_or(OWNER).to_owned(),
        bundle: Some(name.clone()),
    };
    let bind = bind_of(ops.db, name, log);
    let out = match client(
        &mut ops.wire.leg,
        ops.rt,
        &conn,
        Some(bind),
        true,
        Sent::Hello,
    ) {
        Ok(_) => Outcome::Bound,
        Err(o) => o,
    };
    ops.observed("Hello", out);
}

/// Make a `call` step with an ordinal: on the connection a bind kept, or a fresh one.
fn call(ops: &mut Ops<'_>, step: &Step, log: &[String]) -> Result<(), Differs> {
    let Head::Call {
        name,
        ordinal: Some(ordinal),
        ..
    } = &step.head
    else {
        unreachable!("a call step with an ordinal")
    };
    let args = arguments(ops.db, step)?;
    let out = wire_call(ops, step, name, *ordinal, &args, log);
    ops.observed("Call", out);
    Ok(())
}

/// Returns the outcome of a call of `ordinal` of bundle `name` with `args` over the wire.
fn wire_call(
    ops: &mut Ops<'_>,
    step: &Step,
    name: &str,
    ordinal: u32,
    args: &[Value],
    log: &[String],
) -> Outcome {
    let w = &mut *ops.wire;
    let call = ops.db.wire_call(name, ordinal, args);
    let role = step.role.as_deref().unwrap_or(OWNER);
    let mut op = json!({
        "op": "call",
        "ordinal": ordinal,
        "args": call.as_ref().map(|(a, _)| crate::parity::hex(a)).ok(),
        "txn": step.txn,
        "request": step.request.map(|r| r.to_string()),
        "cancel": step.cancelled,
    });
    if let (Ok((_, ty)), Json::Object(o)) = (&call, &mut op) {
        o.insert("server_result".into(), json!(ty.as_ref().map(type_hex)));
    }
    let (conn, txn) = match step.txn.as_deref() {
        Some(t) => match w.txns.get(t) {
            Some((id, conn)) => (conn.clone(), Some(*id)),
            None => {
                w.leg.record(&Conn::ad_hoc(OWNER), op, true);
                return Outcome::Unrun(format!("no transaction `{t}` is open"));
            }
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
    let c = match client(&mut w.leg, ops.rt, &conn, Some(bind), false, Sent::Op(op)) {
        Ok(c) => c,
        Err(o) => return o,
    };
    let opts = wire::CallOptions {
        txn,
        request: step.request,
        ..wire::CallOptions::default()
    };
    if step.cancelled {
        ops.run.messages.insert(Message::Cancel);
    }
    let out = match call {
        Err(e)
            if !matches!(
                e,
                Error::Rejected {
                    reason: RejectReason::UnknownQuery | RejectReason::UnknownBundle { .. }
                }
            ) =>
        {
            failed(&e)
        }
        call => {
            let (encoded, ty) = call.unwrap_or_default();
            let sent = if step.cancelled {
                c.send_call_cancelled(u64::from(ordinal), encoded, opts)
            } else {
                c.send_call(u64::from(ordinal), encoded, opts)
            };
            let sent = sent.and_then(|s| c.reply(s));
            replied(sent, ty.as_ref())
        }
    };
    if !kept {
        w.leg.forget(&conn);
    }
    out
}

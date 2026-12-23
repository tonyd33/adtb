//! The operations the wire run makes through the client: ad hoc text, alone or as a call of a
//! named interactive transaction, and Begin, Commit and Rollback.

use std::collections::BTreeMap;

use adtb::{Database, TxnOptions};
use adtb_sim::SimRuntime;
use adtb_wire::wire::{self, Bind, Commit, Durability};

use serde_json::json;

use super::wire::{Sent, client, ended, replied};
use super::{Conn, Message, Outcome, Run, WireLeg};

/// The schema owner's role, which a step with no role acts as.
pub(crate) const OWNER: &str = "owner";

/// The wire run's server and connections, and its open transactions by name, each with its id
/// and the connection that began it.
#[derive(Default)]
pub(crate) struct WireSide {
    pub(crate) leg: WireLeg,
    pub(crate) txns: BTreeMap<String, (u64, Conn)>,
}

/// The operations of one step against the server of the open database.
pub(crate) struct Ops<'s> {
    pub(crate) rt: &'s SimRuntime,
    pub(crate) db: &'s Database<SimRuntime>,
    pub(crate) wire: &'s mut WireSide,
    pub(crate) run: &'s mut Run,
    pub(crate) line: usize,
}

impl Ops<'_> {
    /// Send `body` as the owner's ad hoc text: alone, or as one call of transaction `txn`, then
    /// cancelled when `cancelled`. Returns the outcome it observed.
    pub(crate) fn text(&mut self, body: &str, txn: Option<&str>, cancelled: bool) -> Outcome {
        let w = &mut *self.wire;
        let out = match txn {
            None => {
                self.run.messages.insert(Message::CallText);
                let conn = Conn::ad_hoc(OWNER);
                let op = text_op(body, None, None, false);
                match client(&mut w.leg, self.rt, &conn, (None, false), Sent::Op(op)) {
                    Err(o) => o,
                    Ok(c) => replied(
                        c.call_text(body, Vec::new(), wire::CallOptions::default()),
                        None,
                    ),
                }
            }
            Some(name) => {
                self.run.messages.insert(Message::CallTextInTxn);
                let op = text_op(body, Some(name), None, cancelled);
                let Some((id, conn)) = w.txns.get(name).cloned() else {
                    w.leg.record(&Conn::ad_hoc(OWNER), op, true);
                    return self.observed(
                        "CallText",
                        Outcome::Unrun(format!("no transaction `{name}` is open")),
                    );
                };
                if cancelled {
                    self.run.messages.insert(Message::Cancel);
                }
                match client(&mut w.leg, self.rt, &conn, (None, false), Sent::Op(op)) {
                    Err(o) => o,
                    Ok(c) => {
                        let opts = wire::CallOptions {
                            txn: Some(id),
                            ..wire::CallOptions::default()
                        };
                        let sent = if cancelled {
                            c.send_text_cancelled(body, Vec::new(), opts)
                        } else {
                            c.send_text(body, Vec::new(), opts)
                        };
                        let sent = sent.and_then(|s| c.reply(s));
                        replied(sent, None)
                    }
                }
            }
        };
        self.observed("CallText", out)
    }

    /// Begin transaction `name` with `opts`, on a connection bound to `bundle` at `bind`, or an
    /// ad hoc session's when none. Returns the transaction's id.
    pub(crate) fn begin(
        &mut self,
        name: &str,
        opts: &TxnOptions,
        bound: Option<(&str, Bind)>,
    ) -> (Outcome, Option<i64>) {
        let w = &mut *self.wire;
        let (conn, bind) = match bound {
            Some((bundle, bind)) => {
                self.run.messages.insert(Message::Begin);
                let conn = Conn {
                    role: OWNER.to_owned(),
                    bundle: Some(bundle.to_owned()),
                };
                (conn, Some(bind))
            }
            None => {
                self.run.messages.insert(Message::BeginAdHoc);
                (Conn::ad_hoc(OWNER), None)
            }
        };
        let begin = wire::Begin {
            read_only: opts.read_only,
            deferrable: opts.deferrable,
            ..wire::Begin::default()
        };
        let op = json!({
            "op": "begin",
            "txn": name,
            "read_only": begin.read_only,
            "deferrable": begin.deferrable,
        });
        let (out, id) = match client(&mut w.leg, self.rt, &conn, (bind, false), Sent::Op(op)) {
            Err(o) => (o, None),
            Ok(c) => match c.begin(&begin) {
                Ok(id) => {
                    w.txns.insert(name.to_owned(), (id, conn));
                    (Outcome::Opened, i64::try_from(id).ok())
                }
                Err(e) => (replied(Err(e), None), None),
            },
        };
        (self.observed("Begin", out), id)
    }

    /// Commit transaction `name`. Returns its commit position.
    pub(crate) fn commit(&mut self, name: &str) -> (Outcome, Option<(u64, u64)>) {
        self.run.messages.insert(Message::Commit);
        let w = &mut *self.wire;
        let op = json!({"op": "commit", "txn": name, "request": null, "durability": null});
        let out = match w.txns.remove(name) {
            None => {
                w.leg.record(&Conn::ad_hoc(OWNER), op, true);
                Outcome::Unrun(format!("no transaction `{name}` is open"))
            }
            Some((txn, conn)) => {
                match client(&mut w.leg, self.rt, &conn, (None, false), Sent::Op(op)) {
                    Err(o) => o,
                    Ok(c) => {
                        let commit = Commit {
                            txn,
                            request: None,
                            durability: None::<Durability>,
                        };
                        match c.commit(&commit) {
                            Ok(end) => ended(Vec::new(), &end),
                            Err(e) => replied(Err(e), None),
                        }
                    }
                }
            }
        };
        let at = match &out {
            Outcome::Done {
                completion: Some(super::Completion::Commit(p)),
                ..
            } => Some(*p),
            _ => None,
        };
        (self.observed("Commit", out), at)
    }

    /// Roll back transaction `name`.
    pub(crate) fn rollback(&mut self, name: &str) -> Outcome {
        self.run.messages.insert(Message::Rollback);
        let w = &mut *self.wire;
        let op = json!({"op": "rollback", "txn": name});
        let out = match w.txns.remove(name) {
            None => {
                w.leg.record(&Conn::ad_hoc(OWNER), op, true);
                Outcome::Unrun(format!("no transaction `{name}` is open"))
            }
            Some((txn, conn)) => {
                match client(&mut w.leg, self.rt, &conn, (None, false), Sent::Op(op)) {
                    Err(o) => o,
                    Ok(c) => match c.rollback(txn) {
                        Ok(end) => ended(Vec::new(), &end),
                        Err(e) => replied(Err(e), None),
                    },
                }
            }
        };
        self.observed("Rollback", out)
    }

    /// Record `out` as the outcome of operation `op` of the step, and return it.
    pub(crate) fn observed(&mut self, op: &'static str, out: Outcome) -> Outcome {
        self.run.observe(self.line, op, out.clone());
        out
    }
}

/// Returns the trace operation of ad hoc text `body` with no parameters, as a call of
/// transaction `txn` when one, carrying request number `request` when one, cancelled when
/// `cancel`.
pub(crate) fn text_op(
    body: &str,
    txn: Option<&str>,
    request: Option<u64>,
    cancel: bool,
) -> serde_json::Value {
    json!({
        "op": "text",
        "text": body,
        "params": [],
        "txn": txn,
        "request": request.map(|r| r.to_string()),
        "cancel": cancel,
    })
}

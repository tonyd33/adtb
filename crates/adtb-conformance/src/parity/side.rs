//! The operations both runs make, each in process or over the wire as its run's side states:
//! ad hoc text, alone or as a call of a named interactive transaction, and Begin, Commit and
//! Rollback.

use std::collections::BTreeMap;

use adtb::{AdHocTransaction, CallOptions, CancelToken, Database, TxnCallOptions, TxnOptions};
use adtb_sim::SimRuntime;
use adtb_wire::wire::{self, Bind};
#[cfg(feature = "scripts")]
use adtb_wire::wire::{Commit, Durability};

#[cfg(feature = "scripts")]
use super::Completion;
use super::wire::{client, ended, failed, replied, texted, texted_in};
use super::{Conn, Message, Outcome, Run, WireLeg};

/// The schema owner's role, which a step with no role acts as.
pub(crate) const OWNER: &str = "owner";

/// The transactions the in-process run holds open, by name.
pub(crate) type Txns<'a> = BTreeMap<String, AdHocTransaction<'a, SimRuntime>>;

/// Which run a case makes.
#[derive(Default)]
pub(crate) enum Side {
    #[default]
    Process,
    Wire(WireSide),
}

/// The wire run's server and connections, and its open transactions by name, each with its id
/// and the connection that began it.
#[derive(Default)]
pub(crate) struct WireSide {
    pub(crate) leg: WireLeg,
    pub(crate) txns: BTreeMap<String, (u64, Conn)>,
}

/// The operations of one step against the open database.
pub(crate) struct Ops<'s, 'a> {
    pub(crate) rt: &'s SimRuntime,
    pub(crate) db: &'a Database<SimRuntime>,
    pub(crate) side: &'s mut Side,
    pub(crate) txns: &'s mut Txns<'a>,
    pub(crate) run: &'s mut Run,
    pub(crate) line: usize,
}

impl Ops<'_, '_> {
    /// Run `body` as the owner's ad hoc text: alone, or as one call of transaction `txn`, then
    /// cancelled when `cancelled`. Returns the outcome it observed.
    pub(crate) fn text(&mut self, body: &str, txn: Option<&str>, cancelled: bool) -> Outcome {
        let out = match (&mut *self.side, txn) {
            (Side::Process, None) => texted(
                self.db,
                self.db.query_text(body, &[], &CallOptions::default()),
            ),
            (Side::Process, Some(name)) => match self.txns.get_mut(name) {
                None => Outcome::Unrun(format!("no transaction `{name}` is open")),
                Some(t) => {
                    let got = t.query_text(body, &[], &txn_options(cancelled));
                    texted_in(self.db, got)
                }
            },
            (Side::Wire(w), None) => {
                self.run.messages.insert(Message::CallText);
                let conn = Conn::ad_hoc(OWNER);
                match client(&mut w.leg, (self.rt, self.db), &conn, None, false) {
                    Err(o) => o,
                    Ok(c) => replied(
                        c.call_text(body, Vec::new(), wire::CallOptions::default()),
                        None,
                    ),
                }
            }
            (Side::Wire(w), Some(name)) => {
                self.run.messages.insert(Message::CallTextInTxn);
                let Some((id, conn)) = w.txns.get(name).cloned() else {
                    return self.observed(
                        "CallText",
                        Outcome::Unrun(format!("no transaction `{name}` is open")),
                    );
                };
                if cancelled {
                    self.run.messages.insert(Message::Cancel);
                }
                match client(&mut w.leg, (self.rt, self.db), &conn, None, false) {
                    Err(o) => o,
                    Ok(c) => {
                        let opts = wire::CallOptions {
                            txn: Some(id),
                            ..wire::CallOptions::default()
                        };
                        let sent = c.send_text(body, Vec::new(), opts).and_then(|s| {
                            if cancelled {
                                c.cancel(s)?;
                            }
                            c.reply(s)
                        });
                        replied(sent, None)
                    }
                }
            }
        };
        self.observed("CallText", out)
    }

    /// Begin transaction `name` with `opts`, over the wire on a connection bound to `bundle` at
    /// `bind`, or an ad hoc session's when none. Returns the transaction's id.
    pub(crate) fn begin(
        &mut self,
        name: &str,
        opts: &TxnOptions,
        bound: Option<(&str, Bind)>,
    ) -> (Outcome, Option<i64>) {
        let (out, id) = match &mut *self.side {
            Side::Process => match self.db.begin(opts) {
                Ok(t) => {
                    let id = t.id().get();
                    self.txns.insert(name.to_owned(), t);
                    (Outcome::Opened, Some(id))
                }
                Err(e) => (failed(&e), None),
            },
            Side::Wire(w) => {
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
                match client(&mut w.leg, (self.rt, self.db), &conn, bind, false) {
                    Err(o) => (o, None),
                    Ok(c) => match c.begin(&begin) {
                        Ok(id) => {
                            w.txns.insert(name.to_owned(), (id, conn));
                            (Outcome::Opened, i64::try_from(id).ok())
                        }
                        Err(e) => (replied(Err(e), None), None),
                    },
                }
            }
        };
        (self.observed("Begin", out), id)
    }

    /// Commit transaction `name`. Returns its commit position.
    #[cfg(feature = "scripts")]
    pub(crate) fn commit(&mut self, name: &str) -> (Outcome, Option<(u64, u64)>) {
        let out = match &mut *self.side {
            Side::Process => match self.txns.remove(name) {
                None => Outcome::Unrun(format!("no transaction `{name}` is open")),
                Some(t) => match t.commit(None) {
                    Ok(p) => Outcome::Done {
                        items: Vec::new(),
                        completion: Some(Completion::Commit((p.epoch, p.lsn))),
                        attempts: None,
                    },
                    Err(e) => failed(&e),
                },
            },
            Side::Wire(w) => {
                self.run.messages.insert(Message::Commit);
                match w.txns.remove(name) {
                    None => Outcome::Unrun(format!("no transaction `{name}` is open")),
                    Some((txn, conn)) => {
                        match client(&mut w.leg, (self.rt, self.db), &conn, None, false) {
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
                }
            }
        };
        let at = match &out {
            Outcome::Done {
                completion: Some(Completion::Commit(p)),
                ..
            } => Some(*p),
            _ => None,
        };
        (self.observed("Commit", out), at)
    }

    /// Roll back transaction `name`.
    pub(crate) fn rollback(&mut self, name: &str) -> Outcome {
        let out = match &mut *self.side {
            Side::Process => match self.txns.remove(name) {
                None => Outcome::Unrun(format!("no transaction `{name}` is open")),
                Some(t) => match t.rollback() {
                    Ok(()) => Outcome::Done {
                        items: Vec::new(),
                        completion: None,
                        attempts: None,
                    },
                    Err(e) => failed(&e),
                },
            },
            Side::Wire(w) => {
                self.run.messages.insert(Message::Rollback);
                match w.txns.remove(name) {
                    None => Outcome::Unrun(format!("no transaction `{name}` is open")),
                    Some((txn, conn)) => {
                        match client(&mut w.leg, (self.rt, self.db), &conn, None, false) {
                            Err(o) => o,
                            Ok(c) => match c.rollback(txn) {
                                Ok(end) => ended(Vec::new(), &end),
                                Err(e) => replied(Err(e), None),
                            },
                        }
                    }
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

/// Returns the options of a call of a transaction, its cancel token already cancelled when
/// `cancelled`.
pub(crate) fn txn_options(cancelled: bool) -> TxnCallOptions {
    let cancel = cancelled.then(|| {
        let token = CancelToken::new();
        token.cancel();
        token
    });
    TxnCallOptions {
        cancel,
        ..TxnCallOptions::default()
    }
}

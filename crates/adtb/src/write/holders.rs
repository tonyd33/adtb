//! Who holds each transaction, as `sys::horizons`, `sys::sessions` and `sys::conflicts` name it.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use adtb_lang::ids::{engine_ctor as k, engine_field as f};

use crate::catalog::saturated;
use crate::exec::Val;
use crate::mvcc::{Label, Xid};
use crate::runtime::{Instant, Runtime, ThreadId};
use crate::write::stats::{CtorKeys, Dead};

use super::{Database, EngineRow, Error, Txn};

/// The transactions open at every look of a row, those that write by their ids and each that
/// holds a snapshot by its label, and the calls running at every look of a row that watches calls.
pub(crate) struct StayingOpen {
    since: Instant,
    running: BTreeSet<Xid>,
    labels: Vec<Arc<Label>>,
    /// `None` in a row that watches no calls.
    calls: Option<Vec<RunningCall>>,
}

/// A call on a thread that no worker's step holds.
#[derive(Clone, Debug)]
pub(crate) struct RunningCall {
    number: u64,
    /// When it began, on the wall clock, in microseconds.
    pub(crate) since: i64,
    /// The command or job it runs, once it runs one.
    pub(crate) by: Option<&'static str>,
}

/// The calls that run on threads that no worker's step holds, by thread.
#[derive(Debug, Default)]
pub(super) struct RunningCalls {
    next: u64,
    calls: BTreeMap<ThreadId, RunningCall>,
}

/// The count of a call among those that run, until it drops.
pub(crate) struct RunsCall<'d, R: Runtime>(&'d Database<R>);

impl<R: Runtime> Drop for RunsCall<'_, R> {
    fn drop(&mut self) {
        let db = self.0;
        db.calls.lock(&db.rt).calls.remove(&db.rt.current());
    }
}

impl StayingOpen {
    pub(crate) fn is_empty(&self) -> bool {
        let calls = self.calls.as_ref().is_none_or(Vec::is_empty);
        self.running.is_empty() && self.labels.is_empty() && calls
    }

    /// Returns the calls that ran at every look.
    pub(crate) fn calls(&self) -> &[RunningCall] {
        self.calls.as_deref().unwrap_or_default()
    }

    /// Returns how long before `now` the first look of the row was.
    pub(crate) fn lasted(&self, now: Instant) -> Duration {
        now.saturating_since(self.since)
    }
}

/// How the activity relations name the holder of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tag {
    /// The id its caller knows it by.
    txn: i64,
    /// The key of the session it belongs to.
    session: u64,
    /// The row of `catalog::registered` of the call it runs, `None` for ad hoc text.
    query: Option<i64>,
    /// Whether it is an interactive transaction, open across calls.
    interactive: bool,
}

impl Tag {
    pub(super) fn txn(self) -> i64 {
        self.txn
    }

    pub(super) fn query(self) -> Option<i64> {
        self.query
    }

    /// Returns the words of its label.
    fn words(self) -> [u64; 4] {
        [
            self.txn.cast_unsigned(),
            self.session,
            self.query.map_or(0, |q| q.cast_unsigned().wrapping_add(1)),
            u64::from(self.interactive),
        ]
    }

    /// Returns the tag the words of a label give.
    fn of([txn, session, query, interactive]: [u64; 4]) -> Tag {
        Tag {
            txn: txn.cast_signed(),
            session,
            query: (query != 0).then(|| query.wrapping_sub(1).cast_signed()),
            interactive: interactive != 0,
        }
    }
}

/// How a transaction is known.
#[derive(Clone, Debug)]
pub(super) struct Named {
    /// The tag its caller gave it, `None` when it gave none.
    pub(super) tag: Option<Tag>,
    /// The label of its holder.
    pub(super) label: Arc<Label>,
}

impl Txn {
    pub(super) fn named(&self) -> Named {
        Named {
            tag: self.tag.get(),
            label: self.hold().label().clone(),
        }
    }
}

impl<R: Runtime> Database<R> {
    /// Name `tx` from now on as transaction `txn` of session `session`, `interactive` when it is
    /// open across calls.
    pub(crate) fn tag(&self, tx: &Txn, txn: i64, session: u64, interactive: bool) {
        let tag = Tag {
            txn,
            session,
            query: None,
            interactive,
        };
        self.retag(tx, tag);
    }

    /// Name `tx` from now on as running the call of row `query` of `catalog::registered`, `None`
    /// for ad hoc text.
    pub(crate) fn tag_query(&self, tx: &Txn, query: Option<i64>) {
        if let Some(tag) = tx.tag.get() {
            self.retag(tx, Tag { query, ..tag });
        }
    }

    /// Set the tag of `tx` and its label, which only readers of `tx`'s holder lock beside it.
    fn retag(&self, tx: &Txn, tag: Tag) {
        tx.tag.set(Some(tag));
        tx.hold().label().set(&self.rt, tag.words());
    }

    /// Returns a new id to know a transaction by.
    pub(crate) fn new_txn_id(&self) -> i64 {
        i64::try_from((self.rt.next_u64() >> 1).max(1)).expect("63 bits fit an i64")
    }

    /// Returns the tag `named` gives, first naming a transaction its caller has not named by a
    /// new id, as no session's.
    pub(super) fn aborted(&self, named: Named) -> Tag {
        if let Some(tag) = self.tag_of(named.clone()) {
            return tag;
        }
        let tag = Tag {
            txn: self.new_txn_id(),
            session: 0,
            query: None,
            interactive: false,
        };
        named.label.set(&self.rt, tag.words());
        tag
    }

    /// Returns the tag `named` gives, `None` for a transaction its caller has not named.
    pub(super) fn tag_of(&self, named: Named) -> Option<Tag> {
        let Named { tag, label } = named;
        tag.or_else(|| self.holder(&label))
    }

    /// Returns the tag `label` gives, `None` while unset.
    fn holder(&self, label: &Label) -> Option<Tag> {
        label.get(&self.rt).map(Tag::of)
    }

    /// Count the call the calling thread makes among those that run until the returned guard
    /// drops, `None` when a call of the thread is counted.
    pub(crate) fn runs_call(&self) -> Option<RunsCall<'_, R>> {
        let since = self.rt.wall().duration_since(UNIX_EPOCH);
        let by = self.running_command();
        let mut c = self.calls.lock(&self.rt);
        let number = c.next;
        let Entry::Vacant(e) = c.calls.entry(self.rt.current()) else {
            return None;
        };
        e.insert(RunningCall {
            number,
            since: since.map_or(0, |d| saturated(d.as_micros())),
            by,
        });
        c.next += 1;
        Some(RunsCall(self))
    }

    /// Name the call the calling thread makes, if it is counted, as running `by`.
    pub(super) fn call_runs(&self, by: &'static str) {
        let mut c = self.calls.lock(&self.rt);
        if let Some(call) = c.calls.get_mut(&self.rt.current()) {
            call.by = Some(by);
        }
    }

    /// Returns the transactions open now, the first look of a row, and the calls running now when
    /// it `watches` calls.
    pub(crate) fn open_now(&self, watches: bool) -> StayingOpen {
        let txns = &self.session.txns;
        StayingOpen {
            since: self.rt.now(),
            running: txns.running(),
            labels: txns.held_labels(),
            calls: watches.then(|| {
                let c = self.calls.lock(&self.rt);
                c.calls.values().cloned().collect()
            }),
        }
    }

    /// Look again: keep of `open` the transactions open and the calls running still, or begin a new
    /// row with those of now when none is.
    ///
    /// Postcondition: `open` is empty only when no transaction is open and no call it watches runs.
    pub(crate) fn look_again(&self, open: &mut StayingOpen) {
        let now = self.open_now(open.calls.is_some());
        if let (Some(calls), Some(now)) = (&mut open.calls, &now.calls) {
            calls.retain_mut(|c| {
                let still = now.iter().find(|n| n.number == c.number);
                c.by = still.map_or(c.by, |n| n.by);
                still.is_some()
            });
        }
        open.running.retain(|x| now.running.contains(x));
        (open.labels).retain(|l| now.labels.iter().any(|n| Arc::ptr_eq(l, n)));
        if open.is_empty() {
            *open = now;
        }
    }

    /// Returns the id its caller knows each transaction of `open` by, of those it named.
    pub(crate) fn names(&self, open: &StayingOpen) -> BTreeSet<i64> {
        (open.labels.iter())
            .filter_map(|label| self.holder(label).map(Tag::txn))
            .collect()
    }

    /// Returns the interactive transaction each session has open, the first begun, by session.
    pub(super) fn open_transactions(&self) -> BTreeMap<u64, i64> {
        let mut open = BTreeMap::new();
        for label in self.session.txns.held_labels() {
            if let Some(t) = label.get(&self.rt).map(Tag::of)
                && t.interactive
            {
                open.entry(t.session).or_insert(t.txn);
            }
        }
        open
    }

    /// Returns the rows of `sys::horizons`: for each constructor relation holding versions no
    /// vacuum has freed, the holder of the first snapshot taken of those holding it back, when
    /// that snapshot is older than the transaction that last made one dead and its holder is
    /// named. No snapshot taken later is older.
    pub(super) fn horizon_rows(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::HORIZON, HORIZON)?;
        let mut rows = BTreeSet::new();
        for Dead {
            heap,
            below,
            keys: CtorKeys { relation, ctor },
        } in self.dead_by_ctor()?
        {
            let first = self.session.txns.first_hold(heap);
            let Some(first) = first.filter(|f| below.is_some_and(|b| f.xmin < b)) else {
                continue;
            };
            let Some(tag) = self.holder(&first.label) else {
                continue;
            };
            let since =
                (first.at.duration_since(UNIX_EPOCH)).map_or(0, |d| saturated(d.as_micros()));
            rows.insert(layout.row([
                relation,
                ctor,
                Val::Int(tag.txn),
                Val::Int(saturated(tag.session)),
                tag.query.map_or_else(Val::none, |q| Val::some(Val::Int(q))),
                Val::Instant(since),
            ]));
        }
        Ok(rows)
    }
}

/// The fields of a row of `sys::horizons`, in the order [`Database::horizon_rows`] gives them.
const HORIZON: [adtb_lang::ids::CatFieldId; 6] = [
    f::HORIZON_RELATION,
    f::HORIZON_CTOR,
    f::HORIZON_TXN,
    f::HORIZON_SESSION,
    f::HORIZON_QUERY,
    f::HORIZON_SINCE,
];

//! The bounded log of serialization failures that `sys::conflicts` shows.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::ids::{engine_ctor as k, engine_field as f};
use adtb_sys::lock::Lock;

use crate::exec::Val;
use crate::mvcc::{Cause, Conflict};
use crate::runtime::Runtime;
use crate::write::holders::Named;

use super::{Database, EngineRow, Error, Tag};

/// One serialization failure as it was logged.
struct Logged {
    aborted: Tag,
    /// The wall instant of the failure, in microseconds.
    at: i64,
    other: Option<Tag>,
    relation: Val,
    ctor: Val,
    cause: Cause,
}

#[derive(Default)]
pub(super) struct Conflicts {
    /// The failures kept, oldest first.
    rows: Lock<VecDeque<Logged>>,
    /// The rows kept at most.
    keep: AtomicU64,
}

impl<R: Runtime> Database<R> {
    /// Keep at most `rows` rows of `sys::conflicts`, dropping the oldest first.
    pub(crate) fn keep_conflicts(&self, rows: u64) {
        self.conflicts.keep.store(rows, Ordering::Relaxed);
        let mut kept = self.conflicts.rows.lock(&self.rt);
        while kept.len() as u64 > rows {
            kept.pop_front();
        }
    }

    /// Log the failure `c` of the transaction `tag` names, on the constructor relation whose
    /// keys are `relation` and `ctor`.
    pub(super) fn log_conflict(&self, tag: Tag, c: &Conflict, relation: Val, ctor: Val) {
        let keep = self.conflicts.keep.load(Ordering::Relaxed);
        if keep == 0 {
            return;
        }
        let labels: Vec<_> = {
            let ser = self.session.ser.lock(&self.rt);
            (c.with().iter()).filter_map(|x| ser.label(*x)).collect()
        };
        let other = labels.into_iter().find_map(|l| {
            self.tag_of(Named {
                tag: None,
                label: l,
            })
        });
        let row = Logged {
            aborted: tag,
            at: self.wall_micros(),
            other,
            relation,
            ctor,
            cause: c.cause(),
        };
        let mut kept = self.conflicts.rows.lock(&self.rt);
        kept.push_back(row);
        while kept.len() as u64 > keep {
            kept.pop_front();
        }
    }

    /// Returns the rows of `sys::conflicts`.
    pub(super) fn conflict_rows(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::CONFLICT, CONFLICT)?;
        let query = |q: Option<i64>| q.map_or_else(Val::none, |q| Val::some(Val::Int(q)));
        let kept = self.conflicts.rows.lock(&self.rt);
        Ok((kept.iter())
            .map(|l| {
                layout.row([
                    Val::Int(l.aborted.txn()),
                    Val::Instant(l.at),
                    query(l.aborted.query()),
                    (l.other).map_or_else(Val::none, |o| Val::some(Val::Int(o.txn()))),
                    query(l.other.and_then(Tag::query)),
                    l.relation.clone(),
                    l.ctor.clone(),
                    Val::text(".."),
                    Val::text(detail(l.cause)),
                ])
            })
            .collect())
    }
}

/// The fields of a row of `sys::conflicts`, in the order [`Database::log_conflict`] gives them.
const CONFLICT: [adtb_lang::ids::CatFieldId; 9] = [
    f::CONFLICTS_ABORTED,
    f::CONFLICTS_AT,
    f::CONFLICTS_ABORTED_QUERY,
    f::CONFLICTS_OTHER,
    f::CONFLICTS_OTHER_QUERY,
    f::CONFLICTS_RELATION,
    f::CONFLICTS_CTOR,
    f::CONFLICTS_KEYS,
    f::CONFLICTS_DETAIL,
];

/// Returns the text of `detail` for a failure of `cause`.
fn detail(cause: Cause) -> &'static str {
    match cause {
        Cause::ConcurrentWrite => "a version it writes changed before it took it",
        Cause::LaterCommit => "a row or key it writes was written by a later commit",
        Cause::RunningWrite => "a key it writes is written by a running transaction",
        Cause::Dangerous => {
            "a rw-antidependency completed a dangerous structure it was chosen to break"
        }
        Cause::Deadlock => "waiting would have closed a cycle of waits",
    }
}

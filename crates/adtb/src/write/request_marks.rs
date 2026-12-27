//! The rows of `sys::request_marks`, each a client's marks as `catalog::requests` holds them now.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::schema::ctor;

use crate::catalog::{self, engine_relation};
use crate::exec::Val;
use crate::runtime::Runtime;
use adtb_store::storage::Position;

use super::{Database, EngineRow, Error, Rot};

const REQUEST: [CatFieldId; 7] = [
    f::REQUEST_CLIENT,
    f::REQUEST_NUMBER,
    f::REQUEST_CALL,
    f::REQUEST_POSITION,
    f::REQUEST_ATTEMPTS,
    f::REQUEST_COMMITTED,
    f::REQUEST_REPLY,
];

const MARK: [CatFieldId; 4] = [
    f::REQUEST_MARK_ID,
    f::REQUEST_MARK_CLIENT,
    f::REQUEST_MARK_LOW,
    f::REQUEST_MARK_RECORDED,
];

/// How long the reply of a request is returned once it committed, in microseconds.
pub(super) struct Window(AtomicI64);

impl Default for Window {
    fn default() -> Window {
        Window(AtomicI64::new(i64::MAX))
    }
}

impl<R: Runtime> Database<R> {
    /// Return the reply of a request for `window` once it committed, from now on.
    pub(crate) fn keep_requests(&self, window: Duration) {
        let micros = i64::try_from(window.as_micros()).unwrap_or(i64::MAX);
        self.requests.0.store(micros, Ordering::Relaxed);
    }

    /// Returns the instant, in microseconds, of the oldest commit whose reply is returned now.
    pub(crate) fn requests_since(&self) -> i64 {
        (self.wall_micros()).saturating_sub(self.requests.0.load(Ordering::Relaxed))
    }

    /// Returns how often the expired records of requests are purged: a 24th of the window, so that
    /// a record is read about 24 times before it is, but no less than a second nor more than a day.
    pub(crate) fn requests_period(&self) -> Duration {
        let window = self.requests.0.load(Ordering::Relaxed).unsigned_abs();
        let (least, most) = (Duration::from_secs(1), Duration::from_secs(24 * 3600));
        (Duration::from_micros(window) / 24).clamp(least, most)
    }

    /// Wait until the commit at `at`, which a read found, is durable.
    pub(crate) fn wait_durable(&self, at: Position) {
        let ours = self.pager.position(at.lsn).epoch == at.epoch;
        // A restored row holds a position of the log it was dumped from.
        if ours && self.pager.durable() <= at.lsn && at.lsn < self.pager.appended() {
            self.pager.wait_durable(at.lsn);
        }
    }

    /// Returns a row of `sys::request_marks` for each client `catalog::requests` holds a row of,
    /// read now: the client id in lowercase hex, its low-water mark, one above the number of its
    /// row without a reply, else 0, and how many of its rows hold a reply. Keys follow the
    /// clients' order from 1.
    ///
    /// Fail with `Corrupt` naming a row of `catalog::requests` whose client, number or reply is
    /// not of its type.
    pub(super) fn request_marks(&self) -> Result<BTreeSet<Val>, Error> {
        let request = EngineRow::new(&self.schema, k::REQUEST, REQUEST)?;
        let mark = EngineRow::new(&self.schema, k::REQUEST_MARK, MARK)?;
        let rel = engine_relation(&self.schema, engine_rel::REQUESTS);
        let tx = self.begin_untracked()?;
        let rows = self.relation_rows(&tx, rel, None);
        self.end_untracked(tx);
        let clients = marks(&request, &rows?)?;
        Ok((1..)
            .zip(clients)
            .map(|(id, (client, Marks { low, recorded }))| {
                let hex: String = client.iter().map(|b| format!("{b:02x}")).collect();
                mark.row([
                    Val::Int(id),
                    Val::Text(hex.into()),
                    Val::Int(low),
                    Val::Int(recorded),
                ])
            })
            .collect())
    }
}

/// A client's low-water mark and how many of its rows hold a reply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Marks {
    low: i64,
    recorded: i64,
}

/// Returns, for each client `rows` of `catalog::requests` hold, its low-water mark and how many
/// of its rows hold a reply.
///
/// Fail with `Corrupt` naming the first row whose client, number or reply is not of its type.
fn marks(request: &EngineRow<7>, rows: &[Val]) -> Result<BTreeMap<Vec<u8>, Marks>, Rot> {
    let mut clients: BTreeMap<Vec<u8>, Marks> = BTreeMap::new();
    for row in rows {
        let replied = |reply: &Val| match reply {
            Val::Ctor(c, fields) if *c == ctor::SOME => {
                matches!(fields.as_ref(), [Val::Bytes(_)]).then_some(true)
            }
            reply => (*reply == Val::none()).then_some(false),
        };
        let (Some(Val::Bytes(client)), Some(Val::Int(number)), Some(replied)) = (
            request.get(row, 0),
            request.get(row, 1),
            request.get(row, 6).and_then(replied),
        ) else {
            return Err(Rot::Catalog(catalog::Rot::CatalogRow {
                row: "catalog::requests".into(),
                detail: format!("is {row}, whose client, number or reply is not of its type"),
            }));
        };
        let Marks { low, recorded } = clients.entry(client.to_vec()).or_default();
        if replied {
            *recorded += 1;
        } else {
            *low = (*low).max(number.saturating_add(1));
        }
    }
    Ok(clients)
}

#[cfg(test)]
#[path = "tests/request_marks.rs"]
mod tests;

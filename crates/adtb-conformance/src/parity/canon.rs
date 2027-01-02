//! The outcomes of a run in a form the other run shares: each key `uuidv7` generates by a label
//! that every renaming of the run's generated keys gives alike, each instant by its rank among
//! those the run's outcomes hold, each transaction id an error names by
//! the order it first appears in, and each position an error names by its rank among the commit
//! positions the run's operations reported. The two runs read the clock at other times and draw
//! other ids, which promise no order among themselves, and the server's audit rows of the wire run's calls commit where the in-process
//! run does not, so these compare by label or order and not by value. A key both
//! runs observed, or that the case's text states, was given, not generated, and compares by value. The time an operator of an explain
//! analyze took is measured apart in each run and is left out.

use std::collections::{BTreeMap, BTreeSet};

use adtb_wire::wire::{self, Limits, Reader, ResultType, Value};

use super::{Item, Observed, Outcome, Pos, hex};
use crate::trace::json;

/// The constructor ids of `RejectReason`'s `Violated` and `RetryReason`'s `Serialization`.
const VIOLATED: u64 = 66;
const SERIALIZATION: u64 = 59;

/// The constructor ids of the `RejectReason`s that name positions, with how many each names.
const POSITIONED: [(u64, usize); 5] = [(93, 1), (94, 1), (95, 1), (475, 2), (497, 1)];

/// A `Uuid` as the wire holds it.
type Uuid = [u8; 16];

/// Where a row was observed: the index of its operation, and of its result there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    operation: usize,
    item: usize,
}

/// Returns the `Uuid`s `text` states, each in its hyphenated form.
pub(super) fn stated(text: &str) -> BTreeSet<Uuid> {
    (0..text.len())
        .filter_map(|at| text.get(at..at + 36))
        .filter(|word| word.as_bytes()[8] == b'-')
        .filter_map(adtb_lang::textual::parse_uuid)
        .filter_map(|bytes| bytes.try_into().ok())
        .collect()
}

/// Returns the `Uuid`s the outcomes of `observed` hold.
pub(super) fn uuids(observed: &[Observed]) -> BTreeSet<Uuid> {
    let mut seen = Seen::default();
    for o in observed {
        read(&o.outcome).values(&mut |_, v| seen.collect(v));
    }
    seen.uuids
}

/// Returns `observed` with each row and each error value in canonical form, each position an
/// error names by `rank` and each `Uuid` but those `given` by a label.
pub(super) fn canonical(
    observed: &[Observed],
    given: &BTreeSet<Uuid>,
    rank: &dyn Fn(Pos) -> u64,
) -> Vec<Observed> {
    let read: Vec<Read> = observed.iter().map(|o| read(&o.outcome)).collect();
    let mut rows = Vec::new();
    for (at, r) in read.iter().enumerate() {
        r.values(&mut |item, v| {
            rows.push((
                Place {
                    operation: at,
                    item,
                },
                v,
            ));
        });
    }
    let mut ranks = Ranks::of(&rows, given);
    observed
        .iter()
        .zip(read)
        .map(|(o, r)| Observed {
            line: o.line,
            op: o.op,
            outcome: r.canon(&o.outcome, &mut ranks, rank),
        })
        .collect()
}

/// The values an outcome holds, read.
enum Read {
    Rows(Vec<Option<Vec<Value>>>),
    Error(Option<Refusal>),
    Other,
}

/// An error value read: its tags, its report's rows for `Violated`, and the bytes it does not
/// read.
struct Refusal {
    class: u64,
    reason: u64,
    /// `Violated`'s constraint, or `Serialization`'s transaction id.
    head: Option<String>,
    txn: Option<i64>,
    positions: Vec<Pos>,
    rows: Vec<Value>,
    rest: Vec<u8>,
}

fn read(o: &Outcome) -> Read {
    match o {
        Outcome::Done { items, .. } => Read::Rows(items.iter().map(rows).collect()),
        Outcome::Failed { value, .. } => Read::Error(refusal(value)),
        _ => Read::Other,
    }
}

/// The `RejectReason`s a Hello's bind is refused with, by constructor id and the name of the
/// refusal before Ready.
const BIND: [(u64, &str); 7] = [
    (72, "Denied"),
    (86, "UnknownBundle"),
    (87, "VersionMismatch"),
    (88, "Retired"),
    (89, "BundleExpired"),
    (91, "BundleSuperseded"),
    (342, "CatalogMismatch"),
];

/// Returns whether `p`, an outcome in process, and `w`, one over the wire, are one refusal of a
/// call's bundle: the call refused in process, and the Hello binding the fresh connection the
/// call goes over refused with the same reason, which carries no field.
pub(super) fn refused_at_bind(p: &Outcome, w: &Outcome) -> bool {
    let (Outcome::Failed { value, .. }, Outcome::Unbound(name)) = (p, w) else {
        return false;
    };
    refusal(value)
        .is_some_and(|r| r.class == 50 && BIND.iter().any(|(id, n)| *id == r.reason && n == name))
}

/// Returns the error `value` encodes, with the names of its constructors and fields.
fn named(value: &[u8]) -> Option<String> {
    let error = json::error_type().ok()?;
    let read = json::values(&[error], value)?.pop()?;
    Some(json::value(error, &read)?.to_string())
}

fn limits(bytes: &[u8]) -> Limits {
    Limits {
        bytes: bytes.len(),
        items: bytes.len().saturating_add(1),
    }
}

/// Returns the rows of `item` read at its type, or `None` when they do not read.
fn rows(item: &Item) -> Option<Vec<Value>> {
    let ty = match (&item.ty, &item.result_type) {
        (Some(t), _) => t.clone(),
        (None, Some(body)) => {
            let mut r = Reader::new(body, limits(body));
            ResultType::read(&mut r).ok()?.ty
        }
        (None, None) => return None,
    };
    item.rows
        .iter()
        .map(|row| {
            let mut r = Reader::new(row, limits(row));
            let v = wire::decode(&ty, &mut r).ok()?;
            r.finish().ok()?;
            Some(v)
        })
        .collect()
}

fn refusal(value: &[u8]) -> Option<Refusal> {
    let mut r = Reader::new(value, limits(value));
    let class = r.uvarint().ok()?;
    let reason = r.uvarint().ok()?;
    let (mut head, mut txn, mut rows, mut positions) = (None, None, Vec::new(), Vec::new());
    if reason == VIOLATED {
        head = Some(r.text().ok()?.to_owned());
        let report = r.bytes().ok()?;
        let mut rr = Reader::new(report, limits(report));
        let ty = ResultType::read(&mut rr).ok()?.ty;
        let n = rr.uvarint().ok()?;
        for _ in 0..n {
            rows.push(wire::decode(&ty, &mut rr).ok()?);
        }
        rr.finish().ok()?;
    } else if class == 49 && reason == SERIALIZATION {
        txn = Some(r.i64().ok()?);
    } else if let Some((_, n)) = POSITIONED.iter().find(|(id, _)| *id == reason) {
        for _ in 0..*n {
            positions.push(Pos {
                epoch: r.u64().ok()?,
                lsn: r.u64().ok()?,
                history: r.u64().ok()?,
            });
        }
    }
    Some(Refusal {
        class,
        reason,
        head,
        txn,
        positions,
        rows,
        rest: r.remaining().to_vec(),
    })
}

impl Read {
    /// Call `f` on each row, with the index of its result.
    fn values<'a>(&'a self, f: &mut dyn FnMut(usize, &'a Value)) {
        match self {
            Read::Rows(items) => {
                for (n, item) in items.iter().enumerate() {
                    item.iter().flatten().for_each(|v| f(n, v));
                }
            }
            Read::Error(Some(e)) => e.rows.iter().for_each(|v| f(0, v)),
            Read::Error(None) | Read::Other => {}
        }
    }

    fn canon(&self, o: &Outcome, ranks: &mut Ranks, rank: &dyn Fn(Pos) -> u64) -> Outcome {
        match (self, o) {
            (
                Read::Rows(read),
                Outcome::Done {
                    items,
                    completion,
                    attempts,
                },
            ) => Outcome::Done {
                items: items
                    .iter()
                    .zip(read)
                    .map(|(item, read)| Item {
                        rows: match read {
                            Some(vs) => vs.iter().map(|v| ranks.canon(v).into_bytes()).collect(),
                            None => item.rows.iter().map(|r| hex(r).into_bytes()).collect(),
                        },
                        ty: None,
                        ..item.clone()
                    })
                    .collect(),
                completion: *completion,
                attempts: *attempts,
            },
            (Read::Error(Some(e)), Outcome::Failed { value: raw, .. }) => {
                let mut rows: Vec<String> = e.rows.iter().map(|v| ranks.canon(v)).collect();
                rows.sort();
                let txn = e.txn.map(|t| ranks.txn(t));
                let at: Vec<u64> = e.positions.iter().map(|p| rank(*p)).collect();
                let value = format!(
                    "{} {} {:?} txn {txn:?} at {at:?} [{}] {}",
                    e.class,
                    e.reason,
                    e.head,
                    rows.join(", "),
                    hex(&e.rest)
                );
                Outcome::Failed {
                    value: value.into_bytes(),
                    shown: named(raw).unwrap_or_else(|| hex(raw)),
                }
            }
            (_, o) => o.clone(),
        }
    }
}

#[derive(Default)]
struct Seen {
    uuids: BTreeSet<Uuid>,
    instants: BTreeSet<i64>,
}

impl Seen {
    fn collect(&mut self, v: &Value) {
        match v {
            Value::Uuid(b) => {
                self.uuids.insert(*b);
            }
            Value::Instant(n) => {
                self.instants.insert(*n);
            }
            Value::Record(vs) | Value::Set(vs) | Value::Ctor { fields: vs, .. } => {
                vs.iter().for_each(|v| self.collect(v));
            }
            _ => {}
        }
    }
}

struct Ranks {
    /// The label of each generated key, no two alike once [`Ranks::of`] returns.
    labels: BTreeMap<Uuid, usize>,
    /// The key [`Ranks::canon`] prints apart from every label.
    marked: Option<Uuid>,
    instants: Vec<i64>,
    txns: Vec<i64>,
}

impl Ranks {
    /// Returns the ranks of what `rows` hold, each `Uuid` but those `given` labelled by the rows
    /// it stands in and never by its value.
    fn of(rows: &[(Place, &Value)], given: &BTreeSet<Uuid>) -> Ranks {
        let mut seen = Seen::default();
        rows.iter().for_each(|(_, v)| seen.collect(v));
        let mut ranks = Ranks {
            labels: (seen.uuids.difference(given)).map(|u| (*u, 0)).collect(),
            marked: None,
            instants: seen.instants.into_iter().collect(),
            txns: Vec::new(),
        };
        loop {
            let labels = ranks.refine(rows);
            let mut held = BTreeSet::new();
            let twins: Vec<usize> = (ranks.labels.values().copied())
                .filter(|l| !held.insert(*l))
                .collect();
            let Some(least) = twins.into_iter().min() else {
                return ranks;
            };
            let twin = ranks.labels.values_mut().find(|l| **l == least);
            *twin.expect("a key holds the label") = labels;
        }
    }

    /// Part the keys of one label that stand in unlike rows until none do. Returns how many
    /// labels there are, each below that.
    fn refine(&mut self, rows: &[(Place, &Value)]) -> usize {
        let mut labels = self.labels.values().collect::<BTreeSet<_>>().len();
        loop {
            let mut stands: BTreeMap<Uuid, (usize, Vec<String>)> =
                (self.labels.iter().map(|(u, l)| (*u, (*l, Vec::new())))).collect();
            for (place, row) in rows {
                let mut seen = Seen::default();
                seen.collect(row);
                for u in seen.uuids {
                    if let Some((_, at)) = stands.get_mut(&u) {
                        self.marked = Some(u);
                        at.push(format!(
                            "({}, {}) {}",
                            place.operation,
                            place.item,
                            self.canon(row)
                        ));
                    }
                }
            }
            self.marked = None;
            stands.values_mut().for_each(|(_, at)| at.sort());
            let unlike: BTreeSet<_> = stands.values().cloned().collect();
            let unlike: Vec<_> = unlike.into_iter().collect();
            for (u, at) in &stands {
                let label = unlike.binary_search(at).expect("each key stands somewhere");
                self.labels.insert(*u, label);
            }
            if unlike.len() == labels {
                return labels;
            }
            labels = unlike.len();
        }
    }

    fn txn(&mut self, t: i64) -> usize {
        match self.txns.iter().position(|x| *x == t) {
            Some(i) => i,
            None => {
                self.txns.push(t);
                self.txns.len() - 1
            }
        }
    }

    /// Returns `v` printed with each generated key by its label, each instant by its rank and each
    /// set's elements sorted.
    fn canon(&self, v: &Value) -> String {
        match v {
            Value::Uuid(b) if self.marked == Some(*b) => "uuid here".into(),
            Value::Uuid(b) => match self.labels.get(b) {
                Some(label) => format!("uuid#{label}"),
                None => format!("uuid {}", hex(b)),
            },
            Value::Instant(n) => {
                format!(
                    "instant#{}",
                    self.instants.binary_search(n).unwrap_or(usize::MAX)
                )
            }
            Value::Text(t) => format!("{:?}", Value::Text(unmeasured(t))),
            Value::Record(vs) => format!("({})", self.all(vs).join(", ")),
            Value::Ctor { tag, fields } => format!("{tag}({})", self.all(fields).join(", ")),
            Value::Set(vs) => {
                let mut each = self.all(vs);
                each.sort();
                format!("{{{}}}", each.join(", "))
            }
            v => format!("{v:?}"),
        }
    }

    fn all(&self, vs: &[Value]) -> Vec<String> {
        vs.iter().map(|v| self.canon(v)).collect()
    }
}

/// Returns `text` with the time of each operator an explain analyze document or its text form
/// states replaced by `_`.
fn unmeasured(text: &str) -> String {
    let document = masked(text, "\"time_us\": ", "");
    let lines = document.split_inclusive('\n').map(|line| {
        if line.trim_start().starts_with("actual rows ") {
            masked(line, " time ", "us")
        } else {
            line.to_owned()
        }
    });
    lines.collect()
}

/// Returns `text` with each run of digits between `mark` and `unit` replaced by `_`.
fn masked(text: &str, mark: &str, unit: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(mark) {
        let (head, after) = rest.split_at(at + mark.len());
        out.push_str(head);
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        rest = after;
        if digits > 0 && after[digits..].starts_with(unit) {
            out.push('_');
            rest = &after[digits..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
#[path = "tests/canon.rs"]
mod tests;

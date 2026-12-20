//! The outcomes of a run in a form the other run shares: each key `uuidv7` generates and each
//! instant by its rank among those the run's outcomes hold, and each transaction id an error
//! names by the order it first appears in. The two runs read the clock at other times and draw
//! other ids, so these compare by order and not by value.

use std::collections::BTreeSet;

use adtb_wire::wire::{self, Limits, Reader, ResultType, Value};

use super::{Item, Observed, Outcome, hex};

/// The constructor ids of `RejectReason`'s `Violated` and `RetryReason`'s `Serialization`.
const VIOLATED: u64 = 66;
const SERIALIZATION: u64 = 59;

/// Returns `observed` with each row and each error value in canonical form.
pub(super) fn canonical(observed: &[Observed]) -> Vec<Observed> {
    let mut seen = Seen::default();
    let read: Vec<Read> = observed.iter().map(|o| read(&o.outcome)).collect();
    for r in &read {
        r.values(&mut |v| seen.collect(v));
    }
    let ranks = Ranks {
        uuids: seen.uuids.into_iter().collect(),
        instants: seen.instants.into_iter().collect(),
        txns: Vec::new(),
    };
    let mut ranks = ranks;
    observed
        .iter()
        .zip(read)
        .map(|(o, r)| Observed {
            line: o.line,
            op: o.op,
            outcome: r.canon(&o.outcome, &mut ranks),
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
    let (mut head, mut txn, mut rows) = (None, None, Vec::new());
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
    }
    Some(Refusal {
        class,
        reason,
        head,
        txn,
        rows,
        rest: r.remaining().to_vec(),
    })
}

impl Read {
    fn values(&self, f: &mut dyn FnMut(&Value)) {
        match self {
            Read::Rows(items) => items.iter().flatten().flatten().for_each(f),
            Read::Error(Some(e)) => e.rows.iter().for_each(f),
            Read::Error(None) | Read::Other => {}
        }
    }

    fn canon(&self, o: &Outcome, ranks: &mut Ranks) -> Outcome {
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
            (Read::Error(Some(e)), Outcome::Failed { shown, .. }) => {
                let mut rows: Vec<String> = e.rows.iter().map(|v| ranks.canon(v)).collect();
                rows.sort();
                let txn = e.txn.map(|t| ranks.txn(t));
                let value = format!(
                    "{} {} {:?} txn {txn:?} [{}] {}",
                    e.class,
                    e.reason,
                    e.head,
                    rows.join(", "),
                    hex(&e.rest)
                );
                Outcome::Failed {
                    value: value.into_bytes(),
                    shown: shown.clone(),
                }
            }
            (_, o) => o.clone(),
        }
    }
}

#[derive(Default)]
struct Seen {
    uuids: BTreeSet<[u8; 16]>,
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
    uuids: Vec<[u8; 16]>,
    instants: Vec<i64>,
    txns: Vec<i64>,
}

impl Ranks {
    fn txn(&mut self, t: i64) -> usize {
        match self.txns.iter().position(|x| *x == t) {
            Some(i) => i,
            None => {
                self.txns.push(t);
                self.txns.len() - 1
            }
        }
    }

    /// Returns `v` printed with each generated key and instant by its rank and each set's
    /// elements sorted.
    fn canon(&self, v: &Value) -> String {
        match v {
            Value::Uuid(b) => format!("uuid#{}", self.uuids.binary_search(b).unwrap_or(usize::MAX)),
            Value::Instant(n) => {
                format!(
                    "instant#{}",
                    self.instants.binary_search(n).unwrap_or(usize::MAX)
                )
            }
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

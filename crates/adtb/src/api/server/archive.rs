//! The commands `archive audit`, which writes a prefix of `catalog::audit` and the ledger that
//! covers it to a file, then removes them, and `ledger digest`, which exports the head digest.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_file::{After, Refused, Undone};
use adtb_lang::check::Command;
use adtb_lang::types::{Base, Fields, Ty};

use crate::catalog::{At, Descriptor, LedgerRead, Seal};
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Local, Recorded, either};

use super::super::command::Running;
use super::super::dump::{Rows, sections_text};
use super::super::ledger::{Digest, by_seq, last_export, last_truncate, ledger_text, unsealable};
use super::super::statements::Refusal;
use super::super::text::{DynRows, rows};
use super::super::{Entered, Error, OWNER_ROLE, TxnId};
use super::store::Changes;
use super::tables::{CommitBy, Tables};

/// What `archive audit through n` removes: the `seq` of each row, the descriptor of each entry
/// those rows make up, the seals of the blocks numbered below the first that keeps a row with the
/// descriptors they count, and the head digest of the last block whose seal has left.
#[derive(Debug, PartialEq, Eq)]
struct Cut {
    rows: BTreeSet<i64>,
    entries: Vec<Descriptor>,
    closed: Vec<Seal>,
    counted: Vec<Descriptor>,
    head: Option<Digest>,
}

/// The least and the greatest `seq` of an entry.
#[derive(Clone, Copy)]
struct SeqSpan {
    lo: i64,
    hi: i64,
}

fn span(d: &Descriptor) -> SeqSpan {
    let lo = d.seqs.iter().copied().min().unwrap_or(i64::MAX);
    let hi = d.seqs.iter().copied().max().unwrap_or(i64::MIN);
    SeqSpan { lo, hi }
}

fn at(p: At) -> String {
    format!("{}/{}", p.epoch, p.lsn)
}

/// The latest `Export` row of `catalog::audit`: its `seq` and the head digest it holds.
type Exported = Option<(i64, Digest)>;

/// Returns what `archive audit through n` removes from `ledger` and the rows numbered `present`,
/// the latest `Truncate` row stating `truncated` as its `through` and naming the head digest
/// `anchor`, and the latest `Export` row `exported`.
///
/// Fail with the reason it is refused: when no row through `n` is left, when an entry holds rows
/// on both sides of `n`, naming the greatest number below `n` that splits none, when a row
/// through `n` lies in no entry, in an entry no seal covers or in a block numbered past the one
/// `exported` names, naming that export, or with none exported, and when a sealed block does not
/// count the entries the ledger holds of it.
fn cut(
    n: i64,
    ledger: &LedgerRead,
    present: &BTreeSet<i64>,
    truncated: Option<i64>,
    anchor: Option<Digest>,
    exported: Exported,
) -> Result<Cut, String> {
    let rows: BTreeSet<i64> = present.range(..=n).copied().collect();
    if rows.is_empty() {
        let done = truncated.map_or(String::new(), |t| {
            format!("; rows through {t} are archived")
        });
        return Err(format!(
            "no row of catalog::audit through {n} is left{done}"
        ));
    }
    let splits = |m: i64| {
        (ledger.descriptors.iter())
            .map(span)
            .filter(|&SeqSpan { lo, hi }| lo <= m && m < hi)
            .map(|SeqSpan { lo, .. }| lo)
            .min()
    };
    if splits(n).is_some() {
        let mut below = n - 1;
        while let Some(lo) = splits(below) {
            below = lo - 1;
        }
        return Err(format!(
            "`archive audit through {n}` splits the rows of one commit; the greatest number \
             below {n} that splits none is {below}"
        ));
    }
    let mut seals: Vec<&Seal> = ledger.seals.iter().collect();
    seals.sort_by_key(|s| s.number);
    let block =
        |d: &Descriptor| (seals.iter()).find(|s| s.first <= d.position && d.position <= s.last);
    let named: BTreeMap<i64, &Descriptor> = (ledger.descriptors.iter())
        .flat_map(|d| d.seqs.iter().map(move |&s| (s, d)))
        .collect();
    let mut entries: Vec<Descriptor> = Vec::new();
    for seq in &rows {
        let Some(d) = named.get(seq) else {
            return Err(format!(
                "row {seq} of catalog::audit lies in no entry of the ledger"
            ));
        };
        let Some(sealed) = block(d) else {
            return Err(format!(
                "row {seq} of catalog::audit lies in the entry of the commit at {}, which no \
                 sealed block holds yet",
                at(d.position)
            ));
        };
        match exported {
            None => {
                return Err(format!(
                    "row {seq} of catalog::audit lies in block {}, and no digest of the ledger \
                     has been exported",
                    sealed.number
                ));
            }
            Some((export, e)) if sealed.number > e.number => {
                return Err(format!(
                    "row {seq} of catalog::audit lies in block {}, past block {}, whose digest \
                     the last export, row {export} of catalog::audit, holds",
                    sealed.number, e.number
                ));
            }
            Some(_) => {}
        }
        if !entries.contains(d) {
            entries.push((*d).clone());
        }
    }
    entries.sort_by_key(|d| d.position);
    let mut head = anchor;
    let (mut closed, mut counted) = (Vec::new(), Vec::new());
    for s in seals {
        let held: Vec<&Descriptor> = (ledger.descriptors.iter())
            .filter(|d| s.first <= d.position && d.position <= s.last)
            .collect();
        if held.len() != s.entries.len() {
            return Err(format!(
                "block {} counts {} entries and the ledger holds {} of it",
                s.number,
                s.entries.len(),
                held.len()
            ));
        }
        if held.iter().any(|d| span(d).hi > n) {
            break;
        }
        head = Some(Digest::of(s));
        closed.push(s.clone());
        counted.extend(held.into_iter().cloned());
    }
    Ok(Cut {
        rows,
        entries,
        closed,
        counted,
        head,
    })
}

impl<R: Runtime> Entered<'_, R> {
    /// Run `c` when it is `archive audit` or `ledger digest`, of the text of `run`. Returns its
    /// rows, `None` for any other command.
    pub(in super::super) fn archive_command(
        &self,
        id: TxnId,
        run: Running<'_>,
        c: &Command,
        local: &mut Local,
        bounds: &Bounds,
    ) -> Option<Result<DynRows, Refusal>> {
        let role = (run.p.issuer.as_ref()).map_or(OWNER_ROLE, |i| i.role.as_str());
        let by = CommitBy {
            role,
            caller: run.p.caller(),
            origin: &run.p.audit,
        };
        let (through, path) = match c {
            Command::ArchiveAudit { through, path } => (through, path),
            Command::LedgerDigest => {
                return Some(self.export_digest(by, run.grant).map_err(Refusal::own));
            }
            _ => return None,
        };
        let through = match self.value_of(run, *through, local, bounds.clone()) {
            Ok(Val::Int(n)) => n,
            Ok(other) => {
                let what = format!("`archive audit through` takes an I64, not {other}");
                return Some(Err(Refusal::own(Error::invalid(what))));
            }
            Err(e) => return Some(Err(self.met(id, e))),
        };
        let archived = self
            .sealer
            .excluding(|| self.archive(through, path, by, run.grant, bounds.confined));
        Some(archived.map_err(Refusal::own))
    }

    /// Archive to `path` the rows of `catalog::audit` through `n` and the ledger that covers
    /// them, then remove them and record it as `by`, in a transaction of its own under the call's
    /// `grant`. Returns the command's row.
    ///
    /// Postconditions:
    /// - The file appears at `path` only once the transaction commits, written beside it first.
    /// - When the transaction does not commit, the file written beside `path` is removed.
    fn archive(
        &self,
        n: i64,
        path: &str,
        by: CommitBy<'_>,
        grant: &Arc<exec::Grant>,
        confined: bool,
    ) -> Result<DynRows, Error> {
        if let Some(stopped) = self.audit_unwritable() {
            return Err(stopped);
        }
        let id = self.txn_id();
        let tx = self.begin(id)?;
        let failed = |e: write::Error| self.write_error(id, e);
        let done = (|| {
            let t = Tables::new(self.schema(), id, None);
            let stored = self
                .db
                .relation_rows(&tx, t.audit_relation(), None)
                .map_err(failed)?;
            let ledger = self.db.ledger_seen(&tx).map_err(failed)?;
            let schema = self.schema();
            let by_seq = by_seq(&stored);
            let last = last_truncate(&stored);
            let anchor = match last {
                None | Some((_, [])) => None,
                Some((_, bytes)) => Some(head_digest(bytes, "Truncate")?),
            };
            let exported = match last_export(&stored) {
                None => None,
                Some((seq, bytes)) => Some((seq, head_digest(bytes, "Export")?)),
            };
            let present = by_seq.keys().copied().collect();
            let truncated = last.map(|(t, _)| t);
            let cut =
                cut(n, &ledger, &present, truncated, anchor, exported).map_err(Error::invalid)?;
            let archived: BTreeSet<Val> = (cut.rows.iter())
                .filter_map(|s| by_seq.get(s).map(|&v| v.clone()))
                .collect();
            let filed = LedgerRead {
                descriptors: cut.entries.clone(),
                seals: cut.closed.clone(),
            };
            let section: Rows = [(t.audit_relation(), archived.clone())].into();
            let mut text = sections_text(&self.envelope()?, schema, &section);
            text.push_str(&ledger_text(&filed));
            let digest = cut.head.map_or(Vec::new(), |h| h.bytes());
            let mut changes = Changes::default();
            for row in archived {
                changes.delete(t.audit_relation(), row);
            }
            t.audit_truncate(
                self,
                &mut changes,
                by,
                n,
                &digest,
                self.db.reached(&tx).into(),
            )?;
            changes
                .apply(self, &tx, Some(grant), self.waited())
                .map_err(failed)?;
            let gone = LedgerRead {
                descriptors: cut.counted,
                seals: cut.closed,
            };
            self.db.remove_ledger(&tx, &gone).map_err(failed)?;
            Ok((digest, text, changes.by))
        })();
        let (digest, text, by) = match done {
            Ok(done) => done,
            Err(e) => return Err(either(self.abandon(id, tx, || e))),
        };
        let mut insert = self.commit_insert(id, by, Some(grant), self.waited());
        let mut held = Some(tx);
        let placed = (self.db.files()).write_after(path, text.as_bytes(), confined, || {
            let tx = held.take().expect("a write runs its commit at most once");
            self.db
                .commit(tx, Recorded::By(&mut insert))
                .map(drop)
                .map_err(failed)
        });
        if let Err(after) = placed {
            let e = self.unarchived(path, after);
            return Err(match held {
                Some(tx) => either(self.abandon(id, tx, || e)),
                None => e,
            });
        }
        let ty = Ty::Record(Fields::new([
            ("digest".into(), Ty::Base(Base::Bytes)),
            ("through".into(), Ty::Base(Base::I64)),
        ]));
        let row = Val::record(vec![Val::Bytes(digest.into()), Val::Int(n)]);
        Ok(rows(self.schema(), ty, vec![row]))
    }

    /// Export the head digest of the last sealed block, or of the latest `Truncate` row when no
    /// seal is left, and record the export as `by` in an `Export` row, in a transaction of its
    /// own under the call's `grant`. Returns the command's row.
    ///
    /// Fail, before anything is written, with `Storage` naming the entry and the row when an
    /// entry past the head cannot be sealed, and with `Invalid` when there is no head.
    fn export_digest(&self, by: CommitBy<'_>, grant: &Arc<exec::Grant>) -> Result<DynRows, Error> {
        if let Some(stopped) = self.audit_unwritable() {
            return Err(stopped);
        }
        let id = self.txn_id();
        let tx = self.begin(id)?;
        let failed = |e: write::Error| self.write_error(id, e);
        let done = (|| {
            let t = Tables::new(self.schema(), id, None);
            let ledger = self.db.ledger_seen(&tx).map_err(failed)?;
            let stored = (self.db)
                .relation_rows(&tx, t.audit_relation(), None)
                .map_err(failed)?;
            let head = match ledger.seals.iter().max_by_key(|s| s.number) {
                Some(last) => Some(Digest::of(last)),
                None => match last_truncate(&stored) {
                    None | Some((_, [])) => None,
                    Some((_, bytes)) => Some(head_digest(bytes, "Truncate")?),
                },
            };
            unsealable(self.schema(), &stored, &ledger, head.map(|h| h.last)).map_err(failed)?;
            let Some(head) = head else {
                return Err(Error::invalid(
                    "no block of the ledger is sealed, so it has no digest to export",
                ));
            };
            let digest = head.bytes();
            let mut changes = Changes::default();
            t.audit_export(self, &mut changes, by, &digest)?;
            changes
                .apply(self, &tx, Some(grant), self.waited())
                .map_err(failed)?;
            Ok((digest, changes.by))
        })();
        let (digest, by) = match done {
            Ok(digest) => digest,
            Err(e) => return Err(either(self.abandon(id, tx, || e))),
        };
        let mut insert = self.commit_insert(id, by, Some(grant), self.waited());
        let recorded = Recorded::By(&mut insert);
        self.db.commit(tx, recorded).map_err(failed)?;
        let ty = Ty::Record(Fields::new([("digest".into(), Ty::Base(Base::Bytes))]));
        let row = Val::record(vec![Val::Bytes(digest.into())]);
        Ok(rows(self.schema(), ty, vec![row]))
    }

    /// Returns the failure of an archive to `path` that placed no file there, as `after` states:
    /// the refusal of the write, the commit's failure, or, once the archive committed, the
    /// failure to rename its file, naming where the file is.
    fn unarchived(&self, path: &str, after: After<Error, Refused>) -> Error {
        let refusal = |refused: Refused, left: Option<&str>| match refused {
            Refused::Outside(_) => self.write_error(
                TxnId::NONE,
                write::Error::Denied(format!("path `{path}` is outside export_roots")),
            ),
            Refused::Unreadable(detail) => self.write_error(
                TxnId::NONE,
                write::Error::Exec(exec::Error::Rejected {
                    source: path.to_owned(),
                    line: 0,
                    detail: match left {
                        Some(staged) => {
                            format!("{detail}; the file written as `{staged}` is left")
                        }
                        None => detail,
                    },
                }),
            ),
        };
        match after {
            After::Undone(Undone::Write(r)) => refusal(r, None),
            After::Left {
                undone: Undone::Write(r),
                staged,
            } => refusal(r, Some(&staged)),
            After::Undone(Undone::Commit(e))
            | After::Left {
                undone: Undone::Commit(e),
                ..
            } => e,
            After::Unplaced { error, staged } => {
                let why = match error {
                    Refused::Outside(_) => format!("path `{path}` is outside export_roots"),
                    Refused::Unreadable(detail) => detail,
                };
                Error::invalid(format!(
                    "the archive committed, but its file was not renamed to `{path}`: {why}; \
                     it is `{staged}`"
                ))
            }
        }
    }
}

/// Returns the head digest `bytes` hold, the `digest` of the latest row of constructor `ctor` of
/// `catalog::audit`.
///
/// Fail with `Invalid` when they hold none.
fn head_digest(bytes: &[u8], ctor: &str) -> Result<Digest, Error> {
    Digest::read(bytes).ok_or_else(|| {
        Error::invalid(format!(
            "the latest `{ctor}` row of catalog::audit names no head digest"
        ))
    })
}

#[cfg(test)]
#[path = "tests/archive.rs"]
mod tests;

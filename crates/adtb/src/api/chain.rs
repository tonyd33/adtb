//! `ledger verify`: recompute the chain of the ledger from the rows of `catalog::audit` and the
//! ledger of a file and of its audit archives, and compare it with an exported head digest.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::engine_rel;
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_store::storage::{self, Pager};

use crate::catalog::{
    At, AuditRow, COMMIT_POSITION, Catalog, Codec, Descriptor, LedgerRead, Seal, SealedEntry,
};
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write;

use super::backup::CATALOG_VERSION;
use super::cause::{corrupt, unarmed};
use super::dump::sections;
use super::entered::Enters;
use super::failed_open::failed_create;
use super::ledger::{
    Digest, Truncated, block_hash, by_seq, entry_hash, last_truncate, merkle_root,
    read_ledger_text, rows_hash, truncates,
};
use super::sized::Sized;
use super::{Database, Entered, Error, OpenError, TxnId, VerifyFileError, migrate, setup_of};

/// What a verify of a ledger answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LedgerVerified {
    /// A line for each finding, none when the ledger verifies.
    pub findings: Vec<String>,
    /// How many rows of `catalog::audit` belong to entries no block at or before the digest's
    /// holds. The digest vouches for none of them, whatever they state.
    pub unvouched: usize,
}

/// What a verify reads of one file: the rows of `catalog::audit` and the ledger.
#[derive(Clone, Debug)]
pub(crate) struct Gathered {
    pub(crate) rows: Vec<Val>,
    pub(crate) ledger: LedgerRead,
}

impl<R: Runtime> Database<R> {
    /// Recompute the chain of the ledger from this database and the audit archives whose texts
    /// are `archives`, and compare it with the head digest `digest`, laid out as the `digest` of
    /// an `Export` row.
    ///
    /// Given no archive, the chain starts at the digest of the latest `Truncate` row, and what an
    /// archive removed is a finding when its `Truncate` row lies past the block of `digest`; given
    /// any, it starts at block 0, so every archive must be given.
    ///
    /// Fail with `Invalid` when `digest` holds no head digest.
    pub fn verify_ledger(&self, digest: &[u8], archives: &[&str]) -> Result<LedgerVerified, Error> {
        let digest = head_digest(digest)?;
        let e = &self.engine.call()?;
        let file = e.gathered()?;
        Ok(verified(e.schema(), &file, archives, &digest))
    }
}

fn head_digest(bytes: &[u8]) -> Result<Digest, Error> {
    Digest::read(bytes).ok_or_else(|| {
        Error::invalid(
            "the digest is no head digest: a block number, an epoch and an LSN of eight \
             bytes each, then a 32-byte hash",
        )
    })
}

/// Verify the ledger of the closed file `name` of `rt` as [`Database::verify_ledger`] does,
/// through a pager that only reads and with no engine over it, so no thread runs that could write.
pub(crate) fn verify_closed<R: Runtime>(
    rt: R,
    name: &str,
    options: &Sized<'_>,
    digest: &[u8],
    archives: &[&str],
) -> Result<LedgerVerified, VerifyFileError> {
    let digest = head_digest(digest).map_err(VerifyFileError::Run)?;
    let storage = options.storage(name).map_err(VerifyFileError::Open)?;
    let (pager, _opening) = Pager::open_reading(rt.clone(), &storage).map_err(|e| match e {
        storage::OpenError::Unrecovered => VerifyFileError::Unrecovered,
        storage::OpenError::NotFound => VerifyFileError::Open(OpenError::NotFound),
        e => VerifyFileError::Open(failed_create(e)),
    })?;
    let read = read_closed(rt, &pager, options);
    pager.close();
    let (schema, file) = read.map_err(VerifyFileError::Open)?;
    Ok(verified(&schema, &file, archives, &digest))
}

/// Returns the schema of the file `pager` only reads, and what a verify of its ledger reads of it.
fn read_closed<R: Runtime>(
    rt: R,
    pager: &Pager<R>,
    options: &Sized<'_>,
) -> Result<(Arc<CommittedSchema>, Gathered), OpenError> {
    if let Some(why) = pager.unarmed() {
        return Err(unarmed(why));
    }
    let (catalog, txns) = Catalog::load(rt.clone(), pager).map_err(corrupt)?;
    let compiled = catalog.checking();
    let schema = compiled.shared_schema().clone();
    let normal = migrate::normal(compiled)?;
    let setup = setup_of(&catalog, schema.clone(), normal, pager, txns, options);
    let declared = catalog.declared_indexes();
    let db = write::Database::new(rt, setup, &declared, catalog.source().clone());
    let file = db.and_then(|db| {
        db.admit_database()?;
        let tx = db.begin_untracked()?;
        let read = gathered(&db, &schema, &tx);
        db.end_untracked(tx);
        read
    });
    Ok((schema, file.map_err(corrupt)?))
}

/// Returns the rows of `catalog::audit` of `schema` and the ledger as `tx` of `db` sees them.
fn gathered<R: Runtime>(
    db: &write::Database<R>,
    schema: &CommittedSchema,
    tx: &write::Txn,
) -> Result<Gathered, write::Error> {
    let audit = crate::catalog::engine_relation(schema, engine_rel::AUDIT);
    Ok(Gathered {
        rows: db.relation_rows(tx, audit, None)?,
        ledger: db.ledger_seen(tx)?,
    })
}

/// Verify the ledger of the closed file `name` of `rt` as [`verify_closed`] does, under the
/// default options.
#[cfg(test)]
pub(crate) fn verified_closed<R: Runtime>(
    rt: &R,
    name: &str,
    digest: &[u8],
) -> Result<Vec<String>, VerifyFileError> {
    let options = &crate::test_world::open::options(2);
    let options = &Sized::of(options, || rt.host()).expect("the options fit the host");
    verify_closed(rt.clone(), name, options, digest, &[]).map(|v| v.findings)
}

#[cfg(test)]
impl<R: Runtime> Database<R> {
    /// Returns what a verify of the ledger reads of this database.
    pub(crate) fn ledger_gathered(&self) -> Gathered {
        let e = &self.engine.call().expect("the database is open");
        e.gathered().expect("the ledger reads")
    }

    /// Returns the findings of a verify of `file` read from this database, with `archives`,
    /// against `digest`.
    pub(crate) fn ledger_findings(
        &self,
        file: &Gathered,
        archives: &[&str],
        digest: &[u8],
    ) -> Vec<String> {
        self.ledger_verified(file, archives, digest).findings
    }

    /// Returns what a verify of `file` read from this database, with `archives`, answers against
    /// `digest`.
    pub(crate) fn ledger_verified(
        &self,
        file: &Gathered,
        archives: &[&str],
        digest: &[u8],
    ) -> LedgerVerified {
        let digest = Digest::read(digest).expect("a head digest");
        verified(self.tested().schema(), file, archives, &digest)
    }

    /// Returns the wire encoding of `row`, a row of `catalog::audit`.
    pub(crate) fn audit_encoding(&self, row: &Val) -> Vec<u8> {
        let schema = self.tested().schema();
        let audit = crate::catalog::engine_relation(schema, engine_rel::AUDIT);
        super::wire::row_encoding(schema, audit, row).expect("the row encodes")
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns the rows of `catalog::audit` and the ledger, read at one snapshot.
    fn gathered(&self) -> Result<Gathered, Error> {
        let tx = self.begin_read(TxnId::NONE)?;
        let read = gathered(&self.db, self.schema(), &tx);
        (self.db.abort_returning(tx, read)).map_err(|w| self.write_error(TxnId::NONE, w))
    }
}

fn at(p: At) -> String {
    format!("{}/{}", p.epoch, p.lsn)
}

/// Returns the rows and the ledger of the archive `text`, `None` when it does not read as
/// `archive audit` writes one.
fn read_archive(schema: &CommittedSchema, text: &str) -> Option<(Vec<Val>, LedgerRead)> {
    let (documents, ledger) = read_ledger_text(text)?;
    let (_, rest) = documents.split_once('\n')?;
    let mut rows = sections(schema, rest, &[engine_rel::AUDIT])?;
    let (_, rows) = rows.pop_first()?;
    Some((rows.into_iter().collect(), ledger))
}

/// The ledger and rows of a file and its archives, joined.
struct Joined<'v> {
    rows: BTreeMap<i64, &'v Val>,
    descriptors: Vec<Descriptor>,
    seals: Vec<Seal>,
}

/// Returns `file` and `archives` joined, each finding in `out`: a row two of them hold, a
/// commit two descriptors describe and a block two seals number differently.
fn joined<'v>(
    schema: &CommittedSchema,
    file: &'v Gathered,
    archives: &'v [(Vec<Val>, LedgerRead)],
    out: &mut Vec<String>,
) -> Joined<'v> {
    let mut rows = by_seq(schema, &file.rows);
    let unnumbered = |n: usize, of: &str| format!("{n} rows of {of} hold no sequence number");
    if rows.len() != file.rows.len() {
        out.push(unnumbered(file.rows.len() - rows.len(), "the file"));
    }
    let mut descriptors: BTreeMap<At, Descriptor> = BTreeMap::new();
    let mut seals: BTreeMap<u64, Seal> = BTreeMap::new();
    let ledgers = std::iter::once(&file.ledger).chain(archives.iter().map(|(_, l)| l));
    for ledger in ledgers {
        for d in &ledger.descriptors {
            match descriptors.entry(d.position) {
                Entry::Occupied(o) if o.get() != d => out.push(format!(
                    "the commit at {}: two descriptors describe it",
                    at(d.position)
                )),
                Entry::Occupied(_) => {}
                Entry::Vacant(v) => {
                    v.insert(d.clone());
                }
            }
        }
        for s in &ledger.seals {
            match seals.entry(s.number) {
                Entry::Occupied(o) if o.get() != s => {
                    out.push(format!("block {}: two seals number it", s.number));
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(v) => {
                    v.insert(s.clone());
                }
            }
        }
    }
    for (archived, _) in archives {
        let numbered = by_seq(schema, archived);
        if numbered.len() != archived.len() {
            out.push(unnumbered(archived.len() - numbered.len(), "an archive"));
        }
        for (seq, row) in numbered {
            if rows.insert(seq, row).is_some() {
                out.push(format!(
                    "row {seq}: two of the file and its archives hold it"
                ));
            }
        }
    }
    Joined {
        rows,
        descriptors: descriptors.into_values().collect(),
        seals: seals.into_values().collect(),
    }
}

/// Returns what a verify of the ledger of `file`, rows of `catalog::audit` of `schema` and its
/// ledger, answers with the archives whose texts are `archives`, against `digest`.
fn verified(
    schema: &CommittedSchema,
    file: &Gathered,
    archives: &[&str],
    digest: &Digest,
) -> LedgerVerified {
    let mut out = Vec::new();
    let mut read = Vec::new();
    for (k, text) in archives.iter().enumerate() {
        match read_archive(schema, text) {
            Some(archive) => read.push(archive),
            None => out.push(format!(
                "archive {}: it does not read as an archive of catalog::audit",
                k + 1
            )),
        }
    }
    let truncated = last_truncate(schema, &file.rows);
    let anchor = match truncated {
        None | Some((_, [])) => None,
        Some((_, bytes)) => {
            let anchor = Digest::read(bytes);
            if anchor.is_none() {
                out.push("the latest `Truncate` row holds no head digest".to_owned());
            }
            anchor
        }
    };
    let j = joined(schema, file, &read, &mut out);
    named(&j, &mut out);
    let start = anchor.filter(|_| archives.is_empty());
    let excused = Excused {
        covered: digest.number,
        reaches: (truncates(schema, &file.rows))
            .filter(|_| archives.is_empty())
            .map(|Truncated { seq, through, .. }| (block_of(&j, seq), through))
            .collect(),
    };
    if let Some(a) = start {
        let covered = (truncates(schema, &file.rows))
            .filter(|t| block_of(&j, t.seq) <= digest.number)
            .max_by_key(|t| t.seq)
            .and_then(|Truncated { digest: bytes, .. }| Digest::read(bytes))
            .map_or(0, |d| d.number + 1);
        if covered <= a.number {
            out.push(format!(
                "blocks {covered} to {}: they are gone, and only {UNCOVERED}",
                a.number
            ));
        }
    }
    walk(schema, &j, start, &excused, &mut out);
    if let Some(a) = anchor.filter(|_| !archives.is_empty()) {
        let reached = j.seals.iter().find(|s| s.number == a.number);
        if reached.is_none_or(|s| Digest::of(s) != a) {
            out.push(format!(
                "block {}: the latest `Truncate` row holds its digest, which no block of the \
                 archives has",
                a.number
            ));
        }
    }
    digest_found(&j, anchor, digest, &mut out);
    LedgerVerified {
        findings: out,
        unvouched: unvouched(&j, digest.number),
    }
}

/// Returns how many rows of `j` belong to entries no block of `j` numbered at most `covered` holds.
fn unvouched(j: &Joined<'_>, covered: u64) -> usize {
    let sealed: Vec<&Seal> = j.seals.iter().filter(|s| s.number <= covered).collect();
    (j.descriptors.iter())
        .filter(|d| !(sealed.iter()).any(|s| s.first <= d.position && d.position <= s.last))
        .flat_map(|d| &d.seqs)
        .filter(|seq| j.rows.contains_key(seq))
        .count()
}

/// Add to `out` each row of `j` no descriptor names and each row two name.
fn named(j: &Joined<'_>, out: &mut Vec<String>) {
    let mut names: BTreeMap<i64, At> = BTreeMap::new();
    for d in &j.descriptors {
        for &seq in &d.seqs {
            if let Some(other) = names.insert(seq, d.position) {
                out.push(format!(
                    "row {seq}: the commits at {} and {} both name it",
                    at(other),
                    at(d.position)
                ));
            }
        }
    }
    for seq in j.rows.keys() {
        if !names.contains_key(seq) {
            out.push(format!("row {seq}: no entry names it"));
        }
    }
}

/// Returns the number of the block of `j` that holds the entry naming row `seq`, `u64::MAX` when
/// no sealed block does.
fn block_of(j: &Joined<'_>, seq: i64) -> u64 {
    (j.descriptors.iter())
        .find(|d| d.seqs.contains(&seq))
        .and_then(|d| (j.seals.iter()).find(|s| s.first <= d.position && d.position <= s.last))
        .map_or(u64::MAX, |s| s.number)
}

/// What accounts for a row gone that no digest covers, and what to give instead.
const UNCOVERED: &str = "a `Truncate` row past the block of the digest given accounts for that, \
                         so the digest does not cover the archive: give the archives, or a digest \
                         exported after it";

/// The `Truncate` rows that can account for the rows gone from a file given without its archives.
struct Excused {
    /// The block of the digest given.
    covered: u64,
    /// The block of each `Truncate` row, `u64::MAX` for one no sealed block holds, and its
    /// `through`.
    reaches: Vec<(u64, i64)>,
}

/// What accounts for a row gone from the file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// An archive whose `Truncate` row the digest given covers.
    Archived,
    /// Only a `Truncate` row past the block of the digest given.
    Uncovered,
    Unexplained,
}

impl Excused {
    /// Returns what accounts for row `seq` of block `b` being gone. An archive takes rows of the
    /// blocks sealed before its own row's alone.
    fn gone(&self, b: u64, seq: i64) -> Gone {
        let mut out = Gone::Unexplained;
        for &(at, through) in &self.reaches {
            if at > b && seq <= through {
                if at <= self.covered {
                    return Gone::Archived;
                }
                out = Gone::Uncovered;
            }
        }
        out
    }
}

/// Add to `out` each finding of the blocks of `j` past `start`, the digest of the last block an
/// archive removed, or from block 0 when `None`; each descriptor before the last sealed position
/// that no block holds; and each `Commit` row of an entry past it that states another position.
///
/// An entry whose every row is gone and which `excused` holds archived counts by the hash of its
/// rows in the seal.
fn walk(
    schema: &CommittedSchema,
    j: &Joined<'_>,
    start: Option<Digest>,
    excused: &Excused,
    out: &mut Vec<String>,
) {
    let (mut next, mut previous) = start.map_or((0, [0; 32]), |a| (a.number + 1, a.hash));
    let mut before = start.map(|a| a.last);
    let mut held = BTreeSet::new();
    for s in &j.seals {
        let b = s.number;
        if b < next {
            out.push(format!(
                "block {b}: it lies at or before the block the latest `Truncate` row names"
            ));
            continue;
        }
        if b > next {
            out.push(format!("block {next}: it is missing"));
        }
        if let Some(p) = before.filter(|p| s.first <= *p) {
            out.push(format!(
                "block {b}: it starts at {}, not after {}, where a block before it ends",
                at(s.first),
                at(p)
            ));
        }
        if s.last < s.first {
            out.push(format!(
                "block {b}: it ends at {}, before it starts at {}",
                at(s.last),
                at(s.first)
            ));
        }
        before = before.max(Some(s.last));
        let entries: Vec<&Descriptor> = (j.descriptors.iter())
            .filter(|d| s.first <= d.position && d.position <= s.last)
            .collect();
        held.extend(entries.iter().map(|d| d.position));
        if entries.len() != s.entries.len() {
            out.push(format!(
                "block {b}: it counts {} entries and the ledger holds {} of it",
                s.entries.len(),
                entries.len()
            ));
        } else if s.version != CATALOG_VERSION {
            out.push(format!(
                "block {b}: its rows are encoded at catalog version {}, and this release \
                 encodes version {CATALOG_VERSION}",
                s.version
            ));
        } else {
            let mut uncovered = Vec::new();
            for (d, stored) in entries.iter().zip(&s.entries) {
                uncovered.extend(entry(schema, j, b, d, stored, excused, out));
            }
            if let Some(first) = uncovered.iter().min() {
                out.push(format!(
                    "block {b}: {} of its entries lack a row, the first gone row {first}, and only \
                     {UNCOVERED}",
                    uncovered.len()
                ));
            }
        }
        let bounds = (entries.first(), entries.last());
        if let (Some(first), Some(last)) = bounds
            && (first.position, last.position) != (s.first, s.last)
        {
            out.push(format!(
                "block {b}: it runs from {} to {}, and its entries from {} to {}",
                at(s.first),
                at(s.last),
                at(first.position),
                at(last.position)
            ));
        }
        if merkle_root(&s.hashes()) != s.root {
            out.push(format!(
                "block {b}: its root differs from the root of its entries' hashes"
            ));
        }
        if block_hash(&previous, b, s.first, s.last, &s.root) != s.hash {
            out.push(format!(
                "block {b}: its hash differs from the hash of its contents and the block before"
            ));
        }
        (next, previous) = (b + 1, s.hash);
    }
    for d in j.descriptors.iter().filter(|d| !held.contains(&d.position)) {
        if before.is_some_and(|l| d.position <= l) {
            out.push(format!(
                "the commit at {}: its entry lies in no sealed block",
                at(d.position)
            ));
        } else if misplaced(schema, j, d) {
            out.push(format!(
                "the commit at {}: its `Commit` row holds another position",
                at(d.position)
            ));
        }
    }
}

/// Returns the numbers `seqs`, in order, with commas between.
fn listed(seqs: impl IntoIterator<Item = i64>) -> String {
    let seqs: Vec<String> = seqs.into_iter().map(|s| s.to_string()).collect();
    seqs.join(", ")
}

/// Add to `out` each finding of the entry of `d`, of block `b`, whose seal keeps `stored` of it. An
/// entry of some rows gone and some held is a finding whatever `excused` holds; one of every row
/// gone is a finding unless its position, its numbers and the stored hash of its rows hash to the
/// stored hash and `excused` holds the rows all archived. Returns a row gone that only a
/// `Truncate` row past the digest's block accounts for.
fn entry(
    schema: &CommittedSchema,
    j: &Joined<'_>,
    b: u64,
    d: &Descriptor,
    stored: &SealedEntry,
    excused: &Excused,
    out: &mut Vec<String>,
) -> Option<i64> {
    let mut seqs = d.seqs.clone();
    seqs.sort_unstable();
    let p = at(d.position);
    let (mut rows, mut gone) = (Vec::with_capacity(seqs.len()), Vec::new());
    for seq in seqs {
        match j.rows.get(&seq) {
            Some(row) => rows.push((seq, *row)),
            None => gone.push(seq),
        }
    }
    let differs = entry_hash(d.position, &d.seqs, &stored.rows) != stored.hash;
    if differs {
        out.push(format!(
            "block {b}: the entry of the commit at {p} differs from its hash in the seal"
        ));
    }
    if !gone.is_empty() {
        if !rows.is_empty() {
            out.push(format!(
                "block {b}: the commit at {p} lacks rows {} and holds rows {}, and an archive \
                 takes every row of a commit or none",
                listed(gone),
                listed(rows.iter().map(|(seq, _)| *seq))
            ));
            return None;
        }
        if differs {
            return None;
        }
        for seq in gone {
            match excused.gone(b, seq) {
                Gone::Archived => {}
                Gone::Uncovered => return Some(seq),
                Gone::Unexplained => {
                    out.push(format!(
                        "block {b}: row {seq}, which the commit at {p} wrote, is gone"
                    ));
                    return None;
                }
            }
        }
        return None;
    }
    match rows_hash(schema, rows.iter().copied()) {
        Err(_) => out.push(format!(
            "block {b}: a row the commit at {p} wrote has no wire encoding"
        )),
        Ok(hash) if hash != stored.rows => out.push(format!(
            "block {b}: the rows of the commit at {p} differ from their hash in the seal"
        )),
        Ok(_) => {}
    }
    if misplaced(schema, j, d) {
        out.push(format!(
            "block {b}: the `Commit` row of the commit at {p} holds another position"
        ));
    }
    None
}

/// Returns whether a `Commit` row of `j` that `d` names holds a position other than that of `d`.
fn misplaced(schema: &CommittedSchema, j: &Joined<'_>, d: &Descriptor) -> bool {
    let (ctor, field) = Codec::<AuditRow>::new(schema).place(COMMIT_POSITION);
    (d.seqs.iter()).any(|seq| match j.rows.get(seq) {
        Some(Val::Ctor(c, fields)) if *c == ctor => {
            fields.get(field).and_then(position_of) != Some(d.position)
        }
        _ => false,
    })
}

/// Returns the position the value `v` of type `Position` holds, `None` when it holds none.
fn position_of(v: &Val) -> Option<At> {
    let Val::Ctor(0, fields) = v else { return None };
    let [Val::Int(epoch), Val::Int(lsn)] = fields.as_ref() else {
        return None;
    };
    Some(At {
        epoch: u64::try_from(*epoch).ok()?,
        lsn: u64::try_from(*lsn).ok()?,
    })
}

/// Add to `out` a finding when `digest` is not the head digest of its block in `j`, or of the
/// latest `Truncate` row, `anchor`, when an archive removed that block.
fn digest_found(j: &Joined<'_>, anchor: Option<Digest>, digest: &Digest, out: &mut Vec<String>) {
    let n = digest.number;
    match j.seals.iter().find(|s| s.number == n) {
        Some(s) if Digest::of(s) == *digest => {}
        Some(_) => out.push(format!(
            "block {n}: its digest differs from the digest given"
        )),
        None if anchor == Some(*digest) => {}
        None if anchor.is_some_and(|a| n == a.number) => {
            out.push(format!(
                "block {n}: its digest differs from the digest given"
            ));
        }
        None if anchor.is_some_and(|a| n < a.number) => out.push(format!(
            "block {n}: an archive removed it, and no archive given holds it"
        )),
        None => out.push(format!(
            "block {n}: the ledger holds no block {n}, which the digest names"
        )),
    }
}

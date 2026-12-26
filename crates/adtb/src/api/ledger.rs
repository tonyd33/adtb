//! The ledger's sealer: the thread that seals each block of descriptors, and the hashes a seal
//! holds.

use crate::key::hex_digits;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use adtb_lang::ids::engine_rel;
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_store::daemon::{Daemon, Role, Running};
use adtb_sys::lock::Lock;

use crate::catalog::{
    At, AuditRow, COMMIT_HEAD, Codec, Descriptor, EXPORT_DIGEST, EXPORT_HEAD, LedgerRead, Seal,
    SealedEntry, TRUNCATE_DIGEST, TRUNCATE_HEAD, TRUNCATE_REACHED, TRUNCATE_THROUGH,
    engine_relation,
};
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write::{self, Recorded, Txn};

use super::backup::CATALOG_VERSION;
use super::cause::Failure;
use super::verify::Verifier;
use super::wire::{RowEncoding, Unencoded};
use super::{Entered, Error, OpenOptions};

/// The most entries a block holds. It bounds the memory a verify holds for one block.
pub(super) const BLOCK: usize = 1024;

/// How long after its first entry commits a block is sealed at the latest. It bounds how long
/// an entry lies in no sealed block, which no exported digest covers.
const SEAL_DELAY: Duration = Duration::from_secs(1);

/// Returns the RFC 6962 Merkle tree hash, with BLAKE3-256, of `leaves` in order.
pub(super) fn merkle_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    match leaves {
        [] => {}
        [leaf] => {
            h.update(&[0]);
            h.update(leaf);
        }
        _ => {
            let split = 1 << (usize::BITS - 1 - (leaves.len() - 1).leading_zeros());
            h.update(&[1]);
            h.update(&merkle_root(&leaves[..split]));
            h.update(&merkle_root(&leaves[split..]));
        }
    }
    *h.finalize().as_bytes()
}

fn hash_position(h: &mut blake3::Hasher, p: At) {
    h.update(&p.epoch.to_le_bytes());
    h.update(&p.lsn.to_le_bytes());
}

/// Returns the hash of block `number` from `first` to `last` whose entries' root is `root`, the
/// hash of the block before it `previous`.
pub(super) fn block_hash(
    previous: &[u8; 32],
    number: u64,
    first: At,
    last: At,
    root: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(previous);
    h.update(&number.to_le_bytes());
    hash_position(&mut h, first);
    hash_position(&mut h, last);
    h.update(root);
    *h.finalize().as_bytes()
}

/// A head digest: a block's number, its last commit position and its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Digest {
    pub(super) number: u64,
    pub(super) last: At,
    pub(super) hash: [u8; 32],
}

impl Digest {
    pub(super) fn of(seal: &Seal) -> Digest {
        Digest {
            number: seal.number,
            last: seal.last,
            hash: seal.hash,
        }
    }

    /// Returns the number, the last position's epoch and LSN, each as eight little-endian bytes,
    /// then the hash.
    pub(super) fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for n in [self.number, self.last.epoch, self.last.lsn] {
            out.extend(n.to_le_bytes());
        }
        out.extend(self.hash);
        out
    }

    /// Returns the digest `bytes` hold as [`Digest::bytes`] writes it, `None` when they do not.
    pub(super) fn read(bytes: &[u8]) -> Option<Digest> {
        let (ints, hash) = bytes.split_at_checked(24)?;
        let (ints, []) = ints.as_chunks::<8>() else {
            return None;
        };
        let [number, epoch, lsn] = ints else {
            return None;
        };
        Some(Digest {
            number: u64::from_le_bytes(*number),
            last: At {
                epoch: u64::from_le_bytes(*epoch),
                lsn: u64::from_le_bytes(*lsn),
            },
            hash: hash.try_into().ok()?,
        })
    }
}

/// What a seal did.
enum Sealing {
    Sealed,
    /// No descriptor was open.
    Open,
}

/// Returns the hash of the entry of the commit at `position` that wrote the rows numbered `seqs`,
/// whose hash by [`rows_hash`] is `rows`: the BLAKE3-256 of the position's epoch and LSN, the
/// count of `seqs` and each of them, each integer as eight little-endian bytes, then `rows`.
pub(super) fn entry_hash(position: At, seqs: &[i64], rows: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    hash_position(&mut h, position);
    h.update(&(seqs.len() as u64).to_le_bytes());
    for seq in seqs {
        h.update(&seq.to_le_bytes());
    }
    h.update(rows);
    *h.finalize().as_bytes()
}

/// Returns the hash by [`rows_hash`] of the rows `d` names, `rows` holding each row of
/// `catalog::audit`, which `audit` encodes, by `seq`.
///
/// Fail with `Corrupt` naming the entry's commit position and the row when a row it names is not
/// in `rows` or has no wire encoding.
fn named_hash(
    audit: &RowEncoding<'_>,
    rows: &BTreeMap<i64, &Val>,
    d: &Descriptor,
) -> Result<[u8; 32], write::Error> {
    let at = format!("{}/{}", d.position.epoch, d.position.lsn);
    let rot = |seq: i64, why: String| {
        write::Error::from(write::Rot::Catalog(crate::catalog::Rot::CatalogRow {
            row: "the ledger".to_owned(),
            detail: format!(
                "describing the commit at {at} names row {seq} of catalog::audit, {why}"
            ),
        }))
    };
    let named = (d.seqs.iter()).map(|&seq| {
        let row = rows.get(&seq).copied();
        row.map(|r| (seq, r))
            .ok_or_else(|| rot(seq, "which is gone".to_owned()))
    });
    let named = named.collect::<Result<Vec<_>, _>>()?;
    rows_hash(audit, named)
        .map_err(|(seq, why)| rot(seq, format!("which has no wire encoding: {why}")))
}

/// Fail with `Corrupt` as [`named_hash`] does for the first descriptor of `ledger` past `after`,
/// in position order, whose entry cannot be sealed, `stored` the rows of `catalog::audit` of
/// `schema`.
pub(super) fn unsealable(
    schema: &CommittedSchema,
    stored: &[Val],
    ledger: &LedgerRead,
    after: Option<At>,
) -> Result<(), write::Error> {
    let (rows, audit) = (by_seq(schema, stored), audit_encoding(schema));
    let mut open: Vec<&Descriptor> = (ledger.descriptors.iter())
        .filter(|d| after.is_none_or(|a| d.position > a))
        .collect();
    open.sort_by_key(|d| d.position);
    for d in open {
        named_hash(&audit, &rows, d)?;
    }
    Ok(())
}

/// Returns the encoding of the rows of `catalog::audit` of `schema`.
pub(super) fn audit_encoding(schema: &CommittedSchema) -> RowEncoding<'_> {
    RowEncoding::of(schema, engine_relation(schema, engine_rel::AUDIT))
}

/// Returns the BLAKE3-256 of the wire encoding of each of `rows`, rows of `catalog::audit` by
/// `seq`, which `audit` encodes, one after another.
///
/// Fail with the `seq` of the first that has no wire encoding, and why.
pub(super) fn rows_hash<'v>(
    audit: &RowEncoding<'_>,
    rows: impl IntoIterator<Item = (i64, &'v Val)>,
) -> Result<[u8; 32], (i64, Unencoded)> {
    let mut h = blake3::Hasher::new();
    for (seq, row) in rows {
        h.update(&audit.row(row).map_err(|why| (seq, why))?);
    }
    Ok(*h.finalize().as_bytes())
}

/// Returns each of `stored`, rows of `catalog::audit` of `schema`, by `seq`.
pub(super) fn by_seq<'v>(schema: &CommittedSchema, stored: &'v [Val]) -> BTreeMap<i64, &'v Val> {
    let (_, at) = Codec::<AuditRow>::new(schema).place(COMMIT_HEAD.seq);
    (stored.iter())
        .filter_map(|v| match v {
            Val::Ctor(_, fields) => match fields.get(at) {
                Some(&Val::Int(seq)) => Some((seq, v)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Returns the `Truncate` row of `stored`, rows of `catalog::audit` of `schema`, with the
/// greatest `seq`, as its `through` and `digest`.
pub(super) fn last_truncate<'v>(
    schema: &CommittedSchema,
    stored: &'v [Val],
) -> Option<(i64, &'v [u8])> {
    (truncates(schema, stored)).max_by_key(|t| t.seq).map(
        |Truncated {
             through, digest, ..
         }| (through, digest),
    )
}

/// A `Truncate` row of `catalog::audit`.
pub(super) struct Truncated<'v> {
    pub(super) seq: i64,
    pub(super) through: i64,
    pub(super) digest: &'v [u8],
    /// The position its archive's snapshot reached.
    pub(super) reached: At,
}

/// Returns the position the value `v` of type `Position` holds, `None` when it holds none.
pub(super) fn position_of(v: &Val) -> Option<At> {
    let Val::Ctor(0, fields) = v else { return None };
    let [Val::Int(epoch), Val::Int(lsn)] = fields.as_ref() else {
        return None;
    };
    Some(At {
        epoch: u64::try_from(*epoch).ok()?,
        lsn: u64::try_from(*lsn).ok()?,
    })
}

/// Returns each `Truncate` row of `stored`, rows of `catalog::audit` of `schema`.
pub(super) fn truncates<'v>(
    schema: &CommittedSchema,
    stored: &'v [Val],
) -> impl Iterator<Item = Truncated<'v>> {
    let codec = Codec::<AuditRow>::new(schema);
    let (ctor, seq) = codec.place(TRUNCATE_HEAD.seq);
    let (_, through) = codec.place(TRUNCATE_THROUGH);
    let (_, digest) = codec.place(TRUNCATE_DIGEST);
    let (_, reached) = codec.place(TRUNCATE_REACHED);
    stored.iter().filter_map(move |v| match v {
        Val::Ctor(c, fields) if *c == ctor => {
            let reached = position_of(fields.get(reached)?)?;
            match (fields.get(seq), fields.get(through), fields.get(digest)) {
                (Some(&Val::Int(seq)), Some(&Val::Int(through)), Some(Val::Bytes(digest))) => {
                    Some(Truncated {
                        seq,
                        through,
                        digest: &digest[..],
                        reached,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    })
}

/// Returns the `Export` row of `stored`, rows of `catalog::audit` of `schema`, with the greatest
/// `seq`, as its `seq` and `digest`.
pub(super) fn last_export<'v>(
    schema: &CommittedSchema,
    stored: &'v [Val],
) -> Option<(i64, &'v [u8])> {
    let codec = Codec::<AuditRow>::new(schema);
    let (ctor, seq) = codec.place(EXPORT_HEAD.seq);
    let (_, digest) = codec.place(EXPORT_DIGEST);
    (stored.iter())
        .filter_map(|v| match v {
            Val::Ctor(c, fields) if *c == ctor => match (fields.get(seq), fields.get(digest)) {
                (Some(&Val::Int(seq)), Some(Val::Bytes(digest))) => Some((seq, &digest[..])),
                _ => None,
            },
            _ => None,
        })
        .max_by_key(|(seq, _)| *seq)
}

/// Returns the head digest of the last block an archive removed, as the latest `Truncate` row
/// of `stored`, rows of `catalog::audit` of `schema`, states it; `None` when no row states one.
///
/// Fail with `Corrupt` when its digest is neither empty nor a head digest.
fn anchor(schema: &CommittedSchema, stored: &[Val]) -> Result<Option<Digest>, write::Error> {
    match last_truncate(schema, stored) {
        None | Some((_, [])) => Ok(None),
        Some((_, bytes)) => Digest::read(bytes).map(Some).ok_or_else(|| {
            write::Error::from(write::Rot::Catalog(crate::catalog::Rot::CatalogRow {
                row: "the ledger".to_owned(),
                detail: "the digest of a `Truncate` row of catalog::audit is no head digest"
                    .to_owned(),
            }))
        }),
    }
}

/// The line that ends the documents of a dump's `audit` entry and begins its ledger.
const LEDGER_LINE: &str = "ledger\n";

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn position_text(p: At) -> String {
    format!("{} {}", p.epoch, p.lsn)
}

/// Returns the ledger part of a dump's `audit` entry: a line `ledger`, then a line for each
/// descriptor of `read`, `descriptor`, its position's epoch and LSN and each `seq` separated by
/// commas, then one for each seal, `seal`, its number, its first and last position, its catalog
/// version, its root, its hash and its entries separated by commas, the hash of each and that of
/// its rows with a colon between, each hash in lowercase hex; descriptors in position order, seals
/// in number order.
pub(super) fn ledger_text(read: &LedgerRead) -> String {
    let mut descriptors: Vec<&Descriptor> = read.descriptors.iter().collect();
    descriptors.sort_by_key(|d| d.position);
    let mut seals: Vec<&Seal> = read.seals.iter().collect();
    seals.sort_by_key(|s| s.number);
    let mut out = LEDGER_LINE.to_owned();
    for d in descriptors {
        let seqs: Vec<String> = d.seqs.iter().map(i64::to_string).collect();
        let at = position_text(d.position);
        out.push_str(&format!("descriptor {at} {}\n", seqs.join(",")));
    }
    for s in seals {
        let entries: Vec<String> = s
            .entries
            .iter()
            .map(|e| format!("{}:{}", hex_digits(&e.hash), hex_digits(&e.rows)))
            .collect();
        out.push_str(&format!(
            "seal {} {} {} {} {} {} {}\n",
            s.number,
            position_text(s.first),
            position_text(s.last),
            s.version,
            hex_digits(&s.root),
            hex_digits(&s.hash),
            entries.join(","),
        ));
    }
    out
}

/// Returns the documents of a dump's `audit` entry `text` and the ledger its ledger part holds,
/// `None` when it holds no ledger part or a line of it does not read as [`ledger_text`] writes
/// it.
pub(super) fn read_ledger_text(text: &str) -> Option<(&str, LedgerRead)> {
    let at = if text.starts_with(LEDGER_LINE) {
        0
    } else {
        text.find(&format!("\n{LEDGER_LINE}"))? + 1
    };
    let (documents, ledger) = text.split_at(at);
    let mut read = LedgerRead::default();
    for line in ledger[LEDGER_LINE.len()..].lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let position = |e: &str, l: &str| {
            Some(At {
                epoch: e.parse().ok()?,
                lsn: l.parse().ok()?,
            })
        };
        let entry = |e: &str| {
            let (hash, rows) = e.split_once(':')?;
            Some(SealedEntry {
                hash: unhex(hash)?,
                rows: unhex(rows)?,
            })
        };
        match words.as_slice() {
            ["descriptor", e, l, seqs] => read.descriptors.push(Descriptor {
                position: position(e, l)?,
                seqs: (seqs.split(',').map(str::parse))
                    .collect::<Result<_, _>>()
                    .ok()?,
            }),
            ["seal", n, e0, l0, e1, l1, v, root, hash, entries] => read.seals.push(Seal {
                number: n.parse().ok()?,
                first: position(e0, l0)?,
                last: position(e1, l1)?,
                version: v.parse().ok()?,
                entries: (entries.split(',').filter(|e| !e.is_empty()).map(entry))
                    .collect::<Option<_>>()?,
                root: unhex(root)?,
                hash: unhex(hash)?,
            }),
            _ => return None,
        }
    }
    Some((documents, read))
}

impl<R: Runtime> Entered<'_, R> {
    /// Write `ledger`, a dump's, into this database's ledger as it is, in a transaction of its
    /// own recorded as a restore's.
    pub(super) fn restore_ledger(&self, ledger: &LedgerRead) -> Result<(), Error> {
        let failed = |w| self.write_error(super::TxnId::NONE, w);
        let tx = self.db.begin().map_err(failed)?;
        match self.db.write_ledger(&tx, ledger) {
            Ok(()) => self
                .db
                .commit(tx, Recorded::Restore)
                .map(drop)
                .map_err(failed),
            Err(e) => Err(failed(self.db.abandoned(tx, e))),
        }
    }
}

/// The task the findings of a failed seal are kept under.
const SEAL: &str = "seal";

/// The ledger's sealer of one open database.
pub(super) struct Sealer<R: Runtime> {
    rt: R,
    db: Arc<write::Database<R>>,
    /// The holder of `sys::verify_findings`, where a seal that failed shows.
    verifier: Arc<Verifier<R>>,
    schema: Arc<CommittedSchema>,
    ticker: Lock<Option<Arc<Daemon<R>>>>,
    /// Held across a seal, so two never number one block.
    sealing: Lock<()>,
    /// The count of commits with a descriptor when a pass last found none open.
    passed: Lock<Option<u64>>,
    /// The failure `sys::verify_findings` shows, the last pass stopped at or one the file holds.
    failed: Lock<Option<String>>,
    /// The count of holds keeping the thread from sealing.
    #[cfg(test)]
    held: std::sync::atomic::AtomicUsize,
    /// The passes a commit with a descriptor landed in after they read the count, so that the
    /// rest after each must not begin.
    #[cfg(test)]
    raced: std::sync::atomic::AtomicUsize,
}

adtb_sys::debug_name!([R: Runtime] Sealer<R>);

/// A hold keeping the sealer's thread from sealing, released when dropped.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct SealHold<R: Runtime>(Arc<Sealer<R>>);

#[cfg(test)]
impl<R: Runtime> super::Database<R> {
    /// Returns a hold keeping the sealer's thread from sealing until dropped. A close seals all
    /// the same.
    pub(crate) fn hold_seals(&self) -> SealHold<R> {
        SealHold::new(&self.tested().sealer)
    }

    /// Returns how many passes of the sealer's thread a commit with a descriptor landed in after
    /// they read the count.
    pub(crate) fn raced_seals(&self) -> usize {
        (self.tested().sealer.raced).load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(test)]
impl<R: Runtime> SealHold<R> {
    fn new(sealer: &Arc<Sealer<R>>) -> SealHold<R> {
        sealer
            .held
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        SealHold(sealer.clone())
    }
}

#[cfg(test)]
impl<R: Runtime> Drop for SealHold<R> {
    fn drop(&mut self) {
        self.0
            .held
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Returns the descriptors and seals of `read` that `other` does not hold as they are.
fn without(read: &LedgerRead, other: &LedgerRead) -> LedgerRead {
    let held: BTreeMap<At, &Descriptor> = (other.descriptors.iter())
        .map(|d| (d.position, d))
        .collect();
    let sealed: BTreeMap<u64, &Seal> = other.seals.iter().map(|s| (s.number, s)).collect();
    LedgerRead {
        descriptors: (read.descriptors.iter())
            .filter(|d| held.get(&d.position) != Some(d))
            .cloned()
            .collect(),
        seals: (read.seals.iter())
            .filter(|s| sealed.get(&s.number) != Some(s))
            .cloned()
            .collect(),
    }
}

impl<R: Runtime> Sealer<R> {
    /// Returns the sealer of the database `verifier` reads, whose schema is `schema`, its thread
    /// started when `options` say so, unless the database opened to write nothing.
    pub(super) fn started(
        verifier: &Arc<Verifier<R>>,
        schema: &Arc<CommittedSchema>,
        options: &OpenOptions,
    ) -> Arc<Sealer<R>> {
        let rt = &verifier.rt;
        let writes = options.starts(Role::Ledger) && !verifier.pager.opens_unwritten();
        let me = Arc::new(Sealer {
            rt: rt.clone(),
            db: verifier.db.clone(),
            verifier: verifier.clone(),
            schema: schema.clone(),
            ticker: Lock::new(None),
            sealing: Lock::ranked(crate::ranks::SEALING, ()),
            passed: Lock::new(None),
            failed: Lock::ranked(
                crate::ranks::SEAL_FAILED,
                verifier.holds_task_findings(SEAL).then(String::new),
            ),
            #[cfg(test)]
            held: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            raced: std::sync::atomic::AtomicUsize::new(0),
        });
        if writes {
            let step = me.clone();
            let daemon =
                Daemon::changing(rt.clone(), Role::Ledger, verifier.db.txns().standstill());
            daemon.start(move |run| step.run(run));
            *me.ticker.lock(rt) = Some(daemon);
        }
        me
    }

    /// Returns the value of `f`, run while no seal runs.
    pub(super) fn excluding<T>(&self, f: impl FnOnce() -> T) -> T {
        let _sealing = self.sealing.lock(&self.rt);
        f()
    }

    /// Stop the thread, waiting for it to return.
    pub(super) fn stop(&self) {
        let ticker = self.ticker.lock(&self.rt).take();
        if let Some(t) = ticker {
            t.stop();
        }
    }

    /// Stop the thread, then seal every descriptor open, unless the thread never ran.
    ///
    /// Fail with `Storage` stating the failure of a seal but a quarantine; its descriptors stay
    /// open for the next open to seal.
    pub(super) fn close(&self) -> Result<(), Error> {
        if self.ticker.lock(&self.rt).is_none() {
            return Ok(());
        }
        self.stop();
        let _sealing = self.sealing.lock(&self.rt);
        match self.seal_open() {
            Ok(()) | Err(write::Error::Quarantined { .. }) => Ok(()),
            Err(e) => Err(Error::storage(Failure::Seal(write::detail(&e)))),
        }
    }

    /// Seal every descriptor open, then make the ledger of `into`, a compaction's new file, this
    /// one, holding off a seal and an archive of this one meanwhile.
    ///
    /// Preconditions: `into` runs no sealer, and no commit of this database follows.
    ///
    /// Postcondition: both files hold the same descriptors and seals, none open, so a close of
    /// this one seals nothing the other lacks.
    pub(super) fn copy_into(&self, into: &Entered<'_, R>) -> Result<(), write::Error> {
        let _sealing = self.sealing.lock(&self.rt);
        self.seal_open()?;
        let tx = self.db.begin_read()?;
        let here = self.db.ledger_seen(&tx);
        let here = self.db.abort_returning(tx, here)?;
        let qtx = into.db.begin_read()?;
        let there = into.db.ledger_seen(&qtx);
        let there = into.db.abort_returning(qtx, there)?;
        let (gone, beyond) = (without(&there, &here), without(&here, &there));
        let qtx = into.db.begin()?;
        let written =
            (into.db.remove_ledger(&qtx, &gone)).and_then(|()| into.db.write_ledger(&qtx, &beyond));
        match written {
            Ok(()) => into.db.commit(qtx, Recorded::Compaction).map(drop),
            Err(e) => Err(into.db.abandoned(qtx, e)),
        }
    }

    /// Seal what is open each second counted from the start, sleeping while no commit inserted a
    /// descriptor since a pass last found none open.
    fn run(&self, run: &mut Running<R>) {
        let start = run.now();
        while !run.stopped() {
            if self.waits(run) {
                run.rest();
                continue;
            }
            let into = run.now().saturating_since(start).as_nanos() % SEAL_DELAY.as_nanos();
            let left = SEAL_DELAY.as_nanos() - into;
            let due = run.now() + Duration::from_nanos(u64::try_from(left).expect("a second"));
            while !run.stopped() && run.now() < due {
                run.sleep(due);
            }
            if !run.stopped() {
                run.step(|| self.seal_new());
                #[cfg(test)]
                if (*self.passed.lock(&self.rt)).is_some_and(|n| n != self.db.ledger_described()) {
                    (self.raced).fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
            }
        }
    }

    /// Returns whether a pass found none open since the last commit that inserted a descriptor,
    /// having the next one poke `run`.
    fn waits(&self, run: &Running<R>) -> bool {
        let passed = *self.passed.lock(&self.rt);
        passed.is_some_and(|passed| self.db.wait_described(passed, run.poker()))
    }

    /// Seal every descriptor open, a block of at most [`BLOCK`] at a time, unless none was
    /// inserted since a pass last found none open. Stop at the first seal that fails, leaving its
    /// descriptors open for the next pass, and show its failure as a `Structure` finding of
    /// `sys::verify_findings` until a pass finds none open; a quarantine shows none, having its
    /// own.
    fn seal_new(&self) {
        #[cfg(test)]
        if self.held.load(std::sync::atomic::Ordering::Acquire) > 0 {
            return;
        }
        let _sealing = self.sealing.lock(&self.rt);
        let described = self.db.ledger_described();
        if *self.passed.lock(&self.rt) == Some(described) {
            return;
        }
        let failed = match self.seal_open() {
            Ok(()) => {
                *self.passed.lock(&self.rt) = Some(described);
                None
            }
            Err(write::Error::Quarantined { .. }) => return,
            Err(e) => Some(Failure::Seal(write::detail(&e)).to_string()),
        };
        let mut shown = self.failed.lock(&self.rt);
        if *shown != failed {
            shown.clone_from(&failed);
            let findings = engine_relation(&self.schema, engine_rel::VERIFY_FINDINGS);
            (self.verifier).keep_task_findings(&self.schema, findings, SEAL, failed);
        }
    }

    /// Seal every descriptor open, a block of at most [`BLOCK`] at a time.
    fn seal_open(&self) -> Result<(), write::Error> {
        while self.seal_one()? {}
        Ok(())
    }

    /// Seal the next block of descriptors open. Returns whether it sealed one.
    fn seal_one(&self) -> Result<bool, write::Error> {
        let tx = self.db.begin()?;
        match self.seal_in(&tx) {
            Ok(Sealing::Sealed) => self.db.commit(tx, Recorded::EngineOnly).map(|_| true),
            Ok(Sealing::Open) => self.db.abort_returning(tx, Ok(false)),
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    /// Insert, as `tx`, the seal of the first [`BLOCK`] descriptors past the last seal it sees,
    /// in position order. Returns what it did.
    fn seal_in(&self, tx: &Txn) -> Result<Sealing, write::Error> {
        let seen = self.db.ledger_seen(tx)?;
        if seen.descriptors.is_empty() {
            return Ok(Sealing::Open);
        }
        let audit = engine_relation(&self.schema, engine_rel::AUDIT);
        let mut stored = None;
        let anchor = match seen.seals.iter().max_by_key(|s| s.number) {
            Some(last) => Some(Digest::of(last)),
            None => anchor(
                &self.schema,
                stored.insert(self.db.relation_rows(tx, audit, None)?),
            )?,
        };
        let after = anchor.map(|a| a.last);
        let mut open: Vec<&Descriptor> = (seen.descriptors.iter())
            .filter(|d| after.is_none_or(|a| d.position > a))
            .collect();
        open.sort_by_key(|d| d.position);
        open.truncate(BLOCK);
        let (Some(first), Some(end)) = (open.first(), open.last()) else {
            return Ok(Sealing::Open);
        };
        let stored = match stored {
            Some(stored) => stored,
            None => self.db.relation_rows(tx, audit, None)?,
        };
        let rows = by_seq(&self.schema, &stored);
        let encoding = audit_encoding(&self.schema);
        let mut entries = Vec::with_capacity(open.len());
        for d in &open {
            let rows = named_hash(&encoding, &rows, d)?;
            entries.push(SealedEntry {
                hash: entry_hash(d.position, &d.seqs, &rows),
                rows,
            });
        }
        let hashes: Vec<[u8; 32]> = entries.iter().map(|e| e.hash).collect();
        let root = merkle_root(&hashes);
        let number = anchor.map_or(0, |a| a.number + 1);
        let previous = anchor.map_or([0; 32], |a| a.hash);
        let (first, last) = (first.position, end.position);

        let seal = Seal {
            number,
            first,
            last,
            version: CATALOG_VERSION,
            hash: block_hash(&previous, number, first, last, &root),
            entries,
            root,
        };
        let read = LedgerRead {
            descriptors: Vec::new(),
            seals: vec![seal],
        };
        self.db.write_ledger(tx, &read)?;
        Ok(Sealing::Sealed)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::catalog::{At, Descriptor, Rot, engine_schema};
    use crate::exec::Val;
    use crate::write;

    use super::{audit_encoding, merkle_root, named_hash};

    /// An entry naming a row with no wire encoding cannot be sealed: the failure is damage naming
    /// the entry's commit and the row.
    #[test]
    fn an_entry_whose_row_has_no_wire_encoding_is_damage_naming_it() {
        let schema = engine_schema();
        let row = Val::Int(1);
        let rows = BTreeMap::from([(5, &row)]);
        let d = Descriptor {
            position: At { epoch: 1, lsn: 7 },
            seqs: vec![5],
        };
        let Err(write::Error::Corrupt(write::Rot::Catalog(Rot::CatalogRow { row, detail }))) =
            named_hash(&audit_encoding(&schema), &rows, &d)
        else {
            panic!("an entry with a row of no wire encoding is damage");
        };
        assert_eq!(
            ("the ledger", detail.as_str()),
            (
                row.as_str(),
                "describing the commit at 1/7 names row 5 of catalog::audit, which has no wire \
                 encoding: a value is not of the type"
            )
        );
    }

    #[test]
    fn the_merkle_root_is_rfc_6962s_tree_hash() {
        let h = |bytes: &[u8]| *blake3::hash(bytes).as_bytes();
        let leaves: Vec<[u8; 32]> = (0u8..5).map(|i| h(&[i])).collect();
        let leaf = |i: usize| h(&[&[0][..], &leaves[i]].concat());
        let node = |l: [u8; 32], r: [u8; 32]| h(&[&[1][..], &l, &r].concat());
        let four = node(node(leaf(0), leaf(1)), node(leaf(2), leaf(3)));
        let want = [
            h(&[]),
            leaf(0),
            node(leaf(0), leaf(1)),
            node(node(leaf(0), leaf(1)), leaf(2)),
            four,
            node(four, leaf(4)),
        ];
        for (n, want) in want.iter().enumerate() {
            assert_eq!(*want, merkle_root(&leaves[..n]), "{n} leaves");
        }
    }
}

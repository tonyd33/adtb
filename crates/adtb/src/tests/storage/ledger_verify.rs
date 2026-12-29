//! `ledger verify` over a generated search of edits: each edit of the rows of `catalog::audit`,
//! of the ledger or of an audit archive that a holder of the file could write is found, naming
//! the block edited, and an unedited ledger verifies with its archive and without.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::scratch::Scratch;

use crate::api::Gathered;
use crate::catalog::{
    At, AuditRow, COMMIT_HEAD, Codec, Descriptor, Seal, SealedEntry, TRUNCATE_DIGEST,
    TRUNCATE_HEAD, TRUNCATE_REACHED, TRUNCATE_THROUGH,
};
use crate::exec::Val;
use crate::test_world::{api, open};
use crate::{
    CallOptions, Capability, Database, Error, Log, Login, OpenOptions, Registration, RejectReason,
};

pub(super) const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

const NOTES: &str = r"module app
add type Note = { id: Key notes, body: Text }
add relation notes : Note key id generate sequence
grant read users to web
";

const LABELS: &str = r"module app
add type Label = { id: Key labels, word: Text }
add relation labels : Label key id generate sequence
grant read users to bob
";

const BUNDLE: &str = "web-1.0";

/// The constructors of `AuditEvent` security.md declares.
const AUDIT_CTORS: usize = 10;

pub(super) fn insert(db: &Database<SimRuntime>, id: u64) {
    let text = format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#);
    let done = db.query_text(&text, &[], &CallOptions::default());
    done.unwrap_or_else(|e| panic!("user {id} is inserted: {e:?}"));
}

pub(super) fn run(db: &Database<SimRuntime>, text: &str) -> Vec<String> {
    let mut done = (db.query_text(text, &[], &CallOptions::default()))
        .unwrap_or_else(|e| panic!("`{text}` runs: {e:?}"));
    api::printed(done.items.pop().expect("the command has a result"))
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// Returns the digest `ledger digest` exports on `db`.
pub(super) fn export(db: &Database<SimRuntime>) -> Vec<u8> {
    let rows = run(db, "ledger digest");
    let [row] = rows.as_slice() else {
        panic!("one row: {rows:?}")
    };
    let hex = (row.strip_prefix("{ digest: 0x"))
        .and_then(|r| r.strip_suffix(" }"))
        .unwrap_or_else(|| panic!("`{{ digest: 0x... }}`: {row}"));
    unhex(hex)
}

fn version_hash(log: &[&str]) -> String {
    let mut source = adtb_lang::evolve::Source::default();
    for text in log {
        let file = adtb_lang::parse::parse_migration(text, adtb_lang::parse::Options::default())
            .ok()
            .expect("the migration parses");
        source = source.migrate(&file, text).expect("the migration applies");
    }
    let hash = crate::version_hash(&source).expect("the log resolves");
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Write a row of each constructor of `AuditEvent` but `SchemaOp`, `Truncate`, `Export` and
/// `Retire` into `db`, whose schema is `log` and whose roles `web` and `bob` hold no grant but
/// `web`'s and `bob`'s of `read` on `users`: a role grant's, a registration's, a login's, an
/// ad hoc call's, a denied call's and commits'.
fn every_event(rt: &SimRuntime, db: &Database<SimRuntime>, log: &[&str]) {
    let authority = db.role_authority();
    (authority.grant_capability("web", Capability::Adhoc, false)).expect("the capability");
    let owner = authority.session("owner").expect("the owner");
    let text = format!(
        "bundle {BUNDLE} pins {} ({}) edition \"2026-10\" lease 8d\nimport app\n\
         query q () -> Set Text = from u in users select u.name\n",
        log.len(),
        version_hash(log)
    );
    let bundle = Registration::bundle(text).expect("the bundle parses");
    authority.register(&owner, &bundle).expect("it registers");
    (authority.grant(&owner, &format!("grant call {BUNDLE} to web"))).expect("it grants");
    let login = Login {
        role: "web",
        source: "test",
        listener: "test",
        failed: None,
    };
    authority.login(&login).expect("the login is recorded");
    let web = authority.session("web").expect("a session");
    api::task(rt, &web, "from u in users select u.id").expect("the call runs");
    let bob = authority.session("bob").expect("a session");
    let detail = "role `bob` lacks `adhoc`";
    let denied = Error::Rejected {
        reason: RejectReason::Denied {
            detail: detail.to_owned(),
        },
    };
    let got = api::task(rt, &bob, "from u in users select u.id");
    adtb_testkit::refused_as(got, &denied, &format!("denied: {detail}"));
}

/// What a verify reads of a database with three sealed blocks or more past an archive of its
/// first and of the first two entries of its second, one of several rows and one of one, an open
/// entry, the digest exported at its last sealed block and the archive's text.
pub(super) struct Ledgered {
    pub(super) db: Database<SimRuntime>,
    pub(super) file: Gathered,
    pub(super) digest: Vec<u8>,
    pub(super) archive: String,
}

/// Returns the database of seed `seed` in `dir`, built as [`Ledgered`] states. The caller closes
/// it.
pub(super) fn ledgered(rt: &SimRuntime, dir: &Scratch, seed: u64) -> Ledgered {
    let mut rng = Rng::new(seed);
    let options = OpenOptions {
        file_root: Some(dir.path().to_owned()),
        ..open::options(2)
    };
    let mut ids = 0..;
    let mut inserts = |db: &Database<SimRuntime>, rng: &mut Rng| {
        for _ in 0..=rng.below(4) {
            insert(db, ids.next().unwrap());
        }
    };
    let db = open::opened(rt, open::FILE, &Log::new([USERS]), &options);
    inserts(&db, &mut rng);
    for role in ["web", "bob"] {
        db.role_authority().create_role(role).expect("the role");
    }
    db.close().expect("the database closes");
    let db = open::opened(rt, open::FILE, &Log::new([USERS, NOTES]), &options);
    inserts(&db, &mut rng);
    inserts(&db, &mut rng);
    db.close().expect("the database closes");
    let db = open::opened(rt, open::FILE, &Log::new([USERS, NOTES, LABELS]), &options);
    every_event(rt, &db, &[USERS, NOTES, LABELS]);
    inserts(&db, &mut rng);
    sleep(rt, Duration::from_millis(1100));
    export(&db);
    let mut sealed = db.ledger_gathered().ledger;
    sealed.descriptors.sort_by_key(|d| d.position);
    let first = (sealed.seals.iter().min_by_key(|s| s.number)).expect("block 0 is sealed");
    let second = (sealed.descriptors.iter()).position(|d| d.position > first.last);
    let second = second.expect("block 1 holds an entry");
    let through = (sealed.descriptors[..second + 2].iter())
        .flat_map(|d| d.seqs.clone())
        .max()
        .expect("block 0 holds a row");
    sleep(rt, Duration::from_millis(1100));
    run(
        &db,
        &format!(r#"archive audit through {through} to "a.txt""#),
    );
    run(&db, &format!("retire bundle {BUNDLE}"));
    inserts(&db, &mut rng);
    sleep(rt, Duration::from_millis(1100));
    inserts(&db, &mut rng);
    sleep(rt, Duration::from_millis(1100));
    let digest = export(&db);
    let hold = db.hold_seals();
    inserts(&db, &mut rng);
    let file = db.ledger_gathered();
    drop(hold);
    let archive = std::fs::read_to_string(dir.path().join("a.txt")).expect("the archive reads");
    Ledgered {
        db,
        file,
        digest,
        archive,
    }
}

/// Returns the number of each row `archive` holds that no entry of `file` names.
pub(super) fn archived_seqs(archive: &str, file: &Gathered) -> Vec<i64> {
    let named: BTreeSet<i64> = (file.ledger.descriptors.iter())
        .flat_map(|d| d.seqs.iter().copied())
        .collect();
    (archive.split("seq: audit.key(").skip(1))
        .map(|rest| {
            let (seq, _) = rest.split_once(')').expect("a key closes");
            seq.parse().expect("an audit key is a number")
        })
        .filter(|seq| !named.contains(seq))
        .collect()
}

pub(super) fn seq_of(row: &Val) -> i64 {
    match row {
        Val::Ctor(_, fields) => match fields.first() {
            Some(&Val::Int(seq)) => seq,
            _ => panic!("an audit row leads with its seq: {row}"),
        },
        _ => panic!("an audit row is a constructor: {row}"),
    }
}

pub(super) fn at(p: At) -> String {
    format!("{}/{}", p.epoch, p.lsn)
}

/// Returns `row` with its `at` field, its second, one bit flipped.
pub(super) fn flipped(row: &Val) -> Val {
    let Val::Ctor(c, fields) = row else {
        panic!("an audit row is a constructor: {row}")
    };
    let mut fields = fields.to_vec();
    let Val::Instant(t) = fields[1] else {
        panic!("an audit row's second field is its instant: {row}")
    };
    fields[1] = Val::Instant(t ^ 1);
    Val::Ctor(*c, fields.into())
}

/// Returns `row` with its `seq` replaced by `seq`.
pub(super) fn renumbered(row: &Val, seq: i64) -> Val {
    let Val::Ctor(c, fields) = row else {
        panic!("an audit row is a constructor: {row}")
    };
    let mut fields = fields.to_vec();
    fields[0] = Val::Int(seq);
    Val::Ctor(*c, fields.into())
}

/// Returns the BLAKE3-256 of the wire encodings, in `seq` order, of the rows `d` names that `file`,
/// read from `db`, holds.
pub(super) fn stated_rows(db: &Database<SimRuntime>, file: &Gathered, d: &Descriptor) -> [u8; 32] {
    let mut rows: Vec<&Val> = (file.rows.iter())
        .filter(|r| d.seqs.contains(&seq_of(r)))
        .collect();
    rows.sort_by_key(|r| seq_of(r));
    let encoded: Vec<Vec<u8>> = rows.iter().map(|r| db.audit_encoding(r)).collect();
    *blake3::hash(&encoded.concat()).as_bytes()
}

/// Returns the hash of the entry of `d` as security.md states it, `rows` the hash of its rows:
/// BLAKE3-256 of the position, the count of rows and the number of each, each integer as eight
/// little-endian bytes, then `rows`.
pub(super) fn stated_entry(d: &Descriptor, rows: &[u8; 32]) -> [u8; 32] {
    let mut bytes = [d.position.epoch, d.position.lsn, d.seqs.len() as u64]
        .map(u64::to_le_bytes)
        .concat();
    bytes.extend(d.seqs.iter().flat_map(|s| s.to_le_bytes()));
    bytes.extend(rows);
    *blake3::hash(&bytes).as_bytes()
}

/// Returns the RFC 6962 Merkle tree hash of `leaves` with BLAKE3-256, as security.md states it.
pub(super) fn stated_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    let h = |parts: &[&[u8]]| *blake3::hash(&parts.concat()).as_bytes();
    match leaves {
        [] => h(&[]),
        [leaf] => h(&[&[0], leaf]),
        _ => {
            let k = (1..leaves.len())
                .map(|k| 1 << k)
                .take_while(|&p| p < leaves.len());
            let split = k.last().unwrap_or(1);
            let (l, r) = (stated_root(&leaves[..split]), stated_root(&leaves[split..]));
            h(&[&[1], &l, &r])
        }
    }
}

/// The edits of the search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    RowByte,
    RowDeleted,
    /// A row deleted behind a `Truncate` row the editor adds in an open entry.
    RowHidden,
    RowInserted,
    RowsReordered,
    Truncated,
    DescriptorSeqs,
    /// A commit's rows deleted, and its descriptor left naming none.
    NumbersDropped,
    /// A row edited, and an archived row's number added to its descriptor.
    NumberAdded,
    /// A commit's one row deleted, and its number in its descriptor changed to an archived row's,
    /// verified with the archive.
    NumberChanged,
    DescriptorPosition,
    DescriptorMoved,
    EntryHash,
    SealRoot,
    SealHash,
    BlockRemoved,
    /// The file's first blocks removed behind a `Truncate` row the editor adds in an open entry.
    BlocksHidden,
    BlocksReordered,
    Rewritten,
    ArchiveCut,
    ArchiveSpliced,
}

/// The kinds the search draws an edit of; it edits a byte of every row of a sealed block.
const DRAWN: [Kind; 20] = [
    Kind::RowDeleted,
    Kind::RowHidden,
    Kind::RowInserted,
    Kind::RowsReordered,
    Kind::Truncated,
    Kind::DescriptorSeqs,
    Kind::NumbersDropped,
    Kind::NumberAdded,
    Kind::NumberChanged,
    Kind::DescriptorPosition,
    Kind::DescriptorMoved,
    Kind::EntryHash,
    Kind::SealRoot,
    Kind::SealHash,
    Kind::BlockRemoved,
    Kind::BlocksHidden,
    Kind::BlocksReordered,
    Kind::Rewritten,
    Kind::ArchiveCut,
    Kind::ArchiveSpliced,
];

/// What a verify must find after an edit: these findings, and with `exact` no other.
struct Verdict {
    found: BTreeSet<String>,
    exact: bool,
}

/// A copy of what a verify reads, to edit, with the file's sealed blocks in number order and the
/// number of the block the digest names.
#[derive(Clone)]
struct Copy<'l> {
    db: &'l Database<SimRuntime>,
    file: Gathered,
    archive: String,
    seals: Vec<Seal>,
    digest: u64,
    /// The hash of the archive's last block, which the file's first block chains to.
    anchor: [u8; 32],
    /// The constructor of a `Truncate` row, whose removal moves the chain's start.
    truncate: u32,
    /// The places of the `through`, `digest` and `reached` fields of a `Truncate` row.
    reach: [usize; 3],
    /// The constructor of a `Commit` row.
    commit: u32,
}

fn exact(found: Vec<String>) -> Verdict {
    Verdict {
        found: found.into_iter().collect(),
        exact: true,
    }
}

fn within(found: Vec<String>) -> Verdict {
    Verdict {
        found: found.into_iter().collect(),
        exact: false,
    }
}

fn rows_differ(b: u64, d: &Descriptor) -> String {
    format!(
        "block {b}: the rows of the commit at {} differ from their hash in the seal",
        at(d.position)
    )
}

fn entry_differs(b: u64, d: &Descriptor) -> String {
    format!(
        "block {b}: the entry of the commit at {} differs from its hash in the seal",
        at(d.position)
    )
}

/// Returns the finding of the entry of `d` of block `b` that lacks rows `gone` alone, `None` when
/// it lacks every row.
fn split(b: u64, d: &Descriptor, gone: &[i64]) -> Option<String> {
    let listed = |mut seqs: Vec<i64>| {
        seqs.sort_unstable();
        seqs.iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let held: Vec<i64> = (d.seqs.iter().copied())
        .filter(|q| !gone.contains(q))
        .collect();
    (!held.is_empty()).then(|| {
        format!(
            "block {b}: the commit at {} lacks rows {} and holds rows {}, and an archive takes \
             every row of a commit or none",
            at(d.position),
            listed(gone.to_vec()),
            listed(held)
        )
    })
}

fn hash_differs(b: u64) -> String {
    format!("block {b}: its hash differs from the hash of its contents and the block before")
}

fn unnamed(seq: i64) -> String {
    format!("row {seq}: no entry names it")
}

/// Returns the end of a finding of what only a `Truncate` row the digest does not cover explains.
fn uncovered() -> &'static str {
    "only a `Truncate` row past the block of the digest given accounts for that, so the digest \
     does not cover the archive: give the archives, or a digest exported after it"
}

fn no_block(n: u64) -> String {
    format!("block {n}: the ledger holds no block {n}, which the digest names")
}

impl Copy<'_> {
    /// Returns the descriptors block `s` holds, in position order.
    fn held(&self, s: &Seal) -> Vec<Descriptor> {
        let mut held: Vec<Descriptor> = (self.file.ledger.descriptors.iter())
            .filter(|d| s.first <= d.position && d.position <= s.last)
            .cloned()
            .collect();
        held.sort_by_key(|d| d.position);
        held
    }

    /// Returns each row the file holds of a sealed block, with the block and the descriptor of its
    /// entry.
    fn sealed_rows(&self) -> Vec<(i64, u64, Descriptor)> {
        let present: BTreeSet<i64> = self.file.rows.iter().map(seq_of).collect();
        (self.seals.iter())
            .flat_map(|s| {
                (self.held(s).into_iter()).flat_map(move |d| {
                    d.seqs
                        .clone()
                        .into_iter()
                        .map(move |q| (q, s.number, d.clone()))
                })
            })
            .filter(|(q, ..)| present.contains(q))
            .collect()
    }

    /// Returns the entries of the file's first block whose rows the archive took.
    fn archived_entries(&self) -> Vec<Descriptor> {
        let present: BTreeSet<i64> = self.file.rows.iter().map(seq_of).collect();
        (self.held(&self.seals[0]).into_iter())
            .filter(|d| d.seqs.iter().all(|q| !present.contains(q)))
            .collect()
    }

    fn row_index(&self, seq: i64) -> usize {
        (self.file.rows.iter())
            .position(|r| seq_of(r) == seq)
            .unwrap_or_else(|| panic!("row {seq} is present"))
    }

    fn top_seq(&self) -> i64 {
        let named = (self.file.ledger.descriptors.iter()).flat_map(|d| d.seqs.clone());
        (self.file.rows.iter().map(seq_of))
            .chain(named)
            .max()
            .expect("a row")
    }

    fn seal_mut(&mut self, n: u64) -> &mut Seal {
        (self.file.ledger.seals.iter_mut())
            .find(|s| s.number == n)
            .expect("the block is sealed")
    }

    fn descriptor_mut(&mut self, d: &Descriptor) -> &mut Descriptor {
        (self.file.ledger.descriptors.iter_mut())
            .find(|x| *x == d)
            .expect("the ledger holds the descriptor")
    }

    /// Returns the block that holds the `Truncate` row the archive wrote.
    fn truncate_block(&self) -> u64 {
        (self.sealed_rows().into_iter())
            .find(|(seq, ..)| {
                let row = &self.file.rows[self.row_index(*seq)];
                matches!(row, Val::Ctor(c, _) if *c == self.truncate)
            })
            .map(|(_, b, _)| b)
            .expect("the archive's row is sealed")
    }

    /// Returns the blocks drawn by `rng` at or before the digest's.
    fn drawn_block(&self, rng: &mut Rng) -> Seal {
        let reached: Vec<&Seal> = (self.seals.iter())
            .filter(|s| s.number <= self.digest)
            .collect();
        (*rng.pick(&reached)).clone()
    }

    fn after(&self, b: u64) -> Option<u64> {
        self.seals.iter().map(|s| s.number).find(|&n| n == b + 1)
    }

    /// Remove block `b`'s seal, its descriptors and the rows they name.
    fn remove_block(&mut self, b: u64) {
        let s = self.seals.iter().find(|s| s.number == b).unwrap().clone();
        let gone: BTreeSet<i64> = self.held(&s).iter().flat_map(|d| d.seqs.clone()).collect();
        self.file.ledger.seals.retain(|x| x.number != b);
        (self.file.ledger.descriptors).retain(|d| d.position < s.first || s.last < d.position);
        self.file.rows.retain(|r| !gone.contains(&seq_of(r)));
    }

    /// Add a `Truncate` row reaching row `through` of every commit there is and stating `digest`, or the latest one's when
    /// `None`, and the entry naming it past the last commit.
    fn forge(&mut self, through: i64, digest: Option<Vec<u8>>) {
        let latest = (self.file.rows.iter())
            .filter(|r| matches!(r, Val::Ctor(c, _) if *c == self.truncate))
            .max_by_key(|r| seq_of(r))
            .expect("the archive wrote a row")
            .clone();
        let seq = self.top_seq() + 1;
        let Val::Ctor(c, fields) = renumbered(&latest, seq) else {
            unreachable!("an audit row is a constructor")
        };
        let mut fields = fields.to_vec();
        fields[self.reach[0]] = Val::Int(through);
        if let Some(digest) = digest {
            fields[self.reach[1]] = Val::Bytes(digest.into());
        }
        let last = (self.file.ledger.descriptors.iter())
            .map(|d| d.position)
            .max()
            .expect("an entry is open");
        let all = [last.epoch, last.lsn, 0].map(|n| Val::Int(n.cast_signed()));
        fields[self.reach[2]] = Val::Ctor(0, all.to_vec().into());
        self.file.rows.push(Val::Ctor(c, fields.into()));
        self.file.ledger.descriptors.push(Descriptor {
            position: At {
                epoch: last.epoch,
                lsn: last.lsn + 1,
            },
            seqs: vec![seq],
        });
    }

    /// Returns the first block that no `Truncate` row but one [`Copy::forge`] added says is
    /// archived.
    fn archived_to(&self) -> u64 {
        let truncates = (self.file.rows.iter())
            .filter(|r| matches!(r, Val::Ctor(c, _) if *c == self.truncate))
            .count();
        if truncates > 1 {
            self.seals[0].number
        } else {
            0
        }
    }

    /// Apply an edit of kind `kind` drawn by `rng`. Returns what a verify must find and whether
    /// it reads the archive.
    fn edit(&mut self, kind: Kind, rng: &mut Rng) -> (Verdict, bool) {
        match kind {
            Kind::RowDeleted
            | Kind::RowHidden
            | Kind::RowInserted
            | Kind::RowsReordered
            | Kind::Truncated
            | Kind::DescriptorSeqs
            | Kind::NumbersDropped
            | Kind::NumberAdded
            | Kind::DescriptorPosition
            | Kind::DescriptorMoved => (self.edit_rows(kind, rng), false),
            Kind::NumberChanged => (self.edit_rows(kind, rng), true),
            Kind::ArchiveCut | Kind::ArchiveSpliced => (self.edit_archive(kind, rng), true),
            _ => (self.edit_seals(kind, rng), false),
        }
    }

    /// Apply an edit of rows or descriptors of kind `kind` drawn by `rng`. Returns what a verify
    /// must find.
    fn edit_rows(&mut self, kind: Kind, rng: &mut Rng) -> Verdict {
        let rows = self.sealed_rows();
        match kind {
            Kind::RowDeleted => {
                let (seq, b, d) = rng.pick(&rows).clone();
                let i = self.row_index(seq);
                let row = self.file.rows.remove(i);
                let gone = vec![split(b, &d, &[seq]).unwrap_or_else(|| {
                    format!(
                        "block {b}: row {seq}, which the commit at {} wrote, is gone",
                        at(d.position)
                    )
                })];
                if matches!(row, Val::Ctor(c, _) if c == self.truncate) {
                    within(gone)
                } else {
                    exact(gone)
                }
            }
            Kind::RowHidden => self.hidden(rng),
            Kind::RowInserted => {
                let seq = self.top_seq() + 1;
                let row = renumbered(rng.pick(&self.file.rows), seq);
                self.file.rows.push(row);
                exact(vec![unnamed(seq)])
            }
            Kind::RowsReordered => {
                let (a, b) = loop {
                    let (a, b) = (rng.pick(&rows), rng.pick(&rows));
                    let (ra, rb) = (
                        &self.file.rows[self.row_index(a.0)],
                        &self.file.rows[self.row_index(b.0)],
                    );
                    if renumbered(ra, 0) != renumbered(rb, 0) {
                        break (a.clone(), b.clone());
                    }
                };
                let (ia, ib) = (self.row_index(a.0), self.row_index(b.0));
                let (ra, rb) = (self.file.rows[ia].clone(), self.file.rows[ib].clone());
                self.file.rows[ia] = renumbered(&rb, a.0);
                self.file.rows[ib] = renumbered(&ra, b.0);
                within(vec![rows_differ(a.1, &a.2), rows_differ(b.1, &b.2)])
            }
            Kind::Truncated => {
                let from = self.drawn_block(rng);
                let cut = from.first;
                let gone: BTreeSet<i64> = (self.file.ledger.descriptors.iter())
                    .filter(|d| d.position >= cut)
                    .flat_map(|d| d.seqs.clone())
                    .collect();
                self.file.ledger.seals.retain(|s| s.number < from.number);
                self.file.ledger.descriptors.retain(|d| d.position < cut);
                self.file.rows.retain(|r| !gone.contains(&seq_of(r)));
                within(vec![no_block(self.digest)])
            }
            Kind::DescriptorSeqs
            | Kind::NumbersDropped
            | Kind::NumberAdded
            | Kind::NumberChanged => self.edit_numbers(kind, rng),
            Kind::DescriptorPosition => {
                let (_, b, d) = rng.pick(&rows).clone();
                let s = self.seals.iter().find(|s| s.number == b).unwrap().clone();
                let moved = At {
                    epoch: s.last.epoch,
                    lsn: s.last.lsn + 1,
                };
                assert!(
                    self.file
                        .ledger
                        .descriptors
                        .iter()
                        .all(|x| x.position != moved),
                    "no commit lies at {moved:?}"
                );
                let edited = (self.file.ledger.descriptors.iter_mut())
                    .find(|x| **x == d)
                    .unwrap();
                edited.position = moved;
                let n = s.entries.len();
                within(vec![format!(
                    "block {b}: it counts {n} entries and the ledger holds {} of it",
                    n - 1
                )])
            }
            Kind::DescriptorMoved => self.moved(rng),
            _ => unreachable!("{kind:?} edits no row"),
        }
    }

    /// Apply an edit of the numbers a descriptor lists, of kind `kind` drawn by `rng`. Returns what
    /// a verify must find.
    fn edit_numbers(&mut self, kind: Kind, rng: &mut Rng) -> Verdict {
        let rows = self.sealed_rows();
        match kind {
            Kind::DescriptorSeqs => {
                let several: Vec<&(i64, u64, Descriptor)> =
                    rows.iter().filter(|(_, _, d)| d.seqs.len() >= 2).collect();
                let (_, b, d) = (*rng.pick(&several)).clone();
                let dropped = *d.seqs.last().unwrap();
                let edited = (self.file.ledger.descriptors.iter_mut())
                    .find(|x| **x == d)
                    .unwrap();
                edited.seqs.pop();
                exact(vec![
                    entry_differs(b, &d),
                    rows_differ(b, &d),
                    unnamed(dropped),
                ])
            }
            Kind::NumbersDropped => {
                let (_, b, d) = rng.pick(&rows).clone();
                self.file.rows.retain(|r| !d.seqs.contains(&seq_of(r)));
                self.descriptor_mut(&d).seqs.clear();
                within(vec![entry_differs(b, &d)])
            }
            Kind::NumberAdded => {
                let (seq, b, d) = rng.pick(&rows).clone();
                let archived = *rng.pick(&archived_seqs(&self.archive, &self.file));
                let i = self.row_index(seq);
                self.file.rows[i] = flipped(&self.file.rows[i]);
                let edited = self.descriptor_mut(&d);
                edited.seqs.push(archived);
                let mut found = vec![entry_differs(b, edited)];
                found.extend(split(b, edited, &[archived]));
                exact(found)
            }
            Kind::NumberChanged => {
                let covered = self.truncate_block();
                let alone: Vec<_> = (rows.iter())
                    .filter(|(_, b, d)| *b < covered && d.seqs.len() == 1)
                    .collect();
                let (seq, b, d) = (*rng.pick(&alone)).clone();
                let archived = *rng.pick(&archived_seqs(&self.archive, &self.file));
                let i = self.row_index(seq);
                self.file.rows.remove(i);
                self.descriptor_mut(&d).seqs = vec![archived];
                within(vec![entry_differs(b, &d)])
            }
            _ => unreachable!("{kind:?} edits no number"),
        }
    }

    /// Delete a row of a block at or before the digest's behind a `Truncate` row that reaches it.
    fn hidden(&mut self, rng: &mut Rng) -> Verdict {
        let rows = self.sealed_rows();
        let latest = rng.below(2) == 0;
        let reached: Vec<_> = (rows.iter())
            .filter(|(_, b, _)| *b <= self.digest)
            .collect();
        let (seq, b, d) = (*rng.pick(&reached)).clone();
        self.forge(if latest { self.top_seq() } else { seq }, None);
        let i = self.row_index(seq);
        self.file.rows.remove(i);
        let hidden = split(b, &d, &[seq]).unwrap_or_else(|| {
            format!(
                "block {b}: 1 of its entries lack a row, the first gone row {seq}, and {}",
                uncovered()
            )
        });
        let mut found = vec![hidden];
        if self.archived_to() == 0 {
            let last = self.seals[0].number - 1;
            let archived = self.archived_entries();
            let least = archived.iter().flat_map(|d| &d.seqs).min();
            found.push(format!(
                "block {}: {} of its entries lack a row, the first gone row {}, and {}",
                self.seals[0].number,
                archived.len(),
                least.expect("the archive took an entry of the first block left"),
                uncovered()
            ));
            found.push(format!(
                "blocks 0 to {last}: they are gone, and {}",
                uncovered()
            ));
        }
        exact(found)
    }

    /// Move the position of a descriptor whose entry holds no `Commit` row to one between its
    /// neighbours in its block.
    fn moved(&mut self, rng: &mut Rng) -> Verdict {
        let commits: BTreeSet<i64> = (self.file.rows.iter())
            .filter(|r| matches!(r, Val::Ctor(c, _) if *c == self.commit))
            .map(seq_of)
            .collect();
        let mut inner = Vec::new();
        for s in &self.seals {
            for w in self.held(s).windows(3) {
                let next = At {
                    epoch: w[1].position.epoch,
                    lsn: w[1].position.lsn + 1,
                };
                if next < w[2].position && w[1].seqs.iter().all(|q| !commits.contains(q)) {
                    inner.push((s.number, w[1].clone(), next));
                }
            }
        }
        let (b, d, next) = rng.pick(&inner).clone();
        let edited = (self.file.ledger.descriptors.iter_mut())
            .find(|x| **x == d)
            .unwrap();
        edited.position = next;
        exact(vec![entry_differs(b, edited)])
    }

    /// Apply an edit of seals of kind `kind` drawn by `rng`. Returns what a verify must find.
    fn edit_seals(&mut self, kind: Kind, rng: &mut Rng) -> Verdict {
        match kind {
            Kind::EntryHash => {
                let s = rng.pick(&self.seals).clone();
                let i = rng.below(s.entries.len() as u64) as usize;
                let d = self.held(&s)[i].clone();
                self.seal_mut(s.number).entries[i].hash[0] ^= 1;
                exact(vec![
                    entry_differs(s.number, &d),
                    format!(
                        "block {}: its root differs from the root of its entries' hashes",
                        s.number
                    ),
                ])
            }
            Kind::SealRoot => {
                let b = rng.pick(&self.seals).number;
                self.seal_mut(b).root[0] ^= 1;
                exact(vec![
                    format!("block {b}: its root differs from the root of its entries' hashes"),
                    hash_differs(b),
                ])
            }
            Kind::SealHash => {
                let b = rng.pick(&self.seals).number;
                self.seal_mut(b).hash[0] ^= 1;
                let mut found = vec![hash_differs(b)];
                found.extend(self.after(b).map(hash_differs));
                if b == self.digest {
                    found.push(format!(
                        "block {b}: its digest differs from the digest given"
                    ));
                }
                exact(found)
            }
            Kind::BlockRemoved => {
                let b = self.drawn_block(rng).number;
                self.remove_block(b);
                let mut found = Vec::new();
                if let Some(next) = self.after(b) {
                    found.push(format!("block {b}: it is missing"));
                    found.push(hash_differs(next));
                }
                if b == self.digest {
                    found.push(no_block(b));
                }
                within(found)
            }
            Kind::BlocksHidden => {
                let to = self.drawn_block(rng);
                let gone: Vec<u64> = (self.seals.iter())
                    .map(|s| s.number)
                    .filter(|&n| n <= to.number)
                    .collect();
                let through = (gone.iter())
                    .flat_map(|&n| self.held(&self.seals[(n - self.seals[0].number) as usize]))
                    .flat_map(|d| d.seqs)
                    .max()
                    .expect("a block holds a row");
                let mut head = [to.number, to.last.epoch, to.last.lsn]
                    .map(u64::to_le_bytes)
                    .concat();
                head.extend(to.hash);
                self.forge(through, Some(head));
                for b in gone {
                    self.remove_block(b);
                }
                let from = self.archived_to();
                exact(vec![format!(
                    "blocks {from} to {}: they are gone, and {}",
                    to.number,
                    uncovered()
                )])
            }
            Kind::BlocksReordered => {
                let pairs: Vec<u64> = (self.seals.iter())
                    .map(|s| s.number)
                    .filter(|&b| self.after(b).is_some())
                    .collect();
                let b = *rng.pick(&pairs);
                self.seal_mut(b).number = u64::MAX;
                self.seal_mut(b + 1).number = b;
                self.seal_mut(u64::MAX).number = b + 1;
                within(vec![hash_differs(b)])
            }
            Kind::Rewritten => self.rewritten(rng),
            _ => unreachable!("{kind:?} edits no seal"),
        }
    }

    /// Apply an edit of the archive of kind `kind` drawn by `rng`. Returns what a verify with the
    /// archive must find.
    fn edit_archive(&mut self, kind: Kind, rng: &mut Rng) -> Verdict {
        match kind {
            Kind::ArchiveCut => {
                let at = (self.archive.rfind("\nseal ")).expect("the archive holds a seal") + 1;
                let end = self.archive[at..]
                    .find('\n')
                    .map_or(self.archive.len(), |e| at + e + 1);
                let cut: Vec<&str> = self.archive[at..end].split(' ').collect();
                let n: u64 = cut[1].parse().expect("a seal line leads with its number");
                self.archive.replace_range(at..end, "");
                within(vec![format!("block {n}: it is missing")])
            }
            Kind::ArchiveSpliced => {
                let lines: Vec<&str> = (self.archive.lines())
                    .skip_while(|l| *l != "data catalog::audit")
                    .skip(1)
                    .take_while(|l| *l != "ledger")
                    .collect();
                let line = *rng.pick(&lines);
                let seq = self.top_seq() + 1;
                let (head, rest) = line
                    .split_once("seq: audit.key(")
                    .expect("a row prints its seq");
                let (_, tail) = rest.split_once(')').unwrap();
                let spliced = format!("{head}seq: audit.key({seq}){tail}\n");
                let at = self.archive.find("ledger\n").expect("a ledger part");
                self.archive.insert_str(at, &spliced);
                exact(vec![unnamed(seq)])
            }
            _ => unreachable!("{kind:?} edits no archive"),
        }
    }

    /// Edit a row of a sealed block at or before the digest's, and rewrite its entry hash, its
    /// block's root and hash and the hash of every later block to agree.
    fn rewritten(&mut self, rng: &mut Rng) -> Verdict {
        let rows: Vec<(i64, u64, Descriptor)> = (self.sealed_rows().into_iter())
            .filter(|(_, b, _)| *b <= self.digest)
            .collect();
        let (seq, b, d) = rng.pick(&rows).clone();
        let i = self.row_index(seq);
        self.file.rows[i] = flipped(&self.file.rows[i]);
        let rehashed = stated_rows(self.db, &self.file, &d);
        let restated = SealedEntry {
            hash: stated_entry(&d, &rehashed),
            rows: rehashed,
        };
        let s = self.seals.iter().find(|s| s.number == b).unwrap().clone();
        let e = self.held(&s).iter().position(|x| *x == d).unwrap();
        let (mut previous, anchor) = (None, self.anchor);
        for n in b..=self.seals.last().unwrap().number {
            let before = (self.seals.iter())
                .find(|s| s.number + 1 == n)
                .map(|s| s.hash);
            let seal = self.seal_mut(n);
            if n == b {
                seal.entries[e] = restated;
                seal.root = stated_root(&seal.hashes());
            }
            let prev = previous.or(before).unwrap_or(anchor);
            seal.hash = super::ledger::stated_hash(prev, seal);
            previous = Some(seal.hash);
        }
        Verdict {
            found: [format!(
                "block {}: its digest differs from the digest given",
                self.digest
            )]
            .into(),
            exact: true,
        }
    }
}

/// Returns the hash of the last block the archive `text` holds, the ninth word of its last seal
/// line as interop.md lays out the ledger lines of a dump's `audit` entry.
pub(super) fn archived_head(text: &str) -> [u8; 32] {
    let line = (text.lines().rfind(|l| l.starts_with("seal "))).expect("the archive holds a seal");
    let hash = line.split(' ').nth(8).expect("a seal line holds its hash");
    unhex(hash).try_into().expect("a hash is 32 bytes")
}

/// Check that the findings of a verify of `c`, with its archive when `archived`, are what
/// `verdict` states, `digest` the digest exported.
fn check(c: &Copy<'_>, (verdict, archived): (Verdict, bool), digest: &[u8], what: &str) {
    let archives: &[&str] = if archived { &[&c.archive] } else { &[] };
    let found: BTreeSet<String> = (c.db.ledger_findings(&c.file, archives, digest))
        .into_iter()
        .collect();
    if verdict.exact {
        assert_eq!(verdict.found, found, "{what}");
    } else {
        assert!(
            verdict.found.is_subset(&found),
            "{what}: {:?} not among {found:?}",
            verdict.found
        );
    }
}

#[test]
fn ledger_verify_finds_every_edit_of_the_search_and_passes_an_unedited_ledger() {
    let mut kinds: BTreeMap<Kind, usize> = BTreeMap::new();
    let mut ctors = BTreeSet::new();
    let mut seeds = 0;
    for seed in sweep(80..83) {
        seeds += 1;
        let dir = Scratch::new("ledger-verify", &format!("seed-{seed}"));
        let mut sim = Sim::new(seed, Config::default());
        let (dir, kinds, ctors) = (&dir, &mut kinds, &mut ctors);
        finished(&mut sim, move |rt| {
            let l = ledgered(&rt, dir, seed);
            let mut seals = l.file.ledger.seals.clone();
            seals.sort_by_key(|s| s.number);
            let digest = u64::from_le_bytes(l.digest[..8].try_into().unwrap());
            let last = seals.last().expect("a block is sealed");
            assert!(
                seals.len() >= 3,
                "seed {seed}: three blocks sealed: {seals:?}"
            );
            assert_eq!(
                last.number, digest,
                "seed {seed}: the digest is the last block's"
            );
            assert!(
                (l.file.ledger.descriptors.iter()).any(|d| d.position > last.last),
                "seed {seed}: an entry is open"
            );
            let base = Copy {
                db: &l.db,
                file: l.file.clone(),
                archive: l.archive.clone(),
                seals,
                digest,
                anchor: archived_head(&l.archive),
                truncate: Codec::<AuditRow>::new(l.db.tested_catalog().schema())
                    .place(TRUNCATE_HEAD.seq)
                    .0,
                reach: [TRUNCATE_THROUGH, TRUNCATE_DIGEST, TRUNCATE_REACHED].map(|field| {
                    Codec::<AuditRow>::new(l.db.tested_catalog().schema())
                        .place(field)
                        .1
                }),
                commit: Codec::<AuditRow>::new(l.db.tested_catalog().schema())
                    .place(COMMIT_HEAD.seq)
                    .0,
            };
            for archived in [false, true] {
                let clean = Verdict {
                    found: BTreeSet::new(),
                    exact: true,
                };
                check(
                    &base,
                    (clean, archived),
                    &l.digest,
                    &format!("seed {seed}, unedited"),
                );
            }
            for (seq, b, d) in base.sealed_rows() {
                let mut c = base.clone();
                let i = c.row_index(seq);
                ctors.insert(match &c.file.rows[i] {
                    Val::Ctor(tag, _) => *tag,
                    _ => unreachable!("an audit row is a constructor"),
                });
                c.file.rows[i] = flipped(&c.file.rows[i]);
                let verdict = Verdict {
                    found: [rows_differ(b, &d)].into(),
                    exact: true,
                };
                check(
                    &c,
                    (verdict, false),
                    &l.digest,
                    &format!("seed {seed}, row {seq}"),
                );
                *kinds.entry(Kind::RowByte).or_default() += 1;
            }
            let mut rng = Rng::new(seed);
            for kind in DRAWN {
                let mut c = base.clone();
                let edited = c.edit(kind, &mut rng);
                check(&c, edited, &l.digest, &format!("seed {seed}, {kind:?}"));
                *kinds.entry(kind).or_default() += 1;
            }
            l.db.close().expect("the database closes");
        });
    }
    assert_reached("seeds", seeds, 1);
    for kind in [&[Kind::RowByte][..], &DRAWN[..]].concat() {
        let n = kinds.get(&kind).copied().unwrap_or(0);
        assert_reached(&format!("{kind:?}"), n, 1);
    }
    assert_reached(
        "audit constructors whose row is edited",
        ctors.len(),
        AUDIT_CTORS,
    );
}

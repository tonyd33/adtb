//! `ledger verify` without the archives over each edit of a commit's rows and its descriptor, and
//! each two in order: each is a finding naming the commit.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, every_case, sweep};
use adtb_testkit::scratch::Scratch;

use crate::api::Gathered;
use crate::catalog::{At, AuditRow, Codec, Descriptor, Seal, TRUNCATE_HEAD};
use crate::exec::Val;

use crate::runtime::Threads as _;
use crate::steps::Step;
use crate::test_world::open;
use crate::{Log, OpenOptions};

use super::ledger::stated_hash;
use super::ledger_verify::{
    Ledgered, USERS, archived_head, archived_seqs, at, export, flipped, insert, ledgered, run,
    seq_of, stated_entry, stated_root, stated_rows,
};

/// An edit of the rows a commit wrote or of its descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Edit {
    RowByte,
    LastRowDeleted,
    RowsDeleted,
    LastNumberDropped,
    NumbersCleared,
    /// An archived row's number added.
    NumberAdded,
    /// The last number changed to an archived row's.
    NumberChanged,
    /// Every number changed to an archived row's.
    NumbersChanged,
    NumbersReversed,
    PositionMoved,
    /// The hash of the rows the seal keeps.
    RowsHashFlipped,
    /// The hash of the entry the seal keeps.
    EntryHashFlipped,
    /// The seal's hash of the rows changed to that of the rows the file holds.
    RowsHashRestated,
    /// The seal's hash of the entry changed to that of what the descriptor and the seal hold.
    EntryHashRestated,
    /// The numbers, the hash of the rows, both hashes, or all three exchanged with another commit's.
    NumbersSwapped,
    RowsHashesSwapped,
    HashesSwapped,
    ContentsSwapped,
}

const EDITS: [Edit; 18] = [
    Edit::RowByte,
    Edit::LastRowDeleted,
    Edit::RowsDeleted,
    Edit::LastNumberDropped,
    Edit::NumbersCleared,
    Edit::NumberAdded,
    Edit::NumberChanged,
    Edit::NumbersChanged,
    Edit::NumbersReversed,
    Edit::PositionMoved,
    Edit::RowsHashFlipped,
    Edit::EntryHashFlipped,
    Edit::RowsHashRestated,
    Edit::EntryHashRestated,
    Edit::NumbersSwapped,
    Edit::RowsHashesSwapped,
    Edit::HashesSwapped,
    Edit::ContentsSwapped,
];

/// Every row of a commit deleted, its numbers changed to those of archived rows, and then its
/// entry's hash restated to agree.
const ATTACK: [Edit; 3] = [
    Edit::RowsDeleted,
    Edit::NumbersChanged,
    Edit::EntryHashRestated,
];

/// A number and the seal's hash of the rows changed together.
const BOTH: [Edit; 2] = [Edit::NumberChanged, Edit::RowsHashFlipped];

/// Whether the rows of a commit are archived, or the file holds them and its block comes before
/// that of the archive's `Truncate` row or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rows {
    Archived,
    Before,
    After,
}

/// The kinds of commit the search edits: where its rows are, and whether it wrote several.
const COMMITS: [(Rows, bool); 5] = [
    (Rows::Archived, false),
    (Rows::Archived, true),
    (Rows::Before, false),
    (Rows::Before, true),
    (Rows::After, false),
];

/// Where the seals of a ledger keep an entry: the index of its seal, the number of its block and
/// the entry's index there.
#[derive(Clone, Copy)]
struct Place {
    seal: usize,
    block: u64,
    entry: usize,
}

/// The commits of one ledger the search edits and what it edits them with.
struct Targets<'l> {
    l: &'l Ledgered,
    /// Each descriptor of a sealed block at or before the digest's, by its index.
    sealed: BTreeMap<usize, Place>,
    /// Numbers of archived rows that no descriptor of the file names.
    archived: Vec<i64>,
}

impl<'l> Targets<'l> {
    fn of(l: &'l Ledgered) -> Targets<'l> {
        let digest = u64::from_le_bytes(l.digest[..8].try_into().unwrap());
        let ledger = &l.file.ledger;
        let mut sealed = BTreeMap::new();
        for (seal, s) in ledger.seals.iter().enumerate() {
            let mut held: Vec<usize> = (0..ledger.descriptors.len())
                .filter(|&i| {
                    let p = ledger.descriptors[i].position;
                    s.number <= digest && s.first <= p && p <= s.last
                })
                .collect();
            held.sort_by_key(|&i| ledger.descriptors[i].position);
            let block = s.number;
            let places = held.into_iter().enumerate();
            sealed.extend(places.map(|(entry, i)| (i, Place { seal, block, entry })));
        }
        Targets {
            l,
            sealed,
            archived: archived_seqs(&l.archive, &l.file),
        }
    }

    fn descriptor(&self, i: usize) -> &Descriptor {
        &self.l.file.ledger.descriptors[i]
    }

    /// Returns the index of each commit of the kind `kind`.
    fn commits(&self, (rows, several): (Rows, bool)) -> Vec<usize> {
        let present: BTreeSet<i64> = self.l.file.rows.iter().map(seq_of).collect();
        let (truncate, _) =
            Codec::<AuditRow>::new(self.l.db.tested_catalog().schema()).place(TRUNCATE_HEAD.seq);
        let truncate = (self.l.file.rows.iter())
            .find(|r| matches!(r, Val::Ctor(c, _) if *c == truncate))
            .map(seq_of)
            .expect("the archive wrote a row");
        let block = |seq: i64| {
            (self.sealed.iter())
                .find(|(i, _)| self.descriptor(**i).seqs.contains(&seq))
                .map(|(_, at)| at.block)
        };
        let archive = block(truncate).expect("the archive's row is sealed");
        (self.sealed.iter())
            .filter(|(i, at)| {
                let seqs = &self.descriptor(**i).seqs;
                let of = match (seqs.iter().any(|q| present.contains(q)), at.block < archive) {
                    (false, _) => Rows::Archived,
                    (true, true) => Rows::Before,
                    (true, false) => Rows::After,
                };
                (of, seqs.len() > 1) == (rows, several)
            })
            .map(|(i, _)| *i)
            .collect()
    }

    /// Apply `edit` to the commit at index `i` of `file`, `other` the index of the one it
    /// exchanges with.
    fn apply(&self, file: &mut Gathered, edit: Edit, i: usize, other: usize) {
        let d = file.ledger.descriptors[i].clone();
        let named = |r: &Val| d.seqs.contains(&seq_of(r));
        let last = file.rows.iter().filter(|r| named(r)).map(seq_of).max();
        let restated = stated_rows(&self.l.db, file, &d);
        let (here, there) = (self.sealed[&i], self.sealed[&other]);
        let kept = file.ledger.seals[there.seal].entries[there.entry];
        let to = &mut file.ledger.descriptors[i];
        let entry = &mut file.ledger.seals[here.seal].entries[here.entry];
        match edit {
            Edit::RowByte => {
                for r in file.rows.iter_mut().filter(|r| Some(seq_of(r)) == last) {
                    *r = flipped(r);
                }
            }
            Edit::LastRowDeleted => file.rows.retain(|r| Some(seq_of(r)) != last),
            Edit::RowsDeleted => file.rows.retain(|r| !named(r)),
            Edit::LastNumberDropped => {
                to.seqs.pop();
            }
            Edit::NumbersCleared => to.seqs.clear(),
            Edit::NumberAdded => to.seqs.push(self.archived[0]),
            Edit::NumberChanged => {
                if let Some(q) = to.seqs.last_mut() {
                    *q = self.archived[1];
                }
            }
            Edit::NumbersChanged => {
                let n = to.seqs.len();
                to.seqs = self.archived[2..2 + n].to_vec();
            }
            Edit::NumbersReversed => to.seqs.reverse(),
            Edit::PositionMoved => to.position.lsn += 1,
            Edit::RowsHashFlipped => entry.rows[0] ^= 1,
            Edit::EntryHashFlipped => entry.hash[0] ^= 1,
            Edit::RowsHashRestated => entry.rows = restated,
            Edit::EntryHashRestated => entry.hash = stated_entry(&d, &entry.rows),
            Edit::NumbersSwapped
            | Edit::RowsHashesSwapped
            | Edit::HashesSwapped
            | Edit::ContentsSwapped => {
                let mine = *entry;
                if edit != Edit::NumbersSwapped {
                    entry.rows = kept.rows;
                    file.ledger.seals[there.seal].entries[there.entry].rows = mine.rows;
                }
                if matches!(edit, Edit::HashesSwapped | Edit::ContentsSwapped) {
                    file.ledger.seals[here.seal].entries[here.entry].hash = kept.hash;
                    file.ledger.seals[there.seal].entries[there.entry].hash = mine.hash;
                }
                if matches!(edit, Edit::NumbersSwapped | Edit::ContentsSwapped) {
                    let descriptors = &mut file.ledger.descriptors;
                    descriptors[i].seqs = std::mem::replace(&mut descriptors[other].seqs, d.seqs);
                }
            }
        }
    }

    /// Returns whether the commit at index `i` is in `file` as it was: its descriptor, the rows it
    /// names and what the seal keeps of its entry.
    fn unedited(&self, file: &Gathered, i: usize, at: Place) -> bool {
        let d = self.descriptor(i);
        let of = |file: &Gathered| {
            let rows = file.rows.iter().filter(|r| d.seqs.contains(&seq_of(r)));
            (
                file.ledger.descriptors.contains(d),
                rows.cloned().collect::<Vec<Val>>(),
                file.ledger.seals[at.seal].entries[at.entry],
            )
        };
        of(file) == of(&self.l.file)
    }

    /// Apply `edits` in order to the commit at index `i`, exchanging with that at `other`, and
    /// check that a verify without the archives finds each commit left other than it was. Returns
    /// whether the edits left the ledger other than it was, each changing what the one before left.
    fn found(&self, edits: &[Edit], i: usize, other: usize, what: &str) -> bool {
        let mut file = self.l.file.clone();
        for &edit in edits {
            let before = file.clone();
            self.apply(&mut file, edit, i, other);
            if file.ledger == before.ledger && file.rows == before.rows {
                return false;
            }
        }
        let changed: Vec<(u64, At)> = (self.sealed.iter())
            .filter(|&(&i, &at)| !self.unedited(&file, i, at))
            .map(|(&i, at)| (at.block, self.descriptor(i).position))
            .collect();
        if changed.is_empty() {
            return false;
        }
        let found = self.l.db.ledger_findings(&file, &[], &self.l.digest);
        let blocks =
            (edits.iter()).any(|e| matches!(e, Edit::PositionMoved | Edit::EntryHashRestated));
        for (b, p) in changed {
            let commit = format!("the commit at {} ", at(p));
            let block = format!("block {b}: ");
            assert!(
                (found.iter()).any(|f| f.contains(&commit) || blocks && f.starts_with(&block)),
                "{what}, {edits:?}: no finding names {commit}: {found:?}"
            );
        }
        true
    }
}

/// Contract: verified against a digest and without the archives, an edit of the rows or the
/// descriptor of a commit in a block the digest covers is a finding naming the commit, whether the
/// file holds its rows or an archive took them. The digest covers the archive's `Truncate` row.
#[test]
fn every_edit_of_a_commit_and_every_two_are_found_without_the_archives() {
    let mut reached: BTreeMap<Vec<Edit>, BTreeSet<(Rows, bool)>> = BTreeMap::new();
    for seed in sweep(90..91) {
        let dir = Scratch::new("ledger-edits", &format!("seed-{seed}"));
        let mut sim = Sim::new(seed, Config::default());
        let (dir, reached) = (&dir, &mut reached);
        finished(&mut sim, move |rt| {
            let l = ledgered(&rt, dir, seed);
            let t = Targets::of(&l);
            for (&i, at) in &t.sealed {
                let d = t.descriptor(i);
                let kept = l.file.ledger.seals[at.seal].entries[at.entry];
                assert_eq!(
                    stated_entry(d, &kept.rows),
                    kept.hash,
                    "seed {seed}: the stated hash of {d:?}"
                );
            }
            let clean = l.db.ledger_findings(&l.file, &[], &l.digest);
            assert_eq!(Vec::<String>::new(), clean, "seed {seed}, unedited");
            let mut rng = Rng::new(seed);
            let targets = COMMITS.map(|kind| {
                let of_kind = t.commits(kind);
                assert!(!of_kind.is_empty(), "seed {seed}: a commit of {kind:?}");
                let i = *rng.pick(&of_kind);
                let others: Vec<usize> = t.sealed.keys().copied().filter(|&o| o != i).collect();
                (kind, i, *rng.pick(&others))
            });
            let mut edited = |edits: Vec<Edit>, (kind, i, other): ((Rows, bool), usize, usize)| {
                let what = format!("seed {seed}, {kind:?}, {:?}", t.descriptor(i));
                let found = t.found(&edits, i, other, &what);
                if found {
                    reached.entry(edits).or_default().insert(kind);
                }
                found
            };
            for target in targets {
                for edit in EDITS {
                    edited(vec![edit], target);
                }
                edited(ATTACK[..2].to_vec(), target);
                edited(ATTACK.to_vec(), target);
                edited(BOTH.to_vec(), target);
            }
            let pairs = (EDITS.iter())
                .flat_map(|&a| EDITS.map(|b| [a, b]))
                .filter(|p| p[0] != p[1]);
            for (n, pair) in pairs.enumerate() {
                for k in 0..COMMITS.len() {
                    let target = targets[(n + k) % COMMITS.len()];
                    if edited(pair.to_vec(), target) && !every_case() {
                        break;
                    }
                }
            }
            l.db.close().expect("the database closes");
        });
    }
    let kinds = |edits: &[Edit]| reached.get(edits).map_or(0, BTreeSet::len);
    for edit in EDITS.into_iter().filter(|e| *e != Edit::EntryHashRestated) {
        assert_reached(&format!("commits {edit:?} edits alone"), kinds(&[edit]), 1);
    }
    for kind in [(Rows::Before, false), (Rows::Before, true)] {
        for edits in [&ATTACK[..2], &ATTACK[..]] {
            assert!(
                reached.get(edits).is_some_and(|k| k.contains(&kind)),
                "{edits:?} edits a commit of {kind:?}"
            );
        }
    }
    let restated = |e: &&Vec<Edit>| e.len() == 2 && e[1] == Edit::EntryHashRestated;
    let n = reached.keys().filter(restated).count();
    assert_reached("edits an entry's hash is restated after", n, 10);
    for edits in [&BOTH[..1], &BOTH[1..], &BOTH[..]] {
        assert_reached(
            &format!("kinds of commit {edits:?} edits"),
            kinds(edits),
            COMMITS.len(),
        );
    }
    let pairs = reached.keys().filter(|e| e.len() == 2).count();
    assert_reached("pairs of edits", pairs, 250);
}

/// Where a commit held back while an archive runs is.
const DRAWN: usize = 1;
const RELEASED: usize = 2;
const COMMITTED: usize = 3;

/// Returns a ledger of a commit that drew its number before an archive through a greater one and
/// committed between the archive's snapshot and its commit, with the digest exported once a block
/// held both, and the commit's position.
fn passed_over(rt: &SimRuntime, dir: &Scratch) -> (Ledgered, At) {
    let options = OpenOptions {
        file_root: Some(dir.path().to_owned()),
        ..open::options(2)
    };
    let db = open::opened(rt, open::FILE, &Log::new([USERS]), &options);
    insert(&db, 1);
    let stage = Arc::new(AtomicUsize::new(0));
    let until = |rt: &SimRuntime, stage: &AtomicUsize, at: usize| {
        for _ in 0..10_000 {
            if stage.load(Ordering::Acquire) >= at {
                return;
            }
            sleep(rt, Duration::from_millis(1));
        }
        panic!("the held commit never came to stage {at}");
    };
    let held = Arc::new(Mutex::new((None, 0)));
    let archiver = Arc::new(Mutex::new(None));
    {
        let (rt, stage, held) = (rt.clone(), stage.clone(), held.clone());
        let archiver = archiver.clone();
        db.tested_pager().steps().set(Arc::new(move |step| {
            if step != Step::WriteInserted {
                return;
            }
            let me = Some(rt.current());
            if *archiver.lock().unwrap() == me {
                if stage.load(Ordering::Acquire) == DRAWN {
                    stage.store(RELEASED, Ordering::Release);
                    until(&rt, &stage, COMMITTED);
                }
                return;
            }
            let second = {
                let mut held = held.lock().unwrap();
                held.1 += usize::from(held.0 == me);
                held.0 == me && held.1 == 2
            };
            if second {
                stage.store(DRAWN, Ordering::Release);
                until(&rt, &stage, RELEASED);
            }
        }));
    }
    let late = Arc::new(Mutex::new(None));
    let writer = {
        let (rt, db) = (rt.clone(), db.clone());
        let (stage, held, late) = (stage.clone(), held, late.clone());
        let threads = rt.clone();
        threads.spawn("held writer", move || {
            held.lock().unwrap().0 = Some(rt.current());
            let text = r#"insert users { id: users.key(2), name: "late" }"#;
            let done = db.query_text(text, &[], &crate::CallOptions::default());
            let at = done.expect("the held insert runs").commit;
            *late.lock().unwrap() = at;
            stage.store(COMMITTED, Ordering::Release);
        })
    };
    until(rt, &stage, DRAWN);
    insert(&db, 3);
    let through = (db.ledger_gathered().rows.iter().map(seq_of).max()).expect("a row");
    sleep(rt, Duration::from_millis(1100));
    export(&db);
    *archiver.lock().unwrap() = Some(rt.current());
    run(
        &db,
        &format!(r#"archive audit through {through} to "a.txt""#),
    );
    *archiver.lock().unwrap() = None;
    rt.join(writer);
    insert(&db, 4);
    sleep(rt, Duration::from_millis(1100));
    let digest = export(&db);
    let late = (late.lock().unwrap().take()).expect("the held insert committed");
    let l = Ledgered {
        file: db.ledger_gathered(),
        db,
        digest,
        archive: std::fs::read_to_string(dir.path().join("a.txt")).expect("the archive reads"),
    };
    let at = At {
        epoch: late.epoch,
        lsn: late.lsn,
    };
    let d = (l.file.ledger.descriptors.iter()).find(|d| d.position == at);
    let seqs = &d.expect("the held commit has its entry").seqs;
    assert!(
        seqs.iter().all(|&q| q < through),
        "the held commit drew a number the archive reaches: {seqs:?} and {through}"
    );
    (l, at)
}

/// Returns `file` with its block that holds the commit at `p` cut in two after that commit, as a
/// sealer that closed the block there would have left it, and the digest of its last block.
fn cut_after(file: &Gathered, archive: &str, p: At) -> (Gathered, Vec<u8>) {
    let mut file = file.clone();
    file.ledger.descriptors.sort_by_key(|d| d.position);
    let seals = &mut file.ledger.seals;
    seals.sort_by_key(|s| s.number);
    let k = (seals.iter().position(|s| s.first <= p && p < s.last))
        .expect("a block holds the commit before its last");
    let (first, last) = (seals[k].first, seals[k].last);
    let held: Vec<At> = (file.ledger.descriptors.iter().map(|d| d.position))
        .filter(|&d| first <= d && d <= last)
        .collect();
    let kept = held.iter().filter(|&&d| d <= p).count();
    let mut rest: Seal = seals[k].clone();
    rest.entries = seals[k].entries.split_off(kept);
    rest.first = held[kept];
    seals[k].last = p;
    seals.insert(k + 1, rest);
    let from = seals[0].number;
    for n in k..seals.len() {
        let previous = n
            .checked_sub(1)
            .map_or(archived_head(archive), |b| seals[b].hash);
        seals[n].number = from + n as u64;
        seals[n].root = stated_root(&seals[n].hashes());
        seals[n].hash = stated_hash(previous, &seals[n]);
    }
    let head = seals.last().expect("a block is sealed");
    let mut digest = [head.number, head.last.epoch, head.last.lsn]
        .map(u64::to_le_bytes)
        .concat();
    digest.extend(head.hash);
    (file, digest)
}

/// Contract: a commit numbered below an archive's `through` that committed while the archive ran is
/// not archived, so its rows deleted from a block before that of the `Truncate` row are a finding
/// without the archives.
#[test]
fn a_commit_an_archive_passed_over_cannot_be_deleted_unseen() {
    let mut deleted = 0;
    for seed in sweep(98..100) {
        let dir = Scratch::new("ledger-passed", &format!("seed-{seed}"));
        let mut sim = Sim::new(seed, Config::default());
        let (dir, deleted) = (&dir, &mut deleted);
        finished(&mut sim, move |rt| {
            let (l, p) = passed_over(&rt, dir);
            let (mut file, digest) = cut_after(&l.file, &l.archive, p);
            let clean = l.db.ledger_findings(&file, &[], &digest);
            assert_eq!(Vec::<String>::new(), clean, "seed {seed}, unedited");
            let d = (file.ledger.descriptors.iter()).find(|d| d.position == p);
            let seqs = d.expect("the commit has its entry").seqs.clone();
            let block = (file.ledger.seals.iter()).find(|s| s.first <= p && p <= s.last);
            let block = block.expect("a block holds the commit").number;
            file.rows.retain(|r| !seqs.contains(&seq_of(r)));
            assert_eq!(
                vec![format!(
                    "block {block}: row {}, which the commit at {} wrote, is gone",
                    seqs[0],
                    at(p)
                )],
                l.db.ledger_findings(&file, &[], &digest),
                "seed {seed}"
            );
            *deleted += 1;
            l.db.close().expect("the database closes");
        });
    }
    assert_reached("a commit passed over and deleted", deleted, 1);
}

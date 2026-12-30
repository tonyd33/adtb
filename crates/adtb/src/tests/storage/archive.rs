//! `archive audit`: it removes a prefix of `catalog::audit` with the seals of the blocks it
//! leaves no row of, writes them to its file, records a `Truncate` row naming the head digest of
//! the last block gone, and the sealer chains the next block to that digest. `ledger digest`
//! exports the head digest and records it in an `Export` row, past whose block no archive
//! reaches.

use super::commit_rows::{audit_seqs, ledger};
use super::ledger::insert;
use adtb_testkit::hex;
use std::collections::BTreeSet;
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::common::sleep;
use adtb_testkit::process::finished;
use adtb_testkit::scratch::Scratch;

use crate::catalog::{At, Descriptor, LedgerRead, Seal};
use crate::test_world::{api, open};
use crate::write::Recorded;
use crate::{CallOptions, Database, Error, FatalReason, Log, OpenOptions, RejectReason};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn archive(db: &Database<SimRuntime>, n: i64, path: &str) -> Result<Vec<String>, Error> {
    let text = format!(r#"archive audit through {n} to "{path}""#);
    let mut done = db.query_text(&text, &[], &CallOptions::default())?;
    Ok(api::printed(
        done.items.pop().expect("the command has a result"),
    ))
}

fn invalid(detail: &str) -> Error {
    Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.to_owned(),
        },
    }
}

#[track_caller]
fn refused(got: Result<Vec<String>, Error>, detail: &str) {
    adtb_testkit::refused_as(got, &invalid(detail), detail);
}

/// Returns the head digest of `seal` as security.md states it: the block number, the last
/// position's epoch and LSN, each as eight little-endian bytes, then the block hash.
fn digest(seal: &Seal) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [seal.number, seal.last.epoch, seal.last.lsn] {
        out.extend(n.to_le_bytes());
    }
    out.extend(seal.hash);
    out
}

/// Returns the row of `archive audit through n` whose digest is `digest`, as a query prints it.
fn row(n: i64, digest: &[u8]) -> Vec<String> {
    vec![format!("{{ digest: 0x{}, through: {n} }}", hex(digest))]
}

/// Returns the ledger part of an archive holding `descriptors` and `seals`, as interop.md states
/// the ledger lines of a dump's `audit` entry.
fn ledger_lines(descriptors: &[&Descriptor], seals: &[&Seal]) -> String {
    let mut out = "ledger\n".to_owned();
    for d in descriptors {
        let seqs: Vec<String> = d.seqs.iter().map(i64::to_string).collect();
        let (e, l) = (d.position.epoch, d.position.lsn);
        out.push_str(&format!("descriptor {e} {l} {}\n", seqs.join(",")));
    }
    for s in seals {
        let entries: Vec<String> = (s.entries.iter())
            .map(|e| format!("{}:{}", hex(&e.hash), hex(&e.rows)))
            .collect();
        out.push_str(&format!(
            "seal {} {} {} {} {} {} {} {} {}\n",
            s.number,
            s.first.epoch,
            s.first.lsn,
            s.last.epoch,
            s.last.lsn,
            s.version,
            hex(&s.root),
            hex(&s.hash),
            entries.join(","),
        ));
    }
    out
}

/// Returns the descriptors of `descriptors` that `seal` counts.
fn counted<'d>(descriptors: &'d [Descriptor], seal: &Seal) -> Vec<&'d Descriptor> {
    (descriptors.iter())
        .filter(|d| seal.first <= d.position && d.position <= seal.last)
        .collect()
}

/// Returns the row of `ledger digest` on `db`.
fn export(db: &Database<SimRuntime>) -> Result<Vec<String>, Error> {
    let mut done = db.query_text("ledger digest", &[], &CallOptions::default())?;
    Ok(api::printed(
        done.items.pop().expect("the command has a result"),
    ))
}

/// Check that `ledger digest` on `db` exports the head digest of `seal` and records it in an
/// `Export` row. Returns that row's `seq`.
fn exported(db: &Database<SimRuntime>, seal: &Seal) -> i64 {
    let want = format!("0x{}", hex(&digest(seal)));
    assert_eq!(Ok(vec![format!("{{ digest: {want} }}")]), export(db));
    let rows = api::query(
        db,
        "from a in catalog::audit.Export select { digest: a.digest, seq: a.seq }",
    );
    let last = rows.last().expect("the export wrote its row");
    let seq = (last
        .split_once("audit.key(")
        .and_then(|(_, s)| s.split_once(')')))
    .and_then(|(n, _)| n.parse().ok())
    .unwrap_or_else(|| panic!("an `Export` row prints its seq: {last}"));
    assert_eq!(
        format!("{{ digest: {want}, seq: audit.key({seq}) }}"),
        *last
    );
    seq
}

/// Returns the `through` and `digest` of each `Truncate` row of `db`, as a query prints them.
fn truncates(db: &Database<SimRuntime>) -> Vec<String> {
    api::query(
        db,
        "from a in catalog::audit.Truncate select { digest: a.digest, through: a.through }",
    )
}

/// Returns the ledger part of the archive file `name` of `dir`, and the rows of its document.
fn filed(dir: &Scratch, name: &str) -> (String, BTreeSet<String>) {
    let text = std::fs::read_to_string(dir.path().join(name)).expect("the archive reads");
    let at = text
        .find("ledger\n")
        .expect("the archive holds a ledger part");
    let rows = (text[..at].lines())
        .skip_while(|l| *l != "data catalog::audit")
        .skip(1)
        .map(str::to_owned)
        .collect();
    (text[at..].to_owned(), rows)
}

/// Check that `db`, whose ledger held `descriptors` and `seals` with an entry open after them and
/// exported the last of them, refuses an archive splitting the first entry, one reaching the first
/// open entry and one reaching no row, each by its reason.
fn refusals(db: &Database<SimRuntime>, descriptors: &[Descriptor], seals: &[Seal]) {
    let first = &descriptors[0];
    assert!(
        first.seqs.len() >= 2,
        "the migration's entry holds rows: {first:?}"
    );
    let open_entry = (descriptors.iter())
        .find(|d| d.position > seals[seals.len() - 1].last)
        .expect("an entry is open");
    let n = first.seqs[0];
    refused(
        archive(db, n, "split.txt"),
        &format!(
            "`archive audit through {n}` splits the rows of one commit; the greatest \
             number below {n} that splits none is {}",
            n - 1
        ),
    );
    let n = open_entry.seqs[0];
    refused(
        archive(db, n, "open.txt"),
        &format!(
            "row {n} of catalog::audit lies in the entry of the commit at {}/{}, which no \
             sealed block holds yet",
            open_entry.position.epoch, open_entry.position.lsn
        ),
    );
    refused(
        archive(db, 0, "none.txt"),
        "no row of catalog::audit through 0 is left",
    );
}

/// Check that `db`, whose ledger holds `descriptors` and `seals` and whose last export, row
/// `export`, exported block `b`, refuses an archive reaching block `b + 1`, naming that export.
fn past_export(
    db: &Database<SimRuntime>,
    (descriptors, seals): (&[Descriptor], &[Seal]),
    (export, b): (i64, usize),
) {
    let block = counted(descriptors, &seals[b + 1]);
    let first = block.iter().flat_map(|d| d.seqs.clone()).min().unwrap();
    let n = block.iter().flat_map(|d| d.seqs.clone()).max().unwrap();
    refused(
        archive(db, n, "past.txt"),
        &format!(
            "row {first} of catalog::audit lies in block {}, past block {b}, whose digest the \
             last export, row {export} of catalog::audit, holds",
            b + 1
        ),
    );
}

/// Check an archive of `db` through the last row of block 1 of `descriptors` and `seals`, into
/// `dir`: blocks 0 and 1 leave with their descriptors and rows, which the file holds.
fn at_a_boundary(
    db: &Database<SimRuntime>,
    dir: &Scratch,
    descriptors: &[Descriptor],
    seals: &[Seal],
) {
    let before = audit_seqs(db);
    let rows = api::query(db, "from a in catalog::audit select a");
    let boundary = counted(descriptors, &seals[1]);
    let n = boundary.iter().flat_map(|d| d.seqs.clone()).max().unwrap();
    assert_eq!(Ok(row(n, &digest(&seals[1]))), archive(db, n, "a.txt"));
    let (after, left) = ledger(db);
    assert_eq!(
        &seals[2..],
        &left[..],
        "blocks 0 and 1 leave with their rows"
    );
    let closed: Vec<&Descriptor> = [counted(descriptors, &seals[0]), boundary].concat();
    assert!(
        closed.iter().all(|d| !after.contains(d)),
        "the descriptors of blocks 0 and 1 leave with them"
    );
    let now = audit_seqs(db);
    let kept: BTreeSet<i64> = before.iter().copied().filter(|&s| s > n).collect();
    assert_eq!(kept, now.intersection(&before).copied().collect());
    assert_eq!(
        1,
        now.difference(&before).count(),
        "the archive wrote one row"
    );
    let truncate = format!("{{ digest: 0x{}, through: {n} }}", hex(&digest(&seals[1])));
    assert_eq!(vec![truncate], truncates(db));
    let (lines, filed) = filed(dir, "a.txt");
    assert_eq!(ledger_lines(&closed, &[&seals[0], &seals[1]]), lines);
    let gone: BTreeSet<String> = (rows.into_iter())
        .filter(|r| {
            before
                .range(..=n)
                .any(|s| r.contains(&format!("seq: audit.key({s})")))
        })
        .collect();
    assert_eq!(
        before.range(..=n).count(),
        gone.len(),
        "each row archived prints once"
    );
    assert_eq!(gone, filed, "the archive holds the rows it removed");
}

/// Seal four blocks of three inserts each into `db`, checking that an export before the first seal
/// and an archive before the first export are refused, and export after the second block. Returns
/// the `seq` of that export's row and the number of the block it exported.
fn sealed_blocks(rt: &SimRuntime, db: &Database<SimRuntime>) -> (i64, usize) {
    let unsealed = "no block of the ledger is sealed, so it has no digest to export";
    adtb_testkit::refused_as(export(db), &invalid(unsealed), unsealed);
    let mut export = (0, 0);
    for block in 0..4 {
        for i in 0..3 {
            insert(db, block * 10 + i);
        }
        sleep(rt, Duration::from_millis(1100));
        let (descriptors, seals) = ledger(db);
        if block == 0 {
            let first = counted(&descriptors, &seals[0]);
            let seqs = || first.iter().flat_map(|d| d.seqs.clone());
            let (lo, hi) = (seqs().min().unwrap(), seqs().max().unwrap());
            refused(
                archive(db, hi, "unexported.txt"),
                &format!(
                    "row {lo} of catalog::audit lies in block 0, and no digest of the ledger has \
                     been exported"
                ),
            );
        }
        if block == 1 {
            let last = seals.len() - 1;
            export = (exported(db, &seals[last]), last);
        }
    }
    export
}

#[test]
fn an_archive_removes_a_prefix_and_the_blocks_it_empties_and_the_next_seal_chains_on() {
    let dir = Scratch::new("archive", "prefix");
    let options = OpenOptions {
        file_root: Some(dir.path().to_owned()),
        ..open::options(2)
    };
    let mut sim = Sim::new(71, Config::default());
    finished(&mut sim, move |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &options);
        let export = sealed_blocks(&rt, &db);
        let hold = db.hold_seals();
        insert(&db, 99);
        let (descriptors, seals) = ledger(&db);
        assert!(seals.len() >= 3, "three blocks are sealed: {seals:?}");
        assert!(
            export.1 + 1 < seals.len(),
            "a block is sealed past the export"
        );
        past_export(&db, (&descriptors, &seals), export);
        exported(&db, &seals[seals.len() - 1]);
        let (descriptors, _) = ledger(&db);
        refusals(&db, &descriptors, &seals);
        at_a_boundary(&db, &dir, &descriptors, &seals);

        let block = counted(&descriptors, &seals[2]);
        assert!(block.len() >= 2, "block 2 holds two entries: {block:?}");
        let mid = block[0].seqs.iter().copied().max().unwrap();
        assert_eq!(Ok(row(mid, &digest(&seals[1]))), archive(&db, mid, "b.txt"));
        assert_eq!(
            &seals[2..],
            &ledger(&db).1[..],
            "a block partly archived keeps its seal"
        );
        assert_eq!(ledger_lines(&[block[0]], &[]), filed(&dir, "b.txt").0);

        let last = &seals[seals.len() - 1];
        let all = (descriptors.iter())
            .filter(|d| d.position <= last.last)
            .flat_map(|d| d.seqs.clone())
            .max()
            .unwrap();
        assert_eq!(
            2,
            truncates(&db).len(),
            "each archive wrote its `Truncate` row"
        );
        assert_eq!(Ok(row(all, &digest(last))), archive(&db, all, "c.txt"));
        assert_eq!(Vec::<Seal>::new(), ledger(&db).1, "every sealed block left");
        exported(&db, last);
        drop(hold);
        sleep(&rt, Duration::from_millis(1100));
        let (_, resealed) = ledger(&db);
        let next = resealed
            .first()
            .expect("the sealer sealed the entries left open");
        assert_eq!(
            last.number + 1,
            next.number,
            "the next block follows the last archived"
        );
        assert_eq!(
            super::ledger::stated_hash(last.hash, next),
            next.hash,
            "the next block chains to the hash of the last archived"
        );
        db.close().expect("the database closes");
    });
}

/// An entry the sealer cannot seal, here a descriptor naming a row `catalog::audit` lacks, stops
/// sealing at it: no later block is sealed, `sys::verify_findings` shows the failure,
/// `ledger digest` refuses naming the entry and the row before writing anything, and the close
/// fails naming them.
#[test]
fn an_entry_that_cannot_be_sealed_stops_the_digest_and_the_close_naming_it() {
    let mut sim = Sim::new(72, Config::default());
    finished(&mut sim, move |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &open::options(2));
        insert(&db, 1);
        sleep(&rt, Duration::from_millis(1100));
        let (_, sealed) = ledger(&db);
        let last = sealed.last().expect("the first entries are sealed").last;
        let forged = Descriptor {
            position: At {
                epoch: last.epoch,
                lsn: last.lsn + 1,
            },
            seqs: vec![999_999],
        };
        let w = db.tested_db();
        let tx = w.begin().expect("a transaction begins");
        let read = LedgerRead {
            descriptors: vec![forged],
            seals: Vec::new(),
        };
        w.write_ledger(&tx, &read)
            .expect("the descriptor is written");
        w.commit(tx, Recorded::NoStatement)
            .expect("the descriptor commits");
        insert(&db, 2);
        sleep(&rt, Duration::from_millis(2200));
        assert_eq!(
            sealed,
            ledger(&db).1,
            "no block is sealed past the forged entry"
        );
        let at = format!("{}/{}", last.epoch, last.lsn + 1);
        let why = format!(
            "a row of the ledger describing the commit at {at} names row 999999 of \
             catalog::audit, which is gone"
        );
        let closed = format!("the ledger's open block was not sealed: {why}");
        assert_eq!(
            vec![format!("{closed:?}")],
            api::query(
                &db,
                "from f in sys::verify_findings.Structure select f.where"
            ),
            "the failed seal shows before any digest"
        );
        let exports = || api::query(&db, "count(a for a in catalog::audit.Export)");
        let storage = Error::Fatal {
            reason: FatalReason::Storage {
                detail: why.clone(),
            },
        };
        adtb_testkit::refused_as(
            export(&db),
            &storage,
            &format!("fatal: storage failure: {why}"),
        );
        assert_eq!(
            vec!["0".to_owned()],
            exports(),
            "the refused export wrote no row"
        );
        let storage = Error::Fatal {
            reason: FatalReason::Storage {
                detail: closed.clone(),
            },
        };
        adtb_testkit::refused_as(
            db.close(),
            &storage,
            &format!("fatal: storage failure: {closed}"),
        );
    });
}

#[test]
fn an_archive_carries_out_the_delete_action_of_a_row_that_names_one_it_removes() {
    let dir = Scratch::new("archive", "cascade");
    let options = OpenOptions {
        file_root: Some(dir.path().to_owned()),
        ..open::options(2)
    };
    let mut sim = Sim::new(72, Config::default());
    finished(&mut sim, move |rt| {
        let schema = r"module app
add module app
add type Note = { on: Key catalog::audit on delete cascade, n: I64 }
add relation notes : Note key n
";
        let db = open::opened(&rt, open::FILE, &Log::new([schema]), &options);
        let run = |text: &str| api::results(&db, text);
        run("insert notes from (from n in [1, 2, 3] select { on: catalog::audit.key(n), n: n })");
        run("insert notes from (from a in catalog::audit.Commit select { on: key a, n: 4 })");
        sleep(&rt, Duration::from_millis(1100));
        run("ledger digest");
        run(r#"archive audit through 3 to "a.txt""#);
        assert_eq!(
            vec!["4"],
            api::query(&db, "from n in notes select n.n"),
            "the notes on the rows archived go with them"
        );
        let commits = "from c in catalog::audit.Commit, t in catalog::audit.Truncate
            where c.seq > t.seq select c.role";
        assert_eq!(vec![r#""owner""#], api::query(&db, commits));
        drop(db.close());
    });
}

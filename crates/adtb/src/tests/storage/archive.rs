//! `archive audit`: it removes a prefix of `catalog::audit` with the seals of the blocks it
//! leaves no row of, writes them to its file, records a `Truncate` row naming the head digest of
//! the last block gone, and the sealer chains the next block to that digest.

use std::collections::BTreeSet;
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process::finished;
use adtb_testkit::scratch::Scratch;

use crate::catalog::{Descriptor, Seal};
use crate::runtime::Runtime as _;
use crate::test_world::{api, open};
use crate::{CallOptions, Database, Error, Log, OpenOptions, RejectReason};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn insert(db: &Database<SimRuntime>, id: u32) {
    let text = format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#);
    let done = db.query_text(&text, &[], &CallOptions::default());
    done.unwrap_or_else(|e| panic!("user {id} is inserted: {e:?}"));
}

fn sleep(rt: &SimRuntime, ms: u64) {
    adtb_testkit::common::sleep(rt, &mut rt.io(), Duration::from_millis(ms));
}

/// Returns the descriptors of the ledger of `db` in position order and its seals in number order.
fn ledger(db: &Database<SimRuntime>) -> (Vec<Descriptor>, Vec<Seal>) {
    let w = db.tested_db();
    let tx = w.begin_untracked().expect("an untracked read begins");
    let mut seen = w.ledger_seen(&tx).expect("the ledger reads");
    w.end_untracked(tx);
    seen.descriptors.sort_by_key(|d| d.position);
    seen.seals.sort_by_key(|s| s.number);
    (seen.descriptors, seen.seals)
}

/// Returns the `seq` of each row of `catalog::audit` of `db`.
fn seqs(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    (api::query(db, "from a in catalog::audit select a.seq").iter())
        .map(|r| {
            let n = r.trim_start_matches("audit.key(").trim_end_matches(')');
            n.parse()
                .unwrap_or_else(|_| panic!("a key prints as audit.key(N): {r}"))
        })
        .collect()
}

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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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
        let entries: Vec<String> = s.entries.iter().map(|e| hex(e)).collect();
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

/// Check that `db`, whose ledger held `descriptors` and `seals` with an entry open after them,
/// refuses an archive splitting the first entry, one reaching the open entry and one reaching no
/// row, each by its reason.
fn refusals(db: &Database<SimRuntime>, descriptors: &[Descriptor], seals: &[Seal]) {
    let first = &descriptors[0];
    assert!(
        first.seqs.len() >= 2,
        "the migration's entry holds rows: {first:?}"
    );
    let open_entry = descriptors.last().expect("an entry is open");
    assert!(
        open_entry.position > seals[seals.len() - 1].last,
        "the last insert is open"
    );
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

/// Check an archive of `db` through the last row of block 1 of `descriptors` and `seals`, into
/// `dir`: blocks 0 and 1 leave with their descriptors and rows, which the file holds.
fn at_a_boundary(
    db: &Database<SimRuntime>,
    dir: &Scratch,
    (descriptors, seals): (&[Descriptor], &[Seal]),
) {
    let before = seqs(db);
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
    let now = seqs(db);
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
        for block in 0..4 {
            for i in 0..3 {
                insert(&db, block * 10 + i);
            }
            sleep(&rt, 1100);
        }
        let hold = db.hold_seals();
        insert(&db, 99);
        let (descriptors, seals) = ledger(&db);
        assert!(seals.len() >= 3, "three blocks are sealed: {seals:?}");
        refusals(&db, &descriptors, &seals);
        at_a_boundary(&db, &dir, (&descriptors, &seals));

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
        drop(hold);
        sleep(&rt, 1100);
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

//! A checkpoint that must move the damage list while the bitmap page of the group it allocates from
//! cannot be read.

use adtb_store::storage as page;
use std::collections::BTreeMap;

use adtb::testing::{Damage, PageError, PageKind, Pid, Plant, Unread};
use adtb::{CallOptions, TxnCallOptions, TxnOptions};
use adtb_sim::{Config, Sim};
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, sweep};

use super::ledger;
use super::world::{self, Op, PAGE, Rel, Rows, SEGMENT};

/// The pages one bitmap page covers.
const SPAN: u64 = ((PAGE - page::HEADER_LEN) * 8) as u64;

/// Returns `op`'s statement for row `id` of `users`, with `v` the value of each row after it.
fn statement(op: &Op, id: i64, v: u32) -> String {
    let rows: Rows = [(Rel::Users, (1..=8).map(|id| (id, v)).collect())].into();
    world::statement(op, id, &rows)
}

/// Returns the simulation holding a file `seed` creates with eight rows of `users` and one of
/// `scraps`, with the file's damage list page and first bitmap page.
fn created(seed: u64) -> (Sim, Pid, Pid) {
    let mut sim = Sim::new(seed, Config::default());
    process::run(&mut sim, |rt| {
        let db = world::own_db(&rt, 0, &world::options(), false)
            .0
            .expect("create");
        let insert = Op::Insert(Rel::Users, (1..=8).collect());
        for id in 1..=8 {
            db.query_text(&statement(&insert, id, 0), &[], &CallOptions::default())
                .expect("a row of users");
        }
        let note = world::value(Rel::Scraps, 1, 0);
        let scrap = format!(r#"insert scraps {{ id: scraps.key(1), note: "{note}" }}"#);
        db.query_text(&scrap, &[], &CallOptions::default())
            .expect("a row of scraps");
        db.close().expect("the create closes");
    });
    let files = sim.files();
    let list = ledger::list_page(&files).expect("the created file names its list page");
    let bitmap = (0..SPAN)
        .map(Pid::from_raw)
        .find(|&p| page::kind(&world::page(&files, p)) == PageKind::AllocationBitmap as u16)
        .expect("the created file holds a bitmap page");
    (sim, list, bitmap)
}

/// What a case left: the LSN its faults began at, and the list page, the log's first segment and
/// the reads verify could not make after its recycle.
struct Moved {
    at: u64,
    list: Pid,
    first: u64,
    unread: Vec<Unread>,
}

/// Refuse `bitmap` and `list` as unreadable and record a page of `scraps` damaged, then grow the
/// log by three segments with updates that allocate nothing, write every changed page, take a
/// checkpoint and recycle the log.
fn moved(sim: &mut Sim, list: Pid, bitmap: Pid) -> Moved {
    let (at, unread) = process::run(sim, |rt| {
        let db = world::own_db(&rt, 0, &world::options(), false)
            .0
            .expect("open");
        let t = db.testing();
        let at = t.probe().appended().get();
        let heap = t.heap(&Rel::Scraps.qualified(), Rel::Scraps.ctor());
        let scraps = t.pages(heap.expect("the heap of scraps"));
        let scrap = scraps.expect("the pages of scraps")[0];
        for (page, damage) in [
            (bitmap, Damage::Unreadable),
            (list, Damage::Unreadable),
            (scrap, Damage::Checksum),
        ] {
            t.plant(Plant::Refuse { page, damage }).expect("planted");
        }
        let commits = || {
            let heap = t.heap("catalog::audit", "Commit");
            t.pages(heap.expect("the heap of `Commit`"))
                .expect("the pages of `Commit`")
        };
        let held = commits();
        let mut v = 0;
        while t.probe().appended().get() < at + 3 * SEGMENT {
            v += 1;
            // Each commit appends a `Commit` row and an entry of the ledger: few commits keep the
            // audit heap in its pages and the seal of their block inside its row.
            let mut tx = db.begin(&TxnOptions::default()).expect("a transaction");
            for id in 1..=8 {
                let update = statement(&Op::Update(Rel::Users, vec![id]), id, v);
                tx.query_text(&update, &[], &TxnCallOptions::default())
                    .expect("an update within its pages");
            }
            tx.commit(None).expect("the updates commit");
        }
        assert_eq!(
            commits(),
            held,
            "the `Commit` rows stay within the audit heap's pages"
        );
        t.flush();
        t.checkpoint();
        t.recycle_log();
        let unread = t.verify_pages().unread().to_vec();
        db.close().expect("the case closes");
        (at, unread)
    });
    let (list, first) = ledger::list_and_first_segment(&sim.files()).expect("a header and a log");
    Moved {
        at,
        list,
        first,
        unread,
    }
}

/// Over seeds, a checkpoint whose damage list page and the bitmap page of the first group cannot
/// be read: the checkpoint moves the list to a page past that group, whose free space is held out,
/// the recycle moves the log's first segment past where the faults began, and verify names the
/// bitmap page unreadable.
#[test]
fn a_checkpoint_moves_an_unreadable_list_past_an_unreadable_bitmap_page_and_recycles_the_log() {
    let mut reached = 0;
    let mut broken = BTreeMap::new();
    for seed in sweep(1..5) {
        let (mut sim, list, bitmap) = created(seed);
        let m = moved(&mut sim, list, bitmap);
        let unread = Unread::Page(PageError {
            pid: bitmap,
            damage: Damage::Unreadable,
        });
        let got = (
            m.list.get() >= SPAN,
            m.first > m.at,
            m.unread.contains(&unread),
        );
        if got == (true, true, true) {
            reached += 1;
        } else {
            broken.insert(seed, (m.list, m.at, m.first, m.unread));
        }
    }
    assert_eq!(
        BTreeMap::new(),
        broken,
        "seeds whose list stayed in the first group, whose log was not recycled past the faults \
         or whose verify missed the bitmap page"
    );
    assert_reached("a list moved past an unreadable bitmap page", reached, 1);
}

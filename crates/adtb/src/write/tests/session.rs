use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use adtb_sim::{Config, Outcome, SimRuntime};
use adtb_sys::lock::Rank;
use adtb_testkit::fixture::Fixture;
use adtb_testkit::profile::assert_reached;

use crate::mvcc::{Gate, Status, Xid};
use crate::ranks::{self, broken, order_broken};
use crate::test_world::write_path::{self, WritePath};

use super::super::Database;

const ITEMS: &str =
    "type Item = { id: Key items, n: I64 }\nrelation items : Item key id generate sequence\n";

/// What a database's transactions hold: the serializer's entries, the readers' snapshots, the
/// ids the waits hold running and the ids the transactions hold running.
type Holding = (usize, usize, BTreeSet<Xid>, BTreeSet<Xid>);

fn holding(db: &Database<SimRuntime>) -> Holding {
    let gates = [Gate::Offline.xid(), Gate::VacuumHolder.xid()];
    let waits = db.waits_running().into_iter();
    (
        db.tracked(),
        db.readers_held(),
        waits.filter(|x| !gates.contains(x)).collect(),
        db.txns().running(),
    )
}

fn nothing() -> Holding {
    (0, 0, BTreeSet::new(), BTreeSet::new())
}

/// Run `body` over a write path of a table of items in a simulator of `seed`.
fn at(seed: u64, body: impl Fn(&Database<SimRuntime>)) {
    let f = Fixture::new(ITEMS);
    let mut sim = write_path::sim(seed, Config::default(), &f);
    let outcome = sim.run(|rt| body(WritePath::loaded(&rt, &f, None).db()));
    assert_eq!(Outcome::Finished, outcome, "seed {seed}");
}

/// Drop `tx` on a thread panicking with the injected failure.
fn drop_panicking<T: Send>(tx: T) {
    let ran = catch_unwind(AssertUnwindSafe(move || {
        let _tx = tx;
        panic!("the injected failure");
    }));
    let message = ran.err().and_then(|p| p.downcast_ref::<&str>().copied());
    assert_eq!(Some("the injected failure"), message);
}

/// A drop on a panicking thread or after the pager closes releases what the transaction holds,
/// records nothing, and counts its abort unrecorded and its end by drop.
#[test]
fn a_drop_while_panicking_or_once_closed_releases_records_nothing_and_counts() {
    at(3, |db| {
        let w = db.begin().expect("a writer begins");
        let x = w.xid().expect("a writer has an id");
        let r = db.begin_read(false).expect("a reader begins");
        let logged = db.pager().appended();
        drop_panicking(w);
        drop_panicking(r);
        assert_eq!(logged, db.pager().appended());
        assert_eq!(nothing(), holding(db));
        assert_eq!(Ok(Status::InProgress), db.txns().recorded(db.pager(), x));
        assert_eq!(1, db.txns().unrecorded_aborts());
        assert_eq!(2, db.take_ends_by_drop());
        let w = db.begin().expect("a writer begins");
        let r = db.begin_read(false).expect("a reader begins");
        db.pager().close();
        let files = db.pager().rt().files();
        drop(w);
        drop(r);
        assert_eq!(nothing(), holding(db));
        assert_eq!(files, db.pager().rt().files());
        assert_eq!(2, db.txns().unrecorded_aborts());
        assert_eq!(2, db.take_ends_by_drop());
    });
}

/// A catalog transaction ends through the one end user transactions take: once it commits,
/// its id is recorded committed and out of the running set and the waits, and a user writer
/// running beside it holds what it held.
#[test]
fn a_catalog_end_leaves_only_the_user_writer_beside_it_held() {
    use crate::catalog::Rewrite;
    use crate::catalog::codec::{Codec, ROLE_CREATED, ROLE_ID, ROLE_NAME, RoleRow};
    use crate::key::Value as Field;
    use adtb_lang::ids::engine_ctor as k;

    let f = Fixture::new(ITEMS);
    let mut sim = write_path::sim(4, Config::default(), &f);
    let outcome = sim.run(|rt| {
        let w = WritePath::loaded(&rt, &f, None);
        let db = w.db();
        let user = db.begin().expect("a writer begins");
        let y = user.xid().expect("a writer has an id");
        let x = db.txns().next();
        let codec = Codec::<RoleRow>::new(w.catalog().schema());
        let row = codec.encode(
            k::ROLE,
            [
                (ROLE_ID, Field::I64(100)),
                (ROLE_NAME, Field::Text("r100".to_owned())),
                (ROLE_CREATED, Field::Instant(0)),
            ],
        );
        let rewrite = Rewrite {
            relation: codec.relation(),
            deleted: Vec::new(),
            inserted: vec![row],
        };
        (w.catalog())
            .deploy(db.pager(), db.txns(), &[rewrite])
            .expect("the catalog commits");
        assert_eq!(Ok(Status::Committed), db.txns().recorded(db.pager(), x));
        let ys = BTreeSet::from([y]);
        assert_eq!((1, 0, ys.clone(), ys), holding(db));
        db.abort(user).expect("the writer aborts");
        assert_eq!(nothing(), holding(db));
    });
    assert_eq!(Outcome::Finished, outcome);
}

/// Every rank of the engine's ordered locks, lowest first, with the name its panic gives.
pub(crate) const RANKS: [(Rank, &str); 13] = [
    (ranks::VACUUM, "the vacuum lock"),
    (ranks::BUNDLE_WRITER, "the bundle writer lock"),
    (ranks::CALLS_HELD, "the hold on what registered calls run"),
    (ranks::INDEX_LATCH, "an index latch"),
    (ranks::SERIALIZER, "the serializer lock"),
    (ranks::READERS, "the readers lock"),
    (ranks::WAITS, "the waits lock"),
    (ranks::DEAD, "the dead counts lock"),
    (ranks::SEQUENCES, "the sequences lock"),
    (ranks::TASK_QUEUE, "the task queue lock"),
    (ranks::CALLS, "the calls lock"),
    (ranks::IDLE, "the idle workers lock"),
    (ranks::STATE, "the transaction state lock"),
];

/// A wait of the session for one of its ranked locks, by the lock's place in [`RANKS`].
type Take = (usize, fn(&Database<SimRuntime>));

/// Each ranked lock the session waits for.
const TAKES: [Take; 7] = [
    (0, |db| drop(db.holding_off_vacuum())),
    (3, |db| {
        let latch = db
            .latches
            .values()
            .next()
            .expect("the items have a key index");
        drop(latch.lock(&db.rt));
    }),
    (4, |db| drop(db.session.ser.lock(&db.rt))),
    (5, |db| drop(db.session.readers.lock(&db.rt))),
    (6, |db| drop(db.session.waits().running())),
    (7, |db| drop(db.session.dead.lock(&db.rt))),
    (8, |db| drop(db.sequences.lock(&db.rt))),
];

/// A wait for each lock the session takes panics, naming both locks, while the thread holds a
/// lock of its rank or any rank above it, and damage is never mapped under the serializer.
#[test]
fn every_ranked_lock_of_the_session_waited_for_at_or_under_a_higher_rank_panics() {
    at(9, |db| {
        let mut want = Vec::new();
        let mut got = Vec::new();
        for (taken, take) in TAKES {
            for (held, name) in &RANKS[taken..] {
                let _held = held.hold();
                want.push(broken(RANKS[taken].1, name));
                got.push(order_broken(|| take(db)));
            }
        }
        assert_reached("a pair of ranks", got.len(), 1);
        assert_eq!(want, got);
        let _ser = db.session.ser.lock(&db.rt);
        assert_eq!(
            "damage is mapped under the serialization lock",
            order_broken(|| drop(db.mapping().fail(super::super::Broken::ReadOnly.into())))
        );
    });
}

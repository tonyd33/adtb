//! A database on real files under injected device faults, judged against the damage the
//! injector reports. The files lie in memory, since the injector above them draws every fault.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_lang::textual::print;
use adtb_sys::os::{Backend, Damage, DamageKind, Faults, Lasting, OsRuntime};
use adtb_testkit::profile::deep;
use adtb_testkit::scratch::Scratch;
use adtb_testkit::seeds::assert_reached;

use crate::btree;
use crate::runtime::FatalIo;
use crate::testing::{Failed, Object, Step};
use crate::{
    CallOptions, CreateOptions, Database, DynRows, Error, FatalReason, Log, OpenError, OpenOptions,
};
use adtb_store::daemon;
use adtb_store::storage::{Damage as PageDamage, Finding, PageError, Pid, Quarantine, Unread};
use adtb_store::storage::{Holder, LATCHES_PER_THREAD, Phase};

const RUNS: u64 = 12;
/// The runs after those, of the plan that is `late`.
const LATE: u64 = 3;
/// The commits of such a run, too few for a checkpoint to force the pages the creation wrote.
const LATE_ROWS: usize = 8;
const WORKERS: usize = 2;
const POOL_BYTES: u64 = 256 * 1024;
const NAME_PAD: usize = 6000;
const DATA: &str = "shop.adt";
const LOG_DIR: &str = "shop.adt-log/";
const PAGE: u64 = 8192;
const SECTOR: u64 = 4096;
const TORN_P: f64 = 0.5;
const NAMES: &str = "from c in customers select c.name";

/// How many pages of `spares`, a relation no call of the workload names, a run of latent reads
/// makes unreadable as it ends, counted apart from the damage the reads before them drew.
const PLANTED: usize = 2;

const CUSTOMERS: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Spare = { id: Key spares, name: Text }
add relation spares : Spare key id generate sequence
";

/// Run the faulted workload of each seed on each backend, judging what each run left as it ends
/// and after a restart and reopen against the damage the injector reported.
mod pool {
    use super::*;

    #[test]
    fn only_reported_damage_is_blamed_and_loses_commits_and_lasting_damage_is_found() {
        let backend = Backend::Pool { threads: 4 };
        let mut reached = Reached::default();
        for seed in 0..deep(RUNS) + deep(LATE) {
            let held = scratch(backend, seed);
            let rt = OsRuntime::with_faults(held.path(), backend, calm(seed));
            let db = Database::open_in(rt.clone(), DATA, &Log::new([CUSTOMERS]), &create(seed))
                .unwrap_or_else(|e| panic!("seed {seed}: create: {e:?}"));
            let commits = commit_under_faults(seed, &rt, db, &mut reached);
            let faulted = rt;
            let rt = faulted.restarted();
            drop(faulted);
            let options = OpenOptions::default();
            let reopened = Database::open_in(rt.clone(), DATA, &Log::new([CUSTOMERS]), &options);
            judge(seed, &rt, reopened, &commits, &mut reached);
        }
        reached.assert_floors();
    }
}

mod uring {
    use super::*;

    #[test]
    fn only_reported_damage_is_blamed_and_loses_commits_and_lasting_damage_is_found() {
        let Some(backend) = adtb_testkit::backends::uring(64) else {
            return;
        };
        let mut reached = Reached::default();
        for seed in 0..deep(RUNS) + deep(LATE) {
            let held = scratch(backend, seed);
            let rt = OsRuntime::with_faults(held.path(), backend, calm(seed));
            let db = Database::open_in(rt.clone(), DATA, &Log::new([CUSTOMERS]), &create(seed))
                .unwrap_or_else(|e| panic!("seed {seed}: create: {e:?}"));
            let commits = commit_under_faults(seed, &rt, db, &mut reached);
            let faulted = rt;
            let rt = faulted.restarted();
            drop(faulted);
            let options = OpenOptions::default();
            let reopened = Database::open_in(rt.clone(), DATA, &Log::new([CUSTOMERS]), &options);
            judge(seed, &rt, reopened, &commits, &mut reached);
        }
        reached.assert_floors();
    }
}

fn scratch(backend: Backend, seed: u64) -> Scratch {
    Scratch::in_memory("real_file", &format!("db-faults-{}-{seed}", label(backend)))
}

/// Returns the options creating each run's database, with a pool small enough that the reads of
/// every name read pages it evicted.
fn create(seed: u64) -> OpenOptions {
    let late = seed >= deep(RUNS);
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(WORKERS),
        pool_bytes: Some(if late { 8 * POOL_BYTES } else { POOL_BYTES }),
        ..OpenOptions::default()
    }
}

/// Returns the rows each run commits: eight more than the frames of the pool an open derives
/// from [`create`], each row filling a page.
fn rows() -> usize {
    let least = (WORKERS + daemon::latching()) * LATCHES_PER_THREAD;
    least.max((POOL_BYTES / PAGE) as usize) + 8
}

/// Returns the name a backend's directories begin with.
fn label(backend: Backend) -> &'static str {
    match backend {
        Backend::Pool { .. } => "pool",
        Backend::Uring { .. } => "uring",
    }
}

/// A kind of damage the search injects, one per run beside failing and torn writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Latent,
    Corrupt,
    Misdirected,
}

const KINDS: [Kind; 3] = [Kind::Latent, Kind::Corrupt, Kind::Misdirected];

/// The damage to the data file a reopened database reads every name beside. [`plant`] damages pages
/// that hold no name. Drawn damage may reach one that does, and rotted bits and misdirected writes a
/// crash leaves quarantine what the read of the names needs, so that the read is refused.
const READ_BESIDE: (Cause, Kind) = (Cause::Planted, Kind::Latent);

impl Kind {
    fn of(damage: &Damage) -> Kind {
        match damage.kind() {
            DamageKind::Latent { .. } => Kind::Latent,
            DamageKind::Corrupt { .. } => Kind::Corrupt,
            DamageKind::Misdirected { .. } => Kind::Misdirected,
        }
    }
}

/// How run `seed` is faulted. Its kind of damage goes by turns. Of each twelve runs, the first
/// draws no fault and ends with an insert whose force fails; the next two fail writes and forces
/// and spare the log, crashing only when a fatal I/O failure ends them; the next three spare the
/// log, damage less, so that the reopened database may still answer, and crash; the next three
/// damage the log too and crash; the last three spare the log and crash. A run of latent or rotting
/// reads makes them far likelier for one read of every name, which reads pages the pool evicted; a
/// run of latent reads draws few before it, since a read that fails ends the workload, and keeps
/// them for a verify after it, which reads every page. Unless a fatal I/O failure ends it, a run of
/// latent reads ends with [`plant`].
struct Plan {
    kind: Kind,
    faults: Faults,
    burst: Faults,
    verify: Option<Faults>,
    /// Whether the run draws no fault and fails the force of an insert after its commits.
    fails: bool,
    spare_log: bool,
    crash: bool,
    /// Whether the run draws no fault and crashes amid its commits, with every page written since the
    /// last force unforced. A judgement forces the data file, so a run judged first loses none.
    late: bool,
}

impl Plan {
    fn of(seed: u64) -> Plan {
        if seed >= deep(RUNS) {
            return Plan {
                kind: Kind::Latent,
                faults: calm(seed),
                burst: calm(seed),
                verify: None,
                fails: false,
                spare_log: true,
                crash: true,
                late: true,
            };
        }
        let kind = KINDS[(seed % 3) as usize];
        let group = seed / 3 % 4;
        let fails = group == 0 && kind == Kind::Latent;
        let mut faults = Faults {
            fail_p: if group == 0 && !fails { 0.05 } else { 0.0 },
            ..calm(seed)
        };
        let (mut burst, mut verify) = (faults, None);
        match kind {
            Kind::Latent if fails => {}
            Kind::Latent => {
                (faults.latent_p, burst.latent_p) = (0.0001, 0.15);
                verify = Some(Faults {
                    latent_p: 0.02,
                    ..calm(seed)
                });
            }
            Kind::Corrupt if group == 1 => (faults.corrupt_p, burst.corrupt_p) = (0.002, 0.01),
            Kind::Corrupt => (faults.corrupt_p, burst.corrupt_p) = (0.002, 0.05),
            Kind::Misdirected if group == 1 => {
                (faults.misdirect_p, burst.misdirect_p) = (0.05, 0.05);
            }
            Kind::Misdirected => (faults.misdirect_p, burst.misdirect_p) = (0.2, 0.2),
        }
        Plan {
            kind,
            faults,
            burst,
            verify,
            fails,
            spare_log: group != 2,
            crash: group > 0,
            late: false,
        }
    }
}

/// Returns the faults of run `seed` outside its workload: only the torn writes of a crash.
fn calm(seed: u64) -> Faults {
    Faults {
        seed,
        torn_p: TORN_P,
        ..Faults::none(SECTOR)
    }
}

/// What one faulted workload left: each commit acknowledged, by name, with the LSN below which
/// the log was durable when it was; the names of the commits whose call failed, which may or may
/// not have committed; how many fatal I/O failures there were, and how many of them were forced
/// within an insert's commit; the damage [`plant`] caused; and whether a crash ended it.
#[derive(Default)]
struct Commits {
    acked: BTreeMap<String, u64>,
    refused: BTreeSet<String>,
    storage: usize,
    forced: usize,
    planted: Vec<Damage>,
    crashed: bool,
    marked: BTreeSet<Quarantine>,
}

/// What the search reached of one kind of damage, summed over its runs on one backend.
#[derive(Clone, Copy, Debug, Default)]
struct Tally {
    caused: usize,
    /// The pages holding lasting damage that a check found, counted at each check.
    found: usize,
    /// The runs that caused it judged with the log undamaged, whether the reopen answered or was
    /// refused, where only the pages damage reached may be blamed.
    strict: usize,
    /// The acknowledged commits read back after a crash of a run that caused damage of this kind
    /// to the data file, with the log undamaged.
    acked: usize,
}

/// Where damage came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    /// The faults a run draws.
    Drawn,
    /// [`plant`].
    Planted,
}

impl Commits {
    fn cause(&self, damage: &Damage) -> Cause {
        match self.planted.contains(damage) {
            true => Cause::Planted,
            false => Cause::Drawn,
        }
    }
}

/// What the search reached, summed over its runs on one backend.
#[derive(Debug, Default)]
struct Reached {
    kinds: BTreeMap<(Cause, Kind), Tally>,
    log_damaged: usize,
    /// The runs a fatal I/O failure drawn ended, and those one forced within a commit did.
    failed: usize,
    forced: usize,
    lost: usize,
    torn: usize,
}

impl Reached {
    fn of(&mut self, of: (Cause, Kind)) -> &mut Tally {
        self.kinds.entry(of).or_default()
    }

    /// Fail unless the runs reached, on every kind of damage they drew and on the damage planted,
    /// damage caused, a check finding it and a run judged with the log undamaged; beside
    /// [`READ_BESIDE`], an acknowledged commit read back after a crash with the log undamaged; and a
    /// run with its log damaged, a fatal failure drawn, one forced within an insert's commit and a
    /// crash's losses.
    fn assert_floors(&self) {
        let floor = |n| deep(n) as usize;
        let drawn = KINDS.map(|kind| (Cause::Drawn, kind));
        for of in drawn.into_iter().chain([(Cause::Planted, Kind::Latent)]) {
            let t = self.kinds.get(&of).copied().unwrap_or_default();
            assert_reached(&format!("{of:?} damage caused"), t.caused, floor(5));
            assert_reached(&format!("{of:?} damage a check found"), t.found, floor(3));
            let strict = format!("a run causing {of:?} damage judged with the log undamaged");
            assert_reached(&strict, t.strict, floor(1) + 1);
            if of == READ_BESIDE {
                let acked = format!("an acknowledged commit read back beside {of:?} damage");
                assert_reached(&acked, t.acked, floor(1));
            }
        }
        assert_reached("a run with its log damaged", self.log_damaged, floor(1));
        let failed = "a fatal I/O failure drawn that ended a run";
        assert_reached(failed, self.failed, floor(1));
        let forced = "a fatal I/O failure forced within an insert's commit";
        assert_reached(forced, self.forced, floor(1));
        assert_reached("an unforced write a crash dropped", self.lost, floor(100));
        assert_reached("an unforced write a crash tore", self.torn, floor(100));
    }
}

/// What a run's reported damage allows the engine to blame: the pages of the data file damage
/// reached, and, once damage reached the log, the lowest LSN it reached.
struct Blame {
    pages: BTreeSet<u64>,
    log: Option<u64>,
    /// The marks a check of the faulted database judged already, which persist across a reopen
    /// that no longer holds the pages that explained them.
    marked: BTreeSet<Quarantine>,
}

impl Blame {
    /// Returns what `damage` and `lasting` allow, `lasting` naming where a log file damage
    /// reached lies now.
    fn of(damage: &[Damage], lasting: &[Lasting]) -> Blame {
        let at_then = damage
            .iter()
            .filter(|d| d.path().starts_with(LOG_DIR))
            .map(|d| lsn(d.path(), first_byte(d)));
        let at_now = lasting
            .iter()
            .filter(|l| l.path().starts_with(LOG_DIR))
            .flat_map(|l| l.bytes().iter().map(|b| lsn(l.path(), b.start)));
        Blame {
            pages: damage
                .iter()
                .filter(|d| d.path() == DATA)
                .flat_map(blamable_pages)
                .collect(),
            log: at_then.chain(at_now).min(),
            marked: BTreeSet::new(),
        }
    }

    /// Fail unless `page` is one the damage reached, or, with `by_log` and the log damaged, any
    /// page.
    fn page(&self, seed: u64, what: &str, page: u64, by_log: bool) {
        assert!(
            (by_log && self.log.is_some()) || self.pages.contains(&page),
            "seed {seed}: {what} blames page {page}, which no reported damage reached: data \
             pages {:?}, log from {:?}",
            self.pages,
            self.log
        );
    }
}

/// Returns whether damage to the log may make a check find `damage` on a page no damage
/// reached: the page is past the log, or holds ids the log cannot settle.
fn log_explains(damage: &PageDamage) -> bool {
    match damage {
        PageDamage::Stale { expected, found } => found > expected,
        PageDamage::LogUnproven { .. } => true,
        _ => false,
    }
}

/// What a check of run `seed` is judged against: the run's blame, and its database while open.
struct Judge<'a> {
    seed: u64,
    blame: &'a Blame,
    db: Option<&'a Database<OsRuntime>>,
}

impl Judge<'_> {
    /// Fail unless every page `text` names is one the damage reached and every object it names
    /// is quarantined as [`Judge::mark`] allows, and unless it names one of either or the log
    /// is damaged.
    fn text(&self, what: &str, text: &str) {
        let pages = named_pages(text);
        for &page in &pages {
            self.blame.page(self.seed, what, page, false);
        }
        let marks = self.named_marks(text);
        for &mark in &marks {
            self.mark(what, mark);
        }
        assert!(
            !pages.is_empty() || !marks.is_empty() || self.blame.log.is_some(),
            "seed {}: {what} names neither a page nor an object, with the log undamaged: {text}",
            self.seed
        );
    }

    /// Returns whether `o` belongs to a relation of the engine's own modules, whose pages, like
    /// the catalog's, quarantine the database.
    fn engine_held(&self, o: Object) -> bool {
        let db = self.db.expect("an object is judged on an open database");
        matches!(
            db.testing().holder(o),
            Ok(Holder::Relation {
                engine_module: true,
                ..
            })
        )
    }

    /// Returns each mark whose name `text` holds: the database's, and those of its relations'
    /// heaps and indexes.
    fn named_marks(&self, text: &str) -> Vec<Quarantine> {
        let Some(db) = self.db else {
            return Vec::new();
        };
        let mut marks: BTreeSet<Quarantine> = db.tested_pager().quarantined();
        marks.insert(Quarantine::Database);
        for o in db.testing().objects() {
            marks.extend(db.testing().own_mark(o));
        }
        marks
            .into_iter()
            .filter(|m| text.contains(&db.testing().mark_name(*m)))
            .collect()
    }

    /// Fail unless `mark` is one the damage explains: an object's when it owns a page the engine
    /// refused or the damage reached, its listing stopping at the first page it cannot read; an
    /// index's also when such a page is one of the heaps of the relation it is over, whose rows a
    /// check of the index reads; the database's when such a page is one no relation
    /// outside the engine's modules holds, every listing having been read, or the log is damaged.
    fn mark(&self, what: &str, mark: Quarantine) {
        let seed = self.seed;
        if self.blame.marked.contains(&mark) {
            return;
        }
        let db = self.db.expect("a mark is judged on an open database");
        let refused = db.tested_pager().damaged();
        let damaged: BTreeSet<Pid> = refused
            .keys()
            .copied()
            .chain(self.blame.pages.iter().map(|&p| Pid::from_raw(p)))
            .collect();
        let mut owned = BTreeSet::new();
        let mut indexed = BTreeSet::new();
        let mut unlisted = Vec::new();
        let indexes: BTreeSet<_> = db
            .testing()
            .objects()
            .into_iter()
            .filter(|o| db.testing().own_mark(*o).is_ok_and(|m| m == mark))
            .filter_map(|o| match o {
                Object::Index(id) | Object::HistoryIndex(id) => {
                    db.tested_db().relation_of_index(id)
                }
                _ => None,
            })
            .collect();
        for o in db.testing().objects() {
            let mine = db.testing().own_mark(o).is_ok_and(|m| m == mark);
            let listed = match o {
                Object::Index(_) | Object::HistoryIndex(_) => db.testing().pages(o),
                _ => db.testing().owned(o),
            };
            let pages = match listed {
                Ok(pages) => pages,
                Err(Failed::Page(e) | Failed::Tree(btree::Error::Page(e))) => vec![e.pid],
                Err(e) => {
                    unlisted.push((o, e));
                    continue;
                }
            };
            if mine && pages.iter().any(|p| damaged.contains(p)) {
                return;
            }
            if self.engine_held(o) {
                continue;
            }
            let relation = match db.testing().own_mark(o) {
                Ok(Quarantine::Heap(heap)) => db.tested_db().relation_of(heap).map(|(r, _)| r),
                _ => None,
            };
            if relation.is_some_and(|r| indexes.contains(&r)) {
                indexed.extend(pages.iter().copied());
            }
            owned.extend(pages);
        }
        if damaged.iter().any(|p| indexed.contains(p)) {
            return;
        }
        if mark == Quarantine::Database {
            let unowned: Vec<_> = damaged.difference(&owned).collect();
            assert!(
                self.blame.log.is_some() || (!unowned.is_empty() && unlisted.is_empty()),
                "seed {seed}: {what}: quarantined whole with the log undamaged and no damaged \
                 page outside the relations' objects: damaged {damaged:?}, unowned {unowned:?}, \
                 unlisted {unlisted:?}, refused {refused:?}"
            );
            return;
        }
        panic!(
            "seed {seed}: {what}: {mark:?} quarantined, owning no page damage reached: damaged \
             {damaged:?}, refused {refused:?}"
        );
    }
}

/// Returns the LSN of byte `at` of the log segment at `path`, which its name gives the first LSN
/// of in hexadecimal.
fn lsn(path: &str, at: u64) -> u64 {
    let name = path.rsplit('/').next().unwrap_or(path);
    let base = u64::from_str_radix(name, 16)
        .unwrap_or_else(|e| panic!("the log file {path} is named for no LSN: {e}"));
    base + at
}

/// Returns the first byte of its file `damage` reached.
fn first_byte(damage: &Damage) -> u64 {
    match damage.kind() {
        DamageKind::Latent { sector } => sector * SECTOR,
        DamageKind::Corrupt { byte, .. } => byte,
        DamageKind::Misdirected { offset, target, .. } => offset.min(target),
    }
}

/// Returns the pages of the data file `damage` may be blamed on: the sector made unreadable or
/// rotted, and where a misdirected write landed and where it was meant to land.
fn blamable_pages(damage: &Damage) -> Vec<u64> {
    let bytes = |start: u64, len: u64| start / PAGE..(start + len).div_ceil(PAGE);
    match damage.kind() {
        DamageKind::Latent { sector } => bytes(sector * SECTOR, SECTOR).collect(),
        DamageKind::Corrupt { byte, .. } => bytes(byte, 1).collect(),
        DamageKind::Misdirected {
            offset,
            target,
            len,
        } => bytes(target, len).chain(bytes(offset, len)).collect(),
    }
}

/// Returns each number that follows the word "page", or that a printed `Pid` holds, in `text`.
fn named_pages(text: &str) -> Vec<u64> {
    ["page ", "Pid("]
        .iter()
        .flat_map(|word| text.split(word).skip(1))
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

fn printed(rows: DynRows) -> BTreeSet<String> {
    let form = rows.form().clone();
    rows.map(|r| print(&r.expect("a row"), &form).expect("a row prints"))
        .collect()
}

fn answers(db: &Database<OsRuntime>, text: &str) -> Result<BTreeSet<String>, Error> {
    Ok(printed(
        db.query_text(text, &[], &CallOptions::default())?
            .items
            .remove(0),
    ))
}

/// Fail unless `e` is a failure damage may cause, naming only what `judge` allows.
fn damage_failure(judge: &Judge<'_>, what: &str, e: &Error) {
    match e {
        Error::Fatal {
            reason: FatalReason::Quarantined { what: named },
        } => judge.text(what, named),
        Error::Fatal {
            reason: FatalReason::Storage { detail },
        } => judge.text(what, detail),
        _ => panic!("seed {}: {what} fails as no damage does: {e:?}", judge.seed),
    }
}

/// Fail unless every row of `rows`, the findings of a verify named `what`, names only what
/// `judge` allows, which a verify with no damage reported meets by finding nothing.
fn judge_findings(judge: &Judge<'_>, what: &str, rows: Result<DynRows, Error>) {
    match rows {
        Ok(rows) => {
            for row in printed(rows) {
                judge.text(what, &row);
            }
        }
        Err(e) => damage_failure(judge, what, &e),
    }
}

/// Fail unless every name of `got` is one a call of `commits` wrote.
fn only_written(seed: u64, what: &str, commits: &Commits, got: &BTreeSet<String>) {
    let unknown: Vec<_> = got
        .iter()
        .filter(|n| !commits.acked.contains_key(*n) && !commits.refused.contains(*n))
        .collect();
    assert!(
        unknown.is_empty(),
        "seed {seed}: {what} reads names never written: {unknown:?}"
    );
}

/// Fail if `db` dropped a transaction since the last look, but for the two a fatal I/O failure
/// that stopped it can unwind: the running call's own and the ledger's.
fn few_dropped(seed: u64, db: &Database<OsRuntime>, what: &str) {
    let (calm, unwound) = db.tested_db().take_drops();
    let stopped = db.tested_pager().stop().stopped().is_some();
    assert!(
        calm == 0 && unwound <= if stopped { 2 } else { 0 },
        "seed {seed}: {what}: {calm} transactions dropped and {unwound} unwound, stopped {stopped}"
    );
}

/// Returns what `body`, a call on `db` named `what`, returns, or `None` when a fatal I/O failure
/// ended it.
fn call<T>(
    seed: u64,
    db: &Database<OsRuntime>,
    what: &str,
    body: impl FnOnce() -> Result<T, Error>,
) -> Option<Result<T, Error>> {
    match panic::catch_unwind(AssertUnwindSafe(body)) {
        Ok(result) => Some(result),
        Err(payload) if payload.is::<FatalIo>() => {
            few_dropped(seed, db, what);
            None
        }
        Err(payload) => panic::resume_unwind(payload),
    }
}

/// Run `body`, named `what`, on `db`. Returns how many fatal I/O failures, a background thread's
/// among them, ended it: 0 or 1.
fn fatal_in(seed: u64, db: &Database<OsRuntime>, what: &str, body: impl FnOnce()) -> usize {
    let ran = call(seed, db, what, || {
        body();
        Ok(())
    });
    usize::from(ran.is_none())
}

/// Run `judge` on what the damage `rt` reported allows of `db`, with only `calm` faults from now
/// on. Returns what [`fatal_in`] does of the judging.
fn judged(
    seed: u64,
    db: &Database<OsRuntime>,
    rt: &OsRuntime,
    what: &str,
    judge: impl FnOnce(&Judge<'_>),
) -> usize {
    rt.set_faults(calm(seed));
    let blame = Blame::of(&rt.damage(), &rt.lasting());
    let on = Judge {
        seed,
        blame: &blame,
        db: Some(db),
    };
    fatal_in(seed, db, what, || judge(&on))
}

/// Have every write and force fail from when the calling thread's next commit is to log its record,
/// so that no thread's force makes the record durable. Returns whether that has come.
fn fail_next_force(seed: u64, db: &Database<OsRuntime>, rt: &OsRuntime) -> Arc<AtomicBool> {
    let came = Arc::new(AtomicBool::new(false));
    let (rt, seen, me) = (rt.clone(), came.clone(), std::thread::current().id());
    db.testing().on_step(move |s| {
        let mine = s == Step::Recording && std::thread::current().id() == me;
        if mine && !seen.swap(true, Ordering::AcqRel) {
            rt.set_faults(Faults {
                fail_p: 1.0,
                ..calm(seed)
            });
        }
    });
    came
}

/// Insert customer `i` on `db`, noting in `commits` what became of it. Returns the failure that
/// ended it short of a fatal I/O failure, or `None` for that.
fn insert(
    (seed, i): (u64, usize),
    db: &Database<OsRuntime>,
    commits: &mut Commits,
) -> Option<Result<(), Error>> {
    let name = format!("\"c{i}{}\"", "x".repeat(NAME_PAD));
    let text = format!("insert customers {{ name: {name} }}");
    let what = format!("commit {i}");
    few_dropped(seed, db, &format!("before {what}"));
    let ran = call(seed, db, &what, || {
        db.query_text(&text, &[], &CallOptions::default())
    });
    if let Some(Ok(_)) = &ran {
        let durable = db.tested_pager().durable().get();
        commits.acked.insert(name, durable);
    } else {
        commits.refused.insert(name);
    }
    if ran.is_none() {
        commits.storage += 1;
    }
    ran.map(|r| r.map(drop))
}

/// Insert one customer per commit, reading every name back every fifth commit, then, when `plan`
/// says, insert one more whose force fails, and end. Else read every name once more under `plan`'s
/// burst, again with each read twice as likely damaged until one damaged the data file, then,
/// whether the last read failed or not, verify the database under `plan`'s faults of verify when it
/// states them. Stop at the first other call that fails. Judge each failure and each verify's
/// findings with only `calm` faults, which stay until the next call sets its own.
fn workload(
    seed: u64,
    db: &Database<OsRuntime>,
    rt: &OsRuntime,
    plan: &Plan,
    commits: &mut Commits,
) {
    let failed =
        |what: &str, e: &Error| judged(seed, db, rt, what, |judge| damage_failure(judge, what, e));
    let count = if plan.late { LATE_ROWS } else { rows() };
    for i in 0..count {
        match insert((seed, i), db, commits) {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                commits.storage += failed(&format!("commit {i}"), &e);
                return;
            }
            None => return,
        }
        if i % 5 == 4 && !plan.late {
            let what = format!("the read after commit {i}");
            match call(seed, db, &what, || answers(db, NAMES)) {
                Some(Ok(got)) => only_written(seed, &what, commits, &got),
                Some(Err(e)) => {
                    commits.storage += failed(&what, &e);
                    return;
                }
                None => {
                    commits.storage += 1;
                    return;
                }
            }
        }
    }
    if plan.late {
        return;
    }
    if plan.fails {
        let came = fail_next_force(seed, db, rt);
        let ended = insert((seed, rows()), db, commits);
        let recorded = came.load(Ordering::Acquire);
        assert_eq!(
            (true, None),
            (recorded, ended),
            "seed {seed}: the last insert"
        );
        commits.forced += 1;
        return;
    }
    let mut burst = plan.burst;
    loop {
        rt.set_faults(burst);
        let what = "the read under the burst";
        match call(seed, db, what, || answers(db, NAMES)) {
            Some(Ok(got)) => only_written(seed, what, commits, &got),
            Some(Err(e)) => commits.storage += failed(what, &e),
            None => commits.storage += 1,
        }
        if commits.storage > 0 {
            return;
        }
        if plan.kind == Kind::Misdirected || rt.damage().iter().any(|d| d.path() == DATA) {
            break;
        }
        burst.latent_p = (2.0 * burst.latent_p).min(1.0);
        burst.corrupt_p = (2.0 * burst.corrupt_p).min(1.0);
    }
    let Some(faults) = plan.verify else {
        return;
    };
    rt.set_faults(faults);
    let what = "the verify after the commits";
    match call(seed, db, what, || {
        db.testing().flush();
        Ok(db.verify(None))
    }) {
        Some(Ok(rows)) => {
            commits.storage += judged(seed, db, rt, what, |judge| {
                judge_findings(judge, what, rows);
            });
        }
        Some(Err(e)) => commits.storage += failed(what, &e),
        None => commits.storage += 1,
    }
}

/// Returns the pages of the large values of constructor `ctor` of `relation`.
fn large_pages(db: &Database<OsRuntime>, relation: &str, ctor: &str) -> Vec<Pid> {
    let large = db.testing().large(relation, ctor);
    let pages = db.testing().pages(large.expect("it has large values"));
    pages.unwrap_or_else(|e| panic!("the pages of {relation}: {e:?}"))
}

/// Fill [`PLANTED`] pages of `spares`, vacuum it, so that no background vacuum writes them later.
/// Returns the pages.
fn fill_spares(seed: u64, db: &Database<OsRuntime>) -> Vec<Pid> {
    let insert = format!("insert spares {{ name: \"{}\" }}", "x".repeat(NAME_PAD));
    for text in [insert.as_str(); PLANTED]
        .into_iter()
        .chain(["vacuum spares"])
    {
        db.query_text(text, &[], &CallOptions::default())
            .unwrap_or_else(|e| panic!("seed {seed}: the spares: {e:?}"));
    }
    let pages = large_pages(db, "shop::spares", "Spare");
    assert_eq!(PLANTED, pages.len(), "seed {seed}: each spare fills a page");
    pages
}

/// Make a sector of each of `pages` unreadable, and, unless the device spares the log, what a
/// scan of it reads, by a check of each page under certain latent reads. Leave only `calm` faults.
/// Returns the damage reported meanwhile.
///
/// Precondition: the data file holds the pages.
fn plant(seed: u64, db: &Database<OsRuntime>, rt: &OsRuntime, pages: &[Pid]) -> Vec<Damage> {
    let before = rt.damage();
    rt.set_faults(Faults {
        latent_p: 1.0,
        ..calm(seed)
    });
    for &pid in pages {
        let damage = PageDamage::Unreadable;
        let pager = db.tested_pager();
        let checked = pager.check_page(pid, &pager.read_log(true));
        assert_eq!(Err(PageError { pid, damage }), checked, "seed {seed}");
    }
    rt.set_faults(calm(seed));
    let mut planted = rt.damage();
    planted.retain(|d| !before.contains(d));
    planted
}

/// Run [`workload`] on `db`, new on `rt`, with the background scrub and vacuum running, under
/// the faults run `seed`'s plan states. Unless a fatal I/O failure ended it, stop the faults,
/// [`plant`] in a run of latent reads and judge its pages as [`judge_pages`] does. Then crash it,
/// or close it when the plan says and no fatal failure came. Returns what the calls left.
fn commit_under_faults(
    seed: u64,
    rt: &OsRuntime,
    db: Database<OsRuntime>,
    reached: &mut Reached,
) -> Commits {
    let plan = Plan::of(seed);
    let scrub = "set setting ScrubInterval = { every: Some { value: 1ms } }";
    db.query_text(scrub, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("seed {seed}: the scrub's setting: {e:?}"));
    let spares = fill_spares(seed, &db);
    if plan.spare_log {
        rt.spare(&[LOG_DIR]);
    }
    rt.set_faults(plan.faults);
    let mut commits = Commits::default();
    workload(seed, &db, rt, &plan, &mut commits);
    reached.forced += commits.forced;
    reached.failed += commits.storage - commits.forced;
    if commits.storage == 0 && !plan.late {
        rt.set_faults(calm(seed));
        let what = "the faulted database";
        let mut planted = Vec::new();
        let mut ended = fatal_in(seed, &db, what, || {
            if plan.kind == Kind::Latent {
                db.testing().flush();
                planted = plant(seed, &db, rt, &spares);
            }
        });
        commits.planted = planted;
        if ended == 0 {
            ended = fatal_in(seed, &db, what, || {
                judge_pages(seed, what, &db, rt, &commits, reached);
            });
        }
        commits.storage += ended;
        commits.marked = db.tested_pager().quarantined();
    }
    if plan.crash || commits.storage > 0 {
        let loss = rt.crash();
        reached.lost += loss.lost;
        reached.torn += loss.torn;
        commits.crashed = true;
    }
    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| drop(db)))
        && !payload.is::<FatalIo>()
    {
        let message = payload.downcast_ref::<String>().map(String::as_str);
        panic!(
            "seed {seed}: the close fails: {}",
            message.unwrap_or("a non-text panic")
        );
    }
    commits
}

/// A page, with whether the allocation bitmap calls it free.
type Mapped = (Pid, Result<bool, PageError>);

/// Returns each damage of the data file `rt` says lasts, with the pages it holds as the allocation
/// bitmap of `db` has them.
fn lasting_pages(db: &Database<OsRuntime>, rt: &OsRuntime) -> Vec<(Lasting, Vec<Mapped>)> {
    let mut lasting = rt.lasting();
    lasting.retain(|l| l.path() == DATA);
    let pager = db.tested_pager();
    let allocated = pager.allocated();
    let free = |p: Pid| match &allocated {
        Ok(pages) => Ok(!pages.contains(&p) && pager.held_unwalked(p).is_none()),
        Err(e) => Err(*e),
    };
    let mapped = |l: Lasting| {
        let pages = (l.bytes().iter()).flat_map(|b| b.start / PAGE..b.end.div_ceil(PAGE));
        let pages: BTreeSet<_> = pages.map(Pid::from_raw).collect();
        let pages = pages.range(Pid::FIRST_DATA..);
        let mapped = pages.map(|&p| (p, free(p))).collect();
        (l, mapped)
    };
    lasting.into_iter().map(mapped).collect()
}

/// Stop the threads of `db` and write every changed page, then fail unless the check of the file's
/// pages and log, the pages the engine refused and the objects it quarantined blame only what the
/// damage `rt` reported allows, unless the damage lasting in the data file is the same before and
/// after the check, and unless the check finds every allocated page holding it. Count what it
/// found in `reached`. Returns what the damage and the marks of `left` allow.
fn judge_pages(
    seed: u64,
    what: &str,
    db: &Database<OsRuntime>,
    rt: &OsRuntime,
    left: &Commits,
    reached: &mut Reached,
) -> Blame {
    db.halt();
    db.testing().flush();
    let mut blame = Blame::of(&rt.damage(), &rt.lasting());
    blame.marked.clone_from(&left.marked);
    let lasting = lasting_pages(db, rt);
    let verified = db.testing().verify_pages();
    assert_eq!(
        lasting,
        lasting_pages(db, rt),
        "seed {seed}: {what}: the damage that lasts, or whether its pages are free, changed under \
         the verify"
    );
    let mut named = BTreeSet::new();
    for finding in &verified.findings {
        match finding {
            Finding::Page { pid, damage } => {
                blame.page(seed, what, pid.get(), log_explains(damage));
                named.insert(pid.get());
            }
            Finding::Orphan(pid) => {
                blame.page(seed, what, pid.get(), true);
                named.insert(pid.get());
            }
            Finding::Log(_) => assert!(
                blame.log.is_some(),
                "seed {seed}: {what}: {finding:?} with the log undamaged"
            ),
            Finding::Unlisted => panic!("seed {seed}: {what}: the damage list overflowed"),
        }
    }
    for unread in verified.unread() {
        match unread {
            Unread::Page(e) => {
                blame.page(seed, what, e.pid.get(), false);
                named.insert(e.pid.get());
            }
            Unread::Log(_) => assert!(
                blame.log.is_some(),
                "seed {seed}: {what}: {unread:?} with the log undamaged"
            ),
        }
    }
    for (pid, damage) in db.tested_pager().damaged() {
        let refusal = format!("{what}'s refusal");
        blame.page(seed, &refusal, pid.get(), log_explains(&damage));
    }
    let judge = Judge {
        seed,
        blame: &blame,
        db: Some(db),
    };
    for mark in db.tested_pager().quarantined() {
        judge.mark(what, mark);
    }
    for (l, pages) in lasting {
        for (pid, free) in pages {
            if free == Ok(true) {
                continue;
            }
            assert!(
                named.contains(&pid.get()),
                "seed {seed}: {what}: verify misses {pid:?}, free {free:?} and holding {l:?} \
                 before and after it, held by {:?}; a second check of it says {:?}: {verified:?}",
                db.testing().holders(pid, Phase::Running),
                db.tested_pager()
                    .check_page(pid, &db.tested_pager().read_log(true))
            );
            let of = (left.cause(l.damage()), Kind::of(l.damage()));
            reached.of(of).found += 1;
        }
    }
    blame
}

/// Judge `reopened`, the reopen of the database a faulted run left on `rt`, restarted, against
/// the damage the run's faults reported. A refused open needs reported damage. Every name read is
/// one a call wrote, and every acknowledged commit is read unless damage reached the log below
/// the LSN the log was durable to when it was acknowledged. A verify and the pages are judged as
/// [`judge_findings`] and [`judge_pages`] say.
fn judge(
    seed: u64,
    rt: &OsRuntime,
    reopened: Result<Database<OsRuntime>, OpenError>,
    commits: &Commits,
    reached: &mut Reached,
) {
    let damage = rt.damage();
    let of = |d: &Damage| (commits.cause(d), Kind::of(d));
    for d in &damage {
        reached.of(of(d)).caused += 1;
    }
    let kinds: BTreeSet<_> = damage.iter().map(of).collect();
    let mut blame = Blame::of(&damage, &rt.lasting());
    blame.marked.clone_from(&commits.marked);
    if blame.log.is_some() {
        reached.log_damaged += 1;
    } else {
        for &kind in &kinds {
            reached.of(kind).strict += 1;
        }
    }
    let judge = Judge {
        seed,
        blame: &blame,
        db: None,
    };
    let db = match reopened {
        Ok(db) => db,
        Err(e @ (OpenError::Corrupt { .. } | OpenError::Io(_))) => {
            let text = match e {
                OpenError::Corrupt { detail } => detail,
                e => format!("{e:?}"),
            };
            return judge.text("the reopen", &text);
        }
        Err(e) => panic!("seed {seed}: the reopen fails as no damage does: {e:?}"),
    };
    let judge = Judge {
        db: Some(&db),
        ..judge
    };
    match answers(&db, NAMES) {
        Ok(got) => {
            only_written(seed, "the reopened database", commits, &got);
            let unexplained: Vec<_> = commits
                .acked
                .iter()
                .filter(|(name, _)| !got.contains(*name))
                .filter(|(_, durable)| blame.log.is_none_or(|d| d >= **durable))
                .collect();
            assert!(
                unexplained.is_empty(),
                "seed {seed}: acknowledged and lost with no damage to the log below them: \
                 {unexplained:?}, log damaged from {:?}",
                blame.log
            );
            if commits.crashed && blame.log.is_none() {
                let on_data = damage.iter().filter(|d| d.path() == DATA);
                let beside: BTreeSet<_> = on_data.map(of).collect();
                for kind in beside {
                    reached.of(kind).acked += commits.acked.len();
                }
            }
        }
        Err(e) => damage_failure(&judge, "the read of the reopened database", &e),
    }
    judge_findings(
        &judge,
        "the verify of the reopened database",
        db.verify(None),
    );
    judge_pages(seed, "the reopened database", &db, rt, commits, reached);
}

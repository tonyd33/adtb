//! The search for damage a consumer misses: generated sequences over every kind of page that
//! holds data or evidence, each fault at each write-out, then every consumer of the file.

mod bitmap;
mod case;
mod consumers;
mod generate;
mod index_shape;
mod judge;
mod ledger;
mod logical;
mod migrated;
mod misnamed;
mod plans;
mod pool;
mod reshaped;
mod stated;
mod taken;
mod world;

use adtb::testing::Pid;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use adtb_testkit::profile::{assert_reached, every_case};
use case::{FAULTS, FOLDS, Fault, Fold, Injection, Point};
use consumers::{CONSUMERS, Consumer};
use judge::{Row, Violation};
use stated::{Class, Held, PHASES, Phase};
use world::{KINDS, Kind};

/// How much of the search a run covers.
struct Tier {
    /// The most sequences a shard plans.
    sequences: u64,
    /// The cases of each kind a shard runs.
    per_kind: usize,
    /// The cases that reach each cell of a kind and a consumer the search reaches, and that
    /// compare where the plan placed a page with the mapping's walk.
    per_cell: usize,
    /// The most write-outs a shard steers to the pages of each holder of a row still to ask.
    steers: usize,
    /// Whether a shard runs sequences while a row of the stated table its fault can ask is unasked
    /// or a kind no consumer reaches has fewer cases than `per_kind`, and fails on a row none
    /// asked or, for a lasting unreadable page, when no restart failed its reads again.
    every_row: bool,
}

/// Returns the tier the nextest profile asks: 32 cases of each kind, 4 that reach each cell and
/// every row of the stated table under `deep`, else the per-change tier's one case of each kind
/// and cell.
fn tier() -> Tier {
    if every_case() {
        Tier {
            sequences: 160,
            per_kind: 32,
            per_cell: 4,
            steers: 32,
            every_row: true,
        }
    } else {
        Tier {
            sequences: 60,
            per_kind: 1,
            per_cell: 1,
            steers: 0,
            every_row: false,
        }
    }
}

/// Returns the kinds a fault can hit: an earlier incarnation only of a kind the engine's code
/// frees, and a tear of no page whose writes change only the device's first atomic unit, which a
/// tear lands whole or not at all.
fn kinds(fault: Fault) -> Vec<Kind> {
    KINDS
        .into_iter()
        .filter(|k| fault != Fault::LostEarlier || judge::freed(*k))
        .filter(|k| fault != Fault::Torn || !UNTORN.contains(k))
        .collect()
}

/// The kinds whose every write changes only the first atomic unit of its page.
const UNTORN: [Kind; 6] = [
    Kind::Directory,
    Kind::VisibilityMap,
    Kind::DamageList,
    Kind::Lives,
    Kind::Bitmap,
    Kind::Marks,
];

/// A failure main shows: the cell, the user relation the page belongs to, the shape of its
/// violation, its ticket and the case that shows it, with the second fault of a pair.
struct Known {
    /// Whether the case runs with a vacuum beside each write.
    vacuum: bool,
    fault: Fault,
    kind: Kind,
    owner: Option<world::Rel>,
    consumer: Consumer,
    what: &'static str,
    ticket: &'static str,
    seed: u64,
    at: usize,
    /// The second fault of a pair and the kind of page its write-out writes.
    then: Option<(Point, Kind)>,
}

/// The failures main shows. When a change moves the write-outs of the generated cases, run
/// [`nearest_pins`] for the nearest write-out that shows each entry whose pin no longer does, the
/// pinned pairs among them.
const KNOWN: &[Known] = &[];

/// The cells whose every case ends at a failed open, which no consumer after it can reach, with
/// the rule that makes the open fail.
const AT_OPEN: &[(Fault, Kind, &str)] = &[
    (
        Fault::UnreadableLasting,
        Kind::CommitLog,
        "A failed open that found no damaged page, or an unreadable one, still fails.",
    ),
    (
        Fault::UnreadableLasting,
        Kind::Marks,
        "An I/O failure reading the marks' page at open fails the open and marks nothing.",
    ),
];

/// The cells of a kind the engine's code frees that no sequence reaches, `None` for every
/// consumer, with why.
const UNREACHED: &[(Fault, Kind, Option<Consumer>, &str)] = &[
    (
        Fault::LostEarlier,
        Kind::CommitLog,
        None,
        "truncation frees only a status page wholly below its bound, and one page holds the \
         status of 32 thousand ids while a sequence assigns some thousands",
    ),
    (
        Fault::LostEarlier,
        Kind::Index,
        Some(Consumer::Read),
        "the only index pages a sequence frees are those of tags, which the drop that frees them \
         leaves no read of",
    ),
];

/// The kinds a lost write of a case never leaves blank, with why: the first write-out of every
/// page of them a sequence uses is the create's, which no case faults.
const NEVER_BLANK: &[(Kind, &str)] = &[
    (
        Kind::CommitLog,
        "the create writes the one status page a sequence uses, which holds the status of 32 \
         thousand ids while a sequence assigns some thousands",
    ),
    (Kind::DamageList, "the pager's create writes the list page"),
    (
        Kind::Lives,
        "the pager's create writes the first page of the list of lives",
    ),
    (
        Kind::Bitmap,
        "the create writes the bitmap page of the one group a sequence's file spans",
    ),
    (Kind::Marks, "the pager's create writes the marks' page"),
];

/// Returns the classes of damage the table is asked of for a page `fault` hits: none for a tear,
/// which lands whole or is a lost write.
fn classes(fault: Fault) -> &'static [Class] {
    match fault {
        Fault::LostEarlier | Fault::LostCurrent | Fault::Recycled => {
            &[Class::Damaged, Class::Settled, Class::Unarmed]
        }
        Fault::Flipped => &[Class::Damaged, Class::Unarmed],
        Fault::UnreadableOnce | Fault::UnreadableLasting => &[Class::Unread],
        Fault::Torn => &[],
    }
}

/// Returns the rule by which no case of `fault` asks `row`, `None` for a row its cases must ask.
fn unasked(fault: Fault, row: Row) -> Option<&'static str> {
    use Phase::{Opening, Running};
    let (class, held, phase) = row;
    match (class, held) {
        (Class::Settled, h) if h != Held::CommitLog => {
            return Some("only a commit log status page settles");
        }
        (Class::Unarmed, h) if h != Held::LsnMap => {
            return Some(
                "of the pages a fault hits only an LSN map page out of shape leaves the open \
                 unproven",
            );
        }
        (Class::Unarmed, _) if phase == Running => {
            return Some("only an open's recovery reads the map to prove the expected LSNs");
        }
        (_, Held::Retired) => {
            return Some(
                "no operation of a sequence swaps a tree; adtb-store's \
                 a_change_racing_the_mapper_leaves_no_mark_set_after_it asks it with a swap",
            );
        }
        (_, Held::Free) => {
            return Some(
                "a page free once the run closed is met only when the consumers allocate it \
                 again, and none of them allocates a page",
            );
        }
        (_, Held::Unreached) => {
            return Some("every page a sequence allocates is listed by the structure holding it");
        }
        _ => {}
    }
    match (fault, class, held, phase) {
        (Fault::LostEarlier, _, Held::CommitLog, _) => Some(
            "truncation frees only a status page wholly below its bound, and one page holds the \
             status of 32 thousand ids while a sequence assigns some thousands",
        ),
        (
            Fault::LostEarlier,
            _,
            Held::EngineRelation
            | Held::CatalogRoot
            | Held::CatalogRows
            | Held::Counters
            | Held::CommitTimes,
            _,
        ) => Some(
            "no operation of a sequence frees a page of the catalog or of an engine structure: \
             background vacuum is off, each vacuum, alone or beside a write, is of a user \
             relation, and a migration drops only a user relation",
        ),
        (
            Fault::LostEarlier,
            _,
            Held::Bitmap | Held::MarksPage | Held::DamageList | Held::Lives | Held::LsnMap,
            _,
        ) => {
            Some("a lost write of an earlier incarnation hits only a kind the engine's code frees")
        }
        (_, Class::Damaged, Held::MarksPage | Held::DamageList, Running) => Some(
            "the open reads this page into memory and maps a damaged copy of it, and no call \
             reads it from the device again",
        ),
        (Fault::LostCurrent, Class::Damaged, Held::LsnMap, Running) => Some(
            "a map page is read from the device again only by a recycle's fold, and a recycle \
             after the lost write makes it a write recycled past",
        ),
        (_, Class::Damaged, Held::CatalogRoot | Held::CatalogRows, Running) => Some(
            "gap: a call reads a catalog page from the device only after the pool evicts it, \
             which no sequence's working set forces",
        ),
        (Fault::Recycled, Class::Settled, Held::CommitLog, Opening) => Some(
            "a recycle past the lost write leaves the search no record of the log the open after \
             the loss read",
        ),
        (_, Class::Settled, Held::CommitLog, Running) => {
            Some("only the open of the commit log settles a status page")
        }
        (
            Fault::UnreadableOnce,
            Class::Unread,
            Held::CatalogRoot
            | Held::CatalogRows
            | Held::MarksPage
            | Held::DamageList
            | Held::Lives,
            Running,
        ) => Some(
            "the faulted run reads this page only while it opens, and the read that failed once \
             is not repeated by a consumer",
        ),
        (Fault::UnreadableOnce, Class::Unread, Held::LsnMap, Running) => Some(
            "the faulted run meets an LSN map page that fails once in a recycle's fold, which then \
             takes no checkpoint and fails no operation, or in an open, whose next call reads it \
             again and fails naming no page",
        ),
        (Fault::UnreadableOnce, Class::Unread, h, Opening) if h != Held::Relation => Some(
            "a read the device fails records nothing, so the consumers' open holds a record of \
             the page only when the sequence recorded it damaged on purpose, a page of a \
             relation's heap",
        ),
        (Fault::UnreadableLasting, Class::Unread, Held::LsnMap, Running) => Some(
            "the open's recovery reads every LSN map page, so it meets one unreadable for good",
        ),
        (
            Fault::UnreadableLasting,
            Class::Unread,
            Held::CatalogRoot
            | Held::CatalogRows
            | Held::Counters
            | Held::CommitLog
            | Held::CommitTimes
            | Held::MarksPage,
            _,
        ) => Some(
            "an open that cannot read this page fails or opens the database without its catalog, \
             and the consumers read no mapping of it",
        ),
        (
            Fault::UnreadableLasting,
            Class::Unread,
            Held::Bitmap | Held::DamageList | Held::Lives,
            Running,
        ) => Some(
            "every open reads this page, so the consumers' open meets it unreadable and maps \
                 it while opening",
        ),
        _ => None,
    }
}

/// Returns every row of the stated table for the classes of `fault`.
fn rows_of(fault: Fault) -> impl Iterator<Item = Row> {
    classes(fault)
        .iter()
        .flat_map(|c| Held::ALL.map(|h| (*c, h)))
        .filter(|(_, h)| *h != Held::Log)
        .flat_map(|(c, h)| PHASES.map(|p| (c, h, p)))
}

/// Returns the rows the cases of `fault` must ask that `s` has not asked.
fn rows_due(fault: Fault, s: &Searched) -> Vec<Row> {
    rows_of(fault)
        .filter(|r| unasked(fault, *r).is_none())
        .filter(|r| !s.rows.contains_key(r))
        .collect()
}

/// Fail if the cases of `fault` asked a row [`unasked`] lists, or with `every_row`,
/// unless they asked every row of the stated table for its classes but those it lists.
fn assert_rows_asked(fault: Fault, s: &Searched, every_row: bool, text: &str) {
    if every_row {
        let missed = rows_due(fault, s);
        assert_eq!(
            Vec::<Row>::new(),
            missed,
            "{fault:?}: rows of the stated table no case asked\n{text}"
        );
    }
    let came: Vec<Row> = rows_of(fault)
        .filter(|r| unasked(fault, *r).is_some())
        .filter(|r| s.rows.contains_key(r))
        .collect();
    assert_eq!(
        Vec::<Row>::new(),
        came,
        "{fault:?}: rows no case can ask were asked; drop their entries\n{text}"
    );
}

/// Returns why the cell of `fault`, `kind` and `consumer` is never reached, `None` for a cell
/// the search reaches.
fn unreached(fault: Fault, kind: Kind, consumer: Consumer) -> Option<&'static str> {
    UNREACHED
        .iter()
        .find(|(f, k, c, _)| *f == fault && *k == kind && c.is_none_or(|c| c == consumer))
        .map(|(_, _, _, why)| *why)
}

/// Returns whether no consumer of a page of `kind` is ever reached under `fault`.
fn never_reached(fault: Fault, kind: Kind) -> bool {
    UNREACHED
        .iter()
        .any(|(f, k, c, _)| *f == fault && *k == kind && c.is_none())
}

/// Returns the rule a cell of `fault` and `kind` ends at the open by, `None` for a cell its
/// consumers must reach.
fn at_open_rule(fault: Fault, kind: Kind) -> Option<&'static str> {
    AT_OPEN
        .iter()
        .find(|(f, k, _)| *f == fault && *k == kind)
        .map(|(_, _, rule)| *rule)
}

/// Returns up to `most` of `items`, spread from first to last.
fn spread(items: &[usize], most: usize) -> Vec<usize> {
    if items.len() <= most {
        return items.to_vec();
    }
    (0..most)
        .map(|i| items[i * (items.len() - 1) / (most - 1).max(1)])
        .collect()
}

/// A violation a case showed, with what reruns it.
#[derive(Debug)]
struct Found {
    kind: Kind,
    owner: Option<world::Rel>,
    violation: Violation,
    seed: u64,
    at: usize,
    ops: Vec<world::Op>,
    failed: BTreeMap<usize, String>,
}

/// Run the shard of `fault`: for every kind it can hit, cases until the tier's count, then fail on
/// any cell never reached or any violation no known failure names. Returns what the shard found.
fn shard(fault: Fault) -> String {
    let tier = tier();
    let found = search(fault, kinds(fault), &tier, false);
    if fault == Fault::Torn {
        let lacking = |of: fn(&(usize, usize)) -> usize| {
            KINDS
                .into_iter()
                .filter(|k| found.tearable.get(k).map_or(0, of) == 0)
                .collect::<Vec<Kind>>()
        };
        assert_eq!(
            Vec::<Kind>::new(),
            lacking(|n| n.0),
            "Torn: kinds no sequence wrote; write-outs and those a tear splits {:?}",
            found.tearable
        );
        assert_eq!(
            UNTORN.to_vec(),
            lacking(|n| n.1),
            "Torn: kinds no write-out of which a tear splits; write-outs and those a tear splits \
             {:?}",
            found.tearable
        );
    }
    if fault == Fault::UnreadableLasting && tier.every_row {
        assert_reached(
            "a lasting unreadable page failing reads after a restart",
            found.failed_after_restart,
            1,
        );
    }
    if fault == Fault::Recycled && tier.every_row {
        blank_reached(&found);
    }
    let text = report(fault, &found, &tier);
    if fault == Fault::Torn {
        return format!(
            "{text}Torn: write-outs and those a tear splits {:?}\n",
            found.tearable
        );
    }
    text
}

/// Fail unless each kind a lost write can leave blank has a case whose page a read through its
/// structure met blank, and no kind listed in [`NEVER_BLANK`] was left blank.
fn blank_reached(found: &Searched) {
    let listed = |k: &Kind| NEVER_BLANK.iter().any(|(n, _)| n == k);
    let blank = |k: Kind| found.blank.get(&k).copied().unwrap_or_default();
    let unmet: Vec<Kind> = KINDS
        .into_iter()
        .filter(|k| !listed(k) && blank(*k).1 == 0)
        .collect();
    assert_eq!(
        Vec::<Kind>::new(),
        unmet,
        "Recycled: kinds no case left blank with a read through its structure meeting it; blank \
         and met {:?}",
        found.blank
    );
    let came: Vec<Kind> = KINDS
        .into_iter()
        .filter(|k| listed(k) && blank(*k).0 > 0)
        .collect();
    assert_eq!(
        Vec::<Kind>::new(),
        came,
        "Recycled: kinds listed as never blank were left blank; drop their entries"
    );
}

/// Rerun every single-fault known failure of `fault`.
fn reruns(fault: Fault) {
    let known: Vec<&Known> = KNOWN
        .iter()
        .filter(|k| k.fault == fault && k.then.is_none())
        .collect();
    pool::map(&known, |k| named(k), |k| rerun(k));
}

/// Returns the case of `k` by its seed and write-outs.
fn named(k: &Known) -> String {
    let then = k
        .then
        .map(|(t, _)| format!(" then {} {:?}", t.at, t.injection));
    format!(
        "{:?} seed {} at {}{}",
        k.fault,
        k.seed,
        k.at,
        then.unwrap_or_default()
    )
}

/// Fail unless the write-out of `k`'s case still has its kind, owner and fault and the case
/// still shows its shape.
fn rerun(k: &Known) {
    let fault = k.fault;
    let plan = plans::plan(k.seed, k.vacuum);
    let injection = fault.injection();
    let cell = (plan.kind(k.at), plan.owner(k.at));
    let fault_at = (cell == (Some(k.kind), k.owner)).then(|| plan.fault(k.at, injection));
    assert_eq!(
        (Some(k.kind), k.owner, Some(fault)),
        (cell.0, cell.1, fault_at),
        "{fault:?} {:?}: seed {} at {} writes another cell; pin {} again",
        k.kind,
        k.seed,
        k.at,
        k.ticket
    );
    let first = Point {
        at: k.at,
        injection,
    };
    let outcome = match k.then {
        Some((then, kind)) => {
            assert_eq!(
                (Some(kind), true),
                (plan.kind(then.at), plan.takes(then.at, then.injection)),
                "{fault:?} {:?}: seed {} second fault at {} hits another kind or cannot take; pin {} \
                 again",
                k.kind,
                k.seed,
                then.at,
                k.ticket
            );
            case::run_pair(&plan, first, then)
        }
        None => case::run(&plan, first),
    };
    let shown: BTreeSet<(Consumer, &str)> = outcome
        .iter()
        .flat_map(|o| &o.verdicts.violations)
        .map(|v| (v.consumer, v.what.as_str()))
        .collect();
    if k.then.is_some() {
        let pinned: BTreeSet<(Consumer, &str)> = KNOWN
            .iter()
            .filter(|p| (p.fault, p.seed, p.at, p.then) == (fault, k.seed, k.at, k.then))
            .map(|p| (p.consumer, p.what))
            .collect();
        assert_eq!(
            pinned, shown,
            "{fault:?} {:?}: pair seed {} at {} then {:?} shows other violations than its entries \
             of {}",
            k.kind, k.seed, k.at, k.then, k.ticket
        );
    }
    assert!(
        shown.contains(&(k.consumer, k.what)),
        "{fault:?} {:?} {:?}: seed {} at {} no longer shows {:?} of {}; drop the expectation",
        k.kind,
        k.consumer,
        k.seed,
        k.at,
        k.what,
        k.ticket
    );
}

/// What a search of one fault found.
#[derive(Default)]
struct Searched {
    kinds: Vec<Kind>,
    cases: BTreeMap<Kind, usize>,
    endings: BTreeMap<judge::Ending, usize>,
    /// The cases that reached each cell.
    reached: BTreeMap<(Kind, Consumer), usize>,
    /// The rows of the stated table the cases asked, with the cases that asked each.
    rows: BTreeMap<Row, usize>,
    /// The cases of each kind run on a write-out picked for a row still to ask, apart from
    /// `cases`.
    steered: BTreeMap<Kind, usize>,
    /// The write-outs picked for each holder of a row still to ask.
    steer_tries: BTreeMap<Held, usize>,
    /// The cases of each kind whose consumers' open failed.
    failed_opens: BTreeMap<Kind, usize>,
    found: Vec<Found>,
    /// The cases a vacuum on a second thread ran during a write of.
    overlapped: usize,
    /// The cases whose judge compared where the plan placed a page with the mapping's walk.
    walked: usize,
    /// The cases whose judge compared whether the commit log settled a status page.
    settled: usize,
    /// The cases whose planned read failures struck again after a restart.
    failed_after_restart: usize,
    /// The cases a migration of which no open settled.
    unsettled: usize,
    /// The cases of each kind that left their page blank, and of those the cases a read of the
    /// page through its structure met.
    blank: BTreeMap<Kind, (usize, usize)>,
    /// For a tear, the write-outs of each kind in the sequences searched, and those a tear splits.
    tearable: BTreeMap<Kind, (usize, usize)>,
}

impl Searched {
    /// Record what the case of `kind` at write-out `at` of `plan`, of sequence `seed`, reached and
    /// found, ending in `outcome`.
    fn tally(
        &mut self,
        kind: Kind,
        plan: &case::Plan,
        seed: u64,
        at: usize,
        outcome: case::Outcome,
    ) {
        *self.endings.entry(outcome.verdicts.ending).or_default() += 1;
        if !outcome.opened {
            *self.failed_opens.entry(kind).or_default() += 1;
        }
        if outcome.overlaps > 0 {
            self.overlapped += 1;
        }
        self.walked += usize::from(outcome.verdicts.walked);
        self.settled += usize::from(outcome.verdicts.settled);
        if outcome.failed_after_restart {
            self.failed_after_restart += 1;
        }
        self.unsettled += usize::from(outcome.unsettled);
        if outcome.blank {
            let through = [
                Consumer::Catalog,
                Consumer::Read,
                Consumer::Verify,
                Consumer::Dump,
            ];
            let met = through.iter().any(|c| outcome.verdicts.met.contains(c));
            let n = self.blank.entry(kind).or_default();
            *n = (n.0 + 1, n.1 + usize::from(met));
        }
        for c in &outcome.verdicts.reached {
            *self.reached.entry((kind, *c)).or_default() += 1;
        }
        for row in &outcome.verdicts.rows {
            *self.rows.entry(*row).or_default() += 1;
        }
        for violation in outcome.verdicts.violations {
            self.found.push(Found {
                kind,
                owner: plan.owner(at),
                violation,
                seed,
                at,
                ops: plan.ops.clone(),
                failed: outcome.failed.clone(),
            });
        }
    }

    /// Tally every outcome of kind `k` of `q` run and not yet tallied, raising the panic of a case
    /// that panicked.
    fn drain(&mut self, q: &mut Sequence, k: usize) {
        let (kind, ats) = &q.lists[k];
        let first = q.asked[k] - q.got[k].len();
        for (n, outcome) in q.got[k].drain(..).enumerate() {
            if let Some(outcome) = outcome.unwrap_or_else(|p| p.raise()) {
                *self.cases.entry(*kind).or_default() += 1;
                self.tally(*kind, &q.plan, q.plan.seed, ats[first + n], outcome);
            }
        }
    }
}

/// A sequence of a search: its plan, the write-outs of each kind to fault, the outcomes of those
/// run ahead of the tally, and how many of each kind's were run.
struct Sequence {
    plan: Arc<case::Plan>,
    lists: Vec<(Kind, Vec<usize>)>,
    got: Vec<VecDeque<pool::Ran<Option<case::Outcome>>>>,
    asked: Vec<usize>,
}

/// Whether the search has run enough cases of a kind.
type Done<'a> = &'a dyn Fn(Kind, &Searched) -> bool;

/// The sequences of a search planned ahead of its tally, the first the one it tallies.
struct Window<'a> {
    seeds: pool::Seeds<'a>,
    planned: VecDeque<Sequence>,
    /// The panic of the plan of the seed after the last planned, which plans no further seed.
    failed: Option<pool::Panicked>,
    fault: Fault,
    kinds: Vec<Kind>,
    per_kind: usize,
}

impl Window<'_> {
    /// Returns the first sequence planned. Raises the panic of its plan when planning it panicked.
    fn first(&mut self) -> &mut Sequence {
        if self.planned.is_empty()
            && let Some(panicked) = self.failed.take()
        {
            panicked.raise()
        }
        self.planned.front_mut().expect("the seed is planned")
    }

    /// Run `extra` cases of the first sequence, and, ahead of the tally of `s` at kind `k` of the
    /// first sequence, cases of each kind not `done` up to the cases it lacks, then plan more
    /// seeds while few are planned. Returns the outcomes of `extra`.
    ///
    /// Precondition: when `extra` is empty and a sequence is planned, the first has its kind `k`
    /// still to run.
    fn step(&mut self, s: &Searched, k: usize, done: Done<'_>, extra: &[usize]) -> pool::Outcomes {
        let injection = self.fault.injection();
        let lacking = |j: usize| {
            let had = s.cases.get(&self.kinds[j]).copied().unwrap_or(0);
            let ahead: usize = self.planned.iter().map(|q| q.got[j].len()).sum();
            self.per_kind
                .saturating_sub(had)
                .max(1)
                .saturating_sub(ahead)
        };
        let mut budget: Vec<usize> = (0..self.kinds.len()).map(lacking).collect();
        let mut taken: Vec<(usize, usize, usize)> = Vec::new();
        let mut count = extra.len();
        for (n, q) in self.planned.iter().enumerate() {
            for (j, (kind, ats)) in q.lists.iter().enumerate().skip(if n == 0 { k } else { 0 }) {
                if count >= 4 * pool::WIDTH || done(*kind, s) {
                    continue;
                }
                let first = n == 0 && j == k && q.got[j].is_empty();
                let most = budget[j].max(usize::from(first));
                let end = (q.asked[j] + most).min(ats.len());
                let more = end - q.asked[j];
                budget[j] = budget[j].saturating_sub(more);
                count += more;
                taken.push((n, j, more));
            }
        }
        let mut cases: Vec<(&case::Plan, pool::Case)> = Vec::new();
        if let Some(q) = self.planned.front() {
            cases.extend(
                extra
                    .iter()
                    .map(|&at| (&*q.plan, (Point { at, injection }, None))),
            );
        }
        for &(n, j, more) in &taken {
            let q = &self.planned[n];
            let ats = &q.lists[j].1[q.asked[j]..q.asked[j] + more];
            cases.extend(
                ats.iter()
                    .map(|&at| (&*q.plan, (Point { at, injection }, None))),
            );
        }
        let held = if self.failed.is_some() {
            usize::MAX
        } else {
            self.planned.len()
        };
        let (plans, outcomes) = self.seeds.run(held, &cases);
        let mut outcomes = outcomes.into_iter();
        let extra: Vec<_> = outcomes.by_ref().take(extra.len()).collect();
        for (n, j, more) in taken {
            let q = &mut self.planned[n];
            q.got[j].extend(outcomes.by_ref().take(more));
            q.asked[j] += more;
        }
        for plan in plans {
            match plan {
                _ if self.failed.is_some() => {}
                Ok(plan) => {
                    let sequence = self.sequence(plan);
                    self.planned.push_back(sequence);
                }
                Err(panicked) => self.failed = Some(panicked),
            }
        }
        extra
    }

    /// Returns the sequence of `plan`: for each kind, its write-outs a fault hits, spread.
    fn sequence(&self, plan: Arc<case::Plan>) -> Sequence {
        let injection = self.fault.injection();
        let lists: Vec<(Kind, Vec<usize>)> = self
            .kinds
            .iter()
            .map(|&kind| {
                let candidates: Vec<usize> = (0..plan.writes.len())
                    .filter(|&at| {
                        plan.kind(at) == Some(kind)
                            && plan.fault(at, injection) == self.fault
                            && plan.takes(at, injection)
                    })
                    .collect();
                (kind, spread(&candidates, self.per_kind * 3 + 2))
            })
            .collect();
        Sequence {
            got: lists.iter().map(|_| VecDeque::new()).collect(),
            asked: vec![0; lists.len()],
            lists,
            plan,
        }
    }
}

/// Returns, for each holder of the rows `s` has still to ask and has picked fewer than `most`
/// write-outs for, a write-out of `plan` a fault of `fault` hits on a page of that holder, with the
/// holder and the page's kind: the first of the next of its pages at each pick, as only some pages
/// may ask the row. A page unreadable once leaves the consumers' open a
/// record only when it is one of `scraps`, so while that row is due a relation's page is one.
fn steer(fault: Fault, plan: &case::Plan, s: &Searched, most: usize) -> Vec<(Held, Kind, usize)> {
    let rows = rows_due(fault, s);
    let recorded = fault == Fault::UnreadableOnce
        && rows.contains(&(Class::Unread, Held::Relation, Phase::Opening));
    let due: BTreeSet<Held> = rows
        .iter()
        .map(|r| r.1)
        .filter(|h| s.steer_tries.get(h).copied().unwrap_or(0) < most)
        .collect();
    let mut out: BTreeMap<Held, Vec<(Pid, Kind, usize)>> = BTreeMap::new();
    for (at, w) in plan.writes.iter().enumerate() {
        let Some(kind) = plan.kind(at).filter(|k| s.kinds.contains(k)) else {
            continue;
        };
        let held = plan.placed(w.pid, usize::MAX).unwrap_or(world::FREE).0.0;
        if recorded && held == Held::Relation && plan.owner(at) != Some(world::Rel::Scraps) {
            continue;
        }
        let injection = fault.injection();
        if due.contains(&held) && plan.fault(at, injection) == fault && plan.takes(at, injection) {
            let pages = out.entry(held).or_default();
            if pages.iter().all(|(pid, ..)| *pid != w.pid) {
                pages.push((w.pid, kind, at));
            }
        }
    }
    (out.into_iter())
        .map(|(held, pages)| {
            let tries = s.steer_tries.get(&held).copied().unwrap_or(0);
            let (_, kind, at) = pages[tries % pages.len()];
            (held, kind, at)
        })
        .collect()
}

/// Returns the cases of `fault` the tier asks, with a vacuum beside each write when
/// `concurrent`.
fn search(fault: Fault, kinds: Vec<Kind>, tier: &Tier, concurrent: bool) -> Searched {
    let mut s = Searched {
        kinds: kinds.clone(),
        ..Searched::default()
    };
    let done = |kind: Kind, s: &Searched| {
        let counted = s.cases.get(&kind).copied().unwrap_or(0);
        let open = at_open_rule(fault, kind).is_some();
        counted >= tier.per_kind
            && CONSUMERS.iter().all(|c| {
                s.reached.get(&(kind, *c)).copied().unwrap_or(0) >= tier.per_cell
                    || (open && *c != Consumer::Settle)
                    || unreached(fault, kind, *c).is_some()
            })
            && (!concurrent || s.overlapped >= tier.per_kind)
            && s.walked >= tier.per_cell
    };
    let steered = generate::STEERED..generate::STEERED + tier.sequences;
    let evicting = generate::EVICTING.filter(|_| tier.every_row && !concurrent);
    let seeds: Vec<u64> = (evicting.chain(1..=tier.sequences))
        .chain(steered)
        .collect();
    let mut w = Window {
        seeds: pool::Seeds::new(&seeds, concurrent),
        planned: VecDeque::new(),
        failed: None,
        fault,
        kinds: kinds.clone(),
        per_kind: tier.per_kind,
    };
    for &seed in &seeds {
        let late = seed > tier.sequences;
        let walked = |k: &Kind| done(*k, &s) || (!tier.every_row && never_reached(fault, *k));
        if kinds.iter().all(walked) && (late || !tier.every_row || rows_due(fault, &s).is_empty()) {
            break;
        }
        if w.planned.is_empty() {
            w.step(&s, 0, &done, &[]);
        }
        if fault == Fault::Torn {
            let plan = &w.first().plan;
            for at in 0..plan.writes.len() {
                if let Some(kind) = plan.kind(at) {
                    let n = s.tearable.entry(kind).or_default();
                    n.0 += 1;
                    n.1 += usize::from(plan.tear(at).is_some());
                }
            }
        }
        let mut k = 0;
        loop {
            let q = w.first();
            while k < q.lists.len() {
                if q.got[k].is_empty() {
                    let (kind, ats) = &q.lists[k];
                    if q.asked[k] == ats.len() || done(*kind, &s) {
                        k += 1;
                        continue;
                    }
                    break;
                }
                s.drain(q, k);
            }
            if k == q.lists.len() {
                break;
            }
            w.step(&s, k, &done, &[]);
        }
        if !concurrent && !late && tier.steers > 0 {
            let q = w.first();
            let steered = steer(fault, &q.plan, &s, tier.steers);
            let ats: Vec<usize> = steered.iter().map(|(_, _, at)| *at).collect();
            let k = kinds.len();
            let outcomes = w.step(&s, k, &done, &ats);
            let q = w.first();
            for ((held, kind, at), outcome) in steered.into_iter().zip(outcomes) {
                *s.steer_tries.entry(held).or_default() += 1;
                if let Some(outcome) = outcome.unwrap_or_else(|p| p.raise()) {
                    *s.steered.entry(kind).or_default() += 1;
                    s.tally(kind, &q.plan, q.plan.seed, at, outcome);
                }
            }
        }
        w.planned.pop_front();
    }
    for q in &mut w.planned {
        for k in 0..q.lists.len() {
            s.drain(q, k);
        }
    }
    s
}

/// A violation's text, its consumer, and the kind and owner of the page its fault hit.
type Shape = (Kind, Option<world::Rel>, Consumer, String);

/// Returns what `s` found, failing on any kind with fewer than `per_kind` cases, any cell its
/// consumer never reached, any cell that ends at the open by its rule but had a case whose open
/// did not fail, or any violation no known failure names.
fn report(fault: Fault, s: &Searched, tier: &Tier) -> String {
    let per_kind = tier.per_kind;
    let mut shapes: BTreeMap<Shape, (usize, &Found)> = BTreeMap::new();
    for f in &s.found {
        let key = (
            f.kind,
            f.owner,
            f.violation.consumer,
            f.violation.what.clone(),
        );
        let entry = shapes.entry(key).or_insert((0, f));
        entry.0 += 1;
        if f.ops.len() < entry.1.ops.len() {
            entry.1 = f;
        }
    }
    let mut text = format!(
        "{fault:?}: cases {:?}, reached {:?}, walks compared {}, settles compared {}, steered {:?}, \
         endings {:?}, failed opens {:?}, stated rows asked {} of {}, blank and met {:?}, \
         migrations no open settled {}\n",
        s.cases,
        s.reached,
        s.walked,
        s.settled,
        s.steered,
        s.endings,
        s.failed_opens,
        s.rows.len(),
        rows_of(fault).count(),
        s.blank,
        s.unsettled
    );
    text += &format!("{fault:?} asked {:?}\n", s.rows);
    for row in rows_of(fault) {
        if let Some(u) = unasked(fault, row) {
            text += &format!("{fault:?} unasked {row:?}: {u}\n");
        }
    }
    for ((kind, owner, consumer, what), (n, f)) in &shapes {
        let ticket =
            known(false, fault, *kind, *owner, *consumer, what).map_or("unknown", |k| k.ticket);
        text += &format!(
            "{fault:?} {kind:?} {consumer:?}: {what} x{n} [{ticket}]; owner {:?}; seed {} at {}: \
             {:?}; {}; failed {:?}\n",
            f.owner, f.seed, f.at, f.ops, f.violation.detail, f.failed
        );
    }
    let short: Vec<(Kind, usize)> = s
        .kinds
        .iter()
        .filter(|k| !never_reached(fault, **k))
        .map(|k| (*k, s.cases.get(k).copied().unwrap_or(0)))
        .filter(|(_, n)| *n < per_kind)
        .collect();
    assert_eq!(
        Vec::<(Kind, usize)>::new(),
        short,
        "{fault:?}: kinds with fewer than {per_kind} cases\n{text}"
    );
    let cells = || s.kinds.iter().flat_map(|k| CONSUMERS.map(|c| (*k, c)));
    let reached = |cell: &(Kind, Consumer)| s.reached.get(cell).copied().unwrap_or(0);
    let missed: Vec<((Kind, Consumer), usize)> = cells()
        .filter(|(k, c)| at_open_rule(fault, *k).is_none() || *c == Consumer::Settle)
        .filter(|(k, c)| unreached(fault, *k, *c).is_none())
        .map(|cell| (cell, reached(&cell)))
        .filter(|(_, n)| *n < tier.per_cell)
        .collect();
    assert_eq!(
        Vec::<((Kind, Consumer), usize)>::new(),
        missed,
        "{fault:?}: cells fewer than {} cases reached\n{text}",
        tier.per_cell
    );
    let came: Vec<(Kind, Consumer)> = cells()
        .filter(|cell| unreached(fault, cell.0, cell.1).is_some() && reached(cell) > 0)
        .collect();
    assert_eq!(
        Vec::<(Kind, Consumer)>::new(),
        came,
        "{fault:?}: cells listed as never reached were reached; drop their entries\n{text}"
    );
    for k in s
        .kinds
        .iter()
        .filter(|k| at_open_rule(fault, **k).is_some())
    {
        let cases = s.cases.get(k).copied().unwrap_or(0) + s.steered.get(k).copied().unwrap_or(0);
        let past: Vec<_> = CONSUMERS
            .iter()
            .filter(|c| **c != Consumer::Settle && reached(&(*k, **c)) > 0)
            .collect();
        assert_eq!(
            (cases, Vec::<&Consumer>::new()),
            (s.failed_opens.get(k).copied().unwrap_or(0), past),
            "{fault:?} {k:?}: a case got past the open {}\n{text}",
            at_open_rule(fault, *k).unwrap_or_default()
        );
    }
    assert!(
        s.walked >= tier.per_cell,
        "{fault:?}: {} cases compared the plan's placing with the mapping's walk, fewer than {}\n\
         {text}",
        s.walked,
        tier.per_cell
    );
    assert_rows_asked(fault, s, tier.every_row, &text);
    let unknown: Vec<_> = shapes
        .keys()
        .filter(|(kind, owner, consumer, what)| {
            known(false, fault, *kind, *owner, *consumer, what).is_none()
        })
        .collect();
    assert_eq!(
        Vec::<&Shape>::new(),
        unknown,
        "{fault:?}: violations\n{text}"
    );
    text
}

/// Returns the known failure whose cell and shape match exactly, of a case with a vacuum beside
/// each write when `vacuum`.
fn known(
    vacuum: bool,
    fault: Fault,
    kind: Kind,
    owner: Option<world::Rel>,
    consumer: Consumer,
    what: &str,
) -> Option<&'static Known> {
    KNOWN.iter().find(|k| {
        k.then.is_none()
            && k.vacuum == vacuum
            && k.fault == fault
            && k.kind == kind
            && k.owner == owner
            && k.consumer == consumer
            && k.what == what
    })
}

/// A case the default profile runs: its fault, the kind of the page its write-out writes, its
/// seed and write-out, and the rows of the stated table it asks.
type Pinned = (Fault, Kind, u64, usize, &'static [Row]);

/// The cases the default profile runs: a lost write of each structure whose damage is refused and
/// marked, a settled status page, a flipped byte, an LSN map page stale at the open, which leaves
/// it unproven, an LSN map page unreadable at the open, a lost write past a recycle and past
/// the map's entry of its page, and a status page's lost write past a recycle a call meets.
#[rustfmt::skip]
const PINNED: &[Pinned] = {
    use Class::{Damaged, Settled, Unarmed, Unread};
    use Fault::{Flipped, LostCurrent, Recycled, UnreadableLasting};
    use Held::{Bitmap, CatalogRoot, CommitLog, CommitTimes, Counters, LsnMap, MarksPage, Relation};
    use Phase::{Opening, Running};
    &[
        (LostCurrent, Kind::Heap, 5, 931, &[(Damaged, Relation, Opening)]),
        (LostCurrent, Kind::Index, 5, 900, &[(Damaged, Relation, Opening)]),
        (LostCurrent, Kind::Engine, 5, 876, &[(Damaged, CatalogRoot, Opening)]),
        (LostCurrent, Kind::Engine, 5, 894, &[(Damaged, Counters, Opening)]),
        (LostCurrent, Kind::Engine, 5, 878, &[(Damaged, CommitTimes, Opening)]),
        (LostCurrent, Kind::CommitLog, 1001, 931, &[(Damaged, CommitLog, Opening)]),
        (LostCurrent, Kind::CommitLog, 5, 946, &[(Settled, CommitLog, Opening)]),
        (LostCurrent, Kind::LsnMap, 5, 953, &[(Damaged, LsnMap, Opening), (Unarmed, LsnMap, Opening)]),
        (LostCurrent, Kind::Bitmap, 5, 932, &[(Damaged, Bitmap, Opening)]),
        (LostCurrent, Kind::Marks, 5, 938, &[(Damaged, MarksPage, Opening)]),
        (LostCurrent, Kind::Heap, 1001, 932, &[(Damaged, Relation, Running)]),
        (Recycled, Kind::Heap, 1001, 907, &[(Damaged, Relation, Running)]),
        (Recycled, Kind::CommitLog, 2, 880, &[(Damaged, CommitLog, Running)]),
        (Flipped, Kind::Heap, 1001, 906, &[(Damaged, Relation, Opening)]),
        (Flipped, Kind::CommitLog, 5, 880, &[(Damaged, CommitLog, Opening)]),
        (UnreadableLasting, Kind::LsnMap, 5, 953, &[(Unread, LsnMap, Opening)]),
    ]
};

/// Returns why the case of `plan` with the fault of `pin` at write-out `at` fails `pin`, `None`
/// when it hits the pin's cell, asks its row, shows no violation and every consumer but the
/// catalog meets its page, the open only for a page the open finds and a read only for a page
/// that is neither settled nor an index page's. Verify names a settled page
/// `Settled` and a flipped one `Checksum`, and nothing else of it.
/// Returns whether a dump meets a fault of `row` on a page of `kind`: it reads the rows of each
/// heap and checks the commit log and the catalog, where a settled status page is no finding.
fn dumped(kind: Kind, row: Row) -> bool {
    match (row.0, kind) {
        (Class::Settled | Class::Unarmed, _)
        | (
            _,
            Kind::Index
            | Kind::LsnMap
            | Kind::Bitmap
            | Kind::Marks
            | Kind::DamageList
            | Kind::Lives,
        ) => false,
        (_, Kind::Engine) => row.1 != Held::CommitTimes,
        (_, Kind::Heap | Kind::Directory | Kind::VisibilityMap | Kind::Large | Kind::CommitLog) => {
            true
        }
    }
}

fn pin_fails(plan: &case::Plan, &(fault, kind, _, _, rows): &Pinned, at: usize) -> Option<String> {
    if at >= plan.writes.len() {
        return Some(format!(
            "is past its plan's {} write-outs",
            plan.writes.len()
        ));
    }
    let injection = fault.injection();
    let cell = (plan.kind(at), plan.fault(at, injection));
    if cell != (Some(kind), fault) {
        return Some(format!("writes another cell: {cell:?}"));
    }
    let Some(o) = case::run(plan, Point { at, injection }) else {
        return Some("the fault does not take".into());
    };
    let v = &o.verdicts;
    rows.iter().find_map(|&row| {
        let unmet: Vec<Consumer> = CONSUMERS
            .into_iter()
            .filter(|c| *c != Consumer::Catalog)
            .filter(|c| *c != Consumer::Settle || row.2 == Phase::Opening)
            .filter(|c| *c != Consumer::Read || (row.0 != Class::Settled && kind != Kind::Index))
            .filter(|c| *c != Consumer::Dump || dumped(kind, row))
            .filter(|c| !v.met.contains(c))
            .collect();
        let named = match row.0 {
            Class::Settled => "settled from the log",
            Class::Damaged if fault == Fault::Flipped => "fails its checksum",
            _ => "",
        };
        let misnamed = !named.is_empty() && !matches!(&v.named[..], [at] if at.contains(named));
        (!v.rows.contains(&row) || !unmet.is_empty() || misnamed || !v.violations.is_empty()).then(
            || {
                format!(
                    "asks {:?}, meets no {unmet:?}, verify names it {:?}, shows {:?}",
                    v.rows, v.named, v.violations
                )
            },
        )
    })
}

#[test]
fn a_pinned_case_of_each_row_asks_it_and_breaks_no_rule() {
    let seeds: Vec<u64> = PINNED
        .iter()
        .map(|p| p.2)
        .collect::<BTreeSet<u64>>()
        .into_iter()
        .collect();
    let plans: BTreeMap<u64, case::Plan> = seeds
        .iter()
        .copied()
        .zip(pool::map(
            &seeds,
            |s| format!("seed {s}"),
            |&s| plans::made(s, false),
        ))
        .collect();
    let failed: Vec<String> = pool::map(
        PINNED,
        |(fault, _, seed, at, _)| format!("{fault:?} seed {seed} at {at}"),
        |pin| {
            let (fault, kind, seed, at, rows) = *pin;
            let plan = &plans[&seed];
            let why = pin_fails(plan, pin, at)?;
            let nearest = (0..plan.writes.len())
                .filter(|x| plan.kind(*x) == Some(kind))
                .find(|x| pin_fails(plan, pin, *x).is_none());
            Some(format!(
                "{fault:?} {kind:?} {rows:?}: seed {seed} at {at} {why}; nearest write-out that \
                 holds {nearest:?}"
            ))
        },
    )
    .into_iter()
    .flatten()
    .collect();
    assert_eq!(Vec::<String>::new(), failed);
}

#[test]
fn a_lost_write_of_an_earlier_incarnation_judges_nothing_of_the_next() {
    eprintln!("{}", shard(Fault::LostEarlier));
    reruns(Fault::LostEarlier);
}

#[test]
fn a_lost_write_of_a_live_page_is_reported_and_marked() {
    eprintln!("{}", shard(Fault::LostCurrent));
    reruns(Fault::LostCurrent);
}

#[test]
fn a_lost_write_whose_log_is_recycled_is_still_reported() {
    eprintln!("{}", shard(Fault::Recycled));
    reruns(Fault::Recycled);
}

#[test]
fn a_torn_write_is_restored_from_its_image() {
    eprintln!("{}", shard(Fault::Torn));
    reruns(Fault::Torn);
}

#[test]
fn a_page_unreadable_once_is_a_storage_failure_then_intact() {
    adtb_heap_cap::raise_cap(4 << 30);
    eprintln!("{}", shard(Fault::UnreadableOnce));
    reruns(Fault::UnreadableOnce);
}

#[test]
fn a_page_unreadable_for_good_is_a_storage_failure_that_marks_nothing() {
    adtb_heap_cap::raise_cap(4 << 30);
    eprintln!("{}", shard(Fault::UnreadableLasting));
    reruns(Fault::UnreadableLasting);
}

#[test]
fn a_flipped_byte_of_a_page_is_refused_and_marked() {
    eprintln!("{}", shard(Fault::Flipped));
    reruns(Fault::Flipped);
}

/// Returns the sequences and cases of each kind a concurrent or paired tier runs: a few under
/// the per-change tier, more under `deep`.
fn wide() -> (u64, usize) {
    if every_case() { (6, 2) } else { (2, 1) }
}

/// Search each of the faults `of` picks with a vacuum beside each write but those of the list of
/// lives, which no vacuum reads or writes, and fail on a fault with
/// fewer cases a vacuum overlapped than the tier asks, or a violation no known failure names.
/// Returns what the searches found.
fn vacuum(of: impl Fn(Fault) -> bool) -> String {
    let (sequences, per_kind) = wide();
    let tier = Tier {
        sequences: sequences * 4,
        per_kind,
        per_cell: 1,
        steers: per_kind,
        every_row: every_case(),
    };
    let mut unknown = Vec::new();
    let mut came_rows = Vec::new();
    let mut overlapped = BTreeMap::new();
    let mut text = String::new();
    for fault in FAULTS.into_iter().filter(|f| of(*f)) {
        let mut kinds = kinds(fault);
        kinds.retain(|k| *k != Kind::Lives);
        let s = search(fault, kinds, &tier, true);
        overlapped.insert(fault, s.overlapped);
        text += &format!(
            "concurrent {fault:?}: cases {:?}, {} with a vacuum during a write\n",
            s.cases, s.overlapped
        );
        text += &format!("concurrent {fault:?} rows asked: {:?}\n", s.rows);
        let came: Vec<Row> = rows_of(fault)
            .filter(|r| unasked(fault, *r).is_some())
            .filter(|r| s.rows.contains_key(r))
            .collect();
        came_rows.extend(came.into_iter().map(|r| (fault, r)));
        for f in &s.found {
            let v = &f.violation;
            text += &format!(
                "concurrent {fault:?} {:?} {:?}: {}; seed {} at {}: {:?}; {}\n",
                f.kind, v.consumer, v.what, f.seed, f.at, f.ops, v.detail
            );
            if known(true, fault, f.kind, f.owner, v.consumer, &v.what).is_none() {
                unknown.push((fault, f.kind, v.consumer, v.what.clone(), f.seed, f.at));
            }
        }
    }
    let short: Vec<_> = overlapped.iter().filter(|(_, n)| **n < per_kind).collect();
    assert_eq!(
        Vec::<(&Fault, &usize)>::new(),
        short,
        "faults with fewer than {per_kind} cases a vacuum overlapped\n{text}"
    );
    assert_eq!(
        Vec::<(Fault, Kind, Consumer, String, u64, usize)>::new(),
        unknown,
        "{text}"
    );
    assert_eq!(
        Vec::<(Fault, Row)>::new(),
        came_rows,
        "rows no case can ask were asked; drop their entries\n{text}"
    );
    text
}

fn is_unreadable(fault: Fault) -> bool {
    matches!(fault, Fault::UnreadableOnce | Fault::UnreadableLasting)
}

#[test]
fn a_vacuum_beside_each_write_loses_no_row_and_hides_no_lost_write() {
    eprintln!("{}", vacuum(judge::is_lost));
}

#[test]
fn a_vacuum_beside_each_write_loses_no_row_and_hides_no_unreadable_page() {
    eprintln!("{}", vacuum(is_unreadable));
}

#[test]
fn a_vacuum_beside_each_write_loses_no_row_and_hides_no_other_damage() {
    eprintln!("{}", vacuum(|f| !judge::is_lost(f) && !is_unreadable(f)));
}

/// The second fault of a pair, as the pairs tier counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Second {
    /// A lost write whose log no recycle passes.
    Lost,
    /// A lost write the sequence recycles the log past.
    Recycled,
    Torn,
    UnreadableOnce,
    UnreadableLasting,
    /// A write to the log lost.
    LogLost,
    /// A block of the log unreadable at the first read after its write.
    LogUnreadable,
    /// The damage list's page unreadable for good.
    ListUnreadable,
    /// The marks page unreadable at the first read after its write-out.
    MarksUnreadable,
    /// A crash at a point of a checkpoint's fold.
    Fold(Fold),
}

/// Returns the points of `second` a pair with a lost write at write-out `first` of `plan` takes:
/// each at a later write-out of another write than `first`'s, and for an unreadable block of the
/// log, one the run with no fault reads after its write.
fn second_points(plan: &case::Plan, first: usize, second: Second) -> Vec<Point> {
    let writes = &plan.writes;
    let other = |at: usize| at > first && writes[at].op != writes[first].op;
    let page = |at: usize| match second {
        Second::Lost | Second::Recycled => {
            let recycled = plan.fault(at, Injection::Lost) == Fault::Recycled;
            (recycled == (second == Second::Recycled)).then_some(Injection::Lost)
        }
        Second::Torn => plan.takes(at, Injection::Torn).then_some(Injection::Torn),
        Second::UnreadableOnce => Some(Injection::Unreadable { lasting: false }),
        Second::UnreadableLasting => Some(Injection::Unreadable { lasting: true }),
        Second::ListUnreadable => (plan.kind(at) == Some(Kind::DamageList))
            .then_some(Injection::Unreadable { lasting: true }),
        Second::MarksUnreadable => {
            (plan.kind(at) == Some(Kind::Marks)).then_some(Injection::Unreadable { lasting: false })
        }
        Second::LogLost | Second::LogUnreadable | Second::Fold(_) => None,
    };
    let log = |write: usize, folds: bool| match second {
        Second::LogLost => Some(Injection::LogLost { write }),
        Second::LogUnreadable => plan.log[write]
            .read_later
            .then_some(Injection::LogUnreadable { write }),
        Second::Fold(point) => folds.then_some(Injection::Crash { point, write }),
        _ => None,
    };
    let pages = (0..writes.len())
        .filter(|at| other(*at) && plan.kind(*at).is_some())
        .filter_map(|at| {
            Some(Point {
                at,
                injection: page(at)?,
            })
        });
    let logged = plan.log.iter().enumerate().filter_map(|(write, w)| {
        let injection = log(write, w.folds)?;
        let at = match injection {
            Injection::Crash {
                point: Fold::List, ..
            } => (w.after..writes.len()).find(|at| Some(writes[*at].pid) == plan.list)?,
            _ => w.after.checked_sub(1)?,
        };
        other(at).then_some(Point { at, injection })
    });
    pages.chain(logged).collect()
}

/// Returns the pairs of `plan` the tier asks of each of `seconds`, in order: a lost write at up to
/// `per` times three write-outs that have a second point, each with up to `per` times two of its
/// second points.
fn pair_cases(plan: &case::Plan, seconds: &[Second], per: usize) -> Vec<(Second, Point, Point)> {
    let writes = plan.writes.len();
    let mut out = Vec::new();
    for &second in seconds {
        let lost: Vec<usize> = (0..writes)
            .filter(|at| plan.kind(*at).is_some())
            .filter(|first| !second_points(plan, *first, second).is_empty())
            .collect();
        for first in spread(&lost, per * 3) {
            let points = second_points(plan, first, second);
            let ats: Vec<usize> = (0..points.len()).collect();
            let one = Point {
                at: first,
                injection: Injection::Lost,
            };
            out.extend(
                spread(&ats, per * 2)
                    .into_iter()
                    .map(|i| (second, one, points[i])),
            );
        }
    }
    out
}

/// Returns the least number of cases of each second fault that reached it: one under the
/// per-change tier, two under `deep`.
fn pairs_floor() -> usize {
    if every_case() { 2 } else { 1 }
}

/// The cases of one second fault: those judged, those whose consumers ran their open, those
/// whose consumers' open succeeded, and those whose planned read failure fired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ran {
    judged: usize,
    consumed: usize,
    opened: usize,
    fired: usize,
    unsettled: usize,
}

/// Run the pairs of a lost write with each of `seconds` the tier asks, over up to four times the
/// tier's sequences for a second fault still under its floor, judge each on the verdicts and on
/// its file's evidence, and fail on a second fault with fewer cases that reached it than the
/// floor, or a violation no known failure names. Returns what the pairs found.
fn pairs(seconds: &[Second]) -> String {
    let (sequences, per) = wide();
    let mut ran: BTreeMap<Second, Ran> = seconds.iter().map(|s| (*s, Ran::default())).collect();
    let mut found = Vec::new();
    let (mut recorded, mut marked) = (0, 0);
    let floor = pairs_floor();
    let short =
        |ran: &BTreeMap<Second, Ran>, second: Second| reached(second, &ran[&second]) < floor;
    let mut past: BTreeMap<Second, Vec<u64>> = BTreeMap::new();
    let seeds: Vec<u64> = (1..=sequences * 4).collect();
    let mut ahead = pool::Seeds::new(&seeds, false);
    let mut planned: VecDeque<pool::Ran<Arc<case::Plan>>> = VecDeque::new();
    for &seed in &seeds {
        let wanted: Vec<Second> = seconds
            .iter()
            .copied()
            .filter(|s| seed <= sequences || short(&ran, *s))
            .collect();
        if wanted.is_empty() {
            break;
        }
        if planned.is_empty() {
            planned.extend(ahead.run(0, &[]).0);
        }
        let plan = planned
            .pop_front()
            .expect("the seed is planned")
            .unwrap_or_else(|p| p.raise());
        let before: BTreeMap<Second, usize> =
            wanted.iter().map(|s| (*s, reached(*s, &ran[s]))).collect();
        let pairs = pair_cases(&plan, &wanted, per);
        let cases: Vec<(&case::Plan, pool::Case)> = pairs
            .iter()
            .map(|(_, one, two)| (&*plan, (*one, Some(*two))))
            .collect();
        let (more, outcomes) = ahead.run(planned.len(), &cases);
        planned.extend(more);
        for ((second, one, two), paired) in pairs.into_iter().zip(outcomes) {
            let Some(paired) = paired.unwrap_or_else(|p| p.raise()) else {
                continue;
            };
            let counts = ran.entry(second).or_default();
            counts.judged += 1;
            counts.consumed += usize::from(paired.consumed);
            counts.opened += usize::from(paired.opened);
            counts.fired += usize::from(paired.read_failed);
            counts.unsettled += usize::from(paired.unsettled);
            let (records, marks) = paired.verdicts.evidence;
            recorded += usize::from(records > 0);
            marked += usize::from(marks > 0);
            let cells: Vec<_> = [one, two]
                .into_iter()
                .filter(|p| p.injection.on_page())
                .map(|p| {
                    (
                        plan.fault(p.at, p.injection),
                        plan.kind(p.at).expect("a counted write-out has a kind"),
                        plan.owner(p.at),
                    )
                })
                .collect();
            let first = one.at;
            for v in paired.verdicts.violations {
                let pinned = KNOWN.iter().any(|k| {
                    k.seed == seed
                        && k.at == first
                        && k.then.is_some_and(|(t, _)| t == two)
                        && k.consumer == v.consumer
                        && k.what == v.what
                });
                let gated = pinned
                    || cells
                        .iter()
                        .any(|(f, k, o)| known(false, *f, *k, *o, v.consumer, &v.what).is_some());
                if !gated {
                    found.push((seed, first, two, v));
                }
            }
        }
        for second in wanted {
            if seed > sequences && reached(second, &ran[&second]) > before[&second] {
                past.entry(second).or_default().push(seed);
            }
        }
    }
    let mut text = format!(
        "pairs by second fault: {ran:?}; whose file held a damage record {recorded}, a durable \
         mark {marked}; reached in sequences past the tier's {past:?}\n"
    );
    for (seed, first, two, v) in &found {
        text += &format!(
            "pair lost at {first} then {two:?}, seed {seed}: {:?} {}; {}\n",
            v.consumer, v.what, v.detail
        );
    }
    let paired: Vec<&Known> = KNOWN
        .iter()
        .filter(|k| {
            k.then
                .is_some_and(|(t, _)| seconds.iter().any(|s| holds(*s, t)))
        })
        .collect();
    pool::map(&paired, |k| named(k), |k| rerun(k));
    let pinned: Vec<&PinnedPair> = PINNED_PAIRS
        .iter()
        .filter(|p| seconds.iter().any(|s| holds(*s, p.2)))
        .collect();
    pool::map(
        &pinned,
        |p| format!("pinned pair {p:?}"),
        |p| {
            assert_eq!(
                None,
                unpaired(&plans::plan(p.0, false), p),
                "{p:?}: pin it again by `nearest_pins`"
            );
        },
    );
    assert_reached("pairs whose file held a damage record", recorded, 1);
    assert_reached("pairs whose file held a durable mark", marked, 1);
    let under: Vec<_> = ran
        .iter()
        .filter(|(second, _)| short(&ran, **second))
        .collect();
    assert_eq!(
        Vec::<(&Second, &Ran)>::new(),
        under,
        "second faults with fewer than {floor} pairs that reached their fault\n{text}"
    );
    assert_eq!(
        Vec::<(u64, usize, Point, Violation)>::new(),
        found,
        "violations\n{text}"
    );
    text
}

/// A pair that breaks no rule: its seed, the write-out of its lost write and that page's kind, its
/// second fault with the kind of page that fault's write-out writes, and what its case shows.
type PinnedPair = (u64, (usize, Kind), Point, Kind, Shows);

/// What a pinned pair's case shows besides an open with no violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shows {
    /// Its planned read failure fired.
    ReadFailed,
    /// Its faulted run tore the rewrite of a status page the commit log settled.
    TornSettle,
    /// Its open succeeds with no planned read failure fired.
    Opened,
}

/// The pairs the search must still reach: a lost write of the settings heap beside a damage list
/// page unreadable for good, which opens for verify; a lost write of an engine page past a
/// recycle beside a damage list page unreadable for good, whose open meets the stale page and
/// opens; a lost write of a status page whose settle's rewrite the crash after the tear of an
/// engine page tears; and a lost write of a page of `docs` that the walk after a migration
/// meets, the migration failing on a page of its own the device fails to read once.
const PINNED_PAIRS: &[PinnedPair] = &[
    (
        2,
        (877, Kind::Engine),
        Point {
            at: 923,
            injection: Injection::Unreadable { lasting: true },
        },
        Kind::DamageList,
        Shows::ReadFailed,
    ),
    (
        2,
        (876, Kind::Engine),
        Point {
            at: 923,
            injection: Injection::Unreadable { lasting: true },
        },
        Kind::DamageList,
        Shows::Opened,
    ),
    (
        3,
        (993, Kind::CommitLog),
        Point {
            at: 1011,
            injection: Injection::Torn,
        },
        Kind::Engine,
        Shows::TornSettle,
    ),
    (
        42,
        (858, Kind::Engine),
        Point {
            at: 925,
            injection: Injection::Unreadable { lasting: false },
        },
        Kind::Directory,
        Shows::ReadFailed,
    ),
];

/// Returns what the case of a pair of `plan` shows when it is not what the pair pins: whether its
/// read failure fired, its settle tore and its open succeeded, with its violations, or `None` when a
/// write-out has another kind or a fault does not take.
fn unpaired(
    plan: &case::Plan,
    &(_, (at, kind), then, then_kind, shows): &PinnedPair,
) -> Option<String> {
    let first = Point {
        at,
        injection: Injection::Lost,
    };
    let takes = (plan.kind(at), plan.kind(then.at)) == (Some(kind), Some(then_kind))
        && plan.takes(then.at, then.injection);
    let case = takes
        .then(|| case::run_pair(plan, first, then))
        .flatten()
        .map(|o| {
            (
                o.read_failed,
                o.torn_settle,
                o.opened,
                o.verdicts.violations,
            )
        });
    let pinned = (
        shows == Shows::ReadFailed,
        shows == Shows::TornSettle,
        true,
        vec![],
    );
    (case != Some(pinned)).then(|| format!("{case:?}"))
}

/// Returns the cases of `second` that reached what it is for: those whose planned read failure
/// fired for an unreadable block of the log, list page or marks page, those whose consumers'
/// open succeeded for the rest.
fn reached(second: Second, r: &Ran) -> usize {
    match second {
        Second::LogUnreadable | Second::ListUnreadable | Second::MarksUnreadable => r.fired,
        _ => r.opened,
    }
}

/// Returns whether the point `p` is a second fault of kind `second`, by its injection alone.
fn holds(second: Second, p: Point) -> bool {
    match (second, p.injection) {
        (Second::Lost | Second::Recycled, Injection::Lost)
        | (Second::Torn, Injection::Torn)
        | (Second::LogLost, Injection::LogLost { .. })
        | (Second::LogUnreadable, Injection::LogUnreadable { .. }) => true,
        (Second::UnreadableOnce | Second::MarksUnreadable, Injection::Unreadable { lasting }) => {
            !lasting
        }
        (Second::UnreadableLasting | Second::ListUnreadable, Injection::Unreadable { lasting }) => {
            lasting
        }
        (Second::Fold(f), Injection::Crash { point, .. }) => f == point,
        _ => false,
    }
}

#[test]
fn two_faults_lose_no_acknowledged_row_and_hide_no_stale_page() {
    adtb_heap_cap::raise_cap(5 << 30);
    eprintln!(
        "{}",
        pairs(&[
            Second::Lost,
            Second::Recycled,
            Second::Torn,
            Second::UnreadableOnce,
            Second::UnreadableLasting,
        ])
    );
}

#[test]
fn a_lost_write_beside_an_unreadable_list_or_marks_page_keeps_every_record_and_mark() {
    eprintln!(
        "{}",
        pairs(&[Second::ListUnreadable, Second::MarksUnreadable])
    );
}

#[test]
fn a_lost_write_beside_a_log_gap_keeps_every_record_and_mark() {
    eprintln!("{}", pairs(&[Second::LogLost, Second::LogUnreadable]));
}

#[test]
fn a_lost_write_beside_a_crash_in_a_fold_keeps_every_record_and_mark() {
    eprintln!("{}", pairs(&FOLDS.map(Second::Fold)));
}

/// Returns why the case `k` pins no longer shows `k`, or `None` when it does.
fn unpinned(k: &Known) -> Option<String> {
    let plan = plans::plan(k.seed, k.vacuum);
    let writes = plan.writes.len();
    let then = k.then.map(|(t, _)| t);
    if k.at >= writes {
        return Some("names a write-out past the last".into());
    }
    if plan.kind(k.at) != Some(k.kind) {
        return Some(format!("writes another cell: kind {:?}", plan.kind(k.at)));
    }
    let cell = (plan.owner(k.at), plan.fault(k.at, k.fault.injection()));
    if cell != (k.owner, k.fault) {
        return Some(format!("writes another cell: {cell:?}"));
    }
    if let Some((t, kind)) = k.then
        && (t.at >= writes || plan.kind(t.at) != Some(kind) || !plan.takes(t.at, t.injection))
    {
        return Some("second fault hits another kind or cannot take".into());
    }
    (!shows(k, &plan, k.at, then)).then(|| "no longer shows".into())
}

/// Returns whether the case of `plan` faulted at `at`, and at `then` for a pair, shows `k`'s
/// cell and shape.
fn shows(k: &Known, plan: &case::Plan, at: usize, then: Option<Point>) -> bool {
    let injection = k.fault.injection();
    if plan.kind(at) != Some(k.kind)
        || (plan.owner(at), plan.fault(at, injection)) != (k.owner, k.fault)
    {
        return false;
    }
    let first = Point { at, injection };
    let outcome = match then {
        Some(t) => case::run_pair(plan, first, t),
        None => case::run(plan, first),
    };
    outcome.is_some_and(|o| {
        o.verdicts
            .violations
            .iter()
            .any(|v| v.consumer == k.consumer && v.what == k.what)
    })
}

/// Returns the nearest write-out to `k`'s pin, in its seed first, whose case shows `k`, with the
/// second fault's write-out for a pair.
fn nearest(k: &Known) -> Option<(u64, usize, Option<usize>)> {
    let steered = generate::STEERED..generate::STEERED + 60;
    for seed in std::iter::once(k.seed).chain(1..=60).chain(steered) {
        let plan = plans::plan(seed, k.vacuum);
        let writes = plan.writes.len();
        let mut ats: Vec<usize> = (0..writes)
            .filter(|&at| plan.kind(at) == Some(k.kind))
            .collect();
        ats.sort_by_key(|at| at.abs_diff(k.at));
        for &at in ats.iter().take(12) {
            let Some((t, kind)) = k.then else {
                if shows(k, &plan, at, None) {
                    return Some((seed, at, None));
                }
                continue;
            };
            let mut seconds: Vec<usize> = (0..writes)
                .filter(|&x| plan.kind(x) == Some(kind))
                .filter(|&x| t.injection.on_page() || x == t.at)
                .filter(|&x| plan.takes(x, t.injection))
                .collect();
            seconds.sort_by_key(|x| x.abs_diff(t.at));
            for &second in seconds.iter().take(6) {
                let then = Point {
                    at: second,
                    injection: t.injection,
                };
                if shows(k, &plan, at, Some(then)) {
                    return Some((seed, at, Some(second)));
                }
            }
        }
    }
    None
}

/// Returns the first pair whose case is what `p` pins, of the 40 thousand pairs of write-outs nearest
/// to `p` in its seed and in each of the 59 after it: `p` itself when it holds.
fn nearest_pair(&(seed, (at, kind), then, then_kind, shows): &PinnedPair) -> Option<PinnedPair> {
    (seed..seed + 60).find_map(|seed| {
        let plan = plans::plan(seed, false);
        let n = plan.writes.len();
        let mut near: Vec<_> = (0..n * n).collect();
        near.sort_by_key(|i| (i / n).abs_diff(at) + (i % n).abs_diff(then.at));
        near.into_iter()
            .take(40_000)
            .map(|i| {
                (
                    seed,
                    (i / n, kind),
                    Point { at: i % n, ..then },
                    then_kind,
                    shows,
                )
            })
            .find(|p| unpaired(&plan, p).is_none())
    })
}

/// Print each known failure its pin no longer shows, why, and the nearest write-out that shows
/// it, and each pinned pair that no longer holds with the nearest that does. Run it by hand under
/// the damage profile:
/// `cargo nextest run -p adtb-sim --test storage --profile damage --run-ignored only --no-capture -E 'test(nearest_pins)'`.
#[test]
#[ignore = "a search for new pins, run by hand after a change moves the write-outs"]
fn nearest_pins() {
    for (i, k) in KNOWN.iter().enumerate() {
        let Some(why) = unpinned(k) else {
            continue;
        };
        eprintln!(
            "nearest_pins: {i} {:?} {:?} {:?} {:?} {:?}: seed {} at {} then {:?}: {why}; nearest {:?}",
            k.fault,
            k.kind,
            k.owner,
            k.consumer,
            k.what,
            k.seed,
            k.at,
            k.then.map(|(t, _)| t.at),
            nearest(k)
        );
    }
    for p in PINNED_PAIRS {
        let near = nearest_pair(p);
        if near != Some(*p) {
            eprintln!("nearest_pins: pair {p:?}; nearest {near:?}");
        }
    }
}

//! The statistics of constructor relations, as `sys::ctor_stats` and `sys::field_stats` show
//! them and `explain` estimates from them.
//!
//! A constructor relation's statistics are gathered by a scan of its heap at a snapshot of its
//! own in a vacuum of its relation: the first after the database opens, and each once commits
//! since the last gather inserted and deleted more rows than a fifth of the rows it counted, any
//! row when it counted none. Its live rows are the rows the last gather counted plus those commits
//! since its snapshot inserted, less those they deleted. A gather needs the vacuum lock; a read of
//! the statistics, or `explain`, scans nothing.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adtb_lang::ids::{engine_ctor as k, engine_field as f, held_id};
use adtb_lang::schema::Schema;
use adtb_lang::types::{RelId, Ty};
use adtb_sys::lock::{Lock, ReadGuard, RwLock, WriteGuard};

use crate::catalog::{relation_name, saturated};
use crate::exec::ctors;
use crate::exec::{self, Estimates, F64, Frequent, Sketch, Val};
use crate::mvcc::{Hold, On, Scope};
use crate::plan::HeapId;
use crate::runtime::{Instant, Runtime};
use adtb_store::storage::Quarantine;

use super::vacuums::Changed;
use super::{Database, EngineRow, Error, Stop, VacuumHold};

/// What the database knows of one constructor relation's rows.
#[derive(Debug, Default)]
struct Kept {
    gathered: Option<Gathered>,
    /// The gathers so far.
    gathers: u64,
    /// How many of them the stored plans that read the heap were replanned after.
    replanned: u64,
    /// Inserted less deleted by commits after the snapshot of the last gather.
    net: i64,
    /// Inserted and deleted by those commits.
    changed: u64,
    /// The same counts since the snapshot of the gather that runs, while one runs.
    pending: Option<(i64, u64)>,
    serialization_failures: u64,
}

#[derive(Debug)]
struct Gathered {
    rows: u64,
    /// The pages its heap listed.
    pages: usize,
    /// A sketch of each field's values, by field name.
    fields: BTreeMap<String, Sketch>,
    /// The most frequent values of each field, by field name.
    values: BTreeMap<String, Frequent>,
    /// The wall clock time of its snapshot, in microseconds since the epoch.
    at: i64,
}

impl Kept {
    fn stale(&self) -> bool {
        match &self.gathered {
            None => true,
            Some(g) => self.changed > g.rows / 5,
        }
    }

    fn live(&self) -> u64 {
        let rows = self.gathered.as_ref().map_or(0, |g| g.rows);
        u64::try_from(
            i64::try_from(rows)
                .unwrap_or(i64::MAX)
                .saturating_add(self.net),
        )
        .unwrap_or(0)
    }
}

/// The statistics of a database's constructor relations.
pub(super) struct Stats {
    /// Held shared by each commit from before its commit point until its changes are counted,
    /// and exclusively while a gather takes its snapshot: a commit's changes count in the
    /// gather's scan or after its snapshot, never in both.
    gate: RwLock<()>,
    heaps: Lock<BTreeMap<HeapId, Kept>>,
    /// The wall clock time each relation's last vacuum since the open finished.
    vacuumed: Lock<BTreeMap<RelId, i64>>,
    /// When a gather was last pressed to let go of its snapshot, in nanoseconds of the clock.
    pressed: AtomicU64,
    queries: super::query_stats::Queries,
}

impl Default for Stats {
    fn default() -> Stats {
        Stats {
            gate: RwLock::ranked(crate::ranks::STATS_GATE, ()),
            heaps: Lock::default(),
            vacuumed: Lock::default(),
            pressed: AtomicU64::new(0),
            queries: super::query_stats::Queries::default(),
        }
    }
}

/// How long a gather that ends runs past the budget after it was pressed: longer than the poll of
/// what presses it.
const PRESSED: Duration = Duration::from_millis(50);

impl<R: Runtime> Database<R> {
    /// Press each gather of statistics that runs, for what waits for its snapshot.
    pub(crate) fn press_gathers(&self) {
        let now = self.rt.now().as_nanos();
        self.stats.pressed.store(now, Ordering::Release);
    }
}

impl Stats {
    pub(super) fn queries(&self) -> &super::query_stats::Queries {
        &self.queries
    }

    /// Returns the guard a commit holds until its changes are counted.
    pub(super) fn commit_gate(&self, rt: &impl Runtime) -> ReadGuard<'_, ()> {
        self.gate.read(rt)
    }

    /// Returns the guard that holds every commit off while it lives.
    pub(super) fn commit_pause(&self, rt: &impl Runtime) -> WriteGuard<'_, ()> {
        self.gate.write(rt)
    }

    /// Count the rows a commit's `changed` inserted and deleted in each heap.
    pub(super) fn committed(&self, rt: &impl Runtime, changed: &Changed) {
        let mut heaps = self.heaps.lock(rt);
        for (h, c) in changed {
            let (ins, del) = (c.inserted(), c.deleted());
            let net = i64::try_from(ins)
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(del).unwrap_or(i64::MAX));
            let kept = heaps.entry(*h).or_default();
            kept.net = kept.net.saturating_add(net);
            kept.changed = kept.changed.saturating_add(ins + del);
            if let Some((n, ch)) = &mut kept.pending {
                *n = n.saturating_add(net);
                *ch = ch.saturating_add(ins + del);
            }
        }
    }

    /// Record a vacuum of `rel` that finished at `at`, in microseconds since the epoch.
    pub(super) fn vacuumed(&self, rt: &impl Runtime, rel: RelId, at: i64) {
        self.vacuumed.lock(rt).insert(rel, at);
    }
}

/// The fields of a row of `sys::ctor_stats`, in the order [`Database::ctor_stats`] gives them.
const CTOR_STATS: [adtb_lang::ids::CatFieldId; 8] = [
    f::CTOR_STATS_RELATION,
    f::CTOR_STATS_CTOR,
    f::CTOR_STATS_LIVE_ROWS,
    f::CTOR_STATS_DEAD_VERSIONS,
    f::CTOR_STATS_STORAGE,
    f::CTOR_STATS_LAST_VACUUM,
    f::CTOR_STATS_SERIALIZATION_FAILURES,
    f::CTOR_STATS_QUARANTINED,
];

/// The fields of a row of `sys::field_stats`, in the order [`Database::field_stats`] gives them.
const FIELD_STATS: [adtb_lang::ids::CatFieldId; 6] = [
    f::FIELD_STATS_RELATION,
    f::FIELD_STATS_CTOR,
    f::FIELD_STATS_FIELD,
    f::FIELD_STATS_DISTINCT,
    f::FIELD_STATS_SAMPLED,
    f::FIELD_STATS_UPDATED,
];

/// The rows a gather counted, a sketch of each field's values and its most frequent values.
/// The fields of a row of `sys::field_values`, in the order [`Database::field_values`] gives
/// them.
const FIELD_VALUES: [adtb_lang::ids::CatFieldId; 5] = [
    f::FIELD_VALUES_RELATION,
    f::FIELD_VALUES_CTOR,
    f::FIELD_VALUES_FIELD,
    f::FIELD_VALUES_VALUE,
    f::FIELD_VALUES_FREQUENCY,
];

/// The counters of `sys::ctor_stats` of every constructor relation, at one instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metrics {
    at: SystemTime,
    ctors: Vec<CtorMetrics>,
}

impl Metrics {
    /// Returns the instant the counters were read.
    pub fn at(&self) -> SystemTime {
        self.at
    }

    /// Returns the counters of each constructor relation.
    pub fn ctors(&self) -> &[CtorMetrics] {
        &self.ctors
    }
}

/// The counters of one constructor relation, its row of `sys::ctor_stats`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtorMetrics {
    relation: String,
    ctor: String,
    live_rows: u64,
    dead_versions: u64,
    serialization_failures: u64,
    quarantined: bool,
    last_vacuum: Option<SystemTime>,
}

impl CtorMetrics {
    /// Returns the relation's qualified name, `module::name`.
    pub fn relation(&self) -> &str {
        &self.relation
    }

    /// Returns the constructor's name.
    pub fn ctor(&self) -> &str {
        &self.ctor
    }

    pub fn live_rows(&self) -> u64 {
        self.live_rows
    }

    pub fn dead_versions(&self) -> u64 {
        self.dead_versions
    }

    pub fn serialization_failures(&self) -> u64 {
        self.serialization_failures
    }

    pub fn quarantined(&self) -> bool {
        self.quarantined
    }

    pub fn last_vacuum(&self) -> Option<SystemTime> {
        self.last_vacuum
    }
}

/// The keys of a constructor relation's relation and constructor in the catalog.
#[derive(Clone, Debug)]
pub(super) struct CtorKeys {
    pub(super) relation: Val,
    pub(super) ctor: Val,
}

/// A constructor relation as vacuum sees it.
pub(super) struct Dead {
    /// Its heap id.
    pub(super) heap: u32,
    /// An id above that of each transaction that made a version dead in it that no vacuum has
    /// freed.
    pub(super) below: Option<crate::mvcc::Xid>,
    pub(super) keys: CtorKeys,
}

/// What `sys::ctor_stats` counts of one constructor relation.
#[derive(Clone, Debug)]
struct CtorCounts {
    relation: RelId,
    /// The constructor's place in the relation's sum.
    ctor: u32,
    live_rows: u64,
    dead_versions: u64,
    /// The wall instant of its last vacuum, in microseconds.
    last_vacuum: Option<i64>,
    serialization_failures: u64,
    quarantined: bool,
    /// The pages its last gather found, `None` before one.
    pages: Option<usize>,
    heap: HeapId,
}

/// One constructor relation: its relation, its constructor's position and its heap.
#[derive(Clone, Copy)]
struct Of {
    rel: RelId,
    ctor: u32,
    heap: HeapId,
}

impl<R: Runtime> Database<R> {
    /// Returns `e`, a serialization failure of the transaction `named` names, as that
    /// transaction's, counting it against the constructor relation whose heap it names and logging
    /// it in `sys::conflicts`; any other failure as it is. Name an unnamed transaction first.
    pub(super) fn conflicted(&self, named: super::holders::Named, e: Error) -> Error {
        let Error::Exec(exec::Error::Serialization(c)) = e else {
            return e;
        };
        let tag = self.aborted(named);
        if let On::Heap(id) = c.on()
            && let Some(h) = (self.bindings.heaps().iter())
                .find(|(_, b)| b.heap.id().get() == id)
                .map(|(h, _)| *h)
        {
            self.stats
                .heaps
                .lock(&self.rt)
                .entry(h)
                .or_default()
                .serialization_failures += 1;
            let of = (self.constructor_relations().into_iter()).find(|o| o.heap == h);
            if let Some(of) = of
                && let Ok(CtorKeys { relation, ctor }) = self.keys(of)
            {
                self.log_conflict(tag, &c, relation, ctor);
            }
        }
        Error::Serialization {
            txn: tag.txn(),
            conflict: c,
        }
    }

    pub(super) fn wall_micros(&self) -> i64 {
        (self.pager.wall().duration_since(UNIX_EPOCH)).map_or(0, |d| saturated(d.as_micros()))
    }

    fn quarantined_heap(&self, heap: HeapId) -> bool {
        let id = self.bindings.heaps()[&heap].heap.id().get();
        self.pager.quarantined().contains(&Quarantine::Heap(id))
    }

    /// Returns every constructor relation of the database.
    fn constructor_relations(&self) -> Vec<Of> {
        (self.rels.values())
            .flat_map(|r| {
                (r.ctors.iter().enumerate()).map(|(c, ctor)| Of {
                    rel: r.id,
                    ctor: u32::try_from(c).expect("a sum has fewer than 2^32 constructors"),
                    heap: ctor.heap,
                })
            })
            .collect()
    }

    /// Returns the keys in `catalog::relations` and `catalog::constructors` of the constructor
    /// relation of each heap.
    pub(super) fn heap_keys(&self) -> Result<BTreeMap<HeapId, CtorKeys>, Error> {
        (self.constructor_relations().into_iter())
            .map(|of| Ok((of.heap, self.keys(of)?)))
            .collect()
    }

    /// Returns the statistics of the rows of `of` the snapshot `hold` reads, taken at `at`.
    fn scan_stats(
        &self,
        hold: &Hold,
        at: i64,
        of: Of,
        pace: &mut dyn FnMut() -> bool,
    ) -> Result<Gathered, Error> {
        let rel = &self.rels[&of.rel];
        let names: Vec<String> = ctors(&self.schema, &rel.elem)
            .and_then(|cs| cs.into_iter().nth(of.ctor as usize))
            .ok_or(super::Broken::StatsUnkeyed(of.rel))?
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let mut each: Vec<(Sketch, Frequent)> = names.iter().map(|_| Default::default()).collect();
        let mut rows = 0;
        let grant = (exec::Budget::new(usize::MAX).admit(usize::MAX))
            .expect("a budget admits its whole limit");
        let reader = self.session.txns.reader(&self.pager, hold, None);
        let store = exec::Store::untracked(reader, self.bindings.clone());
        let ctor = &rel.ctors[of.ctor as usize];
        let listing = store.pages(ctor.heap)?;
        for p in listing.pages() {
            if !pace() {
                return Err(exec::Error::Cancelled.into());
            }
            let morsel = self.options.morsel_rows;
            let flow =
                store.scan_pages(ctor.heap, std::slice::from_ref(p), morsel, &grant, |b| {
                    for i in 0..b.len() {
                        rows += 1;
                        let fields = exec::from_stored_row(&ctor.convs, &b.row(i))?;
                        for ((s, f), v) in each.iter_mut().zip(&fields) {
                            s.add(v);
                            f.add(v);
                        }
                    }
                    Ok(ControlFlow::Continue(()))
                })?;
            if flow.is_break() {
                break;
            }
        }
        let (sketches, frequent): (Vec<Sketch>, Vec<Frequent>) = each.into_iter().unzip();
        Ok(Gathered {
            rows,
            pages: listing.pages().len(),
            fields: names.iter().cloned().zip(sketches).collect(),
            values: names.into_iter().zip(frequent).collect(),
            at,
        })
    }

    /// Returns the estimates of the heaps `heaps` that were gathered.
    pub(super) fn estimates(&self, heaps: &BTreeSet<HeapId>) -> Estimates {
        let mut out = Estimates::default();
        for of in self.constructor_relations() {
            if !heaps.contains(&of.heap) {
                continue;
            }
            let held = self.stats.heaps.lock(&self.rt);
            if let Some(k) = held.get(&of.heap)
                && let Some(g) = &k.gathered
            {
                out.insert(of.heap, k.live(), g.fields.clone());
            }
        }
        out
    }

    /// Returns each heap gathered since the stored plans that read it were last replanned, with the
    /// gathers of it so far.
    pub(crate) fn unplanned_gathers(&self) -> BTreeMap<HeapId, u64> {
        (self.stats.heaps.lock(&self.rt).iter())
            .filter(|(_, k)| k.gathers > k.replanned)
            .map(|(h, k)| (*h, k.gathers))
            .collect()
    }

    /// Count the stored plans that read each heap of `gathers` as replanned after so many gathers
    /// of it.
    pub(crate) fn replanned_after(&self, gathers: &BTreeMap<HeapId, u64>) {
        let mut heaps = self.stats.heaps.lock(&self.rt);
        for (heap, n) in gathers {
            let kept = heaps.entry(*heap).or_default();
            kept.replanned = kept.replanned.max(*n);
        }
    }

    /// Returns what `sys::ctor_stats` counts of each constructor relation.
    fn ctor_counts(&self) -> Vec<CtorCounts> {
        (self.constructor_relations().into_iter())
            .map(|of| {
                let dead = self.session.dead.lock(&self.rt).of(of.heap);
                let last_vacuum = self.stats.vacuumed.lock(&self.rt).get(&of.rel).copied();
                let quarantined = self.quarantined_heap(of.heap);
                let held = self.stats.heaps.lock(&self.rt);
                let kept = held.get(&of.heap);
                CtorCounts {
                    relation: of.rel,
                    ctor: of.ctor,
                    live_rows: kept.map_or(0, Kept::live),
                    dead_versions: dead,
                    last_vacuum,
                    serialization_failures: kept.map_or(0, |k| k.serialization_failures),
                    quarantined,
                    pages: (kept.and_then(|k| k.gathered.as_ref())).map(|g| g.pages),
                    heap: of.heap,
                }
            })
            .collect()
    }

    /// Returns the counters of `sys::ctor_stats` of every constructor relation, its relations
    /// named by `schema`.
    pub(crate) fn metrics(&self, schema: &Schema) -> Metrics {
        let ctors = (self.ctor_counts().into_iter())
            .map(|c| {
                let rel = schema.relation(c.relation);
                let ctor = (schema.ty(rel.elem_def).ctors().get(c.ctor as usize))
                    .map_or_else(String::new, |d| d.name.clone());
                CtorMetrics {
                    relation: relation_name(schema, c.relation),
                    ctor,
                    live_rows: c.live_rows,
                    dead_versions: c.dead_versions,
                    serialization_failures: c.serialization_failures,
                    quarantined: c.quarantined,
                    last_vacuum: c.last_vacuum.map(super::past::wall),
                }
            })
            .collect();
        Metrics {
            at: self.pager.wall(),
            ctors,
        }
    }

    /// Returns the rows of `sys::ctor_stats`.
    pub(super) fn ctor_stats(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::CTOR_STATS, CTOR_STATS)?;
        let mut out = BTreeSet::new();
        for c in self.ctor_counts() {
            let CtorKeys {
                relation: rel,
                ctor,
            } = self.keys(Of {
                rel: c.relation,
                ctor: c.ctor,
                heap: c.heap,
            })?;
            let storage = c
                .pages
                .map_or_else(|| "not gathered".into(), |p| format!("{p} pages"));
            out.insert(layout.row([
                rel,
                ctor,
                Val::Int(saturated(c.live_rows)),
                Val::Int(saturated(c.dead_versions)),
                Val::text(&storage),
                (c.last_vacuum).map_or_else(Val::none, |at| Val::some(Val::Instant(at))),
                Val::Int(saturated(c.serialization_failures)),
                Val::bool(c.quarantined),
            ]));
        }
        Ok(out)
    }

    /// Returns the rows of `sys::field_stats`.
    pub(super) fn field_stats(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::FIELD_STATS, FIELD_STATS)?;
        let mut out = BTreeSet::new();
        for of in self.constructor_relations() {
            let CtorKeys {
                relation: rel,
                ctor,
            } = self.keys(of)?;
            let ids = self.field_ids(of);
            let held = self.stats.heaps.lock(&self.rt);
            let Some(g) = held.get(&of.heap).and_then(|k| k.gathered.as_ref()) else {
                continue;
            };
            for (name, sketch) in &g.fields {
                let id = ids.get(name).ok_or(super::Broken::StatsUnkeyed(of.rel))?;
                out.insert(layout.row([
                    rel.clone(),
                    ctor.clone(),
                    Val::Int(saturated(id.raw())),
                    Val::F64(F64::new(sketch.distinct())),
                    Val::Int(saturated(g.rows)),
                    Val::Instant(g.at),
                ]));
            }
        }
        Ok(out)
    }

    /// Returns the rows of `sys::field_values`: of each field of each gathered constructor
    /// relation, its most frequent values, printed, with the share of the rows gathered each
    /// was counted in.
    pub(super) fn field_values(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::FIELD_VALUE, FIELD_VALUES)?;
        let mut out = BTreeSet::new();
        for of in self.constructor_relations() {
            let CtorKeys {
                relation: rel,
                ctor,
            } = self.keys(of)?;
            let ids = self.field_ids(of);
            let types: BTreeMap<String, Ty> = ctors(&self.schema, &self.rels[&of.rel].elem)
                .and_then(|cs| cs.into_iter().nth(of.ctor as usize))
                .ok_or(super::Broken::StatsUnkeyed(of.rel))?
                .into_iter()
                .collect();
            let held = self.stats.heaps.lock(&self.rt);
            let Some(g) = held.get(&of.heap).and_then(|k| k.gathered.as_ref()) else {
                continue;
            };
            for (name, frequent) in &g.values {
                let id = ids.get(name).ok_or(super::Broken::StatsUnkeyed(of.rel))?;
                let ty = types.get(name).ok_or(super::Broken::StatsUnkeyed(of.rel))?;
                for (v, n) in frequent.counted() {
                    out.insert(layout.row([
                        rel.clone(),
                        ctor.clone(),
                        Val::Int(saturated(id.raw())),
                        Val::text(&exec::print(&self.schema, ty, v)?),
                        Val::F64(F64::new(n as f64 / g.rows as f64)),
                    ]));
                }
            }
        }
        Ok(out)
    }

    /// Returns each constructor relation's heap id and an id above that of each transaction
    /// that made a version dead in it that no vacuum has freed, `None` when it holds none, with
    /// the keys of its relation and constructor in the catalog.
    pub(super) fn dead_by_ctor(&self) -> Result<Vec<Dead>, Error> {
        let heaps = self.bindings.heaps();
        (self.constructor_relations().into_iter())
            .map(|of| {
                let below = self.session.dead.lock(&self.rt).made_below(of.heap);
                Ok(Dead {
                    heap: heaps[&of.heap].heap.id().get(),
                    below,
                    keys: self.keys(of)?,
                })
            })
            .collect()
    }

    /// Returns the keys of `of`'s relation and constructor in the catalog.
    fn keys(&self, of: Of) -> Result<CtorKeys, Error> {
        let rel = held_id(self.schema.ids().relation_id(of.rel));
        let key_index = self.rels[&of.rel].key_index;
        let ctor = (self.bindings.indexes()[&key_index].ctors.iter())
            .find(|(_, c)| **c == of.ctor)
            .map(|(id, _)| id.get())
            .ok_or(super::Broken::StatsUnkeyed(of.rel))?;
        Ok(CtorKeys {
            relation: Val::Int(saturated(rel.raw())),
            ctor: Val::Int(i64::from(ctor)),
        })
    }

    /// Returns the catalog id of each field of a row of `of`, by name.
    fn field_ids(&self, of: Of) -> BTreeMap<String, adtb_lang::ids::CatFieldId> {
        let def = self.schema.relation(of.rel).elem_def;
        let td = self.schema.ty(def);
        (self.schema.ids().type_field_ids(def))
            .filter(|(fr, _)| fr.ctor().is_none_or(|own| own == of.ctor))
            .map(|(fr, id)| (td.field_def(fr).name.clone(), id))
            .collect()
    }
}

impl<R: Runtime> VacuumHold<'_, R> {
    /// Gather the statistics of each constructor relation of `rel` whose statistics are stale,
    /// within the budget of [`Database::pacer`], sleeping on `io` and stopping as `stop` says.
    ///
    /// Each gather holds a snapshot. One pressed by [`Database::press_gathers`] stops, leaving its
    /// relation to the background worker, but one that `ends` goes on at once past the budget.
    pub(super) fn gather_stale(
        &self,
        rel: RelId,
        stop: &Stop,
        io: &mut Option<R::Io>,
        ends: bool,
    ) -> Result<(), Error> {
        let db = self.db();
        let from = db.rt.now();
        let pressed = || {
            let at = Instant::from_nanos(db.stats.pressed.load(Ordering::Acquire));
            match ends {
                true => db.rt.now().saturating_since(at) < PRESSED,
                false => at > from,
            }
        };
        let mut began = from;
        let halted = Cell::new(None);
        let mut pace = || {
            let paced = db.pace(stop, &mut began, io, &pressed);
            let paced = paced.map_err(|e| halted.set(Some(e))).is_ok();
            paced && (ends || !pressed())
        };
        let ofs = db.constructor_relations();
        for of in ofs.into_iter().filter(|o| o.rel == rel) {
            match self.gather(of, &mut pace) {
                Ok(()) => {}
                Err(Error::Exec(exec::Error::Cancelled)) => {
                    let poke = db.session.dead.lock(&db.rt).wake();
                    if let Some(p) = poke {
                        p.poke(&db.rt);
                    }
                    return halted.take().map_or(Ok(()), Err);
                }
                Err(e) => return Err(e),
            }
        }
        db.pacer.charge(&db.rt, began);
        db.session.dead.lock(&db.rt).gathered(rel);
        Ok(())
    }

    /// Gather the statistics of `of` when they are stale and its heap is not quarantined.
    fn gather(&self, of: Of, pace: &mut dyn FnMut() -> bool) -> Result<(), Error> {
        let db = self.db();
        if db.quarantined_heap(of.heap) {
            return Ok(());
        }
        if !db
            .stats
            .heaps
            .lock(&db.rt)
            .entry(of.heap)
            .or_default()
            .stale()
        {
            return Ok(());
        }
        let hold = {
            let _gate = db.stats.gate.write(&db.rt);
            let hold = db.session.txns.take(Scope::Every)?;
            let mut heaps = db.stats.heaps.lock(&db.rt);
            heaps.entry(of.heap).or_default().pending = Some((0, 0));
            hold
        };
        let scanned = db.scan_stats(&hold, db.wall_micros(), of, pace);
        drop(hold);
        let mut heaps = db.stats.heaps.lock(&db.rt);
        let kept = heaps.entry(of.heap).or_default();
        let pending = kept.pending.take();
        let gathered = scanned?;
        let (net, changed) = pending.unwrap_or_default();
        kept.gathered = Some(gathered);
        kept.gathers += 1;
        kept.net = net;
        kept.changed = changed;
        Ok(())
    }
}

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use adtb_lang::ids::{CatConstraintId, Rule, held_id};
use adtb_lang::types::RelId;

use crate::btree::{self, Index};
#[cfg(any(test, feature = "testing"))]
use crate::catalog::relation_holder;
use crate::exec::{self, Store, Val, from_stored_row};
use crate::heap::{Heap, Refused, Version};
use crate::key::{CtorId, Tid};
#[cfg(any(test, feature = "testing"))]
use crate::plan::HeapId;
use crate::plan::IndexId;
use crate::runtime::Runtime;
use crate::verify::{Finding, Owner, Problem};
#[cfg(any(test, feature = "testing"))]
use adtb_store::storage::Holder;
use adtb_store::storage::{self, Damage, LogProblem, PageError, Pid, Shape};

use super::restore::Keyed;
use super::schema::{Indexed, Rel};
use super::{Database, Error, HoldWait, Stop, Txn, VacuumHold};

/// What one run of `verify` covers, and so what it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerifyScope {
    Database,
    Relation(RelId),
}

impl VerifyScope {
    pub(crate) fn covers(self, rel: RelId) -> bool {
        match self {
            VerifyScope::Database => true,
            VerifyScope::Relation(r) => r == rel,
        }
    }
}

/// The source of the rows of `sys::verify_findings`, read at each read of it.
pub(crate) trait FindingSource: Send + Sync {
    /// Returns the rows of `sys::verify_findings`, among them one naming each object quarantined
    /// now, `None` once the findings they come from are gone.
    fn rows(&self) -> Option<BTreeSet<Val>>;
}

impl<R: Runtime> Database<R> {
    /// Read the rows of `sys::verify_findings` from `source` from now on.
    ///
    /// Panic if a source is watched already.
    pub(crate) fn watch_findings(&self, source: Arc<dyn FindingSource>) {
        if self.findings.set(source).is_err() {
            panic!("a database watches one source of findings");
        }
    }
}

/// One thing a run of `verify` found, each id a catalog id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Found {
    Checksum {
        at: String,
        page: Pid,
    },
    StalePage {
        at: String,
        page: Pid,
    },
    /// A commit log status page settled from the log. It marks nothing.
    Settled {
        at: String,
        page: Pid,
    },
    Order {
        index: u64,
        at: String,
    },
    Orphan {
        index: u64,
        ctor: u64,
        at: String,
    },
    Missing {
        relation: u64,
        ctor: u64,
        index: u64,
        at: String,
    },
    Violation {
        constraint: u64,
        witness: String,
    },
    Structure {
        at: String,
    },
}

impl Found {
    pub(crate) fn structure(at: String) -> Found {
        Found::Structure { at }
    }

    /// Returns the finding of `e`. Fail with a page the device failed to read, which is no
    /// finding.
    pub(crate) fn of_page(e: PageError) -> Result<Found, storage::Unread> {
        let at = e.to_string();
        Ok(match e.damage {
            Damage::Unreadable => return Err(storage::Unread::Page(e)),
            Damage::Shape(Shape::Format) | Damage::LogUnproven { .. } | Damage::Unchecked => {
                Found::structure(at)
            }
            Damage::Checksum | Damage::Shape(_) => Found::Checksum { at, page: e.pid },
            Damage::Stale { .. } => Found::StalePage { at, page: e.pid },
            Damage::Settled { .. } => Found::Settled { at, page: e.pid },
        })
    }

    /// Returns the finding of `f`. Fail with a page or a log block the device failed to read,
    /// which is no finding.
    fn of_storage(f: storage::Finding) -> Result<Found, storage::Unread> {
        Ok(match f {
            storage::Finding::Page { pid, damage } => {
                return Found::of_page(PageError { pid, damage });
            }
            storage::Finding::Orphan(pid) => Found::structure(format!(
                "page {} was written by no retained log record",
                pid.get()
            )),
            storage::Finding::Log(l) if l.problem == LogProblem::Unreadable => {
                return Err(storage::Unread::Log(storage::LogUnread::Block(l.lsn)));
            }
            storage::Finding::Log(l) => Found::structure(l.to_string()),
            storage::Finding::Unlisted => {
                Found::structure("the database: the damage list is full".to_owned())
            }
        })
    }

    /// Returns the finding of `f`, each structure named by `name`, `None` for what a crash may
    /// leave on a sound file: an unsettled directory entry or an overcounted head.
    /// Fail as [`Found::of_page`] does.
    pub(crate) fn of_problem(
        f: &Finding,
        name: impl Fn(Owner) -> String,
    ) -> Result<Option<Found>, storage::Unread> {
        match &f.problem {
            Problem::Damaged(damage) => Found::of_page(PageError {
                pid: f.pid,
                damage: *damage,
            })
            .map(Some),
            Problem::Unsettled(..) | Problem::Overcounted { .. } => Ok(None),
            Problem::Leaked
            | Problem::Unallocated
            | Problem::Shared(..)
            | Problem::Structure(..) => Ok(Some(Found::structure(f.text(name)))),
        }
    }
}

/// The transaction of a run of `verify`. Aborts one it began when dropped, a panic included.
#[derive(Debug)]
pub(crate) struct VerifySnapshot<'d, R: Runtime> {
    db: &'d Database<R>,
    /// The transaction it reads at in place of one it began.
    lent: Option<&'d Txn>,
    own: Option<Txn>,
}

impl<R: Runtime> VerifySnapshot<'_, R> {
    /// Returns the transaction.
    ///
    /// Panic if the snapshot has been dropped, which a borrow forbids.
    pub(crate) fn txn(&self) -> &Txn {
        (self.lent.or(self.own.as_ref())).expect("a snapshot holds its transaction until dropped")
    }

    /// Returns the store reading the whole database at the safe snapshot.
    pub(crate) fn store(&self) -> Arc<Store<R>> {
        let db = self.db;
        let reader = (db.session.txns).reader(&db.pager, self.txn().hold(), None);
        Arc::new(Store::safe(reader, db.bindings.clone()))
    }
}

impl<R: Runtime> Drop for VerifySnapshot<'_, R> {
    fn drop(&mut self) {
        if let Some(tx) = self.own.take() {
            self.db.end_read(tx);
        }
    }
}

/// An index whose entries have been read, under check against the rows of its heaps.
struct UnderCheck<'a> {
    index: u64,
    stored: &'a Index,
    ix: &'a Indexed,
    /// What its entries hold.
    held: &'a Held,
}

/// An entry of an index, `key` as the rows of its constructor key it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct HeldEntry {
    key: Vec<u8>,
    ctor: CtorId,
    tid: Tid,
}

/// What one index holds.
type Held = BTreeSet<HeldEntry>;

/// The keys of the rows of a relation variable, each with the constructors holding it.
type Keys = BTreeMap<Val, BTreeSet<u32>>;

impl<R: Runtime> Database<R> {
    /// Returns the transaction of a run of `verify`: `safe`, whose snapshot is safe, else one it
    /// begins, waiting as [`Database::begin_safe`] does until its snapshot is safe. Fail as
    /// [`Database::outside_writer`] does on a thread holding a read-write transaction.
    pub(crate) fn begin_verify<'d>(
        &'d self,
        safe: Option<&'d Txn>,
        stop: &Stop,
    ) -> Result<VerifySnapshot<'d, R>, Error> {
        let own = match safe {
            Some(_) => None,
            None => Some(self.begin_safe(stop)?),
        };
        Ok(VerifySnapshot {
            db: self,
            lent: safe,
            own,
        })
    }

    /// Check the pages of `scope` and, of the whole database, the retained log, while writers run.
    /// Fail with the storage failure of a read of them the device failed.
    pub(crate) fn check_pages(&self, scope: VerifyScope) -> Result<Vec<Found>, Error> {
        let v = self.pager.verify_live();
        let mut out = Vec::new();
        let within = match scope {
            VerifyScope::Relation(rel) => Some(self.pages_of(rel, &mut out)?),
            VerifyScope::Database => None,
        };
        for unread in v.unread() {
            let page = match unread {
                storage::Unread::Page(e) => Some(e.pid),
                storage::Unread::Log(_) => None,
            };
            if within
                .as_ref()
                .is_none_or(|w| page.is_some_and(|p| w.contains(&p)))
            {
                return Err(Error::Unread(unread.clone()));
            }
        }
        for f in v.findings {
            let page = match f {
                storage::Finding::Page { pid, .. }
                | storage::Finding::Orphan(pid)
                | storage::Finding::Log(storage::LogFinding {
                    problem: LogProblem::Unlogged { pid, .. },
                    ..
                }) => Some(pid),
                storage::Finding::Log(_) | storage::Finding::Unlisted => None,
            };
            if within
                .as_ref()
                .is_none_or(|w| page.is_some_and(|p| w.contains(&p)))
            {
                out.push(Found::of_storage(f).map_err(Error::Unread)?);
            }
        }
        Ok(out)
    }

    /// Returns what the retained log says of every page, for a scrub to check pages against: as
    /// of the open for the first pass of an armed open, as of now after it.
    pub(crate) fn scrub_log(&self) -> storage::RetainedLog {
        self.pager.scrub_log()
    }

    /// Returns what the check of one page against `log` finds, while writers run. Fail with the
    /// page when the device failed to read it.
    pub(crate) fn scrub_page(
        &self,
        pid: Pid,
        log: &storage::RetainedLog,
    ) -> Result<Vec<Found>, storage::Unread> {
        let found = self
            .pager
            .check_page(pid, log)
            .map_err(storage::Unread::Page)?;
        found.into_iter().map(Found::of_storage).collect()
    }

    fn pages_of(&self, rel: RelId, out: &mut Vec<Found>) -> Result<BTreeSet<Pid>, Error> {
        let mut pages = BTreeSet::new();
        let Some(r) = self.rels.get(&rel) else {
            return Ok(pages);
        };
        for c in &r.ctors {
            let heap = &self.bindings.heaps()[&c.heap].heap;
            for owned in [
                heap.owned_pages(&self.pager),
                heap.large().owned_pages(&self.pager),
            ] {
                match owned {
                    Ok(p) => pages.extend(p),
                    Err(e) => out.push(Found::of_page(e).map_err(Error::Unread)?),
                }
            }
        }
        for (id, _) in &r.indexes {
            match self.bindings.indexes()[id].index.tree().pages(&self.pager) {
                Ok(p) => pages.extend(p),
                Err(btree::Error::Page(e)) => out.push(Found::of_page(e).map_err(Error::Unread)?),
                Err(_) => {}
            }
        }
        Ok(pages)
    }

    /// Check each index of `scope`: its structure, every row version `tx` sees has its entry, and
    /// every entry names a row version of its key. Holds off vacuum across each index, since an
    /// entry read must keep naming the slot it named, stopping as [`Database::hold_vacuum`] says
    /// while another holds it off. Adds what it finds to `out`, a failure keeping what it found
    /// before.
    pub(crate) fn check_indexes(
        &self,
        tx: &Txn,
        scope: VerifyScope,
        waiting: HoldWait<'_>,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        self.index_checks(tx, scope, || self.hold_vacuum(waiting).map(Some), out)
    }

    fn index_checks<'a>(
        &'a self,
        tx: &Txn,
        scope: VerifyScope,
        hold: impl Fn() -> Result<Option<VacuumHold<'a, R>>, Error>,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        for r in self.rels.values() {
            if scope.covers(r.id) {
                for (id, ix) in &r.indexes {
                    let _no_vacuum = hold()?;
                    self.check_index(tx, r, *id, ix, out)?;
                }
            }
        }
        let _no_vacuum = hold()?;
        self.check_references(tx, scope, out)
    }

    /// Check the links between the versions on each heap page of `scope`. Fail as
    /// [`Found::of_page`] does.
    pub(crate) fn check_links(&self, scope: VerifyScope) -> Result<Vec<Found>, Error> {
        let mut out = Vec::new();
        for r in self.rels.values() {
            if scope.covers(r.id) {
                for c in &r.ctors {
                    self.links_of(&self.bindings.heaps()[&c.heap].heap, &mut out)?;
                }
            }
        }
        Ok(out)
    }

    fn links_of(&self, heap: &Heap, out: &mut Vec<Found>) -> Result<(), Error> {
        let pages = match heap.pages(&self.pager) {
            Ok(p) => p,
            Err(e) => {
                out.push(Found::of_page(e).map_err(Error::Unread)?);
                return Ok(());
            }
        };
        for pid in pages {
            match heap.broken_links(&self.pager, pid) {
                Ok(faults) => out.extend(
                    faults
                        .into_iter()
                        .map(|what| Found::structure(format!("page {}: {what}", pid.get()))),
                ),
                Err(e) => out.push(Found::of_page(e).map_err(Error::Unread)?),
            }
        }
        Ok(())
    }

    fn check_index(
        &self,
        tx: &Txn,
        r: &Rel,
        id: IndexId,
        ix: &Indexed,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        let stored = &self.bindings.indexes()[&id];
        let index = id.get();
        let tree = stored.index.tree();
        let tree_fault = |e: btree::Error, out: &mut Vec<Found>| {
            out.push(match e {
                btree::Error::Page(e) => Found::of_page(e).map_err(Error::Unread)?,
                e => Found::Order {
                    index,
                    at: format!("root page {}: {e}", tree.root().get()),
                },
            });
            Ok::<(), Error>(())
        };
        let before = out.len();
        match tree.check_live(&self.pager) {
            Ok(found) => out.extend(found.into_iter().map(|(pid, what)| Found::Order {
                index,
                at: format!("page {}: {what}", pid.get()),
            })),
            Err(e) => tree_fault(e, out)?,
        }
        if out.len() > before {
            return Ok(());
        }
        let entries = match stored
            .index
            .range(&self.pager, Bound::Unbounded, Bound::Unbounded)
        {
            Ok(e) => e,
            Err(e) => return tree_fault(e, out),
        };
        let schema = stored.index.schema();
        let types: Vec<_> = schema.components().iter().map(|(t, _)| t.clone()).collect();
        let mut held = Held::new();
        for e in entries {
            let encoded = schema.encode(&e.key)?;
            let at = format!("page {} slot {}", e.tid.page(), e.tid.slot());
            let Some(&c) = stored.ctors.get(&e.ctor) else {
                out.push(Found::Orphan {
                    index,
                    ctor: u64::from(e.ctor.get()),
                    at: format!("{at}: a constructor outside the index"),
                });
                continue;
            };
            let heap = &self.bindings.heaps()[&r.ctors[c as usize].heap].heap;
            let ok = (|| -> Result<bool, Error> {
                if !heap.holds(&self.pager, e.tid)? {
                    return Ok(false);
                }
                let Some(rows) = heap.chain_rows(&self.pager, e.tid)? else {
                    return Ok(true);
                };
                for row in &rows {
                    let key = ix.keys.key(c, row, &types)?;
                    if key.map(|k| schema.encode(&k)).transpose()?.as_ref() == Some(&encoded) {
                        return Ok(true);
                    }
                }
                Ok(rows.is_empty())
            })();
            match ok {
                Ok(true) => {}
                Ok(false) => out.push(Found::Orphan {
                    index,
                    ctor: self.ctor_id(r, c),
                    at: format!("{at}: holds no version of the entry's key"),
                }),
                Err(Error::Exec(exec::Error::Page(e))) => {
                    out.push(Found::of_page(e).map_err(Error::Unread)?);
                }
                Err(e) => return Err(e),
            }
            held.insert(HeldEntry {
                key: encoded,
                ctor: e.ctor,
                tid: e.tid,
            });
        }
        let rule = self.index_rule(r, id);
        let grant = exec::Budget::new(self.grant)
            .admit(self.grant)
            .expect("a budget admits its whole limit");
        let mut keyed = rule.map(|_| Keyed::new(self, &grant));
        let under = UnderCheck {
            index,
            stored: &stored.index,
            ix,
            held: &held,
        };
        for (&ctor, &c) in &stored.ctors {
            self.check_rows(tx, r, &under, ctor, c, keyed.as_mut(), out)?;
        }
        if let (Some(rule), Some(keyed)) = (rule, keyed) {
            out.extend(self.duplicated(r, rule, keyed)?);
        }
        if let Some(past) = self.retained.as_ref().and_then(|r| r.indexes.get(&id)) {
            self.check_past_ctors(index, &stored.ctors, past, out)?;
        }
        Ok(())
    }

    /// Add an orphan finding of index `index` for each entry of `past`, its history key index,
    /// whose constructor `ctors` does not map. Fail as [`Found::of_page`] does.
    fn check_past_ctors(
        &self,
        index: u64,
        ctors: &BTreeMap<CtorId, u32>,
        past: &Index,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        match past.range(&self.pager, Bound::Unbounded, Bound::Unbounded) {
            Ok(entries) => out.extend(
                entries
                    .into_iter()
                    .filter(|e| !ctors.contains_key(&e.ctor))
                    .map(|e| Found::Orphan {
                        index,
                        ctor: u64::from(e.ctor.get()),
                        at: format!(
                            "page {} slot {}: a constructor outside the history key index",
                            e.tid.page(),
                            e.tid.slot()
                        ),
                    }),
            ),
            Err(btree::Error::Page(e)) => out.push(Found::of_page(e).map_err(Error::Unread)?),
            Err(e) => out.push(Found::Order {
                index,
                at: format!("history root page {}: {e}", past.tree().root().get()),
            }),
        }
        Ok(())
    }

    fn check_rows(
        &self,
        tx: &Txn,
        r: &Rel,
        under: &UnderCheck<'_>,
        ctor: CtorId,
        c: u32,
        mut keyed: Option<&mut Keyed<R>>,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        let UnderCheck {
            index,
            stored,
            ix,
            held,
        } = *under;
        let heap = &self.bindings.heaps()[&r.ctors[c as usize].heap].heap;
        let schema = stored.schema();
        let types: Vec<_> = schema.components().iter().map(|(t, _)| t.clone()).collect();
        let mut missing = Vec::new();
        self.each_visible(tx, heap, out, |v, roots| {
            let Some(key) = ix.keys.key(c, &v.row, &types)? else {
                return Ok(());
            };
            let encoded = schema.encode(&key)?;
            if let Some(keyed) = keyed.as_deref_mut() {
                let row = Val::ctor(c, from_stored_row(&r.ctors[c as usize].convs, &v.row)?);
                let tid = [&v.tid.page().to_be_bytes()[..], &v.tid.slot().to_be_bytes()].concat();
                keyed.insert(encoded.clone(), Val::Bytes(tid.into()), row)?;
            }
            if !roots.into_iter().any(|root| {
                held.contains(&HeldEntry {
                    key: encoded.clone(),
                    ctor,
                    tid: root,
                })
            }) {
                missing.push(Found::Missing {
                    relation: held_id(self.schema.ids().relation_id(r.id)).raw(),
                    ctor: self.ctor_id(r, c),
                    index,
                    at: format!("page {} slot {}", v.tid.page(), v.tid.slot()),
                });
            }
            Ok(())
        })?;
        out.extend(missing);
        Ok(())
    }

    /// Call `each` on each version of `heap` that `tx` sees, with the roots of its chain. A page
    /// that does not read adds its finding to `out` and is skipped.
    fn each_visible(
        &self,
        tx: &Txn,
        heap: &Heap,
        out: &mut Vec<Found>,
        mut each: impl FnMut(Version, Vec<Tid>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let reader = self.session.txns.reader(&self.pager, tx.hold(), None);
        let pages = match heap.pages(&self.pager) {
            Ok(p) => p,
            Err(e) => {
                out.push(Found::of_page(e).map_err(Error::Unread)?);
                return Ok(());
            }
        };
        for pid in pages {
            let visible = 'read: loop {
                let mut versions = Vec::new();
                if let Err(e) =
                    heap.scan_rooted(&self.pager, pid, |v, roots| versions.push((v, roots)))
                {
                    break Err(e);
                }
                let mut visible = Vec::new();
                for (v, roots) in versions {
                    match reader.sees(&v.header.writers) {
                        Ok(seen) if seen.visible() => visible.push((v, roots)),
                        Ok(_) => {}
                        Err(e) => match v.refuse(&self.pager, e) {
                            Refused::Page(e) => return Err(e.into()),
                            Refused::Gone => continue 'read,
                        },
                    }
                }
                break Ok(visible);
            };
            match visible {
                Ok(visible) => {
                    for (v, roots) in visible {
                        each(v, roots)?;
                    }
                }
                Err(e) => out.push(Found::of_page(e).map_err(Error::Unread)?),
            }
        }
        Ok(())
    }

    /// Returns the violation of generated constraint `rule` of `r` that `keyed`, the rows of its
    /// key or unique by encoded key, each of its own order, holds: the least row whose key another
    /// row holds too.
    fn duplicated(
        &self,
        r: &Rel,
        rule: CatConstraintId,
        keyed: Keyed<R>,
    ) -> Result<Option<Found>, Error> {
        let mut least: Option<Val> = None;
        keyed.shared(|rows| {
            for (_, row) in rows {
                if least.as_ref().is_none_or(|l| row < *l) {
                    least = Some(row);
                }
            }
            Ok(())
        })?;
        let Some(row) = least else {
            return Ok(None);
        };
        Ok(Some(Found::Violation {
            constraint: rule.raw(),
            witness: exec::print(&self.schema, &r.elem, &row)?,
        }))
    }

    /// Returns the generated constraint whose index is `id`, an index of `r`: its key or a
    /// unique. Returns `None` for an index that generates none: a plain index, or a key or unique
    /// of a stored view or an engine relation.
    fn index_rule(&self, r: &Rel, id: IndexId) -> Option<CatConstraintId> {
        let rule = if id == r.key_index {
            Rule::Key(r.id)
        } else {
            Rule::Unique(r.id, r.uniques.iter().find(|u| u.index == id)?.pos)
        };
        self.schema.ids().rule_id(rule)
    }

    /// Add a violation for each reference of a relation variable of `scope`, or into one, that
    /// a row `tx` sees names a key no row `tx` sees of its target's constructor set holds: the
    /// least such row. A reference whose target holds a page that does not read is not checked,
    /// and the finding of a page outside `scope` is left out.
    fn check_references(
        &self,
        tx: &Txn,
        scope: VerifyScope,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        let mut targets: BTreeMap<RelId, Option<Keys>> = BTreeMap::new();
        for r in self.rels.values() {
            for (c, ctor) in r.ctors.iter().enumerate() {
                for f in &ctor.refs {
                    if !scope.covers(r.id) && !scope.covers(f.target) {
                        continue;
                    }
                    let rule = f.rule(r.id);
                    let Some(rule) = self.schema.ids().rule_id(rule) else {
                        continue;
                    };
                    let Some(target) = self.rels.get(&f.target) else {
                        out.push(Found::structure(format!(
                            "constraint {rule}: its target holds no heaps to read"
                        )));
                        continue;
                    };
                    let keys = match targets.entry(f.target) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => {
                            let mut unread = Vec::new();
                            let keys = self.visible_keys(tx, target, &mut unread)?;
                            let whole = unread.is_empty();
                            if scope.covers(f.target) {
                                out.extend(unread);
                            }
                            e.insert(whole.then_some(keys))
                        }
                    };
                    let Some(keys) = keys else {
                        continue;
                    };
                    let reaches = |k: &Val| {
                        keys.get(k).is_some_and(|cs| {
                            f.ctors
                                .as_ref()
                                .is_none_or(|s| cs.iter().any(|c| s.contains(c)))
                        })
                    };
                    let heap = &self.bindings.heaps()[&ctor.heap].heap;
                    let mut least: Option<Val> = None;
                    let c = c as u32;
                    let mut unread = Vec::new();
                    self.each_visible(tx, heap, &mut unread, |v, _| {
                        let row = Val::ctor(c, from_stored_row(&ctor.convs, &v.row)?);
                        if let Some(k) = f.names(&row)?
                            && !reaches(&k)
                            && least.as_ref().is_none_or(|l| row < *l)
                        {
                            least = Some(row);
                        }
                        Ok(())
                    })?;
                    if scope.covers(r.id) {
                        out.extend(unread);
                    }
                    if let Some(row) = least {
                        out.push(Found::Violation {
                            constraint: rule.raw(),
                            witness: exec::print(&self.schema, &r.elem, &row)?,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the key of each row of `r` that `tx` sees, with the constructors holding it. A
    /// page that does not read adds its finding to `out`.
    fn visible_keys(&self, tx: &Txn, r: &Rel, out: &mut Vec<Found>) -> Result<Keys, Error> {
        let mut keys = Keys::new();
        for (c, ctor) in r.ctors.iter().enumerate() {
            let heap = &self.bindings.heaps()[&ctor.heap].heap;
            let c = c as u32;
            self.each_visible(tx, heap, out, |v, _| {
                let row = Val::ctor(c, from_stored_row(&ctor.convs, &v.row)?);
                keys.entry(r.key_of(&row)?).or_default().insert(c);
                Ok(())
            })?;
        }
        Ok(keys)
    }

    fn ctor_id(&self, r: &Rel, c: u32) -> u64 {
        let def = self.schema.relation(r.id).elem_def;
        let ctor = self.schema.ty(def).ctor_at(c);
        held_id(ctor.and_then(|c| self.schema.ids().ctor_id(c))).raw()
    }
}

#[cfg(any(test, feature = "testing"))]
impl<R: Runtime> Database<R> {
    fn rel_of(&self, relation: &str) -> Option<&Rel> {
        self.rels.values().find(|r| r.qualified == relation)
    }

    /// Returns the heap of constructor `ctor` of relation `relation`, by qualified name.
    pub(crate) fn heap_named(&self, relation: &str, ctor: &str) -> Option<HeapId> {
        let r = self.rel_of(relation)?;
        Some(r.ctors.iter().find(|c| c.name == ctor)?.heap)
    }

    /// Returns relation `relation`, by qualified name.
    pub(crate) fn rel_named(&self, relation: &str) -> Option<RelId> {
        Some(self.rel_of(relation)?.id)
    }

    /// Returns the key index of relation `relation`, by qualified name.
    pub(crate) fn key_index_named(&self, relation: &str) -> Option<IndexId> {
        Some(self.rel_of(relation)?.key_index)
    }

    /// Returns the index of relation `relation`, by qualified name, of clause `clause`.
    pub(crate) fn index_named(&self, relation: &str, clause: &str) -> Option<IndexId> {
        let r = self.rel_of(relation)?;
        let (id, _) = r.indexes.iter().find(|(_, ix)| ix.clause == clause)?;
        Some(*id)
    }

    /// Returns the relation index `id` belongs to.
    pub(crate) fn relation_of_index(&self, id: IndexId) -> Option<RelId> {
        let r = self
            .rels
            .values()
            .find(|r| r.indexes.iter().any(|(i, _)| *i == id))?;
        Some(r.id)
    }

    /// Returns the constructors key index `id` routes, `None` when `id` is no relation's key
    /// index.
    pub(crate) fn key_routes(&self, id: IndexId) -> Option<exec::Routes> {
        let r = self.rels.values().find(|r| r.key_index == id)?;
        Some(r.routes(r.all_ctors()))
    }

    pub(crate) fn heap_of(&self, id: HeapId) -> Option<Arc<Heap>> {
        Some(self.bindings.heaps().get(&id)?.heap.clone())
    }

    /// Returns the history heap of heap `id` the catalog keeps, loaded whether or not the open
    /// may write.
    pub(crate) fn history_heap_of(&self, id: HeapId) -> Option<Arc<Heap>> {
        self.structures().history_heap(self.heap_of(id)?.id().get())
    }

    pub(crate) fn index_of(&self, id: IndexId) -> Option<Index> {
        Some(self.bindings.indexes().get(&id)?.index.clone())
    }

    /// Returns the history key index the catalog keeps of the relation whose key index is
    /// `key`, loaded whether or not the open may write.
    pub(crate) fn history_index_of(&self, key: IndexId) -> Option<Index> {
        let owner = self.index_of(key)?.tree().owner();
        self.structures().history_index(owner)
    }

    /// Returns the holder of the pages of heap `id` and its history heap.
    pub(crate) fn heap_holder(&self, id: HeapId) -> Option<Holder> {
        let r = self
            .rels
            .values()
            .find(|r| r.ctors.iter().any(|c| c.heap == id))?;
        let object = storage::Quarantine::Heap(self.bindings.heaps().get(&id)?.heap.id().get());
        Some(relation_holder(&self.schema, r.id, object))
    }

    /// Returns the heap of every constructor of every relation.
    pub(crate) fn heap_ids(&self) -> Vec<HeapId> {
        let ctors = self.rels.values().flat_map(|r| &r.ctors);
        ctors.map(|c| c.heap).collect()
    }

    /// Returns every index of every relation.
    pub(crate) fn index_ids(&self) -> Vec<IndexId> {
        let indexes = self.rels.values().flat_map(|r| &r.indexes);
        indexes.map(|(id, _)| *id).collect()
    }
}

impl<R: Runtime> VacuumHold<'_, R> {
    /// Check each index of `scope` as [`Database::check_indexes`] does, under this lock.
    pub(crate) fn check_indexes(
        &self,
        tx: &Txn,
        scope: VerifyScope,
        out: &mut Vec<Found>,
    ) -> Result<(), Error> {
        self.db().index_checks(tx, scope, || Ok(None), out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(problem: Problem) -> Option<Found> {
        Found::of_problem(
            &Finding {
                pid: Pid::from_raw(9),
                problem,
            },
            |o| o.to_string(),
        )
        .expect("only an unreadable page fails")
    }

    #[test]
    fn what_a_crash_may_leave_is_no_finding() {
        assert_eq!(
            None,
            found(Problem::Unsettled(Owner::Caller, "a directory".into()))
        );
        let over = Problem::Overcounted {
            slot: 1,
            count: 2,
            versions: 1,
        };
        assert_eq!(None, found(over));
    }

    #[test]
    fn every_other_problem_is_a_finding() {
        for problem in [
            Problem::Leaked,
            Problem::Unallocated,
            Problem::Shared(Owner::Caller, Owner::CommitLog),
            Problem::Structure(Owner::Caller, "a".into()),
        ] {
            assert!(
                matches!(found(problem.clone()), Some(Found::Structure { .. })),
                "{problem:?}"
            );
        }
        assert!(matches!(
            found(Problem::Damaged(Damage::Checksum)),
            Some(Found::Checksum { .. })
        ));
    }
}

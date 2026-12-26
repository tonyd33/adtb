//! What the quarantine marks stop: the owner of a damaged page, the read set a call is compared
//! to the marks by, and the plans that avoid a quarantined index.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_lang::kernel::{Kind, Terms, Tm};
use adtb_lang::schema::OnDelete;
use adtb_lang::types::{CtorSet, RelId, Ty};

use crate::catalog::index_holder;
use crate::exec::Class;
use crate::mvcc::Serializer;
use crate::plan::{Catalog, IndexId};
use crate::ranks;
use crate::runtime::Runtime;
use adtb_store::storage::{
    Damage, HeldBy, MapPoint, MarkFailure, Ordered, Orders, PageError, Pager, Pid, Quarantine,
};
use adtb_store::storage::{Holder, Pageless, Phase};

use super::class::Met;
use super::schema::Rel;
use super::verify::Found;
use super::{Database, Error, Text};

/// What made a call fail as quarantined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum By {
    /// The call met damage.
    Met,
    /// An index finding of the call refused it.
    Found,
    /// A mark refused the call.
    Admitted,
    /// The transactions layer failed once the database was marked.
    Transactions,
}

/// A failure of the write path that [`Mapping::fail`] has mapped.
#[derive(Debug)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct Mapped(Error);

impl Mapped {
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn error(&self) -> &Error {
        &self.0
    }

    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn into_error(self) -> Error {
        self.0
    }

    /// Returns `e` as if [`Mapping::fail`] had mapped it to itself.
    #[cfg(test)]
    pub(crate) fn unmapped_for_test(e: Error) -> Mapped {
        Mapped(e)
    }
}

impl Error {
    /// Returns the failure of a call that a mark of `object` refuses.
    pub(crate) fn admitted(object: Quarantine) -> Error {
        Error::Quarantined {
            objects: BTreeMap::from([(object, None)]),
            by: By::Admitted,
        }
    }
}

/// Returns `objects` named by `name`, each mark that holds only in memory named with why, in
/// ascending byte order of the names, separated by `, `.
pub(crate) fn named(
    objects: &BTreeMap<Quarantine, Option<MarkFailure>>,
    name: impl Fn(Quarantine) -> String,
) -> String {
    let mut names: Vec<String> = objects
        .iter()
        .map(|(object, failed)| match failed {
            Some(e) => format!("{} (the mark holds only in memory: {e})", name(*object)),
            None => name(*object),
        })
        .collect();
    names.sort_unstable();
    names.join(", ")
}

/// Returns what the damage of the page a failure met marks, once the damage recorded is mapped:
/// nothing for a page the device failed to read.
pub(crate) fn marked_by<R: Runtime>(pager: &Pager<R>, met: PageError) -> BTreeSet<Quarantine> {
    match met.damage {
        Damage::Unreadable => BTreeSet::new(),
        _ => pager.marked_to(met.pid).unwrap_or_default(),
    }
}

/// What a call reads and writes, by constructor.
#[derive(Debug, Default)]
pub(super) struct Touched {
    reads: BTreeSet<(RelId, u32)>,
    writes: BTreeSet<(RelId, u32)>,
    /// The constructors a write stores a row into, whose references it checks.
    fills: BTreeSet<(RelId, u32)>,
    /// The relations a write may take a row or a constructor from.
    removes: BTreeSet<RelId>,
}

impl Touched {
    pub(super) fn wrote(&self) -> bool {
        !self.writes.is_empty()
    }

    /// Returns whether a write stored a row of a relation `of` holds.
    pub(super) fn wrote_any(&self, of: impl Fn(RelId) -> bool) -> bool {
        self.writes.iter().any(|(r, _)| of(*r))
    }
}

/// Returns the type of the elements of a set of type `ty`.
fn element(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Set(e) => Some(e),
        _ => None,
    }
}

impl<R: Runtime> Database<R> {
    /// Returns what holds the damaged page `pid` once the database runs, `None` when the walk is
    /// incomplete and found no holder.
    ///
    /// Precondition: the calling thread holds no page latch.
    pub(crate) fn holders(&self, pid: Pid) -> Option<BTreeSet<Holder>> {
        self.holders_each(&BTreeSet::from([pid]))
            .remove(&pid)
            .flatten()
    }

    /// Returns what holds each damaged page of `pids` once the database runs, from one walk of
    /// every structure.
    ///
    /// Precondition: the calling thread holds no page latch.
    fn holders_each(&self, pids: &BTreeSet<Pid>) -> HeldBy {
        self.structures
            .holders(&self.pager, &self.session.txns, pids, Phase::Running)
    }

    /// Returns the name a client sees of `object`.
    pub(crate) fn quarantined_name(&self, object: Quarantine) -> String {
        self.structures.client_name(object)
    }

    /// Map at `at` the damage recorded and not yet mapped, setting each mark under the
    /// serialization lock. Returns each object whose mark holds only in memory, with why.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    fn map_damage(&self, at: &MapPoint) -> BTreeMap<Quarantine, MarkFailure> {
        self.unlocked();
        self.pager.map_at(at, |pids| self.holders_each(pids), self)
    }

    /// Returns the guard of an API call or a background pass, which maps the damage recorded and
    /// not yet mapped when it drops, whatever the call or pass returned.
    pub(crate) fn mapping(&self) -> Mapping<'_, R> {
        Mapping {
            db: self,
            at: MapPoint::pass(),
            refused_whole: AtomicBool::new(false),
        }
    }

    /// Map the damage recorded and not yet mapped for a commit, so that a mark its damage sets
    /// stops the commit. Leave out a record whose last mapping was incomplete; damage the walks
    /// detect marks nothing of its own until a later mapping maps its record.
    ///
    /// Precondition: the calling thread holds no page latch, and the serialization lock that
    /// `ordered` witnesses.
    pub(super) fn map_committing(&self, ordered: Ordered<'_>) {
        self.unlatched();
        self.pager
            .map_committing(|pids| self.holders_each(pids), ordered);
    }

    /// Panic, in debug builds, if the calling thread holds a page latch.
    fn unlatched(&self) {
        let latched = self.pager.latched_here();
        assert!(
            latched == 0,
            "damage is mapped while this thread latches {latched} pages"
        );
    }

    /// Panic, in debug builds, if the calling thread holds a page latch or the serialization lock.
    fn unlocked(&self) {
        self.unlatched();
        assert!(
            !ranks::SERIALIZER.held_here(),
            "damage is mapped under the serialization lock"
        );
    }

    /// Returns the holder of the pages of index `id` and its history tree.
    pub(crate) fn index_holder(&self, id: IndexId) -> Option<Holder> {
        let r = self
            .rels
            .values()
            .find(|r| r.indexes.iter().any(|(i, _)| *i == id))?;
        let owner = self.bindings.indexes().get(&id)?.index.tree().owner();
        Some(index_holder(&self.schema, r.id, owner))
    }

    /// Returns the holder of the index whose tree is owned by `owner`, `None` when no index of
    /// the database has it.
    fn tree_holder(&self, owner: u32) -> Option<Holder> {
        let indexes = self.bindings.indexes();
        let (id, _) = indexes
            .iter()
            .find(|(_, i)| i.index.tree().owner() == owner)?;
        self.index_holder(*id)
    }

    /// Set what `fault` on `holder` marks, adding each mark that failed to `failed`. Returns the
    /// objects marked, none when the fault would hold a mark for an open only.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    fn mark_pageless(
        &self,
        fault: Pageless,
        holder: Holder,
        failed: &mut BTreeMap<Quarantine, MarkFailure>,
    ) -> BTreeSet<Quarantine> {
        self.unlocked();
        let mut objects = BTreeSet::new();
        let finding = self.pager.map_pageless(fault, holder, self);
        let Ok(marked) = finding else {
            return objects;
        };
        for (object, marked) in marked {
            objects.insert(object);
            if let Err(e) = marked {
                failed.insert(object, e);
            }
        }
        objects
    }

    /// Returns the name a client sees of `objects`, each mark that holds only in memory named
    /// with why.
    pub(crate) fn quarantined_names(
        &self,
        objects: &BTreeMap<Quarantine, Option<MarkFailure>>,
    ) -> String {
        named(objects, |object| self.quarantined_name(object))
    }

    /// Returns `e` as [`detail`](super::detail) reads it, a quarantined failure naming its
    /// objects as a client sees them.
    pub(crate) fn detail(&self, e: &Error) -> String {
        super::broken::detail_naming(e, |object| self.quarantined_name(object))
    }

    /// Fail if the open is still unarmed once the failed read is attempted again.
    fn admit_armed(&self) -> Result<(), Error> {
        match self.pager.rearm() {
            Some(why) => Err(Error::Unarmed(why)),
            None => Ok(()),
        }
    }

    /// Returns the refusal of a call on an armed database quarantined whole, as
    /// [`Mapping::fail`] maps it, reading and mapping nothing. `None` while the open is unarmed
    /// or the database is not quarantined whole.
    pub(crate) fn refused_whole(&self) -> Option<Mapped> {
        let refused = self.pager.unarmed().is_none() && self.pager.database_marked();
        refused.then(|| Mapped(Error::admitted(Quarantine::Database)))
    }

    /// Fail if the open is unarmed or the database is quarantined, attempting the failed read of
    /// an unarmed open once more first.
    pub(crate) fn admit_database(&self) -> Result<(), Error> {
        self.admit_armed()?;
        if self.pager.database_marked() {
            return Err(Error::admitted(Quarantine::Database));
        }
        Ok(())
    }

    /// Fail if the open is unarmed, or vacuum of `rel` would write a quarantined constructor heap
    /// or index.
    pub(super) fn admit_vacuum(&self, rel: &Rel) -> Result<(), Error> {
        self.admit_armed()?;
        let marks = self.pager.quarantined();
        let heaps = rel
            .ctors
            .iter()
            .map(|c| Quarantine::Heap(self.bindings.heaps()[&c.heap].heap.id().get()));
        let indexes = rel
            .indexes
            .iter()
            .map(|(id, _)| Quarantine::Index(self.bindings.indexes()[id].index.tree().owner()));
        for object in std::iter::once(Quarantine::Database)
            .chain(heaps)
            .chain(indexes)
        {
            if marks.contains(&object) {
                return Err(Error::admitted(object));
            }
        }
        Ok(())
    }

    /// Fail if a constructor heap of `rel` is quarantined. The database's own mark plays no part.
    pub(crate) fn admit_heaps(&self, rel: RelId) -> Result<(), Error> {
        let marks = self.pager.quarantined();
        for c in &self.rels[&rel].ctors {
            let object = Quarantine::Heap(self.bindings.heaps()[&c.heap].heap.id().get());
            if marks.contains(&object) {
                return Err(Error::admitted(object));
            }
        }
        Ok(())
    }

    /// Fail if a row of `rel` cannot be written: the database, a constructor heap or an index of
    /// `rel` is quarantined. A key spans the sum, so a mark on any constructor counts.
    pub(crate) fn admit_relation(&self, rel: RelId) -> Result<(), Error> {
        self.admit_vacuum(&self.rels[&rel])
    }

    /// Fail if the items of `text` read a quarantined constructor relation, write one a
    /// quarantined index covers, or the database is quarantined. Their plans and the values of
    /// their parameters play no part.
    pub(super) fn admit(&self, text: &Text<'_>) -> Result<(), Error> {
        let marks = self.pager.quarantined();
        if marks.is_empty() || text.items.is_empty() {
            return Ok(());
        }
        let mut touched = Touched::default();
        for &t in text.items.iter() {
            self.walk(text.terms, t, &mut touched);
        }
        self.admit_touched(&marks, touched)
    }

    /// Fail if `written`, the write set of a committing transaction, is one
    /// [`Database::admit_touched`] refuses. What the transaction only read plays no part.
    ///
    /// Precondition: the commit record of the transaction is written before the calling thread
    /// lets go of the serialization lock that `_ser` witnesses.
    pub(super) fn admit_commit(&self, _ser: &Serializer, written: Touched) -> Result<(), Error> {
        if written.writes.is_empty() || !self.pager.any_quarantined() {
            return Ok(());
        }
        self.admit_touched(&self.pager.quarantined(), written)
    }

    /// Fail if `touched` reads a quarantined constructor relation, writes one a quarantined index
    /// covers, its checks read a quarantined constructor relation, or the database is
    /// quarantined.
    fn admit_touched(
        &self,
        marks: &BTreeSet<Quarantine>,
        mut touched: Touched,
    ) -> Result<(), Error> {
        self.admit_database()?;
        self.follow_writes(&mut touched);
        self.follow_checks(&mut touched);
        let marked = |object: Quarantine| {
            if marks.contains(&object) {
                Err(Error::admitted(object))
            } else {
                Ok(())
            }
        };
        for (r, c) in &touched.reads {
            if let Some(ctor) = self.rels.get(r).and_then(|rel| rel.ctors.get(*c as usize)) {
                marked(Quarantine::Heap(
                    self.bindings.heaps()[&ctor.heap].heap.id().get(),
                ))?;
            }
        }
        for (r, c) in &touched.writes {
            let Some(rel) = self.rels.get(r) else {
                continue;
            };
            for (id, ix) in &rel.indexes {
                if ix.desc.ctors.contains(c) {
                    marked(Quarantine::Index(
                        self.bindings.indexes()[id].index.tree().owner(),
                    ))?;
                }
            }
        }
        Ok(())
    }

    /// Add to `written` what the statement of `o` wrote into the file.
    pub(super) fn record_written(&self, written: &mut Touched, o: &super::Wrote) {
        for &(r, c) in o.inserted.keys().filter(|(r, _)| self.rels.contains_key(r)) {
            written.fills.insert((r, c));
            written.writes.insert((r, c));
        }
        for &(r, c) in o.deleted.keys().filter(|(r, _)| self.rels.contains_key(r)) {
            written.removes.insert(r);
            written.writes.insert((r, c));
        }
    }

    /// Add what term `root` of `terms`, a normal form with every function inlined, reads and writes.
    fn walk(&self, terms: &Terms, root: Tm, out: &mut Touched) {
        let mut seen = BTreeSet::new();
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            if !seen.insert(t) {
                continue;
            }
            let kind = terms.kind(t);
            self.term_facts(terms, kind, out);
            stack.extend(kind.children());
        }
    }

    fn term_facts(&self, terms: &Terms, kind: &Kind, out: &mut Touched) {
        match kind {
            Kind::Rel(r, set) | Kind::Transition(_, r, set) => {
                self.add_reads(*r, set.as_ref(), out);
            }
            Kind::Deref { key, .. } => {
                if let Ty::Key { rel, ctors } = terms.ty(*key) {
                    self.add_reads(self.schema.declared(*rel), ctors.committed(), out);
                }
            }
            Kind::Insert(r, rows) | Kind::Upsert { rel: r, rows, .. } => {
                self.add_fills(*r, element(terms.ty(*rows)), out);
                if kind.is_upsert() {
                    out.removes.insert(*r);
                }
            }
            Kind::Delete(r, rows) => {
                self.add_writes(*r, element(terms.ty(*rows)), out);
                out.removes.insert(*r);
            }
            Kind::Replace(r, rows, f) => {
                self.add_writes(*r, element(terms.ty(*rows)), out);
                match terms.ty(*f) {
                    Ty::Fn(_, new) => self.add_fills(*r, Some(&**new), out),
                    _ => self.add_fills(*r, None, out),
                }
                out.removes.insert(*r);
            }
            Kind::Rejects { into, .. } => self.add_fills(*into, None, out),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }

    fn add_reads(&self, r: RelId, set: Option<&CtorSet>, out: &mut Touched) {
        match set {
            Some(set) => out.reads.extend(set.iter().map(|c| (r, *c))),
            None => {
                if let Some(rel) = self.rels.get(&r) {
                    out.reads
                        .extend(rel.all_ctors().into_iter().map(|c| (r, c)));
                }
            }
        }
    }

    /// Add a write into `r` of rows of type `row`: into its constructors, else into every
    /// constructor of `r`.
    fn add_writes(&self, r: RelId, row: Option<&Ty>, out: &mut Touched) {
        match row {
            Some(Ty::Data {
                ctors: Some(set), ..
            }) => out.writes.extend(set.iter().map(|c| (r, *c))),
            _ => {
                if let Some(rel) = self.rels.get(&r) {
                    out.writes
                        .extend(rel.all_ctors().into_iter().map(|c| (r, c)));
                }
            }
        }
    }

    /// Add a write of rows of type `row` into `r` as [`Database::add_writes`] does, whose
    /// references are checked.
    fn add_fills(&self, r: RelId, row: Option<&Ty>, out: &mut Touched) {
        let mut one = Touched::default();
        self.add_writes(r, row, &mut one);
        out.fills.extend(one.writes.iter().copied());
        out.writes.append(&mut one.writes);
    }

    /// Add what the checks of the writes in `out` read: the sum whose one key a written row must
    /// not repeat, the targets of the references of a row it stores, and the referrers of a row
    /// it removes, with the writes their `on delete` actions make.
    fn follow_writes(&self, out: &mut Touched) {
        let mut removed: Vec<RelId> = out.removes.iter().copied().collect();
        while let Some(target) = removed.pop() {
            for rel in self.rels.values() {
                self.follow_referrers(rel, target, out, &mut removed);
            }
        }
        for (r, c) in out.writes.clone() {
            let Some(rel) = self.rels.get(&r) else {
                continue;
            };
            out.reads
                .extend(rel.all_ctors().into_iter().map(|d| (r, d)));
            if out.fills.contains(&(r, c))
                && let Some(ctor) = rel.ctors.get(c as usize)
            {
                for f in &ctor.refs {
                    self.add_reads(f.target, f.ctors.as_ref(), out);
                }
            }
        }
    }

    fn follow_referrers(
        &self,
        rel: &Rel,
        target: RelId,
        out: &mut Touched,
        removed: &mut Vec<RelId>,
    ) {
        for (c, ctor) in (0u32..).zip(&rel.ctors) {
            for f in ctor.refs.iter().filter(|f| f.target == target) {
                out.reads.insert((rel.id, c));
                let written = match f.action {
                    OnDelete::Restrict => None,
                    OnDelete::Cascade | OnDelete::Clear => Some(c),
                    OnDelete::Retag(to, _) => Some(to),
                };
                if let Some(to) = written {
                    out.writes.insert((rel.id, c));
                    out.writes.insert((rel.id, to));
                    if !matches!(f.action, OnDelete::Cascade) {
                        out.fills.insert((rel.id, to));
                    }
                    if out.removes.insert(rel.id) {
                        removed.push(rel.id);
                    }
                }
            }
        }
    }

    /// Add what the constraint checks the writes in `out` trigger read.
    fn follow_checks(&self, out: &mut Touched) {
        let relations: BTreeSet<RelId> = out.writes.iter().map(|(r, _)| *r).collect();
        let mut reads = Touched::default();
        for d in self
            .denials
            .iter()
            .filter(|d| !d.reads.is_disjoint(&relations))
        {
            for (delta, _) in &d.deltas {
                let triggered = delta.trigger.is_none()
                    || delta
                        .inputs
                        .iter()
                        .any(|i| i.ctors.iter().any(|c| out.writes.contains(&(i.rel, *c))));
                if triggered {
                    self.walk(&self.program, delta.term(), &mut reads);
                }
            }
        }
        out.reads.append(&mut reads.reads);
    }

    /// Returns the catalog a plan chooses its probes from now, with no quarantined index, or
    /// `None` when that is the whole catalog. A key lookup goes on naming its key index, and the
    /// store answers it from the heaps while the index is quarantined.
    pub(super) fn usable_catalog(&self) -> Option<Cow<'_, Catalog>> {
        let quarantined = self.quarantined_indexes();
        if quarantined.is_empty() {
            return None;
        }
        let mut catalog = (*self.catalog).clone();
        catalog.retain_indexes(|i| !quarantined.contains(&i.id));
        Some(Cow::Owned(catalog))
    }

    /// Returns the catalog's indexes that are quarantined now.
    pub(super) fn quarantined_indexes(&self) -> BTreeSet<IndexId> {
        let marks = self.pager.quarantined();
        if !marks.iter().any(|m| matches!(m, Quarantine::Index(_))) {
            return BTreeSet::new();
        }
        self.bindings
            .indexes()
            .iter()
            .filter(|(_, stored)| marks.contains(&Quarantine::Index(stored.index.tree().owner())))
            .map(|(id, _)| *id)
            .collect()
    }
}

/// The mapping point of an API call or a background pass. It alone maps the damage recorded
/// mid-session and builds a [`Mapped`] failure. Dropping it ends the call or pass, mapping
/// nothing once the call or pass failed because the database is quarantined whole.
///
/// Precondition: the thread that drops it holds no page latch and not the serialization lock.
pub(crate) struct Mapping<'d, R: Runtime> {
    db: &'d Database<R>,
    at: MapPoint,
    refused_whole: AtomicBool,
}

impl<R: Runtime> Mapping<'_, R> {
    /// Returns `e` once the damage recorded is mapped, a failure on a damaged page turned into
    /// the failure naming what its damage quarantines, and a failure of the transactions layer
    /// other than a closed pager into the failure naming the database once the database is
    /// marked. An orphan entry marks
    /// its index, and a row absent from a heap marks what a damaged page of that heap marks. An
    /// I/O failure stays as it is. A `Blocked` maps nothing, and nor does the refusal of a
    /// database quarantined whole, here or when this mapping point drops.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    pub(crate) fn fail(&self, e: Error) -> Mapped {
        if let Error::Blocked { .. } = e {
            return Mapped(e);
        }
        if let Error::Quarantined {
            objects,
            by: By::Admitted,
        } = &e
            && objects.contains_key(&Quarantine::Database)
        {
            self.refused_whole.store(true, Ordering::Relaxed);
            return Mapped(e);
        }
        let mut failed = self.db.map_damage(&self.at);
        let quarantined_as =
            |objects: &BTreeSet<Quarantine>, failed: &BTreeMap<_, _>, by| Error::Quarantined {
                objects: objects
                    .iter()
                    .map(|o| (*o, failed.get(o).copied()))
                    .collect(),
                by,
            };
        Mapped(match (e.class(), e.met()) {
            (Class::Damage, Some(Met::Page(p))) => {
                let objects = marked_by(&self.db.pager, p);
                if objects.is_empty() {
                    e
                } else {
                    quarantined_as(&objects, &failed, By::Met)
                }
            }
            (Class::Damage, Some(Met::Absent(holder))) => {
                let objects = self.db.mark_pageless(Pageless::Absent, holder, &mut failed);
                if objects.is_empty() {
                    e
                } else {
                    quarantined_as(&objects, &failed, By::Met)
                }
            }
            (Class::Found, Some(Met::Orphan(index))) => match self.db.tree_holder(index) {
                Some(holder) => {
                    let objects = self
                        .db
                        .mark_pageless(Pageless::Finding, holder, &mut failed);
                    quarantined_as(&objects, &failed, By::Found)
                }
                None => e,
            },
            (Class::Transactions, _)
                if matches!(e, Error::Transactions(t) if t != crate::mvcc::Error::Closed)
                    && self.db.pager.database_marked() =>
            {
                quarantined_as(
                    &BTreeSet::from([Quarantine::Database]),
                    &failed,
                    By::Transactions,
                )
            }
            (
                Class::Retry
                | Class::Reject
                | Class::Damage
                | Class::Found
                | Class::Transactions
                | Class::Refused
                | Class::Checker
                | Class::Suspended,
                Some(Met::Page(_) | Met::Orphan(_) | Met::Transactions(_) | Met::Absent(_)) | None,
            ) => e,
        })
    }

    /// Mark the index whose tree is owned by `owner`, which holds an entry naming no version.
    /// Returns a finding for each mark that holds only in memory.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    pub(crate) fn orphaned(&self, owner: u32) -> Vec<Found> {
        let mut failed = BTreeMap::new();
        if let Some(holder) = self.db.tree_holder(owner) {
            self.db
                .mark_pageless(Pageless::Finding, holder, &mut failed);
        }
        self.only_in_memory(failed)
    }

    /// Mark the index of each `Order`, `Orphan` or `Missing` finding of `found`. Returns a
    /// finding for each mark that holds only in memory.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    pub(crate) fn findings(&self, found: &BTreeSet<Found>) -> Vec<Found> {
        self.db.unlocked();
        let mut failed = BTreeMap::new();
        for f in found {
            if let Found::Order { index, .. }
            | Found::Orphan { index, .. }
            | Found::Missing { index, .. } = f
                && let Some(holder) = self.db.index_holder(IndexId::from_raw(*index))
            {
                self.db
                    .mark_pageless(Pageless::Finding, holder, &mut failed);
            }
        }
        self.only_in_memory(failed)
    }

    /// End the call or pass: map the damage recorded and not yet mapped. Returns a finding for
    /// each mark that holds only in memory.
    ///
    /// Precondition: the calling thread holds no page latch and not the serialization lock.
    pub(crate) fn end(&self) -> Vec<Found> {
        self.only_in_memory(self.db.map_damage(&self.at))
    }

    fn only_in_memory(&self, failed: BTreeMap<Quarantine, MarkFailure>) -> Vec<Found> {
        failed
            .into_iter()
            .map(|(object, e)| {
                Found::structure(format!(
                    "the mark of {} holds only in memory: {e}",
                    self.db.quarantined_name(object)
                ))
            })
            .collect()
    }

    /// Returns the refusal [`admit_database`](Database::admit_database) gives, as
    /// [`fail`](Mapping::fail) maps it, without mapping the damage recorded. `None` when the
    /// database is not quarantined.
    pub(crate) fn refusal(&self) -> Option<Mapped> {
        self.db.admit_database().err().map(Mapped)
    }
}

impl<R: Runtime> Drop for Mapping<'_, R> {
    fn drop(&mut self) {
        if !std::thread::panicking() && !self.refused_whole.load(Ordering::Relaxed) {
            self.db.map_damage(&self.at);
        }
    }
}

impl<R: Runtime> Orders for Database<R> {
    /// Run `f` under one hold of the serialization lock.
    ///
    /// Postconditions: a commit record written after a mark `f` sets was checked against it, and
    /// a commit whose check missed the mark has its record in the log already.
    fn ordered<T>(&self, f: impl FnOnce(Ordered<'_>) -> T) -> T {
        let mut ser = self.session.ser.lock(&self.rt);
        f(ser.ordered())
    }
}

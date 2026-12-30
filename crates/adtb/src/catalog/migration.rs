use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use adtb_lang::ast::{MigrationFile, OperatorKind};
use adtb_lang::check::Compiled;
use adtb_lang::depends;
use adtb_lang::evolve::{self, Code, Migrated, Recorded, Resolved, RowMap, Source};
use adtb_lang::ids::Rule;
use adtb_lang::kernel;
use adtb_lang::limit::Account;
#[cfg(test)]
use adtb_lang::limit::Purse;
use adtb_lang::norm::{self, NormalProgram, Root};
use adtb_lang::parse::{Options, parse_migration};
use adtb_lang::schema::{Schema, Stage};
use adtb_lang::signature::replay_one;
use adtb_lang::textual::{self, Form, key_names};
use adtb_lang::translate::operator_text;
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::catalog::Judged;
use crate::delta::Refusal;
use crate::delta::{self, AdmissionError};
use crate::exec::{self, conv, from_stored_row};
use crate::key::{CtorId, Value};
use crate::mvcc::{Scope, Transactions};
use crate::plan::{self, HeapId, repr};
use crate::runtime::Runtime;
use adtb_store::storage::{Pager, Stamp};

use super::admit::{self, Indexing};
use super::audit::Author;
use super::grants::{Dormant, Grantees};
use super::history::{Rebuilding, key_indexes};
use super::hosts::classify;
use super::ids::{CatConstraintId, CatIndexId, stored, type_ctor_id};
use super::indexed::Indexes;
use super::readers::unique_ids;
use super::roots::RootsRow;
use super::rows::StoredRow;
use super::steps::Stepped;
use super::{
    Broken, Built, CatCtorId, CatRelId, Catalog, Change, Checked, Codec, Data, Error, GrantOf,
    Hash, IndexSpec, Migrating, MigrationRow, Readers, Snapshot, change, ctor_count, ctor_id,
    ctor_index, ctor_relations, delete_keyed, element_types, heap_root, index_keys, indexes,
    micros, moved, oplog, pending, planned, read, refusal, rel_id, relation, row_key, row_type,
    rows, steps, validate,
};

/// The catalog a migration leaves.
struct MigratedTo {
    catalog: Catalog,
    /// Each dormant row it writes.
    dormant: Vec<Dormant>,
    /// The stamps of its `Commit` row and of its ledger descriptor, of those it writes.
    stamps: Vec<Stamp>,
}

/// What a refusal of a constraint a file holds, and an earlier build admitted, says beside why.
pub(crate) const UNJUDGED: &str = "no page is damaged, but rows may break the constraint: once `retire bundle` has retired each live bundle, a log ending with a migration that drops or restates it opens the file, and `adtb verify` and `adtb dump` read it";

/// Returns the refusal of each constraint and check of `compiled`, whose normal program is
/// `normal`, without an index-bounded incremental check over `over`; `None` when it has no normal
/// program or judging one fails.
fn unadmitted<E>(
    compiled: &Compiled,
    normal: Result<NormalProgram, E>,
    over: &plan::Catalog,
) -> Option<Vec<Refusal>> {
    delta::refusals(compiled.committed(), &normal.ok()?, over).ok()
}

impl Catalog {
    /// Apply `text`, the migration numbered one past the schema's version, as one transaction:
    /// map the rows of every relation it changes, create the heaps and indexes the new schema
    /// stores them in, write the catalog rows of the new version, and keep its text. Returns once
    /// the migration is durable.
    ///
    /// Fail with [`Error::Refused`], changing nothing, if the migration does not apply to the
    /// schema or if a constraint of the result has no index-bounded incremental check. Fail with
    /// [`Error::RefusedBy`], changing nothing and naming the first operator the data refuses, if
    /// the data contradicts an operator: a constructor or relation it removes holds rows, a
    /// unique or key it adds finds a duplicate, a constructor it disables holds rows, a fill,
    /// routing or index expression faults on a row, or a constraint or check it adds, or one
    /// reading a relation it rewrites, has violating rows in the final state. A violation of a
    /// declaration the migration adds names the operator that adds it; any other names the first
    /// operator whose step maps rows, or else the first operator. Fail with
    /// [`Error::Internal`] when admitting or validating a constraint breaks a guarantee of the
    /// checker. On any other failure the transaction is aborted, and the catalog must be opened
    /// again.
    ///
    /// Fail with [`Error::Refused`], changing nothing, if the migration adds a grant to a role
    /// `catalog::roles` does not hold. Write, in the migration's transaction, the `Log` rows of
    /// `catalog::grants` for the grants the migration adds, changes and removes.
    ///
    /// Precondition: no `write::Database` holds the page of id counters.
    ///
    /// Postcondition: [`Catalog::open`] after a crash finds either the whole migration or
    /// nothing of it, and no page of the structures the migration replaced or created but did not
    /// commit.
    ///
    /// Write, in the migration's transaction, one `SchemaOp` row of `catalog::audit` per
    /// operator, naming `author`, and, when it rewrites a row of a user relation, its `Commit` row,
    /// which its commit stamps with its position.
    pub(crate) fn migrate_by<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        text: &str,
        account: &mut Account<'_>,
        author: Author<'_>,
    ) -> Result<(), Error> {
        self.migrate_with(pager, txns, text, Grantees::Refuse, account, Some(author))
            .map(|_| ())
    }

    /// Apply `text` as [`Catalog::migrate_by`] does, writing no row of `catalog::audit`.
    #[cfg(test)]
    pub(crate) fn migrate<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        text: &str,
    ) -> Result<(), Error> {
        let account = &mut Account::of_new(Purse::none());
        self.migrate_with(pager, txns, text, Grantees::Refuse, account, None)
            .map(|_| ())
    }

    /// Apply `text` as [`Catalog::migrate`] does, except that a grant to a role
    /// `catalog::roles` does not hold is applied with a dormant row and no constraint is judged:
    /// the rows come after. Returns each dormant row written, those of the grants of the source that
    /// had no row first among them.
    ///
    /// Precondition: no `write::Database` holds the page of id counters.
    pub(crate) fn replay<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        text: &str,
    ) -> Result<Vec<Dormant>, Error> {
        let account = &mut Account::of_stored();
        self.migrate_with(pager, txns, text, Grantees::Dormant, account, None)
    }

    /// Replay `text` as [`Catalog::replay`] does, a grant of `held`, by grantee, privilege and
    /// target, applied with a dormant row whether or not its role exists.
    pub(crate) fn replay_holding<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        text: &str,
        held: &BTreeSet<GrantOf>,
    ) -> Result<Vec<Dormant>, Error> {
        self.held.clone_from(held);
        let replayed = self.replay(pager, txns, text);
        self.held.clear();
        replayed
    }

    fn migrate_with<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        text: &str,
        grantees: Grantees,
        account: &mut Account<'_>,
        author: Option<Author<'_>>,
    ) -> Result<Vec<Dormant>, Error> {
        let change = Change::begin(pager, txns, Scope::Every)?.mark(self.root)?;
        let before = (self.source.grants.clone(), self.sequences);
        let applied = self.apply(&change, text, grantees, account, author);
        let MigratedTo {
            catalog: c,
            dormant,
            stamps: stamp,
        } = match applied {
            Ok(applied) => applied,
            Err(e) => {
                (self.source.grants, self.sequences) = before;
                return Err(change.fail(self, e));
            }
        };
        let sequences = c.sequences;
        if let Some(m) = c.source.log().last() {
            change.migrating(m.number());
        }
        let gone = match pager.any_quarantined() {
            true => self.marks_gone_in(&c),
            false => BTreeSet::new(),
        };
        let release = match pager.releasing(&gone) {
            Ok(release) => release,
            Err((mark, _)) => {
                (self.source.grants, self.sequences) = before;
                return Err(change.fail(self, self.structures().refusal(mark)));
            }
        };
        let landed =
            match change.commit_naming(self.root, release, &stamp, |r| r.sequences = sequences) {
                Ok(landed) => landed,
                Err(e) => {
                    (self.source.grants, self.sequences) = before;
                    return Err(e);
                }
            };
        let grown = c.holds_every(self);
        *self = c;
        if let Some(ledger) = self.ledger.as_ref().filter(|_| !stamp.is_empty()) {
            ledger.landed(pager.rt());
        }
        self.end_grown(pager, txns, landed, grown);
        Ok(dormant)
    }

    /// Returns the catalog `text` migrates this one to in the transaction of `change`, each
    /// dormant row it writes, and the stamps of its `Commit` row, when it writes one, and of its
    /// ledger descriptor, when it writes audit rows. First give
    /// each grant of the source with no row its row, and allocate the page of id counters when a
    /// grant needs an id and the catalog has none: the change commits both or neither with the
    /// migration.
    fn apply<R: Runtime>(
        &mut self,
        change: &Change<'_, R>,
        text: &str,
        grantees: Grantees,
        account: &mut Account<'_>,
        author: Option<Author<'_>>,
    ) -> Result<MigratedTo, Error> {
        let m = change.writes();
        let unrecorded = self.source.grants.iter().any(|g| g.row.is_none());
        if unrecorded && self.sequences().is_none() {
            self.sequences = self.counter_page(m.pager)?;
        }
        let mut dormant = self.record_in(m)?;
        let refused = |why: Vec<String>| Err(Error::Refused(why));
        let file = match parse_migration(text, Options::default()).ok() {
            Ok(f) => f,
            Err(ds) => return refused(ds.into_iter().map(|d| d.message).collect()),
        };
        let new = account.is_new();
        let held = self.source.clone();
        let record = || self.source.record(&file, text, new);
        let Migrated {
            source: next,
            compiled,
            recorded,
        } = match account.pay(move || drop(held.check_new()), record) {
            Ok(migrated) => migrated,
            Err(f) => {
                let evolve::Failed::Refused(r) = &f else {
                    return Err(refusal(f, Error::Refused));
                };
                let operator = operator_text(text, &file.operators[r.blamed()]);
                return Err(refusal(f, |why| Error::RefusedBy { operator, why }));
            }
        };
        admit::bounded(compiled.schema())?;
        if next.grants.iter().any(|g| g.row.is_none()) && self.sequences().is_none() {
            self.sequences = self.counter_page(m.pager)?;
        }
        let operators = match recordable(&next, &compiled, &recorded, &file) {
            Ok(ops) => oplog::LOG.rows(ops),
            Err(why) => return Err(refused_at(&file, text, why)),
        };
        let next = Checked::new(next, compiled)?;
        let stepped = steps::stepped(recorded.steps(), &file, text)?;
        let readers = self.held(&file, text, &next, &stepped)?;
        let Judged { compiled, texts } = readers.checking(next.judged());
        let old = self.checking();
        let changed = depends::changed(old, compiled);
        let rewritten = change::rewritten(old.committed(), compiled.committed(), &changed);
        let normal = self.admits(
            Judged { compiled, texts },
            &rewritten,
            account,
            &next.source,
            author.map_or(&[], |a| a.later),
        )?;
        let prepared = Prepared {
            next,
            operators,
            grantees,
            changed,
            normal,
            author,
            judged: account.is_new(),
        };
        let mut to = self.mapped(m, &file, text, &stepped, prepared, &rewritten, readers)?;
        change.reserve(self, to.catalog.next_heap)?;
        dormant.append(&mut to.dormant);
        to.dormant = dormant;
        Ok(to)
    }

    /// Refuse the schema of `compiled`, whose index element texts are `texts`, when
    /// a constraint of it has no index-bounded incremental check over the heaps
    /// [`Catalog::heap_ids`] assigns a migration rewriting the relations `rewritten` names, and
    /// its indexes; each reason. Where the migrations `later`, which the open goes on to apply to
    /// `source`, all apply, refuse only for the constraints of the schema they leave. Returns the normal
    /// program of `compiled`. `account` pays for what that costs more than the same of the schema
    /// the catalog holds.
    fn admits(
        &self,
        Judged { compiled, texts }: Judged<'_>,
        rewritten: &BTreeSet<CatRelId>,
        account: &mut Account<'_>,
        source: &Source,
        later: &[String],
    ) -> Result<NormalProgram, Error> {
        let (schema, program) = (compiled.committed(), compiled.program());
        let (held, over) = (self.checking().clone(), self.plan());
        let normal = {
            let held = held.clone();
            account.pay(
                move || drop(norm::new_program(&held)),
                || norm::new_program(compiled),
            )
        };
        let normal = normal.map_err(|e| match e.cause {
            norm::Cause::TooLarge(_) => Error::Refused(vec![e.to_string()]),
            norm::Cause::Stuck(_) | norm::Cause::Invalid(_) => Error::from(Broken::NotNormal(e)),
        })?;
        kernel::validate(schema, program.terms(), &program.body_terms())
            .and_then(|()| kernel::validate(schema, normal.terms(), &normal.roots()))
            .and_then(|()| kernel::validate_normal(schema, normal.terms(), &normal.roots()))
            .map_err(|e| Error::from(Broken::IllTyped(e)))?;
        admit::reports(schema, &normal)?;
        let specs = indexes(schema, texts);
        for spec in specs.values() {
            index_keys(schema, Some(&normal), spec, &self.hosts)?;
        }
        let catalog = self.planned_after(schema, &specs, rewritten)?;
        // The pass before this one is credited with normalising it.
        let admitted = move || drop(unadmitted(&held, norm::program(&held), &over));
        let why = account.pay(admitted, || delta::refusals(schema, &normal, &catalog));
        let why = why.map_err(|e| match e {
            AdmissionError::Broken(b) => Error::from(Broken::Admission(b)),
            AdmissionError::Spent(s) => Error::Refused(vec![s.to_string()]),
            AdmissionError::Exec(c, e) => classify(&format!("constraint {c}"), e, |b| {
                Broken::Admission(delta::Broken::Compile(b))
            }),
        })?;
        // A stored log may add a constraint and drop it later: the schema it ends with is judged
        // where the database opens over it.
        if why.is_empty() || !account.is_new() {
            return Ok(normal);
        }
        let stored = || {
            let held = self.checking();
            unadmitted(held, norm::new_program(held), &self.plan())
        };
        let ends = (!later.is_empty()).then(|| {
            let held = || {
                later.iter().for_each(|_| drop(self.source.check_new()));
                drop(stored());
            };
            account.repeat(held, || self.unadmitted_after(source, later))
        });
        let why = ends.flatten().unwrap_or(why);
        if why.is_empty() {
            return Ok(normal);
        }
        let stored = stored().unwrap_or_default();
        let held = (why.iter()).any(|r| stored.iter().any(|s| s.constraint == r.constraint));
        let why = why.into_iter().map(
            |Refusal {
                 constraint: c,
                 detail,
             }| format!("constraint {c} is not admitted: {detail}"),
        );
        Err(Error::Refused(
            why.chain(held.then(|| UNJUDGED.to_owned())).collect(),
        ))
    }

    /// Returns what [`unadmitted`] does of the schema the migrations `later` leave of `source`;
    /// `None` when one does not apply or charging them runs out.
    fn unadmitted_after(&self, source: &Source, later: &[String]) -> Option<Vec<Refusal>> {
        let to = later.iter().try_fold(source.clone(), |to, text| {
            replay_one(&to, to.version() + 1, text).ok()
        })?;
        let compiled = to.check_new().ok()?;
        let to = Checked::new(to, compiled).ok()?;
        let every = to.schema().ids().relation_ids().map(|(_, id)| id).collect();
        let over = self
            .planned_after(to.schema(), &indexes(to.schema(), &to.texts), &every)
            .ok()?;
        unadmitted(&to.compiled, norm::new_program(&to.compiled), &over)
    }

    /// Returns the planner's description of `schema`, whose indexes are `specs`, once a migration
    /// that rewrites the relations `rewritten` names is built over this catalog.
    fn planned_after(
        &self,
        schema: &Schema,
        specs: &BTreeMap<CatIndexId, IndexSpec>,
        rewritten: &BTreeSet<CatRelId>,
    ) -> Result<plan::Catalog, Error> {
        let heaps: BTreeMap<(RelId, u32), HeapId> = (self.heap_ids(schema, rewritten)?)
            .into_iter()
            .map(|(rc, id)| (rc, HeapId::from_raw(u64::from(id))))
            .collect();
        Ok(planned(schema, specs.values(), &heaps))
    }

    /// Returns the catalog of `next`, the source after migration `file` of `text`, as `m.x`
    /// writes it: the rows of every relation `rewritten` names mapped through `stepped`, the
    /// steps of each of the migration's operators in turn, from the rows the snapshot of `m.hold`
    /// sees, the `Log` rows of its grants and its audit rows; and returns too each dormant grant
    /// row written and the stamps of the audit rows. Judge the constraints last, over every row
    /// the migration leaves, but in a replay none.
    fn mapped<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        file: &MigrationFile,
        text: &str,
        stepped: &Stepped,
        prepared: Prepared<'_>,
        rewritten: &BTreeSet<CatRelId>,
        readers: Readers,
    ) -> Result<MigratedTo, Error> {
        let Prepared {
            next,
            operators,
            grantees,
            changed,
            normal,
            author,
            judged,
        } = prepared;
        let mut data = Data::new();
        for &rid in rewritten {
            let Some(r) = relation(self.schema(), rid) else {
                continue;
            };
            let mut ctors: BTreeMap<CatCtorId, Vec<Vec<Value>>> = (0..ctor_count(self.schema(), r))
                .map(|c| (ctor_id(self.schema(), r, c), Vec::new()))
                .collect();
            for (c, row) in self.rows(&Snapshot::of(m), r)? {
                ctors
                    .get_mut(&ctor_id(self.schema(), r, c))
                    .expect("a constructor of the relation")
                    .push(row);
            }
            data.insert(rid, ctors);
        }
        let carrying = stepped
            .ops()
            .position(|(_, steps)| steps.iter().any(|(s, _)| !s.maps.is_empty()))
            .unwrap_or_default();
        let added = Added::by(self.schema(), stepped);
        let mut before: &Schema = self.schema();
        let mut placed = vec![Rc::new(steps::placed(before, &data))];
        let mut why = Vec::new();
        let mut blamed = None;
        for (k, (op, steps)) in stepped.ops().enumerate() {
            if steps.is_empty() {
                placed.push(placed[k].clone());
                continue;
            }
            let held = why.len();
            for (step, schema) in steps {
                why.extend(self.emptied(m, before, schema, &step.maps, &data)?);
                let moved = match moved::moved(before, schema, &step.maps, &data, &self.hosts) {
                    Ok(m) => m,
                    Err(Error::Refused(w)) => {
                        why.extend(w);
                        change::Moved::default()
                    }
                    Err(e) => return Err(e),
                };
                match change::step(before, schema, &mut data, moved) {
                    Ok(()) => {}
                    Err(Error::Refused(w)) => {
                        return Err(Error::RefusedBy {
                            operator: blamed.unwrap_or_else(|| operator_text(text, op)),
                            why: [why, w].concat(),
                        });
                    }
                    Err(e) => return Err(e),
                }
                before = schema;
            }
            if blamed.is_none() && why.len() > held {
                blamed = Some(operator_text(text, op));
            }
            placed.push(Rc::new(steps::placed(before, &data)));
        }
        let indexing = Indexing::new(self, next.judged(), &readers)?;
        let admitted = match admit::admit(m.pager, next.schema(), rewritten, &indexing, data) {
            Ok(admitted) => Some(admitted),
            Err(Error::Refused(w)) => {
                why.extend(w);
                None
            }
            Err(e) => return Err(e),
        };
        let Some(data) = admitted.filter(|_| why.is_empty()) else {
            return Err(Error::RefusedBy {
                operator: blamed.unwrap_or_else(|| nth_operator(file, text, carrying)),
                why,
            });
        };
        let b = Built {
            next: &next,
            indexing: &indexing,
            data: &data,
            rewritten,
            old: self.objects(),
            new: next.objects(),
            operators: &operators,
        };
        let shared = duplicates(&b)?;
        if !shared.is_empty() {
            let mut why = Vec::new();
            for Shared {
                index: id,
                rows: keys,
                why: w,
            } in shared
            {
                let mut at = None;
                for rows in &keys {
                    let k = match stepped.widened(self.schema(), id, rows, &placed)? {
                        Some(k) => k,
                        None => added.uniques.get(&id).copied().unwrap_or(carrying),
                    };
                    at = Some(at.map_or(k, |a: usize| a.min(k)));
                }
                why.push((at.unwrap_or(carrying), w));
            }
            return Err(refused_at(file, text, why));
        }
        let mut built = self.build(m, &b)?;
        let mut grants = std::mem::take(&mut built.source.grants);
        let named: BTreeSet<String> = file
            .operators
            .iter()
            .filter_map(|op| match &op.kind {
                OperatorKind::Grant(g) => Some(g.to.text.clone()),
                _ => None,
            })
            .collect();
        let refused = self.refuse_option_to_owner(m, &built, &grants);
        let dormant =
            refused.and_then(|()| self.write_grants(m, &built, &mut grants, &named, grantees));
        built.source.grants = grants;
        let dormant = dormant?;
        pending::rewrite(m, &self.roots, &self.readers.stored(), &readers.pending)?;
        built.readers = readers;
        let count = file.operators.len();
        let stamps = built.record_migration(m, self, rewritten, author, count)?;
        let old = self.checking().committed();
        let why = match judged {
            true => built.broken(m, old, rewritten, &changed, &normal)?,
            false => Vec::new(),
        };
        if !why.is_empty() {
            let at = |id| {
                let of = added.constraints.get(&id).copied();
                of.or_else(|| typed_by(self.schema(), stepped, id))
                    .unwrap_or(carrying)
            };
            let why = why.into_iter().map(|(id, w)| (at(id), w));
            return Err(refused_at(file, text, why.collect()));
        }
        Ok(MigratedTo {
            catalog: built,
            dormant,
            stamps,
        })
    }

    /// Returns why the rows `m.x` sees may not be left by the migration from `old`, which writes
    /// rows of the catalog and of the relations `rewritten` names, each reason with the constraint
    /// it is of. `changed` and `normal` are as [`Catalog::violations`] takes them.
    fn broken<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        old: &Schema,
        rewritten: &BTreeSet<CatRelId>,
        changed: &BTreeSet<Root>,
        normal: &NormalProgram,
    ) -> Result<Vec<(CatConstraintId, String)>, Error> {
        let relations = self.schema().ids().relation_ids();
        let engine = relations.filter(|(r, _)| self.schema().is_engine(*r));
        let written = engine.map(|(_, id)| id).chain(rewritten.iter().copied());
        let mut why = self.violations(m, old, &written.collect(), changed, normal)?;
        why.extend(self.dangling(m, rewritten)?);
        Ok(why)
    }

    /// Returns why `data` refuses the step from `a` to `b`, which moves rows by `maps`, beyond
    /// what its data map refuses: a constructor relation it disables holds rows, or a field holds
    /// a value of a constructor of a type that it disables, or that it drops and no map carries.
    fn emptied<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        a: &Schema,
        b: &Schema,
        maps: &[RowMap],
        data: &Data,
    ) -> Result<Vec<String>, Error> {
        let mut why = Vec::new();
        let ids = a.ids().declared();
        for (r, rid) in ids.relation_ids() {
            let Some(rb) = relation(b, rid) else {
                continue;
            };
            for c in 0..ctor_count(a, r) {
                let cid = ctor_id(a, r, c);
                let Some(k) = ctor_index(b, rb, cid) else {
                    continue;
                };
                if a.stage(r, c) == Stage::Declared || b.stage(rb, k) != Stage::Declared {
                    continue;
                }
                let held = match data.get(&rid) {
                    Some(ctors) => ctors.get(&cid).is_some_and(|rows| !rows.is_empty()),
                    None => self.holds(m, rid, cid)?,
                };
                if held {
                    let rel = a.relation(r);
                    let ctor = &a.ty(rel.elem_def).ctors()[c as usize].name;
                    why.push(format!(
                        "constructor relation {}.{ctor} holds rows; it cannot be disabled",
                        rel.name
                    ));
                }
            }
        }
        for (ac, id) in ids.ctor_ids() {
            let (def, c) = (ac.def(), ac.index());
            let verb = match b.ids().ctor_of(id) {
                Some(bc)
                    if a.value_stage(def, c) != Stage::Declared
                        && b.value_stage(bc.def(), bc.index()) == Stage::Declared =>
                {
                    "disabled"
                }
                None if !carried(maps, def, c) => "removed",
                _ => continue,
            };
            why.extend(self.stored_in(m, a, data, def, c, verb)?);
        }
        Ok(why)
    }

    /// Returns why constructor `c` of type `def` of `schema` cannot be `verb`: each relation a
    /// field of whose rows holds a value of it.
    fn stored_in<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        schema: &Schema,
        data: &Data,
        def: TypeId,
        c: u32,
        verb: &str,
    ) -> Result<Vec<String>, Error> {
        let id = stored(type_ctor_id(schema, def, c));
        let mut why = Vec::new();
        for (r, rid) in schema.ids().relation_ids() {
            let fields: Vec<Vec<(String, Ty)>> = (0..ctor_count(schema, r))
                .map(|k| exec::row(schema, r, k))
                .collect();
            let reached = fields.iter().flatten().any(|(_, t)| schema.reaches(t, def));
            if !reached {
                continue;
            }
            let rows: Vec<StoredRow> = match data.get(&rid) {
                Some(ctors) => ctors
                    .iter()
                    .flat_map(|(&cid, rows)| {
                        let k = ctor_index(schema, r, cid).expect("a constructor of the relation");
                        rows.iter().map(move |row| (k, row.clone()))
                    })
                    .collect(),
                None => match relation(self.schema(), rid) {
                    Some(old) => self.rows(&Snapshot::of(m), old)?,
                    None => continue,
                },
            };
            let held = rows.iter().any(|(k, row)| {
                fields[*k as usize]
                    .iter()
                    .zip(row)
                    .any(|((_, t), v)| holds_ctor(schema, t, v, id))
            });
            if held {
                why.push(format!(
                    "a field of {} holds a value of {}.{}; it cannot be {verb}",
                    schema.relation(r).name,
                    schema.ty(def).name,
                    schema.ty(def).ctors()[c as usize].name
                ));
            }
        }
        Ok(why)
    }

    /// Returns whether the heap of constructor `cid` of relation `rid` holds a row the snapshot
    /// of `m.hold` sees.
    fn holds<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        rid: CatRelId,
        cid: CatCtorId,
    ) -> Result<bool, Error> {
        let Some(r) = relation(self.schema(), rid) else {
            return Ok(false);
        };
        let c = ctor_index(self.schema(), r, cid).expect("a constructor of the relation");
        self.holds_any(&Snapshot::of(m), r, c)
    }

    /// Returns the catalog of `b.next` as transaction `m.x` writes it over this one: a heap for
    /// each constructor relation and an index for each index of the relations `b.rewritten`
    /// names, filled with the rows `b.data` gives them, the structures of every other relation
    /// kept, the roots rows of the replaced structures deleted and those of the new ones
    /// written, and every catalog row that `b.old` holds and the new version does not deleted
    /// and every other one written.
    pub(super) fn build<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        b: &Built,
    ) -> Result<Catalog, Error> {
        let pager = m.pager;
        m.ids_from(self.next_heap);
        let mut next = Catalog {
            source: b.next.source.clone(),
            hash: self.hash.clone(),
            compiled: b.next.compiled.clone(),
            texts: b.next.texts.clone(),
            root: self.root,
            roots: self.roots.clone(),
            heaps: BTreeMap::new(),
            indexes: Indexes::default(),
            keys: b.indexing.keys().clone(),
            next_heap: self.next_heap,
            sequences: self.sequences,
            query_memory: self.query_memory,
            readers: Readers::default(),
            hosts: self.hosts.clone(),
            kept: self.kept.clone(),
            ledger: self.ledger.clone(),
            held: BTreeSet::new(),
            objects: b.next.objects.clone(),
        };
        let old: BTreeMap<(CatRelId, CatCtorId), (RelId, u32)> = self
            .heaps
            .keys()
            .map(|&(r, c)| {
                let id = (rel_id(self.schema(), r), ctor_id(self.schema(), r, c));
                (id, (r, c))
            })
            .collect();
        let mut named = Vec::new();
        let mut gone = Vec::new();
        for (r, c) in ctor_relations(next.schema()) {
            let rid = rel_id(next.schema(), r);
            let cid = ctor_id(next.schema(), r, c);
            if !b.rewritten.contains(&rid) {
                let kept = old
                    .get(&(rid, cid))
                    .unwrap_or_else(|| panic!("relation {rid} keeps constructor {cid}"));
                next.heaps.insert((r, c), self.heaps[kept].clone());
                continue;
            }
            let heap = m.create_heap(row_type(next.schema(), r, c))?;
            named.push(heap_root(rid, cid, &heap));
            next.heaps.insert((r, c), heap);
        }
        for (&(rid, cid), rc) in &old {
            if b.rewritten.contains(&rid) {
                gone.push(heap_root(rid, cid, &self.heaps[rc]));
            }
        }
        let mut indexes = Vec::new();
        for (&id, spec) in b.indexing.specs() {
            let rid = rel_id(next.schema(), spec.relation);
            if !b.rewritten.contains(&rid) {
                let index = self.indexes[&id].index.clone();
                indexes.push((id, b.indexing.over(id, index)));
                continue;
            }
            let index = b.indexing.create(pager, id)?;
            named.push(index.root());
            indexes.push((id, index));
        }
        next.indexes = indexes.into_iter().collect();
        for held in self.indexes.values() {
            if b.rewritten
                .contains(&rel_id(self.schema(), held.spec.relation))
            {
                gone.push(held.root());
            }
        }
        let rebuilding = Rebuilding {
            m,
            old: self.schema(),
            next: next.schema(),
            rewritten: b.rewritten,
            keys: key_indexes(next.schema(), &next.indexes),
        };
        let kept = (self.kept).rebuilt(&rebuilding, &next.heaps, &mut named, &mut gone)?;
        next.kept = kept;
        for (c, key) in b.indexing.fresh() {
            named.push(RootsRow::OrderKey {
                ctor: *c,
                key: key.clone(),
            });
        }
        if let Some(m) = next.source.log().last() {
            named.push(RootsRow::Migration {
                version: m.number(),
                text: m.text().to_string(),
            });
        }
        self.roots.delete(m, &gone)?;
        let named = self.roots.admit(named)?;
        self.roots.insert_all(m, named)?;
        next.insert_all(m, b.data)?;
        if let Some(hash) = self.write_rows(m, &next, b)? {
            next.hash = self.hash.after(hash);
        }
        next.next_heap = m.top.get();
        Ok(next)
    }

    /// Returns the heap id each constructor relation of `schema` has once a migration that
    /// rewrites the relations `rewritten` names is built over this catalog: a kept relation's
    /// heap keeps its id, and every heap of a rewritten one takes the next free id in turn, as
    /// the build draws them.
    fn heap_ids(&self, schema: &Schema, rewritten: &BTreeSet<CatRelId>) -> Result<HeapIds, Error> {
        let old: BTreeMap<(CatRelId, CatCtorId), u32> = self
            .heaps
            .iter()
            .map(|(&(r, c), h)| {
                let id = (rel_id(self.schema(), r), ctor_id(self.schema(), r, c));
                (id, h.id().get())
            })
            .collect();
        let mut next = self.next_heap;
        let mut out = BTreeMap::new();
        for (r, c) in ctor_relations(schema) {
            let rid = rel_id(schema, r);
            let cid = ctor_id(schema, r, c);
            let id = if rewritten.contains(&rid) {
                next += 1;
                next - 1
            } else {
                *old.get(&(rid, cid))
                    .ok_or_else(|| Error::from(Broken::KeptCtor(rid, cid)))?
            };
            out.insert((r, c), id);
        }
        Ok(out)
    }

    /// Write the catalog rows of `next`'s version as `m.x` over this catalog's: delete the stored
    /// row with the key of each row `b.old` holds that `b.new` does not, insert each other row of
    /// `b.new`, and insert the row of its migration. A relation of objects keyed by id
    /// keeps the stored row of each object the version drops, `dropped` set to the version where
    /// it held none, and reads its stored rows only when the version drops an object of it. Returns
    /// the hash the migration's row holds, `None` for an empty log.
    fn write_rows<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        next: &Catalog,
        b: &Built,
    ) -> Result<Option<Hash>, Error> {
        let pager = m.pager;
        let old: BTreeMap<CatRelId, Held> = b
            .old
            .iter()
            .map(|(r, rows)| (rel_id(self.schema(), *r), (*r, rows.as_slice())))
            .collect();
        let version = next.source.version();
        for (&r, rows) in b.new {
            let rid = rel_id(next.schema(), r);
            let (was, before) = old.get(&rid).copied().unwrap_or((r, &[]));
            if before == rows.as_slice() {
                continue;
            }
            let schema = next.schema();
            let stored = || self.rows(&Snapshot::of(m), was);
            let apart = rows::Before::of(schema, r, before, rows, version, stored)?;
            let before: Vec<_> = (apart.kept.into_iter()).chain(&apart.dropped).collect();
            let rows: Vec<_> = rows.iter().chain(&apart.marked).collect();
            let had: HashSet<&StoredRow> = before.iter().copied().collect();
            let fresh = rows.iter().copied().filter(|&row| !had.contains(row));
            let mut parts = Vec::new();
            for (c, rows) in by_ctor(fresh) {
                parts.push(next.admitted(pager, r, c, rows)?);
            }
            if b.rewritten.contains(&rid) && !b.data.rows().contains_key(&rid) {
                next.insert_filling(m, r, parts)?;
            } else {
                for part in parts {
                    next.insert_entering(m, part)?;
                }
            }
            if before.is_empty() {
                continue;
            }
            let held: HashSet<&StoredRow> = rows.into_iter().collect();
            for (c, rows) in by_ctor(before.into_iter().filter(|&row| !held.contains(row))) {
                let at = key_fields(self.schema(), was, c);
                let key = |row: &[Value]| at.iter().map(|&i| row[i].clone()).collect();
                let keys = rows.iter().map(|row| key(row)).collect();
                delete_keyed(m, self.heap(was, c), keys, key)?;
            }
        }
        if next.source.log().is_empty() {
            return Ok(None);
        }
        let previous = self.stored_hash(m)?;
        let hash = oplog::LOG.chained(previous, b.operators);
        for (r, rows) in rows::recorded(
            next.schema(),
            &next.source,
            b.operators,
            hash,
            micros(pager.wall()),
        ) {
            for (c, rows) in by_ctor(&rows) {
                next.insert_entering(m, next.admitted(pager, r, c, rows)?)?;
            }
        }
        Ok(Some(hash))
    }

    fn stored_hash<R: Runtime>(&self, m: &Migrating<'_, R>) -> Result<Hash, Error> {
        if self.source.version() == 0 {
            return Ok([0; 32]);
        }
        let codec = Codec::<MigrationRow>::new(self.schema());
        for (c, row) in self.rows(&Snapshot::of(m), codec.relation())? {
            let row = codec.decode(c, &row)?;
            if row.version() == self.source.version() {
                return Ok(*row.hash());
            }
        }
        let heap = self.heap(codec.relation(), 0);
        Err(read::no_migration(self.schema(), heap, self.source.version()).into())
    }
}

/// Returns `rows` by constructor, each constructor's in order.
fn by_ctor<'a>(rows: impl IntoIterator<Item = &'a StoredRow>) -> BTreeMap<u32, Vec<&'a [Value]>> {
    let mut out: BTreeMap<u32, Vec<&[Value]>> = BTreeMap::new();
    for (c, row) in rows {
        out.entry(*c).or_default().push(row);
    }
    out
}

/// The position of the operator of a migration whose step first adds each constraint, that of a
/// reference too, check and unique of its result. A unique a step gives a new id as the image of uniques the migration
/// added takes the position of the first operator that added one of them; one whose sources
/// the migration did not add takes the position of its own step's operator.
#[derive(Debug, Default)]
struct Added {
    constraints: BTreeMap<CatConstraintId, usize>,
    uniques: BTreeMap<CatIndexId, usize>,
}

impl Added {
    /// Returns what each operator of `stepped`, applied to `before`, adds.
    fn by(before: &Schema, stepped: &Stepped) -> Added {
        let constraints = |s: &Schema| -> BTreeSet<CatConstraintId> {
            let ids = s.ids();
            let checks = ids.check_ids().map(|(_, id)| id);
            let refs = |(rule, id)| matches!(rule, Rule::Reference(..)).then_some(id);
            ids.constraint_ids()
                .map(|(_, id)| id)
                .chain(checks)
                .chain(ids.rule_ids().filter_map(refs))
                .collect()
        };
        let mut added = Added::default();
        let mut a = before;
        for (k, (_, steps)) in stepped.ops().enumerate() {
            for (step, b) in steps {
                for id in constraints(b).difference(&constraints(a)) {
                    added.constraints.entry(*id).or_insert(k);
                }
                for id in unique_ids(b).difference(&unique_ids(a)) {
                    let source = added
                        .uniques
                        .iter()
                        .filter(|(s, _)| step.is_image_of(*id, **s))
                        .map(|(_, by)| *by)
                        .min();
                    added.uniques.entry(*id).or_insert(source.unwrap_or(k));
                }
                a = b;
            }
        }
        added
    }
}

/// Returns the position of the operator of `stepped`, applied to `before`, whose step first adds a
/// field that may hold a value of the domain of id `id`.
fn typed_by(before: &Schema, stepped: &Stepped, id: CatConstraintId) -> Option<usize> {
    let mut a = before;
    for (k, (_, steps)) in stepped.ops().enumerate() {
        for (_, b) in steps {
            let ids = b.ids();
            let of = ids.rule_ids().find(|(_, of)| *of == id);
            if let Some((Rule::Domain(t), _)) = of
                && b.types.iter().flat_map(|d| d.field_refs()).any(|(f, def)| {
                    let new = |id| a.ids().field_of(id).is_none();
                    ids.field_id(f).is_some_and(new)
                        && validate::holds(b, &def.ty, t, &mut BTreeSet::new())
                })
            {
                return Some(k);
            }
            a = b;
        }
    }
    None
}

/// Returns the refusal of migration `file`, whose text is `text`, for each reason of `why`,
/// naming the first operator, by position, any of them is blamed on.
fn refused_at(file: &MigrationFile, text: &str, why: Vec<(usize, String)>) -> Error {
    let first = why.iter().map(|(k, _)| *k).min().unwrap_or_default();
    Error::RefusedBy {
        operator: nth_operator(file, text, first),
        why: why.into_iter().map(|(_, w)| w).collect(),
    }
}

/// Returns the text of operator `k` of migration `file`, whose text is `text`, or nothing when
/// it has none.
fn nth_operator(file: &MigrationFile, text: &str, k: usize) -> String {
    file.operators
        .get(k)
        .map(|op| operator_text(text, op))
        .unwrap_or_default()
}

/// Returns why the rows `b.data` gives the relations `b.rewritten` names break a unique of
/// `b.indexing`: each unique two of them share a key of, by its catalog id, for each key rows
/// share the constructor of each such row, and the keys they share.
fn duplicates(b: &Built) -> Result<Vec<Shared>, Error> {
    let schema = b.indexing.held();
    let normal = b.indexing.normal();
    let mut why = Vec::new();
    for (id, spec) in b.indexing.specs() {
        let rid = rel_id(schema, spec.relation);
        let Some(ctors) = b
            .data
            .rows()
            .get(&rid)
            .filter(|_| spec.unique && b.rewritten.contains(&rid))
        else {
            continue;
        };
        let ks = b.indexing.key_schema(spec)?;
        let mut seen: BTreeMap<Vec<u8>, Vec<steps::PlacedRow>> = BTreeMap::new();
        let mut shared = Vec::new();
        for &c in &spec.ctors {
            let cat = ctor_id(schema, spec.relation, c);
            let types = element_types(schema, normal, spec.relation, c, &spec.elements)
                .map_err(|e| classify(&format!("index `{}`", spec.clause), e, Broken::IndexKey))?;
            for row in &ctors[&cat] {
                let Some(key) = row_key(b.indexing.keyed(*id), &ks, c, row)? else {
                    continue;
                };
                let rows = seen.entry(ks.encode(&key)?).or_default();
                if !rows.is_empty() {
                    shared.push(shown_key(schema, &types, &key)?);
                }
                let placed = steps::row_key(schema, rid, cat, row).unwrap_or_default();
                rows.push((cat, (rid, placed)));
            }
        }
        if !shared.is_empty() {
            why.push(Shared {
                index: *id,
                rows: seen.into_values().filter(|rows| rows.len() > 1).collect(),
                why: format!(
                    "rows of {} share the key {} of `{}`",
                    schema.relation(spec.relation).name,
                    validate::listed(&shared, shared.len()),
                    spec.clause
                ),
            });
        }
    }
    Ok(why)
}

/// A unique rows break.
struct Shared {
    /// Its catalog id.
    index: CatIndexId,
    /// For each key rows share, each such row.
    rows: Vec<Vec<steps::PlacedRow>>,
    why: String,
}

/// Returns the components of index key `key`, of types `types`, in the textual syntax of values.
fn shown_key(schema: &Schema, types: &[Ty], key: &[Value]) -> Result<String, Error> {
    let broken = |e| classify("an index key", e, Broken::IndexKey);
    if types.len() != key.len() {
        return Err(broken(
            exec::Broken::KeyComponents {
                key: key.len(),
                types: types.len(),
            }
            .into(),
        ));
    }
    let convs: Vec<_> = types.iter().map(|t| conv(schema, t)).collect();
    let parts = from_stored_row(&convs, key)
        .map_err(broken)?
        .iter()
        .zip(types)
        .map(|(v, t)| textual::print(v, &Form::of(schema, t)).map_err(|e| broken(e.into())))
        .collect::<Result<Vec<String>, Error>>()?;
    Ok(match parts.as_slice() {
        [one] => one.clone(),
        _ => format!("({})", parts.join(", ")),
    })
}

/// Returns whether `v`, a stored value of type `t`, holds a value of the constructor stored as
/// `id`. A stored tag names a constructor and holds no value of it.
fn holds_ctor(schema: &Schema, t: &Ty, v: &Value, id: CtorId) -> bool {
    let within = |fs: &[(String, Ty)], vs: &[Value]| {
        fs.iter()
            .zip(vs)
            .any(|((_, t), v)| holds_ctor(schema, t, v, id))
    };
    match (repr(schema, t), v) {
        (Ty::Tag(_), _) => false,
        (Ty::Key { rel, .. }, v) => holds_ctor(schema, &exec::declared_key_ty(schema, rel), v, id),
        (Ty::Record(fs), Value::Record(vs)) => within(&fs, vs),
        (t, Value::Record(vs)) if exec::is_record(schema, &t) => {
            within(&exec::stored_ctors(schema, &t)[0].1, vs)
        }
        (t @ (Ty::Data { .. } | Ty::Sum { .. }), Value::Sum { ctor, fields }) => {
            exec::stored_ctors(schema, &t)
                .get(*ctor as usize)
                .is_some_and(|(c, fs)| *c == id || within(fs, fields))
        }
        _ => false,
    }
}

/// Returns whether a map of `maps` carries the rows or values of constructor `c` of type `def`.
fn carried(maps: &[RowMap], def: TypeId, c: u32) -> bool {
    maps.iter().any(|m| match m {
        RowMap::Route { def: d, from, .. } => *d == def && from.contains(&c),
        RowMap::Merge { def: d, rows, .. } => *d == def && rows.iter().any(|r| r.from() == c),
        RowMap::Nest { def: d, from, .. } => *d == def && from.iter().any(|(k, _)| *k == c),
        RowMap::Unnest { def: d, from, .. } => *d == def && *from == c,
        _ => false,
    })
}

/// Returns the operators `recorded` resolves of `file`, the migration that left `source`, whose
/// check is `compiled`, refusing scripts and unavailable function code, each reason with the
/// position of the operator it is blamed on: a script's first `script` operator, else the first
/// operator.
fn recordable<'a>(
    source: &Source,
    compiled: &Compiled<Schema>,
    recorded: &'a Recorded,
    file: &MigrationFile,
) -> Result<&'a [evolve::ResolvedOp], Vec<(usize, String)>> {
    let mut why = Vec::new();
    let ops = match recorded.resolved() {
        Err(ds) => {
            why.extend(ds.iter().map(|d| (0, d.message.clone())));
            &[]
        }
        Ok(ops) => ops,
    };
    if ops.iter().any(|o| matches!(o.op, Resolved::Script { .. })) {
        let at = file
            .operators
            .iter()
            .position(|op| matches!(op.kind, OperatorKind::Script(_)))
            .unwrap_or_default();
        why.push((at, "the engine does not run a `script` yet".to_string()));
    }
    match source.functions_of(compiled) {
        Err(ds) => why.extend(ds.into_iter().map(|d| (0, d.diag.message))),
        Ok(fs) => why.extend(fs.iter().filter_map(|f| match &f.code {
            Code::Wasm { module, .. } => Some((
                0,
                format!(
                    "function `{}` names Wasm module `{module}`: the engine does not run Wasm functions yet",
                    f.name
                ),
            )),
            _ => None,
        })),
    }
    if why.is_empty() { Ok(ops) } else { Err(why) }
}

/// A relation of the catalog before a migration, with the catalog rows it holds.
type Held<'a> = (RelId, &'a [StoredRow]);

/// Returns the position of each key field of relation `r` of `schema` in a stored row of its
/// constructor `c`, in key order.
pub(super) fn key_fields(schema: &Schema, r: RelId, c: u32) -> Vec<usize> {
    let fields = exec::row(schema, r, c);
    key_names(schema, r)
        .iter()
        .map(|k| {
            fields.iter().position(|(n, _)| n == k).unwrap_or_else(|| {
                panic!("every constructor of a relation has its key field `{k}`")
            })
        })
        .collect()
}

/// The heap id of each constructor relation, by relation and constructor.
type HeapIds = BTreeMap<(RelId, u32), u32>;

struct Prepared<'a> {
    next: Checked,
    operators: Vec<oplog::OperatorRow>,
    grantees: Grantees,
    /// The roots [`depends::changed`] finds changed from the schema [`Catalog::checking`]
    /// returns to the one the migration leaves.
    changed: BTreeSet<Root>,
    normal: NormalProgram,
    author: Option<Author<'a>>,
    /// Whether the rows are judged, those of a migration replayed coming after it.
    judged: bool,
}

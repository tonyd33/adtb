//! The `verify` command: a run of the checks, the rows of `sys::verify_findings` it replaces, and
//! the row of `sys::jobs` while it runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

use adtb_lang::ids::{
    CatConstraintId, CatCtorId, CatFieldId, CatRelId, Stored, engine_ctor, engine_field,
    engine_rel, held_id,
};
use adtb_lang::schema::{Committed as CommittedSchema, Schema};
use adtb_lang::types::{RelId, Ty};
use adtb_sys::lock::Lock;
use adtb_sys::worker::{HeldWait, OwnThread};

use crate::catalog::{
    self, Catalog, Codec, Ctor, Decode, Denier, Field, Fields, IdField, KeptField, KeptRow,
    Mismatch, Reading, Relation, Rot, Row, Verdict, ctor_fields, engine_relation, field, listed,
    relation, saturated,
};
use crate::exec::{F64, Val};
use crate::key::Value;
use crate::mvcc::Transactions;
use crate::ranks;
use crate::runtime::Runtime;
use crate::verify::{self, Depth, Owner};
use crate::write::{self, Found, HoldWait, OnWait, VerifyScope};
use adtb_store::daemon::Still;
use adtb_store::storage::{Damage, Lsn, PageError, Pager, Pid};

use super::cause::{Corruption, Failure};
use super::server::RequestRow;
use super::text::{DynRows, rows};
use super::{Engine, Entered, Error, OpenError, TxnId, corrupt, micros};

/// The role of each daemon the checks of whole files in the process held off once it had woken.
#[cfg(test)]
pub(super) static HELD_OFF: std::sync::Mutex<Vec<adtb_store::daemon::Role>> =
    std::sync::Mutex::new(Vec::new());

/// The group of the kept row holding the next run number and finding id.
const COUNTERS: &str = "counters";

/// The group of the kept rows of the scrub's findings.
const SCRUB: &str = "scrub";

/// The group of the kept row holding where the background scrub is.
const CURSOR: &str = "scrub cursor";

/// The group of the rows, held in memory alone, naming each object quarantined.
const MARKS: &str = "marks";

/// Where the background scrub is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cursor {
    /// The next page of the pass running, or `None` between passes.
    pub(super) next: Option<Pid>,
    /// The wall instant the last pass started, in microseconds.
    pub(super) started: i64,
}

/// Returns the position of `JobKind` constructor `kind`.
fn job_kind(schema: &Schema, kind: CatCtorId) -> u32 {
    let ctor = schema.ids().ctor_of(kind);
    ctor.expect("the engine declares each `JobKind` constructor `engine_ctor` names")
        .index()
}

/// What the engine holds of `verify` between and during runs.
pub(super) struct Findings {
    /// The rows of `sys::verify_findings`, by id, each with its value.
    rows: BTreeMap<i64, (KeptRow, Val)>,
    codec: Arc<Codec<FindingRow>>,
    next_run: i64,
    next_id: i64,
    /// The row of `sys::jobs` of each running run, by run number.
    jobs: BTreeMap<i64, Val>,
    job: write::EngineRow<6>,
    cursor: Option<Cursor>,
}

impl std::fmt::Debug for Findings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Findings")
            .field("rows", &self.rows)
            .field("next_run", &self.next_run)
            .field("next_id", &self.next_id)
            .field("jobs", &self.jobs)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

/// A row of `sys::verify_findings`, read for what the engine keeps track of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FindingRow {
    id: i64,
    run: i64,
    /// The catalog id of the constraint a `Violation` names.
    violated: Option<CatConstraintId>,
}

impl FindingRow {
    pub(super) fn violated(self) -> Option<CatConstraintId> {
        self.violated
    }
}

const WHERE: &[&str] = &["id", "run", "at", "where"];
const CHECKSUM: Fields = ctor_fields(engine_ctor::FINDING_CHECKSUM, WHERE);
const STALE_PAGE: Fields = ctor_fields(engine_ctor::FINDING_STALE_PAGE, WHERE);
const STRUCTURE: Fields = ctor_fields(engine_ctor::FINDING_STRUCTURE, WHERE);
const ORDER: Fields = ctor_fields(
    engine_ctor::FINDING_ORDER,
    &["id", "run", "at", "index", "where"],
);
const ORPHAN: Fields = ctor_fields(
    engine_ctor::FINDING_ORPHAN,
    &["id", "run", "at", "index", "ctor", "where"],
);
const MISSING: Fields = ctor_fields(
    engine_ctor::FINDING_MISSING,
    &["id", "run", "at", "relation", "ctor", "index", "where"],
);
const VIOLATION: Fields = ctor_fields(
    engine_ctor::FINDING_VIOLATION,
    &["id", "run", "at", "constraint", "witness"],
);

/// The `id`, `run` and `at` fields of one constructor's list of fields.
#[derive(Clone, Copy)]
struct Head {
    id: Field,
    run: Field,
    at: Field,
}

/// Returns the header fields of `fields`. Fails to compile in a constant when it lists one not.
const fn head(fields: Fields) -> Head {
    Head {
        id: field(fields, "id"),
        run: field(fields, "run"),
        at: field(fields, "at"),
    }
}

const CHECKSUM_HEAD: Head = head(CHECKSUM);
const STALE_PAGE_HEAD: Head = head(STALE_PAGE);
const STRUCTURE_HEAD: Head = head(STRUCTURE);
const ORDER_HEAD: Head = head(ORDER);
const ORPHAN_HEAD: Head = head(ORPHAN);
const MISSING_HEAD: Head = head(MISSING);
const VIOLATION_HEAD: Head = head(VIOLATION);

/// Returns the row whose header fields are `head`.
fn finding(row: &Row<'_>, head: Head) -> Result<FindingRow, Rot> {
    Ok(FindingRow {
        id: row.int(head.id)?,
        run: row.int(head.run)?,
        violated: None,
    })
}

impl Relation for relation::VerifyFindings {
    type Row = FindingRow;
}

impl Decode for FindingRow {
    type Relation = relation::VerifyFindings;
    const CTORS: &'static [Ctor<FindingRow>] = {
        &[
            Ctor::new(CHECKSUM, |row| finding(row, CHECKSUM_HEAD)),
            Ctor::new(STALE_PAGE, |row| finding(row, STALE_PAGE_HEAD)),
            Ctor::new(ORDER, |row| finding(row, ORDER_HEAD)),
            Ctor::new(ORPHAN, |row| finding(row, ORPHAN_HEAD)),
            Ctor::new(MISSING, |row| finding(row, MISSING_HEAD)),
            Ctor::new(VIOLATION, |row| {
                const CONSTRAINT: IdField<CatConstraintId> =
                    IdField::new(field(VIOLATION, "constraint"));
                Ok(FindingRow {
                    violated: Some(row.id(CONSTRAINT)?),
                    ..finding(row, VIOLATION_HEAD)?
                })
            }),
            Ctor::new(STRUCTURE, |row| finding(row, STRUCTURE_HEAD)),
        ]
    };
}

/// The run of a check whose findings are kept, and the instant it began.
#[derive(Clone, Copy)]
pub(super) struct RunStamp {
    pub(super) run: i64,
    pub(super) at: i64,
}

/// Returns the refusal of a kept row of `group` that is not two integers.
fn not_two_ints(group: &str) -> Rot {
    Rot::CatalogRow {
        row: format!("the {group} of sys::verify_findings"),
        detail: "is not two integers of no constructor".into(),
    }
}

/// Returns the two integers of `row`, a kept row of no constructor.
fn two_ints(row: &KeptRow) -> Result<[i64; 2], Rot> {
    match (row.ctor, row.fields.as_slice()) {
        (None, [KeptField::Int(a), KeptField::Int(b)]) => Ok([*a, *b]),
        _ => Err(not_two_ints(&row.group)),
    }
}

/// A finding as a kept row holds it: its constructor of `Finding`, and each field after the
/// header by its handle in the constructor's list.
struct Kept {
    head: Head,
    rest: Vec<(Field, KeptField)>,
}

impl Kept {
    /// Returns the fields of a kept row of this with header `id` and `stamp`, in the order
    /// its constructor lists them.
    fn fields(&self, id: i64, stamp: RunStamp) -> Vec<KeptField> {
        let header = [
            (self.head.id, KeptField::Int(id)),
            (self.head.run, KeptField::Int(stamp.run)),
            (self.head.at, KeptField::Instant(stamp.at)),
        ];
        listed(
            self.head.id.fields(),
            header.into_iter().chain(self.rest.iter().cloned()),
        )
    }

    /// Returns whether `row` records this finding, whatever its header.
    fn states(&self, row: &KeptRow) -> bool {
        row.ctor == Some(self.head.id.fields().ctor())
            && row.fields.len() == self.head.id.fields().names().len()
            && self
                .rest
                .iter()
                .all(|(f, v)| row.fields.get(f.at()) == Some(v))
    }
}

/// Returns `f` as a kept row holds it.
fn fields(f: Found) -> Kept {
    use KeptField::{Int, Text};
    let id = |n: u64| Int(saturated(n));
    let kept = |head, rest| Kept { head, rest };
    match f {
        Found::Checksum { at, .. } => kept(
            CHECKSUM_HEAD,
            vec![(const { field(CHECKSUM, "where") }, Text(at))],
        ),
        Found::StalePage { at, .. } | Found::Settled { at, .. } => kept(
            STALE_PAGE_HEAD,
            vec![(const { field(STALE_PAGE, "where") }, Text(at))],
        ),
        Found::Order { index, at } => kept(
            ORDER_HEAD,
            vec![
                (const { field(ORDER, "index") }, id(index)),
                (const { field(ORDER, "where") }, Text(at)),
            ],
        ),
        Found::Orphan { index, ctor, at } => kept(
            ORPHAN_HEAD,
            vec![
                (const { field(ORPHAN, "index") }, id(index)),
                (const { field(ORPHAN, "ctor") }, id(ctor)),
                (const { field(ORPHAN, "where") }, Text(at)),
            ],
        ),
        Found::Missing {
            relation,
            ctor,
            index,
            at,
        } => kept(
            MISSING_HEAD,
            vec![
                (const { field(MISSING, "relation") }, id(relation)),
                (const { field(MISSING, "ctor") }, id(ctor)),
                (const { field(MISSING, "index") }, id(index)),
                (const { field(MISSING, "where") }, Text(at)),
            ],
        ),
        Found::Violation {
            constraint,
            witness,
        } => kept(
            VIOLATION_HEAD,
            vec![
                (const { field(VIOLATION, "constraint") }, id(constraint)),
                (const { field(VIOLATION, "witness") }, Text(witness)),
            ],
        ),
        Found::Structure { at } => kept(
            STRUCTURE_HEAD,
            vec![(const { field(STRUCTURE, "where") }, Text(at))],
        ),
    }
}

fn group(scope: VerifyScope, schema: &Schema) -> String {
    match scope {
        VerifyScope::Database => "database".into(),
        VerifyScope::Relation(r) => format!("relation {}", held_id(schema.ids().relation_id(r))),
    }
}

/// Returns whether `group` is the scope of a relation `schema` no longer has.
fn removed(group: &str, schema: &Schema) -> bool {
    group
        .strip_prefix("relation ")
        .and_then(|id| id.parse::<u64>().ok())
        .is_some_and(|id| {
            let id: CatRelId = Stored::new(id).id();
            schema.ids().relation_of(id).is_none()
        })
}

impl Findings {
    /// Returns what `kept` holds of `table`, `sys::verify_findings` of `schema`.
    pub(super) fn of(
        kept: Vec<KeptRow>,
        schema: &Schema,
        table: RelId,
    ) -> Result<Findings, OpenError> {
        let id = held_id(schema.ids().relation_id(table)).raw();
        let mut out = Findings {
            rows: BTreeMap::new(),
            codec: Arc::new(Codec::new(schema)),
            next_run: 1,
            next_id: 1,
            jobs: BTreeMap::new(),
            job: write::EngineRow::new(schema, engine_ctor::JOB, JOB).map_err(corrupt)?,
            cursor: None,
        };
        for row in kept.into_iter().filter(|k| k.relation == id) {
            let bad = |rot| corrupt(Corruption::Finding(row.clone(), rot));
            if row.group == COUNTERS {
                let [run, next_id] = two_ints(&row).map_err(bad)?;
                out.next_run = out.next_run.max(run);
                out.next_id = out.next_id.max(next_id);
                continue;
            }
            if row.group == CURSOR {
                let [next, started] = two_ints(&row).map_err(bad)?;
                let next = u64::try_from(next).map_err(|_| {
                    bad(Rot::CatalogRow {
                        row: format!("the {CURSOR} of sys::verify_findings"),
                        detail: format!("names page {next}"),
                    })
                })?;
                out.cursor = Some(Cursor {
                    next: (next != 0).then_some(Pid::from_raw(next)),
                    started,
                });
                continue;
            }
            let (read, val) = out.read(&row).map_err(bad)?;
            out.next_run = out.next_run.max(read.run + 1);
            out.next_id = out.next_id.max(read.id + 1);
            out.rows.insert(read.id, (row, val));
        }
        Ok(out)
    }

    pub(super) fn vals(&self) -> BTreeSet<Val> {
        self.rows.values().map(|(_, v)| v.clone()).collect()
    }

    /// Returns what `row` holds and its value.
    ///
    /// Fail with [`Rot::CatalogRow`] when `row` names no constructor of `sys::Finding`, or its
    /// fields are not those the constructor declares, in the order [`fields`] writes them.
    fn read(&self, row: &KeptRow) -> Result<(FindingRow, Val), Rot> {
        let Some(id) = row.ctor else {
            return Err(Rot::CatalogRow {
                row: "sys::verify_findings".into(),
                detail: "names no constructor".into(),
            });
        };
        let (at, fields) = self.codec.declared(id, row.fields.clone())?;
        let (stored, vals): (Vec<Value>, Vec<Val>) = fields
            .into_iter()
            .map(|f| match f {
                KeptField::Int(n) => (Value::I64(n), Val::Int(n)),
                KeptField::Instant(n) => (Value::Instant(n), Val::Instant(n)),
                KeptField::Text(t) => (Value::Text(t.clone()), Val::text(&t)),
            })
            .unzip();
        let read = self.codec.decode(at, &stored)?;
        Ok((read, Val::ctor(at, vals)))
    }
}

/// What the verify runs and the background scrub share of the engine, so that holding it keeps no
/// engine open.
pub(super) struct Verifier<R: Runtime> {
    pub(super) rt: R,
    pub(super) pager: Pager<R>,
    pub(super) db: Arc<write::Database<R>>,
    pub(super) catalog: Arc<Catalog>,
    /// The findings of `verify` and the scrub.
    pub(super) findings: Lock<Findings>,
    /// The text to panic with in the next kept write, after its first replacement.
    pub(super) fail_kept: Lock<Option<String>>,
    /// Held across each making of the rows of group `marks`, so that no two make a row for one
    /// object.
    marking: Lock<()>,
}

/// The reads of `sys::verify_findings` of one database, while its verifier is not dropped.
struct Source<R: Runtime> {
    verifier: Weak<Verifier<R>>,
    schema: Arc<CommittedSchema>,
}

impl<R: Runtime> write::FindingSource for Source<R> {
    fn rows(&self) -> Option<BTreeSet<Val>> {
        let verifier = self.verifier.upgrade()?;
        verifier.keep_marks(&self.schema);
        Some(verifier.findings.lock(&verifier.rt).vals())
    }
}

/// The fields of a row of `sys::jobs`, in the order [`Job::phase`] gives them.
const JOB: [CatFieldId; 6] = [
    engine_field::JOB_ID,
    engine_field::JOB_KIND,
    engine_field::JOB_TARGET,
    engine_field::JOB_PHASE,
    engine_field::JOB_DONE,
    engine_field::JOB_STARTED,
];

/// The rows a replacement of a group's findings leaves it with.
struct Replacement {
    fresh: BTreeSet<Found>,
    /// Rows of the group that stay as they are.
    retained: Vec<KeptRow>,
}

impl From<BTreeSet<Found>> for Replacement {
    fn from(fresh: BTreeSet<Found>) -> Replacement {
        Replacement {
            fresh,
            retained: Vec::new(),
        }
    }
}

/// The row of `sys::jobs` of one run. Removes it when dropped, a panic included.
pub(super) struct Job<'e, R: Runtime> {
    verifier: &'e Verifier<R>,
    table: RelId,
    run: i64,
    /// The position of the job's constructor of `JobKind`.
    kind: u32,
    target: String,
    started: i64,
}

/// A rebuild job's row of `sys::jobs`, shown, on its way to the job's thread.
pub(super) struct Started {
    pub(super) run: i64,
    target: String,
    at: i64,
}

impl<R: Runtime> Job<'_, R> {
    /// Returns the row, left shown, for the job's thread to take over.
    pub(super) fn hand_over(self) -> Started {
        let started = Started {
            run: self.run,
            target: self.target.clone(),
            at: self.started,
        };
        std::mem::forget(self);
        started
    }

    fn show(&self, held: &Findings) {
        self.verifier
            .db
            .set_volatile(self.table, held.jobs.values().cloned().collect());
    }

    pub(super) fn phase(&self, phase: &str, done: f64) {
        let mut held = self.verifier.findings.lock(&self.verifier.rt);
        let row = held.job.row([
            Val::Int(self.run),
            Val::ctor(self.kind, Vec::new()),
            Val::text(&self.target),
            Val::text(phase),
            Val::F64(F64::new(done)),
            Val::Instant(self.started),
        ]);
        held.jobs.insert(self.run, row);
        self.show(&held);
    }
}

impl<R: Runtime> Drop for Job<'_, R> {
    fn drop(&mut self) {
        let mut held = self.verifier.findings.lock(&self.verifier.rt);
        held.jobs.remove(&self.run);
        self.show(&held);
    }
}

impl<R: Runtime> Verifier<R> {
    /// Returns the verifier of an engine ending its open, holding `findings` and the rows
    /// [`keep_marks`](Self::keep_marks) keeps, which each read of `sys::verify_findings` keeps
    /// again.
    pub(super) fn opened(
        rt: R,
        pager: Pager<R>,
        db: Arc<write::Database<R>>,
        catalog: Arc<Catalog>,
        findings: Findings,
        schema: &Arc<CommittedSchema>,
    ) -> Arc<Verifier<R>> {
        let verifier = Arc::new(Verifier {
            rt,
            pager,
            db,
            catalog,
            findings: Lock::ranked(ranks::FINDINGS, findings),
            fail_kept: Lock::new(None),
            marking: Lock::ranked(ranks::MARKING, ()),
        });
        verifier.keep_marks(schema);
        let source = Source {
            verifier: Arc::downgrade(&verifier),
            schema: schema.clone(),
        };
        verifier.db.watch_findings(Arc::new(source));
        verifier
    }

    fn clock(&self) -> i64 {
        micros(self.pager.wall())
    }

    fn next_run(&self) -> i64 {
        let mut held = self.findings.lock(&self.rt);
        held.next_run += 1;
        held.next_run - 1
    }

    /// Returns whether a run may write to the file: a database quarantined whole or unarmed keeps
    /// nothing.
    pub(super) fn keeps(&self) -> bool {
        !self.pager.opens_unwritten()
    }

    /// Returns the row of `sys::jobs` of a new pass of the scrub, and its run and start.
    pub(super) fn scrub_row(&self, schema: &Schema, table: RelId) -> (Job<'_, R>, RunStamp) {
        let run = self.next_run();
        let started = self.clock();
        let job = Job {
            verifier: self,
            table,
            run,
            kind: job_kind(schema, engine_ctor::JOB_VERIFY),
            target: String::new(),
            started,
        };
        (job, RunStamp { run, at: started })
    }

    /// Returns whether the background task `task` holds a finding, from this open or the file.
    pub(super) fn holds_task_findings(&self, task: &str) -> bool {
        let held = self.findings.lock(&self.rt);
        held.rows.values().any(|(r, _)| r.group == task)
    }

    /// Make the failure `at` of the background task `task`, or none, its findings in `table`,
    /// in place of those it last made.
    pub(super) fn keep_task_findings(
        &self,
        schema: &Schema,
        table: RelId,
        task: &str,
        at: Option<String>,
    ) {
        let found: BTreeSet<Found> = at.map(Found::structure).into_iter().collect();
        let stamp = RunStamp {
            run: self.next_run(),
            at: self.clock(),
        };
        self.replace_findings(schema, table, task, stamp, found.into(), true);
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn held_findings(&self) -> Vec<String> {
        let held = self.findings.lock(&self.rt);
        let texts = |r: &KeptRow| {
            let texts = r.fields.iter().filter_map(|f| match f {
                KeptField::Text(t) => Some(t.as_str()),
                KeptField::Int(_) | KeptField::Instant(_) => None,
            });
            texts.collect::<Vec<_>>().join("\n")
        };
        held.rows.values().map(|(r, _)| texts(r)).collect()
    }

    /// Returns the codec of `sys::verify_findings` the findings are read with.
    pub(super) fn codec(&self) -> Arc<Codec<FindingRow>> {
        self.findings.lock(&self.rt).codec.clone()
    }

    /// Returns the kept rows of `verify` a compaction carries into the new file: every row but
    /// where the scrub is, whose pages the new file does not have.
    /// The counters are those the engine holds, which may run past those the file holds.
    pub(super) fn carried_rows(&self, schema: &Schema) -> Result<Vec<KeptRow>, catalog::Error> {
        let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
        let relation = held_id(schema.ids().relation_id(table)).raw();
        let held = self.findings.lock(&self.rt);
        let counters = KeptRow {
            relation,
            group: COUNTERS.into(),
            ctor: None,
            fields: vec![KeptField::Int(held.next_run), KeptField::Int(held.next_id)],
        };
        let mut reading = Reading::default();
        let rows = (self.catalog).kept(&mut reading, &self.pager, self.db.txns());
        drop(held);
        let rows = rows?.into_iter();
        let rows =
            rows.filter(|r| r.relation != relation || (r.group != CURSOR && r.group != COUNTERS));
        Ok(rows.chain([counters]).collect())
    }

    /// Make the kept rows of the file `rows`, in one transaction.
    ///
    /// Fail with `Invalid` naming why when the transaction fails.
    pub(super) fn carry_rows(&self, rows: &[KeptRow]) -> Result<(), Error> {
        let failed = |why: &dyn std::fmt::Display| {
            Error::invalid(format!("the kept rows of verify were not carried: {why}"))
        };
        let mut reading = Reading::default();
        let held_now = (self.catalog)
            .kept(&mut reading, &self.pager, self.db.txns())
            .map_err(|e| failed(&e))?;
        let mut groups: BTreeMap<(u64, &str), Vec<KeptRow>> = BTreeMap::new();
        for r in &held_now {
            groups.insert((r.relation, r.group.as_str()), Vec::new());
        }
        for r in rows {
            groups
                .entry((r.relation, r.group.as_str()))
                .or_default()
                .push(r.clone());
        }
        let held = self.findings.lock(&self.rt);
        self.in_kept_transaction(&held, |w| {
            for (&(relation, group), rows) in &groups {
                (self.catalog).replace_kept(
                    &self.pager,
                    self.db.txns(),
                    w,
                    relation,
                    group,
                    rows,
                )?;
            }
            Ok(())
        })
        .map_err(|e| failed(&e))
    }

    /// Returns where the background scrub is, as last saved.
    pub(super) fn cursor(&self) -> Option<Cursor> {
        self.findings.lock(&self.rt).cursor
    }

    /// Save `cursor` in the file. Returns whether it is there.
    pub(super) fn save_cursor(&self, schema: &Schema, table: RelId, cursor: Cursor) -> bool {
        let next = cursor
            .next
            .map_or(0, |p| i64::try_from(p.get()).unwrap_or(0));
        let row = KeptRow {
            relation: held_id(schema.ids().relation_id(table)).raw(),
            group: CURSOR.into(),
            ctor: None,
            fields: vec![KeptField::Int(next), KeptField::Int(cursor.started)],
        };
        if !self.keeps() {
            return false;
        }
        let mut held = self.findings.lock(&self.rt);
        let kept = self.in_kept_transaction(&held, |w| {
            let txns = self.db.txns();
            let rows = std::slice::from_ref(&row);
            (self.catalog).replace_kept(&self.pager, txns, w, row.relation, CURSOR, rows)
        });
        if kept.is_ok() {
            held.cursor = Some(cursor);
        }
        kept.is_ok()
    }

    /// Make the rows of group `marks`, in memory alone, one naming each object quarantined now:
    /// keep each row naming one still quarantined, make one, of a new run, for each other, and
    /// drop the rest.
    fn keep_marks(&self, schema: &Schema) {
        let _making = self.marking.lock(&self.rt);
        let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
        let stamp = || RunStamp {
            run: self.next_run(),
            at: self.clock(),
        };
        let marked: BTreeSet<Found> = (self.pager.quarantined().into_iter())
            .map(|object| {
                let at = format!("{} is quarantined", self.db.quarantined_name(object));
                Found::structure(at)
            })
            .collect();
        self.keep_group(schema, table, MARKS, false, stamp, &marked, false);
    }

    /// Make the findings of the scrub the rows `old_stays` keeps and those of `found` no row
    /// states yet, as [`keep_group`](Self::keep_group) does.
    pub(super) fn keep_scrub(
        &self,
        schema: &Schema,
        table: RelId,
        stamp: RunStamp,
        found: &BTreeSet<Found>,
        old_stays: bool,
    ) {
        self.keep_group(
            schema,
            table,
            SCRUB,
            self.keeps(),
            || stamp,
            found,
            old_stays,
        );
    }

    /// Make the findings of `group` the rows `old_stays` keeps and those of `found` no row states
    /// yet, of the run and instant `stamp` returns, in the file too when `keep`. Writes nothing
    /// when that changes no row.
    fn keep_group(
        &self,
        schema: &Schema,
        table: RelId,
        group: &str,
        keep: bool,
        stamp: impl FnOnce() -> RunStamp,
        found: &BTreeSet<Found>,
        old_stays: bool,
    ) {
        let old: Vec<KeptRow> = {
            let held = self.findings.lock(&self.rt);
            let of_group = held.rows.values().filter(|(r, _)| r.group == group);
            of_group.map(|(r, _)| r.clone()).collect()
        };
        let states = |f: &Found, r: &KeptRow| fields(f.clone()).states(r);
        let fresh: BTreeSet<Found> = found
            .iter()
            .filter(|f| !old.iter().any(|r| states(f, r)))
            .cloned()
            .collect();
        let retained: Vec<KeptRow> = old
            .iter()
            .filter(|r| old_stays || found.iter().any(|f| states(f, r)))
            .cloned()
            .collect();
        if fresh.is_empty() && retained.len() == old.len() {
            return;
        }
        let rows = Replacement { fresh, retained };
        self.replace_findings(schema, table, group, stamp(), rows, keep);
    }

    /// Make `found` the findings of `group`, of run and instant `stamp`, and drop those of
    /// relations `schema` no longer has, in the file too when `keep`. Returns the rows, with one
    /// saying so when the file could not keep them.
    fn replace_findings(
        &self,
        schema: &Schema,
        table: RelId,
        group: &str,
        stamp: RunStamp,
        found: Replacement,
        keep: bool,
    ) -> Vec<Val> {
        let id = held_id(schema.ids().relation_id(table)).raw();
        let mut held = self.findings.lock(&self.rt);
        let row = |held: &mut Findings, f: Found| {
            let kept = fields(f);
            let key = held.next_id;
            held.next_id += 1;
            KeptRow {
                relation: id,
                group: group.to_owned(),
                ctor: Some(kept.head.id.fields().ctor()),
                fields: kept.fields(key, stamp),
            }
        };
        let mut written = found.retained;
        for f in found.fresh {
            let r = row(&mut held, f);
            written.push(r);
        }
        let gone: BTreeSet<String> = held
            .rows
            .values()
            .map(|(r, _)| r.group.clone())
            .filter(|g| removed(g, schema))
            .collect();
        let counters = KeptRow {
            relation: id,
            group: COUNTERS.into(),
            ctor: None,
            fields: vec![KeptField::Int(held.next_run), KeptField::Int(held.next_id)],
        };
        let kept = if keep {
            self.keep_findings(&held, id, group, &written, &gone, &counters)
        } else {
            Ok(())
        };
        if let Err(why) = kept {
            let at = format!("the findings of run {} were not kept: {why}", stamp.run);
            written.push(row(&mut held, Found::structure(at)));
        }
        held.rows
            .retain(|_, (r, _)| r.group != group && !gone.contains(&r.group));
        let mut vals = Vec::new();
        for r in written {
            let (read, val) = held
                .read(&r)
                .unwrap_or_else(|rot| panic!("a finding row the engine writes reads back: {rot}"));
            vals.push(val.clone());
            held.rows.insert(read.id, (r, val));
        }
        vals
    }

    fn keep_findings(
        &self,
        held: &Findings,
        id: u64,
        group: &str,
        written: &[KeptRow],
        gone: &BTreeSet<String>,
        counters: &KeptRow,
    ) -> Result<(), String> {
        self.in_kept_transaction(held, |w| {
            let txns = self.db.txns();
            self.catalog
                .replace_kept(&self.pager, txns, w, id, group, written)?;
            let fail = self.fail_kept.lock(&self.rt).take();
            if let Some(text) = fail {
                panic!("{text}");
            }
            for g in gone {
                self.catalog
                    .replace_kept(&self.pager, txns, w, id, g, &[])?;
            }
            self.catalog.replace_kept(
                &self.pager,
                txns,
                w,
                id,
                COUNTERS,
                std::slice::from_ref(counters),
            )
        })
    }

    /// Run `write`, a change of kept rows of a relation other than `sys::verify_findings`, as one
    /// transaction of the write path, holding the one lock of every write of kept rows.
    pub(super) fn write_kept(
        &self,
        write: impl FnOnce(catalog::Writer<'_>) -> Result<(), catalog::Error>,
    ) -> Result<(), String> {
        let held = self.findings.lock(&self.rt);
        self.in_kept_transaction(&held, write)
    }

    /// Run `write`, a change of kept rows, as one transaction of the write path.
    ///
    /// Precondition: the caller holds the findings, the one lock of every write of kept rows.
    fn in_kept_transaction(
        &self,
        _held: &Findings,
        write: impl FnOnce(catalog::Writer<'_>) -> Result<(), catalog::Error>,
    ) -> Result<(), String> {
        let tx = self.db.begin().map_err(|e| self.db.detail(&e))?;
        let w = tx
            .catalog_writer()
            .ok_or_else(|| "a read-write transaction has an id".to_owned())?;
        if let Err(e) = write(w) {
            let reply = self
                .db
                .abandon(tx, || catalog::detail(&e), |r| self.db.detail(&r));
            return Err(write::either(reply));
        }
        (self.db.commit(tx, write::Recorded::NoStatement))
            .map(drop)
            .map_err(|e| self.db.detail(&e))
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns the row of `sys::jobs` of a new rebuild job, which its [`Job`] will remove.
    pub(super) fn reindex_row(&self, schema: &Schema, table: RelId, target: String) -> Job<'_, R> {
        self.job_row(schema, table, engine_ctor::JOB_REINDEX, target)
    }

    /// Returns the row of `sys::jobs` of a new job of kind `kind`, which its [`Job`] will remove.
    pub(super) fn job_row(
        &self,
        schema: &Schema,
        table: RelId,
        kind: CatCtorId,
        target: String,
    ) -> Job<'_, R> {
        let run = self.verifier.next_run();
        let job = Job {
            verifier: &self.verifier,
            table,
            run,
            kind: job_kind(schema, kind),
            target,
            started: self.clock(),
        };
        job.phase("waiting", 0.0);
        job
    }

    /// Returns what a rebuild job's thread holds of its row.
    pub(super) fn reindex_row_of(
        &self,
        schema: &Schema,
        table: RelId,
        started: Started,
    ) -> Job<'_, R> {
        self.job_row_of(schema, table, engine_ctor::JOB_REINDEX, started)
    }

    /// Returns what the thread of a job of kind `kind` holds of its row.
    pub(super) fn job_row_of(
        &self,
        schema: &Schema,
        table: RelId,
        kind: CatCtorId,
        started: Started,
    ) -> Job<'_, R> {
        Job {
            verifier: &self.verifier,
            table,
            run: started.run,
            kind: job_kind(schema, kind),
            target: started.target,
            started: started.at,
        }
    }

    /// Make the failure `at` of compaction run `run`, or none, the findings of the last
    /// compaction.
    pub(super) fn keep_compaction_findings(&self, schema: &Schema, run: i64, at: Option<String>) {
        let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
        let found: BTreeSet<Found> = at.map(Found::structure).into_iter().collect();
        let stamp = RunStamp {
            run,
            at: self.clock(),
        };
        self.verifier
            .replace_findings(schema, table, "compact", stamp, found.into(), true);
    }

    /// Keep that the open wrote over header copy `copy` as damaged, in place of the last such
    /// finding.
    pub(super) fn keep_repaired(&self, copy: u64) {
        let table = engine_relation(self.schema(), engine_rel::VERIFY_FINDINGS);
        let at = format!("page {copy}, a copy of the file header, failed its checksum");
        (self.verifier).keep_task_findings(self.schema(), table, "header", Some(at));
    }

    /// Keep what the open went on without, in place of what the last one did: the read of a page of
    /// the list of the log's lives refused as `unread` tells, and the LSN the lives left start at.
    pub(super) fn keep_unread_lives(&self, unread: Option<(PageError, Lsn)>) {
        let table = engine_relation(self.schema(), engine_rel::VERIFY_FINDINGS);
        let at = unread.map(|(refused, from)| {
            format!(
                "{refused}; it lists the histories of the file from before LSN {}, and until an open \
                 reads it a position or a backup chain of one is refused as forgotten",
                from.get()
            )
        });
        if at.is_some() || self.verifier.holds_task_findings("histories") {
            (self.verifier).keep_task_findings(self.schema(), table, "histories", at);
        }
    }

    /// Keep each bundle whose lease the open latched, with why, in place of those of an earlier open.
    pub(super) fn keep_lapsed(&self) {
        let lapsed = &self.deployed.read(&self.rt).lapsed;
        let named = lapsed.iter().map(|(bundle, why)| {
            format!("bundle {bundle} is expired: {why}; `retire bundle {bundle}` ends it")
        });
        let at = named.collect::<Vec<_>>().join("; ");
        if !at.is_empty() {
            let table = engine_relation(self.schema(), engine_rel::VERIFY_FINDINGS);
            (self.verifier).keep_task_findings(self.schema(), table, "bundles", Some(at));
        }
    }

    /// Make `found` the findings of the last rebuild of the index with catalog id `index`.
    pub(super) fn keep_reindex_findings(
        &self,
        schema: &Schema,
        index: u64,
        run: i64,
        found: BTreeSet<Found>,
    ) {
        let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
        let group = format!("reindex {index}");
        let stamp = RunStamp {
            run,
            at: self.clock(),
        };
        self.verifier
            .replace_findings(schema, table, &group, stamp, found.into(), true);
    }

    fn verify_checks(
        &self,
        scope: VerifyScope,
        holding: bool,
        waiting: HoldWait<'_>,
        job: &Job<'_, R>,
        safe: Option<&write::Txn>,
        orphaned: &mut BTreeSet<u32>,
    ) -> Result<BTreeSet<Found>, write::Error> {
        let held = if holding {
            Some(self.db.hold_vacuum(waiting)?)
        } else {
            None
        };
        let mut found = BTreeSet::new();
        let checked = self.snapshot_checks(
            scope,
            held.as_ref(),
            waiting,
            job,
            safe,
            &mut found,
            orphaned,
        );
        let damage = match checked {
            Ok(()) => return Ok(found),
            Err(e) => self.commit_log_damage(&e).ok_or(e)?,
        };
        job.phase("pages", 0.1);
        found.extend(self.db.check_pages(scope)?);
        found.insert(Found::of_page(damage).map_err(write::Error::Unread)?);
        let at = if matches!(scope, VerifyScope::Relation(_)) {
            format!("relation {}: only its pages were checked", job.target)
        } else {
            "the database: only the pages and the log were checked".to_owned()
        };
        found.insert(Found::structure(at));
        Ok(found)
    }

    /// Run the checks of `scope` over one safe snapshot, that of `safe` when given, into `found`, and add to `orphaned` the
    /// owner of each index a constraint's run met an entry naming no version in.
    fn snapshot_checks(
        &self,
        scope: VerifyScope,
        held: Option<&write::VacuumHold<'_, R>>,
        waiting: HoldWait<'_>,
        job: &Job<'_, R>,
        safe: Option<&write::Txn>,
        found: &mut BTreeSet<Found>,
        orphaned: &mut BTreeSet<u32>,
    ) -> Result<(), write::Error> {
        let holding = held.is_some();
        job.phase("waiting for a safe snapshot", 0.0);
        let snapshot = self.db.begin_verify(safe, &waiting.stop(self.rt.now()))?;
        let tx = snapshot.txn();
        job.phase("pages", 0.1);
        found.extend(self.db.check_pages(scope)?);
        job.phase("indexes", 0.4);
        let mut indexed = Vec::new();
        let checked = match held {
            Some(held) => held.check_indexes(tx, scope, &mut indexed),
            None => self.db.check_indexes(tx, scope, waiting, &mut indexed),
        };
        found.extend(indexed);
        checked?;
        if !holding {
            found.extend(self.db.check_links(scope)?);
        }
        job.phase("constraints", 0.7);
        let unadmitted = self.db.unadmitted();
        found.extend(unadmitted.iter().map(|(name, why)| {
            Found::structure(format!(
                "constraint {name}: not judged, since this build does not admit it: {why}"
            ))
        }));
        let reads = |of: &Denier, r: &BTreeSet<RelId>| {
            let judged = !unadmitted.iter().any(|(name, _)| name == of.name());
            judged
                && match scope {
                    VerifyScope::Database => true,
                    VerifyScope::Relation(rel) => r.contains(&rel),
                }
        };
        let normal = self.catalog.normal()?;
        let schema = self.catalog.checking().committed();
        let mut witnessed = BTreeSet::new();
        let within = &catalog::Within::QueryMemory;
        self.catalog.denied(
            &snapshot.store(),
            &normal,
            within,
            reads,
            |d| -> Result<(), write::Error> {
                let at = |of: &Denier, what| {
                    Found::structure(format!("constraint {}: {what}", of.id().raw()))
                };
                found.insert(match d.verdict(schema)? {
                    Verdict::Violated { of, why, .. } => {
                        let first =
                            matches!(of, Denier::Denial { .. }) || witnessed.insert(of.id());
                        match why.into_iter().next() {
                            Some(witness) if first => Found::Violation {
                                constraint: of.id().raw(),
                                witness,
                            },
                            _ => return Ok(()),
                        }
                    }
                    Verdict::Unrun { of, why } => at(&of, why),
                    Verdict::Rotten { of, rot } => at(&of, rot.to_string()),
                    Verdict::Orphaned { of, index } => {
                        orphaned.insert(index);
                        let tree = (self.db.structures().name(Owner::Tree(index)))
                            .unwrap_or_else(|| format!("tree {index}, of no relation"));
                        at(&of, format!("an entry of {tree} names no version"))
                    }
                    Verdict::Damaged(e) => Found::of_page(e).map_err(write::Error::Unread)?,
                });
                Ok(())
            },
        )?;
        if scope.covers(engine_relation(self.schema(), engine_rel::REQUESTS)) {
            found.extend(self.damaged_replies(tx)?);
        }
        if matches!(scope, VerifyScope::Database) && !self.catalog.is_unread() {
            found.extend(self.mismatches(tx)?);
        }
        if holding {
            job.phase("the file", 0.9);
            let standstill = self.db.txns().standstill();
            let report = self.file_report(standstill.hold(&self.rt));
            let found_of = |f| {
                Found::of_problem(f, |o| {
                    let name = self.db.structures().name(o);
                    name.unwrap_or_else(|| format!("{o}, of no relation"))
                })
            };
            for f in &report.findings {
                found.extend(found_of(f).map_err(write::Error::Unread)?);
            }
        }
        Ok(())
    }

    /// Check the heaps, the large values and the allocation bitmap, which hold only while nothing
    /// changes the file.
    ///
    /// Precondition: no call runs but this one.
    fn file_report(&self, still: Still<'_, R>) -> verify::Report {
        let inventory = self.db.structures().inventory(Some(self.db.txns()));
        let report = verify::verify_with(&self.pager, &inventory, Depth::FILE);
        #[cfg(test)]
        HELD_OFF.lock().unwrap().extend(still.held_off());
        drop(still);
        report
    }

    /// Returns a finding for each row of `catalog::requests` that `tx` reads whose reply does not
    /// decode by the types it holds, one for a row that does not decode, and the damage of a page
    /// that stops the read.
    fn damaged_replies(&self, tx: &write::Txn) -> Result<Vec<Found>, write::Error> {
        const BATCH: usize = 64;
        let schema = self.schema();
        let codec = Codec::<RequestRow>::new(schema);
        let mut found = Vec::new();
        let read = (self.db).each_row_of(tx, codec.relation(), BATCH, |row| {
            let damage = match codec.decode_val(schema, &row) {
                Ok(row) => row.damage(),
                Err(rot) => Some(rot.to_string()),
            };
            found.extend(damage.map(Found::structure));
            Ok::<_, write::Error>(())
        });
        if let Err(e) = read {
            let Some(write::Met::Page(page)) = e.met() else {
                return Err(e);
            };
            found.push(Found::of_page(page).map_err(write::Error::Unread)?);
        }
        Ok(found)
    }

    /// Returns a finding for each row of a `catalog::` relation the log decides, as `tx` reads
    /// them, that is absent or other than the log gives.
    fn mismatches(&self, tx: &write::Txn) -> Result<Vec<Found>, write::Error> {
        let found = self.db.mismatches(tx, &self.catalog)?;
        let found = found.into_iter().map(|u| match u {
            Mismatch::Row(at) => Ok(Found::structure(at)),
            Mismatch::Page(e) => Found::of_page(e).map_err(write::Error::Unread),
        });
        found.collect()
    }

    /// Returns the damage that quarantined the commit log when `e` is that damage met by a read,
    /// or the refusal of a transaction it causes. Returns `None` for an unreadable page.
    fn commit_log_damage(&self, e: &write::Error) -> Option<PageError> {
        let damage = self.pager.whole_cause()?;
        if matches!(damage.damage, Damage::Unreadable) {
            return None;
        }
        match e {
            write::Error::Transactions(_) => Some(damage),
            e => (e.met() == Some(write::Met::Page(damage))).then_some(damage),
        }
    }

    /// Refuse every page of the heap kept rows lie in, as if each failed its checksum.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn damage_kept_store(&self) {
        if let Ok(pages) = self.catalog.kept_pages(&self.pager) {
            for pid in pages {
                self.pager.plant_damage(pid, Damage::Checksum);
            }
        }
    }
}

impl<R: Runtime> Entered<'_, R> {
    fn verify_run(
        &self,
        schema: &Schema,
        scope: VerifyScope,
        holding: bool,
        waiting: HoldWait<'_>,
        safe: Option<&write::Txn>,
    ) -> Result<DynRows, write::Error> {
        let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
        let run = self.verifier.next_run();
        let started = self.clock();
        let job = Job {
            verifier: &self.verifier,
            table: engine_relation(schema, engine_rel::JOBS),
            run,
            kind: job_kind(schema, engine_ctor::JOB_VERIFY),
            target: match scope {
                VerifyScope::Relation(r) => schema.relation(r).name.clone(),
                VerifyScope::Database => String::new(),
            },
            started,
        };
        let mut orphaned = BTreeSet::new();
        let mut found = self.verify_checks(scope, holding, waiting, &job, safe, &mut orphaned)?;
        if self.db.admit_database().is_ok() {
            found.extend(self.mapping().findings(&found));
            for owner in orphaned {
                found.extend(self.mapping().orphaned(owner));
            }
        }
        found.extend(self.mapping().end());
        if let (VerifyScope::Database, Some(archive)) = (scope, &self.archiver)
            && let Some(why) = archive.status().failure_text()
        {
            let at = format!("the log archive `{}`: {why}", archive.dest());
            found.insert(Found::structure(at));
        }
        let keep = self.verifier.keeps();
        if !keep {
            let why = match self.verifier.pager.unarmed() {
                Some(why) => why.to_string(),
                None => "quarantined whole".to_owned(),
            };
            found.insert(Found::structure(format!(
                "the database: {why}, so the findings of this run are not kept"
            )));
        }
        let group = group(scope, schema);
        let stamp = RunStamp { run, at: started };
        let vals = self
            .verifier
            .replace_findings(schema, table, &group, stamp, found.into(), keep);
        let elem = Ty::Data {
            def: schema.relation(table).elem_def,
            args: Vec::new(),
            ctors: None,
        };
        Ok(rows(schema, elem, vals))
    }

    /// Run `verify` over the whole database with the checks that hold only with no writer as well,
    /// holding off vacuum, the background worker's included, for the whole run.
    ///
    /// Precondition: no other call runs on this database while it runs.
    pub(super) fn verified_holding(&self, schema: &Schema) -> Result<DynRows, write::Error> {
        let alone = HoldWait::unbounded(OwnThread::held_by(HeldWait::PrivateDatabase));
        self.verify_run(schema, VerifyScope::Database, true, alone, None)
    }

    /// Run `verify` as [`Entered::verified_holding`] does, for the proof of a backup. Fail with
    /// the storage failure of a read the device failed this open, in place of the findings of an
    /// open that leaves pages unchecked.
    ///
    /// Precondition: no other call runs on this database while it runs.
    pub(super) fn proved_holding(&self, schema: &Schema) -> Result<DynRows, Error> {
        if let Some(why) = self.verifier.pager.unarmed() {
            return Err(Error::storage(Failure::Unarmed(why)));
        }
        self.verified_holding(schema)
            .map_err(|e| self.write_error(TxnId::NONE, e))
    }

    /// Run `verify` over `rel`, or the whole database, at the snapshot of `safe` when given.
    /// Returns the rows it wrote.
    ///
    /// Fail with `Blocked`, checking nothing, for a call that suspends and gives no `safe`, unless
    /// the commit log's damage leaves no snapshot to wait for.
    pub(super) fn verified(
        &self,
        schema: &Schema,
        rel: Option<RelId>,
        waiting: HoldWait<'_>,
        safe: Option<&write::Txn>,
    ) -> Result<DynRows, write::Error> {
        self.db.outside_writer()?;
        self.db.outside_own_vacuum()?;
        if let (OnWait::Suspend(rerun), None) = (waiting.stop(self.rt.now()).wait, safe)
            && self.pager.whole_cause().is_none()
        {
            return Err(write::Error::Blocked {
                on: write::Awaited::SafeSnapshot,
                rerun,
            });
        }
        let scope = rel.map_or(VerifyScope::Database, VerifyScope::Relation);
        self.verify_run(schema, scope, false, waiting, safe)
    }
}

#[cfg(test)]
#[path = "tests/verify.rs"]
mod tests;

/// What the file holds of what the engine keeps in memory.
pub(super) struct HeldRows {
    /// What it holds of `verify`.
    pub(super) findings: Findings,
    /// The windows of query statistics.
    pub(super) windows: super::windows::Held,
    /// The rows of the volatile relations.
    pub(super) volatile: BTreeMap<RelId, BTreeSet<Val>>,
}

/// Returns what the file holds of `verify` and of the windows of query statistics, and the rows
/// of the volatile relations, with no kept rows when the commit log's damage leaves them
/// unreadable.
pub(super) fn held_rows<R: Runtime>(
    catalog: &Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
    schema: &Schema,
    options: &super::Sized<'_>,
    reading: Option<&mut Reading>,
) -> Result<HeldRows, OpenError> {
    let kept = match reading {
        Some(reading) => catalog.kept(reading, pager, txns).map_err(corrupt)?,
        None => Vec::new(),
    };
    let table = engine_relation(schema, engine_rel::VERIFY_FINDINGS);
    let windows = super::windows::Held::of(&kept, schema)?;
    let findings = Findings::of(kept, schema, table)?;
    let mut volatile =
        super::settings::process_options(schema, &options.shown()).map_err(corrupt)?;
    volatile.insert(table, findings.vals());
    Ok(HeldRows {
        findings,
        windows,
        volatile,
    })
}

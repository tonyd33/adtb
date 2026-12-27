//! The `reindex` command: a job with its row of `sys::jobs`, on a thread of its own, that rebuilds
//! each named index in turn.

use adtb_sys::gated::GatedWeak;

use adtb_lang::ids::engine_rel;
use adtb_lang::schema::Schema;
use adtb_lang::types::{Fields, KeyCtors, RelId, RelRef, Ty};
use adtb_store::daemon::{self, Role};
use adtb_sys::lock::Lock;

use crate::catalog::{self, engine_relation};
use crate::exec::Val;
use crate::plan::IndexId;
use crate::runtime::{Runtime, ThreadId};
use crate::steps::Reindex;
use crate::write::{self, Failure, Found, Rebuild};

use super::Engine;
use super::text::{DynRows, rows};
use super::vacuuming::Vacuums;
use super::verify::{Job, Started};

/// What the running rebuild jobs need of the engine.
pub(super) struct Jobs<R: Runtime> {
    pub(super) me: Lock<GatedWeak<Engine<R>>>,
    pub(super) threads: Lock<Vec<ThreadId>>,
    /// The jobs whose threads are about to return.
    finished: Lock<Vec<ThreadId>>,
    pub(super) vacuums: Vacuums,
}

impl<R: Runtime> Default for Jobs<R> {
    fn default() -> Self {
        Jobs {
            me: Lock::new(GatedWeak::new()),
            threads: Lock::default(),
            finished: Lock::default(),
            vacuums: Vacuums::default(),
        }
    }
}

/// What one job does.
struct Work {
    rel: RelId,
    indexes: Vec<IndexId>,
    online: bool,
    run: i64,
    target: String,
    table: RelId,
}

impl<R: Runtime> Engine<R> {
    /// Start a job rebuilding the indexes of `rel` at `positions`, or every one. Returns its key.
    pub(super) fn reindex_job(
        &self,
        schema: &Schema,
        rel: RelId,
        positions: Option<&[usize]>,
        online: bool,
    ) -> Result<DynRows, write::Error> {
        self.join_finished();
        if self.db.reindex_started().is_err() {
            return Err(write::Error::Rejected(write::Rejection::Invalid {
                detail: "a compaction of the database runs".into(),
            }));
        }
        let admitted = self.db.admit_reindex(rel);
        let indexes = admitted.and_then(|()| self.db.reindexed_ids(rel, positions));
        let indexes = indexes.inspect_err(|_| self.db.reindex_ended())?;
        let table = engine_relation(schema, engine_rel::JOBS);
        let target = schema.relation(rel).name.clone();
        let started = self.reindex_row(schema, table, target.clone()).hand_over();
        let run = started.run;
        let work = Work {
            rel,
            indexes,
            online,
            run,
            target,
            table,
        };
        self.spawn_job(Role::Reindex, move |me, mapping| {
            me.run_reindex(mapping, &work, started);
            me.db.reindex_ended();
        });
        Ok(job_rows(schema, table, run))
    }

    /// Run `body` on a thread of its own as a job of this engine, which a close stops and waits
    /// for, with the mapping point of the job's pass.
    pub(super) fn spawn_job(
        &self,
        role: Role,
        body: impl FnOnce(&Engine<R>, &write::Mapping<'_, R>) + Send + 'static,
    ) {
        let me = self.reindexing.me.lock(&self.rt).clone();
        let thread = daemon::spawn_job(&self.rt, role, move || {
            if let Some(me) = me.upgrade() {
                let me = me.enter();
                let _running = me.db.running(role.name());
                let mapping = me.db.mapping();
                body(&me, &mapping);
                drop(mapping);
                let thread = me.rt.current();
                me.reindexing.finished.lock(&me.rt).push(thread);
            }
        });
        self.reindexing.threads.lock(&self.rt).push(thread);
    }

    /// Stop the running jobs and wait for them, unless called from one, which a later stop
    /// waits for.
    pub(super) fn stop_reindexing(&self) {
        self.db.stop_rebuilds();
        let me = self.rt.current();
        let threads = std::mem::take(&mut *self.reindexing.threads.lock(&self.rt));
        for t in threads {
            if t == me {
                self.reindexing.threads.lock(&self.rt).push(t);
            } else {
                self.rt.join(t);
            }
        }
    }

    /// Join the threads of the jobs that have ended.
    pub(super) fn join_finished(&self) {
        let finished = std::mem::take(&mut *self.reindexing.finished.lock(&self.rt));
        for t in finished {
            let mut threads = self.reindexing.threads.lock(&self.rt);
            let Some(at) = threads.iter().position(|x| *x == t) else {
                continue;
            };
            threads.swap_remove(at);
            drop(threads);
            self.rt.join(t);
        }
    }

    fn run_reindex(&self, mapping: &write::Mapping<'_, R>, work: &Work, started: Started) {
        let schema = self.schema().clone();
        let schema = schema.as_ref();
        let job = self.reindex_row_of(schema, work.table, started);
        self.rebuild_all(mapping, schema, work, &job);
    }

    fn rebuild_all(
        &self,
        mapping: &write::Mapping<'_, R>,
        schema: &Schema,
        work: &Work,
        job: &Job<'_, R>,
    ) {
        let grant = match self.db.rebuild_grant(mapping) {
            Ok(g) => g,
            Err(cause) => {
                if let Some(c) = cause {
                    let at = format!("reindex of {}: {c}", work.target);
                    for &id in &work.indexes {
                        self.keep_outcome(schema, id, work.run, Some(at.clone()));
                    }
                }
                return;
            }
        };
        // Only a close ends the wait, and one leaves the indexes as they were.
        let Ok(no_vacuum) = self.db.holding_off_vacuum() else {
            return;
        };
        let phase = |p: Reindex| job.phase(p.name(), p.done());
        let turn = no_vacuum.turn();
        let marked = match self
            .catalog
            .begin_reindexing(&turn, &self.pager, self.db.txns())
        {
            Ok(marked) => marked,
            Err(e) => {
                let at = format!("reindex of {}: {}", work.target, catalog::detail(&e));
                for &id in &work.indexes {
                    self.keep_outcome(schema, id, work.run, Some(at.clone()));
                }
                return;
            }
        };
        let mut reclaimed = marked.is_some();
        for &index in &work.indexes {
            let rebuild = Rebuild {
                rel: work.rel,
                index,
                online: work.online,
                phase: &phase,
            };
            match no_vacuum.rebuild(&rebuild, &grant, mapping) {
                Ok(all_freed) => {
                    reclaimed &= all_freed;
                    self.keep_outcome(schema, index, work.run, None);
                }
                Err(Failure {
                    cause,
                    reclaimed: r,
                }) => {
                    reclaimed &= r;
                    if let Some(cause) = cause {
                        let name = self.db.index_clause(work.rel, index);
                        let at = format!("reindex of {name}: {cause}");
                        self.keep_outcome(schema, index, work.run, Some(at));
                    }
                }
            }
        }
        if let Some(marked) = marked.filter(|_| reclaimed)
            && let Err(e) = self.catalog.end_reindexing(&turn, &self.pager, marked)
        {
            self.keep_outcome(
                schema,
                work.indexes[0],
                work.run,
                Some(format!(
                    "reindex of {}: {}",
                    work.target,
                    catalog::detail(&e)
                )),
            );
        }
    }

    /// Replace the findings of the last rebuild of `index` with one saying what `failed` says.
    fn keep_outcome(&self, schema: &Schema, index: IndexId, run: i64, failed: Option<String>) {
        let found = failed.map(Found::structure).into_iter().collect();
        self.keep_reindex_findings(schema, index.get(), run, found);
    }
}

/// Returns the rows a command starting a job answers: the key of the job's row of `table`, run
/// `run`.
pub(super) fn job_rows(schema: &Schema, table: RelId, run: i64) -> DynRows {
    let ty = Ty::Record(Fields::new([(
        "job".into(),
        Ty::Key {
            rel: RelRef::Declared(table),
            ctors: KeyCtors::All,
        },
    )]));
    rows(schema, ty, vec![Val::record(vec![Val::Int(run)])])
}

//! A write path over the engine's catalog of a file of the simulator, outside a database.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use adtb_lang::check::{Checker, Compiled, check_adhoc};
use adtb_lang::kernel::{Terms, Tm, Var};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc, parse_type};
use adtb_lang::resolve::Visible;
use adtb_lang::schema::{Committed, Schema};
use adtb_lang::types::Ty;
use adtb_reference::Value;
use adtb_sim::{Config, Sim};
use adtb_testkit::corpus::migration;
use adtb_testkit::fixture::Fixture;
use adtb_testkit::load::{self, Files, Made, Running, Session, convert};

use crate::catalog::Catalog;
use crate::exec::{self, Budget, Scheduler};
use crate::runtime::Runtime;
use crate::storage::Pager;
use crate::write::{self, Setup, Txn};

/// A write path over the engine's catalog of a file of the simulator, outside a database.
pub(crate) struct WritePath<R: Runtime> {
    /// `None` once [`WritePath::into_db`] has taken it.
    db: Option<write::Database<R>>,
    catalog: Catalog,
    compiled: Compiled,
}

impl<R: Runtime> Drop for WritePath<R> {
    fn drop(&mut self) {
        if let Some(db) = &self.db
            && !std::thread::panicking()
        {
            assert_eq!(
                0,
                db.take_ends_by_drop(),
                "every transaction of the write path was committed or aborted, none dropped"
            );
        }
    }
}

impl<R: Runtime> std::fmt::Debug for WritePath<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WritePath").finish_non_exhaustive()
    }
}

/// Create the file of [`super::options`] with the engine's catalog, apply the migration adding
/// module `app` with the declarations of `f`, load its rows as
/// [`super::load::committed_noise`] does, and close the file.
fn create_loaded<R: Runtime>(rt: &R, f: &Fixture) {
    let _spend = adtb_lang::limit::Spend::unbounded();
    let _spend = adtb_lang::limit::Spend::unbounded();
    let decls = f.decls().expect("the fixture has declarations");
    let pager = Pager::create(rt.clone(), &super::options(256)).expect("the file is created");
    let (mut catalog, txns) = Catalog::create(rt.clone(), &pager).expect("the catalog");
    catalog
        .migrate(
            &pager,
            &txns,
            &migration(decls).expect("the declarations check"),
        )
        .unwrap_or_else(|e| panic!("the declarations migrate: {e:?}"));
    catalog.counters(&pager).expect("the page of counters");
    pager.close();
    let path = WritePath::start(rt, None, None).expect("the migrated file opens");
    load::load(&path, f.schema(), &f.db, Running::None);
    let pager = path.db().pager().clone();
    drop(path);
    pager.close();
}

thread_local! {
    static MADE: Made = const { RefCell::new(BTreeMap::new()) };
}

/// Returns the files of a simulator after [`WritePath::of`] made its file for `f`. Made once per
/// thread for each declarations and rows.
pub(crate) fn write_files(f: &Fixture) -> Files {
    let decls = f.decls().expect("the fixture has declarations");
    load::made_once(&MADE, decls, &f.db, Box::new(|rt| create_loaded(rt, f)))
}

/// Returns a simulator of `seed` and `config` holding the files [`write_files`] returns for `f`.
pub(crate) fn sim(seed: u64, config: Config, f: &Fixture) -> Sim {
    Sim::with_files(seed, config, write_files(f))
}

impl<R: Runtime> WritePath<R> {
    /// Create the file of [`super::options`] with the engine's catalog, apply the migration
    /// adding module `app` with the declarations of `f`, and load its rows as
    /// [`super::load::committed_noise`] does. Returns the write path over the file, each
    /// constructor of `app` at the stage `f` gives it, its queries run on `pool` when it is given.
    pub(crate) fn of(rt: &R, f: &Fixture, pool: Option<Arc<Scheduler<R>>>) -> WritePath<R> {
        create_loaded(rt, f);
        WritePath::start(rt, Some(f), pool).expect("the file opens")
    }

    /// Returns the write path [`WritePath::of`] returns, its heaps storing no value longer than
    /// `limit` bytes. The catalog's rows were written without that limit.
    pub(crate) fn of_value_limit(rt: &R, f: &Fixture, limit: u64) -> WritePath<R> {
        create_loaded(rt, f);
        WritePath::start_with(rt, Some(f), None, Some(limit)).expect("the file opens")
    }

    /// Returns the write path [`WritePath::of`] returns, over the file [`write_files`] made.
    ///
    /// Preconditions:
    /// - the runtime's files are those `write_files` returns for `f`.
    pub(crate) fn loaded(rt: &R, f: &Fixture, pool: Option<Arc<Scheduler<R>>>) -> WritePath<R> {
        WritePath::start(rt, Some(f), pool).expect("the loaded file opens")
    }

    /// Open the file [`WritePath::of`] made after a crash, recovering it. Returns `None` when
    /// the pager cannot open the file.
    pub(crate) fn reopen(rt: &R, pool: Option<Arc<Scheduler<R>>>) -> Option<WritePath<R>> {
        WritePath::start(rt, None, pool)
    }

    fn start(
        rt: &R,
        staged_by: Option<&Fixture>,
        pool: Option<Arc<Scheduler<R>>>,
    ) -> Option<WritePath<R>> {
        WritePath::start_with(rt, staged_by, pool, None)
    }

    fn start_with(
        rt: &R,
        staged_by: Option<&Fixture>,
        pool: Option<Arc<Scheduler<R>>>,
        value_limit: Option<u64>,
    ) -> Option<WritePath<R>> {
        let _spend = adtb_lang::limit::Spend::unbounded();
        let (pager, _) = Pager::open(rt.clone(), &super::options(256)).ok()?;
        if let Some(limit) = value_limit {
            pager.steps().lower_value_limit(limit);
        }
        let (catalog, txns) = Catalog::open(rt.clone(), &pager).expect("the catalog opens");
        let compiled = match staged_by {
            Some(f) => load::staged_source(catalog.source(), f.schema())
                .check()
                .expect("the staged source checks")
                .commit()
                .expect("a staged source is settled"),
            None => catalog.compiled().clone(),
        };
        let normal = norm::program(&compiled).expect("the schema normalises");
        let bindings = catalog.bindings();
        let db = write::Database::new(
            rt.clone(),
            Setup {
                schema: compiled.shared_schema().clone(),
                normal: Arc::new(normal),
                catalog: Arc::new(catalog.plan()),
                pager,
                txns: Arc::new(txns),
                bindings,
                budget: Budget::new(1 << 30),
                grant: 64 << 20,
                pool,
                options: exec::Options::default(),
                limits: Default::default(),
                structures: catalog.structures(),
            },
            &catalog.declared_indexes(),
        )
        .expect("a write path over the catalog");
        Some(WritePath {
            db: Some(db),
            catalog,
            compiled,
        })
    }

    /// Returns the write path keeping history for a retention window of `window`.
    pub(crate) fn keeping_history(mut self, window: Duration) -> WritePath<R> {
        let db = self.take_db();
        let retained = self
            .catalog
            .retained(db.pager(), db.txns())
            .expect("the retained structures");
        self.db = Some(db.with_history(retained, window).expect("history is kept"));
        self
    }

    /// Returns the catalog the write path opened, over the transactions of its database.
    pub(crate) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(crate) fn db(&self) -> &write::Database<R> {
        self.db
            .as_ref()
            .expect("a write path holds its database until it is taken")
    }

    pub(crate) fn schema(&self) -> &Arc<Committed> {
        self.compiled.shared_schema()
    }

    /// Returns the write path's database, ending the write path.
    pub(crate) fn into_db(mut self) -> write::Database<R> {
        self.take_db()
    }

    fn take_db(&mut self) -> write::Database<R> {
        self.db
            .take()
            .expect("a write path holds its database until it is taken")
    }

    pub(crate) fn compiled(&self) -> &Compiled {
        &self.compiled
    }

    /// Returns the type `text` names in the write path's schema.
    pub(crate) fn ty(&self, text: &str) -> Ty {
        let parsed = parse_type(text, Options::default())
            .ok()
            .unwrap_or_else(|_| panic!("`{text}` is not a type"));
        Checker::of_adhoc(self.schema(), Visible::all(self.schema()))
            .resolve_type(&parsed, adtb_lang::schema::FnTypes::Allowed)
            .unwrap_or_else(|d| panic!("`{text}`: {}", d.message))
    }

    /// Returns ad hoc `text` over `params`, each given as name and the text of its type, as the
    /// write path runs it.
    pub(crate) fn prepare(&self, text: &str, params: &[(&str, &str)]) -> Prepared {
        let typed: Vec<(&str, Ty)> = params.iter().map(|(n, t)| (*n, self.ty(t))).collect();
        self.prepare_typed(text, &typed)
    }

    fn prepare_typed(&self, text: &str, params: &[(&str, Ty)]) -> Prepared {
        let _spend = adtb_lang::limit::Spend::unbounded();
        let items = parse_adhoc(text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
        let tys = params
            .iter()
            .map(|(n, t)| ((*n).to_owned(), t.clone()))
            .collect();
        let adhoc = check_adhoc(&self.compiled, &items, &tys)
            .unwrap_or_else(|ds| panic!("`{text}` does not check: {ds:?}"));
        let normal = norm::adhoc(&self.compiled, &adhoc)
            .unwrap_or_else(|e| panic!("`{text}` has no normal form: {e:?}"));
        let [item] = normal.items() else {
            panic!("`{text}` holds one statement")
        };
        let params = params
            .iter()
            .map(|(n, t)| (normal.params()[*n], t.clone()))
            .collect();
        let item = *item;
        (normal.into_parts().0, item, params)
    }
}

/// A statement ready for a write path: its terms, its item, and the variable and type of each
/// parameter in the order they were given.
pub(crate) type Prepared = (Terms, Tm, Vec<(Var, Ty)>);

impl<R: Runtime> Session for WritePath<R> {
    type Txn = Txn;

    fn schema(&self) -> &Schema {
        self.compiled.schema()
    }

    fn begin(&self) -> Txn {
        self.db().begin().expect("a transaction begins")
    }

    fn hold(&self) -> Txn {
        self.db().begin_read(false).expect("a reader begins")
    }

    fn run(&self, tx: &mut Txn, text: &str, params: &[(&str, Ty, Value)]) {
        let types: Vec<(&str, Ty)> = params.iter().map(|(n, t, _)| (*n, t.clone())).collect();
        let (terms, item, typed) = self.prepare_typed(text, &types);
        let values: Vec<_> = typed
            .iter()
            .zip(params)
            .map(|((var, t), (_, _, v))| (*var, convert(self.compiled.schema(), t, v)))
            .collect();
        self.db()
            .statement(tx, &terms, item, &values, 0)
            .unwrap_or_else(|e| panic!("`{text}` loads: {e:?}"));
    }

    fn commit(&self, tx: Txn) {
        self.db().commit(tx).expect("a load commits");
    }

    fn rollback(&self, tx: Txn) {
        self.db().abort(tx).expect("a load rolls back");
    }
}

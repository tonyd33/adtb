//! Planning: the physical plan of a normal form over the catalog.
//!
//! [`with_rewrites`] is a hook for tests: while it runs, every unbounded plan its thread makes
//! applies the rewrites it names in place of the ones its caller passes.

mod aborts;
mod broken;
mod catalog;
mod document;
mod explain;
#[cfg(any(test, feature = "testing"))]
pub mod fixture;
mod ids;
mod lower;
mod programs;
mod reads;
mod terms;
mod validate;

#[cfg(test)]
mod tests;

pub use broken::Broken;
pub use catalog::{Catalog, Element, IndexDesc, RelationDesc, declared_elements};
pub use explain::{Actual, Arm, Node, Pruned, Unnamed, ctor_of, json_text};
pub use ids::{BuildId, HeapId, IndexId};
pub use lower::{plan, plan_bounded, probes};
pub use programs::{Pasts, Programs};
pub use terms::Facts;
#[cfg(any(test, feature = "testing"))]
pub use validate::counts::{Check, Checked, checked};

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use adtb_lang::kernel::{Agg, CaseArm, Terms, Tm, Var};
use adtb_lang::limit::Spent;
use adtb_lang::schema::{Committed, Schema, TypeDefKind};
use adtb_lang::types::{CtorSet, RelId, Ty};

/// A physical plan: the computation of one value from the database and the parameters.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The arena of every scalar expression of the plan.
    pub terms: Arc<Terms>,
    params: BTreeSet<Var>,
    pub root: Eval,
}

impl Plan {
    /// Returns the variables `root` reads that the caller binds.
    pub fn params(&self) -> &BTreeSet<Var> {
        &self.params
    }

    /// Returns the heaps and indexes `root` reads, its relations described by `catalog`.
    pub fn reads(&self, catalog: &Catalog) -> Reads {
        let mut out = Reads::default();
        reads::collect_eval(catalog, &self.root, &mut out);
        out
    }
}

/// The heaps and indexes a plan may read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub heaps: BTreeSet<HeapId>,
    pub indexes: BTreeSet<IndexId>,
}

/// The computation of one value in an environment of bound variables.
#[derive(Clone, Debug)]
pub enum Eval {
    /// A scalar expression of the plan's arena.
    Expr(Tm),
    Let(Var, Box<Eval>, Box<Eval>),
    If(Tm, Box<Eval>, Box<Eval>),
    /// One arm per constructor the scrutinee may hold, each binding its variable to the scrutinee's value.
    Case(Tm, Vec<CaseArm<Eval>>),
    /// Returns `Ok { value }` of the inner value, or `Err { error }` of the fault it raises.
    Try(Box<Eval>),
    Lookup(Lookup),
    Query(Box<Query>),
    Fix(Box<Fix>),
    /// Returns the `rows` of the record of the set `groups` whose `key` equals the value of `key`,
    /// or the empty set when none does.
    GroupRows {
        groups: Tm,
        key: Tm,
    },
    /// The value of a set computed from the state of the database a commit position or an
    /// instant names.
    At(Box<AtRead>),
    /// The body of a read of the past planned apart, over the schema of the version it is typed
    /// at; only an `AtRead`'s body.
    Typed(Box<TypedPlan>),
}

/// A read of the past's body planned in its own arena over the schema of the version it is
/// typed at, each of its parameters bound to the value of a term of the plan holding it.
#[derive(Clone, Debug)]
pub struct TypedPlan {
    plan: Plan,
    schema: Arc<Committed>,
    catalog: Arc<Catalog>,
    args: Vec<(Var, Tm)>,
}

impl TypedPlan {
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Returns the schema and the catalog the body is planned against.
    pub fn over(&self) -> (&Arc<Committed>, &Arc<Catalog>) {
        (&self.schema, &self.catalog)
    }

    /// Returns each parameter of the body with the term of the holding plan that binds it.
    pub fn args(&self) -> &[(Var, Tm)] {
        &self.args
    }
}

/// A read of the past: `body` evaluated at the safe snapshot `point` names.
#[derive(Clone, Debug)]
pub struct AtRead {
    /// Whether `point` is an `Instant` rather than a `Position`.
    pub instant: bool,
    pub point: Tm,
    /// The version `body` is typed at, or `None` for the version of the state `point` names.
    pub pins: Option<u64>,
    /// Read every relation by a scan of its heaps or by a key lookup, never by another index.
    pub body: Eval,
}

impl AtRead {
    /// Returns the heaps and indexes `body` reads, its relations described by `catalog`.
    pub fn reads(&self, catalog: &Catalog) -> Reads {
        let mut out = Reads::default();
        reads::collect_eval(catalog, &self.body, &mut out);
        out
    }
}

/// The row whose key index entry has the key values, fetched from the heap of its constructor.
#[derive(Clone, Debug)]
pub struct Lookup {
    pub index: IndexId,
    pub key: Vec<Tm>,
    pub routes: Vec<(u32, HeapId)>,
    /// The dereference the lookup computes.
    deref: Tm,
}

/// Pipelines that push values into one sink, and the value the sink forms from them.
#[derive(Clone, Debug)]
pub struct Query {
    pub builds: Vec<Build>,
    pub spine: Spine,
    pub sink: Sink,
    /// Set when no evaluation of the pipelines, the builds, or the sink's per-element parts
    /// aborts, whatever the database holds.
    pub total: bool,
}

/// The decisions taken once per evaluation of a query, before its pipelines run, that choose which pipelines run.
#[derive(Clone, Debug)]
pub enum Spine {
    Pipeline(Pipeline),
    Union(Vec<Spine>),
    If(Tm, Box<Spine>, Box<Spine>),
    Case(Tm, Vec<CaseArm<Spine>>),
    Let(Var, Eval, Box<Spine>),
}

/// A hash table over the distinct values its pipelines emit, keyed by `key` over `var`.
#[derive(Clone, Debug)]
pub struct Build {
    pub var: Var,
    pub key: Vec<Tm>,
    pub pipelines: Vec<Pipeline>,
}

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub source: Source,
    pub chain: Chain,
}

#[derive(Clone, Debug)]
pub enum Source {
    /// One row that binds nothing.
    Unit,
    /// One row per row of the heap, binding `var` to it.
    Scan { heap: HeapId, ctor: u32, var: Var },
}

/// Steps applied to each row in turn, then the end that consumes it.
#[derive(Clone, Debug)]
pub struct Chain {
    pub steps: Vec<Step>,
    pub end: End,
}

#[derive(Clone, Debug)]
pub enum Step {
    /// Keep the row when the expression is `True`.
    Filter(Tm),
    /// Bind the variable to the value computed in the row's environment.
    Bind(Var, Eval),
    /// Replace the row by one row per element of the set expression, binding the variable to it.
    Unnest(Var, Tm),
    /// Replace the row by one row per element of the build whose key equals `key`, binding the variable to it.
    Probe {
        build: BuildId,
        key: Vec<Tm>,
        var: Var,
    },
}

#[derive(Clone, Debug)]
pub enum End {
    /// Drop the row.
    Nothing,
    /// Push the expression's value into the query's sink.
    Emit(Tm),
    /// Pass the row to every chain.
    Fork(Vec<Chain>),
    If(Tm, Box<Chain>, Box<Chain>),
    /// Route the row by the constructor of the scrutinee's value, binding the arm's variable to it.
    Case(Tm, Vec<CaseArm<Chain>>),
    /// Probe the index with the key values, for a prefix of its fields, and route each entry by its constructor to a fetch of its row from that heap, bound to `var`; drop entries of constructors with no route.
    Index {
        index: IndexId,
        key: Vec<Tm>,
        var: Var,
        routes: Vec<Route>,
    },
    /// Probe the ordered index for the entries whose leading fields equal the key values and whose
    /// next field lies within `lo` and `hi` in the language's order, and route each as `Index`
    /// does.
    Range {
        index: IndexId,
        key: Vec<Tm>,
        lo: Option<RangeBound>,
        hi: Option<RangeBound>,
        var: Var,
        routes: Vec<Route>,
    },
}

/// One end of a range probe: the value of `value`, included when `inclusive` is set.
#[derive(Clone, Copy, Debug)]
pub struct RangeBound {
    pub value: Tm,
    pub inclusive: bool,
}

#[derive(Clone, Debug)]
pub struct Route {
    pub ctor: u32,
    pub heap: HeapId,
    /// The same one for each constructor whose rows continue alike.
    pub chain: Arc<Chain>,
}

/// Returns each chain `routes` continue with, one that routes in a row share once.
fn continued(routes: &[Route]) -> impl Iterator<Item = &Chain> {
    (routes.chunk_by(|a, b| Arc::ptr_eq(&a.chain, &b.chain))).map(|alike| &*alike[0].chain)
}

/// What a query forms from the set of values its pipelines emit.
#[derive(Clone, Debug)]
pub enum Sink {
    Set,
    Exists,
    IsEmpty,
    /// The aggregate of `body` over the emitted values, each bound to `var`.
    Agg {
        op: Agg,
        /// Whether the range always holds a value: otherwise the result is an `Option`.
        nonempty: bool,
        var: Var,
        body: Eval,
        ty: Ty,
        body_ty: Ty,
    },
    /// The user-defined aggregate `fold` of `body` over the emitted values, each bound to `var`.
    Fold {
        var: Var,
        body: Eval,
        fold: Fold,
    },
    /// One record per distinct value of `by` over the emitted values bound to `var`.
    Group {
        var: Var,
        by: Eval,
        rows: bool,
        aggs: Vec<GroupAgg>,
    },
    Top {
        count: Eval,
        keys: Vec<(Eval, bool)>,
        var: Var,
    },
    Present {
        var: Var,
        keys: Vec<(Eval, bool)>,
        take: Option<Eval>,
        after: Option<Eval>,
    },
}

/// A user-defined aggregate's parts as scalar expressions of the plan's arena.
#[derive(Clone, Debug)]
pub struct Fold {
    /// The state before the first value.
    pub init: Tm,
    /// The state after folding `value` into `state`.
    pub step: Tm,
    /// The result over `state`.
    pub finish: Tm,
    pub state: Var,
    pub value: Var,
    /// Set when the result is an `Option`: `None` over no value, `Some` of the finished state otherwise.
    pub optional: bool,
}

/// An aggregate computed per group over the group's rows.
#[derive(Clone, Debug)]
pub struct GroupAgg {
    pub field: String,
    pub op: Agg,
    pub nonempty: bool,
    pub ty: Ty,
    pub body_ty: Ty,
    pub row: Var,
    pub filter: Vec<Eval>,
    pub elem: Var,
    pub element: Eval,
    pub body: Eval,
}

/// A simultaneous least fixpoint of set variables.
#[derive(Clone, Debug)]
pub struct Fix {
    pub binds: Vec<FixBind>,
    pub body: Eval,
    /// The fixpoint term the plan computes.
    term: Tm,
}

#[derive(Clone, Debug)]
pub struct FixBind {
    pub var: Var,
    pub body: Eval,
    /// The elements the previous step added.
    pub delta: Var,
    /// A superset of the elements a step adds, over the current sets and the deltas.
    pub step: Option<Eval>,
}

/// The rewrites the planner may apply. A plan with any of them off has the same results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rewrites {
    pub index_scan: bool,
    pub index_join: bool,
    pub hash_join: bool,
    pub fuse_probe: bool,
    pub static_route: bool,
    pub prune: bool,
    pub unswitch: bool,
    pub group_agg: bool,
    pub semi_naive: bool,
    pub range_probe: bool,
    pub early_stop: bool,
    pub flatten: bool,
}

impl Rewrites {
    pub const ALL: Rewrites = Rewrites {
        index_scan: true,
        index_join: true,
        hash_join: true,
        fuse_probe: true,
        static_route: true,
        prune: true,
        unswitch: true,
        group_agg: true,
        semi_naive: true,
        range_probe: true,
        early_stop: true,
        flatten: true,
    };

    #[cfg(any(test, feature = "testing"))]
    pub const NONE: Rewrites = Rewrites {
        index_scan: false,
        index_join: false,
        hash_join: false,
        fuse_probe: false,
        static_route: false,
        prune: false,
        unswitch: false,
        group_agg: false,
        semi_naive: false,
        range_probe: false,
        early_stop: false,
        flatten: false,
    };
}

impl Default for Rewrites {
    fn default() -> Rewrites {
        Rewrites::ALL
    }
}

thread_local! {
    static FORCED: Cell<Option<Rewrites>> = const { Cell::new(None) };
}

/// Run `f` with every unbounded plan this thread makes applying `rewrites`, whatever rewrites
/// its caller passes, and returns its result. A nested call restores the outer setting when it
/// returns.
#[doc(hidden)]
#[cfg(any(test, feature = "testing"))]
pub fn with_rewrites<T>(rewrites: Rewrites, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Rewrites>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCED.set(self.0);
        }
    }
    let _restore = Restore(FORCED.replace(Some(rewrites)));
    f()
}

fn forced() -> Option<Rewrites> {
    FORCED.get()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub rewrites: Rewrites,
}

/// Why a term has no plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The term calls the Wasm or host function, or the user-defined aggregate, of this name.
    UserCode(String),
    /// The term is a write, a block, a transition read or a history read.
    NotAQuery(&'static str),
    /// The term breaks this guarantee of the checker or normaliser.
    Internal(Broken),
    /// Under [`plan_bounded`], the term reads `ctors` of `rel` where no index covering them
    /// has leading fields among `fields`, the fields its conditions fix.
    Unbounded {
        rel: RelId,
        ctors: CtorSet,
        fields: Vec<String>,
    },
    /// Under [`plan_bounded`], the term holds this operator.
    Outside(&'static str),
    /// A read of the past typed at an earlier version reads this relation, which the database
    /// no longer stores with each constructor and key field that version gives it.
    Unstored { version: u64, rel: String },
    /// Planning spent past the allowance of the text this thread compiles.
    Spent(Spent),
}

impl Error {
    /// Returns the broken guarantee this error holds, or the error itself when it is of another
    /// class.
    pub fn broken(self) -> Result<Broken, Error> {
        match self {
            Error::Internal(b) => Ok(b),
            e => Err(e),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UserCode(name) => write!(f, "a plan cannot run user-defined code yet: `{name}`"),
            Error::NotAQuery(what) => write!(f, "a plan computes a query, not {what}"),
            Error::Internal(what) => write!(f, "a broken invariant: {what}"),
            Error::Unbounded { rel, fields, .. } => {
                write!(
                    f,
                    "no index probe reaches relation {} on ({})",
                    rel.0,
                    fields.join(", ")
                )
            }
            Error::Outside(what) => write!(f, "`{what}` is outside the bound"),
            Error::Unstored { version, rel } => write!(
                f,
                "a read of the past of `{rel}` as version {version} declares it"
            ),
            Error::Spent(spent) => spent.fmt(f),
        }
    }
}

/// Returns `ty` with every newtype at its top replaced by its representation, down to a base, a
/// sum or another type that is no newtype.
pub fn repr(schema: &Schema, ty: &Ty) -> Ty {
    shown(schema, ty).into_owned()
}

/// Returns the type [`repr`] returns, `ty` itself when it names no newtype.
pub(crate) fn shown<'t>(schema: &Schema, ty: &'t Ty) -> Cow<'t, Ty> {
    let mut t = Cow::Borrowed(ty);
    while let Ty::Data { def, args, .. } = &*t {
        match &schema.ty(*def).kind {
            TypeDefKind::Newtype { base, .. } => t = Cow::Owned(base.subst(args)),
            TypeDefKind::Sum { .. } => break,
        }
    }
    t
}

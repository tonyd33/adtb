//! Define the typed kernel: terms, primitives, aggregates and their store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::schema::{Committed, Generator, Schema};
use crate::span::Span;
use crate::types::*;

#[path = "kernel_access.rs"]
mod access;
#[path = "kernel_build.rs"]
mod build;
#[path = "kernel_ends.rs"]
mod ends;
#[path = "kernel_frees.rs"]
mod frees;
#[path = "kernel_prim.rs"]
mod prim_ty;
pub(crate) use prim_ty::is_integer;
#[path = "kernel_sets.rs"]
mod sets;
#[cfg(test)]
#[path = "tests/kernel.rs"]
mod tests;
#[path = "kernel_valid.rs"]
mod valid;

pub use access::Form;
pub use build::Build;
pub use ends::{Kept, Write};
pub use frees::{Frees, Vars};
#[cfg(test)]
pub(crate) use prim_ty::comparable;
pub(crate) use prim_ty::{Bounds, fixed_operands, prim_ty};
pub(crate) use sets::{TmMap, TmSet};

pub use valid::{
    Body, Invalid, Valid, ValidTerms, assert_valid, validate, validate_node, validate_normal,
    validate_placed, validate_typed,
};
pub(crate) use valid::{assert_valid_bounded, validate_bounded};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tm(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Var(pub u32);

/// Where a term was written in the text it was checked from. It takes no part in a term's
/// equality or hash.
#[derive(Clone, Copy, Debug)]
pub struct Site(Span);

impl Site {
    pub fn span(self) -> Span {
        self.0
    }
}

impl PartialEq for Site {
    fn eq(&self, _: &Site) -> bool {
        true
    }
}

impl Eq for Site {}

impl Hash for Site {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

/// A schema version a text states: its number and its hash, `None` where an example elides it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StatedVersion(Box<Stated>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Stated {
    number: u64,
    hash: Option<[u8; 32]>,
    site: Site,
}

impl StatedVersion {
    /// Preconditions: the hash of `v`, when stated, is 64 hex digits.
    pub fn of(v: &crate::ast::Version) -> StatedVersion {
        let hash = v.hash.as_deref().map(|h| {
            let mut bytes = [0; 32];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).expect("a hash is hex digits");
            }
            bytes
        });
        StatedVersion(Box::new(Stated {
            number: v.number,
            hash,
            site: Site(v.span),
        }))
    }

    /// Returns the version stated at `site` in place of where it was read.
    pub fn sited(&self, site: Site) -> StatedVersion {
        StatedVersion(Box::new(Stated { site, ..*self.0 }))
    }

    pub fn number(&self) -> u64 {
        self.0.number
    }

    pub fn hash(&self) -> Option<&[u8; 32]> {
        self.0.hash.as_ref()
    }

    /// Returns where the version was read, or where the text sent reaches the function stating
    /// it: a call of the function, or where it is named as a value.
    pub fn site(&self) -> Site {
        self.0.site
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    /// An integer at the node's integer type.
    Int(i128),
    /// The unscaled digits of a decimal at the node's scale.
    Decimal(i128),
    Float(f64),
    /// NFC text.
    Text(String),
    /// Microseconds.
    Duration(i64),
}

/// Hash a constant by its variant alone, so a term's hash is that of its shape.
impl Hash for Const {
    fn hash<H: Hasher>(&self, h: &mut H) {
        std::mem::discriminant(self).hash(h);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Prim {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Neg,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    CheckedAdd,
    CheckedSub,
    CheckedMul,
    CheckedDiv,
    CheckedRem,
    CheckedNeg,
    DecimalDiv,
    Round,
    Rescale,
    Abs,
    /// A numeric conversion to the node's type, or to its `Option` when checked.
    Convert {
        checked: bool,
    },
    Wrap,
    Unwrap,
    KeyValue,
    ParseUuid,
    ToText,
    BytesLen,
    ScalarLen,
    GraphemeLen,
    StartsWith,
    EndsWith,
    Contains,
    Matches,
    Lower,
    Upper,
    Fold,
    Collate,
    Utf8,
    Bytes,
    Micros,
    Millis,
    Seconds,
    Minutes,
    Hours,
    Days,
    Weeks,
    Months,
    Years,
    AddPeriod,
    Zoned,
    InZone,
    ToInstant,
    Span,
    Start,
    End,
    Overlaps,
    Covers,
    /// `T.parse(t)`, at the node's type `Option T`.
    Parse,
    Print,
    /// The rows of the files a path names, at the node's type `Set T`; `pins` is the version the
    /// files' constructor names are read at, the caller's when `None`.
    ReadFile {
        format: FileFormat,
        pins: Option<StatedVersion>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileFormat {
    Csv,
    Ndjson,
    Parquet,
    Arrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Agg {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    User(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transition {
    Inserted,
    Deleted,
    Prior,
}

/// An arm of a `case`: the constructor it takes, the variable it binds to the value and what it
/// makes.
#[derive(Clone, Copy, PartialEq, Hash)]
pub struct CaseArm<T> {
    pub ctor: u32,
    pub var: Var,
    pub body: T,
}

/// `(CTOR, VAR, BODY)`, as the kernel probes print an arm.
impl<T: std::fmt::Debug> std::fmt::Debug for CaseArm<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (self.ctor, self.var, &self.body).fmt(f)
    }
}

/// Where an index field stands: the relation or stored view the index is of, the index's position
/// there and the field's in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexFieldAt<O> {
    pub of: O,
    pub index: usize,
    pub field: usize,
}

/// What an arena holds a type for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Typed {
    Term(Tm),
    Var(Var),
}

#[derive(Clone, Debug, PartialEq, Hash)]
pub enum Kind {
    Var(Var),
    Const(Const),
    Prim(Prim, Vec<Tm>),
    /// Fields sorted by name.
    Record(Vec<(String, Tm)>),
    Field(Tm, String),
    /// A constructor value of the node's sum, every field given, sorted by name.
    Ctor {
        ctor: u32,
        fields: Vec<(String, Tm)>,
    },
    /// One arm per constructor of the scrutinee's constructor set, in constructor order.
    Case {
        scrutinee: Tm,
        arms: Vec<CaseArm<Tm>>,
    },
    If(Tm, Tm, Tm),
    Let(Var, Tm, Tm),
    Lam(Var, Tm),
    App(Tm, Tm),
    Call {
        func: FnId,
        type_args: Vec<Ty>,
        args: Vec<Tm>,
        site: Site,
    },
    Caller,
    Key(Tm),
    KeyOf(RelId, Tm),
    /// The row a key names, of a constructor of `admits` (`None` for every constructor of the
    /// key's relation); a key naming no row of `admits` faults `NoSuchRow`. `reference` when the
    /// key is a reference field of a row of the snapshot.
    Deref {
        key: Tm,
        reference: bool,
        admits: Option<CtorSet>,
    },
    Tag(Tm),
    Try(Tm),
    Rel(RelId, Option<CtorSet>),
    Transition(Transition, RelId, Option<CtorSet>),
    Restrict(Tm, CtorSet),
    EmptySet,
    Singleton(Tm),
    Union(Tm, Tm),
    For(Var, Tm, Tm),
    IsEmpty(Tm),
    Exists(Tm),
    Agg {
        op: Agg,
        var: Var,
        source: Tm,
        body: Tm,
    },
    Group {
        var: Var,
        source: Tm,
        by: Tm,
    },
    Top {
        count: Tm,
        keys: Vec<(Tm, bool)>,
        var: Var,
        source: Tm,
    },
    Fix(Vec<(Var, Tm)>, Tm),
    Fresh(Generator, RelId),
    /// The value `Fresh(generator, rel)` draws at its occurrence numbered `occurrence`, one per
    /// value of the variables `scope` reads.
    Placeholder {
        occurrence: u32,
        generator: Generator,
        rel: RelId,
        scope: Vec<Tm>,
    },
    Only(Tm),
    /// `body` read at the state `point` names; `pins` is the version `body` is typed at, or
    /// `None` for the version of that state.
    At {
        instant: bool,
        point: Tm,
        pins: Option<StatedVersion>,
        body: Tm,
    },
    /// `body` read at the state `point` names, as `At`'s, its body typed at the version it holds
    /// and kept in that version's arena, each of its free variables bound to the value of the arg
    /// at its position.
    AtApart {
        instant: bool,
        point: Tm,
        pins: Option<StatedVersion>,
        body: Apart,
        args: Vec<Tm>,
    },
    /// The final result delivered in order; each key is `(expr, desc)` over `var`.
    Present {
        var: Var,
        source: Tm,
        keys: Vec<(Tm, bool)>,
        take: Option<Tm>,
        after: Option<Tm>,
    },
    Reject(Tm),
    /// A position exhaustiveness proves no evaluation reaches.
    Unreachable,
    Skip,
    /// Insert every row of the set, whole rows with their fills explicit.
    Insert(RelId, Tm),
    /// Delete every row of the set that is a row of the relation in the snapshot.
    Delete(RelId, Tm),
    /// Replace each row of the set, a row of the relation in the snapshot, by the function's value on it; fail with `KeyChanged` when that value has another key, and leave the row alone when it is equal.
    Replace(RelId, Tm, Tm),
    /// Insert each row of `rows` that no snapshot row matches on `on`; for each one that a snapshot row matches, evaluate the write `otherwise` instead, with `old` bound to the snapshot row and `new` to the proposed one. Insert the proposed row without evaluating `otherwise` when a conflict's constructor is outside `old`'s type.
    Upsert {
        rel: RelId,
        rows: Tm,
        on: Conflict,
        old: Var,
        new: Var,
        otherwise: Tm,
        /// Whether a binding of this upsert is one row rather than a set.
        single: bool,
    },
    /// Evaluate `insert`, an `Insert` or `Upsert` whose rows are a `For` over one source relation, record by record; insert a row into `into` for each record whose computation reaches `Reject` or fails to convert, in place of its rows.
    Rejects {
        into: RelId,
        insert: Tm,
    },
    /// Join the effects of every write; their order chooses nothing.
    Par(Vec<Tm>),
    /// Reject the statement with the text as a user error.
    Fail(Tm),
    /// Join the write's effects to the statement's and bind the variable to the rows it binds: a `Replace`'s new values, an `Upsert`'s binding, the rows a `Rejects` inserts into its target.
    LetBang(Var, Tm, Tm),
    /// Join the write's effects to the statement's. Returns the second term's value.
    Block(Tm, Tm),
    /// Run the block as one statement against one snapshot, under the options. Returns the block's result.
    Transact(Tm, TxnOptions),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Conflict {
    Key,
    /// The unique at this position of the relation's indexes.
    Unique(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Durability {
    Local,
    Quorum,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TxnOptions {
    pub retry: Option<u64>,
    pub read_only: bool,
    pub deferrable: bool,
    pub durability: Option<Durability>,
}

/// One field of an index.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexField {
    /// The field's value at a row that holds every constructor `path` names.
    pub value: Tm,
    /// The steps of an element that is a path through a constructor of a value-level sum; empty for any other element.
    pub path: Vec<PathStep>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathStep {
    Field(String),
    /// The value the steps before it reach holds this constructor.
    Ctor(u32),
}

/// The body of a read of the past kept in the arena of the schema version it is typed at. Two
/// are equal only when they are the same body.
#[derive(Clone, Debug)]
pub struct Apart(Arc<ApartBody>);

#[derive(Debug)]
struct ApartBody {
    version: u64,
    schema: Arc<Committed>,
    terms: Arc<Terms>,
    body: Tm,
    frees: Vec<Var>,
}

impl Apart {
    /// Returns `body` of `terms`, typed at `schema`, the schema of version `version`.
    pub fn of(version: u64, schema: Arc<Committed>, terms: Arc<Terms>, body: Tm) -> Apart {
        let frees = Frees::default().of(&terms, body).iter().copied().collect();
        Apart(Arc::new(ApartBody {
            version,
            schema,
            terms,
            body,
            frees,
        }))
    }

    pub fn version(&self) -> u64 {
        self.0.version
    }

    pub fn schema(&self) -> &Arc<Committed> {
        &self.0.schema
    }

    pub fn terms(&self) -> &Arc<Terms> {
        &self.0.terms
    }

    pub fn body(&self) -> Tm {
        self.0.body
    }

    /// Returns the variables free in the body, in order.
    pub fn frees(&self) -> &[Var] {
        &self.0.frees
    }
}

impl PartialEq for Apart {
    fn eq(&self, other: &Apart) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Hash for Apart {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (self.0.version, self.0.body, &self.0.frees).hash(h);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub kind: Kind,
    pub ty: Ty,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VarInfo {
    pub name: String,
    pub ty: Ty,
}

/// What [`Terms::search`] does at one term.
#[derive(Debug)]
pub enum Search {
    Found,
    /// Visit these terms next, in order.
    Into(Vec<Tm>),
}

/// The state of one [`Terms::renamed`]: each variable's image and each term's copy.
struct Renaming {
    vars: BTreeMap<Var, Var>,
    copies: TmMap<Tm>,
}

/// How many terms and variables an arena holds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Extent {
    pub(crate) terms: usize,
    pub(crate) vars: usize,
}

/// An arena of typed kernel terms. A term may be shared by several parents.
#[derive(Clone, Debug, Default)]
pub struct Terms {
    /// The arena this one extends: its terms and variables are this arena's first, numbered as
    /// there, and `nodes` and `vars` hold only those added after them.
    base: Option<Arc<Terms>>,
    /// The terms and variables of `base`.
    offset: Extent,
    nodes: Vec<Node>,
    vars: Vec<VarInfo>,
    pub(crate) transport_fields: BTreeSet<Tm>,
    broken: Option<Invalid>,
}

impl PartialEq for Terms {
    fn eq(&self, other: &Terms) -> bool {
        let Terms {
            base: _,
            offset: _,
            nodes: _,
            vars: _,
            transport_fields: _,
            broken,
        } = self;
        self.len() == other.len()
            && self.var_count() == other.var_count()
            && self.iter().eq(other.iter())
            && self.vars().eq(other.vars())
            && *broken == other.broken
            && self.iter_transport().eq(other.iter_transport())
    }
}

impl Terms {
    /// Returns an arena holding every term and variable of `base`, under the same numbers, that
    /// adds its own after them and shares `base`'s.
    pub fn extending(base: Arc<Terms>) -> Terms {
        Terms {
            offset: Extent {
                terms: base.len(),
                vars: base.var_count(),
            },
            broken: base.broken.clone(),
            base: Some(base),
            ..Terms::default()
        }
    }

    /// Returns the arenas this one extends and itself, the first extending none.
    fn layers(&self) -> Vec<&Terms> {
        let mut layers = vec![self];
        while let Some(b) = layers[layers.len() - 1].base.as_deref() {
            layers.push(b);
        }
        layers.reverse();
        layers
    }

    fn iter_transport(&self) -> impl Iterator<Item = &Tm> {
        self.layers()
            .into_iter()
            .flat_map(|l| l.transport_fields.iter())
    }

    /// Returns the position in `nodes` of term `tm` and in `vars` of variable `var`, both added
    /// here.
    fn own(&self, tm: usize, var: usize) -> Extent {
        Extent {
            terms: tm
                .checked_sub(self.offset.terms)
                .expect("only the terms an arena adds itself change"),
            vars: self.own_var(var),
        }
    }

    fn own_var(&self, var: usize) -> usize {
        var.checked_sub(self.offset.vars)
            .expect("only the variables an arena adds itself change")
    }

    /// Returns whether the field access `t` copies its row's field through `with`.
    #[must_use]
    pub fn is_transport(&self, t: Tm) -> bool {
        self.transport_fields.contains(&t) || self.base.as_ref().is_some_and(|b| b.is_transport(t))
    }

    /// Returns the first node built here that breaks its kind's typing rule, with the rule.
    pub fn broken(&self) -> Option<&Invalid> {
        self.broken.as_ref()
    }

    /// Record the arena broken at `at` for `reason`, unless it already is.
    pub(crate) fn break_at(&mut self, at: Tm, reason: String) {
        self.broken.get_or_insert(Invalid::new(at, reason));
    }

    fn add(&mut self, kind: Kind, ty: Ty) -> Tm {
        self.nodes.push(Node { kind, ty });
        Tm(self.len() as u32 - 1)
    }

    /// Returns a new node of `kind` at `ty`, which may break its kind's typing rule.
    #[cfg(any(test, feature = "testing"))]
    pub fn add_ill_typed(&mut self, kind: Kind, ty: Ty) -> Tm {
        self.add(kind, ty)
    }

    /// Returns the type of `at`, then each type argument it applies when it is a call.
    pub(crate) fn types_of(&self, at: Typed) -> impl Iterator<Item = &Ty> {
        let (ty, args): (&Ty, &[Ty]) = match at {
            Typed::Var(x) => (&self.var_info(x).ty, &[]),
            Typed::Term(t) => match self.kind(t) {
                Kind::Call { type_args, .. } => (self.ty(t), type_args),
                _ => (self.ty(t), &[]),
            },
        };
        std::iter::once(ty).chain(args)
    }

    /// Change by `f` each type [`Terms::types_of`] gives of `at`, which this arena added.
    pub(crate) fn map_types_of(&mut self, at: Typed, f: impl Fn(&mut Ty)) {
        match at {
            Typed::Var(x) => {
                let at = self.own_var(x.0 as usize);
                f(&mut self.vars[at].ty);
            }
            Typed::Term(t) => {
                let at = self.own(t.0 as usize, self.offset.vars).terms;
                let node = &mut self.nodes[at];
                f(&mut node.ty);
                if let Kind::Call { type_args, .. } = &mut node.kind {
                    type_args.iter_mut().for_each(&f);
                }
            }
        }
    }

    pub(crate) fn set_var_type(&mut self, x: Var, ty: Ty) {
        let at = self.own_var(x.0 as usize);
        self.vars[at].ty = ty;
    }

    /// Replace the kind and type of each term from `tm` on, in order, and the type of each
    /// variable from `var` on.
    pub(crate) fn retype(&mut self, tm: usize, var: usize, nodes: Vec<(Kind, Ty)>, vars: Vec<Ty>) {
        let Extent {
            terms: tm,
            vars: var,
        } = self.own(tm, var);
        for (node, (kind, ty)) in self.nodes[tm..].iter_mut().zip(nodes) {
            node.kind = kind;
            node.ty = ty;
        }
        for (info, ty) in self.vars[var..].iter_mut().zip(vars) {
            info.ty = ty;
        }
    }

    pub fn len(&self) -> usize {
        self.offset.terms + self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns every node of the arena, in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = &Node> {
        self.layers().into_iter().flat_map(|l| l.nodes.iter())
    }

    /// Returns the body of each read of the past kept apart in the arena, with the read's type.
    pub fn aparts(&self) -> impl Iterator<Item = (&Apart, &Ty)> {
        self.iter().filter_map(|n| match &n.kind {
            Kind::AtApart { body, .. } => Some((body, &n.ty)),
            _ => None,
        })
    }

    /// Returns `root` with each term under it that `image` maps replaced by its image, every
    /// term above a replaced one rebuilt as `Build::rebuild_kept` rebuilds it, and every other
    /// term shared. `image` takes a term and its children as substituted, once per term, children
    /// before parents. Record the arena broken at an image whose type is not a subtype of the
    /// type of the term it replaces.
    pub fn substitute(
        &mut self,
        schema: &Schema,
        root: Tm,
        mut image: impl FnMut(&mut Terms, Tm, &[Tm]) -> Option<Tm>,
    ) -> Tm {
        let mut done: TmMap<Tm> = TmMap::default();
        let mut stack = vec![(root, false)];
        while let Some((t, ready)) = stack.pop() {
            if done.contains_key(&t) {
                continue;
            }
            let children = self.children(t);
            if !ready {
                stack.push((t, true));
                stack.extend(children.iter().rev().map(|&c| (c, false)));
                continue;
            }
            let new: Vec<Tm> = children.iter().map(|c| done[c]).collect();
            let s = match image(self, t, &new) {
                Some(s) => {
                    let (got, want) = (&self.node(s).ty, &self.node(t).ty);
                    if !crate::schema::subtype(schema, got, want) {
                        let reason = format!(
                            "the image of {t:?} is `{}`, not a subtype of `{}`",
                            schema.show_ty(got),
                            schema.show_ty(want)
                        );
                        self.break_at(s, reason);
                    }
                    s
                }
                None if new == children => t,
                None => Build::new(schema, self).rebuild_kept(t, &new),
            };
            done.insert(t, s);
        }
        done[&root]
    }

    pub fn var(&mut self, name: &str, ty: Ty) -> Var {
        self.vars.push(VarInfo {
            name: name.to_string(),
            ty,
        });
        Var(self.var_count() as u32 - 1)
    }

    /// Returns a new variable with the name and type of `v`.
    pub(crate) fn var_like(&mut self, v: Var) -> Var {
        let info = self.var_info(v).clone();
        self.var(&info.name, info.ty)
    }

    pub fn node(&self, t: Tm) -> &Node {
        let at = t.0 as usize;
        match &self.base {
            Some(b) if at < self.offset.terms => b.node(t),
            _ => &self.nodes[at - self.offset.terms],
        }
    }

    pub fn kind(&self, t: Tm) -> &Kind {
        &self.node(t).kind
    }

    pub fn ty(&self, t: Tm) -> &Ty {
        &self.node(t).ty
    }

    /// Returns the primitive `t` applies, if `t` is a primitive application.
    #[cfg(test)]
    pub(crate) fn prim_of(&self, t: Tm) -> Option<&Prim> {
        match self.kind(t) {
            Kind::Prim(p, _) => Some(p),
            _ => None,
        }
    }

    pub fn var_info(&self, v: Var) -> &VarInfo {
        let at = v.0 as usize;
        match &self.base {
            Some(b) if at < self.offset.vars => b.var_info(v),
            _ => &self.vars[at - self.offset.vars],
        }
    }

    /// Returns every variable of the arena, in order of number.
    pub fn vars(&self) -> impl Iterator<Item = &VarInfo> {
        self.layers().into_iter().flat_map(|l| l.vars.iter())
    }

    pub fn var_count(&self) -> usize {
        self.offset.vars + self.vars.len()
    }

    /// Returns the direct subterms of `t`, in evaluation order.
    pub fn children(&self, t: Tm) -> Vec<Tm> {
        self.kind(t).children()
    }

    /// Returns whether a read of the past is reachable from `t`.
    pub fn reads_the_past(&self, t: Tm) -> bool {
        let (mut seen, mut todo) = (TmSet::default(), vec![t]);
        while let Some(t) = todo.pop() {
            if !seen.insert(t) {
                continue;
            }
            if let Kind::At { .. } | Kind::AtApart { .. } = self.kind(t) {
                return true;
            }
            todo.extend(self.children(t));
        }
        false
    }

    /// Returns the fingerprint of the term `root`: equal for two terms that differ only in the
    /// values of their constants and the numbering of their terms and variables.
    pub fn fingerprint(&self, root: Tm) -> [u8; 8] {
        let mut h = std::hash::DefaultHasher::new();
        let mut vars: HashMap<Var, u32> = HashMap::new();
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            let kind = self.kind(t);
            let children = kind.children();
            self.ty(t).hash(&mut h);
            let mut number = |v: Var| {
                let next = vars.len() as u32;
                Var(*vars.entry(v).or_insert(next))
            };
            let shape = kind.with_children(&vec![Tm(0); children.len()]);
            shape.with_vars(&mut number).hash(&mut h);
            stack.extend(children.into_iter().rev());
        }
        h.finish().to_be_bytes()
    }

    /// Returns whether `p` holds of the kind of `t` or of any term under it, visiting each term
    /// once, in evaluation order, on a stack of its own.
    pub fn any(&self, t: Tm, mut p: impl FnMut(&Kind) -> bool) -> bool {
        self.search(t, |s| {
            let k = self.kind(s);
            if p(k) {
                Search::Found
            } else {
                Search::Into(k.children())
            }
        })
    }

    /// Returns whether `step` finds a term among `t` and the terms it leads to, visiting each
    /// term once, in the order `step` lists them, on a stack of its own.
    ///
    /// Preconditions:
    /// - `step` returns the same for a term on every path to it.
    pub fn search(&self, t: Tm, mut step: impl FnMut(Tm) -> Search) -> bool {
        let mut seen = TmSet::default();
        let mut stack = vec![t];
        while let Some(s) = stack.pop() {
            if !seen.insert(s) {
                continue;
            }
            match step(s) {
                Search::Found => return true,
                Search::Into(next) => stack.extend(next.into_iter().rev()),
            }
        }
        false
    }

    /// Returns whether `t` or a subterm of it is a write term.
    pub fn writes(&self, t: Tm) -> bool {
        self.any(t, Kind::is_write)
    }

    /// Returns a copy of `t` that reads and binds each variable of `map` as its image and binds
    /// afresh every variable a copied subterm binds, sharing each subterm that neither binds nor
    /// has free a variable so renamed.
    ///
    /// Preconditions:
    /// - `frees` holds free variables of terms of this arena only.
    /// - No node of this arena is ever rewritten in place.
    pub(crate) fn renamed(&mut self, t: Tm, map: &BTreeMap<Var, Var>, frees: &mut Frees) -> Tm {
        let mut r = Renaming {
            vars: map.clone(),
            copies: TmMap::default(),
        };
        self.copy_renamed(t, &mut r, frees)
    }

    /// Returns the variables `t` itself binds.
    fn binders(&self, t: Tm) -> Vec<Var> {
        let mut out = Vec::new();
        let k = self.kind(t);
        if !matches!(k, Kind::Var(_)) {
            k.with_vars(&mut |v| {
                out.push(v);
                v
            });
        }
        out
    }

    fn copy_renamed(&mut self, t: Tm, r: &mut Renaming, frees: &mut Frees) -> Tm {
        if let Some(&c) = r.copies.get(&t) {
            return c;
        }
        let renames = frees.of(self, t).iter().any(|v| r.vars.contains_key(v))
            || self.binders(t).iter().any(|v| r.vars.contains_key(v));
        if !renames {
            return t;
        }
        let node = self.node(t).clone();
        let kind = node.kind.with_vars(&mut |v| match r.vars.get(&v) {
            Some(&x) => x,
            None => {
                let x = self.var_like(v);
                r.vars.insert(v, x);
                x
            }
        });
        let children: Vec<Tm> = kind
            .children()
            .into_iter()
            .map(|c| self.copy_renamed(c, r, frees))
            .collect();
        let c = self.add(kind.with_children(&children), node.ty);
        if self.is_transport(t) {
            self.transport_fields.insert(c);
        }
        r.copies.insert(t, c);
        c
    }
}

impl Kind {
    /// Returns whether this delivers the final result in the order of its keys.
    pub fn is_present(&self) -> bool {
        matches!(self, Kind::Present { .. })
    }

    /// Returns whether this is a fixpoint, whose variables take a new value each round.
    pub fn is_fix(&self) -> bool {
        matches!(self, Kind::Fix(..))
    }

    /// Returns whether this is a write term, `fail` included.
    pub fn is_write(&self) -> bool {
        self.written().is_some() || matches!(self, Kind::Fail(_))
    }

    /// Returns the relation this write term writes, `None` for `fail` and every other term.
    pub fn written(&self) -> Option<RelId> {
        self.write().map(Write::rel)
    }

    /// Returns the source of a fold over a set's elements and the body it folds each element
    /// with, the body `None` for `exists` and `is_empty`: a built-in aggregate, `exists` or
    /// `is_empty`. Returns `None` for any other term, a user aggregate among them.
    pub fn fold(&self) -> Option<(Tm, Option<Tm>)> {
        match self {
            Kind::Agg {
                op, source, body, ..
            } if !matches!(op, Agg::User(_)) => Some((*source, Some(*body))),
            Kind::Exists(s) | Kind::IsEmpty(s) => Some((*s, None)),
            _ => None,
        }
    }

    /// Returns the kind with the version it states read at `site`, `None` when it states none.
    pub fn sited(&self, site: Site) -> Option<Kind> {
        Some(match self {
            Kind::At {
                instant,
                point,
                pins: Some(v),
                body,
            } => Kind::At {
                instant: *instant,
                point: *point,
                pins: Some(v.sited(site)),
                body: *body,
            },
            _ => return None,
        })
    }

    /// Returns the direct subterms, in evaluation order.
    pub fn children(&self) -> Vec<Tm> {
        match self {
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Caller
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Fresh(..)
            | Kind::Unreachable
            | Kind::Skip => Vec::new(),
            Kind::Prim(_, xs) | Kind::Par(xs) | Kind::Placeholder { scope: xs, .. } => xs.clone(),
            Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => {
                fs.iter().map(|(_, t)| *t).collect()
            }
            Kind::Field(x, _)
            | Kind::Key(x)
            | Kind::KeyOf(_, x)
            | Kind::Deref { key: x, .. }
            | Kind::Tag(x)
            | Kind::Try(x)
            | Kind::Restrict(x, _)
            | Kind::Singleton(x)
            | Kind::IsEmpty(x)
            | Kind::Exists(x)
            | Kind::Only(x)
            | Kind::Reject(x)
            | Kind::Insert(_, x)
            | Kind::Delete(_, x)
            | Kind::Fail(x)
            | Kind::Transact(x, _)
            | Kind::Rejects { insert: x, .. }
            | Kind::Lam(_, x) => vec![*x],
            Kind::Upsert {
                rows, otherwise, ..
            } => vec![*rows, *otherwise],
            Kind::Case { scrutinee, arms } => std::iter::once(*scrutinee)
                .chain(arms.iter().map(|a| a.body))
                .collect(),
            Kind::If(a, b, c) => vec![*a, *b, *c],
            Kind::Let(_, a, b)
            | Kind::LetBang(_, a, b)
            | Kind::Union(a, b)
            | Kind::For(_, a, b)
            | Kind::Replace(_, a, b)
            | Kind::Block(a, b)
            | Kind::App(a, b) => vec![*a, *b],
            Kind::Call { args, .. } => args.clone(),
            Kind::Agg { source, body, .. } => vec![*source, *body],
            Kind::Group { source, by, .. } => vec![*source, *by],
            Kind::Top {
                count,
                keys,
                source,
                ..
            } => std::iter::once(*count)
                .chain(std::iter::once(*source))
                .chain(keys.iter().map(|(k, _)| *k))
                .collect(),
            Kind::Fix(binds, body) => binds
                .iter()
                .map(|(_, t)| *t)
                .chain(std::iter::once(*body))
                .collect(),
            Kind::At { point, body, .. } => vec![*point, *body],
            Kind::AtApart { point, args, .. } => {
                std::iter::once(*point).chain(args.clone()).collect()
            }
            Kind::Present {
                source,
                keys,
                take,
                after,
                ..
            } => std::iter::once(*source)
                .chain(keys.iter().map(|(k, _)| *k))
                .chain(take.iter().copied())
                .chain(after.iter().copied())
                .collect(),
        }
    }

    /// Returns the variables this kind binds around each of its children, in the order of
    /// [`Kind::children`].
    pub fn bound(&self) -> Vec<Vec<Var>> {
        let mut out = Vec::new();
        self.each_child(&mut |_, bound| out.push(bound.to_vec()));
        out
    }

    /// Call `f` on each child, in the order of [`Kind::children`], with the variables this kind
    /// binds around it.
    pub(crate) fn each_child(&self, f: &mut impl FnMut(Tm, &[Var])) {
        match self {
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Caller
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Fresh(..)
            | Kind::Unreachable
            | Kind::Skip => {}
            Kind::Prim(_, xs)
            | Kind::Par(xs)
            | Kind::Placeholder { scope: xs, .. }
            | Kind::Call { args: xs, .. } => xs.iter().for_each(|x| f(*x, &[])),
            Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => {
                fs.iter().for_each(|(_, x)| f(*x, &[]));
            }
            Kind::Field(x, _)
            | Kind::Key(x)
            | Kind::KeyOf(_, x)
            | Kind::Deref { key: x, .. }
            | Kind::Tag(x)
            | Kind::Try(x)
            | Kind::Restrict(x, _)
            | Kind::Singleton(x)
            | Kind::IsEmpty(x)
            | Kind::Exists(x)
            | Kind::Only(x)
            | Kind::Reject(x)
            | Kind::Insert(_, x)
            | Kind::Delete(_, x)
            | Kind::Fail(x)
            | Kind::Transact(x, _)
            | Kind::Rejects { insert: x, .. } => f(*x, &[]),
            Kind::Lam(v, x) => f(*x, &[*v]),
            Kind::Upsert {
                rows,
                otherwise,
                old,
                new,
                ..
            } => {
                f(*rows, &[]);
                f(*otherwise, &[*old, *new]);
            }
            Kind::Case { scrutinee, arms } => {
                f(*scrutinee, &[]);
                arms.iter().for_each(|a| f(a.body, &[a.var]));
            }
            Kind::If(a, b, c) => [a, b, c].into_iter().for_each(|x| f(*x, &[])),
            Kind::Let(v, a, b)
            | Kind::LetBang(v, a, b)
            | Kind::For(v, a, b)
            | Kind::Agg {
                var: v,
                source: a,
                body: b,
                ..
            }
            | Kind::Group {
                var: v,
                source: a,
                by: b,
                ..
            } => {
                f(*a, &[]);
                f(*b, &[*v]);
            }
            Kind::Union(a, b)
            | Kind::Replace(_, a, b)
            | Kind::Block(a, b)
            | Kind::App(a, b)
            | Kind::At {
                point: a, body: b, ..
            } => [a, b].into_iter().for_each(|x| f(*x, &[])),
            Kind::Top {
                var,
                count,
                keys,
                source,
                ..
            } => {
                f(*count, &[]);
                f(*source, &[]);
                keys.iter().for_each(|(k, _)| f(*k, &[*var]));
            }
            Kind::Fix(binds, body) => {
                let vars: Vec<Var> = binds.iter().map(|(v, _)| *v).collect();
                binds.iter().for_each(|(_, x)| f(*x, &vars));
                f(*body, &vars);
            }
            Kind::AtApart { point, args, .. } => {
                std::iter::once(point).chain(args).for_each(|x| f(*x, &[]));
            }
            Kind::Present {
                var,
                source,
                keys,
                take,
                after,
                ..
            } => {
                f(*source, &[]);
                keys.iter().for_each(|(k, _)| f(*k, &[*var]));
                take.iter().chain(after).for_each(|x| f(*x, &[]));
            }
        }
    }

    /// Returns this kind with its children replaced by `cs`, given in the order of [`Kind::children`].
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per kind; goes if `Kind` holds its children apart from its other parts"
    )]
    pub fn with_children(&self, cs: &[Tm]) -> Kind {
        let mut it = cs.iter().copied();
        let mut next = || it.next().expect("one child per child position");
        match self {
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Caller
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Fresh(..)
            | Kind::Unreachable
            | Kind::Skip => self.clone(),
            Kind::Prim(p, xs) => Kind::Prim(p.clone(), xs.iter().map(|_| next()).collect()),
            Kind::Par(xs) => Kind::Par(xs.iter().map(|_| next()).collect()),
            Kind::Placeholder {
                occurrence,
                generator,
                rel,
                scope,
            } => Kind::Placeholder {
                occurrence: *occurrence,
                generator: *generator,
                rel: *rel,
                scope: scope.iter().map(|_| next()).collect(),
            },
            Kind::Record(fs) => Kind::Record(fs.iter().map(|(n, _)| (n.clone(), next())).collect()),
            Kind::Ctor { ctor, fields } => Kind::Ctor {
                ctor: *ctor,
                fields: fields.iter().map(|(n, _)| (n.clone(), next())).collect(),
            },
            Kind::Field(_, l) => Kind::Field(next(), l.clone()),
            Kind::Key(_) => Kind::Key(next()),
            Kind::KeyOf(r, _) => Kind::KeyOf(*r, next()),
            Kind::Deref {
                reference, admits, ..
            } => Kind::Deref {
                key: next(),
                reference: *reference,
                admits: admits.clone(),
            },
            Kind::Tag(_) => Kind::Tag(next()),
            Kind::Try(_) => Kind::Try(next()),
            Kind::Restrict(_, s) => Kind::Restrict(next(), s.clone()),
            Kind::Singleton(_) => Kind::Singleton(next()),
            Kind::IsEmpty(_) => Kind::IsEmpty(next()),
            Kind::Exists(_) => Kind::Exists(next()),
            Kind::Only(_) => Kind::Only(next()),
            Kind::Reject(_) => Kind::Reject(next()),
            Kind::Insert(r, _) => Kind::Insert(*r, next()),
            Kind::Delete(r, _) => Kind::Delete(*r, next()),
            Kind::Fail(_) => Kind::Fail(next()),
            Kind::Transact(_, o) => Kind::Transact(next(), *o),
            Kind::Rejects { into, .. } => Kind::Rejects {
                into: *into,
                insert: next(),
            },
            Kind::Lam(x, _) => Kind::Lam(*x, next()),
            Kind::Upsert {
                rel,
                on,
                old,
                new,
                single,
                ..
            } => Kind::Upsert {
                rel: *rel,
                rows: next(),
                on: *on,
                old: *old,
                new: *new,
                otherwise: next(),
                single: *single,
            },
            Kind::Case { arms, .. } => Kind::Case {
                scrutinee: next(),
                arms: arms
                    .iter()
                    .map(
                        |CaseArm {
                             ctor: c, var: v, ..
                         }| CaseArm {
                            ctor: *c,
                            var: *v,
                            body: next(),
                        },
                    )
                    .collect(),
            },
            Kind::If(..) => Kind::If(next(), next(), next()),
            Kind::Let(x, ..) => Kind::Let(*x, next(), next()),
            Kind::LetBang(x, ..) => Kind::LetBang(*x, next(), next()),
            Kind::Union(..) => Kind::Union(next(), next()),
            Kind::For(x, ..) => Kind::For(*x, next(), next()),
            Kind::Replace(r, ..) => Kind::Replace(*r, next(), next()),
            Kind::Block(..) => Kind::Block(next(), next()),
            Kind::App(..) => Kind::App(next(), next()),
            Kind::Call {
                func,
                type_args,
                site,
                ..
            } => Kind::Call {
                func: *func,
                type_args: type_args.clone(),
                args: cs.to_vec(),
                site: *site,
            },
            Kind::Agg { op, var, .. } => Kind::Agg {
                op: *op,
                var: *var,
                source: next(),
                body: next(),
            },
            Kind::Group { var, .. } => Kind::Group {
                var: *var,
                source: next(),
                by: next(),
            },
            Kind::Top { keys, var, .. } => {
                let count = next();
                let source = next();
                Kind::Top {
                    count,
                    keys: keys.iter().map(|(_, d)| (next(), *d)).collect(),
                    var: *var,
                    source,
                }
            }
            Kind::Fix(binds, _) => {
                Kind::Fix(binds.iter().map(|(x, _)| (*x, next())).collect(), next())
            }
            Kind::At { instant, pins, .. } => Kind::At {
                instant: *instant,
                point: next(),
                pins: pins.clone(),
                body: next(),
            },
            Kind::AtApart {
                instant,
                pins,
                body,
                args,
                ..
            } => Kind::AtApart {
                instant: *instant,
                point: next(),
                pins: pins.clone(),
                body: body.clone(),
                args: args.iter().map(|_| next()).collect(),
            },
            Kind::Present {
                var,
                keys,
                take,
                after,
                ..
            } => Kind::Present {
                var: *var,
                source: next(),
                keys: keys.iter().map(|(_, d)| (next(), *d)).collect(),
                take: take.map(|_| next()),
                after: after.map(|_| next()),
            },
        }
    }

    /// Returns this kind with every variable it binds or reads replaced by its image under `f`, `f`
    /// called on them in field order.
    pub fn with_vars(&self, f: &mut impl FnMut(Var) -> Var) -> Kind {
        let mut k = self.clone();
        match &mut k {
            Kind::Var(x)
            | Kind::Lam(x, _)
            | Kind::Let(x, ..)
            | Kind::LetBang(x, ..)
            | Kind::For(x, ..)
            | Kind::Agg { var: x, .. }
            | Kind::Group { var: x, .. }
            | Kind::Top { var: x, .. }
            | Kind::Present { var: x, .. } => *x = f(*x),
            Kind::Case { arms, .. } => arms.iter_mut().for_each(|a| a.var = f(a.var)),
            Kind::Fix(binds, _) => binds.iter_mut().for_each(|(x, _)| *x = f(*x)),
            Kind::Upsert { old, new, .. } => {
                *old = f(*old);
                *new = f(*new);
            }
            Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::If(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
        k
    }
}

/// Returns whether term `x` of `xs` and term `y` of `ys` are the same term up to the names of
/// their variables: alike in kind, type and every subterm, each variable of one standing for
/// exactly one of the other.
pub fn alpha_equal(xs: &Terms, x: Tm, ys: &Terms, y: Tm) -> bool {
    alpha_equal_under(xs, x, ys, y, &|k| Some(k.clone()), &|t| Some(t.clone()))
}

/// Returns whether term `x` of `xs` and term `y` of `ys` are the same term up to the names of
/// their variables, as [`alpha_equal`] decides, each kind and type of `x` first taken to its image
/// under `kind` and `ty`; `None` from either is a difference.
pub fn alpha_equal_under(
    xs: &Terms,
    x: Tm,
    ys: &Terms,
    y: Tm,
    kind: &dyn Fn(&Kind) -> Option<Kind>,
    ty: &dyn Fn(&Ty) -> Option<Ty>,
) -> bool {
    let mut there = BTreeMap::new();
    let mut back = BTreeMap::new();
    let mut stack = vec![(x, y)];
    while let Some((x, y)) = stack.pop() {
        let (nx, ny) = (xs.node(x), ys.node(y));
        let (Some(kx), Some(tx)) = (kind(&nx.kind), ty(&nx.ty)) else {
            return false;
        };
        if !tx.alike(&ny.ty) {
            return false;
        }
        let (mut vx, mut vy) = (Vec::new(), Vec::new());
        let blank = |k: &Kind, vs: &mut Vec<Var>| {
            let k = k.with_vars(&mut |v| {
                vs.push(v);
                Var(0)
            });
            k.with_children(&vec![Tm(0); k.children().len()])
        };
        let same = match (blank(&kx, &mut vx), blank(&ny.kind, &mut vy)) {
            (
                Kind::Call {
                    func: f,
                    type_args: t,
                    args: a,
                    ..
                },
                Kind::Call {
                    func: g,
                    type_args: u,
                    args: b,
                    ..
                },
            ) => {
                f == g && a == b && t.len() == u.len() && t.iter().zip(&u).all(|(x, y)| x.alike(y))
            }
            (kx, ky) => kx == ky,
        };
        if !same {
            return false;
        }
        for (a, b) in vx.into_iter().zip(vy) {
            if *there.entry(a).or_insert(b) != b || *back.entry(b).or_insert(a) != a {
                return false;
            }
            if !ty(&xs.var_info(a).ty).is_some_and(|t| t.alike(&ys.var_info(b).ty)) {
                return false;
            }
        }
        stack.extend(nx.kind.children().into_iter().zip(ny.kind.children()));
    }
    true
}

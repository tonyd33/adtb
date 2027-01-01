//! The roots of programs and ad hoc text, what each kind of root reads and what it may reach.

use std::collections::BTreeSet;
use std::fmt;

use crate::ast::FnBody;
use crate::kernel::Bounds;
use crate::kernel::{Agg, Kind, Prim, Terms, Tm, TmSet, Var};
use crate::limit::{Pass, charge};
use crate::schema::Schema;
use crate::types::*;

/// A body the checker admits, by what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RootKind {
    Constraint,
    Check,
    Domain,
    DeleteAction,
    Default,
    Computed,
    Index,
    StoredView,
    Function,
    Aggregate,
    Query,
    HidingQuery,
    Adhoc,
    Script,
    AtBody,
    Fill,
    Routing,
}

/// The state a root reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reads {
    /// The snapshot of the statement.
    Snapshot,
    /// The state after a statement, before its checks pass.
    Unchecked,
    /// The row being written, before checks run.
    Written,
    /// The row it is read on, in that row's state.
    Row,
    /// The state the root that calls it reads.
    Inherited,
    /// The state the operators of a migration before it leave.
    Script,
    /// A past state.
    Past,
    /// The snapshot, through a pin that hides constructors added after it.
    HidingPin,
    /// The value or row it constrains or the literals it holds.
    Value,
}

/// Something a body may reach, directly or through the functions and aggregates it calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reach {
    Volatile,
    Caller,
    Nondeterministic,
    File,
    Transition,
    Write,
    Deref,
    UserAggregate,
    Relation,
    Generate,
}

/// What a kind of root reads and the reaches it is refused.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    reads: Reads,
    forbids: &'static [Reach],
}

impl Entry {
    /// Returns whether every deref in the root is partial whatever its key's provenance.
    pub fn derefs_partial(&self) -> bool {
        matches!(
            self.reads,
            Reads::Unchecked | Reads::Script | Reads::Past | Reads::HidingPin
        )
    }

    /// Returns whether the root reads through a pin hiding constructors added after it.
    pub fn hiding(&self) -> bool {
        self.reads == Reads::HidingPin
    }
}

const PURE: &[Reach] = &[
    Reach::Volatile,
    Reach::Caller,
    Reach::Nondeterministic,
    Reach::File,
    Reach::Transition,
    Reach::Write,
];

/// Returns the entry of `kind`.
pub fn entry(kind: RootKind) -> Entry {
    use Reach::*;
    let (reads, forbids): (Reads, &'static [Reach]) = match kind {
        RootKind::Constraint => (
            Reads::Unchecked,
            &[Volatile, Caller, Nondeterministic, File, Write],
        ),
        RootKind::DeleteAction => (Reads::Value, PURE),
        RootKind::Check | RootKind::Domain | RootKind::Default => (
            Reads::Value,
            &[
                Volatile,
                Caller,
                Nondeterministic,
                File,
                Transition,
                Write,
                Deref,
                Relation,
            ],
        ),
        RootKind::Computed => (Reads::Row, PURE),
        RootKind::Index => (
            Reads::Written,
            &[
                Volatile,
                Caller,
                Nondeterministic,
                File,
                Transition,
                Write,
                Deref,
            ],
        ),
        RootKind::StoredView => (Reads::Snapshot, PURE),
        RootKind::Function | RootKind::Aggregate => (Reads::Inherited, &[File, Transition, Write]),
        RootKind::Query | RootKind::Adhoc => (Reads::Snapshot, &[Transition]),
        RootKind::HidingQuery => (Reads::HidingPin, &[Transition]),
        RootKind::Script => (Reads::Script, &[Caller, Transition]),
        RootKind::AtBody => (Reads::Past, &[Write]),
        RootKind::Fill | RootKind::Routing => (
            Reads::Row,
            &[
                Volatile,
                Caller,
                Nondeterministic,
                File,
                Transition,
                Write,
                Deref,
                Relation,
                Generate,
            ],
        ),
    };
    Entry { reads, forbids }
}

impl fmt::Display for RootKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RootKind::Constraint => "a constraint",
            RootKind::Check => "a row check",
            RootKind::Domain => "a domain predicate",
            RootKind::DeleteAction => "a delete action",
            RootKind::Default => "a default",
            RootKind::Computed => "a computed field",
            RootKind::Index => "an index expression",
            RootKind::StoredView => "a stored view",
            RootKind::Function => "a function",
            RootKind::Aggregate => "a user aggregate",
            RootKind::Query => "a registered query or transaction",
            RootKind::HidingQuery => "a registered query or transaction hiding new constructors",
            RootKind::Adhoc => "ad hoc text",
            RootKind::Script => "a migration script",
            RootKind::AtBody => "an `at` body",
            RootKind::Fill => "a fill",
            RootKind::Routing => "a routing",
        })
    }
}

impl fmt::Display for Reach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reach::Volatile => "read a volatile relation",
            Reach::Caller => "read `caller`",
            Reach::Nondeterministic => "call a nondeterministic function",
            Reach::File => "read a file",
            Reach::Transition => "read the change of a statement",
            Reach::Write => "write",
            Reach::Deref => "dereference a key",
            Reach::UserAggregate => "call a user aggregate",
            Reach::Relation => "read a relation",
            Reach::Generate => "generate a key",
        })
    }
}

/// A root refused for reaching what its entry forbids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    root: RootKind,
    reach: Reach,
}

impl Refusal {
    pub fn new(root: RootKind, reach: Reach) -> Self {
        Refusal { root, reach }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} must not {}", self.root, self.reach)?;
        match (self.root, self.reach) {
            (RootKind::Check, Reach::Relation | Reach::Deref) => {
                f.write_str(": write a constraint")
            }
            _ => Ok(()),
        }
    }
}

/// Refuse `root` when one of `reaches` is forbidden by its entry, naming the first.
pub fn admit(root: RootKind, reaches: &BTreeSet<Reach>) -> Result<(), Refusal> {
    match reaches.iter().find(|r| entry(root).forbids.contains(r)) {
        Some(&reach) => Err(Refusal { root, reach }),
        None => Ok(()),
    }
}

/// Returns the kind of `root`, an ad hoc item or command taken as ad hoc text.
pub fn kind_of(schema: &Schema, root: Root) -> RootKind {
    match root {
        Root::Function(f) if schema.function(f).stored.is_some() => RootKind::StoredView,
        Root::Function(_) => RootKind::Function,
        Root::Constraint(_) => RootKind::Constraint,
        Root::Check(_) => RootKind::Check,
        Root::Domain(_) => RootKind::Domain,
        Root::Retag(_) => RootKind::DeleteAction,
        Root::Default(..) => RootKind::Default,
        Root::Computed(..) => RootKind::Computed,
        Root::IndexField(..) | Root::ViewIndexField(..) => RootKind::Index,
        Root::Aggregate(_) => RootKind::Aggregate,
        Root::Item(_) | Root::Command(_) => RootKind::Adhoc,
        Root::Query => RootKind::Query,
    }
}

/// A body of a program with the object it belongs to.
#[derive(Clone, Debug)]
pub struct RootBody {
    pub root: Root,
    pub body: Tm,
    /// The variables free in it.
    pub free: Vec<Var>,
}

/// A body of a program or of ad hoc text, by the object it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Root {
    Function(FnId),
    Constraint(ConstraintIdx),
    Check(CheckIdx),
    Domain(TypeId),
    Retag(RelId),
    Default(RelId, usize),
    Computed(RelId, usize),
    IndexField(RelId, usize, usize),
    /// An index field of a stored view, by function, index position and field position.
    ViewIndexField(FnId, usize, usize),
    Aggregate(usize),
    Item(usize),
    /// A term of the command at this position among the text's commands.
    Command(usize),
    Query,
}

impl Root {
    /// Returns the bounds of the type parameters a body of this root names.
    pub(crate) fn bounds(self, schema: &Schema) -> Bounds<'_> {
        match self {
            Root::Function(f) => Bounds::Declared(&schema.function(f).type_params),
            _ => Bounds::Declared(&[]),
        }
    }

    /// Returns the qualified name of the declaration a program body of this root belongs to,
    /// `None` for a root of ad hoc text or of a registered body.
    pub fn object(self, schema: &Schema) -> Option<String> {
        let (module, name) = match self {
            Root::Function(f) | Root::ViewIndexField(f, ..) => {
                let d = schema.function(f);
                (d.module, &d.name)
            }
            Root::Constraint(c) => {
                let d = schema.constraint(c);
                (d.module, &d.name)
            }
            Root::Check(c) => {
                let d = schema.check(c);
                (d.module, &d.name)
            }
            Root::Domain(t) => {
                let d = schema.ty(t);
                (d.module, &d.name)
            }
            Root::Aggregate(i) => {
                let d = &schema.aggregates[i];
                (d.module, &d.name)
            }
            Root::Retag(r)
            | Root::Default(r, _)
            | Root::Computed(r, _)
            | Root::IndexField(r, ..) => {
                let d = schema.relation(r);
                (d.module, &d.name)
            }
            Root::Item(_) | Root::Command(_) | Root::Query => return None,
        };
        Some(format!("{}::{name}", schema.module(module).name))
    }
}

/// Returns what the terms under `roots` reach themselves and the functions and aggregates they call.
pub(crate) fn scan(
    schema: &Schema,
    terms: &Terms,
    roots: &[Tm],
) -> (BTreeSet<Reach>, BTreeSet<Root>) {
    let (reaches, calls, _) = scanned(schema, terms, roots);
    (reaches, calls)
}

/// Returns what [`scan`] does and how many terms it visited.
fn scanned(
    schema: &Schema,
    terms: &Terms,
    roots: &[Tm],
) -> (BTreeSet<Reach>, BTreeSet<Root>, usize) {
    let (mut reaches, mut calls) = (BTreeSet::new(), BTreeSet::new());
    let mut seen = TmSet::default();
    let mut todo = roots.to_vec();
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        let reach = match terms.kind(t) {
            Kind::Rel(r, _) => {
                if schema.relation(*r).volatile {
                    reaches.insert(Reach::Volatile);
                }
                Some(Reach::Relation)
            }
            Kind::Transition(_, r, _) => {
                if schema.relation(*r).volatile {
                    reaches.insert(Reach::Volatile);
                }
                reaches.insert(Reach::Relation);
                Some(Reach::Transition)
            }
            Kind::Caller => Some(Reach::Caller),
            Kind::Deref { .. } => Some(Reach::Deref),
            Kind::Fresh(..) => Some(Reach::Generate),
            Kind::Prim(Prim::ReadFile { .. }, _) => Some(Reach::File),
            Kind::Call { func, .. } => {
                calls.insert(Root::Function(*func));
                None
            }
            Kind::Agg {
                op: Agg::User(i), ..
            } => {
                calls.insert(Root::Aggregate(*i as usize));
                Some(Reach::UserAggregate)
            }
            Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Fail(_) => Some(Reach::Write),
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
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => None,
        };
        reaches.extend(reach);
        todo.extend(terms.children(t));
    }
    (reaches, calls, seen.len())
}

/// The functions and aggregates that call a nondeterministic host function, through what they call
/// or as one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Volatile(BTreeSet<Root>);

impl Volatile {
    /// Returns those that are host functions of `schema`.
    pub(crate) fn hosted(schema: &Schema) -> Volatile {
        let host = schema.functions.iter().enumerate().filter(|(_, f)| {
            matches!(
                f.body,
                FnBody::Host {
                    deterministic: false,
                    ..
                }
            )
        });
        Volatile(host.map(|(i, _)| Root::Function(FnId(i as u32))).collect())
    }

    pub(crate) fn insert(&mut self, c: Root) {
        self.0.insert(c);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns whether `t` of `terms` calls one of them, dead terms included, charging `pass` for the
    /// terms looked at. The next charge of the text meets a refusal.
    pub(crate) fn called(&self, schema: &Schema, terms: &Terms, t: Tm, pass: Pass) -> bool {
        if self.is_empty() {
            return false;
        }
        let (_, calls, visited) = scanned(schema, terms, &[t]);
        // Looking at a term takes under an eighth of what a unit allows.
        charge(pass, visited.div_ceil(8)).ok();
        !calls.is_disjoint(&self.0)
    }
}

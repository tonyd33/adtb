//! What a checked term reads by occurrence as written, through the schema functions it calls.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::BTreeSet;

use crate::check::{AggregateTerms, Program, Source};
use crate::kernel::{Agg, Kind, Search, Terms, Tm, Var};
use crate::schema::{Committed, Schema};
use crate::types::{CtorSet, FnId, RelId, Ty, TypeId};

/// What some checked terms read by occurrence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    whole: BTreeSet<RelId>,
    references: BTreeSet<(RelId, Option<CtorSet>)>,
    rows: BTreeSet<TypeId>,
    fields: BTreeSet<(TypeId, String)>,
    reached: BTreeSet<RelId>,
}

impl ReadSet {
    /// Returns the relations ranged over, or kept whole by an upsert, with every constructor.
    pub fn whole(&self) -> &BTreeSet<RelId> {
        &self.whole
    }

    /// Returns the relations followed by reference, each with the constructors its reference
    /// admits, `None` for every constructor.
    pub fn references(&self) -> &BTreeSet<(RelId, Option<CtorSet>)> {
        &self.references
    }

    /// Returns each declared type a value used whole holds at any depth of its type: a value
    /// returned, compared, passed to a function or held in a value the term builds.
    pub fn rows(&self) -> &BTreeSet<TypeId> {
        &self.rows
    }

    /// Returns the fields read by access, each by the type of the row read and its name.
    pub fn fields(&self) -> &BTreeSet<(TypeId, String)> {
        &self.fields
    }

    /// Returns the relations whose rows are reached at all.
    pub fn reached(&self) -> &BTreeSet<RelId> {
        &self.reached
    }

    /// Add every read of `other`.
    pub fn union(&mut self, other: ReadSet) {
        self.whole.extend(other.whole);
        self.references.extend(other.references);
        self.rows.extend(other.rows);
        self.fields.extend(other.fields);
        self.reached.extend(other.reached);
    }
}

/// A body a term reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Callee {
    Function(FnId),
    /// A user-defined aggregate, by position among the schema's aggregates.
    Aggregate(u32),
}

/// Returns what `src` reads by occurrence, and what the functions and user-defined aggregates of
/// `program` it calls read.
///
/// Preconditions:
/// - `src` and `program` are checked against `schema`.
/// - Every user aggregate `program` declares has its init, step, merge and finish checked.
pub fn of(schema: &Committed, program: &Program, src: Source<'_>) -> ReadSet {
    let mut reads = ReadSet::default();
    let mut calls = reads.occurrences(schema, src.terms(), [src.root()]);
    let mut followed = BTreeSet::new();
    while let Some(callee) = calls.pop_first() {
        if !followed.insert(callee) {
            continue;
        }
        match callee {
            Callee::Function(f) => {
                if let Some(body) = program.function_source(f) {
                    calls.extend(reads.occurrences(schema, body.terms(), [body.root()]));
                }
            }
            Callee::Aggregate(a) => {
                let AggregateTerms {
                    init,
                    step,
                    merge,
                    finish,
                } = program
                    .aggregates
                    .get(a as usize)
                    .copied()
                    .flatten()
                    .unwrap_or_else(|| {
                        panic!("a checked program holds the parts of aggregate {a}")
                    });
                let parts = [init, step, merge, finish];
                calls.extend(reads.occurrences(schema, &program.terms, parts));
            }
        }
    }
    reads
}

impl ReadSet {
    /// Record the reads of every term under `roots`, each root's value used whole. Returns the
    /// bodies they call.
    fn occurrences(
        &mut self,
        schema: &Committed,
        terms: &Terms,
        roots: impl IntoIterator<Item = Tm>,
    ) -> BTreeSet<Callee> {
        let mut calls = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut stack: Vec<(Tm, bool)> = roots.into_iter().map(|t| (t, true)).collect();
        while let Some((t, whole)) = stack.pop() {
            if seen.insert((t, whole)) {
                if whole && !matches!(terms.kind(t), Kind::Lam(..)) {
                    rows_in(terms.ty(t), &mut self.rows);
                }
                self.reads_of(schema, terms, t, &mut calls);
                stack.extend(operands(terms, t, whole));
            }
        }
        calls
    }

    /// Record the reads `t` makes itself and add the body it calls to `calls`.
    fn reads_of(&mut self, schema: &Committed, terms: &Terms, t: Tm, calls: &mut BTreeSet<Callee>) {
        match terms.kind(t) {
            Kind::Rel(r, set) | Kind::Transition(_, r, set) => {
                self.reached.insert(*r);
                if set.as_ref().is_none_or(|s| covers(schema, *r, s)) {
                    self.whole.insert(*r);
                }
            }
            Kind::Deref { key, admits, .. } => {
                if let Ty::Key { rel, .. } = terms.ty(*key) {
                    let rel = &schema.declared(*rel);
                    self.reached.insert(*rel);
                    let admits = admits.clone().filter(|s| !covers(schema, *rel, s));
                    self.references.insert((*rel, admits));
                }
            }
            Kind::Field(x, name) if !terms.is_transport(t) => {
                if let Some(read) = stored_field(terms, *x, name) {
                    self.fields.insert(read);
                }
            }
            Kind::Upsert {
                rel: r,
                old,
                otherwise,
                ..
            } => {
                self.reached.insert(*r);
                if names_row(terms, *otherwise, *old) {
                    self.whole.insert(*r);
                }
            }
            Kind::LetBang(v, write, body) => {
                if let Some(r) = keeping_upsert(terms, *write)
                    && names_row(terms, *body, *v)
                {
                    self.whole.insert(r);
                }
            }
            Kind::Call { func, .. } => {
                calls.insert(Callee::Function(*func));
            }
            Kind::Agg {
                op: Agg::User(a), ..
            } => {
                calls.insert(Callee::Aggregate(*a));
            }
            Kind::Var(..)
            | Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }
}

/// Returns the field of a stored row that the access of field `name` of `base` reads, by the
/// row's type: the field of `base`'s type, or, when `base` builds a value, the field its
/// argument for `name` copies through `with`. Returns `None` for an argument the expression
/// builds itself, whose reads are its own terms'.
fn stored_field(terms: &Terms, mut base: Tm, name: &str) -> Option<(TypeId, String)> {
    let mut name = name.to_owned();
    while let Kind::Ctor { fields, .. } | Kind::Record(fields) = terms.kind(base) {
        let Some(&(_, arg)) = fields.iter().find(|(f, _)| *f == name) else {
            break;
        };
        if let Kind::Field(row, copied) = terms.kind(arg)
            && terms.is_transport(arg)
        {
            (base, name) = (*row, copied.clone());
        } else if copies(terms, arg) {
            break;
        } else {
            return None;
        }
    }
    let Ty::Data { def, .. } = terms.ty(base) else {
        return None;
    };
    Some((*def, name))
}

/// Returns whether `t` holds a field `with` copies.
fn copies(terms: &Terms, t: Tm) -> bool {
    terms.search(t, |s| {
        if terms.is_transport(s) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns the relation of the upsert `t` when its conflict branch can leave the stored row in its
/// result.
fn keeping_upsert(terms: &Terms, t: Tm) -> Option<RelId> {
    match terms.kind(t) {
        Kind::Rejects { insert, .. } => keeping_upsert(terms, *insert),
        Kind::Upsert {
            rel,
            old,
            otherwise,
            ..
        } => (!terms.replaces(*otherwise, *old)).then_some(*rel),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::Case { .. }
        | Kind::If(..)
        | Kind::Let(..)
        | Kind::Lam(..)
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Try(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::Restrict(..)
        | Kind::EmptySet
        | Kind::Singleton(..)
        | Kind::Union(..)
        | Kind::For(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fix(..)
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::Transact(..) => None,
    }
}

/// Returns whether `t` names `row` anywhere.
fn names_row(terms: &Terms, t: Tm, row: Var) -> bool {
    terms.search(t, |s| {
        if matches!(terms.kind(s), Kind::Var(v) if *v == row) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns whether `set` holds every constructor of `r`.
fn covers(schema: &Schema, r: RelId, set: &CtorSet) -> bool {
    let n = schema.ty(schema.relation(r).elem_def).ctors().len();
    let n = u32::try_from(n).expect("a sum has fewer than 2^32 constructors");
    (0..n).all(|c| set.contains(&c))
}

/// Returns each child of `t` with whether its value is used whole, given whether the value of `t`
/// is. An operand of a union is used whole, its duplicates removed by comparing values whole. Any
/// other child whose value becomes part of the value of `t` is used as `t` is; one only read in
/// part, bound to a variable whose occurrences are judged, ranged over, tested for emptiness or
/// written is not; any other is.
fn operands(terms: &Terms, t: Tm, whole: bool) -> Vec<(Tm, bool)> {
    let kind = terms.kind(t);
    let all = |used: bool| kind.children().into_iter().map(|c| (c, used)).collect();
    match kind {
        Kind::Field(..)
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Tag(..)
        | Kind::Deref { .. }
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Rejects { .. } => all(false),
        Kind::Singleton(..)
        | Kind::Restrict(..)
        | Kind::Only(..)
        | Kind::Try(..)
        | Kind::Lam(..)
        | Kind::Transact(..) => all(whole),
        Kind::If(c, a, b) => vec![(*c, true), (*a, whole), (*b, whole)],
        Kind::Let(_, e, body) | Kind::For(_, e, body) | Kind::LetBang(_, e, body) => {
            vec![(*e, false), (*body, whole)]
        }
        Kind::Block(w, body) => vec![(*w, true), (*body, whole)],
        Kind::At { point, body, .. } => vec![(*point, true), (*body, whole)],
        Kind::Case { scrutinee, arms } => {
            let mut out = vec![(*scrutinee, !arms_bind_rows(terms, *scrutinee, arms))];
            out.extend(arms.iter().map(|&(_, _, b)| (b, whole)));
            out
        }
        Kind::Fix(binds, body) => {
            let mut out: Vec<(Tm, bool)> = binds.iter().map(|&(_, e)| (e, false)).collect();
            out.push((*body, whole));
            out
        }
        Kind::Agg { source, body, .. } => vec![(*source, false), (*body, true)],
        Kind::Group { source, by, .. } => vec![(*source, false), (*by, true)],
        Kind::Top {
            count,
            keys,
            source,
            ..
        } => {
            let mut out = vec![(*count, true), (*source, false)];
            out.extend(keys.iter().map(|&(k, _)| (k, true)));
            out
        }
        Kind::Present {
            source,
            keys,
            take,
            after,
            ..
        } => {
            let mut out = vec![(*source, false)];
            out.extend(keys.iter().map(|&(k, _)| (k, true)));
            out.extend(take.iter().chain(after).map(|&c| (c, true)));
            out
        }
        Kind::Upsert {
            rows, otherwise, ..
        } => vec![(*rows, false), (*otherwise, true)],
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Ctor { .. }
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::EmptySet
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::Union(..) => all(true),
    }
}

/// Returns whether every arm of a `match` on `scrutinee` binds a row of the scrutinee's type, so
/// the arms' uses of their variables are what reads it.
fn arms_bind_rows(terms: &Terms, scrutinee: Tm, arms: &[(u32, Var, Tm)]) -> bool {
    let Ty::Data { def, .. } = terms.ty(scrutinee) else {
        return true;
    };
    arms.iter()
        .all(|&(_, v, _)| matches!(&terms.var_info(v).ty, Ty::Data { def: d, .. } if d == def))
}

/// Add every declared type a value of `ty` holds at any depth, through no reference.
fn rows_in(ty: &Ty, out: &mut BTreeSet<TypeId>) {
    match ty {
        Ty::Data { def, args, .. } => {
            out.insert(*def);
            for a in args {
                rows_in(a, out);
            }
        }
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => rows_in(t, out),
        Ty::Group(k, v) | Ty::Fn(k, v) => {
            rows_in(k, out);
            rows_in(v, out);
        }
        Ty::Record(fs) => fs.iter().for_each(|(_, t)| rows_in(t, out)),
        Ty::Sum { ctors, .. } => ctors
            .iter()
            .flat_map(|(_, fs)| fs)
            .for_each(|(_, t)| rows_in(t, out)),
        Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change => {}
    }
}

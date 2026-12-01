//! What a checked term reads by occurrence as written, through the schema functions it calls.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::BTreeSet;

use crate::check::{Program, Source};
use crate::kernel::{Kind, Search, Terms, Tm, Var};
use crate::schema::{Committed, Schema};
use crate::types::{CtorSet, FnId, RelId, Ty, TypeId};

/// What some checked terms read by occurrence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    whole: BTreeSet<RelId>,
    references: BTreeSet<(RelId, Option<CtorSet>)>,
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
        self.fields.extend(other.fields);
        self.reached.extend(other.reached);
    }
}

/// Returns what `src` reads by occurrence, and what the functions of `program` it calls read.
///
/// Preconditions: `src` and `program` are checked against `schema`.
pub fn of(schema: &Committed, program: &Program, src: Source<'_>) -> ReadSet {
    let mut reads = ReadSet::default();
    let mut calls = reads.occurrences(schema, src.terms(), src.root());
    let mut followed = BTreeSet::new();
    while let Some(f) = calls.pop_first() {
        if followed.insert(f)
            && let Some(body) = program.function_source(f)
        {
            calls.extend(reads.occurrences(schema, body.terms(), body.root()));
        }
    }
    reads
}

impl ReadSet {
    /// Record the reads of every term under `root`. Returns the functions they call.
    fn occurrences(&mut self, schema: &Committed, terms: &Terms, root: Tm) -> BTreeSet<FnId> {
        let mut calls = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            if seen.insert(t) {
                self.reads_of(schema, terms, t, &mut calls);
                stack.extend(terms.children(t));
            }
        }
        calls
    }

    /// Record the reads `t` makes itself and add the function it calls to `calls`.
    fn reads_of(&mut self, schema: &Committed, terms: &Terms, t: Tm, calls: &mut BTreeSet<FnId>) {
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
                calls.insert(*func);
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

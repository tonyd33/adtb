use super::{Agg, Const, Kind, Prim, Role, StatedVersion, Tm, Transition, TxnOptions, Var};
use crate::kernel::CaseArm;
use crate::schema::Generator;
use crate::types::{CtorSet, FnId, RelId, Ty};

/// Define, for each variant given, a method returning its parts, `None` for any other term, or
/// returning whether the term is of the variants named.
macro_rules! accessors {
    ($($(#[$doc:meta])* $name:ident -> $out:ty { $pat:pat => $parts:expr })*) => {
        $(
            $(#[$doc])*
            pub fn $name(&self) -> Option<$out> {
                match self {
                    $pat => Some($parts),
                    _ => None,
                }
            }
        )*
    };
    ($($(#[$doc:meta])* $name:ident is $pat:pat,)*) => {
        $(
            $(#[$doc])*
            pub fn $name(&self) -> bool {
                matches!(self, $pat)
            }
        )*
    };
}

impl Kind {
    accessors! {
        /// Returns the variable this term reads.
        as_var -> Var { Kind::Var(v) => *v }
        /// Returns the constructor and fields of a constructor value.
        as_ctor -> (u32, &[(String, Tm)]) { Kind::Ctor { ctor, fields } => (*ctor, fields) }
        /// Returns the record and the name of a field read.
        as_field -> (Tm, &str) { Kind::Field(x, f) => (*x, f) }
        /// Returns the row whose key this reads.
        as_key -> Tm { Kind::Key(x) => *x }
        /// Returns the block and options of a `transact`.
        as_transact -> (Tm, &TxnOptions) { Kind::Transact(b, o) => (*b, o) }
        as_try -> Tm { Kind::Try(x) => *x }
        /// Returns the relation an upsert writes, its variable for the stored row and its conflict
        /// branch.
        as_upsert -> (RelId, Var, Tm) {
            Kind::Upsert { rel, old, otherwise, .. } => (*rel, *old, *otherwise)
        }
        /// Returns the set an `only` takes the one element of.
        as_only -> Tm { Kind::Only(x) => *x }
        /// Returns the function a replace gives each row's new value by.
        as_replace -> (RelId, Tm, Tm) { Kind::Replace(r, rows, by) => (*r, *rows, *by) }
        /// Returns the source of a `top`.
        as_top -> Tm { Kind::Top { source, .. } => *source }
        as_const -> &Const { Kind::Const(c) => c }
        /// Returns the generator a fresh value is drawn from and the relation it is drawn for.
        as_fresh -> (Generator, RelId) { Kind::Fresh(g, r) => (*g, *r) }
        /// Returns the fields of a record or constructor value.
        built_fields -> &[(String, Tm)] { Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => fs }
        /// Returns the condition and the two branches of an `if`.
        as_if -> (Tm, Tm, Tm) { Kind::If(c, a, b) => (*c, *a, *b) }
        /// Returns the variable, bound value and body of a `let`.
        as_let -> (Var, Tm, Tm) { Kind::Let(x, e, body) => (*x, *e, *body) }
        /// Returns the variable, source and body of a comprehension.
        as_for -> (Var, Tm, Tm) { Kind::For(x, source, body) => (*x, *source, *body) }
        /// Returns the fields of a record value.
        as_record -> &[(String, Tm)] { Kind::Record(fs) => fs }
        /// Returns the relation a relation read reads and the constructors it keeps.
        as_rel -> (RelId, &Option<CtorSet>) { Kind::Rel(r, s) => (*r, s) }
        /// Returns the set a restriction restricts and the constructors it keeps.
        as_restrict -> (Tm, &CtorSet) { Kind::Restrict(x, s) => (*x, s) }
        /// Returns the primitive and operands of a primitive application.
        as_prim -> (&Prim, &[Tm]) { Kind::Prim(p, xs) => (p, xs) }
        /// Returns the bindings and body of a fixpoint.
        as_fix -> (&[(Var, Tm)], Tm) { Kind::Fix(binds, body) => (binds, *body) }
        /// Returns the operation, variable, source and body of an aggregate.
        as_agg -> (Agg, Var, Tm, Tm) {
            Kind::Agg { op, var, source, body, .. } => (*op, *var, *source, *body)
        }
        /// Returns the transition, relation and kept constructors of a read of a statement's
        /// transition.
        as_transition -> (Transition, RelId, &Option<CtorSet>) {
            Kind::Transition(x, r, s) => (*x, *r, s)
        }
        /// Returns the function and arguments of a call.
        as_call -> (FnId, &[Tm]) { Kind::Call { func, args, .. } => (*func, args) }
        /// Returns the key a dereference follows.
        deref_key -> Tm { Kind::Deref { key, .. } => *key }
        /// Returns the variable this term binds to each element of a set, and the set.
        as_range -> (Var, Tm) {
            Kind::For(x, s, _)
            | Kind::Agg { var: x, source: s, .. }
            | Kind::Group { var: x, source: s, .. }
            | Kind::Top { var: x, source: s, .. }
            | Kind::Present { var: x, source: s, .. } => (*x, *s)
        }
    }

    accessors! {
        /// Returns whether this is a value given as written: a constant, a variable or a key of one.
        is_given is Kind::Const(..) | Kind::Var(..) | Kind::KeyOf(..),
        is_empty_set is Kind::EmptySet,
        is_unreachable is Kind::Unreachable,
        /// Returns whether this is a comprehension.
        is_for is Kind::For(..),
        is_exists is Kind::Exists(_),
        is_lam is Kind::Lam(..),
        is_app is Kind::App(..),
        is_union is Kind::Union(..),
        /// Returns whether this asks if a set is empty.
        is_empty_test is Kind::IsEmpty(_),
        is_at_apart is Kind::AtApart { .. },
        /// Returns whether this is a primitive of its operands or a step of a path from its one
        /// operand: a field, key or tag read or a dereference.
        is_step is Kind::Prim(..)
            | Kind::Field(..)
            | Kind::Key(_)
            | Kind::Tag(_)
            | Kind::Deref { .. },
        /// Returns whether this is an aggregate, a built-in or a user one.
        is_agg is Kind::Agg { .. },
        /// Returns whether this reduces the set it ranges over: an aggregate, a group or a top.
        is_reduction is Kind::Agg { .. } | Kind::Group { .. } | Kind::Top { .. },
        is_group is Kind::Group { .. },
        /// Returns whether this is an `at` whose body is in this arena.
        is_at is Kind::At { .. },
        is_fresh is Kind::Fresh(..),
        is_upsert is Kind::Upsert { .. },
    }
}

impl Kind {
    /// Returns the set this one is a part of or the value of.
    pub(crate) fn as_part(&self) -> Option<Tm> {
        let Role::Part(x) = self.role() else {
            return None;
        };
        Some(x)
    }
}

/// A term's form as a walk through sets, branches, bindings and statements sees it.
#[derive(Clone, Copy, Debug)]
pub enum Form<'k> {
    /// The empty set.
    Empty,
    /// The set of one element.
    One(Tm),
    Union(Tm, Tm),
    /// The union, over each element of the source bound to the variable, of the body.
    For(Var, Tm, Tm),
    If(Tm, Tm, Tm),
    Case(Tm, &'k [CaseArm<Tm>]),
    Let(Var, Tm, Tm),
    /// The rows of the write bound to the variable around the body.
    LetBang(Var, Tm, Tm),
    /// The write, then the body.
    Block(Tm, Tm),
    /// Any other term, whose value its own kind computes.
    Whole,
}

impl Kind {
    /// Returns this term with the relation variable, or the function or user aggregate and the
    /// types given it, that it names itself taken to their images.
    pub(crate) fn with_objects<E>(
        mut self,
        relation: impl FnOnce(RelId) -> Result<RelId, E>,
        function: impl FnOnce(FnId) -> Result<FnId, E>,
        aggregate: impl FnOnce(u32) -> Result<u32, E>,
        ty: impl Fn(&Ty) -> Result<Ty, E>,
    ) -> Result<Kind, E> {
        let named = match &mut self {
            Kind::KeyOf(r, _)
            | Kind::Rel(r, _)
            | Kind::Transition(_, r, _)
            | Kind::Fresh(_, r)
            | Kind::Placeholder { rel: r, .. }
            | Kind::Insert(r, _)
            | Kind::Delete(r, _)
            | Kind::Replace(r, ..)
            | Kind::Upsert { rel: r, .. }
            | Kind::Rejects { into: r, .. } => r,
            Kind::Call {
                func, type_args, ..
            } => {
                *func = function(*func)?;
                for t in type_args {
                    *t = ty(t)?;
                }
                return Ok(self);
            }
            Kind::Agg {
                op: Agg::User(i), ..
            } => {
                *i = aggregate(*i)?;
                return Ok(self);
            }
            Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Prim(..)
            | Kind::Var(_)
            | Kind::Const(_)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(_)
            | Kind::Deref { .. }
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
            | Kind::Only(_)
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => return Ok(self),
        };
        *named = relation(*named)?;
        Ok(self)
    }

    /// Returns the version this term states it reads at: an `at`'s or a file scan's; `None` when
    /// it states none.
    pub fn stated_version(&self) -> Option<&StatedVersion> {
        match self {
            Kind::At { pins, .. }
            | Kind::AtApart { pins, .. }
            | Kind::Prim(Prim::ReadFile { pins, .. }, _) => pins.as_ref(),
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
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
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
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => None,
        }
    }

    pub fn form(&self) -> Form<'_> {
        match self {
            Kind::EmptySet => Form::Empty,
            Kind::Singleton(e) => Form::One(*e),
            Kind::Union(a, b) => Form::Union(*a, *b),
            Kind::For(x, s, b) => Form::For(*x, *s, *b),
            Kind::If(c, a, b) => Form::If(*c, *a, *b),
            Kind::Case { scrutinee, arms } => Form::Case(*scrutinee, arms),
            Kind::Let(x, e, b) => Form::Let(*x, *e, *b),
            Kind::LetBang(x, w, b) => Form::LetBang(*x, *w, *b),
            Kind::Block(w, b) => Form::Block(*w, *b),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Lam(..)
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
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::Transact(..) => Form::Whole,
        }
    }
}

use super::{Const, Kind, Prim, StatedVersion, Tm, TxnOptions, Var};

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
        as_const -> &Const { Kind::Const(c) => c }
        /// Returns the fields of a record or constructor value.
        built_fields -> &[(String, Tm)] { Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => fs }
        /// Returns the condition and the two branches of an `if`.
        as_if -> (Tm, Tm, Tm) { Kind::If(c, a, b) => (*c, *a, *b) }
        /// Returns the variable, bound value and body of a `let`.
        as_let -> (Var, Tm, Tm) { Kind::Let(x, e, body) => (*x, *e, *body) }
    }

    accessors! {
        is_empty_set is Kind::EmptySet,
        is_unreachable is Kind::Unreachable,
        /// Returns whether this is a comprehension.
        is_for is Kind::For(..),
        /// Returns whether this chooses one of its subterms by a value: an `if` or a `case`.
        is_branch is Kind::If(..) | Kind::Case { .. },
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
    Case(Tm, &'k [(u32, Var, Tm)]),
    Let(Var, Tm, Tm),
    /// The rows of the write bound to the variable around the body.
    LetBang(Var, Tm, Tm),
    /// The write, then the body.
    Block(Tm, Tm),
    /// Any other term, whose value its own kind computes.
    Whole,
}

impl Kind {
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

use super::{Const, Kind, Tm, TxnOptions, Var};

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

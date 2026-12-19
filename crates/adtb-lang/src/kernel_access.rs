use super::{Const, Kind, Tm, TxnOptions, Var};

impl Kind {
    /// Returns the variable this term reads, `None` for any other term.
    pub fn as_var(&self) -> Option<Var> {
        match self {
            Kind::Var(v) => Some(*v),
            _ => None,
        }
    }

    pub fn is_empty_set(&self) -> bool {
        matches!(self, Kind::EmptySet)
    }

    pub fn is_unreachable(&self) -> bool {
        matches!(self, Kind::Unreachable)
    }

    /// Returns the constructor and fields of a constructor value, `None` for any other term.
    pub fn as_ctor(&self) -> Option<(u32, &[(String, Tm)])> {
        match self {
            Kind::Ctor { ctor, fields } => Some((*ctor, fields)),
            _ => None,
        }
    }

    /// Returns the record and the name of a field read, `None` for any other term.
    pub fn as_field(&self) -> Option<(Tm, &str)> {
        match self {
            Kind::Field(x, f) => Some((*x, f)),
            _ => None,
        }
    }

    /// Returns the row whose key this reads, `None` for any other term.
    pub fn as_key(&self) -> Option<Tm> {
        match self {
            Kind::Key(x) => Some(*x),
            _ => None,
        }
    }

    /// Returns the block and options of a `transact`, `None` for any other term.
    pub fn as_transact(&self) -> Option<(Tm, &TxnOptions)> {
        match self {
            Kind::Transact(b, o) => Some((*b, o)),
            _ => None,
        }
    }

    pub fn as_const(&self) -> Option<&Const> {
        match self {
            Kind::Const(c) => Some(c),
            _ => None,
        }
    }

    /// Returns whether this is a comprehension.
    pub fn is_for(&self) -> bool {
        matches!(self, Kind::For(..))
    }

    /// Returns the fields of a record or constructor value, `None` for any other term.
    pub fn built_fields(&self) -> Option<&[(String, Tm)]> {
        match self {
            Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => Some(fs),
            _ => None,
        }
    }

    /// Returns whether this chooses one of its subterms by a value: an `if` or a `case`.
    pub fn is_branch(&self) -> bool {
        matches!(self, Kind::If(..) | Kind::Case { .. })
    }

    /// Returns the condition and the two branches of an `if`, `None` for any other term.
    pub fn as_if(&self) -> Option<(Tm, Tm, Tm)> {
        match self {
            Kind::If(c, a, b) => Some((*c, *a, *b)),
            _ => None,
        }
    }

    /// Returns the variable, bound value and body of a `let`, `None` for any other term.
    pub fn as_let(&self) -> Option<(Var, Tm, Tm)> {
        match self {
            Kind::Let(x, e, body) => Some((*x, *e, *body)),
            _ => None,
        }
    }
}

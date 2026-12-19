use super::{Kind, Tm, Var};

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
}

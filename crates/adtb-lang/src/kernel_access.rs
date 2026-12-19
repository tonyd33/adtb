use super::{Kind, Var};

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
}

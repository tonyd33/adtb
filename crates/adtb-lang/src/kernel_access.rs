use super::{Kind, Var};

impl Kind {
    /// Returns the variable this term reads, `None` for any other term.
    pub fn as_var(&self) -> Option<Var> {
        match self {
            Kind::Var(v) => Some(*v),
            _ => None,
        }
    }
}

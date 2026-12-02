use super::*;

type Fields = BTreeMap<String, Value>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub rel: RelId,
    pub old: Option<Value>,
    pub new: Option<Value>,
}

/// The effects of a write over the ways it can complete without failing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    /// Whether some completion does not fail.
    pub reachable: bool,
    pub made: Vec<Change>,
    /// Old rows that every completion replaces.
    pub replaced: Vec<(RelId, Value)>,
}

impl Changes {
    pub(super) fn made(made: Vec<Change>) -> Self {
        Self {
            reachable: true,
            made,
            replaced: Vec::new(),
        }
    }

    /// Append the effects of `next`, which runs in the same transaction.
    pub(super) fn then(&mut self, next: Self) {
        if !next.reachable {
            *self = Self::default();
        }
        if !self.reachable {
            return;
        }
        self.made.extend(next.made);
        self.replaced.extend(next.replaced);
    }

    /// Join the effects of `other`, which completes instead of `self`.
    ///
    /// Postconditions:
    /// - `made` holds every change either makes.
    /// - `replaced` holds only rows both replace.
    pub(super) fn or(&mut self, other: Self) {
        if !other.reachable {
            return;
        }
        if !self.reachable {
            *self = other;
            return;
        }
        for change in other.made {
            if !self.made.contains(&change) {
                self.made.push(change);
            }
        }
        self.replaced.retain(|(rel, row)| {
            other
                .replaced
                .iter()
                .any(|(r, o)| r == rel && row.copy.is_some() && o.copy == row.copy)
        });
    }
}

pub(super) type Env = BTreeMap<Var, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CopyToken(pub u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Shape {
    #[default]
    Bottom,
    Scalar,
    Set(Box<Value>),
    Rows(BTreeMap<Option<u32>, Fields>),
    Change(Changes),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Value {
    pub copy: Option<CopyToken>,
    pub shape: Shape,
    pub may_empty: bool,
    pub binding: Option<Box<Value>>,
}

impl Value {
    pub(super) fn scalar() -> Self {
        Self {
            shape: Shape::Scalar,
            ..Self::default()
        }
    }

    pub(super) fn set(element: Self) -> Self {
        Self {
            shape: Shape::Set(Box::new(element)),
            may_empty: true,
            ..Self::default()
        }
    }

    pub(super) fn singleton(element: Self) -> Self {
        Self {
            may_empty: false,
            ..Self::set(element)
        }
    }

    pub(super) fn change(changes: Changes) -> Self {
        Self {
            shape: Shape::Change(changes),
            ..Self::default()
        }
    }

    pub(super) fn row(ctor: Option<u32>, fields: Fields) -> Self {
        Self {
            shape: Shape::Rows(BTreeMap::from([(ctor, fields)])),
            ..Self::default()
        }
    }

    pub(super) fn elements(&self) -> Self {
        match &self.shape {
            Shape::Set(x) => (**x).clone(),
            _ => Self::default(),
        }
    }

    pub(super) fn alternatives(&self) -> Vec<Self> {
        match &self.shape {
            Shape::Rows(rows) => rows
                .iter()
                .map(|(&ctor, fields)| Self {
                    copy: self.copy,
                    may_empty: self.may_empty,
                    binding: None,
                    shape: Shape::Rows(BTreeMap::from([(ctor, fields.clone())])),
                })
                .collect(),
            Shape::Bottom => Vec::new(),
            _ => vec![self.clone()],
        }
    }

    pub(super) fn field(&self, name: &str) -> Self {
        let mut out = Self::default();
        if let Shape::Rows(rows) = &self.shape {
            for fields in rows.values() {
                if let Some(value) = fields.get(name) {
                    out.join(value.clone());
                }
            }
        }
        out
    }

    pub(super) fn restrict(&mut self, ctors: &[u32]) {
        match &mut self.shape {
            Shape::Rows(rows) => rows.retain(|c, _| c.is_none_or(|c| ctors.contains(&c))),
            Shape::Set(x) => x.restrict(ctors),
            Shape::Bottom | Shape::Scalar | Shape::Change(_) => {}
        }
    }

    pub(super) fn join(&mut self, other: Self) {
        if matches!(self.shape, Shape::Bottom) {
            *self = other;
            return;
        }
        if matches!(other.shape, Shape::Bottom) {
            return;
        }
        self.may_empty |= other.may_empty;
        if let Some(binding) = other.binding {
            match &mut self.binding {
                Some(value) => value.join(*binding),
                None => self.binding = Some(binding),
            }
        }
        if self.copy != other.copy {
            self.copy = None;
        }
        match (&mut self.shape, other.shape) {
            (Shape::Set(a), Shape::Set(b)) => a.join(*b),
            (Shape::Rows(a), Shape::Rows(b)) => {
                for (ctor, fields) in b {
                    let dst = a.entry(ctor).or_default();
                    for (name, value) in fields {
                        dst.entry(name).or_default().join(value);
                    }
                }
            }
            (Shape::Scalar, Shape::Scalar) => {}
            (Shape::Change(a), Shape::Change(b)) => a.or(b),
            _ => panic!("joined permission values have compatible checked types"),
        }
    }
}

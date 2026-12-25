use std::ops::RangeInclusive;

use crate::types::{FnId, RelId, Ty, TypeId};

/// A constructor of a declared type, by its position among the type's constructors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CtorRef {
    def: TypeId,
    ctor: u32,
}

impl CtorRef {
    /// Returns the range holding every reference to a constructor of `def`, whether or not `def`
    /// has it.
    pub(crate) fn all_of(def: TypeId) -> RangeInclusive<CtorRef> {
        CtorRef { def, ctor: 0 }..=CtorRef {
            def,
            ctor: u32::MAX,
        }
    }

    pub(crate) fn new(def: TypeId, ctor: u32) -> CtorRef {
        CtorRef { def, ctor }
    }

    pub fn def(self) -> TypeId {
        self.def
    }

    /// Returns the constructor's position among its type's constructors, the index a value of it
    /// carries.
    pub fn index(self) -> u32 {
        self.ctor
    }
}

/// Where a field of a declared type sits: the header, or one constructor's own fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FieldPart {
    Header,
    Ctor(u32),
}

/// A field of a declared type, by its part and its position among that part's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldRef {
    def: TypeId,
    part: FieldPart,
    pos: u32,
}

impl FieldRef {
    /// Returns the range holding every reference to a field of `def`, whether or not `def` has
    /// it.
    pub(crate) fn all_of(def: TypeId) -> RangeInclusive<FieldRef> {
        let (part, pos) = (FieldPart::Header, 0);
        FieldRef { def, part, pos }..=FieldRef {
            def,
            part: FieldPart::Ctor(u32::MAX),
            pos: u32::MAX,
        }
    }

    pub(crate) fn new(def: TypeId, part: FieldPart, pos: u32) -> FieldRef {
        FieldRef { def, part, pos }
    }

    pub fn def(self) -> TypeId {
        self.def
    }

    pub fn part(self) -> FieldPart {
        self.part
    }

    /// Returns the position of the constructor whose own field this is, `None` for a header field.
    pub fn ctor(self) -> Option<u32> {
        match self.part {
            FieldPart::Header => None,
            FieldPart::Ctor(c) => Some(c),
        }
    }

    pub fn pos(self) -> u32 {
        self.pos
    }
}

/// A schema object a body names, as [`crate::check::schema_refs`] reports it at the span that
/// names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ref {
    Type(TypeId),
    /// A type of the prelude with no declaration: a base type, `Key`, `Decimal`, `Set`, `Group` or `Tag`.
    BuiltinType,
    /// A constructor of an anonymous sum or of a tag type, which no declaration names.
    Anonymous,
    Relation(RelId),
    Function(FnId),
    Aggregate(u32),
    Ctor(TypeId, u32),
    Set(RelId, String),
    /// A field of constructor `ctor`, or of the header when `ctor` is `None`; `pun` when the name is also the bound or given value.
    Field {
        def: TypeId,
        ctor: Option<u32>,
        name: String,
        pun: bool,
    },
    /// A `match`, at its span, over a value of this type.
    Match(Ty),
    /// A name of a type, relation variable, constructor or named set the schema does not declare.
    Unresolved,
}

use super::*;
use crate::canon::canonical_term;
use crate::ids::Space;

#[path = "functions.rs"]
mod functions;
#[cfg(test)]
#[path = "tests/resolved.rs"]
mod tests;

/// An operator of a logged migration, naming every object it touches by its catalog id, with each
/// operand written in the language in canonical token form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    AddModule {
        module: String,
    },
    AddType {
        sum: u64,
        decl: String,
    },
    AddRelation {
        relation: u64,
        decl: String,
    },
    AddSet {
        set: u64,
        relation: u64,
        name: String,
    },
    AddUnique {
        index: u64,
        relation: u64,
        fields: String,
    },
    AddIndex {
        index: u64,
        relation: u64,
        interval: bool,
        fields: String,
    },
    Body(ResolvedBody),
    DropModule {
        module: String,
    },
    DropType {
        sum: u64,
    },
    DropRelation {
        relation: u64,
    },
    DropSet {
        set: u64,
    },
    Ctor(ResolvedCtor),
    RenameType {
        sum: u64,
        name: String,
    },
    RenameRelation {
        relation: u64,
        name: String,
    },
    RenameSet {
        set: u64,
        name: String,
    },
    Field(ResolvedField),
    DropUnique {
        index: u64,
    },
    DropIndex {
        index: u64,
    },
    Rekey {
        relation: u64,
        key: u64,
        fields: String,
    },
    Revert {
        migration: u64,
    },
    /// The first privilege of the statement; a `Privilege` clause holds each later one.
    Grant {
        privilege: String,
        target: String,
        grantee: String,
        grant_option: bool,
    },
    /// The first privilege of the statement; a `Privilege` clause holds each later one.
    Revoke {
        privilege: String,
        target: String,
        grantee: String,
    },
    /// `package` is the package's contents.
    Install {
        module: String,
        version: String,
        package: String,
    },
    Uninstall {
        module: String,
    },
    /// `data` is the release's data.
    AdoptTzdb {
        release: String,
        data: String,
    },
    Script {
        write: String,
    },
}

/// A [`Resolved`] on a declaration with a body: a function, an aggregate, a constraint, a check or a
/// stored view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedBody {
    DefineFn {
        function: u64,
        decl: String,
    },
    DefineAggregate {
        function: u64,
        decl: String,
    },
    AddConstraint {
        constraint: u64,
        body: String,
    },
    AddCheck {
        constraint: u64,
        body: String,
    },
    RedefineFn {
        function: u64,
        decl: String,
    },
    DropFn {
        function: u64,
    },
    DropAggregate {
        function: u64,
    },
    DropConstraint {
        constraint: u64,
    },
    DropCheck {
        constraint: u64,
    },
    /// The rule is a declared constraint or one the schema generates.
    DeprecateRule {
        constraint: u64,
    },
    EnableRule {
        constraint: u64,
    },
    Store {
        view: u64,
        function: u64,
        decl: String,
    },
    Unstore {
        view: u64,
    },
}

/// A [`Resolved`] on the constructors of a type or relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedCtor {
    Add {
        ctor: u64,
        sum: u64,
        decl: String,
        place: Place,
    },
    Remove {
        ctor: u64,
    },
    Enable {
        target: Target,
    },
    Disable {
        target: Target,
    },
    Deprecate {
        target: Target,
    },
    Rename {
        ctor: u64,
        name: String,
    },
    Split {
        ctor: u64,
        decl: String,
        routing: String,
    },
    Merge {
        ctor: u64,
        decl: String,
        routing: Option<String>,
    },
    Nest {
        ctor: u64,
        decl: String,
    },
    Unnest {
        ctor: u64,
    },
}

/// A [`Resolved`] on the fields of a type, or on the defaults and computed fields of a relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedField {
    Rename {
        field: u64,
        name: String,
    },
    Add {
        field: u64,
        /// The type of a header field, else the constructor of the field.
        owner: u64,
        decl: String,
        fill: String,
    },
    Drop {
        field: u64,
    },
    Alter {
        field: u64,
        action: String,
    },
    Move {
        field: u64,
        header: bool,
        fill: Option<String>,
    },
    /// One for each field the default fills, the first of them named.
    AddDefault {
        default: u64,
        relation: u64,
        field: u64,
        value: String,
    },
    DropDefault {
        default: u64,
    },
    AddComputed {
        computed: u64,
        relation: u64,
        name: String,
        decl: String,
    },
    RedefineComputed {
        computed: u64,
        decl: String,
    },
    DropComputed {
        computed: u64,
    },
}

/// The constructor relation, or the constructor of a type, a write state operator names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    InRelation { relation: u64, ctor: u64 },
    OfType { ctor: u64 },
}

/// Where an added constructor goes in its type's declaration order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Last,
    Before { ctor: u64 },
    After { ctor: u64 },
}

/// A clause of a resolved operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Clause {
    /// A constructor a named set lists, a merge or nest replaces, a moved field goes to, or a
    /// unique or index written with `in` names.
    Member { ctor: u64 },
    /// A named set an added constructor joins.
    Joins { set: u64 },
    /// A named set the `in` scope of a unique or index names.
    Scope { set: u64 },
    /// An `arm` clause: what its arm ends the match of, and the arm.
    Arm { target: ArmTarget, arm: String },
    /// A `unique` or `index` clause of a split: the index it adds, its kind and its fields.
    Replacement {
        index: u64,
        kind: IndexKind,
        fields: String,
    },
    /// A field a rekey carries.
    Carry { field: u64 },
    /// A field a revert fills, with its fill.
    Fill { field: u64, fill: String },
    /// A privilege of a grant or revoke after its first.
    Privilege { privilege: String, target: String },
}

/// The schema object an `arm` clause's arm belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArmTarget {
    OfFn { function: u64 },
    OfConstraint { constraint: u64 },
    OfComputed { computed: u64 },
}

/// The kind of an index a split's replacement clause adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    Unique,
    Plain,
    Interval,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedOp {
    pub op: Resolved,
    /// In clause order.
    pub clauses: Vec<Clause>,
}

/// An object an operator names: a catalog object, by the space of its id and the id, or a module.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reached {
    Object(Space, u64),
    Module(String),
}

/// What an operator does to an object it names, as the translation of a pinned version reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Does {
    /// It names the object, as an operand or in a clause, whatever it does to it, where no
    /// variant below tags it: `add type`, `drop index`, `drop set` and `define fn` among them.
    Names,
    /// `add relation` of the relation variable, `add field` of the field.
    Adds,
    /// `drop type`, `drop relation`, `remove constructor`, `drop unique` or `drop field` of it.
    Drops,
    /// `rename type`, `rename relation`, `rename constructor` or `rename field` of it.
    Renames,
    /// `split` or `unnest` of the constructor, or `merge` or `nest` of it as a member.
    Restructures,
    /// `disable` or `deprecate` of the constructor.
    Stops,
    /// `move field` of the field.
    Moves,
    /// `alter field` of the field.
    Alters,
    /// `rekey` of the relation variable.
    Rekeys,
    /// `define aggregate`, `redefine fn`, `drop fn` or `drop aggregate` of the function.
    Recodes,
    /// `add constructor` to the type.
    Extends,
}

fn does(d: Does, space: Space, id: &u64) -> (Does, Reached) {
    (d, Reached::Object(space, *id))
}

fn named(space: Space, id: &u64) -> (Does, Reached) {
    does(Does::Names, space, id)
}

fn shared(id: &u64) -> (Does, Reached) {
    named(Space::Shared, id)
}

impl Target {
    /// Returns the objects the target names, `d` what the operator does to the constructor.
    fn objects(&self, d: Does) -> Vec<(Does, Reached)> {
        match self {
            Target::InRelation { relation, ctor } => {
                vec![shared(relation), does(d, Space::Shared, ctor)]
            }
            Target::OfType { ctor } => vec![does(d, Space::Shared, ctor)],
        }
    }
}

impl ResolvedBody {
    fn objects(&self) -> Vec<(Does, Reached)> {
        match self {
            ResolvedBody::DefineFn { function, .. } => vec![named(Space::Function, function)],
            ResolvedBody::DefineAggregate { function, .. }
            | ResolvedBody::RedefineFn { function, .. }
            | ResolvedBody::DropFn { function }
            | ResolvedBody::DropAggregate { function } => {
                vec![does(Does::Recodes, Space::Function, function)]
            }
            ResolvedBody::AddConstraint { constraint, .. }
            | ResolvedBody::AddCheck { constraint, .. }
            | ResolvedBody::DropConstraint { constraint }
            | ResolvedBody::DropCheck { constraint }
            | ResolvedBody::DeprecateRule { constraint }
            | ResolvedBody::EnableRule { constraint } => {
                vec![named(Space::Constraint, constraint)]
            }
            ResolvedBody::Store { view, function, .. } => {
                vec![shared(view), named(Space::Function, function)]
            }
            ResolvedBody::Unstore { view } => vec![shared(view)],
        }
    }
}

impl ResolvedCtor {
    fn objects(&self) -> Vec<(Does, Reached)> {
        match self {
            ResolvedCtor::Split { ctor, .. } | ResolvedCtor::Unnest { ctor } => {
                vec![does(Does::Restructures, Space::Shared, ctor)]
            }
            ResolvedCtor::Add {
                ctor, sum, place, ..
            } => {
                let mut out = vec![shared(ctor), does(Does::Extends, Space::Shared, sum)];
                if let Place::Before { ctor } | Place::After { ctor } = place {
                    out.push(shared(ctor));
                }
                out
            }
            ResolvedCtor::Merge { ctor, .. } | ResolvedCtor::Nest { ctor, .. } => {
                vec![shared(ctor)]
            }
            ResolvedCtor::Remove { ctor } => vec![does(Does::Drops, Space::Shared, ctor)],
            ResolvedCtor::Rename { ctor, .. } => vec![does(Does::Renames, Space::Shared, ctor)],
            ResolvedCtor::Enable { target } => target.objects(Does::Names),
            ResolvedCtor::Disable { target } | ResolvedCtor::Deprecate { target } => {
                target.objects(Does::Stops)
            }
        }
    }
}

impl ResolvedField {
    fn objects(&self) -> Vec<(Does, Reached)> {
        match self {
            ResolvedField::Add { field, owner, .. } => {
                vec![does(Does::Adds, Space::Field, field), shared(owner)]
            }
            ResolvedField::Drop { field } => {
                vec![does(Does::Drops, Space::Field, field)]
            }
            ResolvedField::Alter { field, .. } => {
                vec![does(Does::Alters, Space::Field, field)]
            }
            ResolvedField::Rename { field, .. } => {
                vec![does(Does::Renames, Space::Field, field)]
            }
            ResolvedField::Move { field, .. } => {
                vec![does(Does::Moves, Space::Field, field)]
            }
            ResolvedField::AddDefault {
                default,
                relation,
                field,
                ..
            } => vec![
                named(Space::Default, default),
                shared(relation),
                named(Space::Field, field),
            ],
            ResolvedField::DropDefault { default } => {
                vec![named(Space::Default, default)]
            }
            ResolvedField::AddComputed {
                computed, relation, ..
            } => vec![named(Space::Computed, computed), shared(relation)],
            ResolvedField::RedefineComputed { computed, .. }
            | ResolvedField::DropComputed { computed } => {
                vec![named(Space::Computed, computed)]
            }
        }
    }
}

impl ResolvedOp {
    /// Returns every object the operator names as an operand or in a clause.
    pub(super) fn operands(&self) -> Vec<Reached> {
        self.objects().into_iter().map(|(_, r)| r).collect()
    }

    /// Returns every object the operator names as an operand or in a clause, with what it does
    /// to it.
    pub(crate) fn objects(&self) -> Vec<(Does, Reached)> {
        let mut out = match &self.op {
            Resolved::AddModule { module }
            | Resolved::DropModule { module }
            | Resolved::Install { module, .. }
            | Resolved::Uninstall { module } => {
                vec![(Does::Names, Reached::Module(module.clone()))]
            }
            Resolved::AddType { sum: id, .. } => vec![shared(id)],
            Resolved::AddRelation { relation: id, .. } => vec![does(Does::Adds, Space::Shared, id)],
            Resolved::DropType { sum: id } | Resolved::DropRelation { relation: id } => {
                vec![does(Does::Drops, Space::Shared, id)]
            }
            Resolved::RenameType { sum: id, .. }
            | Resolved::RenameRelation { relation: id, .. } => {
                vec![does(Does::Renames, Space::Shared, id)]
            }
            Resolved::AddSet { set, relation, .. } => {
                vec![named(Space::Set, set), shared(relation)]
            }
            Resolved::DropSet { set } | Resolved::RenameSet { set, .. } => {
                vec![named(Space::Set, set)]
            }
            Resolved::AddUnique {
                index, relation, ..
            }
            | Resolved::AddIndex {
                index, relation, ..
            } => vec![named(Space::Index, index), shared(relation)],
            Resolved::Rekey {
                relation,
                key: index,
                ..
            } => vec![
                named(Space::Index, index),
                does(Does::Rekeys, Space::Shared, relation),
            ],
            Resolved::DropUnique { index } => {
                vec![does(Does::Drops, Space::Index, index)]
            }
            Resolved::DropIndex { index } => vec![named(Space::Index, index)],
            Resolved::Body(op) => op.objects(),
            Resolved::Revert { .. }
            | Resolved::Grant { .. }
            | Resolved::Revoke { .. }
            | Resolved::AdoptTzdb { .. }
            | Resolved::Script { .. } => Vec::new(),
            Resolved::Ctor(op) => op.objects(),
            Resolved::Field(op) => op.objects(),
        };
        let replaces = matches!(
            self.op,
            Resolved::Ctor(ResolvedCtor::Merge { .. } | ResolvedCtor::Nest { .. })
        );
        let member = if replaces {
            Does::Restructures
        } else {
            Does::Names
        };
        for c in &self.clauses {
            match c {
                Clause::Member { ctor } => out.push(does(member, Space::Shared, ctor)),
                Clause::Joins { set } | Clause::Scope { set } => out.push(named(Space::Set, set)),
                Clause::Arm { target, .. } => out.push(match target {
                    ArmTarget::OfFn { function } => named(Space::Function, function),
                    ArmTarget::OfConstraint { constraint } => named(Space::Constraint, constraint),
                    ArmTarget::OfComputed { computed } => named(Space::Computed, computed),
                }),
                Clause::Replacement { index, .. } => out.push(named(Space::Index, index)),
                Clause::Carry { field } | Clause::Fill { field, .. } => {
                    out.push(named(Space::Field, field));
                }
                Clause::Privilege { .. } => {}
            }
        }
        out
    }
}

/// A function or aggregate of a source, as the catalog records it.
#[derive(Clone, Debug)]
pub struct Function {
    pub id: u64,
    pub module: String,
    pub name: String,
    /// The type parameters, parameters and result type, as written.
    pub signature: String,
    /// Whether every function it calls, transitively, is deterministic, a host function only when
    /// declared so.
    pub deterministic: bool,
    pub code: Code,
}

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Code {
    /// `body` as written, and `canonical` its canonical token form.
    Language {
        body: String,
        canonical: String,
    },
    /// Everything after the `=` of the declaration, as written and in canonical token form.
    Aggregate {
        body: String,
        canonical: String,
    },
    Wasm {
        module: String,
        export: String,
    },
    Host {
        symbol: String,
        version: String,
    },
}

impl Code {
    /// Returns whether `self` and `other` are the same code. Two Wasm codes never are: the source
    /// holds no hash of a module's bytes.
    pub fn same(&self, other: &Code) -> bool {
        match (self, other) {
            (
                Code::Language { body, canonical },
                Code::Language {
                    body: b,
                    canonical: c,
                },
            )
            | (
                Code::Aggregate { body, canonical },
                Code::Aggregate {
                    body: b,
                    canonical: c,
                },
            ) => body == b && canonical == c,
            (
                Code::Host { symbol, version },
                Code::Host {
                    symbol: s,
                    version: v,
                },
            ) => symbol == s && version == v,
            _ => false,
        }
    }
}

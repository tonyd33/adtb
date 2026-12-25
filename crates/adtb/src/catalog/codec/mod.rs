//! Catalog rows as typed values: one codec per catalog relation, reading and writing a row's
//! constructor by its fixed id and each field by its declared name.

use std::marker::PhantomData;

use adtb_lang::evolve::{DeployedGrant, LogGrant, Privilege, RowTarget};
use adtb_lang::ids::{CatalogId, Stored, engine_ctor as k, engine_rel};
use adtb_lang::schema::{Schema, ctor};
use adtb_lang::types::{RelId, Ty};

use crate::exec::{self, Val};
use crate::heap::FieldType;
use crate::key::{F64, Scalar, Value};

use super::ids::{CatCtorId, EngineRel};
use super::oplog::Hash;
use super::values::{boolean, none, some};
use super::{Broken, Error, OWNER_ROLE, Rot};

mod encode;

pub(crate) use encode::{ctor_fields, field, listed, payload};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod testing;

/// The names of all the fields of one constructor, the header's included, with its fixed id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fields {
    ctor: CatCtorId,
    names: &'static [&'static str],
}

impl Fields {
    /// Returns the fixed id of the constructor these are the fields of.
    pub(crate) const fn ctor(self) -> CatCtorId {
        self.ctor
    }

    pub(crate) const fn names(self) -> &'static [&'static str] {
        self.names
    }
}

/// One field of a constructor's [`Fields`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Field {
    fields: Fields,
    at: usize,
}

impl Field {
    /// Returns the fields this is one of.
    pub(crate) const fn fields(self) -> Fields {
        self.fields
    }

    /// Returns the position of this field among [`Field::fields`].
    pub(crate) fn at(self) -> usize {
        self.at
    }

    pub(crate) fn name(self) -> &'static str {
        self.fields.names[self.at]
    }
}

/// A field of a constructor that stores catalog ids of kind `K`.
pub(crate) struct IdField<K> {
    field: Field,
    kind: PhantomData<K>,
}

impl<K> Clone for IdField<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for IdField<K> {}

impl<K> IdField<K> {
    /// Returns field `field`, declared to store ids of kind `K`.
    pub(crate) const fn new(field: Field) -> IdField<K> {
        IdField {
            field,
            kind: PhantomData,
        }
    }
}

/// The declared position and type of each field one constructor's [`Fields`] lists.
pub(crate) struct Listed {
    fields: Fields,
    positions: Vec<usize>,
    types: Vec<Ty>,
}

/// What a field of a sum constructor's payload holds: a scalar, or a sum by its constructors.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Scalar(Scalar),
    Sum(&'static [Payload]),
}

/// A constructor of a sum: its fixed id, the names of its fields and what each holds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Payload {
    fields: Fields,
    kinds: &'static [Kind],
}

impl Payload {
    pub(crate) const fn id(self) -> CatCtorId {
        self.fields.ctor
    }

    pub(crate) const fn fields(self) -> Fields {
        self.fields
    }
}

/// Returns constructor `id` of no fields.
pub(crate) const fn nullary(id: CatCtorId) -> Payload {
    Payload {
        fields: ctor_fields(id, &[]),
        kinds: &[],
    }
}

/// A field of a constructor whose type is a sum, with each of its constructors.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sum {
    field: Field,
    ctors: &'static [Payload],
}

/// A value of a sum field, each constructor at every level by its fixed id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Nested {
    Scalar(Value),
    /// A constructor and its fields' values, in the order its [`Payload`] lists them.
    Ctor {
        id: CatCtorId,
        fields: Fields,
        values: Vec<Nested>,
    },
}

/// The constructors of a sum field's type by declared position.
struct Table(Vec<Variant>);

struct Variant {
    payload: Payload,
    listed: Listed,
    /// For each field the payload lists, the table of its type when it holds a sum.
    kids: Vec<Option<Table>>,
}

impl Table {
    /// Returns `v`, a value of the table's type, by its constructors' fixed ids, or `None` when
    /// it is not one.
    fn nested(&self, v: &Value) -> Option<Nested> {
        let Value::Sum { ctor, fields } = v else {
            return None;
        };
        let variant = self.0.get(*ctor as usize)?;
        let values = variant
            .listed
            .positions
            .iter()
            .zip(&variant.kids)
            .map(|(&at, kid)| {
                let v = fields.get(at)?;
                match kid {
                    None => Some(Nested::Scalar(v.clone())),
                    Some(t) => t.nested(v),
                }
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Nested::Ctor {
            id: variant.payload.id(),
            fields: variant.payload.fields,
            values,
        })
    }
}

impl Sum {
    pub(crate) fn field(self) -> Field {
        self.field
    }
}

/// Returns sum field `field`, whose type's constructors are `ctors` in any order.
pub(crate) const fn sum(field: Field, ctors: &'static [Payload]) -> Sum {
    Sum { field, ctors }
}

/// One constructor a codec reads: its fixed id, its fields, the sum fields it reads, and how a
/// row of it reads.
pub(crate) struct Ctor<T> {
    fields: Fields,
    sums: &'static [Sum],
    read: fn(&Row<'_>) -> Result<T, Rot>,
}

impl<T> Ctor<T> {
    pub(crate) const fn new(fields: Fields, read: fn(&Row<'_>) -> Result<T, Rot>) -> Self {
        Ctor {
            fields,
            sums: &[],
            read,
        }
    }

    pub(crate) const fn id(&self) -> CatCtorId {
        self.fields.ctor
    }

    /// Returns this constructor reading the sum fields `sums` by [`Row::ctor`].
    pub(crate) const fn with_sums(self, sums: &'static [Sum]) -> Self {
        Ctor { sums, ..self }
    }
}

/// A catalog relation a codec reads, by its marker type of [`relation`].
pub(crate) trait Relation: relation::Coding {
    /// The one type whose codec reads the relation.
    type Row;
}

macro_rules! coded {
    ($($variant:ident => $id:ident),* $(,)?) => {
        /// A catalog relation a codec reads.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Coded {
            $($variant),*
        }

        impl Coded {
            #[cfg(test)]
            pub(crate) const ALL: &'static [Coded] = &[$(Coded::$variant),*];

            /// Returns the fixed id of the relation.
            pub(crate) const fn id(self) -> EngineRel {
                match self {
                    $(Coded::$variant => engine_rel::$id),*
                }
            }
        }

        /// One marker type per relation a codec reads, each given its row type by one
        /// [`Relation`] impl.
        pub(crate) mod relation {
            use super::Coded;

            pub(crate) trait Coding {
                const CODED: Coded;
            }

            $(
                pub(crate) struct $variant;

                impl Coding for $variant {
                    const CODED: Coded = Coded::$variant;
                }
            )*
        }
    };
}

coded! {
    Roles => ROLES,
    Grants => GRANTS,
    Migrations => MIGRATIONS,
    Settings => SETTINGS,
    Bundles => BUNDLES,
    Registered => REGISTERED,
    Feeds => FEEDS,
    FeedMembers => FEED_MEMBERS,
    Credentials => CREDENTIALS,
    PeerMappings => PEER_MAPPINGS,
    Decoy => DECOY,
    Requests => REQUESTS,
    Audit => AUDIT,
    VerifyFindings => VERIFY_FINDINGS,
    Types => TYPES,
    Constructors => CONSTRUCTORS,
    CtorStates => CTOR_STATES,
    ValueStates => VALUE_STATES,
    Fields => FIELDS,
    Relations => RELATIONS,
    NamedSets => NAMED_SETS,
    SetMembers => SET_MEMBERS,
    Indexes => INDEXES,
    IndexCtors => INDEX_CTORS,
    Constraints => CONSTRAINTS,
    Functions => FUNCTIONS,
    Defaults => DEFAULTS,
    Computed => COMPUTED,
    MigrationOps => MIGRATION_OPS,
    MigrationClauses => MIGRATION_CLAUSES,
}

/// A typed row of one catalog relation.
pub(crate) trait Decode: Sized + 'static {
    type Relation: Relation<Row = Self>;
    /// Each constructor of the relation.
    const CTORS: &'static [Ctor<Self>];
}

/// Returns the relation `T` reads.
pub(crate) const fn coded<T: Decode>() -> Coded {
    <T::Relation as relation::Coding>::CODED
}

/// The constructors and fields of the rows of the relation `T` reads in one schema.
pub(crate) struct Codec<T: 'static> {
    relation: RelId,
    name: String,
    ctors: Vec<Shape<T>>,
    row: PhantomData<fn() -> T>,
}

struct Shape<T: 'static> {
    ctor: &'static Ctor<T>,
    name: String,
    listed: Listed,
    /// For each field of `ctor.fields` that `ctor.sums` lists, the constructors of its type.
    sums: Vec<Option<Table>>,
    /// The stored type of each field of `ctor.fields`, in its order.
    types: Vec<FieldType>,
}

impl<T: Decode> Codec<T> {
    pub(crate) fn relation(&self) -> RelId {
        self.relation
    }

    fn shape(&self, ctor: u32) -> Result<&Shape<T>, Rot> {
        self.ctors
            .get(ctor as usize)
            .ok_or_else(|| Rot::CatalogRow {
                row: self.name.clone(),
                detail: format!("has no constructor at position {ctor}"),
            })
    }

    /// Returns the typed row of `values`, a stored row of the constructor at position `ctor`.
    ///
    /// Fail with [`Rot::CatalogRow`] when the relation has no constructor at `ctor`, `values`
    /// holds another count of fields than its constructor, a field holds a value not of its
    /// declared type, or the constructor's reader refuses a value.
    pub(crate) fn decode(&self, ctor: u32, values: &[Value]) -> Result<T, Rot> {
        let shape = self.shape(ctor)?;
        let row = Row {
            relation: &self.name,
            name: &shape.name,
            fields: shape.ctor.fields,
            positions: &shape.listed.positions,
            sums: &shape.sums,
            values,
        };
        if values.len() != shape.listed.positions.len() {
            return Err(row.refused(counted(values.len(), shape.listed.positions.len())));
        }
        for (at, t) in shape.types.iter().enumerate() {
            let f = Field {
                fields: shape.ctor.fields,
                at,
            };
            if !fits(t, row.get(f)?) {
                return Err(row.bad(f));
            }
        }
        (shape.ctor.read)(&row)
    }

    /// Returns the typed row of `v`, a value of the relation's element type.
    ///
    /// Fail as [`Codec::decode`] does, and when `v` is not a constructor's value, holds another
    /// count of fields than its constructor, or a field of it has no stored form of its type.
    pub(crate) fn decode_val(&self, schema: &Schema, v: &Val) -> Result<T, Rot> {
        let Val::Ctor(c, fields) = v else {
            return Err(Rot::CatalogRow {
                row: self.name.clone(),
                detail: format!("is {v}"),
            });
        };
        let shape = self.shape(*c)?;
        let declared = exec::row(schema, self.relation, *c);
        if fields.len() != declared.len() {
            return Err(Rot::CatalogRow {
                row: format!("{}.{}", self.name, shape.name),
                detail: counted(fields.len(), declared.len()),
            });
        }
        let stored = declared
            .iter()
            .zip(fields.iter())
            .map(|((_, t), v)| exec::to_stored(&exec::field_type(schema, t), v).ok())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Rot::CatalogRow {
                row: self.name.clone(),
                detail: format!("has no stored form: {v}"),
            })?;
        self.decode(*c, &stored)
    }
}

/// Returns the detail of a row holding `held` fields where its constructor declares `declared`.
fn counted(held: usize, declared: usize) -> String {
    let fields = if held == 1 { "field" } else { "fields" };
    format!("holds {held} {fields}, not {declared}")
}

/// Returns whether `v` is a value of stored type `t`.
fn fits(t: &FieldType, v: &Value) -> bool {
    match (t, v) {
        (FieldType::Scalar(s), v) => scalar_fits(*s, v),
        (FieldType::Record(ts), Value::Record(vs)) => all_fit(ts, vs),
        (FieldType::Sum(cs), Value::Sum { ctor, fields }) => cs
            .get(*ctor as usize)
            .is_some_and(|c| all_fit(&c.fields, fields)),
        _ => false,
    }
}

fn all_fit(ts: &[FieldType], vs: &[Value]) -> bool {
    ts.len() == vs.len() && ts.iter().zip(vs).all(|(t, v)| fits(t, v))
}

fn scalar_fits(s: Scalar, v: &Value) -> bool {
    matches!(
        (s, v),
        (Scalar::I8, Value::I8(_))
            | (Scalar::I16, Value::I16(_))
            | (Scalar::I32, Value::I32(_))
            | (Scalar::I64, Value::I64(_))
            | (Scalar::F32, Value::F32(_))
            | (Scalar::F64, Value::F64(_))
            | (Scalar::Decimal(_), Value::Decimal(_))
            | (Scalar::Text, Value::Text(_))
            | (Scalar::Bytes, Value::Bytes(_))
            | (Scalar::SortKey, Value::SortKey(_))
            | (Scalar::Instant, Value::Instant(_))
            | (Scalar::Date, Value::Date(_))
            | (Scalar::Time, Value::Time(_))
            | (Scalar::DateTime, Value::DateTime(_))
            | (Scalar::ZonedDateTime, Value::ZonedDateTime { .. })
            | (Scalar::Duration, Value::Duration(_))
            | (Scalar::Period, Value::Period { .. })
    )
}

/// One stored row of a catalog relation, its fields read by [`Field`].
pub(crate) struct Row<'a> {
    relation: &'a str,
    name: &'a str,
    fields: Fields,
    positions: &'a [usize],
    sums: &'a [Option<Table>],
    values: &'a [Value],
}

/// A `Position` as a catalog row stores it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoredPosition {
    pub(crate) epoch: i64,
    pub(crate) lsn: i64,
}

impl Row<'_> {
    /// Returns the refusal of this row as damage, `detail` saying why.
    pub(crate) fn refused(&self, detail: String) -> Rot {
        Rot::CatalogRow {
            row: format!("{}.{}", self.relation, self.name),
            detail,
        }
    }

    fn get(&self, f: Field) -> Result<&Value, Rot> {
        if f.fields.ctor != self.fields.ctor {
            return Err(self.refused(format!(
                "is read by field `{}` of constructor {}",
                f.name(),
                f.fields.ctor
            )));
        }
        Ok(&self.values[self.positions[f.at]])
    }

    /// Returns the fixed id of the row's constructor.
    pub(crate) fn ctor_id(&self) -> CatCtorId {
        self.fields.ctor
    }

    /// Returns the refusal of the value field `f` holds.
    pub(crate) fn bad(&self, f: Field) -> Rot {
        match self.get(f) {
            Ok(v) => self.refused(format!("holds {} in field `{}`", v, f.name())),
            Err(e) => e,
        }
    }

    /// Returns what `read` takes from the value of field `f`, refusing a value it takes nothing
    /// from.
    fn read<'v, T>(&'v self, f: Field, read: impl Fn(&'v Value) -> Option<T>) -> Result<T, Rot> {
        read(self.get(f)?).ok_or_else(|| self.bad(f))
    }

    /// Returns the catalog id field `f` stores, of the kind the field is declared to store.
    pub(crate) fn id<K: CatalogId>(&self, f: IdField<K>) -> Result<K, Rot> {
        let n = self.int(f.field)?;
        let raw = u64::try_from(n).map_err(|_| self.bad(f.field))?;
        Ok(Stored::new(raw).id())
    }

    pub(crate) fn int(&self, f: Field) -> Result<i64, Rot> {
        self.read(f, |v| match v {
            Value::I64(n) => Some(*n),
            _ => None,
        })
    }

    /// Returns the integer in field `f`, an `I32` widened.
    pub(crate) fn int32(&self, f: Field) -> Result<i64, Rot> {
        self.read(f, |v| match v {
            Value::I32(n) => Some(i64::from(*n)),
            _ => None,
        })
    }

    pub(crate) fn bytes(&self, f: Field) -> Result<&[u8], Rot> {
        self.read(f, |v| match v {
            Value::Bytes(b) => Some(b.as_slice()),
            _ => None,
        })
    }

    /// Returns the truth of the `Bool` in field `f`.
    pub(crate) fn flag(&self, f: Field) -> Result<bool, Rot> {
        self.read(f, |v| match v {
            Value::Sum { ctor, .. } => Some(*ctor == ctor::TRUE),
            _ => None,
        })
    }

    /// Returns the fixed id of the constructor sum field `s` holds, with that constructor's
    /// fields, of the types `s` lists for it.
    pub(crate) fn ctor(&self, s: Sum) -> Result<(CatCtorId, &[Value]), Rot> {
        let table = self.table(s)?;
        self.read(s.field, |v| match v {
            Value::Sum { ctor, fields } => table
                .0
                .get(*ctor as usize)
                .map(|variant| (variant.payload.id(), fields.as_slice())),
            _ => None,
        })
    }

    /// Returns the value sum field `s` holds, by the fixed ids of its constructors.
    pub(crate) fn nested(&self, s: Sum) -> Result<Nested, Rot> {
        let table = self.table(s)?;
        self.read(s.field, |v| table.nested(v))
    }

    /// Returns the refusal of sum field `s` holding constructor `id`, which it does not list.
    pub(crate) fn unlisted(&self, s: Sum, id: CatCtorId) -> Rot {
        self.refused(format!(
            "holds constructor {id} in field `{}`, which does not list it",
            s.field.name()
        ))
    }

    /// Returns the instant of `payload`, the fields sum field `s` holds, which its constructor
    /// lists as one `Instant`.
    pub(crate) fn payload_instant(&self, s: Sum, payload: &[Value]) -> Result<i64, Rot> {
        match payload {
            [Value::Instant(t)] => Ok(*t),
            _ => Err(self.bad(s.field)),
        }
    }

    fn table(&self, s: Sum) -> Result<&Table, Rot> {
        self.sums
            .get(s.field.at)
            .and_then(Option::as_ref)
            .filter(|_| s.field.fields.ctor == self.fields.ctor)
            .ok_or_else(|| {
                self.refused(format!(
                    "is read by sum field `{}`, which its constructor does not list",
                    s.field.name()
                ))
            })
    }

    pub(crate) fn text(&self, f: Field) -> Result<&str, Rot> {
        self.read(f, |v| match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        })
    }

    pub(crate) fn instant(&self, f: Field) -> Result<i64, Rot> {
        self.read(f, |v| match v {
            Value::Instant(t) => Some(*t),
            _ => None,
        })
    }

    /// Returns the duration in field `f`, in microseconds.
    pub(crate) fn duration(&self, f: Field) -> Result<i64, Rot> {
        self.read(f, |v| match v {
            Value::Duration(d) => Some(*d),
            _ => None,
        })
    }

    pub(crate) fn float(&self, f: Field) -> Result<F64, Rot> {
        self.read(f, |v| match v {
            Value::F64(x) => Some(*x),
            _ => None,
        })
    }

    /// Returns the count in `I64` field `f`, refusing one below 0 as out of range.
    pub(crate) fn count(&self, f: Field) -> Result<NonNegative, Rot> {
        NonNegative::new(self.int(f)?).ok_or_else(|| self.out_of_range(f))
    }

    /// Returns the duration in field `f`, refusing one below 0 as out of range.
    pub(crate) fn length(&self, f: Field) -> Result<NonNegative, Rot> {
        NonNegative::new(self.duration(f)?).ok_or_else(|| self.out_of_range(f))
    }

    /// Returns the duration an `Option Duration` field `f` holds, refusing one below 0 as out of
    /// range.
    fn optional_length(&self, f: Field) -> Result<Option<NonNegative>, Rot> {
        self.optional_duration(f)?
            .map(|d| NonNegative::new(d).ok_or_else(|| self.out_of_range(f)))
            .transpose()
    }

    /// Returns the fraction in `F64` field `f`, refusing one outside 0 to 1 as out of range.
    pub(crate) fn fraction(&self, f: Field) -> Result<F64, Rot> {
        let x = self.float(f)?;
        if (0.0..=1.0).contains(&x.get()) {
            Ok(x)
        } else {
            Err(self.out_of_range(f))
        }
    }

    fn out_of_range(&self, f: Field) -> Rot {
        Rot::OutOfRange {
            row: format!("{}.{}", self.relation, self.name),
            field: f.name(),
        }
    }

    /// Returns the duration an `Option Duration` field holds, in microseconds.
    pub(crate) fn optional_duration(&self, f: Field) -> Result<Option<i64>, Rot> {
        self.optional(f, |v| match v {
            Value::Duration(d) => Some(*d),
            _ => None,
        })
    }

    /// Returns the integer an `Option I64` field holds.
    pub(crate) fn optional_int(&self, f: Field) -> Result<Option<i64>, Rot> {
        self.optional(f, |v| match v {
            Value::I64(n) => Some(*n),
            _ => None,
        })
    }

    /// Returns the integer an `Option I32` field holds, widened.
    pub(crate) fn optional_int32(&self, f: Field) -> Result<Option<i64>, Rot> {
        self.optional(f, |v| match v {
            Value::I32(n) => Some(i64::from(*n)),
            _ => None,
        })
    }

    /// Returns the float an `Option F64` field holds.
    pub(crate) fn optional_f64(&self, f: Field) -> Result<Option<f64>, Rot> {
        self.optional(f, |v| match v {
            Value::F64(x) => Some(x.get()),
            _ => None,
        })
    }

    /// Returns the bytes an `Option Bytes` field holds.
    pub(crate) fn optional_bytes(&self, f: Field) -> Result<Option<&[u8]>, Rot> {
        self.optional(f, |v| match v {
            Value::Bytes(b) => Some(b.as_slice()),
            _ => None,
        })
    }

    /// Returns the `Position` in field `f`.
    pub(crate) fn position(&self, f: Field) -> Result<StoredPosition, Rot> {
        self.read(f, |v| match v {
            Value::Record(parts) => match parts.as_slice() {
                [Value::I64(epoch), Value::I64(lsn)] => Some(StoredPosition {
                    epoch: *epoch,
                    lsn: *lsn,
                }),
                _ => None,
            },
            _ => None,
        })
    }

    /// Returns the text an `Option Text` field holds.
    fn optional_text(&self, f: Field) -> Result<Option<&str>, Rot> {
        self.optional(f, |v| match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        })
    }

    fn optional<'v, T>(
        &'v self,
        f: Field,
        inner: impl Fn(&'v Value) -> Option<T>,
    ) -> Result<Option<T>, Rot> {
        self.read(f, |v| match v {
            Value::Sum {
                ctor: ctor::SOME,
                fields,
            } => fields.first().and_then(&inner).map(Some),
            Value::Sum { .. } => Some(None),
            _ => None,
        })
    }
}

/// A row of `catalog::roles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleRow {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) created: i64,
}

const ROLE: Fields = ctor_fields(k::ROLE, &["id", "name", "created"]);
const ROLE_ID: Field = field(ROLE, "id");
const ROLE_NAME: Field = field(ROLE, "name");
const ROLE_CREATED: Field = field(ROLE, "created");

impl Codec<RoleRow> {
    /// Returns the position of the role constructor and the stored row of role `id`, named
    /// `name` and created at `created`, in declared order.
    pub(crate) fn role(&self, id: i64, name: &str, created: i64) -> (u32, Vec<Value>) {
        self.encode(
            k::ROLE,
            [
                (ROLE_ID, Value::I64(id)),
                (ROLE_NAME, Value::Text(name.to_owned())),
                (ROLE_CREATED, Value::Instant(created)),
            ],
        )
    }
}

impl Relation for relation::Roles {
    type Row = RoleRow;
}

impl Decode for RoleRow {
    type Relation = relation::Roles;
    const CTORS: &'static [Ctor<RoleRow>] = &[Ctor::new(ROLE, |row| {
        Ok(RoleRow {
            id: row.int(ROLE_ID)?,
            name: row.text(ROLE_NAME)?.to_owned(),
            created: row.instant(ROLE_CREATED)?,
        })
    })];
}

/// Returns the privilege a row of `catalog::grants` names `name`.
///
/// Fail with [`Rot::CatalogRow`] when `name` names none.
fn privilege(name: &str) -> Result<Privilege, Rot> {
    Privilege::named(name).ok_or_else(|| Rot::CatalogRow {
        row: "catalog::grants".into(),
        detail: format!("names no privilege `{name}`"),
    })
}

/// What wrote a row of `catalog::grants`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantKind {
    Log,
    Deployment,
}

/// A row of `catalog::grants`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleGrant {
    id: i64,
    kind: GrantKind,
    privilege: Privilege,
    target: Option<String>,
    grantee: String,
    grantor: String,
    grant_option: bool,
    dormant: bool,
}

impl RoleGrant {
    /// Returns the `Log` row `id` of grant `g` on `target`, granted by the schema owner.
    pub(crate) fn log(id: i64, g: &LogGrant, target: String) -> RoleGrant {
        RoleGrant {
            id,
            kind: GrantKind::Log,
            privilege: g.privilege.privilege(),
            target: Some(target),
            grantee: g.role.clone(),
            grantor: OWNER_ROLE.to_owned(),
            grant_option: g.grant_option,
            dormant: g.dormant,
        }
    }

    /// Returns the `Deployment` row `id` of a grant of `privilege` on `target` to `grantee` by
    /// `grantor`, not dormant.
    pub(crate) fn deployment(
        id: i64,
        privilege: Privilege,
        target: Option<String>,
        grantee: String,
        grantor: String,
        grant_option: bool,
    ) -> RoleGrant {
        RoleGrant {
            id,
            kind: GrantKind::Deployment,
            privilege,
            target,
            grantee,
            grantor,
            grant_option,
            dormant: false,
        }
    }

    pub(crate) fn id(&self) -> i64 {
        self.id
    }

    pub(crate) fn kind(&self) -> GrantKind {
        self.kind
    }

    pub(crate) fn grantee(&self) -> &str {
        &self.grantee
    }

    pub(crate) fn grantor(&self) -> &str {
        &self.grantor
    }

    pub(crate) fn privilege(&self) -> Privilege {
        self.privilege
    }

    /// Returns the target text the row stores, as `catalog::grants` prints it.
    pub(crate) fn printed_target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    pub(crate) fn grant_option(&self) -> bool {
        self.grant_option
    }

    pub(crate) fn dormant(&self) -> bool {
        self.dormant
    }

    /// Returns what the row is granted on: for a `Log` row, the privilege of the grant of `log`
    /// that records it, or when no grant of `log` has a row, as after an open that tags none, the
    /// grant whose row over `schema` this row is; for a `Deployment` row, its stored target read
    /// over `schema`.
    ///
    /// Errors:
    /// - [`Broken::UntaggedGrant`] when no grant of `log` records a `Log` row.
    /// - [`Rot::UnreadGrant`] when a `Deployment` row's target does not read as its privilege's.
    pub(crate) fn target(
        &self,
        schema: &Schema,
        log: &[LogGrant],
    ) -> Result<Option<RowTarget>, Error> {
        match self.kind {
            GrantKind::Log => {
                let untagged = log.iter().all(|g| g.row.is_none());
                let records = |g: &LogGrant| {
                    if !untagged {
                        return g.row == Some(self.id);
                    }
                    g.role == self.grantee
                        && g.privilege.privilege() == self.privilege
                        && g.grant_option == self.grant_option
                        && g.dormant == self.dormant
                        && g.privilege.target_text(schema).as_deref() == self.target.as_deref()
                };
                log.iter()
                    .find(|g| records(g))
                    .map(|g| Some(RowTarget::Granted(g.privilege.clone())))
                    .ok_or_else(|| Broken::UntaggedGrant(self.id).into())
            }
            GrantKind::Deployment => self
                .target
                .as_deref()
                .map(|t| {
                    RowTarget::deployed(schema, self.privilege, t)
                        .ok_or_else(|| Rot::UnreadGrant(self.id).into())
                })
                .transpose(),
        }
    }

    /// Returns what the row gives its grantee, granted on `target`.
    pub(crate) fn into_deployed(self, target: Option<RowTarget>) -> DeployedGrant {
        DeployedGrant {
            grantee: self.grantee,
            privilege: self.privilege,
            target,
            grant_option: self.grant_option,
            dormant: self.dormant,
        }
    }

    /// Returns whether `other` differs from this row only in id and dormancy.
    pub(crate) fn pairs(&self, other: &RoleGrant) -> bool {
        RoleGrant {
            id: other.id,
            dormant: other.dormant,
            ..self.clone()
        } == *other
    }

    /// Returns `v`, a row of `codec`'s relation it reads, with id `id`.
    pub(crate) fn keyed(codec: &Codec<RoleGrant>, v: &Val, id: i64) -> Val {
        codec.with(v, GRANT_ID, Val::Int(id))
    }
}

const GRANT: Fields = ctor_fields(
    k::ROLE_GRANT,
    &[
        "id",
        "kind",
        "privilege",
        "target",
        "grantee",
        "grantor",
        "grant_option",
        "dormant",
    ],
);
const GRANT_ID: Field = field(GRANT, "id");
const GRANT_KIND: Sum = sum(
    field(GRANT, "kind"),
    &[nullary(k::GRANT_LOG), nullary(k::GRANT_DEPLOYMENT)],
);
const GRANT_PRIVILEGE: Field = field(GRANT, "privilege");
const GRANT_TARGET: Field = field(GRANT, "target");
const GRANT_GRANTEE: Field = field(GRANT, "grantee");
const GRANT_GRANTOR: Field = field(GRANT, "grantor");
const GRANT_OPTION: Field = field(GRANT, "grant_option");
const GRANT_DORMANT: Field = field(GRANT, "dormant");

impl Codec<RoleGrant> {
    /// Returns the position of the grant constructor and the stored row of `g`, in declared
    /// order.
    pub(crate) fn grant(&self, g: &RoleGrant) -> (u32, Vec<Value>) {
        let kind = match g.kind {
            GrantKind::Log => k::GRANT_LOG,
            GrantKind::Deployment => k::GRANT_DEPLOYMENT,
        };
        let text = |t: &str| Value::Text(t.to_owned());
        self.encode(
            k::ROLE_GRANT,
            [
                (GRANT_ID, Value::I64(g.id)),
                (
                    GRANT_KIND.field(),
                    Value::Sum {
                        ctor: self.tag(GRANT_KIND, kind),
                        fields: Vec::new(),
                    },
                ),
                (GRANT_PRIVILEGE, text(g.privilege.name())),
                (
                    GRANT_TARGET,
                    g.target.as_deref().map(text).map_or_else(none, some),
                ),
                (GRANT_GRANTEE, text(&g.grantee)),
                (GRANT_GRANTOR, text(&g.grantor)),
                (GRANT_OPTION, boolean(g.grant_option)),
                (GRANT_DORMANT, boolean(g.dormant)),
            ],
        )
    }
}

impl Relation for relation::Grants {
    type Row = RoleGrant;
}

impl Decode for RoleGrant {
    type Relation = relation::Grants;
    const CTORS: &'static [Ctor<RoleGrant>] = &[Ctor::new(GRANT, |r| {
        Ok(RoleGrant {
            id: r.int(GRANT_ID)?,
            kind: match r.ctor(GRANT_KIND)?.0 {
                k::GRANT_LOG => GrantKind::Log,
                k::GRANT_DEPLOYMENT => GrantKind::Deployment,
                other => return Err(r.unlisted(GRANT_KIND, other)),
            },
            privilege: privilege(r.text(GRANT_PRIVILEGE)?)?,
            target: r.optional_text(GRANT_TARGET)?.map(str::to_owned),
            grantee: r.text(GRANT_GRANTEE)?.to_owned(),
            grantor: r.text(GRANT_GRANTOR)?.to_owned(),
            grant_option: r.flag(GRANT_OPTION)?,
            dormant: r.flag(GRANT_DORMANT)?,
        })
    })
    .with_sums(&[GRANT_KIND])];
}

/// A row of `catalog::migrations`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MigrationRow {
    version: u64,
    hash: Hash,
    applied: i64,
}

impl MigrationRow {
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    pub(crate) fn hash(&self) -> &Hash {
        &self.hash
    }

    /// Returns the instant the migration was applied, in microseconds.
    pub(crate) fn applied(&self) -> i64 {
        self.applied
    }
}

const MIGRATION_ROW: Fields = ctor_fields(k::MIGRATION, &["version", "hash", "text", "applied"]);
pub(crate) const MIGRATION_VERSION: Field = field(MIGRATION_ROW, "version");
pub(crate) const MIGRATION_HASH: Field = field(MIGRATION_ROW, "hash");
pub(crate) const MIGRATION_TEXT: Field = field(MIGRATION_ROW, "text");
pub(crate) const MIGRATION_APPLIED: Field = field(MIGRATION_ROW, "applied");

impl Relation for relation::Migrations {
    type Row = MigrationRow;
}

impl Decode for MigrationRow {
    type Relation = relation::Migrations;
    const CTORS: &'static [Ctor<MigrationRow>] = &[Ctor::new(MIGRATION_ROW, |r| {
        let hash = r.bytes(MIGRATION_HASH)?;
        Ok(MigrationRow {
            version: u64::try_from(r.int(MIGRATION_VERSION)?)
                .map_err(|_| r.bad(MIGRATION_VERSION))?,
            hash: hash
                .try_into()
                .map_err(|_| r.refused(format!("holds a hash of {} bytes, not 32", hash.len())))?,
            applied: r.instant(MIGRATION_APPLIED)?,
        })
    })];
}

/// A count or duration of a setting, in microseconds for a duration: an `i64` from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NonNegative(i64);

impl NonNegative {
    /// Returns `n`, `None` when it is below 0.
    pub(crate) fn new(n: i64) -> Option<NonNegative> {
        (n >= 0).then_some(NonNegative(n))
    }

    pub(crate) fn get(self) -> i64 {
        self.0
    }

    pub(crate) fn unsigned(self) -> u64 {
        self.0.cast_unsigned()
    }
}

/// A row of `catalog::settings`. Each fraction of `VacuumBudget` is from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingRow {
    StatementLimit(Option<NonNegative>),
    TransactionLimit(Option<NonNegative>),
    IdleLimit(Option<NonNegative>),
    StreamIdleLimit(NonNegative),
    RequestWindow(NonNegative),
    SafePointDelay(NonNegative),
    ReplicaWait(NonNegative),
    DefaultLease(NonNegative),
    FeedRetention(NonNegative),
    StatsWindow(NonNegative),
    StatsRetention(NonNegative),
    WaitSampling {
        every: NonNegative,
        keep: NonNegative,
    },
    ConflictLog(NonNegative),
    VacuumBudget {
        io: F64,
        cpu: F64,
    },
    ScrubInterval(Option<NonNegative>),
    LeaseGrace(NonNegative),
    BlockingNoticePeriod(NonNegative),
    ReplicaVacuumWait(NonNegative),
    RetryLimit(NonNegative),
    RetentionWindow(NonNegative),
    QueryStatsLimit(NonNegative),
}

const LIMIT: &[&str] = &["id", "limit"];
const KEEP: &[&str] = &["id", "keep"];
const WAIT: &[&str] = &["id", "wait"];
const LENGTH: &[&str] = &["id", "length"];

const STATEMENT_LIMIT: Field = field(ctor_fields(k::SETTING_STATEMENT_LIMIT, LIMIT), "limit");
const TRANSACTION_LIMIT: Field = field(ctor_fields(k::SETTING_TRANSACTION_LIMIT, LIMIT), "limit");
const IDLE_LIMIT: Field = field(ctor_fields(k::SETTING_IDLE_LIMIT, LIMIT), "limit");
const STREAM_IDLE_LIMIT: Field = field(ctor_fields(k::SETTING_STREAM_IDLE_LIMIT, LIMIT), "limit");
const REQUEST_WINDOW: Field = field(ctor_fields(k::SETTING_REQUEST_WINDOW, KEEP), "keep");
const FEED_RETENTION: Field = field(ctor_fields(k::SETTING_FEED_RETENTION, KEEP), "keep");
const STATS_RETENTION: Field = field(ctor_fields(k::SETTING_STATS_RETENTION, KEEP), "keep");
const REPLICA_WAIT: Field = field(ctor_fields(k::SETTING_REPLICA_WAIT, WAIT), "wait");
const REPLICA_VACUUM_WAIT: Field = field(ctor_fields(k::SETTING_REPLICA_VACUUM_WAIT, WAIT), "wait");
const STATS_WINDOW: Field = field(ctor_fields(k::SETTING_STATS_WINDOW, LENGTH), "length");
const RETENTION_WINDOW: Field = field(ctor_fields(k::SETTING_RETENTION_WINDOW, LENGTH), "length");
const SAFE_POINT_DELAY: Field = field(
    ctor_fields(k::SETTING_SAFE_POINT_DELAY, &["id", "delay"]),
    "delay",
);
const DEFAULT_LEASE: Field = field(
    ctor_fields(k::SETTING_DEFAULT_LEASE, &["id", "lease"]),
    "lease",
);
const CONFLICT_LOG: Field = field(
    ctor_fields(k::SETTING_CONFLICT_LOG, &["id", "rows"]),
    "rows",
);
const SCRUB_INTERVAL: Field = field(
    ctor_fields(k::SETTING_SCRUB_INTERVAL, &["id", "every"]),
    "every",
);
const LEASE_GRACE: Field = field(
    ctor_fields(k::SETTING_LEASE_GRACE, &["id", "grace"]),
    "grace",
);
const BLOCKING_NOTICE_PERIOD: Field = field(
    ctor_fields(k::SETTING_BLOCKING_NOTICE_PERIOD, &["id", "period"]),
    "period",
);
const RETRY_LIMIT: Field = field(
    ctor_fields(k::SETTING_RETRY_LIMIT, &["id", "retries"]),
    "retries",
);

const QUERY_STATS_LIMIT: Field = field(
    ctor_fields(k::SETTING_QUERY_STATS_LIMIT, &["id", "shapes"]),
    "shapes",
);

const SAMPLING: Fields = ctor_fields(k::SETTING_WAIT_SAMPLING, &["id", "every", "keep"]);
const SAMPLING_EVERY: Field = field(SAMPLING, "every");
const SAMPLING_KEEP: Field = field(SAMPLING, "keep");
const BUDGET: Fields = ctor_fields(k::SETTING_VACUUM_BUDGET, &["id", "io", "cpu"]);
const IO: Field = field(BUDGET, "io");
const CPU: Field = field(BUDGET, "cpu");

/// Returns `setting`, once header field `id` of `r` holds its constructor's catalog id.
fn keyed(r: &Row<'_>, id: Field, setting: SettingRow) -> Result<SettingRow, Rot> {
    if u64::try_from(r.int(id)?) == Ok(r.ctor_id().raw()) {
        Ok(setting)
    } else {
        Err(r.bad(id))
    }
}

const SECOND: i64 = 1_000_000;
const HOUR: i64 = 3600 * SECOND;
const DAY: i64 = 24 * HOUR;

impl SettingRow {
    /// Returns the row of each setting a new file holds, its default, in declared order.
    pub(crate) fn defaults() -> [SettingRow; 21] {
        use SettingRow as S;
        let n = NonNegative;
        [
            S::StatementLimit(None),
            S::TransactionLimit(Some(n(5 * SECOND))),
            S::IdleLimit(None),
            S::StreamIdleLimit(n(30 * SECOND)),
            S::RequestWindow(n(DAY)),
            S::SafePointDelay(n(SECOND / 10)),
            S::ReplicaWait(n(5 * SECOND)),
            S::DefaultLease(n(30 * DAY)),
            S::FeedRetention(n(7 * DAY)),
            S::StatsWindow(n(60 * SECOND)),
            S::StatsRetention(n(30 * DAY)),
            S::WaitSampling {
                every: n(SECOND),
                keep: n(30 * DAY),
            },
            S::ConflictLog(n(10_000)),
            S::VacuumBudget {
                io: F64::new(0.1),
                cpu: F64::new(1.0),
            },
            S::ScrubInterval(Some(n(7 * DAY))),
            S::LeaseGrace(n(HOUR)),
            S::BlockingNoticePeriod(n(DAY)),
            S::ReplicaVacuumWait(n(30 * SECOND)),
            S::RetryLimit(n(5)),
            S::RetentionWindow(n(0)),
            S::QueryStatsLimit(n(5000)),
        ]
    }

    /// Returns the stored value of each field of the row but its header `id`.
    pub(crate) fn stored(self) -> Vec<(Field, Value)> {
        use SettingRow as S;
        let d = |n: NonNegative| Value::Duration(n.0);
        let o = |n: Option<NonNegative>| match n {
            Some(n) => Value::Sum {
                ctor: ctor::SOME,
                fields: vec![Value::Duration(n.0)],
            },
            None => Value::Sum {
                ctor: ctor::NONE,
                fields: Vec::new(),
            },
        };
        match self {
            S::StatementLimit(l) => vec![(STATEMENT_LIMIT, o(l))],
            S::TransactionLimit(l) => vec![(TRANSACTION_LIMIT, o(l))],
            S::IdleLimit(l) => vec![(IDLE_LIMIT, o(l))],
            S::StreamIdleLimit(l) => vec![(STREAM_IDLE_LIMIT, d(l))],
            S::RequestWindow(k) => vec![(REQUEST_WINDOW, d(k))],
            S::SafePointDelay(x) => vec![(SAFE_POINT_DELAY, d(x))],
            S::ReplicaWait(w) => vec![(REPLICA_WAIT, d(w))],
            S::DefaultLease(l) => vec![(DEFAULT_LEASE, d(l))],
            S::FeedRetention(k) => vec![(FEED_RETENTION, d(k))],
            S::StatsWindow(l) => vec![(STATS_WINDOW, d(l))],
            S::StatsRetention(k) => vec![(STATS_RETENTION, d(k))],
            S::WaitSampling { every, keep } => {
                vec![(SAMPLING_EVERY, d(every)), (SAMPLING_KEEP, d(keep))]
            }
            S::ConflictLog(rows) => vec![(CONFLICT_LOG, Value::I64(rows.0))],
            S::VacuumBudget { io, cpu } => vec![(IO, Value::F64(io)), (CPU, Value::F64(cpu))],
            S::ScrubInterval(every) => vec![(SCRUB_INTERVAL, o(every))],
            S::LeaseGrace(g) => vec![(LEASE_GRACE, d(g))],
            S::BlockingNoticePeriod(p) => vec![(BLOCKING_NOTICE_PERIOD, d(p))],
            S::ReplicaVacuumWait(w) => vec![(REPLICA_VACUUM_WAIT, d(w))],
            S::RetryLimit(r) => vec![(RETRY_LIMIT, Value::I64(r.0))],
            S::QueryStatsLimit(n) => vec![(QUERY_STATS_LIMIT, Value::I64(n.0))],
            S::RetentionWindow(l) => vec![(RETENTION_WINDOW, d(l))],
        }
    }

    /// Returns the fixed id of the row's constructor.
    pub(crate) fn ctor(self) -> CatCtorId {
        self.stored()[0].0.fields().ctor()
    }
}

impl Relation for relation::Settings {
    type Row = SettingRow;
}

impl Decode for SettingRow {
    type Relation = relation::Settings;
    const CTORS: &'static [Ctor<SettingRow>] = {
        use SettingRow as S;
        &[
            Ctor::new(STATEMENT_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(STATEMENT_LIMIT.fields(), "id") },
                    S::StatementLimit(r.optional_length(STATEMENT_LIMIT)?),
                )
            }),
            Ctor::new(TRANSACTION_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(TRANSACTION_LIMIT.fields(), "id") },
                    S::TransactionLimit(r.optional_length(TRANSACTION_LIMIT)?),
                )
            }),
            Ctor::new(IDLE_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(IDLE_LIMIT.fields(), "id") },
                    S::IdleLimit(r.optional_length(IDLE_LIMIT)?),
                )
            }),
            Ctor::new(STREAM_IDLE_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(STREAM_IDLE_LIMIT.fields(), "id") },
                    S::StreamIdleLimit(r.length(STREAM_IDLE_LIMIT)?),
                )
            }),
            Ctor::new(REQUEST_WINDOW.fields(), |r| {
                keyed(
                    r,
                    const { field(REQUEST_WINDOW.fields(), "id") },
                    S::RequestWindow(r.length(REQUEST_WINDOW)?),
                )
            }),
            Ctor::new(SAFE_POINT_DELAY.fields(), |r| {
                keyed(
                    r,
                    const { field(SAFE_POINT_DELAY.fields(), "id") },
                    S::SafePointDelay(r.length(SAFE_POINT_DELAY)?),
                )
            }),
            Ctor::new(REPLICA_WAIT.fields(), |r| {
                keyed(
                    r,
                    const { field(REPLICA_WAIT.fields(), "id") },
                    S::ReplicaWait(r.length(REPLICA_WAIT)?),
                )
            }),
            Ctor::new(DEFAULT_LEASE.fields(), |r| {
                keyed(
                    r,
                    const { field(DEFAULT_LEASE.fields(), "id") },
                    S::DefaultLease(r.length(DEFAULT_LEASE)?),
                )
            }),
            Ctor::new(FEED_RETENTION.fields(), |r| {
                keyed(
                    r,
                    const { field(FEED_RETENTION.fields(), "id") },
                    S::FeedRetention(r.length(FEED_RETENTION)?),
                )
            }),
            Ctor::new(STATS_WINDOW.fields(), |r| {
                keyed(
                    r,
                    const { field(STATS_WINDOW.fields(), "id") },
                    S::StatsWindow(r.length(STATS_WINDOW)?),
                )
            }),
            Ctor::new(STATS_RETENTION.fields(), |r| {
                keyed(
                    r,
                    const { field(STATS_RETENTION.fields(), "id") },
                    S::StatsRetention(r.length(STATS_RETENTION)?),
                )
            }),
            Ctor::new(SAMPLING, |r| {
                keyed(
                    r,
                    const { field(SAMPLING, "id") },
                    S::WaitSampling {
                        every: r.length(SAMPLING_EVERY)?,
                        keep: r.length(SAMPLING_KEEP)?,
                    },
                )
            }),
            Ctor::new(CONFLICT_LOG.fields(), |r| {
                keyed(
                    r,
                    const { field(CONFLICT_LOG.fields(), "id") },
                    S::ConflictLog(r.count(CONFLICT_LOG)?),
                )
            }),
            Ctor::new(BUDGET, |r| {
                keyed(
                    r,
                    const { field(BUDGET, "id") },
                    S::VacuumBudget {
                        io: r.fraction(IO)?,
                        cpu: r.fraction(CPU)?,
                    },
                )
            }),
            Ctor::new(SCRUB_INTERVAL.fields(), |r| {
                keyed(
                    r,
                    const { field(SCRUB_INTERVAL.fields(), "id") },
                    S::ScrubInterval(r.optional_length(SCRUB_INTERVAL)?),
                )
            }),
            Ctor::new(LEASE_GRACE.fields(), |r| {
                keyed(
                    r,
                    const { field(LEASE_GRACE.fields(), "id") },
                    S::LeaseGrace(r.length(LEASE_GRACE)?),
                )
            }),
            Ctor::new(BLOCKING_NOTICE_PERIOD.fields(), |r| {
                keyed(
                    r,
                    const { field(BLOCKING_NOTICE_PERIOD.fields(), "id") },
                    S::BlockingNoticePeriod(r.length(BLOCKING_NOTICE_PERIOD)?),
                )
            }),
            Ctor::new(REPLICA_VACUUM_WAIT.fields(), |r| {
                keyed(
                    r,
                    const { field(REPLICA_VACUUM_WAIT.fields(), "id") },
                    S::ReplicaVacuumWait(r.length(REPLICA_VACUUM_WAIT)?),
                )
            }),
            Ctor::new(RETRY_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(RETRY_LIMIT.fields(), "id") },
                    S::RetryLimit(r.count(RETRY_LIMIT)?),
                )
            }),
            Ctor::new(RETENTION_WINDOW.fields(), |r| {
                keyed(
                    r,
                    const { field(RETENTION_WINDOW.fields(), "id") },
                    S::RetentionWindow(r.length(RETENTION_WINDOW)?),
                )
            }),
            Ctor::new(QUERY_STATS_LIMIT.fields(), |r| {
                keyed(
                    r,
                    const { field(QUERY_STATS_LIMIT.fields(), "id") },
                    S::QueryStatsLimit(r.count(QUERY_STATS_LIMIT)?),
                )
            }),
        ]
    };
}

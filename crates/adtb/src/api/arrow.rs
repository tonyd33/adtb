//! Results and loads as Arrow record batches: columns in Arrow's physical layout under a schema
//! of named fields, each sum carrying its constructor ids.

use std::sync::Arc;

use adtb_lang::schema::Schema;
use adtb_lang::textual::key_field_ty;
use adtb_lang::types::{RelRef, Ty};
use adtb_wire::wire::{Ctor, Field as WireField, Type};

use crate::batch::{self, Batch, BatchBuilder};
use crate::exec::ctor_set;
use crate::exec::{self, Val, batch_type, is_record};

use super::TxnId;
use super::cause::Broken;
use super::error::Error;
use super::text::DynRows;

/// The rows of one batch of a result stream.
pub(super) const BATCH_ROWS: usize = 1024;

/// A field of an Arrow schema: its name and the type of its column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub ty: batch::Type,
}

/// The fields of the record batches of one result or one load, in column order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrowSchema {
    pub fields: Vec<Field>,
}

impl ArrowSchema {
    /// Returns the types of the columns, in order.
    pub fn batch_schema(&self) -> batch::Schema {
        batch::Schema::new(self.fields.iter().map(|f| f.ty.clone()).collect())
    }
}

/// Rows as one column per field of an Arrow schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordBatch {
    schema: Arc<ArrowSchema>,
    batch: Batch,
}

impl RecordBatch {
    /// Returns the rows of `batch` under `schema`, or `None` unless the batch's column types are
    /// the types of the schema's fields, in order.
    pub fn new(schema: Arc<ArrowSchema>, batch: Batch) -> Option<RecordBatch> {
        (*batch.schema() == schema.batch_schema()).then_some(RecordBatch { schema, batch })
    }

    pub fn schema(&self) -> &Arc<ArrowSchema> {
        &self.schema
    }

    pub fn batch(&self) -> &Batch {
        &self.batch
    }

    pub fn num_rows(&self) -> usize {
        self.batch.len()
    }
}

/// A result as record batches of one schema.
#[derive(Debug)]
pub struct ArrowStream {
    schema: Arc<ArrowSchema>,
    mapped: Vec<ArrowField>,
    batches: std::vec::IntoIter<RecordBatch>,
}

impl ArrowStream {
    pub fn schema(&self) -> Arc<ArrowSchema> {
        self.schema.clone()
    }

    /// Returns the columns as the wire's Arrow format maps the result type, in the order of the
    /// schema's fields.
    pub fn mapped(&self) -> &[ArrowField] {
        &self.mapped
    }
}

/// How the elements of a result fill the columns of its record batches.
#[derive(Clone, Debug)]
pub(super) struct Columns {
    schema: Arc<ArrowSchema>,
    mapped: Vec<ArrowField>,
    by: exec::Rows,
    /// For a record element, the position of each column's field among the element's fields.
    order: Option<Vec<usize>>,
}

impl Columns {
    pub(super) fn schema(&self) -> &Arc<ArrowSchema> {
        &self.schema
    }

    pub(super) fn mapped(&self) -> &[ArrowField] {
        &self.mapped
    }

    /// Returns `v`, an element, with its fields in the order of the columns.
    fn arranged(&self, v: Val) -> Val {
        match (&self.order, v) {
            (Some(order), Val::Record(xs)) => {
                Val::Record(order.iter().map(|at| xs[*at].clone()).collect())
            }
            (_, v) => v,
        }
    }
}

impl Iterator for ArrowStream {
    type Item = Result<RecordBatch, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.batches.next().map(Ok)
    }
}

/// Returns `rows` as record batches over `schema`: one column per field of a record element,
/// one column `row` of a sum element of two or more constructors, and one column `value` of
/// any other element.
pub(super) fn stream(schema: &Schema, rows: DynRows) -> Result<ArrowStream, Error> {
    let cols = layout(schema, &rows.ty().clone())?;
    let vals: Vec<Val> = (rows.map(|v| v.map(|v| cols.arranged(v)))).collect::<Result<_, _>>()?;
    let batches = exec::batches(
        &Val::List(Arc::from(vals)),
        &cols.schema.batch_schema(),
        cols.by,
        BATCH_ROWS,
    )
    .map_err(unbatched)?;
    let batches: Vec<RecordBatch> = batches
        .into_iter()
        .map(|batch| RecordBatch {
            schema: cols.schema.clone(),
            batch,
        })
        .collect();
    Ok(ArrowStream {
        schema: cols.schema,
        mapped: cols.mapped,
        batches: batches.into_iter(),
    })
}

/// Returns the columns of the record batches of a result whose elements are of type `elem`.
///
/// Fail with an internal error when a column holds no batch type or no wire type, or the batch's
/// columns are not the Arrow columns the wire's format maps the type to, by name and in order.
pub(super) fn layout(schema: &Schema, elem: &Ty) -> Result<Columns, Error> {
    let named = |Filled { fields, .. }: &Filled, mapped: &Vec<ArrowField>| {
        fields.len() == mapped.len() && fields.iter().zip(mapped).all(|(f, m)| f.name == m.name)
    };
    let wire = super::wire::result_type(schema, elem);
    let (
        Filled {
            fields,
            rows: by,
            order,
        },
        mapped,
    ) = (columns(schema, elem))
        .zip(wire.and_then(|w| mapped(schema, elem, &w)))
        .filter(|(f, m)| named(f, m))
        .ok_or_else(|| Error::internal(Broken::NoColumns(elem.clone())))?;
    Ok(Columns {
        schema: Arc::new(ArrowSchema { fields }),
        mapped,
        by,
        order,
    })
}

/// Returns `rows` as one record batch of the columns `cols`.
pub(super) fn record_batch(cols: &Columns, rows: Vec<Val>) -> Result<RecordBatch, Error> {
    let n = rows.len();
    let rows: Vec<Val> = rows.into_iter().map(|v| cols.arranged(v)).collect();
    let arrow = &cols.schema;
    let mut batches = exec::batches(
        &Val::List(Arc::from(rows)),
        &arrow.batch_schema(),
        cols.by,
        n.max(1),
    )
    .map_err(unbatched)?;
    let batch = batches
        .pop()
        .unwrap_or_else(|| BatchBuilder::new(arrow.batch_schema()).finish());
    Ok(RecordBatch {
        schema: arrow.clone(),
        batch,
    })
}

/// Returns the client error of a batch that the executor could not fill with `e`.
fn unbatched(e: exec::Error) -> Error {
    Error::of_exec(TxnId::NONE, e, |_| None)
}

/// The columns of a result.
struct Filled {
    fields: Vec<Field>,
    /// How an element fills them.
    rows: exec::Rows,
    /// The order of a record's.
    order: Option<Vec<usize>>,
}

/// Returns the fields of the columns of a result whose elements are of type `elem`, how an
/// element fills them, and for an anonymous record the position of each column's field among
/// its fields, the columns in the order the record is written.
fn columns(schema: &Schema, elem: &Ty) -> Option<Filled> {
    let t = crate::plan::repr(schema, elem);
    let column = |name: &str, ty: &Ty| -> Option<Field> {
        Some(Field {
            name: name.to_owned(),
            ty: batch_type(schema, ty)?,
        })
    };
    if let Ty::Record(fs) = &t {
        let (order, fields): (Vec<usize>, Vec<Field>) = (fs.written())
            .map(|(at, (n, f))| Some((at, column(n, f)?)))
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .unzip();
        return Some(Filled {
            fields,
            rows: exec::Rows::Fields,
            order: Some(order),
        });
    }
    let fields: Option<Vec<(String, Ty)>> = match (&t, ctor_set(schema, &t).as_slice()) {
        (t, _) if is_record(schema, t) => Some(exec::stored_ctors(schema, t).swap_remove(0).1),
        (Ty::Data { .. }, &[c]) => Some(exec::stored_ctors(schema, &t).swap_remove(c as usize).1),
        _ => None,
    };
    if let Some(fs) = fields {
        let fields = fs
            .iter()
            .map(|(n, f)| column(n, f))
            .collect::<Option<_>>()?;
        return Some(Filled {
            fields,
            rows: exec::Rows::Fields,
            order: None,
        });
    }
    let named = if is_sum(schema, &t) { "row" } else { "value" };
    Some(Filled {
        fields: vec![column(named, elem)?],
        rows: exec::Rows::Whole,
        order: None,
    })
}

/// Returns whether `t`, a type no newtype wraps, is a sum of two or more constructors other
/// than `Bool` and `Option`.
fn is_sum(schema: &Schema, t: &Ty) -> bool {
    match t {
        Ty::Data { def, .. } => {
            let prelude = [schema.prelude().bool(), schema.prelude().option()];
            !prelude.contains(def) && schema.ty(*def).ctors().len() >= 2
        }
        Ty::Sum { ctors, .. } => ctors.len() >= 2,
        _ => false,
    }
}

/// The Arrow type of a column or a child, as the wire's Arrow format maps a result type. Every
/// time unit is the microsecond.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArrowType {
    Null,
    Boolean,
    Int8,
    Int16,
    Int32,
    Int64,
    UInt32,
    Float32,
    Float64,
    /// Precision 38 at this scale.
    Decimal128(u8),
    Utf8,
    Binary,
    FixedSizeBinary(u32),
    /// At UTC when `utc`, else with no zone.
    Timestamp {
        utc: bool,
    },
    Date32,
    Time64,
    Duration,
    Struct(Vec<ArrowField>),
    List(Box<ArrowField>),
    /// A dense union, each child's type id its position.
    DenseUnion(Vec<ArrowField>),
}

/// A column of a result, or a child of one, as the wire's Arrow format maps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrowField {
    pub name: String,
    pub ty: ArrowType,
    pub nullable: bool,
    /// Key and value pairs, in the order the format lists them.
    pub metadata: Vec<(String, String)>,
}

/// The most children one union holds: the type ids of an Arrow union are signed bytes, and the
/// wire's Arrow format nests a union past this many.
const UNION_CHILDREN: usize = 127;

/// Returns the columns of a result whose elements are of type `elem`, `w` its wire type, as the
/// wire's Arrow format maps them: one per field of a record, one `value` of type `Null` of `()`,
/// one `row` of a sum of two or more constructors other than `Bool` and `Option`, and one
/// `value` of any other element. Returns `None` when `w` is not the wire type of `elem`.
pub(super) fn mapped(schema: &Schema, elem: &Ty, w: &Type) -> Option<Vec<ArrowField>> {
    let t = crate::plan::repr(schema, elem);
    if matches!(t, Ty::Unit) {
        return Some(vec![plain("value", ArrowType::Null)]);
    }
    let w = unwrapped(w);
    let whole = matches!(t, Ty::Key { .. });
    if let (false, Some(fs)) = (whole, record_fields(schema, &t, w)) {
        return fs;
    }
    if let (Type::Sum { ctors, .. }, false) = (w, prelude_sum(schema, &t)) {
        let row = union(schema, &t, ctors)?;
        return Some(vec![plain("row", ArrowType::DenseUnion(row))]);
    }
    Some(vec![column(schema, "value", elem, w)?])
}

/// Returns the columns of `t`, `w` its wire type, when it maps as a record: an anonymous or
/// declared record, or a sum whose static set has one constructor.
fn record_fields(schema: &Schema, t: &Ty, w: &Type) -> Option<Option<Vec<ArrowField>>> {
    let fields = match w {
        Type::Record { fields, .. } => fields,
        Type::Sum { ctors, .. } if ctors.len() == 1 => &ctors[0].fields,
        _ => return None,
    };
    Some(struct_fields(schema, t, w, fields))
}

/// Returns whether `t` is `Bool` or an `Option`.
fn prelude_sum(schema: &Schema, t: &Ty) -> bool {
    let p = schema.prelude();
    matches!(t, Ty::Data { def, .. } if [p.bool(), p.option()].contains(def))
}

fn plain(name: &str, ty: ArrowType) -> ArrowField {
    ArrowField {
        name: name.to_owned(),
        ty,
        nullable: false,
        metadata: Vec::new(),
    }
}

/// Returns `w` with each newtype and key unwrapped to the type its values take.
fn unwrapped(w: &Type) -> &Type {
    match w {
        Type::Newtype { inner, .. } | Type::Key { value: inner, .. } => unwrapped(inner),
        w => w,
    }
}

/// Returns the column `name` holding values of `ty`, `w` its wire type.
fn column(schema: &Schema, name: &str, ty: &Ty, w: &Type) -> Option<ArrowField> {
    let t = crate::plan::repr(schema, ty);
    let w = unwrapped(w);
    let field = |ty| Some(plain(name, ty));
    let t = match (&t, w) {
        (Ty::Key { rel, .. }, Type::Record { fields, .. }) => {
            let RelRef::Declared(rel) = rel else {
                return None;
            };
            let fs = (fields.iter())
                .map(|f| column(schema, &f.name, &key_field_ty(schema, *rel, &f.name), &f.ty))
                .collect::<Option<_>>()?;
            return field(ArrowType::Struct(fs));
        }
        (Ty::Key { rel, .. }, w) => {
            let RelRef::Declared(rel) = rel else {
                return None;
            };
            let r = schema.relation(*rel);
            match (r.key.as_slice(), w) {
                (_, Type::I64 | Type::Uuid) => return field(base(w)?),
                ([f], w) => return column(schema, name, &key_field_ty(schema, *rel, f), w),
                _ => return None,
            }
        }
        (Ty::Set(e) | Ty::NonEmpty(e), Type::Set(we)) => {
            return field(ArrowType::List(Box::new(column(schema, "item", e, we)?)));
        }
        (Ty::Base(_), w) => return field(base(w)?),
        (t, _) => t,
    };
    if let Some(fs) = record_fields(schema, t, w) {
        return field(ArrowType::Struct(fs?));
    }
    let Type::Sum { ctors, .. } = w else {
        return None;
    };
    let p = schema.prelude();
    match t {
        Ty::Data { def, .. } if *def == p.bool() => field(ArrowType::Boolean),
        Ty::Data { def, .. } if *def == p.option() => option(schema, name, t, ctors),
        _ if ctors.iter().all(|c| c.fields.is_empty()) => {
            let mut tags: Vec<&Ctor> = ctors.iter().collect();
            tags.sort_by_key(|c| c.tag);
            let listed: Vec<String> = tags
                .iter()
                .map(|c| format!("{}={}", c.tag, c.name))
                .collect();
            Some(ArrowField {
                metadata: vec![("adt.enum".to_owned(), listed.join(","))],
                ..plain(name, ArrowType::UInt32)
            })
        }
        _ => field(ArrowType::DenseUnion(union(schema, t, ctors)?)),
    }
}

/// Returns the column `name` of `Option T`, `t`, whose wire constructors are `ctors`: `T`'s
/// column made nullable, or for `T` a sum of two or more constructors some with fields, or an
/// `Option`, a dense union of `None` and `T`'s constructors.
fn option(schema: &Schema, name: &str, t: &Ty, ctors: &[Ctor]) -> Option<ArrowField> {
    let Ty::Data { args, .. } = t else {
        return None;
    };
    let [inner] = args.as_slice() else {
        return None;
    };
    let none = ctors.iter().find(|c| c.fields.is_empty())?;
    let [some] = &ctors.iter().find(|c| !c.fields.is_empty())?.fields[..] else {
        return None;
    };
    let some_w = unwrapped(&some.ty);
    let some_t = crate::plan::repr(schema, inner);
    let summed = matches!(some_w, Type::Sum { ctors, .. }
        if ctors.len() > 1 && ctors.iter().any(|c| !c.fields.is_empty()));
    if !summed {
        return Some(ArrowField {
            nullable: true,
            ..column(schema, name, inner, &some.ty)?
        });
    }
    let Type::Sum {
        ctors: inner_ctors, ..
    } = some_w
    else {
        return None;
    };
    let mut kids = vec![ctor_child(schema, &[], none)?];
    kids.extend(
        inner_ctors
            .iter()
            .map(|c| ctor_child(schema, &ctor_tys(schema, &some_t, c)?, c))
            .collect::<Option<Vec<_>>>()?,
    );
    Some(plain(name, ArrowType::DenseUnion(nested(kids))))
}

/// Returns the children of a dense union over the constructors `ctors` of the sum `t`, in
/// increasing tag order, nested past [`UNION_CHILDREN`].
fn union(schema: &Schema, t: &Ty, ctors: &[Ctor]) -> Option<Vec<ArrowField>> {
    let kids = (ctors.iter())
        .map(|c| ctor_child(schema, &ctor_tys(schema, t, c)?, c))
        .collect::<Option<Vec<_>>>()?;
    Some(nested(kids))
}

/// Returns `kids`, each a constructor's child, sorted by tag and grouped into unions of at most
/// [`UNION_CHILDREN`] children, each inner union named by its index.
fn nested(mut kids: Vec<ArrowField>) -> Vec<ArrowField> {
    kids.sort_by_key(tag_of);
    let mut group = 1;
    while group * UNION_CHILDREN < kids.len() {
        group *= UNION_CHILDREN;
    }
    if group == 1 {
        return kids;
    }
    let mut out = Vec::new();
    let mut rest = kids.into_iter().peekable();
    while rest.peek().is_some() {
        let part: Vec<ArrowField> = rest.by_ref().take(group).collect();
        out.push(plain(
            &out.len().to_string(),
            ArrowType::DenseUnion(nested(part)),
        ));
    }
    out
}

fn tag_of(k: &ArrowField) -> u64 {
    (k.metadata.iter())
        .find(|(m, _)| m == "adt.ctor")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(u64::MAX)
}

/// Returns the child of constructor `c`, whose fields have types `tys`: a struct of its fields,
/// or `Null` when it has none.
fn ctor_child(schema: &Schema, tys: &[(String, Ty)], c: &Ctor) -> Option<ArrowField> {
    let ty = if c.fields.is_empty() {
        ArrowType::Null
    } else {
        ArrowType::Struct(fields_of(schema, tys, &c.fields)?)
    };
    Some(ArrowField {
        metadata: vec![("adt.ctor".to_owned(), c.tag.to_string())],
        ..plain(&c.name, ty)
    })
}

/// Returns the fields of the constructor of `t` that the wire constructor `c` describes, the
/// header's first.
fn ctor_tys(schema: &Schema, t: &Ty, c: &Ctor) -> Option<Vec<(String, Ty)>> {
    let at = match t {
        Ty::Data { def, .. } => (0..schema.ty(*def).ctors().len() as u32)
            .find(|i| crate::catalog::wire_tag(schema, *def, *i) == Some(c.tag))?,
        Ty::Sum { ctors, .. } => ctors.into_iter().position(|(n, _)| *n == c.name)? as u32,
        Ty::Tag(_) => return Some(Vec::new()),
        _ => return None,
    };
    exec::ctor_fields(schema, t).into_iter().nth(at as usize)
}

/// Returns the fields `wfs` of a record or of a sum's one constructor, `t`, as columns.
fn struct_fields(schema: &Schema, t: &Ty, w: &Type, wfs: &[WireField]) -> Option<Vec<ArrowField>> {
    let tys: Vec<(String, Ty)> = match (t, w) {
        (Ty::Record(fs), _) => fs.to_vec(),
        (Ty::Unit | Ty::Tag(_), _) => Vec::new(),
        (_, Type::Sum { ctors, .. }) => ctor_tys(schema, t, ctors.first()?)?,
        (t, _) if is_record(schema, t) => exec::ctor_fields(schema, t).swap_remove(0),
        _ => return None,
    };
    fields_of(schema, &tys, wfs)
}

/// Returns the columns of the wire fields `wfs`, in their order, each of the type `tys` names.
fn fields_of(schema: &Schema, tys: &[(String, Ty)], wfs: &[WireField]) -> Option<Vec<ArrowField>> {
    (wfs.iter())
        .map(|f| {
            let (_, t) = tys.iter().find(|(n, _)| *n == f.name)?;
            column(schema, &f.name, t, &f.ty)
        })
        .collect()
}

/// Returns the Arrow type of the base wire type `w`.
fn base(w: &Type) -> Option<ArrowType> {
    let zoned = || {
        let parts = [
            ("local", ArrowType::Timestamp { utc: false }),
            ("zone", ArrowType::Utf8),
            ("offset", ArrowType::Int32),
        ];
        ArrowType::Struct(parts.into_iter().map(|(n, t)| plain(n, t)).collect())
    };
    Some(match w {
        Type::I8 => ArrowType::Int8,
        Type::I16 => ArrowType::Int16,
        Type::I32 => ArrowType::Int32,
        Type::I64 => ArrowType::Int64,
        Type::F32 => ArrowType::Float32,
        Type::F64 => ArrowType::Float64,
        Type::Decimal(s) => ArrowType::Decimal128(*s),
        Type::Text => ArrowType::Utf8,
        Type::Bytes | Type::SortKey => ArrowType::Binary,
        Type::Instant => ArrowType::Timestamp { utc: true },
        Type::Date => ArrowType::Date32,
        Type::Time => ArrowType::Time64,
        Type::DateTime => ArrowType::Timestamp { utc: false },
        Type::ZonedDateTime => zoned(),
        Type::Duration => ArrowType::Duration,
        Type::Period => ArrowType::Struct(vec![
            plain("months", ArrowType::Int32),
            plain("days", ArrowType::Int32),
        ]),
        Type::Uuid => ArrowType::FixedSizeBinary(16),
        Type::Record { .. }
        | Type::Sum { .. }
        | Type::Set(_)
        | Type::Key { .. }
        | Type::Newtype { .. } => {
            return None;
        }
    })
}

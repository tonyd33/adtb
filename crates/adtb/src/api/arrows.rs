//! The rows of a constructor relation as an Arrow IPC stream in the external type mapping.

use adtb_lang::schema::Schema;
use adtb_lang::types::{RelId, Ty};

use crate::batch::{
    Batch, Batches, Budget, FileCtor, FileField, FileSchema, FileType, IpcError, SumKind,
    write_ipc_batch, write_ipc_end, write_ipc_head,
};
use crate::exec::{Val, conv, from_stored, from_stored_row, to_stored};
use crate::heap::FieldType;
use crate::key::Value;
use crate::plan::repr;

use crate::exec::{field_type, is_record, key_value_ty, row, scalar, stored_ctors};

/// Returns the columns of a row of constructor `ctor` of relation `rel`.
pub(crate) fn file_schema(schema: &Schema, rel: RelId, ctor: u32) -> FileSchema {
    FileSchema::new(fields(schema, &row(schema, rel, ctor)))
}

fn fields(schema: &Schema, fs: &[(String, Ty)]) -> Vec<FileField> {
    fs.iter()
        .map(|(name, ty)| FileField {
            name: name.clone(),
            ty: file_type(schema, ty),
        })
        .collect()
}

fn file_type(schema: &Schema, ty: &Ty) -> FileType {
    match repr(schema, ty) {
        Ty::Base(b) => FileType::Scalar(scalar(b)),
        Ty::Key { rel, .. } => file_type(schema, &key_value_ty(schema, rel)),
        Ty::Record(fs) => FileType::Record(fields(schema, &fs)),
        Ty::Unit => FileType::Record(Vec::new()),
        Ty::Set(e) | Ty::NonEmpty(e) => FileType::List(Box::new(file_type(schema, &e))),
        t if is_record(schema, &t) => {
            FileType::Record(fields(schema, &stored_ctors(schema, &t)[0].1))
        }
        t => FileType::Sum(
            kind(schema, &t),
            ctor_names(schema, &t)
                .into_iter()
                .zip(stored_ctors(schema, &t))
                .map(|(name, (id, fs))| FileCtor {
                    id,
                    name,
                    fields: fields(schema, &fs),
                })
                .collect(),
        ),
    }
}

/// Returns which sum `t` is, by the identity of its declaration.
fn kind(schema: &Schema, t: &Ty) -> SumKind {
    match t {
        Ty::Data { def, .. } if *def == schema.prelude().bool() => SumKind::Bool,
        Ty::Data { def, .. } if *def == schema.prelude().option() => SumKind::Option,
        _ => SumKind::Other,
    }
}

fn ctor_names(schema: &Schema, t: &Ty) -> Vec<String> {
    match repr(schema, t) {
        Ty::Tag(t) => ctor_names(schema, &t),
        Ty::Data { def, .. } => schema
            .ty(def)
            .ctors()
            .iter()
            .map(|c| c.name.clone())
            .collect(),
        Ty::Sum { ctors, .. } => ctors.into_iter().map(|(name, _)| name).collect(),
        t => panic!("{t:?} is not a sum"),
    }
}

/// An Arrow IPC stream of rows of one constructor being written, the rows of its last record
/// batch held until the next row would take the batch's [`weight`] past its limit.
pub(crate) struct RowsWriter {
    file: FileSchema,
    types: Vec<FieldType>,
    held: Vec<Vec<Value>>,
    used: usize,
    limit: usize,
}

impl RowsWriter {
    /// Returns a writer of rows of constructor `ctor` of `rel`, writing the stream's start to
    /// `out`.
    pub(crate) fn new(
        schema: &Schema,
        rel: RelId,
        ctor: u32,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> RowsWriter {
        let file = file_schema(schema, rel, ctor);
        let types = row(schema, rel, ctor)
            .iter()
            .map(|(_, t)| field_type(schema, t))
            .collect();
        write_ipc_head(&file, out).expect("a Vec takes any bytes");
        RowsWriter {
            file,
            types,
            held: Vec::new(),
            used: 0,
            limit,
        }
    }

    /// Add `row`, writing to `out` the batch it does not fit.
    pub(crate) fn push(&mut self, row: &Val, out: &mut Vec<u8>) {
        let stored: Vec<Value> = (self.types.iter())
            .zip(row.fields().expect("a row is a constructor's fields"))
            .map(|(t, v)| to_stored(t, v).expect("a stored row has its heap form"))
            .collect();
        let w = 1 + stored.iter().map(weight).sum::<usize>();
        if !self.held.is_empty() && self.used + w > self.limit {
            self.flush(out);
        }
        self.used += w;
        self.held.push(stored);
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        let rows = self.held.iter().map(Vec::as_slice);
        let batch = Batch::from_rows(self.file.schema().clone(), rows);
        write_ipc_batch(&self.file, &batch, out)
            .expect("a Vec takes any bytes and each batch has the file's schema");
        self.held.clear();
        self.used = 0;
    }

    /// Write the last batch and the stream's end to `out`.
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.flush(out);
        write_ipc_end(out).expect("a Vec takes any bytes");
    }
}

/// Returns at least what `v` adds to the elements or value bytes of any one column.
fn weight(v: &Value) -> usize {
    match v {
        Value::Text(t) => 1 + t.len(),
        Value::Bytes(b) | Value::SortKey(b) => 1 + b.len(),
        Value::ZonedDateTime { zone, .. } => 64 + zone.len(),
        Value::Period { .. } => 32,
        Value::Record(fs) | Value::Sum { fields: fs, .. } => {
            1 + fs.iter().map(weight).sum::<usize>()
        }
        _ => 1,
    }
}

/// Returns the most rows a stream of `len` bytes of `file`'s columns may hold: the rows hold
/// distinct keys, so a row of no bits admits one row, and any other row takes its bits.
pub(crate) fn row_budget(file: &FileSchema, len: usize) -> usize {
    match file.row_bits() {
        0 => 1,
        w => 8 * len / w,
    }
}

/// Call `each` with the rows of each record batch of constructor `ctor` of `rel` that the Arrow
/// IPC stream of `len` bytes `src` reads holds, at most [`row_budget`] in all, holding one
/// batch at a time.
pub(crate) fn each_batch<E: From<IpcError>>(
    schema: &Schema,
    (rel, ctor): (RelId, u32),
    (src, len): (impl std::io::Read, usize),
    mut each: impl FnMut(Vec<Val>) -> Result<(), E>,
) -> Result<(), E> {
    let file = file_schema(schema, rel, ctor);
    let fields = row(schema, rel, ctor);
    let convs: Vec<_> = fields.iter().map(|(_, t)| conv(schema, t)).collect();
    let budget = Budget::new(row_budget(&file, len));
    let mut batches = Batches::new(src, len, &file, &budget)?;
    while let Some(b) = batches.next_batch()? {
        let rows = (0..b.len())
            .map(|i| {
                let r = b.row(i);
                let vs = from_stored_row(&convs, &r).map_err(|_| {
                    let at = convs
                        .iter()
                        .zip(&r)
                        .position(|(c, v)| from_stored(c, v).is_err());
                    IpcError::BadValue {
                        column: at.map_or_else(String::new, |i| fields[i].0.clone()),
                        row: None,
                        what: "is not of its field's type",
                    }
                })?;
                Ok(Val::ctor(ctor, vs))
            })
            .collect::<Result<Vec<_>, IpcError>>()?;
        each(rows)?;
    }
    Ok(())
}

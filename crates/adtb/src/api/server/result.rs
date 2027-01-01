//! The results of a task: their layout, the batches the transport takes, and the completion.

use std::sync::Arc;

use adtb_lang::schema::Committed;
use adtb_lang::textual::Form;
use adtb_lang::types::Ty;
use adtb_wire::wire::{self, Type};

use crate::exec::{Arena, Grant, Val};

use super::super::arrow::{self, ArrowField, ArrowSchema, RecordBatch};
use super::super::error_value::unwired;
use super::super::wire::{Unencoded, Unwired};
use super::super::{Error, Position, TxnId};
use super::activity::Facts;

/// The form a task's result batches take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Rows,
    Arrow,
}

/// The type and form of one result's elements, which every batch of the result shares.
#[derive(Debug)]
pub struct Layout {
    schema: Arc<Committed>,
    ty: Ty,
    /// The wire type of each element, for a task submitted for rows.
    wire: Option<Type>,
    form: Form,
    ordered: bool,
    described: Option<Vec<u8>>,
    arrow: Option<arrow::Columns>,
}

impl Layout {
    /// Returns the layout of elements of `ty`, whose wire type is `wire`.
    pub(super) fn new(
        schema: &Arc<Committed>,
        ty: Ty,
        wire: Option<Type>,
        ordered: bool,
        format: Format,
    ) -> Result<Layout, Error> {
        let (wire, described, arrow) = match format {
            Format::Rows => {
                let described = super::super::wire::result_type_body(&ty, wire.clone(), ordered)?;
                (wire, Some(described), None)
            }
            Format::Arrow => (None, None, Some(arrow::layout(schema, &ty)?)),
        };
        Ok(Layout {
            form: Form::of(schema, &ty),
            schema: schema.clone(),
            wire,
            ty,
            ordered,
            described,
            arrow,
        })
    }

    /// Returns the type of each element.
    pub fn ty(&self) -> &Ty {
        &self.ty
    }

    /// Returns the form the textual syntax prints each element at.
    pub fn form(&self) -> &Form {
        &self.form
    }

    /// Returns whether the elements come in the order of an `order by`; otherwise they come in
    /// no stated order.
    pub fn ordered(&self) -> bool {
        self.ordered
    }

    /// Returns the body of the ResultType message of a task submitted for rows; `None` for one
    /// submitted for Arrow.
    pub fn result_type(&self) -> Option<&[u8]> {
        self.described.as_deref()
    }

    /// Returns the wire encoding of each element of `batch`, a batch of this layout's task
    /// submitted for rows, in the batch's order.
    ///
    /// Fail with an internal error naming the element type when the task was submitted for Arrow
    /// or an element has no wire encoding.
    pub fn rows(&self, batch: &ResultBatch) -> Result<Vec<Vec<u8>>, Error> {
        let unwired = |why| Error::rejected(unwired(Unwired::Result(self.ty.clone()), why));
        let (Some(w), Some(rows)) = (&self.wire, batch.rows()) else {
            return Err(unwired(Unencoded::NoType));
        };
        (rows.iter())
            .map(|v| {
                let value = super::super::wire::to_wire(&self.schema, &self.ty, w, v)
                    .ok_or_else(|| unwired(Unencoded::NotOfType))?;
                let mut out = wire::Writer::new();
                wire::encode(w, &value, &mut out).map_err(|e| unwired(Unencoded::Wire(e)))?;
                Ok(out.into_bytes())
            })
            .collect()
    }

    /// Returns the schema of the record batches of a task submitted for Arrow.
    pub fn arrow(&self) -> Option<&Arc<ArrowSchema>> {
        self.arrow.as_ref().map(arrow::Columns::schema)
    }

    /// Returns the columns of a task submitted for Arrow as the wire's Arrow format maps the
    /// element type, in the order of the schema's fields.
    pub fn mapped(&self) -> Option<&[ArrowField]> {
        self.arrow.as_ref().map(arrow::Columns::mapped)
    }

    /// Returns `rows` as one batch of this layout, charged to `held`.
    pub(super) fn batch(&self, rows: Vec<Val>, held: Arena) -> Result<ResultBatch, Error> {
        let len = rows.len();
        let body = match &self.arrow {
            None => Body::Rows(rows),
            Some(cols) => Body::Arrow(arrow::record_batch(cols, rows)?),
        };
        Ok(ResultBatch { body, len, held })
    }
}

#[derive(Debug)]
enum Body {
    Rows(Vec<Val>),
    Arrow(RecordBatch),
}

/// Elements of a result handed to the transport. It holds a reservation of its call's memory
/// grant until it is released or dropped.
#[derive(Debug)]
pub struct ResultBatch {
    body: Body,
    len: usize,
    held: Arena,
}

impl ResultBatch {
    /// Returns the number of elements.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the bytes of the grant the batch holds.
    pub fn bytes(&self) -> usize {
        self.held.bytes()
    }

    /// Returns the elements of a batch of a task submitted for rows.
    pub fn rows(&self) -> Option<&[Val]> {
        match &self.body {
            Body::Rows(rows) => Some(rows),
            Body::Arrow(_) => None,
        }
    }

    /// Returns the record batch of a task submitted for Arrow.
    pub fn record_batch(&self) -> Option<&RecordBatch> {
        match &self.body {
            Body::Arrow(b) => Some(b),
            Body::Rows(_) => None,
        }
    }

    /// Return the batch's reservation to its grant.
    pub fn release(self) {}
}

/// The memory grant of a call that failed, given back once dropped. The call is in `sys::calls`
/// until then.
#[derive(Debug)]
pub struct Kept {
    pub(super) _grant: Arc<Grant>,
    pub(super) _call: Option<Arc<Facts>>,
}

/// How a task ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Completion {
    /// A call that only read, at the position of its snapshot.
    Read {
        snapshot: Position,
    },
    /// A call that committed, after `attempts` attempts. `incomplete` when its output was
    /// abandoned before every batch was delivered.
    Committed {
        position: Position,
        attempts: u32,
        incomplete: bool,
    },
    /// A Begin, naming the transaction it began.
    Begun {
        txn: TxnId,
    },
    /// A call of an interactive transaction, its effects provisional until the transaction
    /// commits, at the position of the transaction's snapshot. `incomplete` when its output was
    /// abandoned before every batch was delivered.
    Provisional {
        snapshot: Position,
        incomplete: bool,
    },
    RolledBack,
    Failed(Error),
}

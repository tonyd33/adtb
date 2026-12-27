use crate::key::Value;

use super::super::row::Unencodable;
use super::limits::{Oversize, within};
use super::{Error, Heap};

/// A row encoded in the row format of one heap, kept by the heap's id, which names a heap of one
/// file only. Only [`Heap::encoded`] and [`Heap::admit`] build one, and a heap of that id takes
/// it.
///
/// Precondition: a caller gives it to no heap of another file, which may have the id too.
#[derive(Debug)]
pub struct EncodedRow {
    heap: u32,
    fixed: Vec<u8>,
    vars: Vec<Vec<u8>>,
}

impl EncodedRow {
    /// Returns the fixed part of the row and its variable-width fields. Fail when a heap other
    /// than `heap` encoded the row.
    pub(super) fn parts(self, heap: &Heap) -> Result<(Vec<u8>, Vec<Vec<u8>>), Unencodable> {
        if self.heap != heap.id {
            return Err(Unencodable::Heap {
                by: self.heap,
                to: heap.id,
            });
        }
        Ok((self.fixed, self.vars))
    }
}

impl Heap {
    /// Returns `row` in the heap's row format. Refuse a row that is not of the heap's row type.
    pub fn encoded(&self, row: &[Value]) -> Result<EncodedRow, Error> {
        let (fixed, vars) = self.layout.encode(row).map_err(Error::Unencodable)?;
        Ok(self.of_parts(fixed, vars))
    }

    /// Returns `row` as [`Heap::encoded`] does. Refuse a row past a limit, as
    /// [`super::RowLimits::check`] judges it in the heap's row format.
    pub fn admit(&self, row: &[Value]) -> Result<EncodedRow, Oversize> {
        let (fixed, vars) = within(
            &self.layout,
            self.arrangement,
            self.page_size,
            self.value_limit,
            row,
        )?;
        Ok(self.of_parts(fixed, vars))
    }

    /// Refuse with `TooLarge` a row past a limit, as [`Heap::admit`] does, `len` the length past
    /// the limit.
    pub fn check_row(&self, row: &[Value]) -> Result<(), Error> {
        Ok(self.admit(row).map(drop)?)
    }

    fn of_parts(&self, fixed: Vec<u8>, vars: Vec<Vec<u8>>) -> EncodedRow {
        EncodedRow {
            heap: self.id,
            fixed,
            vars,
        }
    }
}

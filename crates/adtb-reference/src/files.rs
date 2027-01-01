//! The records a file scan reads, which the interpreter's caller hands it.

use std::collections::BTreeMap;

use adtb_lang::kernel::FileFormat;
use adtb_lang::schema::Committed;
use adtb_lang::types::Ty;

use crate::eval::{Abort, R};
use crate::stmt::Rejection;
use crate::value::Value;

/// One record of a file: the file, its number from 1 among that file's records, its text as the
/// file holds it, and its row or why it does not convert.
#[derive(Clone, Debug)]
pub struct Record {
    pub source: String,
    pub line: i64,
    pub raw: String,
    pub row: Result<Value, String>,
}

/// The files of a file scan.
pub trait Files: std::fmt::Debug {
    /// Returns the records of the files `path` names, in `format`, read at the type `row` of
    /// `schema`, or what the scan fails with.
    fn records(
        &self,
        schema: &Committed,
        format: FileFormat,
        path: &str,
        row: &Ty,
    ) -> R<Vec<Record>>;
}

/// The records of each file by its path, whatever the format and the type asked for.
pub type Records = BTreeMap<String, Vec<Record>>;

impl Files for Records {
    fn records(&self, _: &Committed, _: FileFormat, path: &str, _: &Ty) -> R<Vec<Record>> {
        self.get(path).cloned().ok_or_else(|| {
            Abort::Reject(Rejection::Unscanned {
                source: path.to_owned(),
                line: 0,
                detail: "no such file".to_owned(),
            })
        })
    }
}

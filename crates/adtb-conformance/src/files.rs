//! The files of a directory as the reference reads them, by the reader the engine reads them
//! with: what the reader makes of a file is judged by the rows the cases state.

use std::path::PathBuf;

use adtb_file::Disk;
use adtb_lang::kernel::FileFormat;
use adtb_lang::schema::Committed;
use adtb_lang::types::Ty;
use adtb_reference::{Abort, Files, R, Record, Rejection};

/// The files a path names, a relative one against a directory.
#[derive(Debug)]
pub struct Folder(pub PathBuf);

impl Files for Folder {
    fn records(
        &self,
        schema: &Committed,
        format: FileFormat,
        path: &str,
        row: &Ty,
    ) -> R<Vec<Record>> {
        let read = adtb_file::records(schema, &Disk::new(&self.0), format, path, row);
        let read = read.map_err(|e| match e {
            adtb_file::Error::Unreadable { source, detail } => Abort::Reject(Rejection::BadInput {
                source,
                line: 0,
                detail,
            }),
            adtb_file::Error::Formless(detail) => Abort::Reject(Rejection::Invalid { detail }),
            adtb_file::Error::NotYet(what) => Abort::NotYet(what.to_string()),
        })?;
        let record = |r: adtb_file::Record<_>| Record {
            source: r.source,
            line: r.line,
            raw: r.raw,
            row: r.row,
        };
        Ok(read.into_iter().map(record).collect())
    }
}

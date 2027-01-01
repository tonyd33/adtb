//! The files of a directory as the reference reads them, by the reader the engine reads them
//! with: what the reader makes of a file is judged by the rows the cases state.

use std::path::{Path, PathBuf};

use adtb_file::{Disk, Flat, Host};
use adtb_lang::kernel::FileFormat;
use adtb_lang::schema::Committed;
use adtb_lang::types::Ty;
use adtb_reference::{Abort, Files, R, Record, Rejection};
use adtb_sim::SimRuntime;
use adtb_sys::os::{Backend, OsRuntime};
use adtb_sys::runtime::{Completion, Io as _, Op, Runtime as _, Threads as _};

/// The files a path names, a relative one against a directory.
#[derive(Debug)]
pub struct Folder(pub PathBuf);

/// The files of the host, read in memory without bound.
struct Reader(OsRuntime);

struct Failed(adtb_file::Error);

impl From<adtb_file::Error> for Failed {
    fn from(e: adtb_file::Error) -> Failed {
        Failed(e)
    }
}

impl Host for Reader {
    type Error = Failed;

    fn run(&mut self, op: Op) -> Result<Completion, Failed> {
        let mut io = self.0.io();
        io.submit(op);
        loop {
            match io.poll() {
                Some(done) => return Ok(done),
                None => self.0.park(),
            }
        }
    }

    fn take(&mut self, _: usize) -> Result<(), Failed> {
        Ok(())
    }

    fn give(&mut self, _: usize) {}
}

impl Files for Folder {
    fn records(
        &self,
        schema: &Committed,
        format: FileFormat,
        path: &str,
        row: &Ty,
    ) -> R<Vec<Record>> {
        let flat = Flat::of(schema, format, row);
        let flat = flat.map_err(|detail| Abort::Reject(Rejection::Invalid { detail }))?;
        let mut host = Reader(OsRuntime::new(&self.0, Backend::Pool { threads: 1 }));
        let disk = Disk::confined(&self.0, Vec::new(), Vec::new());
        let mut records = Vec::new();
        let mut each = |r: adtb_file::Record<'_, _>| {
            records.push(Record {
                source: r.source.to_owned(),
                line: r.line,
                raw: r.raw.into_owned(),
                row: r.row,
            });
            Ok(())
        };
        let read = adtb_file::scan(&mut host, &disk, false, &flat, path, &mut each);
        match read.and_then(|(_, read)| read) {
            Ok(()) => Ok(records),
            Err(Failed(adtb_file::Error::Unreadable { source, detail })) => {
                Err(Abort::Reject(Rejection::Unscanned {
                    source,
                    line: 0,
                    detail,
                }))
            }
            Err(Failed(adtb_file::Error::NotYet(what))) => Err(Abort::NotYet(what.to_owned())),
            Err(Failed(e)) => panic!("an unconfined read of files at rest fails as {e:?}"),
        }
    }
}

/// Copy the files a case in `dir` may read, all but the cases themselves, to the device of `rt`.
pub(crate) fn take_in(rt: &SimRuntime, dir: &Path) {
    rt.take_in(dir, &|path| path.extension().is_none_or(|e| e != "test"));
}

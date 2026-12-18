//! Open a test's database, creating it unless the options say otherwise.

use crate::runtime::Runtime;
use crate::{CreateOptions, Database, Log, OpenError, OpenOptions};

/// The data file a test's database lives in unless the test names another.
pub const FILE: &str = "app.adt";

/// Returns the options that open the database with `workers` workers and a pool of 8 MiB,
/// creating it if it does not exist.
pub fn options(workers: usize) -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        pool_bytes: Some(8 << 20),
        workers: Some(workers),
        ..OpenOptions::default()
    }
}

/// Open the database in `file` with the schema `log` and `options`.
pub fn open<R: Runtime>(
    rt: &R,
    file: &str,
    log: &Log,
    options: &OpenOptions,
) -> Result<Database<R>, OpenError> {
    Database::open_in(rt.clone(), file, log, options)
}

/// Open the database as [`open`] does. Panics, naming `file`, when it fails.
pub fn opened<R: Runtime>(rt: &R, file: &str, log: &Log, options: &OpenOptions) -> Database<R> {
    open(rt, file, log, options).unwrap_or_else(|e| panic!("{file} opens: {e:?}"))
}

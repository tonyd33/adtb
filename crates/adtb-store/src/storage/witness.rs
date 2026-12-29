//! The witnesses of a log directory: empty files naming what was taken of the history its log
//! records, the backups. A file put back from a copy lacks each made
//! since the copy.

use crate::runtime::Runtime;

use super::backup::{Manifest, manifest_hash};
use super::create::parent;
use super::fs::{Fs, Io, failed};
use super::pager::Pager;

const BACKUP: &str = "backup-";

/// Returns the witness in `log_dir` of the backup `m` describes.
pub(super) fn of_backup(log_dir: &str, m: &Manifest) -> String {
    let hash = manifest_hash(&m.text());
    format!("{log_dir}/{BACKUP}{:016x}-{hash}", m.end.lsn.get())
}

/// Keep the witness `path`, its name forced.
pub(super) fn keep<R: Runtime>(fs: &mut Fs<R>, path: &str) -> Io<()> {
    let (file, _) = fs.open_file(path, true).map_err(failed(path))?;
    fs.close(&file)?;
    fs.sync_dir(parent(path))
}

impl<R: Runtime> Pager<R> {
    pub(super) fn log_dir(&self) -> String {
        self.segments().lock(self.rt()).dir().to_owned()
    }
}

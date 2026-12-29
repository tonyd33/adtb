//! The witnesses of a log directory: empty files naming what was taken of the history its log
//! records, the last archived segment and the backups. A file put back from a copy lacks each made
//! since the copy.

use crate::runtime::Runtime;

use super::backup::{Manifest, manifest_hash};
use super::create::parent;
use super::fs::{Fs, Io, failed};
use super::pager::Pager;

const BACKUP: &str = "backup-";

fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Returns the witness in `log_dir` of segment `segment` of the archive's run at `run`.
pub(super) fn of_segment(log_dir: &str, run: &str, segment: &str) -> String {
    format!("{log_dir}/{}-{segment}", name(run))
}

/// Returns the witness in `log_dir` of the backup `m` describes.
pub(super) fn of_backup(log_dir: &str, m: &Manifest) -> String {
    let hash = manifest_hash(&m.text());
    format!("{log_dir}/{BACKUP}{:016x}-{hash}", m.end.lsn.get())
}

/// Returns whether the file at `path` is the witness of a backup ending past `at`.
pub(super) fn ends_past(path: &str, at: u64) -> bool {
    let end = name(path).strip_prefix(BACKUP).and_then(|n| n.get(..16));
    end.is_some_and(|end| u64::from_str_radix(end, 16).is_ok_and(|end| end > at))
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

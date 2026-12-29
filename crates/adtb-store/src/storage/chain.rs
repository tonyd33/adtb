//! Incremental backups: a backup directory holds a base backup and a chain of links under
//! `increments/`, numbered from 1. Each link copies the pages whose LSN passed the start of the
//! link before it, every page that link copied damaged, and the log from its own checkpoint, and
//! its manifest names the manifest of the link before it by hash.

use std::collections::BTreeSet;

use crate::runtime::{IoError, Runtime};

use super::backup::{
    BackupError, BackupRun, Fs, Holders, Io, Manifest, PARTIAL, check_parts, final_name, inside,
    manifest_hash, manifest_of,
};
use super::pager::Pager;
use super::{Lsn, Pid};

const INCREMENTS: &str = "increments";

/// What an incremental backup builds on: the start of the chain's last link, the pages that link
/// holds damaged and the hash of its manifest.
pub(super) struct Base {
    since: Lsn,
    damaged: BTreeSet<Pid>,
    parent: String,
}

impl Base {
    /// Returns the hash of the manifest of the link the backup builds on.
    pub(super) fn parent(&self) -> &str {
        &self.parent
    }

    /// Returns whether a copy of page `pid` that reads `page` and is not damaged is left to the
    /// chain.
    pub(super) fn holds(&self, pid: Pid, page: &[u8]) -> bool {
        !self.damaged.contains(&pid) && super::page::lsn(page) <= self.since
    }
}

/// A backup of a chain: its directory and manifest.
pub(super) struct Link {
    dir: String,
    manifest: Manifest,
}

impl Link {
    pub(super) fn dir(&self) -> &str {
        &self.dir
    }

    pub(super) fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

/// Returns the links of the backup at `source`, the base first, and the text of the last
/// manifest, every part of each checked.
///
/// Fail with [`BackupError::Damaged`] naming `increments/N` when link N is missing while a later
/// one exists, or names another manifest than link N - 1's as the one it builds on, and naming
/// `increments/NAME` for an entry there that is neither a link number from 1 nor a partial link.
pub(super) fn checked<R: Runtime>(fs: &mut Fs<R>, source: &str) -> Io<(Vec<Link>, String)> {
    let (links, text) = links(fs, source)?;
    for link in &links {
        check_parts(fs, &link.dir, &link.manifest)?;
    }
    Ok((links, text))
}

/// Returns the manifest of the last link of the chain of backups at `source` and its text,
/// checking only the chain's manifests.
pub fn read_chain<R: Runtime>(rt: &R, source: &str) -> Result<(Manifest, String), BackupError> {
    let (mut links, text) = links(&mut Fs::new(rt.clone()), source)?;
    let last = links.pop().expect("a chain holds its base");
    Ok((last.manifest, text))
}

fn links<R: Runtime>(fs: &mut Fs<R>, source: &str) -> Io<(Vec<Link>, String)> {
    let (manifest, mut text) = manifest_of(fs, source)?;
    let dir = inside(source, INCREMENTS);
    let entries = match fs.list(&dir) {
        Ok(entries) => entries,
        Err(BackupError::Io {
            error: IoError::NotFound,
            ..
        }) => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut numbers = Vec::new();
    for name in entries.iter().filter_map(|p| p.rsplit('/').next()) {
        if name.contains(PARTIAL) {
            continue;
        }
        match name.parse::<u64>() {
            Ok(n) if n > 0 && n.to_string() == name => numbers.push(n),
            _ => {
                let part = inside(INCREMENTS, name);
                return Err(BackupError::Damaged { part });
            }
        }
    }
    numbers.sort_unstable();
    let mut links = vec![Link {
        dir: source.to_owned(),
        manifest,
    }];
    let last = numbers.last().copied().unwrap_or(0);
    for n in 1..=last {
        let name = inside(INCREMENTS, &n.to_string());
        let broken = || BackupError::Damaged { part: name.clone() };
        let at = inside(source, &name);
        let (manifest, next) = match manifest_of(fs, &at) {
            Ok(read) => read,
            Err(BackupError::Absent(_)) => return Err(broken()),
            Err(e) => return Err(e),
        };
        let before = &links[links.len() - 1].manifest;
        let chained = manifest.parent.as_deref() == Some(&*manifest_hash(&text))
            && manifest.header.file_id == before.header.file_id
            && manifest.start.lsn >= before.start.lsn;
        if !chained {
            return Err(broken());
        }
        text = next;
        links.push(Link { dir: at, manifest });
    }
    Ok((links, text))
}

impl<R: Runtime> Pager<R> {
    /// Add a link to the chain of backups at `run.target`, as [`Pager::backup`] copies a backup,
    /// copying only the pages whose LSN passed the start of the chain's last link and those that
    /// link holds damaged.
    ///
    /// Fail with [`BackupError::Absent`] when the target holds no backup, and with
    /// [`BackupError::OtherHistory`] when its last link is of another file or its end is not on
    /// this file's history, with [`BackupError::Forgotten`] when this file no longer tells, and with [`BackupError::Occupied`] when another run added the same link first.
    pub fn backup_incremental(
        &self,
        run: &mut BackupRun<'_>,
        holders: Holders,
    ) -> Result<Manifest, BackupError> {
        self.backup_incremental_in(None, run, holders)
    }

    /// Add a link as [`Pager::backup_incremental`] does, `run.target` resolved from the directory
    /// `root` held open when given, no path leaving it and no symbolic link followed.
    pub fn backup_incremental_in(
        &self,
        root: Option<&str>,
        run: &mut BackupRun<'_>,
        holders: Holders,
    ) -> Result<Manifest, BackupError> {
        let mut fs = Fs::under(self.rt().clone(), root)?;
        let target = final_name(run.target).to_owned();
        let (links, text) = links(&mut fs, &target)?;
        let last = &links[links.len() - 1].manifest;
        let taken = || BackupError::Occupied(target.clone());
        if last.header.file_id != self.file_id() {
            return Err(BackupError::OtherHistory(target));
        }
        match self.life_reached(last.header.opened.life, last.end.lsn) {
            Some(true) => {}
            Some(false) => return Err(BackupError::OtherHistory(target)),
            None => return Err(BackupError::Forgotten(target)),
        }
        let base = Base {
            since: last.start.lsn,
            damaged: last.damaged.iter().copied().collect(),
            parent: manifest_hash(&text),
        };
        let dir = inside(&target, INCREMENTS);
        fs.make_dirs(&dir, taken)?;
        let to = inside(&dir, &links.len().to_string());
        self.publish_backup(&mut fs, run, holders, &to, Some(&base), taken)
    }
}

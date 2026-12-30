//! A continuous archive of the log: each complete segment copied to a destination directory, named
//! by its first LSN and the blake3 hash of its bytes. The archive of an epoch is made of runs, each
//! a directory holding a range of the log in order and gapless. The tail past the last complete
//! segment is never archived, so a restore from the archive reaches at most the end of the last
//! complete segment.
//!
//! A pass never takes the segments lock: a complete segment is never written again.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use adtb_sys::lock::Lock;

use crate::daemon::{Daemon, Role, Running};
use crate::ranks;
use crate::runtime::{Done, IoError, Op, Runtime};

use super::backup::{BackupError, Fs, IO_CHUNK, Io, Opened, PARTIAL, inside, io_error};
use super::block::ends_life;
use super::create::parent;
use super::digest::hex;
use super::driver::Failed;
use super::error::io_text;
use super::log::{parse_segment, segment_name};
use super::pager::Pager;
use super::{Life, Lsn, Position};

const EVERY: Duration = Duration::from_secs(1);

/// What the archive holds, as the last pass found it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The end of the run of published segments this file's log goes on with; `None` until a pass
    /// has found or begun one.
    pub through: Option<Lsn>,
    /// Why the last pass stopped, `None` when it finished.
    pub failure: Option<BackupError>,
    /// Where that run starts, when it lacks the start of the epoch's log and no backup of this
    /// file ends past there.
    pub gap: Option<Position>,
}

#[derive(Debug)]
/// The archive of a pager's log.
pub struct Archiver<R: Runtime> {
    pager: Pager<R>,
    /// The directory that must exist for the archive to be written.
    dest: String,
    /// The directory of the first run of this file's id and epoch.
    dir: String,
    /// The base of the segment holding the start of the epoch's log, 0 when that is not known.
    first: u64,
    segment: u64,
    block: usize,
    /// Held across a whole pass, with the directory of the run the last pass went on with.
    pass: Lock<Option<String>>,
    status: Lock<Status>,
    daemon: Arc<Daemon<R>>,
}

impl<R: Runtime> Archiver<R> {
    /// Returns an archiver of `pager`'s log into `dest`, when given, and bound what `pager`'s
    /// recycle removes by what it has archived.
    pub fn bounding(pager: &Pager<R>, dest: Option<String>) -> Option<Arc<Archiver<R>>> {
        let archiver = Arc::new(Archiver::new(pager.clone(), &dest?));
        let weak = Arc::downgrade(&archiver);
        pager.set_archive(Arc::new(move || {
            weak.upgrade().and_then(|a| a.archived_through())
        }));
        Some(archiver)
    }

    /// Returns an archiver of `pager`'s log into `dest`.
    pub fn new(pager: Pager<R>, dest: &str) -> Archiver<R> {
        let start = pager.epoch_start().get();
        pager.read_header(|h| Archiver {
            segment: h.segment_size,
            block: h.log_block as usize,
            dest: dest.to_owned(),
            dir: epoch_dir(dest, &h.file_id, h.opened.epoch),
            first: start - start % h.segment_size,
            pass: Lock::ranked(ranks::ARCHIVE_PASS, None),
            status: Lock::new(Status::default()),
            daemon: Daemon::new(pager.rt().clone(), Role::Archive),
            pager: pager.clone(),
        })
    }

    /// Returns the directory the archive is written into.
    pub fn dest(&self) -> &str {
        &self.dest
    }

    pub fn status(&self) -> Status {
        self.status.lock(self.pager.rt()).clone()
    }

    /// Returns the LSN below which every segment this file keeps is published at the destination.
    /// A recycler keeps every segment while it is `None` or below the segment's end.
    pub fn archived_through(&self) -> Option<Lsn> {
        self.status().through
    }

    /// Start a thread that runs a pass every second until [`stop`](Self::stop).
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        self.daemon.start(move |run| me.run(run));
    }

    /// Stop the thread and wait for it to end.
    pub fn stop(&self) {
        self.daemon.stop();
    }

    fn run(&self, run: &mut Running<R>) {
        while !run.stopped() && self.pager.stop().stopped().is_none() {
            self.archive();
            let next = run.now() + EVERY;
            run.nap(next);
        }
    }

    /// Run a pass and record its outcome in the status.
    pub fn archive(&self) {
        let failure = self.pass(&self.pager.log_dir()).err();
        self.status.lock(self.pager.rt()).failure = failure;
    }

    /// Publish every complete segment of the log not yet at the destination, in order, going on
    /// with the run of the pass before or the last, when its last segment is of this file's history
    /// and the log keeps the next, or else beginning one at the oldest segment kept.
    ///
    /// Postconditions:
    /// - A segment is published only after the one before it, unless it is the run's first.
    /// - A published name is never replaced.
    /// - `through` moves only past a segment whose name a forced directory holds.
    /// - The archive says of this epoch no more that the file went on without it.
    fn pass(&self, log_dir: &str) -> Io<()> {
        let rt = self.pager.rt();
        let mut going = self.pass.lock(rt);
        let mut fs = Fs::new(rt.clone());
        self.make_dir(&mut fs, parent(&self.dir))?;
        let (runs, left) = runs(&mut fs, &self.dir)?;
        if left {
            fs.discard(&left_dir(&self.dir))?;
        }
        let new = match runs.last().and_then(|last| run_number(&self.dir, last)) {
            Some(last) => format!("{}.{}", self.dir, last + 1),
            None => self.dir.clone(),
        };
        let same = runs.iter().filter(|dir| going.as_ref() == Some(*dir));
        for dir in same.chain(runs.last()).chain([&new]) {
            let Some((first, mut next)) = self.reached(&mut fs, log_dir, dir)? else {
                continue;
            };
            *going = Some(dir.clone());
            let through = |at| self.status.lock(rt).through = Some(Lsn::from_raw(at));
            through(next);
            while next + self.segment <= self.pager.durable().get() {
                let name = segment_name(next);
                self.put(&mut fs, dir, &name, &inside(log_dir, &name))?;
                next += self.segment;
                through(next);
            }
            let backed_up = self.pager.read_header(|h| h.backed_up);
            let whole = first <= self.first && !self.pager.compacted() || backed_up.get() > first;
            let first = self.pager.position(Lsn::from_raw(first));
            self.status.lock(rt).gap = (!whole).then_some(first);
            break;
        }
        Ok(())
    }

    /// Say in the archive that the file goes on past this epoch without this archiver, as one a
    /// compaction replaces does, so that no restore takes the end of its last run for the latest
    /// state. The next pass over this epoch takes it back.
    ///
    /// Precondition: no pass runs after.
    pub fn leave(&self) -> Io<()> {
        let mut fs = Fs::new(self.pager.rt().clone());
        self.make_dir(&mut fs, parent(&self.dir))?;
        self.make_dir(&mut fs, &left_dir(&self.dir))
    }

    fn make_dir(&self, fs: &mut Fs<R>, dir: &str) -> Io<()> {
        let made = fs.attempt(Op::CreateDir {
            dir: dir.to_owned(),
        });
        match made.map_err(Failed::cause) {
            Ok(Done::Created) => fs.sync_dir(parent(dir)),
            Ok(_) => Ok(()),
            Err(IoError::NotFound) => Err(io_error(&self.dest)(IoError::NotFound)),
            Err(e) => Err(io_error(dir)(e)),
        }
    }

    /// Make the run at `dir` when absent and remove private leftovers. Returns the bases of its
    /// first segment and of the next, both the oldest kept while it is empty, or `None` when the
    /// log at `log_dir` does not go on from it.
    fn reached(&self, fs: &mut Fs<R>, log_dir: &str, dir: &str) -> Io<Option<(u64, u64)>> {
        self.make_dir(fs, dir)?;
        for path in fs.list(dir)?.iter().filter(|p| p.contains(PARTIAL)) {
            fs.remove(path)?;
        }
        fs.sync_dir(dir)?;
        let published = published(fs, dir)?;
        let log = fs.list(log_dir)?;
        let kept = log.iter().filter_map(|p| parse_segment(p)).min();
        let oldest = kept.unwrap_or(0).max(self.first);
        let Some((last, hash)) = published.last_key_value() else {
            return Ok(Some((oldest, oldest)));
        };
        let next = last + self.segment;
        let first = *published.keys().next().unwrap_or(last);
        let path = inside(dir, &format!("{}-{hash}", segment_name(*last)));
        let durable = self.pager.durable();
        let Some(past) = durable.get().checked_sub(next) else {
            return Ok(None);
        };
        let end = durable.minus(past);
        let life = life_before(fs, &path, *last, end, self.block)?;
        let ours = match life.map(|life| self.pager.held(life, end)) {
            Some(Some(ours)) => ours,
            Some(None) if log.iter().any(|p| parse_segment(p) == Some(*last)) => {
                let path = inside(log_dir, &segment_name(*last));
                life == life_before(fs, &path, *last, end, self.block)?
            }
            _ => false,
        };
        Ok((ours && oldest <= next).then_some((first, next)))
    }

    /// Copy the segment at `path` aside in `dir` and force it, then rename it to `stem-HASH` and
    /// force the directory.
    fn put(&self, fs: &mut Fs<R>, dir: &str, stem: &str, path: &str) -> Io<()> {
        let (aside, file) = fs.aside_file(&inside(dir, stem))?;
        let hash = fs.closing(&file, |fs| {
            let hash = copy_segment(fs, path, self.segment, &file)?;
            fs.sync(&file)?;
            Ok(hash)
        });
        if hash.is_err() {
            fs.remove(&aside).ok();
        }
        let name = format!("{stem}-{}", hex(hash?.as_bytes()));
        fs.publish(&aside, &inside(dir, &name), || {
            BackupError::Occupied(stem.to_owned())
        })
    }
}

/// Returns the life of the block of `block` bytes that ends at `end` in the archived segment at
/// `path`, which starts at `base`, and that end, `None` when that block does not verify.
pub(super) fn life_before<R: Runtime>(
    fs: &mut Fs<R>,
    path: &str,
    base: u64,
    end: Lsn,
    block: usize,
) -> Io<Option<Life>> {
    let (file, len) = fs.open(path, false)?;
    fs.closing(&file, |fs| {
        let past = end.get() - base;
        if past > len {
            return Ok(None);
        }
        let bytes = fs.read(&file, past - block as u64, block)?;
        Ok(ends_life(&bytes, end))
    })
}

/// Returns the published segments of the run at `dir` by base with their hashes. Two names of one
/// base fail as damaged.
pub(super) fn published<R: Runtime>(fs: &mut Fs<R>, dir: &str) -> Io<BTreeMap<u64, String>> {
    let mut segments = BTreeMap::new();
    for path in fs.list(dir)? {
        let name = path.rsplit_once('/').map_or(path.as_str(), |(_, n)| n);
        let Some((stem, hash)) = name.split_once('-').filter(|_| !name.contains(PARTIAL)) else {
            continue;
        };
        if let Some(base) = parse_segment(stem)
            && segments.insert(base, hash.to_owned()).is_some()
        {
            let part = inside(dir, stem);
            return Err(BackupError::Damaged { part });
        }
    }
    Ok(segments)
}

/// Copy the segment at `path` whole to `to`. Returns its hash. Fail as damaged when it is not
/// `segment` bytes long.
fn copy_segment<R: Runtime>(
    fs: &mut Fs<R>,
    path: &str,
    segment: u64,
    to: &Opened,
) -> Io<blake3::Hash> {
    let (source, len) = fs.open(path, false)?;
    fs.closing(&source, |fs| {
        if len != segment {
            return Err(BackupError::Damaged {
                part: path.to_owned(),
            });
        }
        let mut hash = blake3::Hasher::new();
        let mut at = 0;
        while at < len {
            let n = IO_CHUNK.min(len - at);
            let bytes = fs.read(&source, at, n as usize)?;
            hash.update(&bytes);
            fs.write(to, at, &bytes)?;
            at += n;
        }
        Ok(hash.finalize())
    })
}

impl Status {
    /// Returns why the last pass stopped, as text naming the file it failed on, or else what a
    /// restore through the archive needs while it lacks part of the log.
    pub fn failure_text(&self) -> Option<String> {
        let Some(failure) = self.failure.as_ref() else {
            let from = self.gap?;
            return Some(format!(
                "the log before {from} is not in the archive's last run: a restore through it \
                 needs a new backup, one that ends past there"
            ));
        };
        Some(match failure {
            BackupError::Io { what, error } => format!("`{what}`: {}", io_text(*error)),
            BackupError::Damaged { part } => format!("`{part}` is damaged or differs from the log"),
            BackupError::Occupied(name) => format!("`{name}` is taken"),
            BackupError::Exists(name) => format!("`{name}` exists"),
            BackupError::OtherHistory(name) | BackupError::Forgotten(name) => {
                format!("`{name}` is of another history")
            }
            BackupError::Absent(name) => format!("`{name}` is absent"),
            BackupError::Stopped => "the pass was stopped".to_owned(),
            BackupError::Quarantined => "the database is quarantined".to_owned(),
            BackupError::Unreadable(e) => format!("page {} cannot be read", e.pid.get()),
            BackupError::UnknownFormat(n) => format!("format {n} is not one this engine reads"),
            BackupError::FileFormat(e) => format!("{e}"),
            BackupError::OtherKind(kind) => format!("a {kind} is not an archive"),
            BackupError::KeyMismatch { .. } => "the key does not match".to_owned(),
            BackupError::OtherLife(_)
            | BackupError::Unreachable { .. }
            | BackupError::Uncovered { .. }
            | BackupError::Forked { .. }
            | BackupError::Superseded { .. } => "the point is not in the archive".to_owned(),
        })
    }
}

/// Returns the number of the run at `dir`, `first` the directory of the epoch's first, 0.
fn run_number(first: &str, dir: &str) -> Option<u64> {
    match dir.strip_prefix(first)? {
        "" => Some(0),
        rest => rest.strip_prefix('.')?.parse().ok(),
    }
}

/// Returns the name that says the file of the epoch whose first run is at `first` went on past it.
fn left_dir(first: &str) -> String {
    format!("{first}.left")
}

/// Returns the directory of each run of the epoch whose first run is at `first`, in order, and
/// whether the file went on past the epoch, as [`Archiver::leave`] says it.
pub(super) fn runs<R: Runtime>(fs: &mut Fs<R>, first: &str) -> Io<(Vec<String>, bool)> {
    let mut runs = fs.list(parent(first))?;
    let left = runs.contains(&left_dir(first));
    runs.retain(|dir| run_number(first, dir).is_some());
    runs.sort_unstable_by_key(|dir| run_number(first, dir));
    Ok((runs, left))
}

/// Returns the directory of the first run of the archive at `dest` of the log of file `file_id`
/// in `epoch`.
pub(super) fn epoch_dir(dest: &str, file_id: &[u8; 16], epoch: u64) -> String {
    inside(&inside(dest, &hex(file_id)), &format!("{epoch:016x}"))
}

/// Recycle `pager`'s log after a pass of `archiver`, unless the open withholds its writes, and
/// let the log of this open be recycled from then on.
///
/// Preconditions: every reader of the log the open found has run.
pub fn recycle_at_open<R: Runtime>(pager: &Pager<R>, archiver: Option<&Archiver<R>>) {
    if pager.withholds() {
        return;
    }
    if let Some(a) = archiver {
        a.archive();
    }
    pager.recycle_log();
    pager.release_session_log();
}

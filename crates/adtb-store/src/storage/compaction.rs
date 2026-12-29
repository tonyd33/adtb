//! Online compaction's files: the note a file header holds while a compaction runs or after it
//! switched, the switch of the new file onto the database's names, and the open that settles a
//! compaction a crash interrupted.

use crate::runtime::{FileId, IoError, Op, Runtime};

use super::backup::{BackupError, Fs, Io, io_error};
use super::create::{creating, parent};
use super::driver::{Driver, Failed};
use super::error::{Damage, OpenError};
use super::header::{self, FileHeader, HISTORY_CAPACITY, REGION};
use super::log::parse_segment;
use super::pager::{Options, PageError, Pager};
use super::{Lsn, Pid};

const INTO: u8 = 1;
const REPLACED: u8 = 2;

/// What a file header names of a compaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compaction {
    /// The file is being compacted into `target`, built first at `aside`. `id` is the new file's
    /// id once its build is whole, all zeros before.
    Into {
        target: String,
        aside: String,
        id: [u8; 16],
    },
    /// The file replaced a compacted one, whose log directory was set aside at `log`.
    Replaced { log: String },
}

impl Compaction {
    fn encode(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let text = |s: &str, out: &mut Vec<u8>| {
            out.extend_from_slice(&u16::try_from(s.len()).ok()?.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
            Some(())
        };
        match self {
            Compaction::Into { target, aside, id } => {
                out.push(INTO);
                out.extend_from_slice(id);
                text(target, &mut out)?;
                text(aside, &mut out)?;
            }
            Compaction::Replaced { log } => {
                out.push(REPLACED);
                text(log, &mut out)?;
            }
        }
        Some(out)
    }

    fn decode(bytes: &[u8]) -> Option<Compaction> {
        fn text(rest: &mut &[u8]) -> Option<String> {
            let (len, tail) = rest.split_first_chunk::<2>()?;
            let len = usize::from(u16::from_le_bytes(*len));
            let s = std::str::from_utf8(tail.get(..len)?).ok()?.to_owned();
            *rest = &tail[len..];
            Some(s)
        }
        let (&kind, mut rest) = bytes.split_first()?;
        let read = match kind {
            INTO => {
                let (id, tail) = rest.split_first_chunk::<16>()?;
                rest = tail;
                let target = text(&mut rest)?;
                let aside = text(&mut rest)?;
                Compaction::Into {
                    target,
                    aside,
                    id: *id,
                }
            }
            REPLACED => Compaction::Replaced {
                log: text(&mut rest)?,
            },
            _ => return None,
        };
        rest.is_empty().then_some(read)
    }
}

/// Returns the name a switch gives the old file's log directory `log_dir` while it runs.
pub fn retired_log(log_dir: &str) -> String {
    format!("{log_dir}.retired")
}

impl<R: Runtime> Pager<R> {
    /// Name `compaction` in the file header, or nothing, and force a header copy saying so.
    /// Returns false, writing nothing, when the note does not fit the header's page.
    pub fn name_compaction(&self, compaction: Option<&Compaction>) -> bool {
        let note = match compaction.map(Compaction::encode) {
            None => None,
            Some(Some(note)) if REGION + note.len() <= self.page_size() => Some(note),
            Some(_) => return false,
        };
        self.flush_log();
        self.header().set_note(self.rt(), note);
        self.write_header(None);
        true
    }

    /// Returns the page of a header copy that fails verification in the file, the first when both
    /// do, or of the one this open found damaged.
    pub(super) fn damaged_header(&self) -> Result<Option<Pid>, PageError> {
        // The hold of the header keeps a copy from being written meanwhile.
        let copy = match self.read_header(|_| self.io(|d| read_header(d, self.data())))? {
            Header::Chosen(copy, .., false) => Some(1 - copy),
            Header::Chosen(..) => self.repaired_header(),
            Header::Unverified(_) => Some(0),
        };
        let next = Pid::NONE.next();
        Ok(copy.map(|copy| if copy == 0 { Pid::NONE } else { next }))
    }

    /// Returns the id of the file.
    pub fn file_id(&self) -> [u8; 16] {
        self.read_header(|h| h.file_id)
    }

    /// Returns the history of this file through its durable end: each ended epoch, oldest first,
    /// then the current one ended there.
    pub fn history_through(&self) -> Vec<(u64, Lsn)> {
        let (epoch, mut history) = self.read_header(|h| (h.epoch, h.history.clone()));
        history.push((epoch, self.durable()));
        history
    }

    /// Make `history`, the latest last, the ended epochs of this file's history, forgetting the
    /// oldest past the header's room, and force a header copy saying so.
    ///
    /// Precondition: each epoch of `history` is below this file's own.
    pub fn continue_history(&self, mut history: Vec<(u64, Lsn)>) {
        let excess = history.len().saturating_sub(HISTORY_CAPACITY);
        history.drain(..excess);
        self.flush_log();
        self.header().set_history(self.rt(), history);
        self.write_header(None);
    }
}

/// Returns whether the directory that would hold `path` exists, as the working directory does
/// for a bare name.
pub fn parent_exists<R: Runtime>(rt: &R, path: &str) -> Io<bool> {
    match parent(path) {
        "" => Ok(true),
        dir => is_dir(&mut Fs::new(rt.clone()), dir),
    }
}

/// A header copy that verifies, with the compaction it names.
type Verified = (FileHeader, Option<Compaction>);

/// What the header copies of a file hold.
pub(super) enum Header {
    /// The copy to use, its index, the compaction it names and whether the other copy verifies.
    Chosen(u64, Box<FileHeader>, Option<Compaction>, bool),
    /// No copy verifies; the layout of a whole copy this engine does not read, if any.
    Unverified(Option<u32>),
}

/// Returns what the header copies of `data` hold: the valid copy with the higher sequence number.
///
/// Fail with the header page unreadable when the device failed a read of copy 0, of copy 1 at the
/// page size copy 0 names, or, while copy 0 does not verify, of any place copy 1 may start.
pub(super) fn read_header<R: Runtime>(
    drv: &mut Driver<R>,
    data: FileId,
) -> Result<Header, PageError> {
    let (first, mut layout) = read_copy(drv, data, 0, 0)?;
    let page = first.as_ref().map(|(h, _)| u64::from(h.page_size));
    let mut second: Option<Verified> = None;
    for at in header::second_copy_offsets() {
        let (found, other) = match read_copy(drv, data, 1, at) {
            Ok(read) => read,
            Err(e) if page.is_none_or(|p| p == at) => return Err(e),
            Err(_) => continue,
        };
        layout = layout.or(other);
        if let Some(h) = found.filter(|(h, _)| u64::from(h.page_size) == at)
            && second.as_ref().is_none_or(|s| h.0.seq > s.0.seq)
        {
            second = Some(h);
        }
    }
    let both = first.is_some() && second.is_some();
    Ok(match choose(first, second) {
        Some((copy, (header, noted))) => Header::Chosen(copy, Box::new(header), noted, both),
        None => Header::Unverified(layout),
    })
}

/// Returns header copy `copy` of `data`, read at byte `at`, with the compaction it names, and the
/// layout of the copy when it is whole in one this engine does not read. A copy whose note fails
/// its checksum or does not decode fails verification.
fn read_copy<R: Runtime>(
    drv: &mut Driver<R>,
    data: FileId,
    copy: u64,
    at: u64,
) -> Result<(Option<Verified>, Option<u32>), PageError> {
    let unread = |_| PageError {
        pid: Pid::from_raw(copy),
        damage: Damage::Unreadable,
    };
    let (region, _) = drv.read(data, at, REGION).map_err(unread)?;
    let layout = header::other_layout(copy, &region);
    let Some((header, len)) =
        FileHeader::decode(copy, &region).zip(header::note_len(copy, &region))
    else {
        return Ok((None, layout));
    };
    if len == 0 {
        return Ok((Some((header, None)), layout));
    }
    let (whole, _) = drv
        .read(data, at, (REGION + len).next_multiple_of(REGION))
        .map_err(unread)?;
    let note = header::note_of(copy, &whole).flatten();
    let noted = note.and_then(|note| Compaction::decode(&note));
    Ok((noted.map(|c| (header, Some(c))), layout))
}

/// Returns the copy to use, and its index: the valid copy with the higher sequence number.
pub(super) fn choose<T>(
    first: Option<(FileHeader, T)>,
    second: Option<(FileHeader, T)>,
) -> Option<(u64, (FileHeader, T))> {
    match (first, second) {
        (Some(a), Some(b)) if b.0.seq > a.0.seq => Some((1, b)),
        (Some(a), _) => Some((0, a)),
        (None, Some(b)) => Some((1, b)),
        (None, None) => None,
    }
}

/// Move the closed compacted database at `new`, with its log directory, onto the closed
/// database `old` names and its log directory. The rename of the file is the switch; the old
/// log directory is set aside under [`retired_log`] until then and removed after. Returns the
/// failure of a step after the switch, which an open of `old` finishes.
///
/// Fail when a step before the switch fails.
///
/// Preconditions: the header of `old` names the compaction into `new`, and the header of `new`
/// names [`Compaction::Replaced`] with the retired log directory.
///
/// Postconditions: on a failure, an open of `old` settles the compaction and opens the old file.
pub fn switch_compacted<R: Runtime>(rt: &R, old: &Options, new: &str) -> Io<Option<BackupError>> {
    let mut fs = Fs::new(rt.clone());
    let (log, new_log) = (old.log_dir(), Options::new(new).log_dir());
    let retired = retired_log(&log);
    let taken = |path: &str| {
        let path = path.to_owned();
        move || BackupError::Exists(path)
    };
    fs.sync_dir(parent(&log))?;
    fs.rename(&log, &retired, taken(&retired))?;
    fs.sync_dir(parent(&log))?;
    fs.rename(&new_log, &log, taken(&log))?;
    fs.sync_dir(parent(&new_log))?;
    fs.sync_dir(parent(&log))?;
    let op = Op::Rename {
        from: new.to_owned(),
        to: old.name.clone(),
        replace: true,
    };
    fs.attempt(op)
        .map_err(Failed::cause)
        .map_err(io_error(&old.name))?;
    let after = fs
        .sync_dir(parent(new))
        .and_then(|()| fs.sync_dir(parent(&old.name)))
        .and_then(|()| discard_log(&mut fs, &retired));
    Ok(after.err())
}

/// Settle the compaction the header of the file `options` names names, before recovery reads
/// its log: after a switch, remove the old log directory; before one, give the old file its log
/// directory back and remove what the build of the new file left.
pub fn settle<R: Runtime>(
    rt: &R,
    options: &Options,
    compaction: &Compaction,
) -> Result<(), OpenError> {
    let mut fs = Fs::new(rt.clone());
    let settled = match compaction {
        Compaction::Replaced { log } => discard_log(&mut fs, log),
        Compaction::Into { target, aside, id } => roll_back(&mut fs, options, target)
            .and_then(|()| remove_partial(&mut fs, target, aside, id)),
    };
    settled.map_err(|e| OpenError::Settle(Box::new(e)))
}

/// Give the old file its log directory back from where an interrupted switch left it.
fn roll_back<R: Runtime>(fs: &mut Fs<R>, options: &Options, target: &str) -> Io<()> {
    let (log, target_log) = (options.log_dir(), Options::new(target).log_dir());
    let retired = retired_log(&log);
    if !is_dir(fs, &retired)? {
        return Ok(());
    }
    let taken = || BackupError::Exists(target_log.clone());
    if !is_dir(fs, &target_log)? && is_dir(fs, &log)? {
        fs.rename(&log, &target_log, taken)?;
        fs.sync_dir(parent(&target_log))?;
    }
    fs.rename(&retired, &log, || BackupError::Exists(log.clone()))?;
    fs.sync_dir(parent(&log))
}

/// Remove the build of a compaction into `target` at `aside`, and the file at `target` with its
/// log directory when its id is `id`, or when it is absent once the build was whole.
fn remove_partial<R: Runtime>(fs: &mut Fs<R>, target: &str, aside: &str, id: &[u8; 16]) -> Io<()> {
    let aside_log = Options::new(aside).log_dir();
    for path in [aside, aside_log.as_str(), creating(aside).as_str()] {
        fs.discard(path)?;
    }
    if *id == [0; 16] {
        return Ok(());
    }
    let target_log = Options::new(target).log_dir();
    match file_id_of(fs, target)? {
        Some(found) if found == *id => {
            fs.discard(&target_log)?;
            fs.discard(target)
        }
        Some(_) => Ok(()),
        None => fs.discard(&target_log),
    }
}

/// Remove log directory `log` when it holds only segments and witnesses.
fn discard_log<R: Runtime>(fs: &mut Fs<R>, log: &str) -> Io<()> {
    let entries = fs.list(log)?;
    let own = |e: &&String| parse_segment(e).is_some() || e[log.len()..].contains('-');
    if !entries.iter().all(|e| own(&e)) {
        return Ok(());
    }
    if entries.is_empty() && !is_dir(fs, log)? {
        return Ok(());
    }
    fs.discard(log)
}

fn is_dir<R: Runtime>(fs: &mut Fs<R>, path: &str) -> Io<bool> {
    let op = Op::List {
        dir: path.to_owned(),
    };
    match fs.attempt(op).map_err(Failed::cause) {
        Ok(_) => Ok(true),
        Err(IoError::NotFound | IoError::NotADirectory) => Ok(false),
        Err(e) => Err(io_error(path)(e)),
    }
}

/// Returns the id the header of the file at `path` of runtime `rt` names, `None` when no file
/// is there or no header copy of it verifies.
pub fn file_id_at<R: Runtime>(rt: &R, path: &str) -> Io<Option<[u8; 16]>> {
    file_id_of(&mut Fs::new(rt.clone()), path)
}

/// Returns the id the header of the file at `path` names, `None` when no file is there or no
/// header copy of it verifies.
fn file_id_of<R: Runtime>(fs: &mut Fs<R>, path: &str) -> Io<Option<[u8; 16]>> {
    let (file, _) = match fs.open_file(path, false).map_err(Failed::cause) {
        Ok(opened) => opened,
        Err(IoError::NotFound) => return Ok(None),
        Err(e) => return Err(io_error(path)(e)),
    };
    let read = fs.header_closing(file);
    match read.map_err(|_| io_error(path)(IoError::Failed))? {
        Header::Chosen(_, h, ..) => Ok(Some(h.file_id)),
        Header::Unverified(_) => Ok(None),
    }
}

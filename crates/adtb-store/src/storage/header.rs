use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use adtb_sys::lock::Lock;

use crate::runtime::{AlignedBuf, Runtime};

use super::block::{LogFinding, LogProblem};
use super::crc::{Crc32c, crc32c_skipping};
use super::error::OpenError;
use super::page::{MAX_PAGE_SIZE, MIN_PAGE_SIZE, array_at, valid_page_size};
use super::pager::Pager;
use super::record::Begun;
use super::{Life, Lsn, Pid};

/// The file format this build writes, and the only one it opens.
pub const FILE_FORMAT: u16 = 12;

/// The bytes of a header copy at the start of its page; the rest of the page is unused.
pub(super) const REGION: usize = 4096;

const MAGIC: [u8; 8] = *b"adtbfile";
const LAYOUT: u32 = 3;
const CHECKSUM: usize = 8;
const ATOMIC_PAGE_WRITES: u16 = 1;
const BITMAP_GROUPS: usize = REGION - 8;
/// Past eight zero bytes, the first four of which an older layout reads as a count of at most 127:
/// it then finds the format of the file, and refuses it as newer.
const LIFE: usize = 2056;
/// The end of the encryption parameters.
const DAMAGE_LIST: usize = 1024;
const LOG_DAMAGE: usize = DAMAGE_LIST + 8;
const LOG_DAMAGE_ENTRY: usize = 16;
const LOG_DAMAGE_ENTRIES: usize = LOG_DAMAGE + 8;
/// The length of the compaction note past the region, then its checksum.
const NOTE: usize = 2032;
/// The log findings a header holds.
pub(super) const LOG_DAMAGE_CAPACITY: usize = (NOTE - LOG_DAMAGE_ENTRIES) / LOG_DAMAGE_ENTRY;
const LOG_STALE: u64 = 1;
/// The bit of the log findings' count set when more were found than a header holds.
const LOG_DAMAGE_FULL: u64 = 1 << 63;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHeader {
    pub seq: u64,
    pub file_id: [u8; 16],
    pub page_size: u32,
    pub log_block: u32,
    pub segment_size: u64,
    pub lowest_format: u16,
    pub highest_format: u16,
    pub upgrade_state: u16,
    pub atomic_page_writes: bool,
    pub checkpoint: Lsn,
    pub catalog_root: Pid,
    /// The page holding the quarantine marks, 0 before it exists.
    pub quarantine: Pid,
    /// The beginning of the file's last life, which the log may lack: then it logged nothing.
    pub opened: Begun,
    /// The encryption scheme; 0 is a plaintext file, the only one written so far.
    pub encryption: u32,
    /// The allocation bitmap groups started by the time of the checkpoint this header names.
    pub bitmap_groups: u64,
    /// Where the last life's log starts.
    pub start: Lsn,
    /// An LSN the log was forced to. No page of the data file has an LSN at or past it.
    pub forced: Lsn,
    /// The newest page listing the file's lives, 0 before it exists.
    pub lives: Pid,
    /// The greatest end of a backup taken of the file or that made it, 0 with none.
    pub backed_up: Lsn,
    /// The page listing the damage recorded, 0 before it exists.
    pub damage_list: Pid,
    /// Stale blocks recovery found past the end of the log and the damage list does not hold yet,
    /// at most [`LOG_DAMAGE_CAPACITY`].
    pub log_damage: Vec<LogFinding>,
    /// Whether recovery found more stale blocks than [`LOG_DAMAGE_CAPACITY`], which damages the
    /// whole file.
    pub log_damage_full: bool,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let out = array_at(self.bytes, self.at);
        self.at += N;
        out
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    fn lsn(&mut self) -> Lsn {
        Lsn::from_le_bytes(self.take())
    }
    fn pid(&mut self) -> Pid {
        Pid::from_le_bytes(self.take())
    }
    fn life(&mut self) -> Life {
        Life::from_le_bytes(self.take())
    }
}

impl FileHeader {
    /// Name the pages `names`. Returns those named before.
    fn name(&mut self, names: Names) -> Names {
        Names {
            marks: std::mem::replace(&mut self.quarantine, names.marks),
            list: std::mem::replace(&mut self.damage_list, names.list),
            lives: std::mem::replace(&mut self.lives, names.lives),
        }
    }

    /// Returns header copy `copy` (0 or 1) as the first [`REGION`] bytes of its page.
    pub fn encode(&self, copy: u64) -> Vec<u8> {
        self.encode_noted(copy, None)
    }

    /// Returns header copy `copy` as [`FileHeader::encode`] does, followed by `note`, padded to
    /// a whole number of regions, when there is one.
    pub(super) fn encode_noted(&self, copy: u64, note: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::with_capacity(REGION);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&LAYOUT.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.file_id);
        out.extend_from_slice(&self.page_size.to_le_bytes());
        out.extend_from_slice(&self.log_block.to_le_bytes());
        out.extend_from_slice(&self.segment_size.to_le_bytes());
        out.extend_from_slice(&self.lowest_format.to_le_bytes());
        out.extend_from_slice(&self.highest_format.to_le_bytes());
        out.extend_from_slice(&self.upgrade_state.to_le_bytes());
        let flags = if self.atomic_page_writes {
            ATOMIC_PAGE_WRITES
        } else {
            0
        };
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&self.checkpoint.get().to_le_bytes());
        out.extend_from_slice(&self.catalog_root.get().to_le_bytes());
        out.extend_from_slice(&self.quarantine.get().to_le_bytes());
        out.extend_from_slice(&self.opened.epoch.to_le_bytes());
        out.extend_from_slice(&self.encryption.to_le_bytes());
        out.resize(DAMAGE_LIST, 0);
        out.extend_from_slice(&self.damage_list.get().to_le_bytes());
        assert!(
            self.log_damage.len() <= LOG_DAMAGE_CAPACITY,
            "a header holds at most {LOG_DAMAGE_CAPACITY} log findings"
        );
        let full = if self.log_damage_full {
            LOG_DAMAGE_FULL
        } else {
            0
        };
        out.extend_from_slice(&(self.log_damage.len() as u64 | full).to_le_bytes());
        for f in &self.log_damage {
            assert_eq!(
                f.problem,
                LogProblem::Stale,
                "a header holds only stale log blocks"
            );
            out.extend_from_slice(&f.lsn.get().to_le_bytes());
            out.extend_from_slice(&LOG_STALE.to_le_bytes());
        }
        out.resize(NOTE, 0);
        let note = note.unwrap_or_default();
        let len = u32::try_from(note.len()).expect("a compaction note is shorter than its page");
        out.extend_from_slice(&len.to_le_bytes());
        let sum = if note.is_empty() {
            0
        } else {
            note_sum(copy, note)
        };
        out.extend_from_slice(&sum.to_le_bytes());
        out.resize(LIFE, 0);
        for word in [
            self.opened.life.get(),
            self.opened.prev.get(),
            self.opened.ended.get(),
            self.start.get(),
            self.forced.get(),
            self.lives.get(),
            self.backed_up.get(),
        ] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.resize(BITMAP_GROUPS, 0);
        out.extend_from_slice(&self.bitmap_groups.to_le_bytes());
        let sum = crc32c_skipping(Some(copy), &out, CHECKSUM);
        out[CHECKSUM..CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
        out.extend_from_slice(note);
        out.resize(out.len().next_multiple_of(REGION), 0);
        out
    }

    /// Returns the header copy `copy` that `bytes` holds, or `None` if it fails verification.
    pub fn decode(copy: u64, bytes: &[u8]) -> Option<FileHeader> {
        let bytes = whole_copy(copy, bytes)?;
        let mut c = Cursor { bytes, at: 12 };
        if c.u32() != LAYOUT {
            return None;
        }
        let mut life = Cursor { bytes, at: LIFE };
        let header = FileHeader {
            seq: c.u64(),
            file_id: c.take(),
            page_size: c.u32(),
            log_block: c.u32(),
            segment_size: c.u64(),
            lowest_format: c.u16(),
            highest_format: c.u16(),
            upgrade_state: c.u16(),
            atomic_page_writes: c.u16() & ATOMIC_PAGE_WRITES != 0,
            checkpoint: c.lsn(),
            catalog_root: c.pid(),
            quarantine: c.pid(),
            opened: Begun {
                epoch: c.u64(),
                life: life.life(),
                prev: life.life(),
                ended: life.lsn(),
            },
            start: life.lsn(),
            forced: life.lsn(),
            lives: life.pid(),
            backed_up: life.lsn(),
            encryption: c.u32(),
            bitmap_groups: Cursor {
                bytes,
                at: BITMAP_GROUPS,
            }
            .u64(),
            damage_list: Cursor {
                bytes,
                at: DAMAGE_LIST,
            }
            .pid(),
            log_damage: log_damage(bytes)?,
            log_damage_full: Cursor {
                bytes,
                at: LOG_DAMAGE,
            }
            .u64()
                & LOG_DAMAGE_FULL
                != 0,
        };
        valid_page_size(header.page_size).then_some(header)
    }
}

/// Returns the checksum of compaction note `note` in header copy `copy`.
fn note_sum(copy: u64, note: &[u8]) -> u32 {
    Crc32c::new()
        .update(&copy.to_le_bytes())
        .update(note)
        .finish()
}

/// Returns the length of the compaction note header copy `copy` names past its region, 0 for
/// none, when the copy is whole.
pub(super) fn note_len(copy: u64, bytes: &[u8]) -> Option<usize> {
    let bytes = whole_copy(copy, bytes)?;
    usize::try_from(Cursor { bytes, at: NOTE }.u32()).ok()
}

/// Returns the compaction note of header copy `copy`, `bytes` holding its region and the note,
/// `Some(None)` when it names none and `None` when the note fails its checksum.
pub(super) fn note_of(copy: u64, bytes: &[u8]) -> Option<Option<Vec<u8>>> {
    let len = note_len(copy, bytes)?;
    if len == 0 {
        return Some(None);
    }
    let note = bytes.get(REGION..REGION + len)?;
    let sum = Cursor {
        bytes,
        at: NOTE + 4,
    }
    .u32();
    (sum == note_sum(copy, note)).then(|| Some(note.to_vec()))
}

fn log_damage(bytes: &[u8]) -> Option<Vec<LogFinding>> {
    let mut c = Cursor {
        bytes,
        at: LOG_DAMAGE,
    };
    let n = usize::try_from(c.u64() & !LOG_DAMAGE_FULL).ok()?;
    if n > LOG_DAMAGE_CAPACITY {
        return None;
    }
    (0..n)
        .map(|_| {
            let lsn = c.lsn();
            (c.u64() == LOG_STALE).then_some(LogFinding {
                lsn,
                problem: LogProblem::Stale,
            })
        })
        .collect()
}

/// Returns the refusal of a file whose header records a format other than [`FILE_FORMAT`]: too
/// new when either recorded format is newer, else too old.
pub(super) fn opened_format(low: u16, high: u16) -> Result<(), OpenError> {
    if low > FILE_FORMAT || high > FILE_FORMAT {
        Err(OpenError::FormatTooNew(low.max(high)))
    } else if low < FILE_FORMAT || high < FILE_FORMAT {
        Err(OpenError::FormatTooOld(low.min(high)))
    } else {
        Ok(())
    }
}

/// Rewrite both header copies of `file`, the bytes of a file of `page`-byte pages, to record the
/// formats `lowest` and `highest`.
#[cfg(any(test, feature = "testing"))]
pub fn set_formats(file: &mut [u8], page: usize, lowest: u16, highest: u16) {
    let copies = (
        FileHeader::decode(0, &file[..page]),
        FileHeader::decode(1, &file[page..2 * page]),
    );
    let (_, header) = choose(copies.0, copies.1).expect("a header copy verifies");
    let header = FileHeader {
        lowest_format: lowest,
        highest_format: highest,
        ..header
    };
    for copy in [0, 1] {
        let at = copy as usize * page;
        let bytes = header.encode(copy);
        file[at..at + bytes.len()].copy_from_slice(&bytes);
    }
}

/// Returns the byte offsets where copy 1 may start: one per page size a file may have.
pub(super) fn second_copy_offsets() -> impl Iterator<Item = u64> {
    (MIN_PAGE_SIZE.trailing_zeros()..=MAX_PAGE_SIZE.trailing_zeros()).map(|s| 1u64 << s)
}

/// Returns the region of header copy `copy` when its magic and checksum hold.
fn whole_copy(copy: u64, bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < REGION || bytes[..8] != MAGIC {
        return None;
    }
    let bytes = &bytes[..REGION];
    let stored = u32::from_le_bytes(array_at(bytes, CHECKSUM));
    (stored == crc32c_skipping(Some(copy), bytes, CHECKSUM)).then_some(bytes)
}

/// Returns the layout of a whole header copy, when it is one this engine does not read.
pub(super) fn other_layout(copy: u64, bytes: &[u8]) -> Option<u32> {
    let bytes = whole_copy(copy, bytes)?;
    let layout = Cursor { bytes, at: 12 }.u32();
    (layout != LAYOUT).then_some(layout)
}

/// Returns the copy to use, and its index: the valid copy with the higher sequence number.
#[cfg(any(test, feature = "testing"))]
pub(crate) fn choose(
    first: Option<FileHeader>,
    second: Option<FileHeader>,
) -> Option<(u64, FileHeader)> {
    let pair = |h: Option<FileHeader>| h.map(|h| (h, ()));
    super::compaction::choose(pair(first), pair(second)).map(|(copy, (h, ()))| (copy, h))
}

/// The file header as last written and the copy it was written to, under the header lock.
///
/// Invariants:
///
/// - Each write takes the other copy and the next sequence number.
/// - The checkpoint, the bitmap group count and the LSN the log was forced to only rise.
/// - The copies written for what a caller changed, and the header read, name the pages their
///   owners name at the time. One written only to say how far the log is forced names those of
///   the copy before it: a page named since may not be logged yet.
#[derive(Debug)]
pub(super) struct Header(
    Lock<(FileHeader, u64)>,
    Lock<Option<Vec<u8>>>,
    /// Set once this process has forced the data file, so the copy last written is forced.
    AtomicBool,
    /// The copy the open found damaged and wrote over.
    pub(super) OnceLock<u64>,
    /// The LSN the last copy forced says the log was forced to.
    AtomicU64,
    /// Whether the copy found damaged is a finding.
    pub(super) AtomicBool,
);

/// The pages a header copy names, each as its owner names it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Names {
    pub(super) marks: Pid,
    pub(super) list: Pid,
    pub(super) lives: Pid,
}

impl Header {
    /// Returns the header of a file opened from `header`, read from copy `copy`, naming no
    /// compaction.
    pub(super) fn new(header: FileHeader, copy: u64) -> Header {
        let forced = AtomicU64::new(header.forced.get());
        Header(
            Lock::ranked(crate::ranks::HEADER, (header, copy)),
            Lock::new(None),
            AtomicBool::new(false),
            OnceLock::new(),
            forced,
            AtomicBool::new(false),
        )
    }

    /// Returns the LSN a forced copy says the log was forced to.
    pub(super) fn forced(&self) -> Lsn {
        Lsn::from_raw(self.4.load(Ordering::Acquire))
    }

    /// Name `opened`, beginning at `start`, as the file's last life from the next write.
    pub(super) fn begin<R: Runtime>(&self, rt: &R, opened: Begun, start: Lsn) {
        let mut h = self.0.lock(rt);
        (h.0.opened, h.0.start) = (opened, start);
    }

    /// Say that a backup of the file ends at `end` from the next write.
    pub(super) fn backed_up<R: Runtime>(&self, rt: &R, end: Lsn) {
        let mut h = self.0.lock(rt);
        h.0.backed_up = h.0.backed_up.max(end);
    }

    /// Record that this process has forced the data file.
    pub(super) fn data_forced(&self) {
        self.2.store(true, Ordering::Release);
    }

    /// Name compaction note `note` in every copy written from the next.
    pub(super) fn set_note<R: Runtime>(&self, rt: &R, note: Option<Vec<u8>>) {
        let _header = self.0.lock(rt);
        *self.1.lock(rt) = note;
    }

    /// Returns what `f` reads of the header as last written, naming `names`.
    pub(super) fn read<R: Runtime, T>(
        &self,
        rt: &R,
        names: Names,
        f: impl FnOnce(&FileHeader) -> T,
    ) -> T {
        let mut h = self.0.lock(rt);
        let written = h.0.name(names);
        let read = f(&h.0);
        h.0.name(written);
        read
    }

    /// Name `root` as the catalog's root from the next write.
    pub(super) fn set_catalog_root<R: Runtime>(&self, rt: &R, root: Pid) {
        self.0.lock(rt).0.catalog_root = root;
    }

    /// Add `stale`, stale log blocks recovery found, to those the header holds, the lowest that
    /// fit, marking the header full when some do not. Returns whether that changed the header.
    pub(super) fn keep_log_findings<'a, R: Runtime>(
        &self,
        rt: &R,
        stale: impl Iterator<Item = &'a LogFinding>,
    ) -> bool {
        let mut h = self.0.lock(rt);
        let mut kept: BTreeSet<LogFinding> = h.0.log_damage.iter().copied().collect();
        kept.extend(stale);
        let full = h.0.log_damage_full || kept.len() > LOG_DAMAGE_CAPACITY;
        let kept: Vec<LogFinding> = kept.into_iter().take(LOG_DAMAGE_CAPACITY).collect();
        let changed = kept != h.0.log_damage || full != h.0.log_damage_full;
        h.0.log_damage = kept;
        h.0.log_damage_full = full;
        changed
    }

    /// Drop the log findings from the next write.
    ///
    /// Preconditions: a fold of the damage records that holds them is logged and forced.
    pub(super) fn clear_log_findings<R: Runtime>(&self, rt: &R) {
        let mut h = self.0.lock(rt);
        h.0.log_damage.clear();
        h.0.log_damage_full = false;
    }

    /// Pass `write`, which forces it, the next copy and its bytes, saying the log is forced to
    /// `forced`, under the header lock. With `names` it names them and the checkpoint of
    /// `checkpoint` unless the header names a later one: then write nothing. The bitmap group
    /// count rises to the checkpoint's in either case. With no `names`, write nothing when the
    /// last copy says as much of the log, or before the file has one.
    pub(super) fn write_next<R: Runtime>(
        &self,
        rt: &R,
        checkpoint: Option<(Lsn, u64)>,
        names: Option<Names>,
        forced: Lsn,
        write: impl FnOnce(u64, &[u8]),
    ) {
        let mut h = self.0.lock(rt);
        let (header, copy) = &mut *h;
        if names.is_none() && (header.forced >= forced || header.seq == 0) {
            return;
        }
        if let Some((at, groups)) = checkpoint {
            header.bitmap_groups = header.bitmap_groups.max(groups);
            if at < header.checkpoint {
                return;
            }
            header.checkpoint = at;
        }
        if let Some(names) = names {
            header.name(names);
        }
        header.forced = header.forced.max(forced);
        header.seq += 1;
        *copy = 1 - *copy;
        let note = self.1.lock(rt).clone();
        write(*copy, &header.encode_noted(*copy, note.as_deref()));
        self.4.store(header.forced.get(), Ordering::Release);
    }
}

impl<R: Runtime> Pager<R> {
    /// Write the next header copy, pointing at the checkpoint of `checkpoint` unless the header
    /// already names a later one. The header's bitmap group count only rises.
    ///
    /// The copy overwrites the older one, so force the data file first when this process has not:
    /// the newer copy may be one the process before wrote and never forced.
    pub(super) fn write_header(&self, checkpoint: Option<(Lsn, u64)>) {
        if !self.header().2.load(Ordering::Acquire) {
            self.sync_data();
        }
        self.put_header(checkpoint, Some(self.names()), self.durable());
    }

    /// Say in a forced header copy that the log is forced to `end`, unless one does.
    ///
    /// Precondition: the log is forced to `end`.
    pub(super) fn name_forced(&self, end: Lsn) {
        if self.header().forced() < end {
            self.put_header(None, None, end);
        }
    }

    fn names(&self) -> Names {
        Names {
            marks: self.quarantine_page(),
            list: self.damage_list_page(),
            lives: self.lives_page(),
        }
    }

    fn put_header(&self, checkpoint: Option<(Lsn, u64)>, names: Option<Names>, forced: Lsn) {
        self.header()
            .write_next(self.rt(), checkpoint, names, forced, |copy, bytes| {
                let offset = copy * self.page_size() as u64;
                self.io(|d| {
                    d.write_all(vec![(self.data(), offset, AlignedBuf::from_slice(bytes))]);
                    d.sync_all(&[self.data()]);
                });
            });
    }

    /// Returns what `f` reads of the header as a copy written now would hold it.
    pub(super) fn read_header<T>(&self, f: impl FnOnce(&FileHeader) -> T) -> T {
        self.header().read(self.rt(), self.names(), f)
    }

    /// Returns the header copy this open found damaged since a write of it ended and wrote over, 0
    /// or 1 as its page, or after [`Pager::suspect_header`] one a crash may have torn.
    pub fn repaired_header(&self) -> Option<u64> {
        let Header(.., copy, _, found) = self.header();
        copy.get()
            .copied()
            .filter(|_| found.load(Ordering::Acquire))
    }

    /// Count the header copy this open wrote over as damaged though a crash may have torn it.
    pub fn suspect_header(&self) {
        self.header().5.store(true, Ordering::Release);
    }

    /// Returns the file's format: the highest its header records.
    pub fn file_format(&self) -> u16 {
        self.read_header(|h| h.highest_format)
    }

    /// Returns whether the header records no pending upgrade of the file's format.
    pub fn finalized(&self) -> bool {
        self.read_header(|h| h.upgrade_state == 0)
    }

    /// Returns the page the file header names as the catalog's root, `Pid::NONE` before one is set.
    pub fn catalog_root(&self) -> Pid {
        self.read_header(|h| h.catalog_root)
    }

    /// Force the log, then write and force a header copy naming `root` as the catalog's root.
    pub fn set_catalog_root(&self, root: Pid) {
        self.flush_log();
        self.header().set_catalog_root(self.rt(), root);
        self.write_header(None);
    }

    /// Returns the LSN of the checkpoint record the file header names.
    #[cfg(test)]
    pub(crate) fn checkpoint_lsn(&self) -> Lsn {
        self.read_header(|h| h.checkpoint)
    }
}

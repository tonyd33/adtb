use std::collections::BTreeMap;
use std::time::SystemTime;

use crate::runtime::{AlignedBuf, Done, FileId, IoError, Op, Runtime};

use super::alloc::edits_by;
use super::block::{Accepted, LogImage, LogSource, Slot, blank_prefix, data_lsn, frame};
use super::create::parent;
use super::driver::{Driver, Failed};
use super::page::blank;
use super::pager::{ArchiveHook, PageError, Pager};
use super::record::{Begun, Record};
use super::stamp::{Stamp, Stamped};
use super::{Life, Lsn, Pid, Position};

/// The redo log's appender: the batch being filled, behind the log lock.
#[derive(Debug)]
pub(crate) struct Log {
    block: usize,
    epoch: u64,
    life: Life,
    file_id: [u8; 16],
    /// The first LSN of the batch being filled.
    start: Lsn,
    seq: u64,
    pending: Vec<u8>,
    /// Every record below it is forced.
    durable: Lsn,
    batches: u64,
    /// The redo LSN of the last checkpoint the file header durably names.
    redo: Lsn,
    /// The LSN of the last checkpoint record the file header durably names.
    checkpoint: Lsn,
    /// The log forced past `checkpoint` that makes a checkpoint due, `None` while none falls due.
    every: Option<u64>,
    /// Whether a forced batch has found a checkpoint due since the last one.
    due: bool,
    /// Where this open's log starts, the end of the log recovery kept, until the open's readers of
    /// the log have run; then `None`.
    session: Option<Lsn>,
    /// The LSNs readers of the log hold it from, each with its number of holders.
    pins: BTreeMap<Lsn, usize>,
    /// Whether the last recycle removed nothing only because a pin held the log: the
    /// checkpointer recycles again once no pin holds it.
    owed: bool,
}

/// A batch taken from the appender, to be written and forced by the one flusher.
#[derive(Debug)]
pub(crate) struct Batch {
    start: Lsn,
    blocks: Vec<u8>,
}

impl Batch {
    pub(crate) fn end(&self) -> Lsn {
        self.start.plus(self.blocks.len() as u64)
    }
}

/// An open segment file and its length.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentFile {
    pub id: FileId,
    pub len: u64,
}

/// The end of a log every accepted batch below which is forced, with every segment holding one and
/// each segment's name.
#[must_use]
pub(crate) struct Forced {
    end: Lsn,
    /// The number of the batch after the last accepted.
    seq: u64,
}

/// The log's segment files, behind the segments lock, which one flusher holds at a time.
#[derive(Debug)]
pub(crate) struct Segments {
    /// The directory holding the segments, those of `files` open among them.
    dir: String,
    block: usize,
    segment: u64,
    file_id: [u8; 16],
    page_size: usize,
    /// Each segment open, by its first LSN, its length as opened or made.
    files: BTreeMap<u64, SegmentFile>,
    /// The directory exists and its creation is forced.
    made: bool,
    /// The first LSN of the oldest segment present, as last listed or recycled.
    oldest: u64,
}

pub(super) fn segment_name(base: u64) -> String {
    format!("{base:016x}")
}

pub(crate) fn parse_segment(path: &str) -> Option<u64> {
    let name = path.rsplit_once('/').map_or(path, |(_, n)| n);
    (name.len() == 16)
        .then(|| u64::from_str_radix(name, 16).ok())
        .flatten()
}

impl Log {
    pub(crate) fn new(block: usize, opened: Begun, file_id: [u8; 16]) -> Log {
        Log {
            block,
            epoch: opened.epoch,
            life: opened.life,
            file_id,
            start: Lsn::MIN,
            seq: 1,
            pending: Vec::new(),
            durable: Lsn::MIN,
            batches: 0,
            redo: Lsn::MIN,
            checkpoint: Lsn::MIN,
            every: None,
            due: false,
            session: Some(Lsn::MIN),
            pins: BTreeMap::new(),
            owed: false,
        }
    }

    /// Returns whether the records appended and not yet taken as a batch reach
    /// [`UNFORCED_BOUND`].
    pub(crate) fn unforced_full(&self) -> bool {
        self.pending.len() >= UNFORCED_BOUND
    }

    #[cfg(test)]
    pub(super) fn life(&self) -> Life {
        self.life
    }

    /// Returns the LSN the next appended record gets.
    pub(crate) fn next_lsn(&self) -> Lsn {
        data_lsn(self.start, self.pending.len(), self.block)
    }

    /// Returns the position of a record appended after `bytes` more bytes of records.
    pub(crate) fn position_after(&self, bytes: usize) -> Position {
        Position {
            epoch: self.epoch,
            lsn: data_lsn(self.start, self.pending.len() + bytes, self.block),
        }
    }

    /// Returns the LSN below which every record is forced.
    pub(crate) fn durable(&self) -> Lsn {
        self.durable
    }

    /// Returns the number of batches forced since open.
    #[cfg(test)]
    pub(crate) fn batches(&self) -> u64 {
        self.batches
    }

    /// Continue the log after the batches `forced`.
    pub(crate) fn resume(&mut self, forced: Forced) {
        assert!(self.pending.is_empty());
        let Forced { end, seq } = forced;
        self.start = end;
        self.durable = end;
        self.session = Some(end);
        self.seq = seq;
    }

    /// Begin the life `opened`, whose first batch begins with the record of it.
    ///
    /// Precondition: nothing is appended since the log was made or resumed.
    pub(super) fn begin(&mut self, opened: Begun) {
        assert!(self.pending.is_empty(), "a life begins with its record");
        (self.life, self.epoch) = (opened.life, opened.epoch);
        self.append(&Record::Opened(opened));
    }

    pub(crate) fn append(&mut self, record: &Record) -> Lsn {
        let lsn = self.next_lsn();
        record.encode(&mut self.pending);
        lsn
    }

    /// Append `bytes` to the next batch as they are, whole records or not.
    #[cfg(test)]
    pub(crate) fn append_bytes(&mut self, bytes: &[u8]) -> Lsn {
        let lsn = self.next_lsn();
        self.pending.extend_from_slice(bytes);
        lsn
    }

    /// Take every record appended so far as the next batch, framed in blocks, and start the batch
    /// after it.
    ///
    /// Preconditions: the caller holds the segments lock, and forces the batch before taking
    /// another.
    pub(crate) fn take(&mut self) -> Option<Batch> {
        if self.pending.is_empty() {
            return None;
        }
        let blocks = frame(
            self.start,
            self.seq,
            self.life,
            &self.file_id,
            &self.pending,
            self.block,
        );
        let batch = Batch {
            start: self.start,
            blocks,
        };
        self.start = batch.end();
        self.seq += 1;
        self.pending.clear();
        Some(batch)
    }

    /// Record that `batch` is forced. Returns true when it is the first batch since the last
    /// checkpoint to make the next one due.
    pub(crate) fn forced(&mut self, batch: &Batch) -> bool {
        assert_eq!(self.durable, batch.start, "batches are forced in order");
        self.durable = batch.end();
        self.batches += 1;
        let newly = !self.due && self.checkpoint_due();
        self.due |= newly;
        newly
    }

    /// Returns whether the log forced past the last checkpoint has reached the threshold.
    pub(crate) fn checkpoint_due(&self) -> bool {
        self.every
            .is_some_and(|every| self.durable.get().saturating_sub(self.checkpoint.get()) >= every)
    }

    /// Returns the LSN of the last checkpoint record the file header durably names.
    pub(crate) fn last_checkpoint(&self) -> Lsn {
        self.checkpoint
    }

    /// Make a checkpoint due once `every` bytes of log are forced past the last one.
    pub(crate) fn checkpoint_every(&mut self, every: u64) {
        self.every = Some(every);
    }

    /// Record that the file header durably names the checkpoint logged at `at`, whose redo LSN is
    /// `redo`.
    pub(crate) fn checkpointed(&mut self, at: Lsn, redo: Lsn) {
        self.checkpoint = self.checkpoint.max(at);
        self.redo = self.redo.max(redo);
        self.due = false;
    }

    /// Hold the log from `at` until the returned pin is given to a [`LogPin`] and that drops.
    fn pin(&mut self, at: Lsn) -> Pinned {
        *self.pins.entry(at).or_default() += 1;
        Pinned(at)
    }

    fn unpin(&mut self, pin: Pinned) {
        let Pinned(at) = pin;
        if let Some(n) = self.pins.get_mut(&at) {
            *n -= 1;
            if *n == 0 {
                self.pins.remove(&at);
            }
        }
    }

    /// Returns the least LSN still needed: by recovery, the durable checkpoint's redo LSN; by a
    /// reader, a pin; until [`Log::release_session`], the start of this open's log.
    pub(crate) fn needed(&self) -> Lsn {
        let kept = self.unpinned();
        self.pins.keys().next().map_or(kept, |&p| p.min(kept))
    }

    /// Returns the least LSN still needed as [`Log::needed`] does, no pin counted.
    fn unpinned(&self) -> Lsn {
        self.session.map_or(self.redo, |s| s.min(self.redo))
    }

    /// Returns whether `may_recycle` lets a segment go below the least LSN still needed, or
    /// `archived` when less. When only a pin stops it, owe a recycle, which the checkpointer runs
    /// once no pin holds the log.
    pub(crate) fn recyclable(&mut self, archived: u64, may_recycle: impl Fn(u64) -> bool) -> bool {
        let may = may_recycle(self.needed().get().min(archived));
        self.owed = !may && may_recycle(self.unpinned().get().min(archived));
        may
    }

    /// Owe a recycle that a pin taken while it ran stopped short of its floor.
    pub(crate) fn owe_recycle(&mut self) {
        self.owed = true;
    }

    /// Returns whether a recycle a pin stopped is owed, no pin holds the log any more and
    /// checkpoints fall due.
    pub(crate) fn recycle_owed(&self) -> bool {
        self.owed && self.pins.is_empty() && self.every.is_some()
    }

    /// Returns whether a recycle is owed as [`Log::recycle_owed`] says, and forgets it: the
    /// checkpointer runs the cycle owed now.
    pub(crate) fn take_owed_recycle(&mut self) -> bool {
        let owed = self.recycle_owed();
        self.owed &= !owed;
        owed
    }

    /// Stop holding the log from the start of this open, once every reader of it the open found
    /// has run.
    pub(crate) fn release_session(&mut self) {
        self.session = None;
    }

    /// Returns whether the log may be recycled past the start of this open.
    pub(crate) fn session_released(&self) -> bool {
        self.session.is_none()
    }
}

impl Segments {
    pub(crate) fn new(
        dir: String,
        block: usize,
        segment: u64,
        file_id: [u8; 16],
        page_size: usize,
    ) -> Segments {
        Segments {
            dir,
            block,
            segment,
            file_id,
            page_size,
            files: BTreeMap::new(),
            made: false,
            oldest: 0,
        }
    }

    pub(crate) fn dir(&self) -> &str {
        &self.dir
    }

    /// Rename the directory holding the segments, its files open, to `to`.
    pub(crate) fn rename_dir<R: Runtime>(
        &mut self,
        drv: &mut Driver<R>,
        to: String,
    ) -> Result<(), IoError> {
        let op = Op::Rename {
            from: self.dir.clone(),
            to: to.clone(),
            replace: false,
        };
        drv.attempt(op).map_err(Failed::cause)?;
        self.dir = to;
        Ok(())
    }

    fn path(&self, base: u64) -> String {
        format!("{}/{}", self.dir, segment_name(base))
    }

    /// Take the log directory for a new file by making it and a first segment in it, so that a
    /// rename of another directory onto it is refused.
    ///
    /// Postconditions:
    /// - Returns true when the directory holds only that segment, never written.
    /// - Returns false when it holds anything else or a restore took it back meanwhile, with what
    ///   it held left as it was.
    pub(super) fn claim<R: Runtime>(&mut self, drv: &mut Driver<R>) -> bool {
        drv.create_dir(&self.dir);
        drv.sync_dir(parent(&self.dir));
        self.made = true;
        let first = self.path(0);
        let created = match drv.create_new(&first) {
            Ok((file, _)) => {
                drv.close(file);
                true
            }
            Err(f) => match f.cause() {
                IoError::Exists => false,
                IoError::NotFound => return false,
                e => drv.fatal(format!("create {first}"), e),
            },
        };
        let dir = self.dir.clone();
        let entries = match drv.attempt(Op::List { dir }).map_err(Failed::cause) {
            Ok(Done::Listed(paths)) => paths,
            Err(IoError::NotFound) => return false,
            Err(e) => drv.fatal(format!("list {}", self.dir), e),
            Ok(other) => unreachable!("list completed as {other:?}"),
        };
        if entries != [first.clone()] {
            if created {
                drv.remove(&first);
                self.force_dir_if_present(drv);
            }
            return false;
        }
        self.force_dir_if_present(drv) && (created || self.never_written(drv, &first))
    }

    /// Force the directory's names. Returns whether it was there.
    fn force_dir_if_present<R: Runtime>(&self, drv: &mut Driver<R>) -> bool {
        let dir = self.dir.clone();
        match drv.attempt(Op::SyncDir { dir }).map_err(Failed::cause) {
            Ok(_) => true,
            Err(IoError::NotFound) => false,
            Err(e) => drv.fatal(format!("force {}", self.dir), e),
        }
    }

    /// Returns whether the first block of the segment at `path` is zero or past its end.
    fn never_written<R: Runtime>(&self, drv: &mut Driver<R>, path: &str) -> bool {
        let Ok((file, len)) = drv.open(path, false) else {
            return false;
        };
        let unwritten = len == 0
            || drv
                .read(file, 0, self.block)
                .is_ok_and(|(head, _)| blank(&head));
        drv.close(file);
        unwritten
    }

    /// Open the segment starting at `base`, creating and preallocating it if absent.
    fn segment_file<R: Runtime>(&mut self, drv: &mut Driver<R>, base: u64) -> FileId {
        if let Some(f) = self.files.get(&base) {
            return f.id;
        }
        if !self.made {
            drv.create_dir(&self.dir);
            drv.sync_dir(parent(&self.dir));
            self.made = true;
        }
        let path = self.path(base);
        let (file, len) = drv
            .open(&path, true)
            .unwrap_or_else(|f| drv.fatal(format!("create {path}"), f.cause()));
        if len < self.segment {
            drv.allocate(file, self.segment);
            drv.sync_all(&[file]);
        }
        drv.sync_dir(&self.dir);
        let len = self.segment;
        self.files.insert(base, SegmentFile { id: file, len });
        file
    }

    /// Close every segment file open in this process.
    pub(crate) fn close<R: Runtime>(&mut self, drv: &mut Driver<R>) {
        for file in std::mem::take(&mut self.files).into_values() {
            drv.close(file.id);
        }
    }

    /// Remove, oldest first, every segment of `bases` that ends at or before `floor`, forcing the
    /// directory after each, so a crash leaves the segments present a run with no hole. Returns
    /// the number removed.
    ///
    /// Precondition: `bases` is ascending.
    pub(crate) fn recycle<R: Runtime>(
        &mut self,
        drv: &mut Driver<R>,
        bases: &[u64],
        floor: u64,
    ) -> usize {
        let mut removed = 0;
        for &base in bases.iter().take_while(|&&b| b + self.segment <= floor) {
            if let Some(file) = self.files.remove(&base) {
                drv.close(file.id);
            }
            drv.remove(&self.path(base));
            drv.sync_dir(&self.dir);
            self.oldest = base + self.segment;
            removed += 1;
        }
        removed
    }

    /// Returns whether a segment ends at or before `floor`, without listing the directory.
    pub(crate) fn may_recycle(&self, floor: u64) -> bool {
        self.oldest + self.segment <= floor
    }

    /// Write and force the blocks of `batch`.
    pub(crate) fn write<R: Runtime>(&mut self, drv: &mut Driver<R>, batch: &Batch) {
        let bytes = &batch.blocks;
        let mut writes = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let lsn = batch.start.get() + at as u64;
            let base = lsn - lsn % self.segment;
            let room = (base + self.segment - lsn) as usize;
            let n = room.min(bytes.len() - at);
            let file = self.segment_file(drv, base);
            writes.push((file, lsn - base, AlignedBuf::from_slice(&bytes[at..at + n])));
            at += n;
        }
        let files: Vec<FileId> = writes.iter().map(|w| w.0).collect();
        drv.write_all(writes);
        drv.sync_all(&files);
    }

    /// Returns what [`try_load`](Self::try_load) does, raising a failure as fatal.
    #[cfg(test)]
    pub(crate) fn load<R: Runtime>(&mut self, drv: &mut Driver<R>) -> LogImage<FileSource<R>> {
        self.try_load(drv)
            .unwrap_or_else(|(what, e)| drv.fatal(what, e))
    }

    /// Returns the log as its segment files hold it now, read block by block on its own I/O
    /// queue, or the path and failure of what it cannot read. A segment gone between its listing
    /// and its opening is not in the log.
    pub(crate) fn try_load<R: Runtime>(
        &mut self,
        drv: &mut Driver<R>,
    ) -> Result<LogImage<FileSource<R>>, (String, IoError)> {
        let listed = drv.attempt(Op::List {
            dir: self.dir.clone(),
        });
        let paths = match listed.map_err(Failed::cause) {
            Ok(Done::Listed(paths)) => paths,
            Ok(other) => unreachable!("list completed as {other:?}"),
            Err(IoError::NotFound) => Vec::new(),
            Err(e) => return Err((self.dir.clone(), e)),
        };
        let mut bases: Vec<u64> = paths
            .iter()
            .filter_map(|p| parse_segment(p))
            .filter(|b| b % self.segment == 0)
            .collect();
        bases.sort_unstable();
        if let Some(&first) = bases.first() {
            self.oldest = first;
        }
        let mut files = BTreeMap::new();
        for base in bases {
            let file = match self.files.get(&base) {
                Some(&f) => f,
                None => match drv.open(&self.path(base), false).map_err(Failed::cause) {
                    Ok((id, len)) => SegmentFile { id, len },
                    Err(IoError::NotFound) => continue,
                    Err(e) => return Err((self.path(base), e)),
                },
            };
            self.files.insert(base, file);
            files.insert(base, file);
        }
        Ok(FileSource::image(
            drv.fork(),
            self.block,
            self.segment,
            self.file_id,
            self.page_size,
            files,
        ))
    }

    /// Returns whether a batch from `start` to `end` holds the first byte of a segment.
    fn enters(&self, start: Lsn, end: Lsn) -> bool {
        start.get().next_multiple_of(self.segment) < end.get()
    }

    /// Returns whether [`Segments::clear_tail`] would find no block to zero and no segment to
    /// remove.
    pub(super) fn tail_clear<S: LogSource>(&self, log: &Accepted<S>) -> bool {
        let s = log.found();
        let base = s.end.get() - s.end.get() % self.segment;
        log.image().bases().iter().all(|&b| b <= base) && s.used.is_none()
    }

    /// Force the batches of `log` an open builds on: every segment it keeps, their names and the
    /// name of the log directory, which is beside the data file's. The process that wrote any of
    /// them may have ended before it forced them, and a log that ends at a close may be a copy no
    /// one forced.
    ///
    /// An open that only reads forces nothing and builds nothing on the log.
    ///
    /// A failure is the open's to report: nothing is built on the log yet.
    pub(super) fn force<R: Runtime, S: LogSource>(
        &mut self,
        drv: &mut Driver<R>,
        log: &Accepted<S>,
    ) -> Result<Forced, Failed> {
        let s = log.found();
        let end = s.end;
        if !drv.only_reads() {
            let kept = self.files.range(..=end.get());
            let kept: Vec<FileId> = kept.map(|(_, f)| f.id).collect();
            drv.sync_with_names(&kept, &[&self.dir, parent(&self.dir)])?;
            self.made = true;
        }
        let seq = s.last.expect("a batch was accepted").0 + 1;
        Ok(Forced { end, seq })
    }

    /// Zero every nonzero block past the end of `log`, give a segment never written its length,
    /// and remove later segments, then force what that changed.
    pub(super) fn clear_tail<R: Runtime, S: LogSource>(
        &mut self,
        drv: &mut Driver<R>,
        log: &Accepted<S>,
    ) {
        let (img, s) = (log.image(), log.found());
        let end = s.end;
        let base = end.get() - end.get() % self.segment;
        if let Some(file) = self.files.get_mut(&base) {
            let short = file.len < self.segment;
            if let Some(last) = s.used {
                let from = end.get() - base;
                let to = last.get() + self.block as u64 - base;
                drv.write_all(vec![(
                    file.id,
                    from,
                    AlignedBuf::zeroed((to - from) as usize),
                )]);
            }
            if short {
                drv.allocate(file.id, self.segment);
                file.len = self.segment;
            }
            if short || s.used.is_some() {
                drv.sync_all(&[file.id]);
            }
        }
        let later: Vec<u64> = img.bases().iter().copied().filter(|&b| b > base).collect();
        for b in &later {
            drv.remove(&self.path(*b));
            if let Some(file) = self.files.remove(b) {
                drv.close(file.id);
            }
        }
        if !later.is_empty() {
            drv.sync_dir(&self.dir);
        }
    }
}

/// The bytes of a log read from its segment files, one chunk at a time.
pub(crate) const CHUNK: usize = 64 * 1024;

/// The bytes of records appended and not yet forced past which a call that changes pages forces
/// them as a batch once its records are appended.
pub(crate) const UNFORCED_BOUND: usize = 4 * CHUNK;

/// The reader of a log's blocks from its segment files, holding one chunk of one segment at a time.
pub(crate) struct FileSource<R: Runtime> {
    drv: Driver<R>,
    files: BTreeMap<u64, SegmentFile>,
    segment: u64,
    /// The LSN the cached chunk starts at, and its bytes; `None` bytes where the read failed.
    chunk: Option<(u64, Option<AlignedBuf>)>,
}

impl<R: Runtime> FileSource<R> {
    /// Returns the log of the open segment `files`, keyed by their first LSN. The caller closes
    /// them after the image's last read.
    pub(crate) fn image(
        drv: Driver<R>,
        block: usize,
        segment: u64,
        file_id: [u8; 16],
        page_size: usize,
        files: BTreeMap<u64, SegmentFile>,
    ) -> LogImage<FileSource<R>> {
        let source = FileSource {
            drv,
            files,
            segment,
            chunk: None,
        };
        LogImage::of(source, block, segment, file_id, page_size)
    }

    /// Returns the bytes from `at` to the end of the chunk of segment `file`, starting at `base`,
    /// that holds `at`, zero past the end of the file, reading the chunk unless it is the one held.
    /// `None` when its read failed or the file has lost bytes since its open.
    fn read(&mut self, file: SegmentFile, base: u64, at: Lsn) -> Option<&[u8]> {
        let chunk = (CHUNK as u64).min(self.segment);
        let start = base + (at.get() - base) / chunk * chunk;
        if self.chunk.as_ref().is_none_or(|(s, _)| *s != start) {
            let len = chunk.min(base + self.segment - start) as usize;
            let from = start - base;
            let read = self.drv.read(file.id, from, len).ok();
            let whole = read.filter(|&(_, n)| n == len || from + n as u64 >= file.len);
            self.chunk = Some((start, whole.map(|(bytes, _)| bytes)));
        }
        match &self.chunk {
            Some((_, Some(bytes))) => Some(&bytes[(at.get() - start) as usize..]),
            _ => None,
        }
    }
}

impl<R: Runtime> std::fmt::Debug for FileSource<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSource")
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> LogSource for FileSource<R> {
    fn bases(&self) -> Vec<u64> {
        self.files.keys().copied().collect()
    }

    fn len(&self, base: u64) -> u64 {
        self.files.get(&base).map_or(0, |f| f.len)
    }

    fn block(&mut self, base: u64, at: Lsn, block: usize) -> Slot {
        let Some(&file) = self.files.get(&base) else {
            return Slot::Missing;
        };
        match self.read(file, base, at) {
            Some(bytes) => Slot::Bytes(bytes[..block].to_vec()),
            None => Slot::Unreadable,
        }
    }

    fn blank_run(&mut self, base: u64, at: Lsn, block: usize) -> u64 {
        let Some(&file) = self.files.get(&base) else {
            return 0;
        };
        self.read(file, base, at)
            .map_or(0, |bytes| blank_prefix(bytes, block))
    }
}

/// A count of a hold on the log, made only by [`Log::pin`] and given back only by the drop of
/// the [`LogPin`] holding it. It never leaves this module outside a [`LogPin`].
#[derive(Debug)]
#[must_use]
struct Pinned(Lsn);

/// A hold on the log from an LSN: no recycle removes the segment holding the start of its batch,
/// or any later one, while it lives.
pub(crate) struct LogPin<'p, R: Runtime> {
    pager: &'p Pager<R>,
    /// Taken only by the drop.
    pinned: Option<Pinned>,
}

pub(super) type PinnedLog<'p, R> = (LogPin<'p, R>, LogImage<FileSource<R>>);

impl<R: Runtime> std::fmt::Debug for LogPin<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogPin")
            .field("pinned", &self.pinned)
            .finish_non_exhaustive()
    }
}

impl<'p, R: Runtime> LogPin<'p, R> {
    /// Returns a hold on `pager`'s log from `at`, counted in `log`, the log `pager` holds, and
    /// given back when it drops.
    ///
    /// Preconditions:
    /// - `log` is the log of `pager`, under its lock, and the caller releases that lock before
    ///   the pin drops.
    pub(super) fn hold(pager: &'p Pager<R>, log: &mut Log, at: Lsn) -> Self {
        LogPin {
            pager,
            pinned: Some(log.pin(at)),
        }
    }

    /// Returns the LSN the log is held from.
    pub(super) fn at(&self) -> Lsn {
        self.pinned.as_ref().expect("held until the drop").0
    }
}

impl<R: Runtime> Drop for LogPin<'_, R> {
    fn drop(&mut self) {
        if let Some(pinned) = self.pinned.take() {
            let owed = {
                let mut log = self.pager.log();
                log.unpin(pinned);
                log.recycle_owed()
            };
            if owed {
                self.pager.wake_checkpointer();
            }
        }
    }
}

impl<R: Runtime> Pager<R> {
    /// Log a safe snapshot marker: `snapshot`, as the transactions layer encodes it, covering
    /// every commit at or before `at`. Returns the marker's LSN; the marker is durable once the
    /// log is flushed past it.
    pub fn log_safe_snapshot(&self, at: Position, snapshot: &[u8]) -> Lsn {
        self.log().append(&Record::SafeSnapshot {
            at,
            snapshot: snapshot.to_vec(),
        })
    }

    /// Log that transaction ids below `next` are reserved.
    pub fn reserve_xids(&self, next: u64) -> Lsn {
        self.log().append(&Record::XidAllocation { next })
    }

    /// Returns the LSN below which every record is durable.
    pub fn durable(&self) -> Lsn {
        self.log().durable()
    }

    /// Write and force every record appended so far.
    ///
    /// Postcondition: every record appended before the call is durable.
    pub fn flush_log(&self) {
        let lsn = self.log().next_lsn();
        self.force_below(lsn);
    }

    /// Returns the LSN the next record appended takes.
    pub fn appended(&self) -> Lsn {
        self.log().next_lsn()
    }

    /// Write and force every record below `end`.
    pub fn flush_below(&self, end: Lsn) {
        self.force_below(end);
    }

    /// Wait until the record at `lsn` is durable, and return its commit position.
    ///
    /// The first waiter that finds no batch being forced leads: it takes every record appended
    /// so far as one batch, writes and forces it. Waiters whose record that batch holds return
    /// with it; the rest wait for the next leader.
    ///
    /// Panic if no record was appended at `lsn`.
    pub fn wait_durable(&self, lsn: Lsn) -> Position {
        assert!(
            lsn < self.log().next_lsn(),
            "no record was appended at {lsn:?}"
        );
        self.force_below(lsn.next());
        self.position(lsn)
    }

    /// Returns the commit position of the record at `lsn`.
    pub fn position(&self, lsn: Lsn) -> Position {
        Position {
            epoch: self.log().epoch,
            lsn,
        }
    }

    /// Returns the number of log batches forced since the pager opened.
    #[cfg(test)]
    pub fn batches(&self) -> u64 {
        self.log().batches()
    }

    /// Return once every record below `lsn` is durable, leading a flush when no other thread
    /// is. A waiter parks until the segments lock is released, then rechecks durability before it
    /// tries to lead. A batch that enters a segment is durable once a header copy says so, so a lost
    /// last segment is told from the log's end. Raise the fatal I/O failure that stopped the database once one has: the
    /// records a failed batch took are lost. A waiter whose thread unwinds returns instead, writing
    /// nothing.
    pub(super) fn force_below(&self, lsn: Lsn) {
        let durable = || self.durable() >= lsn;
        while let Some(mut segments) = self.segments().lock_unless(self.rt(), durable) {
            if self.stop().refuse().is_err() {
                return;
            }
            if durable() {
                return;
            }
            let Some(batch) = self.log().take() else {
                return;
            };
            self.io(|d| segments.write(d, &batch));
            if segments.enters(batch.start, batch.end()) {
                self.name_forced(batch.end());
            }
            if self.stop().stopped().is_some() {
                return;
            }
            let due = self.log().forced(&batch);
            self.dirty_table().freed_durable(batch.end());
            drop(segments);
            if due {
                self.wake_checkpointer();
            }
        }
    }

    pub(super) fn log_dir(&self) -> String {
        self.segments().lock(self.rt()).dir().to_owned()
    }

    pub(super) fn close_files(&self) {
        self.io(|d| {
            self.segments().lock(self.rt()).close(d);
            d.close(self.data());
        });
    }

    /// Returns the wall-clock time of the runtime the pager runs on.
    pub fn wall(&self) -> SystemTime {
        self.rt().wall()
    }

    /// Bound what [`Pager::recycle_log`] removes by what `hook` says the archive holds.
    pub fn set_archive(&self, hook: ArchiveHook) {
        *self.archive_hook().lock(self.rt()) = Some(hook);
    }

    /// Returns the log as its segments hold it now, pinned from its first segment while the pin
    /// lives, or the path and failure of what it cannot read. Wait for a recycle under way to end
    /// first, so no pin lowers the floor it found.
    pub(crate) fn load_log(&self) -> Result<PinnedLog<'_, R>, (String, IoError)> {
        drop(self.recycling());
        let mut segments = self.segments().lock(self.rt());
        let img = self.io(|d| segments.try_load(d))?;
        let at = img.first().unwrap_or(Lsn::MIN);
        let pin = LogPin::hold(self, &mut self.log(), at);
        Ok((pin, img))
    }

    /// Change `pids` through `f` as [`Pager::update`] does, and log the commit record of
    /// transaction `xid` after the page records, in the same batch.
    ///
    /// Returns the LSN of the commit record; the commit is durable once the log is flushed past
    /// it. Fails, logging nothing, if a page is damaged.
    #[cfg(any(test, feature = "testing"))]
    pub fn commit<F>(&self, xid: u64, pids: &[Pid], f: F) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        self.resolve(self.commit_record(xid), pids, f)
    }

    /// Commit as [`Pager::commit`] does, the commit record recording `wall_nanos` and the schema
    /// version a migration of the transaction brought the database to, and each of `stamps`
    /// holding the position of the commit record, logged in the same batch before it. Latch the
    /// pages of `stamps` before those of `pids`.
    ///
    /// Panics:
    /// - A page of `stamps` does not hold the version transaction `xid` inserted at its TID, or
    ///   is a page of `pids` or of another stamp.
    pub(crate) fn commit_at<F>(
        &self,
        xid: u64,
        wall_nanos: u64,
        migrated: Option<u64>,
        pids: &[Pid],
        stamps: &[Stamp],
        f: F,
    ) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        let commit = Record::Commit {
            xid,
            wall_nanos,
            migrated,
        };
        if stamps.is_empty() {
            return self.resolve(commit, pids, f);
        }
        let stamp_pids: Vec<Pid> = stamps.iter().map(Stamp::pid).collect();
        assert!(
            stamp_pids.iter().all(|p| !pids.contains(p)),
            "a stamped page is changed beside its stamp"
        );
        // A heap's writer latches its page, then reads statuses from commit log pages.
        self.with_latched(&stamp_pids, |pager, stamped| {
            let mut stamped: Vec<Stamped<'_, '_, R>> = (stamped.iter_mut())
                .zip(stamps)
                .map(|(g, s)| {
                    let at = s.offset(g, xid);
                    (&mut **g, at)
                })
                .collect();
            pager.with_latched(pids, |pager, plain| {
                let edits = edits_by(plain.iter().map(|g| &***g), f);
                pager.apply_freeing(plain, edits, None, &mut stamped, Some(commit))
            })
        })?
    }

    /// Change `pids` through `f` and log the abort record of transaction `xid`, as
    /// [`Pager::commit`] does.
    pub fn abort<F>(&self, xid: u64, pids: &[Pid], f: F) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        self.resolve(Record::Abort { xid }, pids, f)
    }

    fn resolve<F>(&self, record: Record, pids: &[Pid], f: F) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        self.with_latched(pids, |pager, guards| {
            let edits = edits_by(guards.iter().map(|g| &***g), f);
            pager.apply(guards, edits, Some(record))
        })
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn commit_record(&self, xid: u64) -> Record {
        let wall_nanos = self
            .rt()
            .wall()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        Record::Commit {
            xid,
            wall_nanos,
            migrated: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Log;
    use crate::storage::record::Begun;
    use crate::storage::{Life, Lsn};

    #[test]
    fn each_pin_holds_the_log_from_its_lsn_until_it_is_given_back() {
        let opened = Begun {
            life: Life::from_le_bytes([1; 8]),
            prev: Life::NONE,
            ended: Lsn::MIN,
            epoch: 1,
        };
        let mut log = Log::new(512, opened, [0; 16]);
        log.checkpointed(Lsn::from_raw(100), Lsn::from_raw(100));
        log.release_session();
        assert_eq!(Lsn::from_raw(100), log.needed());
        let first = log.pin(Lsn::from_raw(40));
        let second = log.pin(Lsn::from_raw(40));
        let later = log.pin(Lsn::from_raw(60));
        assert_eq!(Lsn::from_raw(40), log.needed());
        log.unpin(first);
        assert_eq!(Lsn::from_raw(40), log.needed());
        log.unpin(second);
        assert_eq!(Lsn::from_raw(60), log.needed());
        log.unpin(later);
        assert_eq!(Lsn::from_raw(100), log.needed());
    }
}

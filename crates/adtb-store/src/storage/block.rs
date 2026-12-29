use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::arming::Unarmed;
use super::crc::crc32c_skipping;
#[cfg(test)]
use super::log::CHUNK;
use super::page::{array_at, blank};
use super::record::{self, Begun, Held, Malformed, Record};
use super::{Life, Lsn, Pid};

pub(super) const BLOCK_HEADER: usize = 56;

const CHECKSUM: usize = 32;
const FILE_ID: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlockHeader {
    lsn: Lsn,
    seq: u64,
    pub count: u32,
    pub index: u32,
    pub life: Life,
    used: u16,
    /// The id of the file this log belongs to.
    pub file_id: [u8; 16],
}

fn payload(block: usize) -> usize {
    block - BLOCK_HEADER
}

/// Returns the LSN of byte `k` of the records of a batch whose first block is at `start`.
pub(super) fn data_lsn(start: Lsn, k: usize, block: usize) -> Lsn {
    let p = payload(block);
    start.plus(((k / p) * block + BLOCK_HEADER + k % p) as u64)
}

/// Returns the blocks of a batch holding `data`, the first at `start`, padded after the last record.
///
/// Panics:
/// - `data` is empty.
pub(super) fn frame(
    start: Lsn,
    seq: u64,
    life: Life,
    file_id: &[u8; 16],
    data: &[u8],
    block: usize,
) -> Vec<u8> {
    assert!(!data.is_empty(), "a batch holds at least one record");
    let chunks: Vec<&[u8]> = data.chunks(payload(block)).collect();
    let count = u32::try_from(chunks.len()).expect("batch exceeds u32 blocks");
    let mut out = vec![0; chunks.len() * block];
    for (i, (chunk, b)) in chunks.iter().zip(out.chunks_mut(block)).enumerate() {
        let lsn = start.get() + (i * block) as u64;
        b[0..8].copy_from_slice(&lsn.to_le_bytes());
        b[8..16].copy_from_slice(&seq.to_le_bytes());
        b[16..20].copy_from_slice(&count.to_le_bytes());
        b[20..24].copy_from_slice(&(i as u32).to_le_bytes());
        b[24..32].copy_from_slice(&life.get().to_le_bytes());
        b[36..38].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
        b[FILE_ID..BLOCK_HEADER].copy_from_slice(file_id);
        b[BLOCK_HEADER..BLOCK_HEADER + chunk.len()].copy_from_slice(chunk);
        let sum = crc32c_skipping(None, b, CHECKSUM);
        b[CHECKSUM..CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BlockState<'a> {
    Zero,
    Valid(BlockHeader, &'a [u8]),
    /// A block that verifies at the LSN its header names, not at this position.
    Misplaced(BlockHeader),
    /// Neither zero nor a block that verifies, here or at the LSN its header names.
    Invalid,
}

pub(super) fn read_block(at: Lsn, b: &[u8]) -> BlockState<'_> {
    let u32_at = |i: usize| u32::from_le_bytes(array_at(b, i));
    let u64_at = |i: usize| u64::from_le_bytes(array_at(b, i));
    if u32_at(CHECKSUM) != crc32c_skipping(None, b, CHECKSUM) {
        return if blank(b) {
            BlockState::Zero
        } else {
            BlockState::Invalid
        };
    }
    let header = BlockHeader {
        lsn: Lsn::from_raw(u64_at(0)),
        seq: u64_at(8),
        count: u32_at(16),
        index: u32_at(20),
        life: Life::from_le_bytes(array_at(b, 24)),
        used: u16::from_le_bytes(array_at(b, 36)),
        file_id: array_at(b, FILE_ID),
    };
    let fits = usize::from(header.used) <= payload(b.len());
    if header.count == 0 || header.index >= header.count || !fits {
        return BlockState::Invalid;
    }
    if header.lsn != at {
        return BlockState::Misplaced(header);
    }
    BlockState::Valid(
        header,
        &b[BLOCK_HEADER..BLOCK_HEADER + usize::from(header.used)],
    )
}

/// Returns the life that wrote the block `b` and where the block ends, when it verifies and ends at
/// `end`.
pub(super) fn ends_life(b: &[u8], end: u64) -> Option<(Life, Lsn)> {
    match read_block(Lsn::MIN, b) {
        BlockState::Valid(h, _) | BlockState::Misplaced(h) => {
            let ends = h.lsn.plus(b.len() as u64);
            (ends.get() == end).then_some((h.life, ends))
        }
        BlockState::Zero | BlockState::Invalid => None,
    }
}

/// Where a log image reads its blocks from.
pub(crate) trait LogSource {
    /// Returns the block at `at` of the segment starting at `base`, `block` bytes.
    fn block(&mut self, base: u64, at: Lsn, block: usize) -> Slot;

    /// Returns the length in bytes of the run of blank blocks, `block` bytes each, from `at` in
    /// the segment starting at `base` to the first block that is not blank or the end of what the
    /// read [`LogSource::block`] makes at `at` returns.
    fn blank_run(&mut self, base: u64, at: Lsn, block: usize) -> u64;

    /// Returns the first LSN of every segment the source holds, in order.
    fn bases(&self) -> Vec<u64>;

    /// Returns the bytes the segment starting at `base` holds, 0 when the source holds none.
    fn len(&self, base: u64) -> u64;
}

/// Returns the length in bytes of the blank blocks, `block` bytes each, that `bytes` starts with.
pub(crate) fn blank_prefix(bytes: &[u8], block: usize) -> u64 {
    let blanks = bytes.chunks_exact(block).take_while(|b| blank(b)).count();
    (blanks * block) as u64
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Missing,
    Unreadable,
    Bytes(Vec<u8>),
}

/// Segments held in memory whole, zero-filled to the segment size; `None` where a read failed. A
/// blank run ends at a chunk's end, as a run read from segment files does.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct InMemory(pub BTreeMap<u64, Option<Vec<u8>>>);

#[cfg(test)]
impl LogSource for InMemory {
    fn bases(&self) -> Vec<u64> {
        self.0.keys().copied().collect()
    }

    fn len(&self, base: u64) -> u64 {
        match self.0.get(&base) {
            Some(Some(bytes)) => bytes.len() as u64,
            Some(None) => 1 << 32,
            None => 0,
        }
    }

    fn block(&mut self, base: u64, at: Lsn, block: usize) -> Slot {
        match self.0.get(&base) {
            None => Slot::Missing,
            Some(None) => Slot::Unreadable,
            Some(Some(bytes)) => {
                let off = (at.get() - base) as usize;
                Slot::Bytes(bytes[off..off + block].to_vec())
            }
        }
    }

    fn blank_run(&mut self, base: u64, at: Lsn, block: usize) -> u64 {
        match self.0.get(&base) {
            Some(Some(bytes)) => {
                let from = (at.get() - base) as usize;
                let to = bytes.len().min((from / CHUNK + 1) * CHUNK);
                blank_prefix(&bytes[from..to], block)
            }
            _ => 0,
        }
    }
}

/// The log's segments, read block by block from a source.
#[derive(Debug)]
pub(crate) struct LogImage<S> {
    block: usize,
    segment: u64,
    /// The first LSN of every segment present, in order: those the source held when read, or
    /// those of them through a floor.
    bases: Vec<u64>,
    /// The id of the file the log is read for: a block with another belongs to another file.
    file_id: [u8; 16],
    /// The page size of the file, which every page image the log holds fills.
    page_size: usize,
    /// The beginning of the last life the file header names, `None` for a log read with no file.
    named: Option<Begun>,
    source: S,
}

#[cfg(test)]
impl LogImage<InMemory> {
    pub(crate) fn in_memory(
        block: usize,
        segment: u64,
        page_size: usize,
        segments: BTreeMap<u64, Option<Vec<u8>>>,
    ) -> Self {
        LogImage::of(InMemory(segments), block, segment, [0; 16], page_size)
    }
}

/// Returns the finding of a segment file that ends at `end`, which is not its segment's end.
fn of_length(end: Lsn) -> LogFinding {
    LogFinding {
        lsn: end,
        problem: LogProblem::Length,
    }
}

impl<S: LogSource> LogImage<S> {
    /// Returns the log `source` holds, of blocks of `block` bytes in segments of `segment`, for
    /// the file `file_id` of pages of `page_size` bytes.
    pub(crate) fn of(
        source: S,
        block: usize,
        segment: u64,
        file_id: [u8; 16],
        page_size: usize,
    ) -> Self {
        LogImage {
            block,
            segment,
            bases: source.bases(),
            file_id,
            page_size,
            named: None,
            source,
        }
    }

    /// Returns this log as that of a file whose header names the last life `named` begins.
    pub(crate) fn of_file(self, named: Begun) -> Self {
        LogImage {
            named: Some(named),
            ..self
        }
    }

    /// Returns the end of the bytes the file of the segment holding `at` holds, the segment's start
    /// when it is not present, unless the file holds the block at `at` whole.
    fn ended_before(&self, at: Lsn) -> Option<Lsn> {
        let base = at.minus(at.get() % self.segment);
        let end = self.end_of(base);
        (at.plus(self.block as u64) > end).then_some(end)
    }

    fn end_of(&self, base: Lsn) -> Lsn {
        let present = self.bases.binary_search(&base.get()).is_ok();
        base.plus(if present {
            self.source.len(base.get())
        } else {
            0
        })
    }

    /// Returns the block at `at`, missing when its segment's file ends before the block does.
    pub(crate) fn slot(&mut self, at: Lsn) -> Slot {
        if self.ended_before(at).is_some() {
            return Slot::Missing;
        }
        let base = at.get() - at.get() % self.segment;
        self.source.block(base, at, self.block)
    }

    /// Returns what [`LogSource::blank_run`] returns at `at`, or where its segment's file has
    /// ended, the rest of the segment.
    pub(crate) fn blank_run(&mut self, at: Lsn) -> u64 {
        let within = at.get() % self.segment;
        if self.ended_before(at).is_some() {
            return self.segment - within;
        }
        (self.source).blank_run(at.get() - within, at, self.block)
    }

    fn starts(&self) -> Vec<Lsn> {
        self.bases.iter().map(|&b| Lsn::from_raw(b)).collect()
    }

    /// Returns a finding for each segment from the one holding `from` whose file is shorter than
    /// a segment and does not start with a blank block. A file is given its length and forced
    /// before its first batch, so a shorter one is blank unless it lost what it held.
    fn cut_short(&mut self, from: Lsn) -> Vec<LogFinding> {
        let mut out = Vec::new();
        for base in self.starts() {
            let end = self.end_of(base);
            if base.plus(self.segment) > from.max(end)
                && let Slot::Bytes(b) = self.source.block(base.get(), base, self.block)
                && !blank(&b)
            {
                out.push(of_length(end));
            }
        }
        out
    }

    /// Returns a finding for each segment whose file is longer than a segment.
    pub(super) fn overlong(&self) -> impl Iterator<Item = LogFinding> + '_ {
        (self.starts().into_iter())
            .filter(|b| self.source.len(b.get()) > self.segment)
            .map(|b| of_length(self.end_of(b)))
    }

    /// Returns the finding of the first segment file the batch holding block `h` reaches into that
    /// ends before the batch does. Every segment of a batch is whole, and named, before the batch's
    /// first block is written.
    fn reaches_past(&self, h: &BlockHeader) -> Option<LogFinding> {
        let block = self.block as u64;
        let first = h.lsn.minus(u64::from(h.index) * block);
        (0..u64::from(h.count))
            .find_map(|i| self.ended_before(first.plus(i * block)))
            .map(of_length)
    }

    /// Returns what [`LogImage::reaches_past`] does of a discarded batch holding block `h` past the
    /// end `pos` of the log, `in_segment` telling whether in the segment of it. A crash as recovery
    /// removes the segments of a discarded batch leaves some, but no block of it in that segment.
    fn discarded_past(&self, h: &BlockHeader, pos: Lsn, in_segment: bool) -> Option<LogFinding> {
        (in_segment || self.ended_before(pos).is_some())
            .then(|| self.reaches_past(h))
            .flatten()
    }

    /// Returns the first LSN of the first block at or after `from`, in the segments present.
    pub(crate) fn block_from(&self, from: Lsn) -> Option<Lsn> {
        let first = from.get().next_multiple_of(self.block as u64);
        let past = self.bases.partition_point(|b| b + self.segment <= first);
        let base = self.bases.get(past)?;
        Some(Lsn::from_raw(first.max(*base)))
    }

    pub(crate) fn first(&self) -> Option<Lsn> {
        self.bases.first().map(|&b| Lsn::from_raw(b))
    }

    /// Returns the bytes of a block.
    pub(crate) fn block(&self) -> usize {
        self.block
    }

    /// Returns the bytes of a segment.
    pub(crate) fn segment(&self) -> u64 {
        self.segment
    }

    /// Returns the id of the file the log is read for.
    pub(crate) fn file_id(&self) -> [u8; 16] {
        self.file_id
    }

    /// Returns the first LSN of every segment present, in order.
    pub(crate) fn bases(&self) -> &[u64] {
        &self.bases
    }

    /// Drop the segments that start past `floor`.
    pub(crate) fn keep_through(&mut self, floor: u64) {
        self.bases.retain(|&b| b <= floor);
    }

    /// Returns the first LSN of every segment present, in order.
    pub(crate) fn into_bases(self) -> Vec<u64> {
        self.bases
    }

    /// Returns the finding of a log that cannot be read from `at`: `Length` of the first segment
    /// from there on whose file lost what it held; else `Unreadable` at the block at
    /// `at` when the device failed its read; `Foreign` at that block when it is a valid block
    /// another file's log wrote, or else at the first such first block of a segment present;
    /// `Damaged` at `at` when there is none.
    pub(crate) fn unread_at(&mut self, at: Lsn) -> LogFinding {
        if let Some(&cut) = self.cut_short(at).first() {
            return cut;
        }
        let block = at.minus(at.get() % self.block as u64);
        if matches!(self.slot(block), Slot::Unreadable) {
            return LogFinding {
                lsn: block,
                problem: LogProblem::Unreadable,
            };
        }
        match std::iter::once(block)
            .chain(self.starts())
            .find(|&b| self.foreign(b))
        {
            Some(lsn) => LogFinding {
                lsn,
                problem: LogProblem::Foreign,
            },
            None => LogFinding {
                lsn: at,
                problem: LogProblem::Damaged,
            },
        }
    }

    fn foreign(&mut self, block: Lsn) -> bool {
        matches!(
            self.slot(block),
            Slot::Bytes(b) if matches!(
                read_block(block, &b),
                BlockState::Valid(h, _) if h.file_id != self.file_id
            )
        )
    }

    /// Returns the first LSN of the batch holding the block at `at`, if that block verifies.
    pub(crate) fn batch_start(&mut self, at: Lsn) -> Option<Lsn> {
        let block = at.minus(at.get() % self.block as u64);
        match self.slot(block) {
            Slot::Bytes(b) => match read_block(block, &b) {
                BlockState::Valid(h, _) => {
                    Some(block.minus(u64::from(h.index) * self.block as u64))
                }
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Batch {
    start: Lsn,
    seq: u64,
    life: Life,
    /// The record that begins `life`, when it is the batch's first.
    opened: Option<Begun>,
    /// The checksum of each of its blocks.
    sums: Vec<u32>,
    /// Whole records once `accept` builds the batch, and never changed after.
    data: Vec<u8>,
    /// The page size of the file the log belongs to.
    page_size: usize,
    /// Whether every record of the batch decodes.
    decodes: bool,
}

impl Batch {
    pub(crate) fn start(&self) -> Lsn {
        self.start
    }

    pub(crate) fn end(&self, block: usize) -> Lsn {
        self.start.plus((self.sums.len() * block) as u64)
    }

    pub(super) fn life(&self) -> Life {
        self.life
    }

    /// Returns each record of the batch with its LSN, decoding each as it is reached.
    ///
    /// Postconditions: a batch some record of which does not decode yields `Err` alone, and a
    /// record that fails to decode again yields `Err` and ends the records.
    pub(crate) fn records(
        &self,
        block: usize,
    ) -> impl Iterator<Item = Result<(Lsn, Record), Malformed>> + '_ {
        self.read(block)
    }

    /// Returns each record as [`Batch::records`] does, without the bytes of pages it holds.
    pub(super) fn outlines(
        &self,
        block: usize,
    ) -> impl Iterator<Item = Result<(Lsn, Record<()>), Malformed>> + '_ {
        self.read(block)
    }

    fn read<'b, B: Held + 'b>(
        &'b self,
        block: usize,
    ) -> impl Iterator<Item = Result<(Lsn, Record<B>), Malformed>> + 'b {
        let mut k = if self.decodes { 0 } else { self.data.len() };
        let undecoded = (!self.decodes).then_some(Err(Malformed));
        undecoded.into_iter().chain(std::iter::from_fn(move || {
            let rest = self.data.get(k..).filter(|rest| !rest.is_empty())?;
            let next = record::decode(rest, self.page_size);
            let at = data_lsn(self.start, k, block);
            k = next.as_ref().map_or(self.data.len(), |(_, n)| k + n);
            Some(next.map(|(record, _)| (at, record)))
        }))
    }

    /// Returns the blocks of this batch holding only its records up to the one at `last`, framed
    /// for the file `file_id` as the log wrote them, and where they end the batch's life: the end
    /// of the blocks or, when that drops a record, the LSN after `last`. `None` when no record starts
    /// at `last`.
    pub(crate) fn cut_after(
        &self,
        last: Lsn,
        block: usize,
        file_id: &[u8; 16],
    ) -> Option<(Vec<u8>, Lsn)> {
        let mut k = 0;
        while k < self.data.len() {
            let (_, n) = record::decode::<()>(&self.data[k..], self.page_size).ok()?;
            if data_lsn(self.start, k, block) == last {
                let data = &self.data[..k + n];
                let blocks = frame(self.start, self.seq, self.life, file_id, data, block);
                let end = self.start.plus(blocks.len() as u64);
                let dropped = k + n < self.data.len();
                return Some((blocks, if dropped { last.next() } else { end }));
            }
            k += n;
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogProblem {
    /// A block neither zero nor valid where it lies. Past the end of the log recovery cannot
    /// tell one holding no misplaced block of its log from a torn block of the discarded batch,
    /// and only `verify` reports it.
    Damaged,
    /// A valid block of an older batch past the end of the log.
    Stale,
    /// The log continues past a batch that is not accepted.
    Gap,
    Unreadable,
    /// An accepted batch whose records do not decode.
    Malformed,
    /// A valid block another file's log wrote.
    Foreign,
    /// A block of an accepted batch that recovery read again and got other bytes of.
    Changed,
    /// A segment file that holds bytes, or that a batch of the log reaches into, and is not as long
    /// as the file header says. The finding's LSN is that of the file's end.
    Length,
    /// The log ends at the finding's LSN, below `forced`, to which the file header says it was
    /// forced.
    Lost {
        forced: Lsn,
    },
    /// A block of life `found`, which is not of the file's history: its log ends in life `ours`.
    OtherLife {
        ours: Life,
        found: Life,
    },
    /// Page `pid` carried LSN `page`, on the page or as a record's previous LSN, which no retained
    /// record wrote, past the finding's LSN: the last record the log holds for the page before it
    /// or, with none, the end of the log recovery kept. The log lost the record that wrote it.
    Unlogged {
        pid: Pid,
        page: Lsn,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LogFinding {
    pub lsn: Lsn,
    pub problem: LogProblem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// Stop at the first batch not accepted; a gap after it is fatal.
    Recovery,
    /// Report a gap and continue at the next batch found after it.
    Verify,
    /// As [`Mode::Verify`], reading nothing past the first batch not accepted at or past an LSN.
    Before(Lsn),
}

#[derive(Debug)]
pub(super) struct Scan {
    /// The first LSN of the first batch accepted, if any.
    pub first: Option<Lsn>,
    /// The number of batches accepted.
    pub batches: usize,
    /// The LSN after the last batch accepted before the first gap.
    pub end: Lsn,
    /// The sequence number and the life of the last of them.
    pub last: Option<(u64, Life)>,
    /// The LSN and first record of each batch before the first gap that begins a life.
    pub opened: Vec<(Lsn, Begun)>,
    pub findings: Vec<LogFinding>,
    /// The first finding that stops recovery.
    pub fatal: Option<LogFinding>,
    /// The number of gaps a verify scan continued past.
    pub resumed: usize,
    unread_stop: Option<Lsn>,
    /// The last block at or past [`Scan::end`] in its segment that holds a byte other than zero.
    pub used: Option<Lsn>,
}

impl Scan {
    fn begin(from: Lsn) -> Self {
        Scan {
            first: None,
            batches: 0,
            end: from,
            last: None,
            opened: Vec::new(),
            findings: Vec::new(),
            fatal: None,
            resumed: 0,
            unread_stop: None,
            used: None,
        }
    }

    /// Returns whether `life` is one the scan accepted a batch of or one before it.
    fn holds(&self, life: Life) -> bool {
        self.last.is_some_and(|(_, last)| last == life)
            || (self.opened.iter()).any(|(_, o)| o.life == life || o.prev == life)
    }

    /// Returns whether recovery of `img` past the batches accepted takes `life` for one of another
    /// history.
    fn is_foreign_life<S>(&self, img: &LogImage<S>, mode: Mode, life: Life) -> bool {
        let named = img.named.is_some_and(|n| [n.life, n.prev].contains(&life));
        mode == Mode::Recovery && !named && !self.holds(life)
    }

    /// Add the finding of a block at `at` of the life `found`, of another history, unless one of
    /// that life is there.
    fn found_life(&mut self, at: Lsn, found: Life) {
        let ours = self.last.map_or(Life::NONE, |(_, life)| life);
        let problem = LogProblem::OtherLife { ours, found };
        if !self.findings.iter().any(|f| f.problem == problem) {
            self.findings.push(LogFinding { lsn: at, problem });
        }
    }

    /// Returns the block of the batch at [`Scan::end`] the device failed to read, when that
    /// stopped the scan.
    pub(super) fn unread_stop(&self) -> Option<Lsn> {
        self.unread_stop
    }
}

/// Returns the batch whose first block is at `start`, if it is whole and verifies.
pub(crate) fn batch_at<S: LogSource>(img: &mut LogImage<S>, start: Lsn) -> Option<Batch> {
    accept(img, start, None, None).ok()
}

/// Why no batch is accepted, with the block that decides it.
enum Refusal {
    Unreadable(Lsn),
    NotAccepted(Lsn),
}

/// Returns the batch whose first block is at `pos`, if it is whole and verifies; with `sums`, only
/// if each of its blocks also has the checksum there. After `prev`, the sequence number and life of
/// the batch before, only if it is one more in sequence and of that life, or begins the life after
/// it, which the last the file header names has not.
fn accept<S: LogSource>(
    img: &mut LogImage<S>,
    pos: Lsn,
    prev: Option<(u64, Life)>,
    sums: Option<&[u32]>,
) -> Result<Batch, Refusal> {
    let block = img.block as u64;
    let mut read = Vec::new();
    let mut same = |b: &[u8]| {
        let sum = u32::from_le_bytes(array_at(b, CHECKSUM));
        read.push(sum);
        sums.is_none_or(|sums| sums.get(read.len() - 1) == Some(&sum))
    };
    let first_block = match img.slot(pos) {
        Slot::Bytes(b) => b,
        Slot::Missing => return Err(Refusal::NotAccepted(pos)),
        Slot::Unreadable => return Err(Refusal::Unreadable(pos)),
    };
    let first = match read_block(pos, &first_block) {
        BlockState::Valid(h, data) if same(&first_block) => (h, data),
        _ => return Err(Refusal::NotAccepted(pos)),
    };
    let (h0, d0) = first;
    if h0.file_id != img.file_id || h0.index != 0 || prev.is_some_and(|(p, _)| h0.seq != p + 1) {
        return Err(Refusal::NotAccepted(pos));
    }
    let full = payload(img.block);
    let mut data = d0.to_vec();
    let mut last_used = usize::from(h0.used);
    for i in 1..h0.count {
        let at = pos.plus(u64::from(i) * block);
        let bytes = match img.slot(at) {
            Slot::Bytes(b) => b,
            Slot::Missing => return Err(Refusal::NotAccepted(at)),
            Slot::Unreadable => return Err(Refusal::Unreadable(at)),
        };
        let BlockState::Valid(h, d) = read_block(at, &bytes) else {
            return Err(Refusal::NotAccepted(at));
        };
        let agrees = h.seq == h0.seq
            && h.count == h0.count
            && h.life == h0.life
            && h.file_id == h0.file_id
            && h.index == i
            && same(&bytes);
        if !agrees || last_used != full {
            return Err(Refusal::NotAccepted(at));
        }
        data.extend_from_slice(d);
        last_used = usize::from(h.used);
    }
    if last_used == 0 {
        return Err(Refusal::NotAccepted(pos));
    }
    let opened = match record::decode::<()>(&data, img.page_size) {
        Ok((Record::Opened(o), _)) if o.life == h0.life => Some(o),
        _ => None,
    };
    let follows = |(_, life): (u64, Life)| {
        let last = img.named.is_some_and(|n| n.life == life);
        h0.life == life || (!last && opened.is_some_and(|o| o.prev == life))
    };
    if !prev.is_none_or(follows) {
        return Err(Refusal::NotAccepted(pos));
    }
    Ok(Batch {
        start: pos,
        seq: h0.seq,
        life: h0.life,
        opened,
        sums: read,
        decodes: decodes(&data, img.page_size),
        data,
        page_size: img.page_size,
    })
}

/// Returns whether `data` is a run of whole records of a file of pages of `page_size` bytes,
/// holding one decoded record at a time.
fn decodes(data: &[u8], page_size: usize) -> bool {
    let mut k = 0;
    while k < data.len() {
        match record::decode::<()>(&data[k..], page_size) {
            Ok((_, n)) => k += n,
            Err(Malformed) => return false,
        }
    }
    true
}

/// The least sector a device writes: a misdirected write lands at a multiple of it.
const LEAST_SECTOR: usize = 512;

/// Returns a gap at `end` when a block of `img`'s own log written for a position at or past `end`
/// starts at the block at `at`, or at a sector inside it, which then holds neither zero nor a
/// valid block. Returns the block the device failed to read when that read decides it.
fn landed_at<S: LogSource>(img: &mut LogImage<S>, at: Lsn, end: Lsn) -> Option<LogFinding> {
    let file_id = img.file_id;
    let forced_past = |h: BlockHeader| {
        (h.file_id == file_id && h.lsn >= end).then_some(LogFinding {
            lsn: end,
            problem: LogProblem::Gap,
        })
    };
    let unread = |lsn| {
        Some(LogFinding {
            lsn,
            problem: LogProblem::Unreadable,
        })
    };
    let mut b = match img.slot(at) {
        Slot::Bytes(b) => b,
        Slot::Unreadable => return unread(at),
        Slot::Missing => return None,
    };
    match read_block(at, &b) {
        BlockState::Misplaced(h) => return forced_past(h),
        BlockState::Invalid => {}
        BlockState::Zero | BlockState::Valid(..) => return None,
    }
    let next = at.plus(img.block as u64);
    let next = match img.slot(next) {
        Slot::Bytes(b) => b,
        Slot::Unreadable => return unread(next),
        Slot::Missing => return None,
    };
    b.extend_from_slice(&next);
    (LEAST_SECTOR..img.block)
        .step_by(LEAST_SECTOR)
        .find_map(
            |k| match read_block(at.plus(k as u64), &b[k..k + img.block]) {
                BlockState::Misplaced(h) => forced_past(h),
                _ => None,
            },
        )
}

/// Returns a gap at `end` when a block of the segment holding `end`, below `from`, was written
/// for a position at or past `end`: a batch lost to a misdirected write lies in its own segment.
/// Returns the first block there the device failed to read, when no gap precedes it.
fn misplaced_below<S: LogSource>(img: &mut LogImage<S>, from: Lsn, end: Lsn) -> Option<LogFinding> {
    let base = end.get() - end.get() % img.segment;
    let below = from.get().min(base + img.segment);
    let mut next = img.block_from(Lsn::from_raw(base));
    while let Some(at) = next.filter(|at| at.get() < below) {
        if let Some(found) = landed_at(img, at, end) {
            return Some(found);
        }
        next = img.block_from(at.plus(img.block as u64));
    }
    None
}

/// The log recovery replays: an image and what recovery's own scan of it accepted.
#[derive(Debug)]
pub(super) struct Accepted<S> {
    img: LogImage<S>,
    from: Lsn,
    scan: Scan,
    /// The checksum of each block of the batches accepted, in order.
    sums: Vec<u32>,
}

impl<S: LogSource> Accepted<S> {
    /// Scan `img` for recovery from the batch starting at `from`. Fail with the finding that
    /// stops recovery.
    pub(super) fn scan(mut img: LogImage<S>, from: Lsn) -> Result<Self, LogFinding> {
        let mut sums = Vec::new();
        let scan = scan(&mut img, from, Mode::Recovery, |batch, _| {
            sums.extend_from_slice(&batch.sums);
        });
        match (scan.fatal).or_else(|| misplaced_below(&mut img, from, scan.end)) {
            Some(stop) => Err(stop),
            None => Ok(Accepted {
                img,
                from,
                scan,
                sums,
            }),
        }
    }

    pub(super) fn found(&self) -> &Scan {
        &self.scan
    }

    pub(super) fn into_findings(self) -> Vec<LogFinding> {
        self.scan.findings
    }

    pub(super) fn image(&self) -> &LogImage<S> {
        &self.img
    }

    /// Returns each life a block below the first batch accepted is of, but that batch's, with the
    /// LSN of the lowest.
    pub(super) fn lives_below(&mut self) -> BTreeMap<Life, Lsn> {
        let mut lives = BTreeMap::new();
        let mut next = self.img.first();
        while let Some(at) = next.filter(|&at| at < self.from) {
            if let Slot::Bytes(b) = self.img.slot(at)
                && let BlockState::Valid(h, _) = read_block(at, &b)
                && h.file_id == self.img.file_id
            {
                lives.entry(h.life).or_insert(at);
            }
            next = self.img.block_from(at.plus(self.img.block as u64));
        }
        if let Some(first) = batch_at(&mut self.img, self.from) {
            lives.remove(&first.life);
        }
        lives
    }

    /// Read each batch accepted again and give it to `visit`. Fail at the first block the device
    /// fails or gives other bytes of, giving `visit` no batch from the one holding it on.
    pub(super) fn each_batch(&mut self, mut visit: impl FnMut(&Batch)) -> Result<(), LogFinding> {
        let (mut pos, mut prev) = (self.from, None);
        let mut sums = self.sums.as_slice();
        while !sums.is_empty() {
            let batch = accept(&mut self.img, pos, prev, Some(sums)).map_err(|r| match r {
                Refusal::Unreadable(lsn) => LogFinding {
                    lsn,
                    problem: LogProblem::Unreadable,
                },
                Refusal::NotAccepted(lsn) => LogFinding {
                    lsn,
                    problem: LogProblem::Changed,
                },
            })?;
            pos = batch.end(self.img.block);
            prev = Some((batch.seq, batch.life));
            sums = &sums[batch.sums.len()..];
            visit(&batch);
        }
        Ok(())
    }
}

/// Read the batches of `img` from the batch starting at `from`, and classify what lies past them.
///
/// Each accepted batch goes to `visit` as it is read, with whether it is the first after a gap,
/// so the scan holds one batch at a time.
pub(super) fn scan<S: LogSource>(
    img: &mut LogImage<S>,
    from: Lsn,
    mode: Mode,
    mut visit: impl FnMut(&Batch, bool),
) -> Scan {
    let mut out = Scan::begin(from);
    let mut after_gap = false;
    let mut pos = from;
    let mut prev = None;
    let mut gapped = false;
    let blank_is_zero = read_block(from, &vec![0; img.block]) == BlockState::Zero;
    loop {
        loop {
            match accept(img, pos, prev, None) {
                Ok(b) => {
                    pos = b.end(img.block);
                    prev = Some((b.seq, b.life));
                    out.opened
                        .extend(b.opened.filter(|_| !gapped).map(|o| (b.start, o)));
                    if !b.decodes {
                        out.findings.push(LogFinding {
                            lsn: b.start,
                            problem: LogProblem::Malformed,
                        });
                    }
                    out.first.get_or_insert(b.start);
                    out.batches += 1;
                    visit(&b, std::mem::take(&mut after_gap));
                }
                Err(Refusal::Unreadable(at)) => {
                    out.findings.push(LogFinding {
                        lsn: at,
                        problem: LogProblem::Unreadable,
                    });
                    if !gapped {
                        out.unread_stop = Some(at);
                    }
                    break;
                }
                Err(Refusal::NotAccepted(_)) => break,
            }
        }
        if !gapped {
            out.end = pos;
            out.last = prev;
        }
        if matches!(mode, Mode::Before(end) if pos >= end) {
            break;
        }
        let mut resume = None;
        let mut next = img.block_from(pos);
        let mut unread = false;
        while let Some(at) = next {
            if blank_is_zero {
                let run = img.blank_run(at);
                if run > 0 {
                    next = img.block_from(at.plus(run));
                    unread = false;
                    continue;
                }
            }
            next = img.block_from(at.plus(img.block as u64));
            let slot = img.slot(at);
            let in_segment = at.get() / img.segment == pos.get() / img.segment;
            if let Slot::Bytes(b) = &slot
                && !gapped
                && in_segment
                && !blank(b)
            {
                out.used = Some(at);
            }
            // One finding names the first block of each run the device failed to read.
            let after_unread = std::mem::replace(&mut unread, slot == Slot::Unreadable);
            match slot {
                Slot::Missing => {}
                Slot::Unreadable if after_unread => {}
                Slot::Unreadable => out.findings.push(LogFinding {
                    lsn: at,
                    problem: LogProblem::Unreadable,
                }),
                Slot::Bytes(b) => match read_block(at, &b) {
                    BlockState::Zero => {}
                    BlockState::Invalid | BlockState::Misplaced(_) if mode == Mode::Recovery => {
                        out.findings.extend(landed_at(img, at, pos));
                    }
                    BlockState::Invalid | BlockState::Misplaced(_) => {
                        out.findings.push(LogFinding {
                            lsn: at,
                            problem: LogProblem::Damaged,
                        });
                    }
                    BlockState::Valid(h, _) if h.file_id != img.file_id => {
                        out.findings.push(LogFinding {
                            lsn: at,
                            problem: LogProblem::Foreign,
                        });
                    }
                    BlockState::Valid(h, _) if out.is_foreign_life(img, mode, h.life) => {
                        out.found_life(at, h.life);
                    }
                    BlockState::Valid(h, _) => match prev.map(|(p, _)| p) {
                        Some(p) if h.seq <= p => out.findings.push(LogFinding {
                            lsn: at,
                            problem: LogProblem::Stale,
                        }),
                        Some(p) if h.seq == p + 1 => {
                            out.findings.extend(img.discarded_past(&h, pos, in_segment));
                        }
                        _ => {
                            if !out
                                .findings
                                .iter()
                                .any(|f| f.problem == LogProblem::Gap && f.lsn == pos)
                            {
                                out.findings.push(LogFinding {
                                    lsn: pos,
                                    problem: LogProblem::Gap,
                                });
                            }
                            if mode != Mode::Recovery && h.index == 0 && at > pos {
                                resume = Some(at);
                                break;
                            }
                        }
                    },
                },
            }
        }
        match resume {
            Some(at) => {
                gapped = true;
                pos = at;
                prev = None;
                out.resumed += 1;
                after_gap = true;
            }
            None => break,
        }
    }
    out.findings.extend(img.cut_short(from));
    out.findings.sort();
    out.findings.dedup();
    if mode == Mode::Recovery {
        out.fatal = fatal(&out.findings);
    }
    out
}

/// Returns the finding of `findings` that stops recovery: a file cut short before what follows
/// from it, then the lowest, and at one LSN a foreign block before the gap it opens. Another life
/// comes last: past a gap, a life the log held is not told from one it did not.
fn fatal(findings: &[LogFinding]) -> Option<LogFinding> {
    let stops = |f: &&LogFinding| {
        matches!(
            f.problem,
            LogProblem::Gap
                | LogProblem::Length
                | LogProblem::Unreadable
                | LogProblem::Malformed
                | LogProblem::Foreign
                | LogProblem::OtherLife { .. }
        )
    };
    (findings.iter().filter(stops).copied()).min_by_key(|f| {
        (
            f.problem != LogProblem::Length,
            matches!(f.problem, LogProblem::OtherLife { .. }),
            f.lsn,
            f.problem != LogProblem::Foreign,
        )
    })
}

/// What a stretch of the log says of the commit log's status pages.
#[derive(Debug, Default)]
pub struct Resolutions {
    pub commits: BTreeSet<u64>,
    /// The LSN before each record of the pages asked of, with the page.
    pub continued: BTreeSet<(Pid, Lsn)>,
}

/// Returns the transaction of every commit record of `img` from the batch holding
/// `since`, or from its first whole batch when that batch begins before its first segment, and
/// what each record there of one of `pages` continues from.
///
/// Fail with the first block before `end` the device cannot read, or else with the LSN of the
/// first damage before `end`: a batch that does not decode, or a block missing.
pub(super) fn resolutions_from<S: LogSource>(
    img: &mut LogImage<S>,
    since: Lsn,
    end: Lsn,
    pages: &BTreeSet<Pid>,
) -> Result<Resolutions, Unsettled> {
    let base = img.first().ok_or(Unsettled::At(since))?;
    let from = match (since >= base).then(|| img.batch_start(since)) {
        Some(None) => {
            let block = since.minus(since.get() % img.block as u64);
            return Err(match img.slot(block) {
                Slot::Unreadable => Unsettled::Unread(Unarmed::LogBlock(block)),
                _ => Unsettled::At(since),
            });
        }
        Some(Some(at)) if at >= base => at,
        _ => img.first_batch().ok_or(Unsettled::At(since))?,
    };
    let block = img.block;
    let mut out = Resolutions::default();
    let mut broken = None;
    let s = scan(img, from, Mode::Before(end), |batch, _| {
        for record in batch.records(block) {
            let Ok((_, record)) = record else {
                broken = broken.or(Some(batch.start));
                break;
            };
            if let Record::Commit { xid, .. } = record {
                out.commits.insert(xid);
            } else if let Some(at) = record.page().filter(|at| pages.contains(&at.0)) {
                out.continued.insert(at);
            }
        }
    });
    let before = || s.findings.iter().filter(|f| f.lsn < end);
    if let Some(f) = before().find(|f| f.problem == LogProblem::Unreadable) {
        return Err(Unsettled::Unread(Unarmed::LogBlock(f.lsn)));
    }
    let undecoded = before()
        .filter(|f| f.problem == LogProblem::Malformed)
        .map(|f| f.lsn);
    let short = (s.end < end).then_some(s.end);
    match undecoded.chain(short).chain(broken).min() {
        Some(at) => Err(Unsettled::At(at)),
        None => Ok(out),
    }
}

/// Why the retained log settles nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unsettled {
    /// The device failed a read of the log.
    Unread(Unarmed),
    /// The log cannot prove a record from this LSN.
    At(Lsn),
}

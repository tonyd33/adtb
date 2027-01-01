//! Simulate storage: sectors, in-flight writes, torn writes and injected faults.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::ops::Range;

use adtb_sys::runtime::{
    AlignedBuf, AllocateFate, Done, Faults, ForceFate, IoError, Landing, ReadFate, WriteFate,
    decide_allocate, decide_force, decide_moved, decide_read, decide_unforced, decide_write,
};

use crate::Trace;
use crate::rng::Rng;

use sparse::Sparse;

pub(crate) type Ino = usize;

/// The bytes of one write. A run of zeros is held by its length.
#[derive(Clone, Debug)]
enum Payload {
    Bytes(Vec<u8>),
    Zeros(usize),
}

impl Payload {
    fn len(&self) -> usize {
        match self {
            Payload::Bytes(data) => data.len(),
            Payload::Zeros(len) => *len,
        }
    }

    /// Store the whole payload at `offset`.
    fn land(&self, bytes: &mut Sparse, offset: u64) {
        self.land_part(bytes, offset, 0..self.len());
    }

    /// Store `part` of the payload where it falls when the whole payload starts at `offset`.
    fn land_part(&self, bytes: &mut Sparse, offset: u64, part: Range<usize>) {
        let at = (offset + part.start as u64) as usize;
        match self {
            Payload::Bytes(data) => bytes.put(at, &data[part]),
            Payload::Zeros(_) => bytes.put_zeros(at, part.len()),
        }
    }
}

#[derive(Debug)]
struct Unsynced {
    seq: u64,
    offset: u64,
    data: Payload,
    /// What a crash leaves of the write, when planned.
    landing: Option<Landing>,
}

#[derive(Debug, Default)]
struct Inode {
    visible: Sparse,
    durable: Sparse,
    unsynced: Vec<Unsynced>,
    bad: BTreeSet<u64>,
}

#[derive(Debug)]
enum NameOp {
    Create(String, Ino),
    Remove(String),
    MakeDir(String),
    RemoveDir(String),
    /// A rename, and the directories whose force it still waits for.
    Rename(String, String, BTreeSet<String>),
}

impl NameOp {
    fn path(&self) -> &str {
        match self {
            NameOp::Create(p, _)
            | NameOp::Remove(p)
            | NameOp::MakeDir(p)
            | NameOp::RemoveDir(p)
            | NameOp::Rename(_, p, _) => p,
        }
    }
}

/// Move the entry `from`, and all under it, to `to`, replacing what `to` holds.
fn move_entry(
    names: &mut BTreeMap<String, Ino>,
    dirs: &mut BTreeSet<String>,
    from: &str,
    to: &str,
) {
    let under = format!("{from}/");
    let moved = |p: &str| {
        if p == from {
            Some(to.to_owned())
        } else {
            p.strip_prefix(&under).map(|rest| format!("{to}/{rest}"))
        }
    };
    dirs.remove(to);
    names.remove(to);
    *names = std::mem::take(names)
        .into_iter()
        .map(|(p, ino)| (moved(&p).unwrap_or(p), ino))
        .collect();
    *dirs = std::mem::take(dirs)
        .into_iter()
        .map(|p| moved(&p).unwrap_or(p))
        .collect();
}

/// A write the crash finds still in flight.
pub(crate) struct InFlight {
    pub(crate) ino: Ino,
    pub(crate) offset: u64,
    pub(crate) data: Vec<u8>,
}

#[derive(Debug, Default)]
pub(crate) struct Disk {
    inodes: Vec<Inode>,
    names: BTreeMap<String, Ino>,
    durable_names: BTreeMap<String, Ino>,
    dirs: BTreeSet<String>,
    durable_dirs: BTreeSet<String>,
    pending_names: Vec<(u64, NameOp)>,
    seq: u64,
    recording: Option<Recording>,
}

#[derive(Clone, Debug)]
enum Event {
    Write {
        ino: Ino,
        offset: u64,
        data: Payload,
        seq: u64,
    },
    Create {
        path: String,
        ino: Ino,
        seq: u64,
    },
    Remove {
        path: String,
        seq: u64,
    },
    MakeDir {
        path: String,
        seq: u64,
    },
    RemoveDir {
        path: String,
        seq: u64,
    },
    Rename {
        from: String,
        to: String,
        seq: u64,
    },
    Sync {
        ino: Ino,
        upto: u64,
    },
    SyncDir {
        dir: String,
        upto: u64,
    },
}

/// The stream of writes, name changes and forces that reached the device, from a durable base.
#[derive(Clone, Debug, Default)]
pub struct Recording {
    base_inodes: Vec<Sparse>,
    base_names: BTreeMap<String, Ino>,
    base_dirs: BTreeSet<String>,
    events: Vec<Event>,
}

pub(crate) struct Ctx<'a> {
    pub(crate) rng: &'a mut Rng,
    pub(crate) faults: &'a Faults,
    pub(crate) trace: &'a mut Trace,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn dir_exists(dirs: &BTreeSet<String>, dir: &str) -> bool {
    dir.is_empty() || dirs.contains(dir)
}

/// Keep only the directories and files whose every ancestor directory is kept.
fn prune(dirs: &mut BTreeSet<String>, names: &mut BTreeMap<String, Ino>) {
    let mut kept = BTreeSet::new();
    for d in std::mem::take(dirs) {
        if dir_exists(&kept, parent(&d)) {
            kept.insert(d);
        }
    }
    names.retain(|p, _| dir_exists(&kept, parent(p)));
    *dirs = kept;
}

impl Disk {
    pub(crate) fn from_files(files: BTreeMap<String, Vec<u8>>) -> Disk {
        let mut disk = Disk::default();
        for (path, bytes) in files {
            disk.place(path, bytes);
        }
        disk
    }

    /// Make the directory `dir` and those above it, every name forced.
    pub(crate) fn place_dir(&mut self, mut dir: &str) {
        while !dir.is_empty() {
            self.dirs.insert(dir.to_owned());
            self.durable_dirs.insert(dir.to_owned());
            dir = parent(dir);
        }
    }

    /// Put a file of `bytes` at `path`, its directories made, every byte and name forced.
    pub(crate) fn place(&mut self, path: String, bytes: Vec<u8>) {
        self.place_dir(parent(&path));
        self.names.insert(path.clone(), self.inodes.len());
        self.durable_names.insert(path, self.inodes.len());
        let bytes = Sparse::from(bytes);
        self.inodes.push(Inode {
            visible: bytes.clone(),
            durable: bytes,
            ..Inode::default()
        });
    }

    /// Start recording, taking every write and name change so far as forced.
    pub(crate) fn record(&mut self) {
        self.recording = Some(Recording {
            base_inodes: self.inodes.iter().map(|i| i.visible.clone()).collect(),
            base_names: self.names.clone(),
            base_dirs: self.dirs.clone(),
            events: Vec::new(),
        });
    }

    pub(crate) fn recording(&self) -> Option<&Recording> {
        self.recording.as_ref()
    }

    fn note(&mut self, event: Event) {
        if let Some(r) = &mut self.recording {
            r.events.push(event);
        }
    }

    fn path_of(&self, ino: Ino) -> String {
        self.names
            .iter()
            .chain(&self.durable_names)
            .find(|(_, i)| **i == ino)
            .map_or_else(String::new, |(p, _)| p.clone())
    }

    /// Returns the sequence number the next completed write or name change gets.
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.files_where(&|_| true)
    }

    pub(crate) fn files_where(&self, keep: &dyn Fn(&str) -> bool) -> BTreeMap<String, Vec<u8>> {
        self.names
            .iter()
            .filter(|(path, _)| keep(path))
            .map(|(path, &ino)| (path.clone(), self.inodes[ino].visible.to_vec()))
            .collect()
    }

    pub(crate) fn is_dir(&self, path: &str) -> bool {
        dir_exists(&self.dirs, path)
    }

    pub(crate) fn dirs(&self) -> BTreeSet<String> {
        self.dirs.clone()
    }

    pub(crate) fn open(&mut self, path: &str, create: bool) -> Result<(Ino, u64), IoError> {
        if let Some(&ino) = self.names.get(path) {
            return Ok((ino, self.inodes[ino].visible.len() as u64));
        }
        self.below_a_file(parent(path))?;
        if !create || !dir_exists(&self.dirs, parent(path)) {
            return Err(IoError::NotFound);
        }
        let ino = self.inodes.len();
        self.inodes.push(Inode::default());
        self.names.insert(path.to_owned(), ino);
        self.pending_names
            .push((self.seq, NameOp::Create(path.to_owned(), ino)));
        self.note(Event::Create {
            path: path.to_owned(),
            ino,
            seq: self.seq,
        });
        self.seq += 1;
        Ok((ino, 0))
    }

    pub(crate) fn create_new(&mut self, path: &str) -> Result<(Ino, u64), IoError> {
        if self.names.contains_key(path) || self.dirs.contains(path) {
            return Err(IoError::Exists);
        }
        self.open(path, true)
    }

    pub(crate) fn remove_dir(&mut self, path: &str) -> Result<(), IoError> {
        if self.names.contains_key(path) {
            return Err(IoError::NotADirectory);
        }
        self.below_a_file(parent(path))?;
        if !self.dirs.contains(path) {
            return Err(IoError::NotFound);
        }
        let holds = |p: &String| parent(p) == path;
        if self.names.keys().any(holds) || self.dirs.iter().any(holds) {
            return Err(IoError::Failed);
        }
        self.dirs.remove(path);
        self.pending_names
            .push((self.seq, NameOp::RemoveDir(path.to_owned())));
        self.note(Event::RemoveDir {
            path: path.to_owned(),
            seq: self.seq,
        });
        self.seq += 1;
        Ok(())
    }

    /// Remove the name `path` and return the inode it named.
    pub(crate) fn remove(&mut self, path: &str) -> Result<Ino, IoError> {
        if self.dirs.contains(path) {
            return Err(IoError::Failed);
        }
        self.below_a_file(parent(path))?;
        let Some(ino) = self.names.remove(path) else {
            return Err(IoError::NotFound);
        };
        self.pending_names
            .push((self.seq, NameOp::Remove(path.to_owned())));
        self.note(Event::Remove {
            path: path.to_owned(),
            seq: self.seq,
        });
        self.seq += 1;
        Ok(ino)
    }

    /// Drop the bytes of `ino` when no name holds it: its visible bytes and its unforced
    /// writes, which a crash that gives it back its name then finds lost.
    ///
    /// Preconditions:
    /// - No handle holds `ino` open.
    pub(crate) fn release(&mut self, ino: Ino) {
        if !self.names.values().any(|&i| i == ino) {
            let inode = &mut self.inodes[ino];
            inode.visible = Sparse::default();
            inode.unsynced = Vec::new();
        }
    }

    pub(crate) fn rename(&mut self, from: &str, to: &str, replace: bool) -> Result<(), IoError> {
        self.below_a_file(parent(from))?;
        self.below_a_file(parent(to))?;
        let from_is_dir = self.dirs.contains(from);
        if !from_is_dir && !self.names.contains_key(from) || !dir_exists(&self.dirs, parent(to)) {
            return Err(IoError::NotFound);
        }
        if from_is_dir && to.starts_with(&format!("{from}/")) {
            return Err(IoError::Failed);
        }
        let to_is_file = self.names.contains_key(to);
        let to_is_dir = self.dirs.contains(to);
        let holds = |p: &String| parent(p) == to;
        let allowed = if from_is_dir {
            !to_is_file && !self.names.keys().any(holds) && !self.dirs.iter().any(holds)
        } else {
            !to_is_dir && (!to_is_file || replace)
        };
        if !allowed {
            return Err(IoError::Exists);
        }
        move_entry(&mut self.names, &mut self.dirs, from, to);
        let waiting = [parent(from), parent(to)].map(str::to_owned).into();
        self.pending_names.push((
            self.seq,
            NameOp::Rename(from.to_owned(), to.to_owned(), waiting),
        ));
        self.note(Event::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            seq: self.seq,
        });
        self.seq += 1;
        Ok(())
    }

    /// Returns whether this call made the directory.
    pub(crate) fn create_dir(&mut self, dir: &str) -> Result<bool, IoError> {
        if self.names.contains_key(dir) {
            return Err(IoError::Exists);
        }
        if dir_exists(&self.dirs, dir) {
            return Ok(false);
        }
        self.below_a_file(dir)?;
        if !dir_exists(&self.dirs, parent(dir)) {
            return Err(IoError::NotFound);
        }
        self.dirs.insert(dir.to_owned());
        self.pending_names
            .push((self.seq, NameOp::MakeDir(dir.to_owned())));
        self.note(Event::MakeDir {
            path: dir.to_owned(),
            seq: self.seq,
        });
        self.seq += 1;
        Ok(true)
    }

    /// Fail when `path` or a directory above it names a file.
    fn below_a_file(&self, path: &str) -> Result<(), IoError> {
        let mut at = path;
        while !at.is_empty() {
            if self.names.contains_key(at) {
                return Err(IoError::NotADirectory);
            }
            at = parent(at);
        }
        Ok(())
    }

    pub(crate) fn size(&self, ino: Ino) -> u64 {
        self.inodes[ino].visible.len() as u64
    }

    pub(crate) fn list(&self, dir: &str, rng: &mut Rng) -> Result<Vec<String>, IoError> {
        self.below_a_file(dir)?;
        if !dir_exists(&self.dirs, dir) {
            return Err(IoError::NotFound);
        }
        let mut out: Vec<String> = self
            .names
            .keys()
            .chain(self.dirs.iter())
            .filter(|p| !p.is_empty() && parent(p) == dir)
            .cloned()
            .collect();
        for i in (1..out.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            out.swap(i, j);
        }
        Ok(out)
    }

    pub(crate) fn read(
        &mut self,
        ino: Ino,
        offset: u64,
        buf: &mut [u8],
        cx: Ctx<'_>,
    ) -> Result<usize, IoError> {
        let sector = cx.faults.geometry.sector();
        assert!(
            offset.is_multiple_of(sector) && (buf.len() as u64).is_multiple_of(sector),
            "read at {offset} of {} bytes is not sector aligned",
            buf.len()
        );
        let path = self.path_of(ino);
        let inode = &mut self.inodes[ino];
        let len = inode.visible.len() as u64;
        let end = (offset + buf.len() as u64).min(len);
        if offset >= end {
            return Ok(0);
        }
        let bad = inode
            .bad
            .range(offset / sector..=(end - 1) / sector)
            .next()
            .is_some();
        match decide_read(cx.rng, cx.faults, offset, end - offset, bad) {
            ReadFate::Latent { sector: s } => {
                inode.bad.insert(s);
                trace!(cx.trace, "fault latent ino {ino} {path:?} sector {s}");
                trace!(cx.trace, "read ino {ino} @{offset} hits a bad sector");
                return Err(IoError::Failed);
            }
            ReadFate::Unreadable => {
                trace!(cx.trace, "read ino {ino} @{offset} hits a bad sector");
                return Err(IoError::Failed);
            }
            ReadFate::Corrupt { byte, bit } => {
                let at = byte as usize;
                inode.visible.flip(at, bit);
                inode.durable.flip(at, bit);
                trace!(
                    cx.trace,
                    "fault corrupt ino {ino} {path:?} byte {at} bit {bit:#04x}"
                );
            }
            ReadFate::Clean => {}
        }
        let n = decide_moved(cx.rng, cx.faults, end - offset) as usize;
        if n as u64 != end - offset {
            trace!(
                cx.trace,
                "fault short read ino {ino} {path:?} @{offset} moves {n}"
            );
        }
        inode.visible.read(offset as usize, &mut buf[..n]);
        Ok(n)
    }

    pub(crate) fn write(
        &mut self,
        ino: Ino,
        offset: u64,
        data: &[u8],
        cx: Ctx<'_>,
    ) -> Result<(), IoError> {
        let sector = cx.faults.geometry.sector();
        assert!(
            offset.is_multiple_of(sector) && (data.len() as u64).is_multiple_of(sector),
            "write at {offset} of {} bytes is not sector aligned",
            data.len()
        );
        let path = self.path_of(ino);
        let file_len = self.inodes[ino].visible.len() as u64;
        match decide_write(cx.rng, cx.faults, offset, data.len() as u64, file_len) {
            WriteFate::Full => {
                trace!(cx.trace, "no space for write ino {ino} {path:?} @{offset}");
                Err(IoError::Full)
            }
            WriteFate::Fail { landed } => {
                let mut sectors = Vec::new();
                for part in landed {
                    let bytes = &data[(part.start - offset) as usize..(part.end - offset) as usize];
                    sectors.push(((part.start - offset) / sector) as usize);
                    self.apply(ino, part.start, Payload::Bytes(bytes.to_vec()), sector);
                }
                trace!(
                    cx.trace,
                    "fault fail write ino {ino} {path:?} @{offset} landed sectors {sectors:?}"
                );
                Err(IoError::Failed)
            }
            WriteFate::Lost => {
                let len = data.len();
                trace!(
                    cx.trace,
                    "fault lost write ino {ino} {path:?} @{offset} len {len}"
                );
                Ok(())
            }
            WriteFate::At(target) => {
                if target != offset {
                    trace!(
                        cx.trace,
                        "fault misdirect ino {ino} {path:?} @{offset} to @{target}"
                    );
                }
                self.apply(ino, target, Payload::Bytes(data.to_vec()), sector);
                Ok(())
            }
        }
    }

    fn apply(&mut self, ino: Ino, offset: u64, data: Payload, sector: u64) {
        let inode = &mut self.inodes[ino];
        data.land(&mut inode.visible, offset);
        let first = offset / sector;
        let last = (offset + data.len() as u64).div_ceil(sector);
        let healed: Vec<u64> = inode.bad.range(first..last).copied().collect();
        for s in healed {
            inode.bad.remove(&s);
        }
        if let Some(recording) = &mut self.recording {
            recording.events.push(Event::Write {
                ino,
                offset,
                data: data.clone(),
                seq: self.seq,
            });
        }
        inode.unsynced.push(Unsynced {
            seq: self.seq,
            offset,
            data,
            landing: None,
        });
        self.seq += 1;
    }

    /// Make the last write of `ino` at `offset` not yet forced land at a crash only the atomic
    /// units whose flag in `mask` is set. A misdirected write is not found and stays whole.
    pub(crate) fn tear(&mut self, ino: Ino, offset: u64, mask: Vec<bool>) {
        if let Some(w) = self.inodes[ino]
            .unsynced
            .iter_mut()
            .rev()
            .find(|w| w.offset == offset)
        {
            w.landing = Some(Landing::Torn(mask));
        }
    }

    pub(crate) fn allocate(&mut self, ino: Ino, len: u64, cx: Ctx<'_>) -> Result<(), IoError> {
        let have = self.inodes[ino].visible.len() as u64;
        match decide_allocate(cx.rng, cx.faults, len, have) {
            AllocateFate::Fail => {
                trace!(cx.trace, "fault fail allocate ino {ino} to {len}");
                Err(IoError::Failed)
            }
            AllocateFate::Full => {
                trace!(cx.trace, "no space to allocate ino {ino} to {len}");
                Err(IoError::Full)
            }
            AllocateFate::Run => {
                if len > have {
                    let zeros = Payload::Zeros((len - have) as usize);
                    self.apply(ino, have, zeros, cx.faults.geometry.sector());
                }
                Ok(())
            }
        }
    }

    pub(crate) fn sync(&mut self, ino: Ino, upto: u64, cx: Ctx<'_>) -> Result<(), IoError> {
        if decide_force(cx.rng, cx.faults) == ForceFate::Fail {
            let path = self.path_of(ino);
            trace!(cx.trace, "fault fail sync ino {ino} {path:?}");
            return Err(IoError::Failed);
        }
        let inode = &mut self.inodes[ino];
        let (forced, kept): (Vec<_>, Vec<_>) = inode.unsynced.drain(..).partition(|w| w.seq < upto);
        inode.unsynced = kept;
        for w in forced {
            w.data.land(&mut inode.durable, w.offset);
        }
        self.note(Event::Sync { ino, upto });
        Ok(())
    }

    pub(crate) fn sync_dir(&mut self, dir: &str, upto: u64, cx: Ctx<'_>) -> Result<(), IoError> {
        if decide_force(cx.rng, cx.faults) == ForceFate::Fail {
            trace!(cx.trace, "fault fail sync dir {dir:?}");
            return Err(IoError::Failed);
        }
        self.below_a_file(dir)?;
        if !dir_exists(&self.dirs, dir) {
            return Err(IoError::NotFound);
        }
        for (seq, op) in &mut self.pending_names {
            if let NameOp::Rename(_, _, waiting) = op
                && *seq < upto
            {
                waiting.remove(dir);
            }
        }
        let (forced, kept): (Vec<_>, Vec<_>) =
            self.pending_names
                .drain(..)
                .partition(|(seq, op)| match op {
                    NameOp::Rename(_, _, waiting) => *seq < upto && waiting.is_empty(),
                    op => *seq < upto && parent(op.path()) == dir,
                });
        self.pending_names = kept;
        for (_, op) in forced {
            apply_name(&mut self.durable_names, &mut self.durable_dirs, op);
        }
        self.note(Event::SyncDir {
            dir: dir.to_owned(),
            upto,
        });
        Ok(())
    }

    /// End the process alone: each write in flight completes or does not, and nothing is forced.
    pub(crate) fn end_process(&mut self, in_flight: Vec<InFlight>, cx: Ctx<'_>) {
        for w in in_flight {
            if cx.rng.coin() {
                let sector = cx.faults.geometry.sector();
                self.apply(w.ino, w.offset, Payload::Bytes(w.data), sector);
            }
        }
    }

    /// Reduce the disk to what a crash at this instant leaves on the device.
    pub(crate) fn crash(&mut self, in_flight: Vec<InFlight>, cx: Ctx<'_>) {
        let Ctx { rng, faults, trace } = cx;
        let mut landings: Vec<(Ino, u64, Payload, bool, Option<Landing>)> = Vec::new();
        for (ino, inode) in self.inodes.iter_mut().enumerate() {
            for w in inode.unsynced.drain(..) {
                landings.push((ino, w.offset, w.data, true, w.landing));
            }
        }
        landings.extend(
            in_flight
                .into_iter()
                .map(|w| (w.ino, w.offset, Payload::Bytes(w.data), false, None)),
        );
        for (ino, offset, data, acked, planned) in landings {
            let durable = &mut self.inodes[ino].durable;
            let landing =
                planned.unwrap_or_else(|| decide_unforced(rng, faults, data.len() as u64, acked));
            match landing {
                Landing::Whole if acked && !faults.lose_unsynced => data.land(durable, offset),
                Landing::Whole => {
                    data.land(durable, offset);
                    trace!(trace, "crash landed ino {ino} @{offset}");
                }
                Landing::Lost => trace!(trace, "crash lost ino {ino} @{offset}"),
                Landing::Torn(mask) => {
                    let unit = faults.geometry.atomic_unit() as usize;
                    for (k, &lands) in mask.iter().enumerate() {
                        if lands {
                            let start = k * unit;
                            let end = (start + unit).min(data.len());
                            data.land_part(durable, offset, start..end);
                        }
                    }
                    trace!(trace, "crash torn ino {ino} @{offset} units {mask:?}");
                }
            }
        }
        for inode in &mut self.inodes {
            inode.visible = inode.durable.clone();
        }
        let pending = std::mem::take(&mut self.pending_names);
        let keep = if faults.lose_unsynced {
            rng.below(pending.len() as u64 + 1) as usize
        } else {
            pending.len()
        };
        trace!(
            trace,
            "crash keeps {keep} of {} name changes",
            pending.len()
        );
        for (_, op) in pending.into_iter().take(keep) {
            apply_name(&mut self.durable_names, &mut self.durable_dirs, op);
        }
        prune(&mut self.durable_dirs, &mut self.durable_names);
        self.names = self.durable_names.clone();
        self.dirs = self.durable_dirs.clone();
    }
}

fn apply_name(names: &mut BTreeMap<String, Ino>, dirs: &mut BTreeSet<String>, op: NameOp) {
    match op {
        NameOp::Create(path, ino) => {
            names.insert(path, ino);
        }
        NameOp::Remove(path) => {
            names.remove(&path);
        }
        NameOp::MakeDir(path) => {
            dirs.insert(path);
        }
        NameOp::RemoveDir(path) => {
            dirs.remove(&path);
        }
        NameOp::Rename(from, to, _) => move_entry(names, dirs, &from, &to),
    }
}

impl Recording {
    /// Returns the number of events recorded.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Returns each prefix length of the recording that ends with a completed force.
    pub fn flushes(&self) -> Vec<usize> {
        self.events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, Event::Sync { .. } | Event::SyncDir { .. }))
            .map(|(i, _)| i + 1)
            .collect()
    }

    /// Returns each prefix length of the recording that ends with a rename, with the rename's old
    /// and new name.
    pub fn renames(&self) -> Vec<(usize, &str, &str)> {
        self.events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| match e {
                Event::Rename { from, to, .. } => Some((i + 1, from.as_str(), to.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Returns disk images a crash after the first `at` events may leave, as [`Crashes::images`]
    /// draws them.
    pub fn images(&self, at: usize, max: usize, seed: u64) -> Vec<BTreeMap<String, Vec<u8>>> {
        self.crashes().images(at, max, seed)
    }

    /// Returns the images a crash after each of a rising count of events may leave.
    pub fn crashes(&self) -> Crashes<'_> {
        Crashes {
            events: &self.events,
            at: 0,
            base: Image {
                inodes: self.base_inodes.clone(),
                names: self.base_names.clone(),
                dirs: self.base_dirs.clone(),
            },
            writes: BTreeMap::new(),
            changes: VecDeque::new(),
        }
    }
}

/// The files and names a device holds.
#[derive(Clone, Debug)]
struct Image {
    inodes: Vec<Sparse>,
    names: BTreeMap<String, Ino>,
    dirs: BTreeSet<String>,
}

impl Image {
    fn apply(&mut self, event: &Event) {
        let (names, dirs) = (&mut self.names, &mut self.dirs);
        match event {
            Event::Write {
                ino, offset, data, ..
            } => {
                if self.inodes.len() <= *ino {
                    self.inodes.resize(*ino + 1, Sparse::default());
                }
                data.land(&mut self.inodes[*ino], *offset);
            }
            Event::Create { path, ino, .. } => {
                names.insert(path.clone(), *ino);
            }
            Event::Remove { path, .. } => {
                names.remove(path);
            }
            Event::MakeDir { path, .. } => {
                dirs.insert(path.clone());
            }
            Event::RemoveDir { path, .. } => {
                dirs.remove(path);
            }
            Event::Rename { from, to, .. } => {
                if names.contains_key(from) || dirs.contains(from) {
                    move_entry(names, dirs, from, to);
                }
            }
            Event::Sync { .. } | Event::SyncDir { .. } => {}
        }
    }

    fn files(mut self) -> BTreeMap<String, Vec<u8>> {
        prune(&mut self.dirs, &mut self.names);
        self.names
            .into_iter()
            .map(|(path, ino)| {
                let held = self.inodes.get(ino).map(Sparse::to_vec);
                (path, held.unwrap_or_default())
            })
            .collect()
    }
}

/// An event not applied to the base of [`Crashes`], by its number.
#[derive(Clone, Debug)]
struct Pending {
    event: usize,
    /// The directories whose force it still waits for; none for a write its file's force covered.
    waits: Vec<String>,
}

/// The images a crash after each of a rising count of events of a recording may leave. Each event
/// lands in the base once it and every earlier one of its file, or every earlier name change, is
/// forced.
#[derive(Clone, Debug)]
pub struct Crashes<'r> {
    events: &'r [Event],
    at: usize,
    base: Image,
    /// The writes of each file not in the base, in order.
    writes: BTreeMap<Ino, VecDeque<Pending>>,
    /// The name changes not in the base, in order.
    changes: VecDeque<Pending>,
}

impl Crashes<'_> {
    /// Take the next event.
    fn step(&mut self) {
        let event = &self.events[self.at];
        let pending = |waits| Pending {
            event: self.at,
            waits,
        };
        match event {
            // A write waits for its own file, which no name states.
            Event::Write { ino, .. } => {
                let waits = pending(vec![String::new()]);
                self.writes.entry(*ino).or_default().push_back(waits);
            }
            Event::Create { path, .. }
            | Event::Remove { path, .. }
            | Event::MakeDir { path, .. }
            | Event::RemoveDir { path, .. } => {
                let waits = pending(vec![parent(path).to_owned()]);
                self.changes.push_back(waits);
            }
            Event::Rename { from, to, .. } => {
                let waits = pending(vec![parent(from).to_owned(), parent(to).to_owned()]);
                self.changes.push_back(waits);
            }
            Event::Sync { ino, upto } => {
                if let Some(writes) = self.writes.get_mut(ino) {
                    for w in writes.iter_mut() {
                        if seq(&self.events[w.event]) < *upto {
                            w.waits.clear();
                        }
                    }
                    land(self.events, &mut self.base, writes);
                }
            }
            Event::SyncDir { dir, upto } => {
                for c in &mut self.changes {
                    if seq(&self.events[c.event]) < *upto {
                        c.waits.retain(|d| d != dir);
                    }
                }
                land(self.events, &mut self.base, &mut self.changes);
            }
        }
        self.at += 1;
    }

    /// Returns disk images a crash after the first `at` events may leave: the forced writes and
    /// name changes, plus each subset of the rest, or `max` random subsets when there are more.
    ///
    /// Precondition: `at` is no less than at the last call.
    pub fn images(&mut self, at: usize, max: usize, seed: u64) -> Vec<BTreeMap<String, Vec<u8>>> {
        assert!(self.at <= at, "the counts of events rise");
        while self.at < at {
            self.step();
        }
        let pending = || self.writes.values().chain([&self.changes]);
        let mut open: Vec<usize> = (pending().flatten())
            .filter(|p| !p.waits.is_empty())
            .map(|p| p.event)
            .collect();
        open.sort_unstable();
        let mut subsets: Vec<Vec<bool>> = Vec::new();
        if open.len() < 63 && (1u64 << open.len()) <= max as u64 {
            for mask in 0..(1u64 << open.len()) {
                subsets.push((0..open.len()).map(|b| mask >> b & 1 == 1).collect());
            }
        } else {
            let mut rng = Rng::new(seed);
            subsets.push(vec![false; open.len()]);
            subsets.push(vec![true; open.len()]);
            while subsets.len() < max {
                subsets.push((0..open.len()).map(|_| rng.coin()).collect());
            }
        }
        subsets
            .into_iter()
            .map(|chosen| {
                let lands = |p: &Pending| {
                    p.waits.is_empty() || open.binary_search(&p.event).is_ok_and(|k| chosen[k])
                };
                let mut image = self.base.clone();
                for p in pending().flatten().filter(|p| lands(p)) {
                    image.apply(&self.events[p.event]);
                }
                image.files()
            })
            .collect()
    }
}

/// Apply to `base` the events at the front of `pending` that wait for no force.
fn land(events: &[Event], base: &mut Image, pending: &mut VecDeque<Pending>) {
    while let Some(p) = pending.pop_front_if(|p| p.waits.is_empty()) {
        base.apply(&events[p.event]);
    }
}

/// Returns the sequence number of `event`, a write or a name change.
fn seq(event: &Event) -> u64 {
    match event {
        Event::Write { seq, .. }
        | Event::Create { seq, .. }
        | Event::Remove { seq, .. }
        | Event::MakeDir { seq, .. }
        | Event::RemoveDir { seq, .. }
        | Event::Rename { seq, .. } => *seq,
        Event::Sync { .. } | Event::SyncDir { .. } => unreachable!("a force waits for nothing"),
    }
}

/// A file's bytes in fixed chunks. A chunk never written reads as zeros and holds no memory, and a
/// clone shares each chunk until one side writes it.
mod sparse {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const CHUNK: usize = 1 << 16;

    static ZEROS: [u8; CHUNK] = [0; CHUNK];

    /// Invariants:
    /// - No byte of a chunk at or past `len` is nonzero.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Sparse {
        len: usize,
        chunks: BTreeMap<usize, Arc<Vec<u8>>>,
    }

    impl From<Vec<u8>> for Sparse {
        fn from(bytes: Vec<u8>) -> Sparse {
            let mut s = Sparse {
                len: bytes.len(),
                chunks: BTreeMap::new(),
            };
            for (n, part) in bytes.chunks(CHUNK).enumerate() {
                if part != &ZEROS[..part.len()] {
                    let mut chunk = vec![0; CHUNK];
                    chunk[..part.len()].copy_from_slice(part);
                    s.chunks.insert(n, Arc::new(chunk));
                }
            }
            s
        }
    }

    impl Sparse {
        pub(crate) fn len(&self) -> usize {
            self.len
        }

        /// Store `data` at `offset`, growing the file with zeros up to it when it ends before. Zeros
        /// landing in a chunk the file does not hold stay a hole.
        pub(crate) fn put(&mut self, offset: usize, data: &[u8]) {
            let mut at = offset;
            let mut rest = data;
            while !rest.is_empty() {
                let (n, within) = (at / CHUNK, at % CHUNK);
                let take = rest.len().min(CHUNK - within);
                if let Some(chunk) = self.chunks.get_mut(&n) {
                    Arc::make_mut(chunk)[within..within + take].copy_from_slice(&rest[..take]);
                } else if rest[..take] != ZEROS[..take] {
                    let mut chunk = vec![0; CHUNK];
                    chunk[within..within + take].copy_from_slice(&rest[..take]);
                    self.chunks.insert(n, Arc::new(chunk));
                }
                at += take;
                rest = &rest[take..];
            }
            self.len = self.len.max(offset + data.len());
        }

        /// Grow the file with `len` zeros at `offset`.
        ///
        /// Preconditions:
        /// - `offset` is at or past the file's end.
        pub(crate) fn put_zeros(&mut self, offset: usize, len: usize) {
            assert!(
                self.len <= offset,
                "zeros extend a file: they land at or past its end, not at {offset} of {}",
                self.len
            );
            self.len = offset + len;
        }

        /// Fill `buf` with the bytes at `offset`.
        ///
        /// Preconditions:
        /// - `offset + buf.len()` is at most the file's length.
        pub(crate) fn read(&self, offset: usize, buf: &mut [u8]) {
            assert!(offset + buf.len() <= self.len, "a read past the file's end");
            let mut done = 0;
            while done < buf.len() {
                let at = offset + done;
                let (n, within) = (at / CHUNK, at % CHUNK);
                let take = (buf.len() - done).min(CHUNK - within);
                let to = &mut buf[done..done + take];
                match self.chunks.get(&n) {
                    Some(chunk) => to.copy_from_slice(&chunk[within..within + take]),
                    None => to.fill(0),
                }
                done += take;
            }
        }

        /// Flip the bits `bit` of the byte at `at`, when it lies within the file.
        pub(crate) fn flip(&mut self, at: usize, bit: u8) {
            if at < self.len {
                let chunk = self
                    .chunks
                    .entry(at / CHUNK)
                    .or_insert_with(|| Arc::new(vec![0; CHUNK]));
                Arc::make_mut(chunk)[at % CHUNK] ^= bit;
            }
        }

        pub(crate) fn to_vec(&self) -> Vec<u8> {
            // `vec!` takes untouched zero pages from the allocator; `resize` would touch every one.
            let mut out = vec![0; self.len];
            for (&n, chunk) in &self.chunks {
                let start = n * CHUNK;
                let end = (start + CHUNK).min(self.len);
                out[start..end].copy_from_slice(&chunk[..end - start]);
            }
            out
        }
    }
}

pub(crate) fn check_geometry(faults: &Faults) {
    assert!(
        faults.geometry.sector() > 0
            && (AlignedBuf::ALIGN as u64).is_multiple_of(faults.geometry.sector()),
        "sector size must divide the I/O buffer alignment"
    );
}

/// Returns `done` with each path it lists taken from the root at `base`.
pub(crate) fn from_root(base: &str, done: Done) -> Done {
    match done {
        Done::Listed(paths) if !base.is_empty() => Done::Listed(
            paths
                .into_iter()
                .map(|p| {
                    p.strip_prefix(base)
                        .map_or(p.clone(), |r| r.trim_start_matches('/').to_owned())
                })
                .collect(),
        ),
        other => other,
    }
}

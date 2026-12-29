use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::Path;

use super::files::{Files, Outcome, error, held, put};
use crate::runtime::{
    AlignedBuf, AllocateFate, Done, Draw, Faults, FileId, ForceFate, IoError, Landing, Op,
    ReadFate, WriteFate, decide_allocate, decide_force, decide_moved, decide_read, decide_unforced,
    decide_write,
};

/// The state of the injected faults, behind one lock taken to admit and to complete each op.
#[derive(Debug)]
pub(crate) struct Injector {
    faults: Faults,
    rng: SplitMix,
    crashed: bool,
    /// The number of ops admitted.
    admitted: u64,
    /// What follows the completion of each op the device runs, by the number of its admission.
    inflight: BTreeMap<u64, Hook>,
    /// The path of each file open in this process and not removed.
    paths: HashMap<FileId, String>,
    /// Each file's writes since its last force.
    pending: BTreeMap<String, Pending>,
    /// Sectors unreadable until rewritten, by path and sector index.
    bad: BTreeSet<(String, u64)>,
    /// The creations and removals no completed `SyncDir` covers, in completion order.
    entries: Vec<Entry>,
    /// Each write the faults lost, in admission order.
    lost: Vec<LostWrite>,
    /// Each fault that damaged the device, in the order caused.
    caused: Vec<Caused>,
    /// The unreadable sectors each unforced write made readable, by path and sector index,
    /// unreadable again if a crash loses the write.
    ended: BTreeMap<u64, Vec<(String, u64)>>,
    /// The sectors of the faults that hold bytes, by fault index and sector index, each unforced
    /// write rewrote as meant, held again if a crash loses the write.
    ended_held: BTreeMap<u64, Vec<(usize, u64)>>,
    /// The path prefixes of the files no read or write damages.
    spared: Vec<String>,
}

/// A write the faults lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostWrite {
    pub path: String,
    pub offset: u64,
    pub len: u64,
}

/// A write since the last force, `op` the number of its admission.
#[derive(Debug)]
struct Unforced {
    op: u64,
    offset: u64,
    bytes: Vec<u8>,
}

#[derive(Debug, Default)]
struct Pending {
    /// The contents of each sector written since the last force, as the force left it.
    base: BTreeMap<u64, Vec<u8>>,
    /// Each write, in admission order.
    writes: Vec<Unforced>,
}

/// A fault the injector caused that damages the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Damage {
    op: u64,
    path: String,
    kind: DamageKind,
}

impl Damage {
    /// Returns the number of ops the runtime admitted before the one that caused it.
    pub fn op(&self) -> u64 {
        self.op
    }

    /// Returns the file the op named, as it was named then.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn kind(&self) -> DamageKind {
        self.kind
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DamageKind {
    /// Sector number `sector` fails every read until it is written again.
    Latent { sector: u64 },
    /// The stored byte at offset `byte` had the bits `bit` flipped.
    Corrupt { byte: u64, bit: u8 },
    /// A write of `len` bytes meant for offset `offset` landed at offset `target` instead, and
    /// left what `offset` held before.
    Misdirected { offset: u64, target: u64, len: u64 },
}

/// A damage the device still holds and the bytes that still hold it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lasting {
    damage: Damage,
    path: String,
    bytes: Vec<Range<u64>>,
}

impl Lasting {
    pub fn damage(&self) -> &Damage {
        &self.damage
    }

    /// Returns the path of the damaged file now.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the byte ranges of the file that still hold the damage.
    pub fn bytes(&self) -> &[Range<u64>] {
        &self.bytes
    }
}

#[derive(Clone, Debug)]
struct Caused {
    damage: Damage,
    /// The damaged file's path now, `None` once it is removed or replaced.
    now: Option<String>,
    mark: Mark,
    /// The sectors of a mark that holds bytes a later write rewrote as meant.
    rewritten: BTreeSet<u64>,
}

/// What on the device shows a fault still lasts.
#[derive(Clone, Debug)]
enum Mark {
    /// The sector of this number is unreadable.
    Unreadable(u64),
    /// Each run of bytes the fault left, from its offset.
    Holds(Vec<(u64, Vec<u8>)>),
}

#[derive(Debug)]
struct Entry {
    parent: String,
    undo: Undo,
}

#[derive(Debug)]
enum Undo {
    Create {
        path: String,
        dir: bool,
    },
    Restore {
        path: String,
        bytes: Vec<u8>,
        /// The faults whose file it was, by index, and its unreadable sectors.
        caused: Vec<usize>,
        unreadable: Vec<u64>,
    },
    RemovedDir {
        path: String,
    },
    Renamed {
        from: String,
        to: String,
        over: Over,
        /// The faults of the file it replaced, by index, and its unreadable sectors.
        caused: Vec<usize>,
        unreadable: Vec<u64>,
    },
}

/// What a rename's destination held.
#[derive(Debug)]
enum Over {
    Nothing,
    EmptyDir,
    File(Vec<u8>),
}

/// The unforced writes a crash dropped whole and tore.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loss {
    /// The writes no part of which reached the device.
    pub lost: usize,
    /// The writes some but not all of whose atomic units reached the device.
    pub torn: usize,
}

/// The number of an op's admission, by which the injector finds what follows its completion.
#[derive(Debug)]
pub(crate) struct After(u64);

#[derive(Debug)]
enum Hook {
    Nothing,
    Opened {
        path: String,
        existed: bool,
    },
    Read {
        path: String,
        offset: u64,
    },
    /// A write in flight over these bytes of the file at `path`.
    Written {
        path: String,
        bytes: Range<u64>,
    },
    /// The admission numbers of the writes the force covers, forced if the device runs it.
    Forced(BTreeSet<u64>),
    SyncedDir {
        dir: String,
    },
    Removed {
        path: String,
        bytes: Option<Vec<u8>>,
    },
    RemovedDir {
        path: String,
    },
    Renamed {
        from: String,
        to: String,
        over: Over,
    },
    CreatedDir {
        dir: String,
        existed: bool,
    },
}

/// Returns `path` with its leading `from` changed to `to`, when `path` is `from` or lies under it.
fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Returns the contents of the file at `path`, or `None` when there is no file.
fn whole(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn buffer(op: Op) -> Option<AlignedBuf> {
    match op {
        Op::Read { buf, .. } | Op::Write { buf, .. } => Some(buf),
        _ => None,
    }
}

fn check(faults: &Faults) {
    assert!(
        faults.geometry.sector() > 0
            && faults
                .geometry
                .sector()
                .is_multiple_of(AlignedBuf::ALIGN as u64),
        "a sector is a whole number of I/O buffer alignments, so a sector-sized direct read or \
         write is block aligned"
    );
}

/// SplitMix64, seeded by the faults' `seed`.
#[derive(Debug)]
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Draw for SplitMix {
    fn chance(&mut self, p: f64) -> bool {
        ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn coin(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

impl Injector {
    pub(crate) fn new(faults: Faults) -> Injector {
        check(&faults);
        Injector {
            faults,
            rng: SplitMix(faults.seed),
            crashed: false,
            admitted: 0,
            inflight: BTreeMap::new(),
            paths: HashMap::new(),
            pending: BTreeMap::new(),
            bad: BTreeSet::new(),
            entries: Vec::new(),
            lost: Vec::new(),
            caused: Vec::new(),
            ended: BTreeMap::new(),
            ended_held: BTreeMap::new(),
            spared: Vec::new(),
        }
    }

    /// Damage no file whose path starts with one of `prefixes` from now on, nor any spared
    /// before.
    pub(crate) fn spare(&mut self, prefixes: Vec<String>) {
        self.spared.extend(prefixes);
    }

    /// Returns the faults an op on the file at `path` draws from: none that damage the device
    /// when the file is spared.
    fn faults_for(&self, path: &str) -> Faults {
        if self.spared.iter().any(|p| path.starts_with(p.as_str())) {
            Faults {
                latent_p: 0.0,
                corrupt_p: 0.0,
                misdirect_p: 0.0,
                ..self.faults
            }
        } else {
            self.faults
        }
    }

    pub(crate) fn damage(&self) -> Vec<Damage> {
        self.caused.iter().map(|c| c.damage.clone()).collect()
    }

    /// Returns each damage whose fault the device still holds: a sector still unreadable, or
    /// the sectors' worth of bytes a rotted bit or a misdirected write left that still hold what
    /// the fault left and that no later write has rewritten as meant.
    pub(crate) fn lasting(&self, files: &Files) -> Vec<Lasting> {
        self.caused
            .iter()
            .filter_map(|c| {
                let path = c.now.clone()?;
                let bytes = self.lasts(files, &path, &c.mark, &c.rewritten);
                (!bytes.is_empty()).then(|| Lasting {
                    damage: c.damage.clone(),
                    path,
                    bytes,
                })
            })
            .collect()
    }

    /// Returns the byte ranges of the file at `now` that still hold what `mark` says, each
    /// within one sector, but for the sectors in `rewritten`.
    fn lasts(
        &self,
        files: &Files,
        now: &str,
        mark: &Mark,
        rewritten: &BTreeSet<u64>,
    ) -> Vec<Range<u64>> {
        let size = self.faults.geometry.sector();
        match mark {
            Mark::Unreadable(sector) => {
                let start = sector * size;
                if self.bad.contains(&(now.to_owned(), *sector)) {
                    std::iter::once(start..start + size).collect()
                } else {
                    Vec::new()
                }
            }
            Mark::Holds(runs) => {
                let full = files.path(now);
                let f = match File::open(&full) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
                    Err(e) => panic!("open {full:?} to find the damage it holds: {e}"),
                };
                let mut out = Vec::new();
                for (at, bytes) in runs {
                    let end = at + bytes.len() as u64;
                    let mut from = *at;
                    while from < end {
                        let to = ((from / size + 1) * size).min(end);
                        let left = &bytes[(from - at) as usize..(to - at) as usize];
                        if !rewritten.contains(&(from / size))
                            && held(&f, from, left.len()).unwrap_or_else(|e| {
                                panic!("read {full:?} to find the damage it holds: {e}")
                            }) == left
                        {
                            out.push(from..to);
                        }
                        from = to;
                    }
                }
                out
            }
        }
    }

    /// Make readable the unreadable sectors the bytes `bytes` of the file at `path` cover, and end
    /// there every fault holding bytes caused before its admission, as the write admitted as `id`
    /// reaches them.
    fn rewritten(&mut self, id: u64, path: &str, bytes: Range<u64>) {
        let sectors = self.sectors(bytes.start, bytes.end - bytes.start);
        let mut ended = Vec::new();
        for s in sectors.clone() {
            let key = (path.to_owned(), s);
            if self.bad.remove(&key) {
                ended.push(key);
            }
        }
        let mut held = Vec::new();
        for (k, c) in self.caused.iter_mut().enumerate() {
            if c.damage.op >= id || c.now.as_deref() != Some(path) {
                continue;
            }
            let Mark::Holds(runs) = &c.mark else {
                continue;
            };
            let size = self.faults.geometry.sector();
            let theirs = runs
                .iter()
                .flat_map(|(at, b)| *at / size..(at + b.len() as u64).div_ceil(size));
            for s in theirs.filter(|s| sectors.contains(s)).collect::<Vec<_>>() {
                if c.rewritten.insert(s) {
                    held.push((k, s));
                }
            }
        }
        if self.faults.lose_unsynced && !ended.is_empty() {
            self.ended.insert(id, ended);
        }
        if self.faults.lose_unsynced && !held.is_empty() {
            self.ended_held.insert(id, held);
        }
    }

    /// Make unreadable again the sectors the write admitted as `id` made readable, but for those
    /// `kept` covers.
    fn unended(&mut self, id: u64, kept: &[(u64, Vec<u8>)]) {
        let size = self.faults.geometry.sector();
        for (path, s) in self.ended.remove(&id).unwrap_or_default() {
            let span = s * size..(s + 1) * size;
            let covered = kept
                .iter()
                .any(|(at, b)| *at <= span.start && at + b.len() as u64 >= span.end);
            if !covered {
                self.bad.insert((path, s));
            }
        }
        for (k, s) in self.ended_held.remove(&id).unwrap_or_default() {
            let span = s * size..(s + 1) * size;
            let covered = kept
                .iter()
                .any(|(at, b)| *at <= span.start && at + b.len() as u64 >= span.end);
            if !covered {
                self.caused[k].rewritten.remove(&s);
            }
        }
    }

    /// Returns an injector of no faults over the same sectors, whose device keeps the damage
    /// this one's faults left and reports it, and fail every op this one admits from now on.
    pub(crate) fn restart(&mut self) -> Injector {
        self.crashed = true;
        let mut next = Injector::new(Faults {
            seed: self.faults.seed,
            geometry: self.faults.geometry,
            ..Faults::none(self.faults.geometry.sector())
        });
        next.admitted = self.admitted;
        next.bad = self.bad.clone();
        next.caused = self.caused.clone();
        next
    }

    fn cause(&mut self, op: u64, path: &str, kind: DamageKind, mark: Mark) {
        self.caused.push(Caused {
            damage: Damage {
                op,
                path: path.to_owned(),
                kind,
            },
            now: Some(path.to_owned()),
            mark,
            rewritten: BTreeSet::new(),
        });
    }

    fn after(&mut self, id: u64, hook: Hook) -> After {
        self.inflight.insert(id, hook);
        After(id)
    }

    pub(crate) fn lost_writes(&self) -> Vec<LostWrite> {
        self.lost.clone()
    }

    /// Inject `faults` from now on, keeping what earlier faults left and the generator's state.
    pub(crate) fn set(&mut self, faults: Faults) {
        let now = &self.faults;
        assert!(
            faults.geometry == now.geometry,
            "the device's geometry is fixed for the runtime's life: {:?}, not {:?}",
            now.geometry,
            faults.geometry
        );
        self.faults = faults;
    }

    /// Run `op` on `files` with the faults injected.
    pub(crate) fn run(&mut self, files: &Files, op: Op) -> Outcome {
        match self.admit(files, op) {
            Ok((op, after)) => {
                let out = files.perform(op);
                self.complete(files, after, out)
            }
            Err(out) => out,
        }
    }

    /// Returns `op` as the device is to run it and what follows its completion, or its outcome
    /// when a fault completes it without the device.
    pub(crate) fn admit(&mut self, files: &Files, op: Op) -> Result<(Op, After), Outcome> {
        let id = self.admitted;
        self.admitted += 1;
        if self.crashed {
            return Err(Outcome {
                buf: buffer(op),
                result: Err(IoError::Failed),
            });
        }
        let hook = match op {
            Op::Open { ref path, .. } => Hook::Opened {
                path: path.clone(),
                existed: files.path(path).exists(),
            },
            Op::CreateNew { ref path } => Hook::Opened {
                path: path.clone(),
                existed: false,
            },
            Op::Read { file, offset, buf } => {
                let hook = match self.paths.get(&file) {
                    Some(path) => Hook::Read {
                        path: path.clone(),
                        offset,
                    },
                    None => Hook::Nothing,
                };
                return Ok((Op::Read { file, offset, buf }, self.after(id, hook)));
            }
            Op::Write { file, offset, buf } => {
                return self.admit_write(files, id, file, offset, buf);
            }
            Op::Allocate { file, len } => {
                let file_len = match files.file(file).metadata() {
                    Ok(m) => m.len(),
                    Err(e) => return Err(Outcome::failed(error(&e))),
                };
                match decide_allocate(&mut self.rng, &self.faults, len, file_len) {
                    AllocateFate::Fail => return Err(Outcome::failed(IoError::Failed)),
                    AllocateFate::Full => return Err(Outcome::failed(IoError::Full)),
                    AllocateFate::Run => Hook::Nothing,
                }
            }
            Op::Sync { file } => return self.admit_sync(files, id, file),
            Op::SyncDir { .. } if decide_force(&mut self.rng, &self.faults) == ForceFate::Fail => {
                return Err(Outcome::failed(IoError::Failed));
            }
            Op::SyncDir { ref dir } => Hook::SyncedDir { dir: dir.clone() },
            Op::Remove { ref path } => Hook::Removed {
                path: path.clone(),
                bytes: if self.faults.lose_unsynced {
                    whole(&files.path(path)).map_err(|e| Outcome::failed(error(&e)))?
                } else {
                    None
                },
            },
            Op::RemoveDir { ref path } => Hook::RemovedDir { path: path.clone() },
            Op::Rename {
                ref from, ref to, ..
            } => {
                let target = files.path(to);
                let over = if target.is_dir() {
                    Over::EmptyDir
                } else {
                    whole(&target)
                        .map_err(|e| Outcome::failed(error(&e)))?
                        .map_or(Over::Nothing, Over::File)
                };
                Hook::Renamed {
                    from: from.clone(),
                    to: to.clone(),
                    over,
                }
            }
            Op::CreateDir { ref dir } => Hook::CreatedDir {
                dir: dir.clone(),
                existed: files.path(dir).is_dir(),
            },
            Op::Close { file } => {
                self.paths.remove(&file);
                Hook::Nothing
            }
            _ => Hook::Nothing,
        };
        Ok((op, self.after(id, hook)))
    }

    /// Returns the outcome of an op [`Injector::admit`] passed to the device, given what the
    /// device answered.
    pub(crate) fn complete(&mut self, files: &Files, after: After, out: Outcome) -> Outcome {
        if self.crashed {
            return Outcome {
                buf: out.buf,
                result: Err(IoError::Failed),
            };
        }
        let hook = self.inflight.remove(&after.0).unwrap_or_else(|| {
            panic!(
                "op {} completes once, after its admission and before any crash",
                after.0
            )
        });
        match hook {
            Hook::Read { path, offset } => {
                return self.read(files, after.0, path, offset, out);
            }
            _ if out.result.is_err() => {}
            Hook::Opened { path, existed } => {
                if let Ok(Done::Opened { file, .. }) = out.result {
                    self.paths.insert(file, path.clone());
                    if !existed {
                        self.created(path, false);
                    }
                }
            }
            Hook::Written { path, bytes } => self.rewritten(after.0, &path, bytes),
            Hook::Forced(ids) => self.forced(&ids),
            Hook::SyncedDir { dir } => self.entries.retain(|e| e.parent != dir),
            Hook::Removed { path, bytes } => self.removed(path, bytes),
            Hook::RemovedDir { path } => self.removed_dir(path),
            Hook::Renamed { from, to, over } => self.renamed(from, to, over),
            Hook::CreatedDir { dir, existed } => {
                if !existed {
                    self.created(dir, true);
                }
            }
            Hook::Nothing => {}
        }
        out
    }

    fn created(&mut self, path: String, dir: bool) {
        if self.faults.lose_unsynced {
            self.entries.push(Entry {
                parent: parent(&path).to_owned(),
                undo: Undo::Create { path, dir },
            });
        }
    }

    /// Settle each op the device ran and whose completion a crash cut off, as the device left it:
    /// a creation, removal or rename that reached the directory is unforced, and a force
    /// covered nothing.
    fn settle(&mut self, files: &Files) {
        let exists = |p: &str| files.path(p).exists();
        for hook in std::mem::take(&mut self.inflight).into_values() {
            match hook {
                Hook::Opened {
                    path,
                    existed: false,
                } if exists(&path) => self.created(path, false),
                Hook::CreatedDir {
                    dir,
                    existed: false,
                } if exists(&dir) => self.created(dir, true),
                Hook::Removed { path, bytes } if !exists(&path) => self.removed(path, bytes),
                Hook::RemovedDir { path } if !exists(&path) => self.removed_dir(path),
                Hook::Renamed { from, to, over } if !exists(&from) && exists(&to) => {
                    self.renamed(from, to, over);
                }
                _ => {}
            }
        }
    }

    fn removed_dir(&mut self, path: String) {
        if self.faults.lose_unsynced {
            self.entries.push(Entry {
                parent: parent(&path).to_owned(),
                undo: Undo::RemovedDir { path },
            });
        }
    }

    /// End the faults of the file at `path`, as it is removed or replaced. Returns the indexes
    /// of those that were its faults and the sectors of it that were unreadable.
    fn gone(&mut self, path: &str) -> (Vec<usize>, Vec<u64>) {
        let mut caused = Vec::new();
        for (k, c) in self.caused.iter_mut().enumerate() {
            if c.now.as_deref() == Some(path) {
                c.now = None;
                caused.push(k);
            }
        }
        let mut unreadable = Vec::new();
        self.bad.retain(|(p, s)| {
            let theirs = p == path;
            if theirs {
                unreadable.push(*s);
            }
            !theirs
        });
        (caused, unreadable)
    }

    /// Forget the file at `path` as it is removed or replaced: its unforced writes, its handles
    /// and its faults. Returns what [`Injector::gone`] returns.
    fn unlinked(&mut self, path: &str) -> (Vec<usize>, Vec<u64>) {
        self.pending.remove(path);
        self.paths.retain(|_, p| p != path);
        self.gone(path)
    }

    fn removed(&mut self, path: String, bytes: Option<Vec<u8>>) {
        let (caused, unreadable) = self.unlinked(&path);
        if let Some(bytes) = bytes {
            self.entries.push(Entry {
                parent: parent(&path).to_owned(),
                undo: Undo::Restore {
                    path,
                    bytes,
                    caused,
                    unreadable,
                },
            });
        }
    }

    fn renamed(&mut self, from: String, to: String, over: Over) {
        let (caused, unreadable) = if matches!(over, Over::File(_)) {
            self.unlinked(&to)
        } else {
            (Vec::new(), Vec::new())
        };
        for c in &mut self.caused {
            if let Some(now) = c.now.as_deref().and_then(|p| moved(p, &from, &to)) {
                c.now = Some(now);
            }
        }
        for path in self.paths.values_mut() {
            if let Some(now) = moved(path, &from, &to) {
                *path = now;
            }
        }
        let keys: Vec<String> = self.pending.keys().cloned().collect();
        for key in keys {
            if let Some(now) = moved(&key, &from, &to)
                && let Some(pending) = self.pending.remove(&key)
            {
                self.pending.insert(now, pending);
            }
        }
        self.bad = std::mem::take(&mut self.bad)
            .into_iter()
            .map(|(p, s)| (moved(&p, &from, &to).unwrap_or(p), s))
            .collect();
        if self.faults.lose_unsynced {
            self.entries.push(Entry {
                parent: parent(&to).to_owned(),
                undo: Undo::Renamed {
                    from,
                    to,
                    over,
                    caused,
                    unreadable,
                },
            });
        }
    }

    fn sectors(&self, offset: u64, len: u64) -> Range<u64> {
        let s = self.faults.geometry.sector();
        offset / s..(offset + len).div_ceil(s)
    }

    fn read(&mut self, files: &Files, id: u64, path: String, offset: u64, out: Outcome) -> Outcome {
        let (mut buf, n) = match out {
            Outcome {
                buf: Some(buf),
                result: Ok(Done::Read(n)),
            } => (buf, n),
            out => return out,
        };
        let n = n as u64;
        let unreadable = self
            .sectors(offset, n)
            .any(|s| self.bad.contains(&(path.clone(), s)));
        let faults = self.faults_for(&path);
        match decide_read(&mut self.rng, &faults, offset, n, unreadable) {
            ReadFate::Latent { sector } => {
                self.bad.insert((path.clone(), sector));
                self.cause(
                    id,
                    &path,
                    DamageKind::Latent { sector },
                    Mark::Unreadable(sector),
                );
                return Outcome {
                    buf: Some(buf),
                    result: Err(IoError::Failed),
                };
            }
            ReadFate::Unreadable => {
                return Outcome {
                    buf: Some(buf),
                    result: Err(IoError::Failed),
                };
            }
            ReadFate::Corrupt { byte, bit }
                if !self.writing(&path, byte / self.faults.geometry.sector()) =>
            {
                buf[(byte - offset) as usize] ^= bit;
                let Ok(left) = self.rot(files, &path, byte, bit) else {
                    return Outcome {
                        buf: Some(buf),
                        result: Err(IoError::Failed),
                    };
                };
                self.cause(id, &path, DamageKind::Corrupt { byte, bit }, left);
            }
            ReadFate::Corrupt { .. } | ReadFate::Clean => {}
        }
        let moved = decide_moved(&mut self.rng, &faults, n) as usize;
        Outcome {
            buf: Some(buf),
            result: Ok(Done::Read(moved)),
        }
    }

    /// Returns whether a write in flight to the file at `path` covers sector number `sector`.
    fn writing(&self, path: &str, sector: u64) -> bool {
        let size = self.faults.geometry.sector();
        self.inflight.values().any(|h| {
            matches!(h, Hook::Written { path: p, bytes }
                if p == path && bytes.start < (sector + 1) * size && sector * size < bytes.end)
        })
    }

    /// Flip the bits `bit` of the stored byte at offset `byte` of the file at `path`, and of the
    /// contents a crash may put back there. Returns the mark of the byte as it leaves it.
    ///
    /// Precondition: no write in flight covers the byte's sector.
    fn rot(&mut self, files: &Files, path: &str, byte: u64, bit: u8) -> io::Result<Mark> {
        let sector = self.faults.geometry.sector();
        let start = byte / sector * sector;
        let fd = OpenOptions::new()
            .read(true)
            .write(true)
            .open(files.path(path))?;
        let mut stored = held(&fd, start, sector as usize)?;
        let at = usize::try_from(byte - start).expect("a sector's offsets fit a usize");
        let Some(b) = stored.get_mut(at) else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        *b ^= bit;
        let left = *b;
        put(&fd, start, &AlignedBuf::from_slice(&stored))?;
        if let Some(p) = self.pending.get_mut(path) {
            if let Some(base) = p.base.get_mut(&(byte / sector)) {
                base[at] ^= bit;
            }
            for Unforced { offset, bytes, .. } in &mut p.writes {
                if let Some(b) = byte
                    .checked_sub(*offset)
                    .and_then(|k| bytes.get_mut(k as usize))
                {
                    *b ^= bit;
                }
            }
        }
        Ok(Mark::Holds(vec![(byte, vec![left])]))
    }

    fn admit_write(
        &mut self,
        files: &Files,
        id: u64,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> Result<(Op, After), Outcome> {
        let Some(path) = self.paths.get(&file).cloned() else {
            let after = self.after(id, Hook::Nothing);
            return Ok((Op::Write { file, offset, buf }, after));
        };
        let fd = files.file(file);
        let len = buf.len() as u64;
        let file_len = match fd.metadata() {
            Ok(m) => m.len(),
            Err(e) => {
                return Err(Outcome {
                    buf: Some(buf),
                    result: Err(error(&e)),
                });
            }
        };
        let faults = self.faults_for(&path);
        let target = match decide_write(&mut self.rng, &faults, offset, len, file_len) {
            WriteFate::Full => {
                return Err(Outcome {
                    buf: Some(buf),
                    result: Err(IoError::Full),
                });
            }
            WriteFate::Fail { landed } => {
                for part in landed {
                    let at = (part.start - offset) as usize..(part.end - offset) as usize;
                    let part_buf = AlignedBuf::from_slice(&buf[at]);
                    let Ok(()) = self.land(&fd, &path, id, part.start, &part_buf) else {
                        break;
                    };
                }
                return Err(Outcome {
                    buf: Some(buf),
                    result: Err(IoError::Failed),
                });
            }
            WriteFate::Lost => {
                self.lost.push(LostWrite { path, offset, len });
                return Err(Outcome {
                    buf: Some(buf),
                    result: Ok(Done::Written),
                });
            }
            WriteFate::At(target) => target,
        };
        let olds = if target == offset {
            Ok(None)
        } else {
            held(&fd, target, buf.len())
                .and_then(|under| Ok(Some((under, held(&fd, offset, buf.len())?))))
        };
        let Ok(olds) = olds else {
            return Err(Outcome {
                buf: Some(buf),
                result: Err(IoError::Failed),
            });
        };
        if self.record(&fd, &path, id, target, &buf).is_err() {
            return Err(Outcome {
                buf: Some(buf),
                result: Err(IoError::Failed),
            });
        }
        if let Some((under, old)) = olds {
            let landed = target..target + len;
            let mut runs = self.differing(target, &buf, &under);
            let stale = offset..offset + old.len() as u64;
            if stale.end <= landed.start || landed.end <= stale.start {
                runs.extend(self.differing(offset, &old, &buf));
            }
            let kind = DamageKind::Misdirected {
                offset,
                target,
                len,
            };
            self.cause(id, &path, kind, Mark::Holds(runs));
        }
        let op = Op::Write {
            file,
            offset: target,
            buf,
        };
        let bytes = target..target + len;
        let after = self.after(id, Hook::Written { path, bytes });
        Ok((op, after))
    }

    /// Returns the sectors' worth of `bytes`, from offset `at`, that differ from `other` at the
    /// same positions, each with its offset; past `other`'s end every byte differs.
    fn differing(&self, at: u64, bytes: &[u8], other: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let size = self.faults.geometry.sector();
        let mut out = Vec::new();
        let mut from = at;
        let end = at + bytes.len() as u64;
        while from < end {
            let to = ((from / size + 1) * size).min(end);
            let (lo, hi) = ((from - at) as usize, (to - at) as usize);
            if other.get(lo..hi) != Some(&bytes[lo..hi]) {
                out.push((from, bytes[lo..hi].to_vec()));
            }
            from = to;
        }
        out
    }

    /// Write `bytes` at `offset` of the file at `path` for the op admitted as `id`, remembering
    /// what it replaces.
    fn land(
        &mut self,
        fd: &File,
        path: &str,
        id: u64,
        offset: u64,
        bytes: &AlignedBuf,
    ) -> io::Result<()> {
        self.record(fd, path, id, offset, bytes)?;
        put(fd, offset, bytes)?;
        self.rewritten(id, path, offset..offset + bytes.len() as u64);
        Ok(())
    }

    /// Remember the write admitted as `id` of `bytes` at `offset` of the file at `path`, and what
    /// it replaces.
    fn record(
        &mut self,
        fd: &File,
        path: &str,
        id: u64,
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        if !self.faults.lose_unsynced {
            return Ok(());
        }
        let sector = self.faults.geometry.sector();
        let range = self.sectors(offset, bytes.len() as u64);
        let pending = self.pending.entry(path.to_owned()).or_default();
        for s in range {
            if pending.base.contains_key(&s) {
                continue;
            }
            let mut old = held(fd, s * sector, sector as usize)?;
            old.resize(sector as usize, 0);
            pending.base.insert(s, old);
        }
        pending.writes.push(Unforced {
            op: id,
            offset,
            bytes: bytes.to_vec(),
        });
        Ok(())
    }

    fn admit_sync(&mut self, files: &Files, id: u64, file: FileId) -> Result<(Op, After), Outcome> {
        let path = self.paths.get(&file).cloned();
        let fate = decide_force(&mut self.rng, &self.faults);
        if fate == ForceFate::Fail {
            if let Some(path) = path {
                let ids = self.covers(&path, true);
                if let Some(taken) = self.take(&path, &ids) {
                    self.lose(files, &path, taken);
                }
            }
            return Err(Outcome::failed(IoError::Failed));
        }
        let ids = path.map(|p| self.covers(&p, false));
        Ok((
            Op::Sync { file },
            self.after(id, Hook::Forced(ids.unwrap_or_default())),
        ))
    }

    /// Returns the admission numbers of the completed writes to `path` no force has forced that a
    /// force admitted now covers: each that shares no sector with a write in flight, directly or
    /// through other writes sharing sectors, nor, when `beside_forces`, with a write a force in
    /// flight covers.
    fn covers(&self, path: &str, beside_forces: bool) -> BTreeSet<u64> {
        let Some(pending) = self.pending.get(path) else {
            return BTreeSet::new();
        };
        let sector = self.faults.geometry.sector();
        let span = |offset: u64, bytes: &[u8]| {
            offset / sector..(offset + bytes.len() as u64).div_ceil(sector)
        };
        let forcing: BTreeSet<u64> = self
            .inflight
            .values()
            .filter_map(|h| match h {
                Hook::Forced(ids) if beside_forces => Some(ids.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect();
        let mut stays: Vec<bool> = pending
            .writes
            .iter()
            .map(|Unforced { op: id, .. }| self.inflight.contains_key(id) || forcing.contains(id))
            .collect();
        let mut held: BTreeSet<u64> = BTreeSet::new();
        for (Unforced { offset, bytes, .. }, _) in
            pending.writes.iter().zip(&stays).filter(|(_, s)| **s)
        {
            held.extend(span(*offset, bytes));
        }
        let mut grew = true;
        while grew {
            grew = false;
            for (Unforced { offset, bytes, .. }, stay) in pending.writes.iter().zip(&mut stays) {
                if !*stay && span(*offset, bytes).any(|s| held.contains(&s)) {
                    *stay = true;
                    held.extend(span(*offset, bytes));
                    grew = true;
                }
            }
        }
        pending
            .writes
            .iter()
            .zip(stays)
            .filter(|(_, stay)| !stay)
            .map(|(Unforced { op: id, .. }, _)| *id)
            .collect()
    }

    /// Take from the writes to `path` no force has forced those admitted as `ids`, with the
    /// contents of their sectors.
    ///
    /// Precondition: no other write to `path` no force has forced shares a sector with them.
    fn take(&mut self, path: &str, ids: &BTreeSet<u64>) -> Option<Pending> {
        let sector = self.faults.geometry.sector();
        let pending = self.pending.get_mut(path)?;
        let mut taken = Pending::default();
        let (theirs, rest) = std::mem::take(&mut pending.writes)
            .into_iter()
            .partition(|Unforced { op: id, .. }| ids.contains(id));
        (taken.writes, pending.writes) = (theirs, rest);
        let sectors: BTreeSet<u64> = taken
            .writes
            .iter()
            .flat_map(|Unforced { offset, bytes, .. }| {
                offset / sector..(offset + bytes.len() as u64).div_ceil(sector)
            })
            .collect();
        for s in sectors {
            if let Some(contents) = pending.base.remove(&s) {
                taken.base.insert(s, contents);
            }
        }
        if pending.writes.is_empty() {
            self.pending.remove(path);
        }
        (!taken.writes.is_empty()).then_some(taken)
    }

    /// Force the writes admitted as `ids` that no force has forced yet: the contents a crash puts
    /// back under the writes left take them in.
    fn forced(&mut self, ids: &BTreeSet<u64>) {
        let sector = self.faults.geometry.sector();
        self.pending.retain(|_, pending| {
            let (theirs, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut pending.writes)
                .into_iter()
                .partition(|Unforced { op: id, .. }| ids.contains(id));
            pending.writes = rest;
            for Unforced { offset, bytes, .. } in theirs {
                let end = offset + bytes.len() as u64;
                for s in offset / sector..end.div_ceil(sector) {
                    let base = pending.base.get_mut(&s).unwrap_or_else(|| {
                        panic!("each sector an unforced write covers keeps its forced contents")
                    });
                    let (lo, hi) = (offset.max(s * sector), end.min((s + 1) * sector));
                    base[(lo - s * sector) as usize..(hi - s * sector) as usize]
                        .copy_from_slice(&bytes[(lo - offset) as usize..(hi - offset) as usize]);
                }
            }
            let touched: BTreeSet<u64> = pending
                .writes
                .iter()
                .flat_map(|Unforced { offset, bytes, .. }| {
                    offset / sector..(offset + bytes.len() as u64).div_ceil(sector)
                })
                .collect();
            pending.base.retain(|s, _| touched.contains(s));
            !pending.writes.is_empty()
        });
        for id in ids {
            self.ended.remove(id);
            self.ended_held.remove(id);
        }
    }

    /// Put back on the device any subset of `pending`'s writes, each whole or torn, over the
    /// contents the last force left, and the unreadable sectors those not kept whole ended. Returns
    /// the writes it dropped and tore.
    ///
    /// A file a removal or rename in flight took away lost its writes with it.
    fn lose(&mut self, files: &Files, path: &str, pending: Pending) -> Loss {
        let full = files.path(path);
        let fd = match OpenOptions::new().write(true).open(&full) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.taking(path) => {
                return Loss::default();
            }
            Err(e) => panic!("reopen {full:?} to lose its writes: {e}"),
        };
        let unit = self.faults.geometry.atomic_unit();
        let mut kept = Vec::new();
        let mut loss = Loss::default();
        let mut partial = Vec::new();
        for Unforced {
            op: id,
            offset,
            bytes,
        } in pending.writes
        {
            let len = bytes.len() as u64;
            let before = kept.len();
            match decide_unforced(&mut self.rng, &self.faults, len, true) {
                Landing::Whole => {
                    self.ended.remove(&id);
                    kept.push((offset, bytes));
                }
                Landing::Lost => {}
                Landing::Torn(mask) => {
                    for (k, &lands) in (0u64..).zip(&mask) {
                        let at = k * unit;
                        if lands {
                            let end = (at + unit).min(len);
                            kept.push((offset + at, bytes[at as usize..end as usize].to_vec()));
                        }
                    }
                    if kept.len() > before && kept.len() - before < mask.len() {
                        loss.torn += 1;
                    }
                }
            }
            if kept.len() == before {
                loss.lost += 1;
            }
            partial.push(id);
        }
        for id in partial {
            self.unended(id, &kept);
        }
        let sector = self.faults.geometry.sector();
        let end = fd
            .metadata()
            .unwrap_or_else(|e| panic!("size {full:?} to lose its writes: {e}"))
            .len();
        for (s, mut contents) in pending.base {
            let start = s * sector;
            if start >= end {
                continue;
            }
            for (offset, bytes) in &kept {
                let lo = start.max(*offset);
                let hi = (start + sector).min(offset + bytes.len() as u64);
                if lo < hi {
                    contents[(lo - start) as usize..(hi - start) as usize]
                        .copy_from_slice(&bytes[(lo - offset) as usize..(hi - offset) as usize]);
                }
            }
            let n = sector.min(end - start) as usize;
            put(&fd, start, &AlignedBuf::from_slice(&contents[..n]))
                .unwrap_or_else(|e| panic!("lose the writes to {full:?}: {e}"));
        }
        fd.sync_all()
            .unwrap_or_else(|e| panic!("force the lost writes to {full:?}: {e}"));
        loss
    }

    /// Move the faults and unreadable sectors of the files at or under `to` back under `from`,
    /// as a crash undoes their rename.
    fn moved_back(&mut self, to: &str, from: &str) {
        for c in &mut self.caused {
            if let Some(now) = c.now.as_deref().and_then(|p| moved(p, to, from)) {
                c.now = Some(now);
            }
        }
        self.bad = std::mem::take(&mut self.bad)
            .into_iter()
            .map(|(p, s)| (moved(&p, to, from).unwrap_or(p), s))
            .collect();
    }

    /// Returns whether a removal or rename in flight takes the file at `path` away.
    fn taking(&self, path: &str) -> bool {
        self.inflight.values().any(|h| match h {
            Hook::Removed { path: p, .. } => p == path,
            Hook::Renamed { from, .. } => moved(path, from, from).is_some(),
            _ => false,
        })
    }

    /// Stop the device as a power loss would, losing what the faults allow.
    ///
    /// Returns the unforced writes it dropped and tore.
    pub(crate) fn crash(&mut self, files: &Files) -> Loss {
        self.crashed = true;
        self.settle(files);
        let mut loss = Loss::default();
        for (path, pending) in std::mem::take(&mut self.pending) {
            let file = self.lose(files, &path, pending);
            loss.lost += file.lost;
            loss.torn += file.torn;
        }
        let keep = self.rng.below(self.entries.len() as u64 + 1) as usize;
        let undone: Vec<Entry> = self.entries.drain(keep..).rev().collect();
        for entry in undone {
            let r = match entry.undo {
                Undo::Create { path, dir: true } => fs::remove_dir_all(files.path(&path)),
                Undo::Create { path, dir: false } => {
                    let _ = self.gone(&path);
                    fs::remove_file(files.path(&path))
                }
                Undo::Restore {
                    path,
                    bytes,
                    caused,
                    unreadable,
                } => {
                    for k in caused {
                        self.caused[k].now = Some(path.clone());
                    }
                    self.bad
                        .extend(unreadable.into_iter().map(|s| (path.clone(), s)));
                    fs::write(files.path(&path), bytes)
                }
                Undo::RemovedDir { path } => fs::create_dir(files.path(&path)),
                Undo::Renamed {
                    from,
                    to,
                    over,
                    caused,
                    unreadable,
                } => {
                    self.moved_back(&to, &from);
                    for k in caused {
                        self.caused[k].now = Some(to.clone());
                    }
                    self.bad
                        .extend(unreadable.into_iter().map(|s| (to.clone(), s)));
                    fs::rename(files.path(&to), files.path(&from)).and_then(|()| match over {
                        Over::Nothing => Ok(()),
                        Over::EmptyDir => fs::create_dir(files.path(&to)),
                        Over::File(bytes) => fs::write(files.path(&to), bytes),
                    })
                }
            };
            match r {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    panic!("undo an unforced creation or removal: {e}")
                }
                _ => {}
            }
        }
        loss
    }
}

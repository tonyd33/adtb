use std::collections::BTreeMap;

use adtb_sys::fatal::{Stop, fail, fatal};
use adtb_sys::lock::Lock;
use adtb_sys::worker;

use crate::runtime::{
    AlignedBuf, Completion, Done, FatalIo, FileId, Io, IoError, Op, OpenFor, Runtime, ThreadId,
    Ticket, read_goes_on,
};

/// A failed storage operation.
///
/// Never derive `Debug`: without it no caller can `unwrap` or `expect` a failed operation.
#[expect(
    missing_debug_implementations,
    reason = "a failed operation would need another way to stop callers unwrapping it"
)]
pub struct Failed(IoError);

impl Failed {
    /// Returns the failure, for an operation whose failure is a stated refusal.
    pub fn cause(self) -> IoError {
        self.0
    }
}

/// The idle drivers of one database by thread, and the stop they share.
pub(crate) struct Drivers<R: Runtime> {
    idle: Lock<BTreeMap<ThreadId, Driver<R>>>,
    stop: Stop,
    reads_only: bool,
}

impl<R: Runtime> Drivers<R> {
    /// Returns the drivers of a database opening, each submitting nothing that changes a file
    /// when `reads_only`.
    pub(crate) fn new(reads_only: bool) -> Self {
        Drivers {
            idle: Lock::new(BTreeMap::new()),
            stop: Stop::default(),
            reads_only,
        }
    }

    pub(crate) fn reads_only(&self) -> bool {
        self.reads_only
    }

    /// Returns the idle driver of thread `me`, or a new one.
    pub(crate) fn take(&self, rt: &R, me: ThreadId) -> Driver<R> {
        let taken = self.idle.lock(rt).remove(&me);
        taken.unwrap_or_else(|| self.drives(rt).driver())
    }

    /// Keep `drv` as the idle driver of thread `me`.
    pub(crate) fn put(&self, rt: &R, me: ThreadId, drv: Driver<R>) {
        self.idle.lock(rt).insert(me, drv);
    }

    pub(crate) fn stop(&self) -> &Stop {
        &self.stop
    }

    /// Returns a maker of drivers over new I/O queues of `rt` that stop this database.
    pub(crate) fn drives(&self, rt: &R) -> Drives<R> {
        Drives {
            rt: rt.clone(),
            stop: self.stop.clone(),
            reads_only: self.reads_only,
        }
    }
}

/// A maker of drivers over new I/O queues of a runtime, each stopping the database of the pager
/// that made it.
#[derive(Clone, Debug)]
pub struct Drives<R: Runtime> {
    rt: R,
    stop: Stop,
    reads_only: bool,
}

impl<R: Runtime> Drives<R> {
    /// Returns a maker of drivers that stop no database.
    #[cfg(any(test, feature = "testing"))]
    pub fn alone(rt: R) -> Self {
        Drives {
            rt,
            stop: Stop::default(),
            reads_only: false,
        }
    }

    /// Returns a driver over a new I/O queue.
    pub fn driver(&self) -> Driver<R> {
        Driver::new(self.rt.clone(), self.stop.clone()).only_reading(self.reads_only)
    }

    pub fn rt(&self) -> &R {
        &self.rt
    }

    pub fn stop(&self) -> &Stop {
        &self.stop
    }
}

/// Blocking calls over one I/O queue, for a thread that waits on each op it submits.
pub struct Driver<R: Runtime> {
    rt: R,
    io: R::Io,
    ready: BTreeMap<Ticket, Completion>,
    stop: Stop,
    reads_only: bool,
}

/// Returns whether `op` could change a file or a directory.
fn changes(op: &Op) -> bool {
    match op {
        Op::Open { how, .. } => !matches!(how, OpenFor::Reading | OpenFor::Foreign),
        Op::Beneath { op, .. } => changes(op),
        Op::Read { .. }
        | Op::Size { .. }
        | Op::List { .. }
        | Op::OpenRoot { .. }
        | Op::Close { .. } => false,
        _ => true,
    }
}

impl<R: Runtime> Driver<R> {
    /// Returns a driver over a new I/O queue of `rt` whose fatal failure stops the database of
    /// `stop`.
    pub(crate) fn new(rt: R, stop: Stop) -> Self {
        let io = rt.io();
        Driver {
            rt,
            io,
            ready: BTreeMap::new(),
            stop,
            reads_only: false,
        }
    }

    /// Returns a driver over a new I/O queue of `rt` that stops no database, for I/O before a
    /// database opens or outside any.
    pub(crate) fn alone(rt: R) -> Self {
        Driver::new(rt, Stop::default())
    }

    /// Returns the driver as one that submits nothing that changes a file, when `reads_only`.
    pub(crate) fn only_reading(self, reads_only: bool) -> Self {
        Driver { reads_only, ..self }
    }

    /// Returns whether the driver submits nothing that changes a file.
    pub(crate) fn only_reads(&self) -> bool {
        self.reads_only
    }

    pub(crate) fn rt(&self) -> &R {
        &self.rt
    }

    /// Returns a driver over a new I/O queue that stops the same database.
    pub(crate) fn fork(&self) -> Self {
        Driver::new(self.rt.clone(), self.stop.clone()).only_reading(self.reads_only)
    }

    /// Stop the driver's database with `cause`, a failure of the operation `context` names, as a
    /// fatal I/O payload.
    pub(crate) fn fatal(&self, context: impl Into<String>, cause: IoError) -> ! {
        fatal(&self.stop, context, cause)
    }

    /// Stop the driver's database as [`Driver::fatal`] does, raising the failure only while the
    /// thread does not unwind.
    fn failed(&self, context: &str, cause: IoError) {
        fail(&self.stop, context, cause);
    }

    /// Returns whether `op` may run. Once a fatal I/O failure has stopped the database, only a
    /// close may: raise the failure again, or, while the thread unwinds, refuse the op.
    fn admits(&self, op: &Op) -> bool {
        matches!(op, Op::Close { .. }) || self.stop.refuse().is_ok()
    }

    /// Submit `op`.
    ///
    /// Panics:
    /// - The driver only reads, and `op` could change a file or a directory.
    fn submit(&mut self, op: Op) -> Ticket {
        assert!(
            !(self.reads_only && changes(&op)),
            "an open that only reads submits no {:?}",
            op.kind()
        );
        self.io.submit(op)
    }

    /// Block until `ticket` completes. A scheduler's worker hands on the completions on its own
    /// queue meanwhile, running none of the connections they wake.
    fn wait(&mut self, ticket: Ticket) -> Completion {
        loop {
            if let Some(c) = self.ready.remove(&ticket) {
                return c;
            }
            match self.io.poll() {
                Some(c) => {
                    self.ready.insert(c.ticket, c);
                }
                None => {
                    worker::hand_on();
                    self.rt.park();
                }
            }
        }
    }

    /// Run `op` to completion and hand back its outcome, a failure included.
    pub(crate) fn attempt(&mut self, op: Op) -> Result<Done, Failed> {
        self.run(op).result.map_err(Failed)
    }

    /// Run `op` to completion if [`Driver::admits`] it. An op it refuses completes with the
    /// cause of the failure that stopped the database.
    pub fn run(&mut self, op: Op) -> Completion {
        if !self.admits(&op) {
            let cause = self.stop.stopped().map(FatalIo::cause);
            return Completion {
                ticket: Ticket::NONE,
                buf: None,
                result: Err(cause.expect("a refused op's database is stopped")),
            };
        }
        let t = self.submit(op);
        self.wait(t)
    }

    /// Run `op` if [`Driver::admits`] it, stopping the database at its failure as
    /// [`Driver::failed`] does.
    fn run_or_stop(&mut self, context: &str, op: Op) {
        if !self.admits(&op) {
            return;
        }
        let t = self.submit(op);
        if let Err(e) = self.wait(t).result {
            self.failed(context, e);
        }
    }

    pub(crate) fn create_new(&mut self, path: &str) -> Result<(FileId, u64), Failed> {
        let path = path.to_owned();
        match self.attempt(Op::CreateNew { path })? {
            Done::Opened { file, len } => Ok((file, len)),
            other => unreachable!("exclusive create completed as {other:?}"),
        }
    }

    /// Open the file at `path`, to read alone when the driver only reads, else creating it when
    /// `create` and absent. Returns it and its length.
    pub fn open(&mut self, path: &str, create: bool) -> Result<(FileId, u64), Failed> {
        let path = path.to_owned();
        let how = if self.reads_only {
            OpenFor::Reading
        } else {
            OpenFor::writing(create)
        };
        match self.attempt(Op::Open { path, how })? {
            Done::Opened { file, len } => Ok((file, len)),
            other => unreachable!("open completed as {other:?}"),
        }
    }

    /// Returns `len` bytes at `offset`, zero past the end of the file, and how many of them the
    /// file holds: fewer than `len` only where it ends.
    pub fn read(
        &mut self,
        file: FileId,
        offset: u64,
        len: usize,
    ) -> Result<(AlignedBuf, usize), Failed> {
        let buf = AlignedBuf::zeroed(len);
        let c = self.run(Op::Read { file, offset, buf });
        let (Done::Read(n), Some(mut buf)) = (c.result.map_err(Failed)?, c.buf) else {
            unreachable!("a read returns its count and its buffer")
        };
        if !read_goes_on(n, len) {
            return Ok((buf, n));
        }
        let (rest, more) = self.read(file, offset + n as u64, len - n)?;
        buf[n..].copy_from_slice(&rest);
        Ok((buf, n + more))
    }

    /// Run `ops`, all in flight at once, unless the database is stopped. Returns the first failure
    /// once every one has completed.
    fn all(&mut self, ops: impl Iterator<Item = Op>) -> Result<(), Failed> {
        if self.stop.refuse().is_err() {
            return Ok(());
        }
        let tickets: Vec<Ticket> = ops.map(|op| self.submit(op)).collect();
        let mut done = Ok(());
        for t in tickets {
            done = done.and(self.wait(t).result.map(drop));
        }
        done.map_err(Failed)
    }

    /// Write every buffer at its offset of `file`, all in flight at once, unless the database is
    /// stopped.
    pub(crate) fn write_all(&mut self, writes: Vec<(FileId, u64, AlignedBuf)>) {
        let op = |(file, offset, buf)| Op::Write { file, offset, buf };
        if let Err(e) = self.all(writes.into_iter().map(op)) {
            self.failed("write", e.0);
        }
    }

    pub(crate) fn sync_all(&mut self, files: &[FileId]) {
        if let Err(e) = self.sync_with_names(files, &[]) {
            self.failed("sync", e.0);
        }
    }

    /// Force every file of `files` and the names in every directory of `dirs`, all in flight at
    /// once. A failure stops no database.
    pub(crate) fn sync_with_names(
        &mut self,
        files: &[FileId],
        dirs: &[&str],
    ) -> Result<(), Failed> {
        let files = files.iter().map(|&file| Op::Sync { file });
        let names = dirs.iter().map(|&dir| Op::SyncDir { dir: dir.into() });
        self.all(files.chain(names))
    }

    pub(crate) fn sync_dir(&mut self, dir: &str) {
        let dir = dir.to_owned();
        self.run_or_stop("directory sync", Op::SyncDir { dir });
    }

    pub(crate) fn allocate(&mut self, file: FileId, len: u64) {
        self.run_or_stop("allocate", Op::Allocate { file, len });
    }

    /// Create the directory `dir` if it is absent.
    pub(crate) fn create_dir(&mut self, dir: &str) {
        let dir = dir.to_owned();
        self.run_or_stop("create directory", Op::CreateDir { dir });
    }

    pub(crate) fn size(&mut self, file: FileId) -> u64 {
        match self.run(Op::Size { file }).result {
            Ok(Done::Size(len)) => len,
            Ok(other) => unreachable!("size completed as {other:?}"),
            Err(e) => self.fatal("size", e),
        }
    }

    pub fn close(&mut self, file: FileId) {
        if let Err(e) = self.run(Op::Close { file }).result {
            self.failed("close", e);
        }
    }

    pub fn remove(&mut self, path: &str) {
        let op = Op::Remove {
            path: path.to_owned(),
        };
        if !self.admits(&op) {
            return;
        }
        let t = self.submit(op);
        match self.wait(t).result {
            Ok(_) | Err(IoError::NotFound) => {}
            Err(e) => self.failed("remove", e),
        }
    }
}

adtb_sys::debug_name!([R: Runtime] Driver<R>);

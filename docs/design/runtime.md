# Runtime

The engine in `adtb` reaches the operating system only through the
interfaces of this file. Each has a real implementation and a simulated
one in `adtb-sim`; the engine may rely on nothing of either beyond what
is stated here.

## 1. Time, threads and randomness

The engine has interfaces for time, threads and randomness, and they
are the only callers of the real implementations. Every thread, timer
and random draw of the engine goes through them, so a simulated run is
replayed exactly by its seed (§5).

Precondition on every dependency of `adtb`: it takes no ambient time,
threads or randomness. Pure libraries (checksums, hashing, decimal
arithmetic) meet it; runtimes do not.

The interfaces, with the I/O interface of §2, are defined in
`adtb-sys` as the module `runtime`, so that the backends `adtb-sys`
holds implement them, and `adtb` re-exports the module as
`adtb::runtime`. The engine is generic over one `Runtime`, a cloneable
handle that every thread of the engine shares:

```text
trait Clock   { fn now(&self) -> Instant; fn wall(&self) -> SystemTime; }
trait Threads { fn spawn(&self, name, body) -> ThreadId; fn spawn_daemon(&self, name, body) -> ThreadId;
                fn current(&self) -> ThreadId;
                fn park(&self); fn unpark(&self, ThreadId); fn yield_now(&self);
                fn lock_wait(&self) -> LockWait;
                fn join(&self, ThreadId); }
trait Entropy { fn next_u64(&self) -> u64; fn fill(&self, &mut [u8]); }
trait Runtime: Clock + Threads + Entropy + Clone + Send + Sync { type Io: Io; fn io(&self) -> Self::Io;
                fn host(&self) -> Result<HostSize, HostUnread>; }
```

Postconditions every runtime must meet:

- `now` never goes backwards within one process. An `Instant` is a
  count of nanoseconds from an origin the runtime picks, and means
  nothing in another process; it is never written to the file.
- `wall` may jump in either direction.
- `park` blocks the calling thread until its wake token is set, then
  clears the token. `unpark` sets a thread's token. A token set before
  the `park` is not lost; `park` may also return spuriously.
  `unpark` of a thread that has returned does nothing. One by a thread
  that unwinds sets the token too.
- `lock_wait` says how a thread waits for a lock of `adtb-sys::lock`
  another thread holds ([sys.md §1](sys.md#1-safe-types)): `Block` in the
  host, or `Yield` between tries. Every runtime states it. The host's
  answers `Block` and the simulator, which switches threads only inside
  calls to these interfaces, `Yield`.
- `join` returns once the thread has returned from its body.
- `spawn_daemon` starts a thread as `spawn` does. Real threads need
  nothing more: a host process ends without them. Only the simulator
  treats a daemon differently.
- A panic in any thread crashes the process
  ([README.md §4](README.md#4-errors)), except a `FatalIo` payload on a
  thread the engine spawned, which ends only that thread (§4).
- `host` returns the machine's physical memory in bytes and the cores
  the process may run on, at least one, or a `HostUnread` naming which
  of them could not be read and why. It never answers a guess. The
  simulator answers what the run last stated, 1 GiB and 8 cores until
  it states another or a failure.

Preconditions on the engine:

- A thread that waits on memory another thread writes, a spin on a
  latch among them, calls `yield_now` or `park` on every iteration.
  The simulator switches threads only inside calls to these
  interfaces and, when its configuration enables them, at the switch
  points of page memory ([sys.md §1](sys.md#1-safe-types)), so a wait
  that never calls them never ends there.
- Every call into these interfaces, and every page memory switch
  point, may hand the processor to another thread or unwind the
  calling thread on a crash. The engine leaves no in-memory structure
  half-updated across one: another thread may observe it there, and a
  crash may stop the thread there with only its destructors run.
- No destructor blocks on these interfaces. A crash stops every thread
  wherever it is; the simulator unwinds them and runs destructors, and
  a destructor that waits for a completion cannot be answered.

Timers are ops of the I/O interface (§2), so a timer completes on the
same queue as the I/O a worker waits for.

Rulings: project/arch/deps/escape/no-ambient

## 2. I/O interface

The engine has no async runtime dependency. Each worker thread runs
the engine's own event loop over one I/O interface:

```text
trait Io {
  fn submit(&mut self, op: Op) -> Ticket;
  fn poll(&mut self) -> Option<Completion>;
  fn ready(&self) -> bool;
}
struct Worker<I: Io> { io: I, morsels: Queue, ... }
```

The interface has three implementations:

| Backend | Where |
| --- | --- |
| `io_uring` | Linux |
| A pool of threads doing blocking `pread` and `pwrite` | Linux where `io_uring` is unavailable, and other systems with their own direct I/O flag |
| The simulator | `adtb-sim` (§5) |

The simulator controls every thread and every completion through this
interface.

The real runtime is `adtb_sys::os::OsRuntime` (Linux):

```text
OsRuntime::try_new(root, backend) -> Result<OsRuntime, Unavailable>   // paths are relative to root
OsRuntime::new(root, backend) -> OsRuntime                            // panics where try_new errs
OsRuntime::on_host(root, entries, threads) -> OsRuntime               // Uring where try_new admits it, else Pool
enum Backend { Pool { threads }, Uring { entries } }
enum Unavailable { Refused(io::Error), Missing(op) }
```

A caller picks the backend at construction. `Backend::Uring` needs
Linux 5.15 or later; `try_new` refuses it with `Unavailable` when the
host has no io_uring, denies `io_uring_setup` (a sandbox or
`kernel.io_uring_disabled`), or lacks one of the operations it runs.
`Backend::Pool` is never refused. `on_host` tries `Uring` first and
falls back to `Pool` on any `Unavailable`; nothing falls back after
construction.

Both backends meet every postcondition below and open every file with
the same direct I/O flags, so the same alignment rules hold: where the
file system enforces them, a `Read` or `Write` whose offset or length
is not a multiple of the logical block size completes with `Failed`
and returns its buffer. They differ only in cost:

- `Pool` runs each op as one blocking system call on one of `threads`
  threads, so at most `threads` ops are in the kernel at once.
- `Uring` submits ops to one ring of `entries` slots and completes
  them on one reaping thread; ops beyond `entries` wait in submission
  order for a free slot. `List` has no io_uring operation and runs on a
  one-thread pool; `Close` completes on the submitting thread.

Its threads are host threads, its clock is `CLOCK_MONOTONIC` and its
entropy is `getrandom`. A panic in any of its threads, the backend's
own included, aborts the process. Every file it opens but one for
`Foreign` is opened with `O_DIRECT`, so a file system without direct I/O fails `Open` with
`Failed`.

It injects the faults of §3 into the ops on its files when made with
a fault policy, with the same meaning under either backend:

```text
OsRuntime::with_faults(root, backend, Faults {
  seed, torn_p, corrupt_p, misdirect_p, lost_write_p, latent_p, short_p, fail_p,
  lose_unsynced: true, no_space, geometry: Geometry::sectors(4096),
}) -> OsRuntime
rt.set_faults(faults)   // from now on; what earlier faults left stays; the sector and atomic unit stay
rt.crash() -> Loss { lost, torn }
rt.damage() -> [Damage { op, path, kind: Latent { sector } | Corrupt { byte, bit }
                                        | Misdirected { offset, target, len } }]
rt.lasting() -> [Lasting { damage, path, bytes }]  // those the device still holds, and where
rt.spare(prefixes)       // from now on, no damage to files under these paths
rt.restarted() -> OsRuntime
```

`Faults` is the one fault policy of §3, shared with the simulator
(§5). Each `_p` is the chance of its fault per op that can suffer it,
decided as §3 states from a generator seeded by `seed`, in the order
the host runs the backend's threads, so a seed does not replay a run.
With `no_space`, a write past a file's end and an allocate that grows
a file complete with `Full` and change nothing. Its geometry's
`sector` is a multiple of `AlignedBuf::ALIGN`, or `with_faults` panics.

Under either backend the device's geometry, its `sector` and
`atomic_unit`, is fixed for the runtime's life: `set_faults` panics
when the faults it is given change either.

Postconditions of a runtime with faults:

- The injector models a `Sync` as covering the writes to its file
  completed before it was admitted, except one sharing a sector with a
  write still in flight, directly or through other such writes; those
  stay unforced even when the `Sync` succeeds. A device forces every
  completed write. A `Sync` that succeeds forces what it covers
  whatever another `Sync` covering the same writes does.
- A failed `Sync` leaves on the device any subset of the writes it
  would have forced, and a later `Sync` of the file succeeds without
  the rest, as ext4, XFS and Btrfs mark pages clean after a failed
  `fsync`. A write sharing a sector, directly or through other such
  writes, with one a `Sync` still in flight covers is left to that
  `Sync`.
- `damage` returns each latent sector, flipped bit and misdirected
  write the faults caused, in order: `op` is the number of ops the
  runtime admitted before the one that caused it, and `path` the file
  it named then. `byte`, `sector`, `offset` and `target` are positions
  in that file; the page a position falls in is for the caller to
  derive. A misdirected write damages both where it landed and the
  offset it missed, which keeps what it held before. `lasting` returns
  those the device still holds, with the file as now named and the byte
  ranges that hold them: a sector still unreadable until a write reaches
  it, a write a crash loses never having reached it; or the flipped
  byte, or a sector's worth of bytes a misdirected write left at either
  offset that differ from what was meant to be there, while they still
  hold what the fault left and no write admitted after the fault has
  reached them as meant, a write a crash loses never having reached
  them.
- `spare` stops reads and writes of files under the given path
  prefixes from drawing a latent sector, a flipped bit or a misdirected
  write; failures, lost writes and the losses of a crash still apply.
- A read that flips a bit flips it in the sector as stored when the
  read completes, never reverting a write completed since; a write in
  flight over that sector leaves the read clean.
- `restarted` returns a runtime over the same directory and backend,
  as after a power cycle: it injects no faults, keeps the sectors left
  unreadable and reports the same damage. Every op the old runtime
  admits after it completes with `Failed`.
- `crash` leaves the files as a crash stop does (§3): with
  `lose_unsynced`, any subset of the writes no completed `Sync` covers,
  each whole or, with `torn_p`, in any subset of its atomic units, and
  any prefix of the creations and removals no completed `SyncDir`
  covers. Every op admitted after it completes with `Failed`. An op
  the device runs across it completes with `Failed`: a write may land,
  whole or in part, after the crash; a creation, removal or rename the
  device finished before the crash counts among the unforced ones, and
  a `Sync` it did not complete forces nothing. Dropping the runtime
  returns once every admitted op has completed, so a new runtime over
  the directory, the restart, sees no later write.

Data pages and the log are read and written with direct I/O
(`O_DIRECT` on Linux): the page pool is the only cache, and write
errors return from the write itself. A commit still forces the device
cache with `fdatasync`
([storage.md §5.3](storage.md#53-blocks-and-segments)).

On macOS direct I/O is `F_NOCACHE` and the device flush is
`F_FULLFSYNC`; on Windows both come from unbuffered, write-through
handles.

`Runtime::io` returns a new, empty queue; each worker owns one. An op
is one of:

```text
enum Op {
  Open     { path, how }             // -> Opened { file, len }; how: Reading, Writing, Creating or Foreign
  CreateNew { path }                 // -> Opened { file, len: 0 }; Exists when the name is taken
  Read     { file, offset, buf }     // -> Read(n); 0 at the end of the file
  Write    { file, offset, buf }     // -> Written; the whole buffer
  Size     { file }                  // -> Size(len)
  Allocate { file, len }             // -> Allocated; the file is at least len bytes, new bytes zero
  Sync     { file }                  // -> Synced; fdatasync
  SyncDir  { dir }                   // -> Synced; fsync of the directory
  List     { dir }                   // -> Listed(paths) of its entries, in no particular order
  Remove   { path }                  // -> Removed
  RemoveDir { path }                 // -> Removed; the directory is empty
  Rename   { from, to, replace }     // -> Renamed; within a directory or into its parent
  CreateDir { dir }                  // -> Created, or Present when it is a directory already
  Close    { file }                  // -> Closed
  Timer    { at }                    // -> Fired, once now() >= at
}
struct Completion { ticket, buf: Option<AlignedBuf>, result: Result<Done, IoError> }
enum IoError { NotFound, Exists, NotADirectory, Outside, Irregular, Full, Failed }
op.kind() -> OpKind   // the op's variant without its arguments: Open, CreateNew, ..., Timer
```

A `Ticket` is made only by a backend, for an op submitted to it, with
`Ticket::new(n)`, and names the op only among the ops of the queue it
was submitted on; `Ticket::NONE` names an op the driver refuses
without submitting it. A simulated process that has stopped, or a
panicking thread of one, completes each op submitted to it failed
without running it. `clippy.toml` refuses `Ticket::new` at every other
site, and each backend calls it under an `expect`.

Paths are relative to the database directory, separated by `/`; the
empty path is the database directory itself, which always exists. A
`FileId` names a file opened by this process and stays valid after the
file is removed, until it is closed.

Preconditions:

- The offset and length of a `Read` or `Write` are multiples of the
  device's logical block size, and its buffer is an `AlignedBuf`
  ([sys.md §1](sys.md#1-safe-types)).
- `Close` is submitted with no other op on the file in flight, and the
  `FileId` is never used after it.

Postconditions every backend must meet:

- Every op submitted completes exactly once. Completions arrive in any
  order relative to submission.
- The completion of an op unparks the thread that submitted it (§1),
  so a worker with nothing to run polls its queue and parks.
- A write error is reported in the completion of that write.
- A buffer handed to the backend stays owned by it until its
  completion is polled ([sys.md §2](sys.md#2-unsafe-invariants)); the
  completion returns it.
- A `Read` moves the first `n` bytes of its buffer: none at or past the
  end of the file, and otherwise a whole number of 512 byte blocks unless
  the file ends inside one. A count short of the buffer is so the end of
  the file only when it is 0 or no whole number of blocks; else the reader
  goes on from there, as `Driver::read` does, which answers how many bytes
  the file holds. The real backends go on themselves until the buffer is
  whole or the file ends, so only an injected fault (§3) leaves a count
  short before the end.
- `Sync` forces every write to the file that completed before the
  `Sync` was submitted; `SyncDir` forces every creation and removal in
  the directory that completed before it was submitted. Nothing else
  is forced by them.
- `Open` for `Reading` needs no permission to write the file. A `Write`
  to a file it opened, and an `Allocate` that would extend it, complete
  with `Failed` and change nothing.
- `Open` for `Foreign` opens a file the process did not make, to read. It
  completes with `Irregular`, at once, when the path names anything
  but a regular file: a directory, a device, a pipe or a socket.
- `Open` for `Creating` and `CreateDir` complete with `NotFound` when
  the parent directory is absent; `Open` for anything else, `List` and
  `Remove` do when their path is absent.
- An op that fails because the device or the process's quota has no
  space left completes with `Full`, never `Failed`. A `Write` that
  completes with `Full` may have changed any of its blocks.
- `Size`, like `len` at `Open`, counts every write and allocation to
  the file that completed before the op was submitted.
- `List` returns the full paths of the entries of any kind in the
  directory, and completes with `NotADirectory` when a component of its
  path is a file.
- `CreateNew` and `CreateDir` complete with `Exists` when an entry of
  another kind has the name, a dangling symbolic link included. `CreateDir`
  completes with `NotADirectory` when a directory above it is a file.
- `Remove` of a directory and `RemoveDir` of a directory holding entries
  complete with `Failed`; `RemoveDir` of a file completes with
  `NotADirectory`, and of an absent path with `NotFound`.
- A crash that loses the creation of a directory loses every file and
  directory under it, whatever forces they had.
- `Close` forces nothing; the file's data and name stay as they were.

- `Rename` moves a file or a directory, with all under it, atomically,
  from one directory to the same or another, on one filesystem. It
  completes with `Exists` when `to` is taken, except that a directory
  replaces an empty directory and, with `replace`, a file replaces a
  file. It completes with `NotFound` when `from` or the directory of
  `to` is absent, `NotADirectory` when a directory above them is a
  file, and `Failed` when `to` is under the directory `from`. A
  `FileId` stays valid across it.
- A `Rename` is forced once `SyncDir` has completed after it on the
  directory of `from` and on the directory of `to`. Until then a crash
  keeps it whole or loses it whole, so the entry is at exactly one of
  the names. `SyncDir` of an absent
  directory completes with `NotFound`.
- `Open`, `CreateNew`, `Remove` and `RemoveDir` complete with
  `NotADirectory` when a directory above their path is a file.

Rulings: project/arch/runtime/own-loop, buffer/io-path/direct, buffer/async/uring-fallback, buffer/platform/linux-first

### 2.1 Sockets

The server's transports and the clients that tests drive reach sockets
through ops of this interface, submitted on a queue as file ops are,
and the simulator runs them over the network of §5.1. No thread of the
engine or the server blocks in a socket system call.

A socket is named by an id of its own kind: no file op takes it, and
no socket op takes a `FileId`. An address is a Unix stream socket path,
absolute on the host and never relative to the runtime's directory, or
a numeric TCP address and port; port 0 binds a free port.

| Op | Completes with |
| --- | --- |
| `Listen` | a listening socket and the address it bound; `Exists` when the address is taken |
| `Accept` | a connected socket, the peer's address and, on a Unix socket, the peer's credentials |
| `Connect` | a connected socket; `Refused` when nothing accepts at the address; `NotFound` when a Unix path is absent |
| `Recv` | the count of bytes received into its buffer, at least one, or zero at the end of the peer's stream |
| `Send` | the count of bytes of its buffer sent, at least one |
| `Shutdown` | done, the socket's sending side or both sides shut |
| `CloseSocket` | done, the socket released |
| `Cancel` | done, once the op it names has completed |
| `UserName` | the name of the host's user with a user id; `NotFound` when it has none |

Preconditions:

- At most one `Recv` and one `Send` are in flight on a connected
  socket at a time, and at most one `Accept` on a listening socket.
- `Cancel` names a socket op submitted on the same queue whose
  completion has not been polled.
- `CloseSocket` is submitted with no other op on the socket in flight, and
  the socket's id is never used after it.
- No runtime is dropped with a socket op in flight. A socket op waiting
  on its peer completes only when the peer acts, the connection fails,
  or a `Shutdown` or `Cancel` ends it, and dropping the runtime waits
  for every admitted op (§2).

Postconditions every backend must meet:

- A connected socket receives the bytes its peer sent, in order, with
  no gap and no repeat, until the stream ends or the connection fails.
  A `Recv` or a `Send` may move fewer bytes than its buffer holds; the
  caller submits the rest.
- A socket op waiting on its peer holds no backend thread and delays no
  file op: file ops are admitted to the backend as if it were absent.
- A connection the peer reset, or whose peer process ended, completes
  the `Recv` and `Send` on it with `Reset`, or a `Recv` with zero when
  the peer's end closed cleanly first. A `Send` to a failed connection
  raises no signal in the process.
- After a `Shutdown` of both sides, each op in flight on the socket
  completes without waiting on the peer: a `Recv` with zero or `Reset`,
  a `Send` with a count or `Reset`. After a `Shutdown` of the sending
  side, the peer receives every byte sent before it, then the end of
  the stream.
- `Cancel` completes its target with `Canceled` unless the target
  completed first, then completes itself. After a `Recv` or `Send`
  completes `Canceled`, the socket's place in the stream is unknown, and
  it takes only `Shutdown` and `CloseSocket`. A listening socket whose
  `Accept` was canceled may accept again.
- The credentials `Accept` returns on a Unix socket are the user id,
  group id and process id the kernel recorded for the peer when it
  connected (`SO_PEERCRED`), whatever the peer does later. The backend
  reads them; no byte the peer sends reaches them. A TCP socket has
  none.
- Every socket is opened close-on-exec, so a process the runtime's host
  spawns inherits none.
- A socket op's failure is an operating error of its connection: it
  raises no `FatalIo`, sets no database's `Stop` (§4) and ends no
  thread.

Socket ops add the errors `Reset`, `Refused` and `Canceled` to
`IoError`. Each failure of a socket op has one:

| Error | Failure |
| --- | --- |
| `Reset` | an established connection was reset, broke or timed out |
| `Refused` | a `Connect` that nothing accepted: refused, unreachable or timed out |
| `Canceled` | a `Cancel` took the op |
| `Exists` | a `Listen` on an address in use |
| `NotFound` | a `Connect` to a Unix path that is absent |
| `Full` | the process or host is out of descriptors or socket memory |
| `Failed` | any other failure |

Under `Uring`, `Accept`, `Connect`, `Recv`, `Send`, `Shutdown` and
`Cancel` are operations of a second ring of the same entries, whose
completions the one reaping thread takes and which keeps every
completion the kernel posts, so the socket ops waiting on their peers
hold no entry of the file ring. The reaping thread reads an accepted
Unix socket's credentials before it completes the `Accept`; `Listen`
and `CloseSocket` complete on the submitting thread, as a file's
`Close` does, and `UserName` runs on the one-thread pool. `try_new`
refuses `Uring` with `Unavailable` when the host lacks one of these
operations or a completion queue that drops nothing, so `on_host`
falls back to `Pool`. Under `Pool`, sockets are non-blocking: a pool thread makes an
op's system call, and when it would block, hands the op to the backend's
one readiness thread, which returns it to the pool once the socket is
ready. `Cancel` withdraws an op waiting for readiness or for a pool
thread; an op a pool thread is running completes with its own result.
A Unix `Connect` whose listener's backlog is full completes `Refused`
at once, as the host's non-blocking connect does. Under either, an op's
completion unparks the thread that submitted it, as in §2. `with_faults`
injects no fault into a socket op.

Rulings: net/transport/tcp, net/transport/unix, net/authn/peer, net/server/async, project/arch/runtime/own-loop

### 2.2 The worker loop

The scheduler's workers run the engine's steps and the server's
connections over socket ops of §2.1 without parking on a socket.

Postconditions of the scheduler:

- Each worker owns one queue for its life. Before it takes a task or a
  step, and before it parks, it polls the queue, hands each completion
  to the step that submitted the op and wakes that step. A completion
  no step submitted crashes the process.
- A step that needs a socket op submits it on its worker's queue and
  returns waiting; it never waits for the completion on the worker. Its
  next step may run on another worker; the completion still arrives on
  the submitting worker's queue.
- A completion waits at most until the worker it arrived on ends its
  current task or step, or reaches the next stop check of a statement
  it runs: before each morsel an operator takes and each read or write
  of the statement's spill file, a worker hands each completion on its
  queue to its connection and wakes an idle worker for each connection
  made ready. A stop check that finds its queue empty, by `ready`,
  which neither blocks nor yields, does nothing more.
- A worker that waits inside a step for storage I/O or for a commit to be
  durable, its own or another thread's, hands on the completions on its
  queue in the same way before each park of the wait
  (`adtb_sys::worker::hand_on`). Handing on runs no connection step and
  no call on the waiting stack: it puts each completion in its
  connection's inbox, marks the connection ready and unparks the idle
  workers. A connection made ready while no worker is idle runs once one
  ends its step.
- A worker that waits for a page latch hands on in the same way before
  each yield and each park of the wait: the holder may be reading the
  device. One that waits for the morsels other workers run of its query
  does so before each park; it is unparked when the last of them ends,
  and runs no other call's task meanwhile. One that waits
  for a lock (`adtb_sys::lock`) other than a `ParkLock` does not, and its
  completions wait until the holder lets go, a holder that waits for the
  device included.
- A step parks its worker for nothing else. Work that must wait for a
  transaction, a lock's holder or time registers its waker and returns
  waiting, or asks to be woken a few milliseconds later to look again; a
  wait that parks its thread takes an `OwnThread`, which a worker cannot
  take. `HeldWait` lists the waits that may hold a worker, those on a
  database held alone ([server.md §5.1](server.md#51-implementation-status)).
- A step that raises a fatal I/O failure ends its connection, not its
  worker: the connection's later steps enter the engine no more, end it
  and close its socket once no op it submitted is in flight. A step that returns holding a page
  latch crashes the process.
- A shutdown, as when its database closes, wakes every attached
  connection, and each later step of one sees the scheduler closing. A
  connection that sees it ends as at its server's shutdown
  ([server.md §1.4](server.md#14-connections-on-the-workers)): it
  answers each request that arrives and each call it runs with
  `Retry { Shutdown }`, sends its final frames and closes its socket.
  A database's close ends its connections so, and waits for them to
  end, before it waits for its running calls. Dropping a server shuts
  it down so.
- A worker returns at shutdown only once every attached connection has
  ended and no op is in flight on its queue.

Precondition on a step: it submits no socket op on a queue it does not
run on, and it holds no latch and no state lock across the wait.

## 3. Faults a backend may produce

The engine is written against this fault model, and every backend may
produce any of it: crash stop, torn writes of any write larger than the
device's atomic unit, bit rot, latent sector errors, misdirected writes
and lost writes. [storage.md §3](storage.md#3-corruption-detection)
states how each is detected.

What each fault leaves behind:

| Fault | Effect |
| --- | --- |
| Crash stop | Every thread stops. Any subset of the writes not covered by a completed `Sync`, including writes still in flight, is on the device afterwards; any prefix of the creations and removals not covered by a completed `SyncDir` is. |
| Torn write | At a crash, an unforced write larger than the atomic unit is on the device in any subset of its atomic units. |
| Bit rot | A stored bit flips; every later read sees it. |
| Latent sector error | Reads of a sector fail with `Failed` until the sector is written again. |
| Short read | A read of more than a sector moves only some of its first sectors, and completes with their count. |
| Misdirected write | The write completes, and its data lands at another offset of the same file; the target keeps its old contents. |
| Lost write | The write completes and never reaches the device, forced or not. |
| Failed write or force | The op completes with `Failed`; a failed write may have changed any subset of its atomic units, each whole. |

A backend with faults decides the fate of each op from one
`adtb_sys::runtime::Faults` and a source of draws, by the decision
function of the op's kind, and applies the fate; it draws nothing for
an op itself. A fault whose chance is zero draws nothing.

```text
decide_write(draw, &faults, offset, len, file_len) -> WriteFate { Full, Fail { landed }, Lost, At(target) }
decide_read(draw, &faults, offset, n, unreadable) -> ReadFate { Latent { sector }, Unreadable, Corrupt { byte, bit }, Clean }
decide_moved(draw, &faults, n) -> u64             // the bytes a read that finds n moves
decide_allocate(draw, &faults, len, file_len) -> AllocateFate { Fail, Full, Run }
decide_force(draw, &faults) -> ForceFate { Fail, Run }   // Sync and SyncDir
decide_unforced(draw, &faults, len, completed) -> Landing { Whole, Lost, Torn(units) }   // at a crash
trait Draw { chance(p), below(n), coin() }
```

Postconditions, in the order of the draws:

- A write: with `no_space`, a write past the file's end is `Full` and
  draws nothing. Otherwise it draws fail, and for a failed write one
  coin per atomic unit of it from its offset, the units that land; then
  lost; then misdirect, and for a misdirected write a uniform pick among
  the other sector-aligned offsets where it fits within the file, or
  just past the file's end when there is none. `At(offset)` is the write
  as asked.
- A read that finds `n` bytes: none is `Clean` and draws nothing.
  Otherwise it draws latent, and its sector uniformly among those of
  the bytes; then, unless one of those sectors is unreadable already,
  corrupt, its byte uniformly among the `n` and its bit uniformly among
  eight.
- A read of more than a sector that no fault fails then draws short, and
  when it strikes the sectors it moves uniformly, at least one and fewer
  than hold the bytes found.
- An allocate draws fail; then with `no_space` one that grows the file
  is `Full`.
- A `Sync` or `SyncDir` draws fail.
- At a crash, each write no force covers, in the backend's order: a
  completed write without `lose_unsynced` is `Whole` and draws
  nothing. Otherwise a write larger than the atomic unit draws torn,
  and when it strikes one coin per atomic unit, the units that land;
  a write that is not torn draws one coin, landing it whole or losing
  it.

## 4. Errors

A failed write or `fdatasync` is not retried by the engine; the
database stops, and its next open recovers ([README.md §4](README.md#4-errors)).

Storage raises fatal I/O as an `adtb_sys::runtime::FatalIo` panic payload
carrying the original `IoError` and diagnostic operation context, only
through `adtb_sys::fatal::fatal`, which first sets the `Stop` of the
database whose driver failed. A pager holds one `Stop`, shared by its
drivers and by the spill files of the calls on it; a driver used before
a database opens, or outside any, stops no other. `adtb` re-exports
neither `fatal` nor `Stop`. The first force of an open, of the log it keeps
([storage.md §7](storage.md#7-recovery)), raises nothing: nothing rests on
it yet, so the open answers its failure as `OpenError::Io`. Once a failure
is raised, on that database:

- A call that enters the engine (a query or statement, `begin`, a
  transaction's call, commit or rollback, a registered call, a role
  session's access) raises the first failure again, payload and context
  unchanged, before it takes the engine's open lock; one entering while
  its thread unwinds is refused as a call of a closed database. What a
  handle answers without entering the engine, such as its schema or a
  load's staged rows, it still answers.
- A close, and the drop of the last handle, stops and joins its scrub,
  mend, vacuum, rebuild, archive, checkpoint and scheduler threads, then
  raises it. Dropping the engine stops and joins them without raising.
- A task a scheduler worker runs or stops settles as a fatal storage
  failure carrying the failure's text; the worker does not raise it.
- A commit waiting on a log flush raises it instead of returning; one
  whose thread unwinds returns without writing.
- A driver of the database submits no op but a close. It raises the
  failure again. While its thread unwinds it raises nothing: it skips a
  write, a sync, an allocation, a directory sync, a directory creation
  and a remove, and fails any other op (an open, a create, a read) with
  the failure's cause. A page whose write it skipped is not counted
  written, a force of the data file it skipped drops no page from the
  dirty page table, and a log batch whose write it skipped is not counted
  forced, so no commit waiting on it is acknowledged.
- A transaction that ends, by its abort or by a failure raised while it
  records its end, ends in memory without I/O: it leaves the running
  transactions unresolved, and every waiter on it is woken to meet the
  failure at its next op or entry.
- A spill file dropped is closed and left in place.
- A write, sync, allocation, directory creation, close or remove of a
  file that fails while its thread unwinds sets the `Stop` without
  raising.

No `FatalIo` leaves a thread the engine spawns: each such body is marked
with `adtb_sys::fatal::serving`, and a marked body that ends with one
ends only its thread, in either runtime. Any other panic, and a
`FatalIo` ending a thread the program or a test spawned through the
runtime, still crashes the process. A scheduler worker settles the call
whose step raised it as a fatal storage failure carrying the failure's
text. A morsel task hands it to its run, which raises it again on the
thread that runs the query. A step under way on a runtime thread of the
stopped database when the failure lands (a task on a scheduler worker,
the checkpointer, the archiver, a background worker, a rebuild) ends at
its next op, engine entry or log flush, writing nothing more, and the
other databases on the runtime keep serving. Any other engine catch must
resume that payload. Simulation helpers recognize it only outside
`Sim::run`, after the simulator has applied its crash lifecycle; they
resume every other payload. A lookalike string is an ordinary panic, not
evidence of an I/O failure.

The raising point emits a best-effort diagnostic before unwinding. A
failure to write that diagnostic does not replace the typed payload.
Suppressing the panic hook does not suppress this direct diagnostic.

A thread runs engine code while it holds an `adtb_sys::panics::Inside`
mark and no `Outside` mark taken after it. Each thread either runtime spawns
holds an `Inside` mark for its life, and a host function's call, a wake of
a task's observer, a metrics callback and the drops of all three hold an
`Outside` mark, taken by `adtb_sys::outside::outside`. A panic in the drop
of a host function's body or of a metrics callback ends there. The first `inside`, `end_with`, `quiet_fatal_io` or `install`
in the process installs one panic hook over the hook in place. Either
runtime calls `install` before it spawns a thread, and an engine's open
calls it.

- The hook runs the hook it replaced, then, for a panic raised in engine
  code with any payload but a `FatalIo`, ends the process before anything
  unwinds: it aborts, or runs the replacement the panicking thread holds
  from `end_with`.
- With a replacement held, the replacement runs while the thread's latches,
  transactions and holds are still held, and the panic then unwinds. Only
  the simulator holds one; it crashes the simulated process before any
  thread takes another step.
- A `FatalIo` payload and a panic raised outside engine code unwind as they
  would without the hook.
  A payload resumed with `resume_unwind` reaches no hook and unwinds.
- After `quiet_fatal_io` the hook does not run the replaced hook for a
  `FatalIo` payload.

`adtb_sys::gated::Gated<T>` shares a value reachable only through
`enter`, whose `Entry` holds an `Inside` mark for as long as it lends the
value; its `GatedWeak` upgrades only to a `Gated`. The last `Gated`
dropped releases the value under a mark. `Entry::detach` hands out the
value with its mark; the caller keeps the mark while it uses the value.

`Appender::push` and the typed decoders (`rows`, `rows_in_txn` and the
`HostValue` decodes they run) run unmarked and hold no engine state, so a
panic there unwinds to the caller. The test-only `Database::testing`
surface reaches the engine unmarked.

## 5. Simulated storage

The whole engine runs inside a simulator that supplies time, I/O,
randomness and thread scheduling through the interfaces of §1 and §2,
and the network of §5.1 for the server's transports. A deterministic scheduler replaces the operating system's
scheduling of the engine's threads, so morsel workers, the pager and
SSI run multi-threaded under it; a seed replays a run exactly.

The simulated storage is an in-memory disk that injects every fault of
§3:

```text
Sim::new(seed, Config {
  faults: Faults { torn_p, corrupt_p, misdirect_p, lost_write_p, latent_p, short_p, fail_p,
                   lose_unsynced: true, no_space, geometry: Geometry::sectors(512) },
  delay_completions: true, latency, jitter,
})
sim.set_faults(faults)   // from now on; the sector and atomic unit stay
sim.crash_at(t); sim.run(|rt| ...) -> Finished | Crashed
sim.set_crash(Crash::Power | Crash::Process)   // what a crash of a later run takes
rt.crash_after(d)        // inside a run: crash it at now + d, in place of sim.crash_at
rt.take_in(dir, keep)    // the host's files under `dir` copied to the disk, every byte forced
```

A plan acts on chosen ops, from inside a run or between runs:

```text
sim.plan(plan); rt.plan(plan)    // in place of the plan before
rt.extend(plan)                  // added to the plan, its rules after
sim.own_plan(owner, plan)        // and refuse every later plan
Plan::new().rule(ops: Match, action).first(ops, action).at(n, action)
  .lasting()                     // its rules outlive the run
Match::any() | Match::kind(k) | Match::kinds(ks) | Match::any_of(ms)
  .path(p) | .prefixed(p) | .suffixed(p) | .containing(p)
                                 // the path an op names
  .from_containing(p)            // a rename's source path
  .offset(o) | .covers(o) | .whole(unit)   // a read's or write's range
  .creating()                    // an open that creates
  .except(m)
Action::Fail(IoError) | Action::Lose | Action::Run(closure) | Action::Hold
  | Action::Slow(later)          // completes the op this much later
  | Action::Tear(mask, closure) | Action::Flip(index)
rt.arm(ops: Match); rt.disarm() -> u64
sim.numbered(), rt.numbered() -> Numbered { kinds, struck, armed_at }
sim.counted(ops), rt.counted(ops: Match) -> Count  // count.get()
sim.logged(ops), rt.logged(ops: Match) -> OpLog    // log.entries()
Submitted { ticket, at, completed, kind, path, from, offset, length,
            bytes, recorded, planned }
rt.files_open() -> usize; rt.files() -> files as a reader sees them
```

The path an op names is the path its file was opened at, a rename's
new name, and otherwise its own path or directory. A match holds no
code: every test it makes is one of the forms above.

Postconditions of a plan:

- The first rule that matches an op acts on it; a `first` rule acts on
  one op and is then dropped. While armed, an op no rule acted on and
  that the armed match accepts gets the next number, counting on from
  earlier ops, and the action at that number is taken; `disarm` drops
  the numbered actions not taken and returns how many ops were
  numbered. `struck` is the first numbered op an action was taken at.
- The rules end with the run that set them, even one that panics,
  unless planned `lasting`; those last through the simulation's later
  processes. Numbering, numbered actions,
  counts and logs last across the simulation's processes, so a search
  numbers the ops of a run and its restarts as one sequence.
- `Fail(e)` completes the op with `e`, and `Lose` completes a write as
  `Written`; neither changes the device, and a crash lands nothing of
  such an op still queued. A planned op completes through the
  simulator's one completion path, so its completion unparks its
  submitter (§2).
- `Run` runs its closure on the submitting thread before the op is
  queued; the op then runs as any other. A `Run` is planned with
  `first` or `at`; a `rule` of one panics.
- `Tear(mask, closure)` runs its closure as `Run` does, then runs the
  write as any other; a crash before a force of the write lands only the
  atomic units whose flag in `mask` is set, the first flag for the
  write's first unit, the rest as the device held it. A unit past the
  mask's end does not land, and a mask with more flags than the write
  has units panics at submission. A write a misdirect moved is not
  torn and lands whole. It is planned as `Run` is,
  and only for writes, as `Lose` is.
- `Flip(index)` completes a write with the byte at `index` into its
  buffer inverted on the device, the submitter's buffer unchanged. It
  is planned only for writes, as `Lose` is, and an index past the
  write panics at submission.
- A `Fail` that may match a `Close` panics when planned, and a numbered
  `Fail` that comes to a `Close` panics there: a failed close would
  leave its file open.
- A `Lose`, `Tear` or `Flip` whose match may take an op other than a
  write panics when planned, and a numbered `Lose`, `Tear` or `Flip`
  that comes to an op other than a write panics at that op's
  submission, on the submitting thread.
- A plan after `own_plan` panics, naming the owner.
- A held op never completes. It is pending, so the deadlock rule does
  not fire; the clock skips it when choosing the next due event; a crash
  takes it as an op in flight.
- A count counts each op its match accepts, at submission. A log holds
  each such op with its ticket, the time it was submitted and the time
  it completed, its path and range, a write's bytes, the device events
  recorded before it and the action planned for it. The simulator's
  tickets are one sequence across its queues, in submission order, so
  a later ticket is a later submission.
- Matching, numbering, counting and logging draw nothing from the seed,
  so a run with no plan replays as it did before plans.

Limit: when every thread waits and an op is held, the clock moves to a
scheduled crash. A run that waits on a held op and on nothing else
then ends as a crash, where without the crash it would fail.

The real backend has no plans.

The storage outlives a run, so the run after a crash is a restart of
the process over what the crash left. `Faults` is the policy of §3,
its fates decided as §3 states from the simulator's seed; its own
`seed` is unused. Its geometry's `sector` is the device's logical block, dividing
`AlignedBuf::ALIGN`, and it and `atomic_unit` are fixed for the
runtime's life, as under the real backend (§2). `lose_unsynced` off
models a device whose cache survives power loss; `delay_completions`
off completes ops in submission order.

Postconditions of the simulator:

- A crash takes the power, as §3 states of a crash stop, unless
  `set_crash` has it take the process alone: then every completed write
  and name change stays as a reader saw it, unforced, a write in flight
  lands whole or not at all, and a later force covers them or a later
  loss of power takes them.
- A seed and a configuration determine every schedule decision,
  completion order, fault, clock value and random draw, so the same
  seed replays a run byte for byte, trace and files alike.
- A panic the hook ends in engine code crashes the process before the next
  step any thread takes, a frame that catches the unwind notwithstanding.
  The run fails with the panic's payload, or, when the unwind was caught,
  with a stand-in for it: a copy of a `&str` or `String`, else the `String`
  of the panic's report.
- A run fails when any thread panics, or when a live thread that is no
  daemon is blocked with no completion pending and only a daemon's timer
  left. A run whose threads return with an op held fails, whether or
  not a crash is scheduled. A run where no thread can run while an op
  is held fails when no crash is scheduled; with a crash scheduled, the
  clock moves to it (the limit in §5).
- A run ends when every thread that is no daemon has returned and every
  daemon is idle: blocked, with only daemons' timers left. Those timers
  do not fire and do not move the clock.
- A daemon's timer is nothing a thread that is no daemon may wait on: a
  non-daemon joining a daemon on a timer, or parked for a daemon to wake
  it after one, fails the run as a deadlock.
- Past 2^20 switches in a row that only daemons can take, with every other
  thread blocked and no completion pending that is not a daemon's, the
  run ends: as a deadlock naming the blocked threads, or finished when
  every thread that is no daemon has returned. A thread that is no daemon
  waits on daemons for fewer switches than that.
- A thread a daemon spawns is no daemon.

After the crash and recovery of every round, the harness's crash loop
(`adtb_testkit::crash::crash_loop`, [testing.md §5](testing.md#5-harness))
checks with `adtb_sim::check` that every acknowledged commit is
present, that no unacknowledged state is reported as committed, and
that `verify` finds no structural, cross or logical violation
([../spec/catalog.md §11.1](../spec/catalog.md#111-verification)).
The reopened database's `allows` filters the result: a violation it
allows is returned with the round, and every other one fails it. The
client records each commit in a ledger outside the process as
submitted, then acknowledged or aborted.
A commit still in doubt at a crash may be present or absent; one
aborted, or never submitted, is reported as committed only by a bug.
The reopened database supplies the commits it reports and the findings
of `verify`.

Rulings: buffer/test/dst, buffer/test/dst-threads/sim-scheduler

### 5.1 Simulated network

The simulator runs the socket ops of §2.1 over a network held in
memory, in `adtb-sim`'s `net` module.

A simulated client and server are threads of one simulated process:
the server's listeners and workers, and the client threads a test
spawns, are scheduled as §7.6 states and reach each other only through
socket ops. The network belongs to the process: a crash or the end of
a run closes every socket and frees every address, and the next run
starts with none. A test whose client must outlive a server's crash
keeps what the client knows outside the process, as the crash loop
does (§5).

Postconditions of the network:

- A Unix address is a name in the network, not a file of the simulated
  disk. `Listen` on a name a listener holds completes with `Exists`;
  `Connect` to a name no listener holds completes with `NotFound` for a
  Unix name and `Refused` for a TCP one. A TCP `Listen` on port 0 binds
  the lowest free port.
- Each socket belongs to a node. A thread connects from the node its
  run gave it, one node unless the run names others; an accepted socket
  belongs to its listener's node. A partition is between two sets of
  nodes.
- Each direction of a connection carries its bytes in order through a
  bounded buffer. A `Send` completes once its bytes enter the buffer,
  waiting while it is full. Bytes arrive at the receiver after a delay,
  never before bytes sent earlier in the same direction, and a `Recv`
  completes once bytes have arrived. The network never reorders,
  repeats or alters a connection's bytes.
- A socket op that waits on its peer, a partition or a full buffer is
  not pending. It does not move the clock. A thread that is no daemon,
  blocked with only such ops between it and progress while no thread
  can run and no event is due, deadlocks the run, and the deadlock names
  the ops. A daemon blocked on them is idle.
- A run whose threads that are no daemons have returned while a socket
  op one of them submitted is in flight fails, naming the op, as a run
  with an op held does.
- A `CloseSocket` submitted while another op on its socket is in
  flight panics the submitting thread, naming that op.
- `Accept` on a Unix socket returns the credentials the connecting
  thread's run states, a fixed user, group and process until it states
  others.

The network's faults are a policy beside `Faults`, set from inside a
run, from then on, in that run and later ones. Each chance and
range is drawn from a generator of the network's own, seeded from the
simulation's seed, so a seed replays the network byte for byte, and a
run that submits no socket op draws nothing from it and replays as it
did before the network.

| Fault | Effect |
| --- | --- |
| Delay | A range of delays, drawn per `Send`, before its bytes arrive; socket ops complete after the latency file ops take |
| Short count | A `Recv` or `Send` moves a count drawn from one to all it could |
| Reset | The connection fails: bytes in flight are lost, and each op in flight or later on either end completes with `Reset` |
| Drop | The connection stops delivering: later bytes go nowhere while `Send` still completes, and after a stall drawn from a range the connection resets |
| Partition | From the partition a test makes until it heals, nothing crosses between two sets of nodes: bytes and connects wait and cross in order at the heal; a connection held past the policy's stall limit resets at the heal or at its next op past the limit |

A test steers the network three ways. Plans match socket ops by kind
and by address, the address being the path the op names: a `Listen`'s
or a `Connect`'s address, and for any op on a socket, the listener's
address it was accepted on or the address it connected to. `Fail` with
`Reset` resets the connection at that op, `Fail` with `Refused` refuses
a `Connect`, `Hold` holds the op, and a short count completes a `Recv`
or `Send` with at most that many bytes. Numbering, counts and logs
take socket ops as they take file ops, and a logged `Send` or `Recv`
holds the bytes it moved, so a test reads the frames that crossed.
From inside a run a test partitions two sets of nodes, heals them, and
resets every connection to an address.

The server's network search, over drops, resets, delays and
partitions between clients and a server, needs of the network:

- a fault struck at a numbered socket op, so a search walks the points
  of a call and a seed replays the one that failed;
- the bytes of each logged op, from which the search counts the resets
  that struck after a stream's first result frame and before its End,
  and after a Commit reached the server and before its reply, and
  asserts a floor on each;
- a heal, and a new connection after it, so the client learns the
  outcome of a call whose reply was lost and compares it with the
  outcomes the in-process call can give;
- deadlock detection across a connection, so a server that never
  answers fails the run instead of hanging it.

## 6. Isolation histories

The test harness and the checker module `adtb_testkit::isolation` meet at a
history of list-append transactions
([§7.4](#74-isolation-checking) describes the workload).

The test harness hands the checker a history: a sequence of
`adtb_testkit::isolation::Txn` values, whose order carries no meaning.

| Field | Meaning |
| --- | --- |
| `id` | the transaction's number, unique in the history |
| `outcome` | `Committed` when the commit was acknowledged; `Aborted` when the database refused an operation or the commit, or the client aborted; `InDoubt` when the commit was submitted and no answer came |
| `ops` | each `Append { key, elem }` and `Read { key, list }` that returned, in the order the transaction ran them |

Preconditions, which the harness must establish:

- No `(key, elem)` pair is appended twice in one history, counting
  aborted and in-doubt transactions.
- A read's `list` holds the key's elements ordered by `pos`, oldest
  first, the transaction's own appends included.
- A transaction's `ops` holds every operation that returned, and none
  that failed.

Postconditions of `check(history)`:

- It returns `Malformed` when an id or an appended pair repeats, and
  otherwise the anomalies found; an empty list means none was found.
- An `InDoubt` transaction counts as committed exactly when a committed
  transaction read one of its elements, directly or through another
  in-doubt transaction that counts.
- Every anomaly it reports holds in every execution that produces the
  history's observations.
- Each anomaly carries its evidence: a cycle as the list of edges, each
  edge naming its two transactions, its key and the elements that
  order them; a read anomaly names the reader, the writer, the key and
  the element.

| Anomaly | Evidence |
| --- | --- |
| G0 | one cycle of write dependencies per strongly connected component of them |
| G1a | a committed read of an element an aborted transaction appended |
| G1b | a committed read of a list ending in an element its writer followed with another append to the key |
| G1c | one cycle of write and read dependencies per component of them that contains a read dependency |
| G-single | one cycle with exactly one anti-dependency per component of all dependencies |
| G2 | one cycle with more than one anti-dependency, for a component with an anti-dependency and no G-single cycle |
| internal | a read contradicting the transaction's own earlier operations on the key |
| garbage | a read of an element no transaction appended |
| duplicate | a read holding one element twice |
| incompatible order | two committed reads of one key, neither a prefix of the other |

Every kind is a bug under serializability.

The crate also holds scripted scenarios over a `Database` trait (begin,
append, read, commit, abort): write skew, read skew, lost update,
aborted read, intermediate read and circular information flow. No
script appends to a key another open transaction has appended to, so
an engine whose inserts wait on a conflicting writer never blocks one.
A serializable database runs each scenario with no anomaly; for write
skew that means one side aborts.

The simulator's tests run both on the engine's public write path,
through `adtb_simkit::elle::Elems`: an `adtb::Database` on the
simulator opened on §7.4's schema with `append` and `read_elems`
registered, and `Client`, its implementation of the `Database` trait.

```text
Elems::open(rt, &OpenOptions) -> Result<Elems, OpenError>   // options: elle::options()
Elems::{begin(Kind) -> Result<Txn, Error>, append(&mut Txn, k, e) -> Result<(), Error>,
        read(&mut Txn, k) -> Result<Vec<i64>, Error>, lists(keys) -> Vec<Vec<i64>>,
        verify() -> Vec<String>, database()}
Kind::{ReadWrite, ReadOnly, Deferrable}; Client(&Elems): adtb_testkit::isolation::Database
elle::aborted(Error) -> Aborted
elle::created() -> BTreeMap<String, Vec<u8>>
elle::simulate_with(seed, &OpenOptions, body: FnOnce(&SimRuntime, &Arc<Elems>) -> T) -> T
elle::simulate(seed, body) -> T
```

Preconditions:

- `simulate_with`'s options create the file `elle::options()` creates.

Postconditions:

- `begin(kind)` begins an interactive transaction: `ReadOnly` as
  read-only, `Deferrable` as read-only and deferrable, `ReadWrite` as
  neither. `Client::begin` begins a `ReadWrite` one.
- `append(k, e)` calls the registered `append` in the transaction;
  `read(k)` calls `read_elems` and returns the elements ordered by
  `pos`, the transaction's own appends included. Each returns the
  engine's error as it is.
- `aborted` maps a serialization failure and a violation of
  `unique (k, pos)` to `Aborted` and panics at any other error.
  `Client`'s operations and its commit fail through it, so two appends
  at one position of a list leave at most one of them committed.
- `created` returns the files of a new workload database as
  `elle::options()` creates it, built once per process.
- `simulate_with` runs `body` in a simulated process of `seed` over
  those files, opened with the options, then panics when `verify`
  finds anything; `simulate` does so with `elle::options()`.

## 7. Notes for the implementation

Non-binding.

### 7.1 Dependency allowlist

Dependencies come from a short audited allowlist, each entry with a
written justification. The no-ambient rule of §1 is checked by lints:

```toml
# clippy.toml
disallowed-methods = ["std::time::Instant::now", "std::time::SystemTime::now",
                      "std::thread::spawn", "rand::thread_rng"]
```

Dev-dependencies (property testing, Loom, fuzz targets) are
allowlisted separately.

Rulings: project/arch/deps/allowlist

### 7.2 Fault injection under the real engine

A fault-injecting file system runs beneath the real binary and
reproduces how ext4, XFS and Btrfs behave after a failed `fsync`,
including pages marked clean after the failure. It tests the real I/O
backends, which the simulator replaces.

### 7.3 Crash replay

The block-level stream of writes and flushes between the engine and
the device is recorded. For each flush boundary, and each subset of
the writes issued since the last flush, a disk image is built and
recovery runs on it; the checks of §5 must hold for every image.

### 7.4 Isolation checking

Histories of concurrent transactions are checked for Adya's phenomena.
The promise is serializability, so any G0, G1 or G2 cycle in a history
is a bug. The checker is the module `adtb_testkit::isolation`. It follows Elle's
list-append workload: each key holds a list, transactions append
elements unique per key and read whole lists, so every read shows
which appends are visible and in which order they were installed. The
workload stores one row per element at its position in the list:

```adt
type Elem = { id: Key elems, k: I64, pos: I64, e: I64 }
relation elems : Elem
  key id generate sequence
  unique (k, e)
  unique (k, pos)

txn append (k: I64, e: I64) -> Key elems =
  transact
    let n = count(x for x in elems where x.k == k)
    let x = insert elems { k: k, pos: n, e: e }
    return key x
query read_elems (k: I64) -> Set { pos: I64, e: I64 } =
  from x in elems where x.k == k select { pos: x.pos, e: x.e }
```

A client transaction runs a sequence of these appends and reads as one
transaction. Two transactions appending to one key both write position
`n`, so at most one of them commits.

Histories come from two places:

- Simulated clients inside the simulator run registered transactions;
  a cycle comes with the seed that produced it.
- Real server processes are killed, paused and restarted while clients
  drive them over the wire protocol, which finds what the simulation
  does not model.

### 7.5 Memory model

The simulated scheduler interleaves threads at yield points but runs on
the host's memory ordering, so weak-memory reorderings are tested
separately. Loom explores the interleavings of small models of the page
state word under the C11 model: `adtb-sys`'s unit tests built with
`--cfg adtb_loom`, which `cargo xtask check` lints and runs. Each
model is two threads on one page: latches against latches, optimistic
reads and upgrades against writers, and the replacement clock against
both. Plain reads of page bytes under a latch are checked through a
cell beside each word that records them. Miri runs the unit tests of
`adtb-sys` and reports data races and undefined behaviour
([sys.md §4](sys.md#4-notes-for-the-implementation)).

```text
#[cfg(all(test, adtb_loom))] #[test]
fn an_optimistic_read_sees_a_version_change_or_its_versions_page() {
  loom::model(|| { /* a writer thread and a reader thread on one page */ });
}
```

### 7.6 The scheduler

Each simulated thread is a host thread, and one baton passes between
them: only the thread holding it runs. Every call into the interfaces
of §1 and §2 except the clock and entropy is a switch point, where the
scheduler advances the clock by a random step, delivers the completions
due, and hands the baton to a random runnable thread. When no thread is
runnable the clock jumps to the next completion; a held op is never
due, so the clock passes it for the next completion, timer or crash. A
crash makes every
thread unwind from its switch point.

`Config::switch_rate` adds the switch points of page memory: at each
one a simulated thread passes, the scheduler switches with that
chance. At 0, the default, page memory never switches.

Miri runs these tests as they are, since they are plain threads,
mutexes and the one allocation of `AlignedBuf`; it needs the nightly
toolchain in the dev shell. Loom models the page state word and the
waits for a lock in `adtb-sys`, not the simulator, and needs `loom`
allowlisted as a dev-dependency. The `io_uring` backend needs `io-uring` or `libc`, and
real entropy needs `getrandom` or `libc`.

### 7.7 Test time

The default `cargo nextest run --workspace` stays under 90 seconds on
the development machine, and each test under 20: nextest marks a test slow at 20
seconds and kills it at 60. Tests build at `opt-level = 1`. A sweep
states its default count of seeds or cases once, as a constant, and
sizes it through `adtb_testkit::profile`, so the `quick` profile runs
one seed and `deep` runs `profile::DEEP` times the default. A new sweep
takes the smallest default count that still exercises its claim, and
builds what does not depend on the seed once per test.

Rulings: buffer/test/fault-fs, buffer/test/crash-replay, project/testing/isolation-check, project/testing/elle/row-per-element, project/testing/where/in-sim, project/testing/where/real-process, project/testing/memory-model/loom, project/testing/memory-model/miri

### 7.8 Sockets: slices and open questions

Sockets (§2.1), the worker loop (§2.2), the simulated network (§5.1)
and the server's connections ([server.md §1.4](server.md#14-connections-on-the-workers))
are built in these slices, each landing before the next. Sizes are
lines of Rust with tests.

| Slice | Contents and acceptance | Size |
| --- | --- | --- |
| Socket ops on the pool | The op kinds, the socket id, the errors, and the pool backend with its readiness thread, in `adtb-sys`. Tests over Unix and TCP loopback: bytes in order under short counts, the end of a stream, `Reset` when the peer closes with bytes unread, `Shutdown` completing ops in flight, `Cancel` of `Accept`, `Connect` and `Recv`, the credentials of an accepted Unix socket, no signal on a `Send` to a failed connection. | about 700 |
| Socket ops on io_uring | The same ops on the ring, probed at construction, with waiting socket ops kept from the capacity file ops use; the tests of the pool slice run on both backends. | about 450 |
| Simulated network | A module of its own in `adtb-sim` (`sim.rs` is near its size limit): addresses, nodes, the byte queues, waiting ops in the deadlock rule, the check at a run's end, the fault policy, plans, numbering and logs of socket ops. Tests: a seed replays the bytes and the trace; a search reaches each fault with a floor; a deadlock across a connection names its `Recv`. | about 1000 |
| Worker loop | Each scheduler worker's queue, polled before work and before parking, completions waking their steps; listener and reaper daemons on the daemon primitive. Test: one worker serving many idle connections still runs a call, in the simulator and on real threads. | about 500 |

The real-process checks of milestone 10 run the server as a separate
process on `OsRuntime` and drive it from the test process over the same
ops. They need: `Refused` or `NotFound` from `Connect` while the server
is killed, so the client retries on a timer; `Recv` ending with zero or
`Reset` when the server dies; ops that wait while the server is
paused, ended by the client's `Timer` and `Cancel`; no signal on a
`Send` to a killed server; sockets closed on exec, so the server
inherits none of the test's; and the test process's own credentials
on a Unix connection, for peer authentication.

Rulings on the questions these slices raised:

1. A completion goes to the submitting worker's queue, as §2.2 states;
   no backend wakes a step's waker itself, since the simulator
   delivers under its state lock and the ring's reaping thread would
   run scheduler code.
2. The pool's readiness thread is part of the backend, as the ring's
   reaping thread is, not one of the separate I/O threads the server
   does without.
3. Socket ops on io_uring go to a second ring of their own, whose
   completions the one reaping thread also takes, so a socket op
   waiting on its peer holds no slot of the file ring.
4. The buffer of a socket op is an `AlignedBuf`, which the completion
   returns; there is no second buffer type in milestone 10.
5. Socket ops add `Reset`, `Refused` and `Canceled` to `IoError`, one
   completion type for every op; storage treats a socket error on a
   file as `Failed`.
6. A connection runs on the scheduler of its listener's default
   database until Hello names its database, and moves at Ready to that
   database's; one scheduler per process comes later.
7. Each listener has a handshake limit, an open-time setting of the
   server process, 10 seconds by default: the server closes a
   connection neither ready nor refused by then, without a reply
   ([../spec/wire.md §3.1](../spec/wire.md#31-sequence)).
8. The peer's user name comes from an op that names a user id, run on
   the pool, which the simulator answers from a table the run states.
9. The runtime takes numeric addresses only; a client resolves a host
   name outside the simulator before it connects.
10. `Listen` on a Unix path that is a socket nobody accepts on replaces
    it, and completes with `Exists` for anything else at the path.
11. The listener and reaper are roles in the daemon primitive's list,
    re-exported by `adtb`, not a second list in `adtb-server`.
12. No client outlives a simulated server's crash in milestone 10: the
    real-process checks kill the server.
13. Every TCP socket is set `TCP_NODELAY`.

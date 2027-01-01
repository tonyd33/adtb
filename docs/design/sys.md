# adtb-sys

`adtb-sys` holds every `unsafe` block of the implementation: page
memory, direct I/O buffers, `io_uring`, atomic page reads and the
CRC-32C instruction. It exposes safe types to `adtb`. Every other crate has
`#![forbid(unsafe_code)]`.

## 1. Safe types

The safe types are `Frame`, `PageRef`, `AlignedBuf`, `Lock`, `RwLock`,
`ParkLock`, `confined::Roots` and `confined::Root`.

`adtb-sys` states its contract in its documentation; this file states
what `adtb` may rely on.

`AlignedBuf` is an owned, zero-initialised byte buffer for direct I/O,
read and written as a `[u8]`:

```text
AlignedBuf::zeroed(len) -> AlignedBuf     // panics if len is 0
AlignedBuf::from_slice(&[u8]) -> AlignedBuf
AlignedBuf::ALIGN = 4096
```

Invariants:

- Its address is a multiple of `AlignedBuf::ALIGN`, which every
  supported device's logical block size divides.
- Its length is fixed when it is allocated and is never zero.
- It is `Send` and `Sync`, so an op may carry it to another thread.

`adtb-sys` also defines the runtime interfaces of
[runtime.md §1](runtime.md#1-time-threads-and-randomness) and
[§2](runtime.md#2-io-interface) as its module `runtime`. Its module
`os` holds the real runtime over the host
([runtime.md §2](runtime.md#2-io-interface)).

```text
enum OpKind { Open, CreateNew, Read, Write, Size, Allocate, Sync, SyncDir, List, Remove,
              RemoveDir, Rename, CreateDir, Close, Timer }
Op::kind(&self) -> OpKind
Ticket::new(n: u64) -> Ticket; Ticket::NONE
```

`runtime` also owns, in `crates/adtb-sys/src/runtime/faults.rs`, the
device fault decisions of
[runtime.md §3](runtime.md#3-faults-a-backend-may-produce), which
both backends apply:

```text
Faults { seed, torn_p, corrupt_p, misdirect_p, lost_write_p, latent_p, short_p,
         fail_p, lose_unsynced, no_space, geometry }
Faults::none(sector) -> Faults   // no faults; atomic_unit = sector
Geometry::sectors(sector) -> Geometry   // atomic_unit = sector
Geometry::new(sector, atomic_unit) -> Result<Geometry, BadGeometry>
geometry.sector() -> u64; geometry.atomic_unit() -> u64
trait Draw { chance(p) -> bool; below(n) -> u64; coin() -> bool }
decide_write, decide_read, decide_moved, decide_allocate, decide_force, decide_unforced
WriteFate, ReadFate, AllocateFate, ForceFate, Landing
```

`Faults` has no default: every policy states its geometry.
A `Geometry`'s atomic unit is a whole number of its sectors: `Geometry::new` refuses any
other with `BadGeometry::UnitNotWholeSectors { sector, atomic_unit }`, and no other way makes
one.
`os::Faults` names the same type, beside `OsRuntime::with_faults`.

Page memory is `pages::PageMemory`, with three guards in place of
`Frame` and `PageRef`:

```text
PageMemory::reserve(page_size, pages, threads) -> PageMemory    // every page evicted
mem.lock_exclusive(pid, threads) -> Exclusive          // waits; latches an evicted page too
mem.try_lock_exclusive(pid) -> Option<Exclusive>       // resident and unlatched only
mem.lock_shared(pid, threads) -> Option<Shared>        // None if evicted
mem.optimistic(pid) -> Option<Optimistic>              // None if exclusive or evicted
mem.wait_while_exclusive(pid, threads) -> bool         // true if evicted then
mem.mark(pid) -> bool                                  // the clock's mark; true if marked already
exclusive.resident() / exclusive.write(offset, bytes) / exclusive.evict() / exclusive.share()
optimistic.read(offset, out) / optimistic.copied(offset, len, f) / optimistic.validate() / optimistic.upgrade()
```

`Exclusive` and `Shared` read as `&[u8]`. Only `adtb-store`'s pager uses
these types; consumers see pages as
[storage.md §2.3](storage.md#23-page-access) states.

A wait for a page calls `threads.yield_now` 8 times, about as long as
waking a parked thread takes, then parks through `Threads::park`, so it
uses no processor while the holder reads the device. A scheduler's worker
hands on the completions on its queue before each yield and each park, and
one that arrives while it is parked wakes it. The end of a latch that may
let a waiter in unparks the threads parked for the page, and those parked
for another page that shares its list, which look again and park.

Page memory has switch points: before `lock_exclusive`,
`try_lock_exclusive`, `lock_shared`, `optimistic`, `upgrade` and
`validate`, and halfway through `optimistic.read`.
`pages::switch_points(hook)` calls the hook at each one the calling
thread passes until the returned guard drops; the simulator installs
one that may switch threads or unwind on a crash.

Preconditions:

- The caller leaves no in-memory structure half-updated across a page
  memory call, as for a call into the runtime
  ([runtime.md §1](runtime.md#1-time-threads-and-randomness)). The drop of
  an `Exclusive` or a `Shared` is one: it may unpark waiters.
- Every wait for a page of one memory goes through the runtime the memory
  was reserved with.

`lock::Lock<T>` is the mutex every in-memory structure of `adtb`
shared between threads sits behind:

```text
Lock::new(value) -> Lock<T>             // a leaf
Lock::ranked(rank, value) -> Lock<T>    // so RwLock and ParkLock too
lock.lock(threads) -> LockGuard<T>      // waits as threads.lock_wait() says
lock.try_lock() -> Option<LockGuard<T>>
RwLock::new(value) -> RwLock<T>
rw.read(threads) -> ReadGuard<T>        // shared with other readers
rw.write(threads) -> WriteGuard<T>
Changes::default() -> Changes
ParkLock::new(value) -> ParkLock<T>
parks.lock(threads) -> ParkGuard<T>     // its drop has each waiter look again
parks.lock_unless(threads, done) -> Option<ParkGuard<T>>    // None once done() holds
changes.wait(threads, look) -> T        // until look returns one
changes.park(threads, look) -> T        // the same, parked through the runtime
changes.announce(threads)               // have each waiter look again
```

`lock::RwLock<T>` waits as `Lock` does and follows the same rules, but
for one: a reader waits only while a writer holds the lock, never for a
writer that waits, so a thread may read a lock it holds shared. Writers
take no turn, and readers that overlap without end hold one off.
`lock::Changes` is the wait for any other condition threads share.

`lock::ParkLock<T>` is a mutex held across I/O, the log's segments among
them. Its waiters park through `Threads::park`, on every runtime, so an op
that completes on a waiter's queue wakes it; a scheduler's worker hands on
the completions on its queue before each park.

A `lock::Rank` is a lock's place in the one order locks are taken in: a
`lock::Place`, a group of ranks, then a number within it. The engine's
order is the table of `adtb-store`'s `ranks` module, its text order the
order of the ranks. A thread waits for a lock only while every lock it
holds has a lower rank. A lock built without a rank is a leaf, and every
leaf has the same rank, so its holder waits only for the few locks ranked
above the leaves, those a call into the runtime takes. The places say how
locks nest with page latches, which keep their own order among
themselves:

| Place | Waited for under a page latch | Holder waits for a page latch |
| --- | --- | --- |
| `AboveLatches` | no | yes |
| `AmongLatches` | yes | yes |
| `BelowLatches`, `Leaf`, `AboveLeaves`, `Runtime` | yes | no |

A lock among the latches is taken under latches of some kinds of page and
held as pages of a later kind are latched, so the latch order keeps its
waits free of a cycle, not its rank. In debug builds a wait that breaks
the order, for a lock or for a page latch, panics before it begins,
naming both. In a release build a rank has no size and nothing is checked.

The ranks order the locks of one engine's code. Where engine code calls the
embedder's, a host function, a task's observer or a metrics callback, it
does so under the mark `outside::outside()` returns, which sets aside what
the thread holds until it drops: a call the embedder's code makes, of this
database or another, orders its locks anew. The locks are held still, so
engine code calls the embedder's only while it holds no page latch and no
lock but those ranked `AboveLatches`; `outside()` panics otherwise, under
the same conditions as a wait.

`mvcc::Work` of `adtb-store` records what each thread runs on a
database, by `outside::depth()` apart from what the embedder's code runs
within it. Work handed to another thread that its caller waits for goes with
an `mvcc::WorkRecord` of what the caller runs, which that thread runs it
under in place of its own; the executor's scheduler queues no task without
one. A call the embedder's code makes on the database whose work its thread
runs either ends or is refused, in every build, with an `Invalid` naming the
work that holds what it needs, before it waits for it: the open gate the
work holds shared, for a close or `apply migrations`, or alone, for any
call; the vacuum lock; the writes a rebuild holds off; the rows and keys its
transaction wrote; and query memory, of which it is refused a wait whoever
holds the rest. A wait through another transaction is found as a deadlock. A
host function's body runs holding no ranked lock but an open gate and the
vacuum lock, those `ranks::UNDER_A_BODY` lists, or its call panics under the
same conditions as a wait. A wait for work the embedder's code gave another
thread is not found.

`outside::Embedded` holds a value of the embedder's: its drop runs under the
mark, and a panic of it ends there, but for a `FatalIo`.

Invariants:

- A waiter of a `Lock` or an `RwLock`, or in `Changes::wait`, blocks in
  the host where `Threads::lock_wait` answers `Block`, using no
  processor. Where it answers `Yield` it spins only through
  `yield_waiting`, so a scheduler that switches threads only at runtime
  calls and page memory switch points runs the holder.
- A lock whose holder panicked is handed to the next caller as it was
  left; it is never refused.

Preconditions:

- A holder may block in the runtime, as for I/O, but never parks
  waiting for a thread that needs the lock.
- A thread waits for a lock only as the ranks allow, but to read an
  `RwLock` it reads already.
- A lock taken by a `try` call is held with its rank, and its taking is
  not checked, since it waits for nothing.
- A thread that makes the condition of a `Changes` hold announces it
  afterwards.
- A thread that makes the `done` of a `ParkLock::lock_unless` hold does so
  while it holds the lock.
- A `ParkGuard` drops where a call into the runtime may run: its drop
  unparks the waiters.

`confined::Roots` holds the roots a configuration names, each relative
one resolved against a base directory, each opened at its first use with
a symbolic link in its own path followed, and held open for as long as
the `Roots` live. A root is so the directory its path named then,
whatever takes its name after. `confined::Root` is one of them held open
for a write; the runtime's `Beneath` ops take the `RootId` that
`below.handle()` holds, and before its first use that returns the
`OpenRoot` op instead, so no caller reopens a root by its path. `Root::held` holds open a directory a caller resolved itself,
for a write beside a path no root confines. No other way builds a
`Root`:

```text
Roots::new(base, roots) -> Roots
roots.deepest(path) -> Option<Below>                     // `..` taken as written; the deepest root
below.configured() -> &Path
below.below() -> &str
below.root() -> io::Result<&Root>                        // for a write
below.handle() -> Result<RootId, Op>                     // for the runtime's ops
below.hold(RootId) -> RootId                             // what that op opened; the first is kept
root.write_new(path, bytes) -> Result<(), RootError>    // whole or absent; an existing name fails
root.write_new_after(path, bytes, commit) -> Result<(), After<E>>
Root::held(dir) -> io::Result<Root>
```

`write_new_after` writes the bytes to a new file beside `path`, runs
`commit` once the file is written whole and synced, and renames the file
to `path`, never over an existing name, only once `commit` succeeds.
Postconditions:

- `commit` runs only when no entry had the name `path` before the write.
- Nothing is left at `path` or beside it unless `commit` succeeds, but a
  file that cannot be removed after a failure, which `After::Left`
  names with what failed.
- When the rename fails after `commit` succeeded, the file stays beside
  `path`, and `After::Unplaced` names it.

Invariants:

- The kernel resolves each path beneath the root in the call that
  opens it, following no symbolic link: a path that is absolute, ends in
  `.` or `..`, leaves the root or passes a symbolic link fails with
  `RootError::Outside`, whatever names below the root change meanwhile.
- The runtime's `Beneath` ops resolve their paths the same way.
- Off Linux, `below.root()` fails with `ErrorKind::Unsupported`, naming
  the platform, so no confined op runs.

`worker` keeps a scheduler's worker from parking for anything but the
device:

```text
worker::begin(on)                 // the calling thread is a worker for life; hand_on runs `on`
worker::hand_on()                 // hand on the completions on the worker's queue; nothing off a worker
OwnThread::current() -> OwnThread // the leave to park; panics on a worker outside the embedder's code
OwnThread::here() -> Option<OwnThread>      // that leave, or `None` where `current` panics
OwnThread::held_by(HeldWait) -> OwnThread   // the leave of a listed wait, on any thread
```

A wait that parks its thread takes an `OwnThread`, which is not `Send`, so
a call that moves between workers cannot keep one. Of the waits a step
reaches, only those for the device, a `ParkLock`, a page and the morsels of
its query park without it.

`crc32c::update(register, bytes) -> u32` advances a CRC-32C (Castagnoli,
reflected polynomial `0x82F63B78`) register over `bytes`, starting from
`!0`, the caller inverting the last value. Its result depends only on
its arguments: whichever of the instruction and the table the CPU allows
gives the same value, so a file is valid on any CPU.

Rulings: project/arch/unsafe/confined

## 2. Unsafe invariants

`adtb-sys` guarantees, and `adtb` may rely on:

- Page memory is reserved once and never unmapped while the database
  is open, so a page address never dangles; eviction only releases the
  physical memory behind it.
- A buffer handed to the kernel for I/O stays pinned until its
  completion is processed, whatever happens to the work that requested
  it.
- Optimistic reads of a page another thread may write go through atomic
  loads into local copies; no reference to such a page is formed.
- Every length or offset read optimistically is bounds-checked before
  use.
- A file descriptor handed to the kernel belongs to a file that stays
  open until the call returns: an op holds its file while it runs, so a
  `Close` releases the descriptor only after the last op on it.
- Memory the kernel writes into outside I/O, a clock reading or random
  bytes, is a live, writable buffer of the length the call is given.

## 3. Page state word

Each page has a 64-bit state word:

```text
state[p]
  bits 56..63  0 unlocked | 1..252 shared count | 253 exclusive | 254 marked | 255 evicted
  bit      55  set while a thread may be parked for the page
  bits  0..54  version, incremented on every exclusive unlock and on eviction
```

A thread parks only once it has set bit 55 or found it set. Three
transitions may let a waiter in: the end of an exclusive latch, by
eviction, by its exchange for a shared one or by a drop, an unwinding one
included; the fall of the shared count from 252; and its fall to 0. Each
clears the bit and, where it was set, wakes the waiters. The end of an
exclusive latch is one atomic exchange, so no bit set beside it is lost.
Any other transition of a shared page keeps the bit. An optimistic read
ignores it: a thread that waits fails no validation.

Optimistic readers read the version, read the page, and revalidate the
version. A reader may rely on an unchanged version and an unlocked word
meaning no writer changed the page between the two reads.

A page in flight for I/O is held exclusive until its completion is
processed, so cancellation of the requesting work never frees memory
the kernel writes into.

Rulings: buffer/cache/vmcache

## 4. Notes for the implementation

Non-binding.

Miri runs the unit tests of `adtb-sys`: page memory and its latches,
aligned buffers, CRC-32C, and the host runtime's thread bookkeeping.
Under Miri page memory is heap memory in place of the anonymous mapping,
and `crc32c::update` takes the table, by `cfg(miri)`, in place of the
instruction. The two
tests that install a seccomp filter to deny `io_uring_setup` are
ignored, since Miri runs neither. Nothing yet runs the engine over the
simulated storage of [runtime.md §5](runtime.md#5-simulated-storage)
under Miri, and nothing runs the real I/O backends under
AddressSanitizer or ThreadSanitizer.

```sh
$ miri            # in the dev shell, on its nightly toolchain
$ miri pages::    # only the tests matching a filter
```

Rulings: project/arch/unsafe/miri-io/sim-storage, project/arch/unsafe/miri-io/sys-tests

# Structural verification

`adtb_heap::verify` checks a whole database file for structural damage: the
pages and the log as the pager checks them, every heap, large-value
store, B-link tree and commit log, the routing from index entries to
heap slots, and the allocation bitmap against what refers to each page.
It runs only where no writer can exist. The `verify` command
([../spec/catalog.md §11.1](../spec/catalog.md#111-verification)) runs
its three checks while writers run, as section 4 states, and adds this
walk only on a file it holds, with no other call running. For the walk it
holds still every daemon of the database that may change the file: the
background worker, the vacuum worker, the reaper of transactions, the
closer of query windows and the ledger's sealer. Each stops at its next
wait and goes on when the walk ends. The scrub waits so before each page
it reads, whatever the maintenance budget, so the walk starts after at
most one page of a pass. The checkpointer runs on: it allocates only
pages of the pager's own, which the walk leaves out.

## 1. The inventory

Until the catalog exists, the caller names the structures of the file
in an inventory:

```text
Inventory {
  commit_log: Option<&CommitLog>,
  sums:  [Sum { heaps: [(CtorId, &Heap)], indexes: [&Index] }],
  trees: [BTree],      // B-link trees outside any index
  pages: [Pid],        // pages the caller refers to outside every structure listed
}
```

Each heap's large-value store is checked with that heap.

Preconditions:

- Every page allocated in the file belongs to exactly one structure of
  the inventory, or is listed in `pages`. The structures own pages as
  follows: a heap its directory pages, its heap pages and its
  visibility map pages ([mvcc.md §1](mvcc.md#1-one-heap-per-constructor),
  [§11](mvcc.md#11-index-only-scans)); a large-value store its
  directory pages and chunk pages
  ([mvcc.md §12.5](mvcc.md#125-large-values)); a B-link tree every
  node reachable from its root by downlinks and right links
  ([indexes.md §8.1](indexes.md#81-b-link-trees)); the commit log its
  root, directory and status pages
  ([mvcc.md §4.2](mvcc.md#42-the-commit-log)).
- No write runs while `verify_with` runs.

When the catalog exists it builds the inventory from its own records;
the catalog's pages are then one more structure.

A database quarantined whole may have no catalog to build an inventory
from. The `verify` command then runs no walk of this file
([storage.md §8](storage.md#8-quarantine)).

## 2. Findings

`verify(pager, inventory)` returns a report, and
`verify_with(pager, inventory, depth)` returns one to a depth:
`Depth::FULL` is `verify`; `Depth::STRUCTURE` leaves out the pager's
check of every page and of the whole retained log, so it reports no
pager finding, returns no commits, and verifies only the pages the
structures read, as every read does.

```text
Report {
  findings: [Finding { pid, problem }],   // sorted, each once
  pager: [storage::Finding],              // the pager's own findings, as it gives them (storage.md §7)
  commits: [xid],                         // every commit record in the retained log
  complete: bool,
}
```

| Problem | Meaning |
| --- | --- |
| `Damaged(damage)` | the pager refuses the page ([storage.md §3](storage.md#3-corruption-detection)) |
| `Structure(owner, what)` | the check of structure `owner` refuses the page; `what` names the fault |
| `Shared(a, b)` | structures `a` and `b` both refer to the page |
| `Unallocated` | a structure refers to the page, and the bitmap marks it free |
| `Leaked` | the bitmap marks the page allocated, and nothing in the inventory refers to it |
| `Overcounted { slot, count, versions }` | the head of an out-of-line value in `slot` counts `count` versions and only `versions` point at it |
| `Unsettled(owner, what)` | a directory page of heap or large-value store `owner` has an inner entry promising less than its child holds ([mvcc.md §1](mvcc.md#1-one-heap-per-constructor)); `what` names the entry |

Each structure is an `Owner`, by the owner id its pages carry: the commit log, a heap, a
large-value store, a B-link tree, or the pages the caller lists. `Finding::text` writes a
finding with each owner as its caller names it.

Besides each structure's own invariants, the checks cover:

- every value of a large-value store
  ([mvcc.md §12.5](mvcc.md#125-large-values)): its head counts at
  least the versions that point at it, a head of count 0 lies on a
  touched page, and every tail is named by exactly one chunk;
- every version's `next` that is not a heap-only successor on its page
  ([mvcc.md §5](mvcc.md#5-version-chains)): a version with no deleter
  names no successor, and one whose deleter the commit log says is
  running names a version that deleter wrote, when the inventory names
  the commit log;
- the commit log's status pages, which cover every id from its
  truncation bound to its reservation.

Postconditions:

- Every finding names the page that is wrong. An index entry naming a
  slot that holds no version, dead slot or redirect is a finding of
  the heap page the entry names.
- `complete` holds when every structure was read whole. A structure
  that cannot be read whole (a damaged page, a tree whose links are
  broken) leaves `complete` false, and no page is then reported
  `Leaked`, since the pages that structure owns are not known.
- A report with no findings and no pager findings means the file is
  structurally sound for the inventory given.

## 3. The mend pass

A crash between pruning a version and counting it off its values
leaves a head counting too many versions
([mvcc.md §12.5](mvcc.md#125-large-values)), a crash during a
change to a directory may leave the entries above it unsettled, and a
crash between a split and its parent's update leaves a page without its
downlink ([indexes.md](indexes.md)). The mend pass sets these right.

A close that owes the file no mend pass ends the log with a `Closed`
record. An open whose recovery finds the log ending past its last
`Closed` record, or with none, schedules one pass on the background
worker (section 6), never in its own path; an open that finds it ending
at one schedules none. A process that has not finished the pass it owes
closes without the record, so the next open runs the pass again.

`Database::mend` runs in two steps, checking before each page of a
tree's walk and before each store whether the worker is stopped, so a
close waits for at most one page's finish or one store:

1. For each tree, `finish_splits(pager, tree, hold, go)` walks each
   level by its right links and finishes each split whose page lacks its
   downlink, as an insert finishes one. For an index's trees `hold` takes
   the index's latch around each finish, which a rebuild's take-over also
   holds; under it a descent from the root by the page's low key must
   reach that page still at its level and still lacking its downlink, or
   the page is passed over. A tree whose walk fails is left as it is.
2. Holding vacuum off, for each heap, `mend_store(pager, heap, since,
   settled)` checks the heap and its large-value store alone as `verify`
   does, lowers every head it found `Overcounted` to the versions of the
   heap pointing at it, and settles every directory it found
   `Unsettled`. It frees no `Leaked` page.

Preconditions of `mend_store`:

- No vacuum runs, and every other change to a version or a count is made
  by a transaction.
- Every transaction running when the log's next position was `since`
  has ended, and `settled` returns once every transaction running when
  it is called has ended.

Postconditions:

- An incomplete check mends nothing; its first finding is left to
  `verify`.
- A head is lowered only when no update of its page was logged at or
  after `since`, and never below the versions that point at it.
- A head whose page changed is skipped. A pass that skipped a head, or
  left a structure unmended, is not finished.

After every crash and recovery, `verify` finds nothing the pass does
not mend, and after a pass that finished, no `Overcounted` head, no
`Unsettled` directory page and no page without its downlink.

No `sys::` relation states the pass. A test reads what it did through
the testing surface, and `verify` with the checks of `Depth::FILE`
finds what it left.

## 4. A run under writers

`verify` and `verify r` take a read-only transaction that waits for a
safe snapshot, since a constraint read at another snapshot may see a
state no serial order holds. A call that suspends
([server.md §5.1](server.md#51-implementation-status)) waits for that
snapshot before its run starts and shows in `sys::calls`; any other
waits within its run, whose row of `sys::jobs` says so. Neither runs in an open transaction or in
text that writes: the refusal is `command::outside_transaction`, shared
with `vacuum` and `reindex`, so a run never waits on its own caller.
Two runs may overlap, each with its own `sys::jobs` row and run number;
the lock on findings is held only for the number and the replacement.

Postcondition: with nothing damaged, a run reports nothing whatever
writers do meanwhile. Each check meets it as follows.

A read the device fails, of a page or of the log, its directory listing
included, is never a finding: `Pager::verify_live` and
`Pager::check_page` return it apart from their findings, and the run
fails with it as a storage failure naming the page, the log block or the
path, keeping none of its findings. The read of a page refused before,
for its checksum or otherwise, and of a page the pool holds changed are
such reads. A page the allocation bitmap calls free and no refusal holds
needs no read of its copy: a failed read of it fails nothing.

| Check | Runs | Why a problem it reports is not a writer's |
| --- | --- | --- |
| Page checksum and log position | `Pager::verify_live` | A page whose LSN is at or past the log's end at the start was written since and is passed over. A page that looks wrong is read again from the file under its exclusive latch, which no write-out or eviction holds with it. A log finding at or past that end is dropped |
| Each index's order, fences and levels | `BTree::check_live` | One latched read shows a page's own invariants. A fact about two pages counts only when the page linking to the other kept its LSN across the read of the other, so both held at one moment. A page without a downlink is rechecked against the page above it the same way. A pair a writer keeps changing is passed over after 16 reads and the walk goes on from the page reached, if it is a live page of that level |
| Row version to entry (`Missing`) | at the snapshot | A version the snapshot sees committed after its entries were written, and the entry names a root of its heap-only chain, read in one latch |
| Each link between versions on a heap page (`Structure`) | latest | One latched read shows both ends of a link. A writer changes a link and its successor under one exclusive latch. A hot-updated version names a successor its deleter wrote, and no two versions name one successor |
| Entry to row version (`Orphan`) | latest | The run holds off vacuum across each index. Only vacuum removes an entry or frees a slot an entry named, and a writer writes the version before the entry, so an entry read still names its version. A dead slot passes |
| Each admitted constraint (`Violation`) | at the snapshot | The snapshot is safe. A constraint reading a transition is not run. A constraint reading a damaged page reports that page, whatever the scope. One over the query memory is a `Structure` finding and the run goes on |
| Each stored row of a `catalog::` relation that is a function of the log against the row the log gives (`Structure`) | at the snapshot | Only a migration writes those rows, with the version they are of, in one transaction that no open transaction overlaps. Text printed from a declaration is not compared. Its cost is linear in the catalog's rows, in the operators of the log and in the sum over the versions of the log of the ids each holds, which finds the version that dropped each object |

An index with a fault of its own structure gets no cross-reference in
that run, since what its walk returns is not what it holds.

`Leaked`, `Unallocated`, `Shared`, `Overcounted`, `Unsettled`, every
`Structure` problem of a heap or large-value store but the link check above,
and the version-chain checks cannot be made exact under writers, and the specification does not list
them. They run only in `adtb verify FILE`, which holds the file, by
`verify_with(pager, inventory, Depth::FILE)`. `Unsettled` and
`Overcounted` are never findings: a crash may leave them on a sound file
and section 3 mends them. `Leaked` is a finding: only a migration, a rebuild of an index or a
file's creation allocates a page apart from what names it, and open
frees what a crash of one leaves. Every other problem becomes a `Structure` finding, written by
`Finding::text` with each owner named by the catalog's name of what it stores, except `Damaged`,
which becomes `Checksum` or `StalePage`, or `Structure` for a page whose format byte names no
format of its structure. Of the pager's own findings, a damaged page becomes the finding
`Damaged` does, and the others become `Structure`.

`verify r` filters page findings to the pages of `r`'s heaps, their
large-value stores and `r`'s indexes, and reports no log finding.

A running `verify` has a row in `sys::jobs`, removed when it ends, by a
panic included. A failure to keep the findings fails no run: the run
returns them with a `Structure` row saying they were not kept, and holds
them in memory until the next run over the scope or a reopen.
On a database quarantined whole the run keeps nothing in the file, and its
`Structure` row naming the mark says so
([storage.md §8](storage.md#8-quarantine)).

## 5. Kept rows

The rows of a volatile relation kept in the file are rows of constructor
14 of the roots heap, each `{ relation, group, ctor, format, row }`:
the relation's catalog id, the text naming what one writer replaces
together, the row's constructor position, the encoding of `row`, and the
fields as a sequence of tagged integers, instants and texts. Format 1 is
the only encoding; a reader refuses any other at open. A file written
before this constructor existed has no such rows and needs no migration.

Writes go through `Catalog::replace_kept` in a transaction of the write
path, one writer per group at a time. `sys::verify_findings` uses groups
`database`, `relation N` and `scrub`, N the relation's catalog id, the
scope of `spec/verify-scope/per-scope`, one row of group `counters`
holding the next run number and finding id, so both rise across a clean
run and a reopen, and one of group `scrub cursor` (section 6). Any run
removes the rows of a group `relation N` when the schema no longer has N. The engine loads kept rows at
open and holds them in memory for reads. Group `marks` is never written: the open makes it one
`Structure` row naming each object the pager quarantines, so a crash between a mark and the row
of the finding that set it leaves the mark named, and the end of a rebuild drops each row whose
object is no longer quarantined.

`sys::query_windows` keeps each window as group `window S`, S the window's start in
microseconds, one row of constructor `QueryWindow` per key, its fields the presence flag and key
of `query`, the fingerprint as one integer, the presence flag and key of `plan`, the start as an
instant, then the length, calls, rows, mean, p99 and serialization failures as integers, times in
microseconds. A reader refuses at open a row of the relation with other fields or a group other
than its start's. The windows' writer holds the same lock as the writers of `verify`, writes the
group of a window as it closes and deletes the group of a window past `StatsRetention` at a
later close; a compaction carries every group as it carries those of `verify`. A read of
`sys::query_windows` reads the groups from the file; the engine holds in memory only the open
window and each closed window whose write has not yet committed, and drops a closed window at
once while the file keeps nothing.

## 6. The background scrub

The engine has one background worker: one thread through the runtime's
spawn, started at open when the open owes a mend pass (section 3) or
`ScrubInterval` is not `None`, stopped at close before the engine waits
for calls, and joined there. It runs the mend pass first, then the scrub. It holds shared
state and no strong or weak hold on the engine, so a dropped `Database`
releases the file once the worker's current step returns.

A pass reads every data page from the file by `Pager::check_page`, one at
a time, against one reading of the retained log: for the first pass of an
open that armed its read-in gate, the reading that armed it, so a pass
due at open reads no log of its own; for every later pass, one from its
start or resume.

Postconditions:

- A page's checksum is judged on the file's copy, whether or not the pool
  holds the page. The pool's copy, when there is one, gives the page's LSN.
- A page written at or past the log's end at that reading has no stale
  finding, a repair included, whatever that reading says of its chain. A
  page that looks wrong is read again under its exclusive latch, as
  `verify` does (section 4), and no reading unconfirmed there is a finding.
- A page is judged against what holds it now, by `verify` too. A file
  copy under a changed copy in the pool is not damage, since the pool's
  copy overwrites it. A page the allocation bitmap calls free has no
  finding, looked at again after the latched reading, unless the pager
  already refuses it; that finding marks nothing.
- A new finding marks its index and replaces only group `scrub`, at once.
  The damage recorded maps then and at the end of the pass, and a mark
  that holds only in memory is a finding of the pass. A finding a row already
  states writes no row. At the end of a pass that read the whole file,
  rows it did not find go. A pass resumed from a saved cursor keeps them
  until the next.
- On a database quarantined whole, findings stay in memory, no cursor is
  saved, no further mark is set, and nothing reaches the log.
- A page the device fails to read is no finding and marks nothing, and
  the next pass reads it again. A read of the log the device fails is no
  finding either: the pass checks pages against what the reads of the log
  that succeeded say.

The cursor is a kept row of `sys::verify_findings`, group `scrub cursor`:
the next page, or 0 between passes, and the wall instant the last pass
started. It is saved at most once a minute during a pass, at the end of a
pass, when the setting pauses the worker and at close, each only when
changed, and only after the findings of the pages before it. A crash
leaves it at or before where the worker was, and a short process resumes
from it. A pass is due `ScrubInterval` after the last started; a file with
no cursor counts from its first migration, and a wall instant in the
future counts from now.

The worker sleeps after each step so that its steps and every vacuum's
together take at most the least of `VacuumBudget.io` and
`VacuumBudget.cpu` of the time they run, the log's reading included.
A budget of 0 reads nothing. A budget too small to compute a sleep from
sleeps the interval, or a minute if that is longer, and looks again. A
change of either setting wakes the worker.
A pass has a `Verify` row in `sys::jobs` from its first page to its last,
in this process, and none between passes.

A panic in the worker is not caught: it crashes the process, as on every
thread. A fatal I/O error ends the worker's thread and stops its database
(runtime.md §4). The worker is a daemon
of the runtime (runtime.md), so a simulated run neither waits for it nor
counts its timers against a deadlock.

A process killed within a minute of opening saves no cursor, so processes
that keep crashing that soon restart the pass.

TODO: verifying the log from a remembered position, so a caller that verifies often does not reread the whole retained log, needs the pager to offer it.

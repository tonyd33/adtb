# Versions and isolation

The transactions layer provides row versions, visibility, uniqueness
checks, serializable isolation and reclamation over the pages of
[storage.md](storage.md). Its consumers are the indexes of
[indexes.md](indexes.md), the executor of [execution.md](execution.md),
the maintenance of [maintenance.md](maintenance.md) and the replicas of
[replication.md](replication.md).

## 1. One heap per constructor

Each constructor of a relation-level sum has its own heap. A heap holds
rows of one schema only. A heap is keyed by (relation variable,
constructor id), whatever instantiation of a parametric sum the
relation variable holds.

Invariants:

- No constructor owns another's heap. A split or merge of constructors
  moves rows into the new constructors' heaps
  ([indexes.md §7](indexes.md#7-building-and-rebuilding)).
- A scan of a constructor relation reads its heap; a scan of the whole
  sum is the disjoint union of its heaps' scans, and an ordered scan of
  the sum merges ordered scans of each heap on the fly.

Each heap has a directory naming its pages, which is also its free
space map, and a visibility map of its own (§11). The catalog records
the heap id and the page id of the directory's root; the root names the
visibility map's root.

The directory is a tree of free space map pages owned by the heap
([storage.md §2.1](storage.md#21-page-header)). Each entry names a page
and holds a free space category: the page's free bytes times 256 over
the page size, at most 255. A directory page at level 0 lists heap
pages; one at level `l` lists directory pages at level `l - 1`. Pages
are numbered by position, in the order they were added, and each heap
page records its own position.

Invariants:

- The root's page id never changes. A full root moves its entries to a
  new directory page and lists that page alone, one level up.
- Every directory page but the last at its level is full, so the path
  to position `p` is the digits of `p` in base `fanout`, from the root.
  The last may be empty.
  `fanout`, the entries a directory page holds, is fixed when the heap
  is created.
- An entry with category `c` names a page with at least `c` times the
  page size over 256 bytes free. A level-0 entry has exactly its
  page's category, and changes only in the update that changes its
  page.
- An inner entry has at least the greatest category of its child, and
  is touched when an entry of its child is, except above a change not
  yet settled: a crash then may leave the entries above it promising
  too little. `verify` reports such an entry and the mend pass settles
  the directory ([verify.md](verify.md#3-the-mend-pass)).
- A heap page stays in the directory, at its position, until vacuum
  finds it empty (§10.1) or the heap is dropped. A removed page leaves
  a hole at its position, which the next insert needing room fills
  with a new page at that position.

Postconditions:

- A scan of the heap reads its pages in position order and each page's
  versions in slot order.
- A scan of a range of the pages the heap lists reads those pages as a
  scan of the heap does and skips any no longer of the heap; scans of
  the ranges of one listing, together, read what a scan of the heap
  reads at that listing.
- Each pager update a heap operation makes
  ([storage.md §2.3](storage.md#23-page-access)) latches at most five
  pages, transient reads included: at most two heap pages, at most one
  level-0 directory page, and a visibility map page, a bitmap page or
  further store pages within the bound. An insert, update, delete,
  retag, restore or copy to a history heap changes its heap pages and
  the level-0 entry of the page that takes the version in one update,
  the entry set from that page as written. Before it, in updates of
  their own:
  the counts of every value the new version points at
  ([§12.5](#125-large-values)), at most three store pages each; the
  bit of each all-visible page it changes, cleared in the visibility
  map; and the pages it allocates. A crash between them leaves values
  unpointed at, counts too high or bits clear on all-visible pages,
  never the reverse.
- A change to a level-0 entry latches only the directory page holding
  it. One that raises the category or changes the touched mark then
  settles the entries above it, the lowest first, each in an update
  latching that entry's page and reading its child. Adding a page
  grows the root, adds each directory page the position needs and adds
  the page, each in an update of its own. A search for room that finds
  an inner entry promising more than its child holds sets it the same
  way.
- Any number of threads read and write one heap at once, and vacuum
  runs beside them. Each page an operation changes is held under its
  exclusive latch ([storage.md §2.4](storage.md#24-latches)) from the
  read that decides the change to the update that makes it. A reader
  decodes a version, out-of-line values included, under its page's
  shared latch.
- Latches are taken in one total order: heap pages in page id order,
  then large-value store pages in page id order, then directory pages
  by level, the highest first, and in page id order within a level,
  then visibility map pages in page id order, then commit log pages: a
  commit that stamps heap pages latches them before the commit log
  pages it changes ([storage.md](storage.md#23-page-access)). No thread
  holds a latch while it waits for one earlier in the order. Every
  write to the heap's pages, its store's, its directory's and its map's
  takes its latches in that order, shared reads made while it holds a
  latch included.

Rulings: storage/table-per-ctor, storage/sum-scan/merge-append, encoding/native-cost/union-index, engine/in-heap, layout/fill/fsm

### 1.1 Rows

A heap is created with its row type, a list of `heap::FieldType`: the
constructor's fields in declaration order, the sum's header fields
first. A field type is a scalar, a record of field types in
declaration order, or a sum, listed as its constructors in declaration
order, each a `heap::CtorType` with its constructor id and its fields,
the sum's header fields first.

A heap reads and writes a row as `Vec<adtb::key::Value>`, one value per
field of the row type, in its order. Consumers rely on this row type:

- A field of a declared record type is a `Value::Record` of its fields
  in declaration order.
- A field of a sum type is a `Value::Sum { ctor, fields }`, `ctor`
  indexing the sum's constructors in declaration order, as the row type
  lists them. A one-constructor sum's value is `ctor` 0.
- A newtype is its representation and a reference its target's key.

Preconditions: every row a caller writes has a value of each field's
type; the heap panics on a row that does not.

`Heap::check_row(row)` checks that a row fits the heap's row format without
reading or changing pages. It returns `TooLarge { len, limit }` with `len`
a field's stored length and `limit` the value limit when a field's whole
value, a split sum's tag and payload together, is longer than the limit,
and otherwise in stored row bytes when the row cannot fit even with large
values out of line. A write of a row `check_row` passes does not fail with
`TooLarge`.
It has the same row-type precondition as a write.

Postconditions:

- A row read back equals the row written.
- How a row is laid out in its page, which fields go out of line and
  in what order fields are stored is the heap's
  ([§12.2](#122-row-body)); no consumer depends on it.

## 2. TIDs

A TID is 64 bits: a 48-bit page id and a 16-bit slot. In an index
entry it is stored big-endian. A TID names its page in the global page
space ([storage.md §1.1](storage.md#11-one-page-space)), so a TID read
from one heap's version may name a page of another heap of the sum.

A TID stays valid while the version it names is retained: in-page
compaction moves tuples without changing their TID.

In a version header a TID is one little-endian `u64`, the page id in
the upper 48 bits and the slot in the lower 16. Zero names no version,
since page 0 is a file header copy.

Rulings: mvcc/version-tid

## 3. Version header

Every version starts with a 24-byte header:

```text
0   u64  xmin    inserting transaction
8   u64  xmax    deleting or superseding transaction, 0 when none
16  u64  next    TID of the successor version, in this heap or, when moved, another heap of the sum
24       body, at a fixed offset for every row of the heap
```

Each version also has a `u16` of flags held in its slot, not in the
header ([§12.1](#121-page-arrangement)). A flag change is a page change
and is logged as one.

| Flag | Meaning |
| --- | --- |
| moved | The successor is in another heap of the sum; `next` names it (§6) |
| retagged-in | This version was inserted by a retag |
| hot-updated | The successor is a heap-only version on this page |
| heap-only | No index entry names this version |
| kept | A copy of this version is in its constructor's history heap (§10.3) |

The heap gives its callers a version's writers as the transactions
layer's `Writers`, an inserter and an optional deleter, with its
`next`, and decides no visibility; a deleter of 0 in the header is
none. The successor rule (§5), clearing the deleter and a version's identity are operations
of `Writers`. A writer that sets a version's `next` sets its
moved and hot-updated flags for that successor, clearing any an
aborted writer left; a delete sets the deleter and clears `next` and
both flags.

There is no attribute count, header length or null bitmap: the heap's
row type fixes the body layout, and no field is NULL. There are no
commit-status bits; readers consult the commit log (§4). A
transaction's command ids for its own versions live in its local
state.

Rulings: layout/tuple-header/lean

## 4. Transaction ids, the commit log and snapshots

### 4.1 Transaction ids

Transaction ids are 64 bits and never wrap, so versions are never
frozen. Ids are assigned in increasing order from 1; the value 0 is
never an id and is what `xmax` holds when no transaction deleted the
version. Constructor ids need no counter: they follow from the operator
log.

Ids are assigned from a reservation. Before the first id of a new
reservation is assigned, the transactions layer logs an xid allocation
record (`Pager::reserve_xids`) naming the first id past it, and forces
the log.

Postconditions:

- An id is never assigned twice, across any number of crashes, whether
  its transaction committed, aborted or was running at a crash.
- Assigning ids never exhausts them in practice: at one id per
  nanosecond the 64-bit space lasts over 500 years. Once the last id
  is spent, starting a read-write transaction is refused; snapshots
  and reads go on. The id `2^64 - 1` is never assigned.

`Transactions::begin` returns a `Begun` guard for the new id and
starts the id in the waits (§6) before any version names it. The id
is running until `Transactions::commit` or `Transactions::abort` takes
the guard, or the guard drops. Each of the three reaches one end in
`Transactions`, which every transaction, the catalog's among them,
takes: it records the commit or the abort, or keeps the id unresolved
when nothing is recorded, takes the id out of the running
transactions, and then ends it in the waits, waking its waiters. No
other path records a commit in the commit log of an open database, and
only `Transactions::truncate_swept` records an abort beside it, of an
id kept unresolved. A lookup of how this process counts an id waits for no end
being recorded: while the commit log says an id that has begun is in
progress and the id is not unresolved, the lookup counts it running.

- A commit that fails aborts the id and returns the commit's failure,
  or the abort record's when that fails.
- A dropped guard aborts the id best effort: a failure to record the
  abort is counted, not returned, and a guard dropped while its thread
  panics, or after its pager closes, records nothing.
- An abort whose record fails, or that records nothing, leaves the
  commit log saying the id is in progress. This process counts it aborted, as recovery settles it: a
  reader treats it as not committed, a write meeting a version it
  wrote neither waits for it nor fails on it, and pruning and vacuum
  remove the versions it inserted and clear it as a deleter. It is
  unresolved until the next call of `Transactions::truncate_swept`
  records its abort, unless a fatal I/O failure has stopped the
  database, or until the next open: it bounds the resolved id each
  reservation logs and the truncation of the commit log (§4.4), as a
  running id does, and bounds no horizon of pruning or vacuum (§9,
  §10.1), which pass it. A record that fails without stopping the
  database, and one skipped, logs nothing, so a later abort record
  contradicts no record of the id.
- A panic inside `commit` or `abort` leaves the id running in memory
  and in progress in the commit log; the process ends, and recovery
  settles it.

### 4.2 The commit log

The commit log holds 2 bits per xid (in progress, committed, aborted)
in commit log pages of the file. A status page holds its page number,
written when it is allocated: the identity of the file's copy of a
status page the open settles from. Commit positions are not in the
commit log; for the time-travel window a separate map gives them
(§10.3). The commit log is found by its root page, whose page id the
catalog records.

Invariants:

- Every id below the reservation has a status; an id's status changes
  once, from in progress to committed or aborted.
- Readers never write commit log pages or heap pages to record a
  status.

A status lookup of 0 or of an id at or past the reservation fails as
unreserved. A version header naming such an id is damage of the page
holding it: a reader or writer whose lookup fails so refuses that page
and records it as damaged, as for a page of the wrong shape, and
`verify` reports the version.

A commit changes the commit log page to committed and then logs the
commit record; an abort does the same with aborted and the abort
record. A commit is durable once the log is durable past its commit
record. A transaction, read-only included, is acknowledged only once
the log is durable past its own commit record and past the commit
record of every commit its snapshot reads; `Taken::reached` gives a
position at or past the last of those and before every other commit, and
is the only position a snapshot states; its life is the one before the open's while no commit
of this open is read. Every commit, a catalog transaction's
included, goes through `Transactions::commit_with`, or
`Transactions::commit_changing`, which logs a change of one more page
in the batch of the commit record, on the same path: under the
serializer lock it records the commit and publishes its position, and
out of it waits for that durability before it returns the
`DurableCommit` that acknowledges the commit, which nothing else makes.

A commit checks what its transaction wrote against the quarantine marks
before its commit record ([storage.md §8](storage.md#8-quarantine)).

A commit log page that fails verification quarantines the whole
database, since every relation's visibility reads the commit log. The
durable database mark derives from the page's damage record
([storage.md §8](storage.md#8-quarantine));
the in-memory state keeps the first damage for the transaction layer,
which holds no reference to the marks. `Transactions::open` reads every
status page before it writes any, so a status page damaged at rest,
other than one that lost a write, quarantines the database at open, the open sets the mark and no id is
resolved. A retained log too damaged to settle an id in progress does
the same. A catalog row is then read only as
[storage.md §8](storage.md#8-quarantine) states. From then on every transaction is refused with the corruption fault: no
transaction starts, takes a snapshot, commits or aborts, and status
lookups fail naming the damaged page. The database opens for `verify`
and `dump` only. If the root or a directory page itself is damaged, the
commit log does not open, and the file opens with no commit log at all
([storage.md §8](storage.md#8-quarantine)).

A commit log page the device fails to read is not damage. A `begin`
that reserves ids, a commit, an abort, a status lookup or a truncation
that needs it fails with `Error::Unread`, or `StatusError::Page`, naming
the page as `Unreadable`; nothing is refused whole or recorded, and the
next call reads the page again.

Any number of threads share the transactions layer's commit log.
A status lookup waits for no commit or abort: only for a reservation
of more ids or a truncation, which change the set of status pages, and
for the latch of a status page another thread is changing.

Precondition on the pager: a page change and the commit or abort
record logged by the next call on the pager lie in one batch
([storage.md §5.3](storage.md#53-blocks-and-segments)), so a crash
keeps both or neither.

Recovery replays the commit log pages as any pages
([storage.md §7](storage.md#7-recovery)); it does not read the commit
and abort records. Opening the commit log after recovery then settles
every reserved id still in progress: as committed when the retained log
holds its commit record, and as aborted otherwise. A status page that
lost a write can hold an id in progress whose commit record lies past
the page's LSN, so the open reads the retained log from the oldest LSN
of a status page holding such an id to the end of the log recovery
kept. When that stretch of the log is not whole and readable (a segment
it cannot list, open or read, a batch whose records do not decode, or a
block missing), the open quarantines the whole database for that open
only, writing no mark, and settles no id.

A status page whose LSN is below the one the pager expects of it
([storage.md §3](storage.md#3-corruption-detection)) is refused stale to
every reader but the commit log. The open of the commit log reads the
file's copy of such a page, settles every id on it in progress from the
same retained log, and writes it back as a change from that copy. The
settled page is correct and stays served: `verify` reports its lost write
once, as a settled page, refuses nothing and marks nothing. A lost write
it finds at other LSNs after the settle is new damage and quarantines the
database. When the database is already
quarantined whole, the open writes nothing but still reads that stretch
of the retained log, and quarantines the database as above when it is
not whole and readable.

Postconditions, after a crash and recovery, on an open that quarantines
nothing:

- An id reads as committed exactly when its status page says so, when
  its status is in progress or unreadable and a commit record of the
  retained log names it, or when it lies below the truncation bound. A
  readable aborted status stays aborted whatever the log holds. An
  acknowledged commit whose commit record the retained log holds
  therefore stays committed.
- Every other id below the reservation reads as aborted. No id below the
  reservation reads as in progress until new transactions start.

The retained log starts at its first segment; a recycle
([storage.md §6](storage.md#6-write-ahead-and-checkpoints)) removes
segments before it. A record in a recycled segment is not read. The
retained log proves the ids in progress on the file's copy of a status
page refused stale when it holds a record of the page that changes it
from that copy. When the copy holds an id in progress and the retained
log holds no such record, or when the copy is not the status page of the
number the directory names at its page id, the open settles no id: the
page stays recorded as damage, stale, and quarantines the whole database
as a damaged status page does. A recycled commit never reads as aborted.

### 4.3 Snapshots

A snapshot is:

```text
snapshot { xmin: u64, xmax: u64, in_progress: [u64] }
```

`xmax` is the next id to be assigned when the snapshot is taken,
`in_progress` the ids then running, in order, and `xmin` the oldest of
them, or `xmax` when none runs. Every id below `xmin` had resolved, or
was unresolved, when the snapshot was taken. An unresolved id is out of
the running transactions with its abort not recorded (§4.1); the commit
log says it is in progress, and it counts as not committed.

Visibility rule: a version's writer `x` counts as committed for
snapshot `s` when `x < s.xmax`, `x` is not in `s.in_progress`, and the
commit log says committed. The in-progress test precedes the commit log
lookup: a writer the snapshot excludes never counts, whatever the log
says. Readers never write heap pages to cache a writer's status.

A reader is the transaction `r`, or none, reading at snapshot `s`;
mvcc's `Reader` is the one visibility operation. `Reader::sees` takes a
version's writers and returns `Seen`: whether the version is visible
(§5), and the writer its visibility turned on. `Reader::before`
resolves that writer to the one the read is before (§8.2): the inserter
of a version the reader misses, or the deleter of one it sees, when
that writer neither counts as committed nor aborted; otherwise none.
Only `before` consults the commit log for a writer the snapshot
excludes. A writing transaction's uniqueness probe (§7) and write check
(§6) are reader operations given its id.

### 4.4 Truncation

The commit log is truncated from below.

Preconditions for dropping the commit log prefix below a bound `b`:

- every xid below `b` has resolved;
- vacuum has removed from every heap every version written by an
  aborted xid below `b`;
- vacuum has cleared the `xmax` of every version whose deleter aborted
  below `b` (§10.1).

Postcondition: every xid below `b` reads as committed, and no
remaining version names an aborted xid below the bound. The bound is
recorded in the commit log's root page, in the same change that drops
the prefix; the commit log pages that held only ids below it are freed.

`Transactions::truncate_swept(pager, swept)` is the one call that
truncates. It truncates below the bound the call before set aside, once
no snapshot held and no marker pinned at that call is held, then
records the abort of each unresolved id, under the state lock, stopping
at the first record that fails, which counts nothing more: each id was
counted unrecorded once, as it ended. It then
sets aside the next bound,
unless one waits: the least of the
oldest running id, the oldest unresolved id, and the greater of `swept`
and the first id at or past the current bound whose status is not
committed. It returns the bound and that first id when it lies below
the oldest running and unresolved ids: an aborted id holding the bound.

Precondition: no version of any heap names an aborted or unresolved id
below `swept`, as inserter or as deleter.

The write path's background vacuum calls it before each look for a
vacuum due, and tries again at the next look when it fails, with
`swept` the least, over every heap the catalog records (each
constructor heap of each relation, and the catalog's rows heap), of the
`clean_below` of its last finished vacuum since open (§10.1), or the
first id for a heap not vacuumed since open, and the first id when the
catalog could not be read. A history heap holds only versions whose
inserter and deleter both committed (§10.3) and does not count. While
an aborted id holds the bound and more ids than one status page holds
are assigned past it, every heap whose last vacuum did not pass that id
is due a vacuum.

What holds the bound:

- a running transaction, and an unresolved one until its abort is
  recorded: two calls of `Transactions::truncate_swept` on an open
  database whose records succeed, or the next open;
- an aborted id, until every heap has been vacuumed past it;
- a snapshot held or a marker pinned by a read of the past when the
  bound was set aside, until it is released, so no reader judges, after
  the truncation, a version it read before vacuum removed it.

A backup, an archive and a physical replica read the commit log as
pages and log, where the truncation is a logged change of the root and
directory pages after the commit and abort records of every id below
the bound; none of them holds the bound. No replica serves reads yet;
one that does must hold the bound as a local snapshot does.

Rulings: mvcc/xid-clog, mvcc/xid-width/xid64, mvcc/status/clog-lookup

### 4.5 Transactions of the write path

`write::Database::begin`, `begin_read` and `begin_deferrable` return
a `Txn`. It holds its id's `Begun` guard when it writes, which holds
its id's registration with the waits, its snapshot's `Hold`, its entry
in the serializer, and its snapshot in the readers when it only reads.
`Database::commit`, `Database::abort` and `Database::abandon` take
it; dropping it aborts it, with no reply. It reaches the
transactions, the serializer, the readers and the waits through one
`write::Session` it shares with its database and keeps alive, so it
needs neither the engine nor the database: a call holding the engine
weakly keeps it across steps, and it may outlive both. It is `Send`.

Postconditions:

- A `Txn` ends once. `commit`, `abort` and `abandon` mark it ended
  before anything else, so a failure inside them never reaches its
  drop. A panic inside them releases on unwinding what they had not
  yet released, as a drop does, without counting as one.
- `abandon` ends a `Txn` whose call has failed, or a call releases
  with its `Txn` open, and returns which reply the call owes. It
  releases what the `Txn` holds as `abort` does and records its id's
  abort before it forms the call's own failure. Once the record is
  written the reply is that failure; when the record fails it is the
  record's failure, mapped as any write-path failure is, and the
  record is counted as unrecorded. A record fails only on a fact about
  the database: damage this call found, an I/O failure, the database
  already refused whole, or the engine closed. The call settles with the
  record's failure, not its statement's failure, and not the reply to a
  stop its owner requested before or while it failed.
- Every caller ending a `Txn` after a failure abandons or drops it; none
  returns an abort's error of its own choosing.
- A `commit` that fails abandons the `Txn`: it returns the commit's
  own failure, or the abort record's when that fails.
- Dropping a `Txn` that has not ended releases its entry in the
  serializer, its snapshot in the readers, its hold and its
  registration with the waits on every path, wakes the waiters of its
  id, and aborts its id as a dropped `Begun` does (§4.1).
- A drop on a panicking thread or after the pager closes records
  nothing: the safe snapshot markers it would log wait for the next
  end, and its id's abort is unrecorded. A read-only transaction that
  ends before its marker is logged gets none.
- The versions a dropped `Txn` made dead are counted for vacuum, and
  wake the background worker when a relation is then due, as a
  commit's and an abort's do.
- Under `testing`, a drop counts as an end by drop unless one of the
  `Txn`'s own operations has returned an error other than a suspension
  on a transaction wait, which marks it failed. The count is asserted
  zero by an engine close that closes the engine and by every drop of
  the write-path test world, except on a panicking thread. Drops after
  the close's assertion, those the scheduler's shutdown and a stopped
  reindex cause, and a simulated process that ends without a close are
  not asserted.

Precondition: a holder drops a `Txn` holding none of the serializer's
lock, the readers' lock, the waits' lock, the dead counts' lock, the
lock of the transactions and the scheduler's lock over its calls,
which a woken waiter takes.

## 5. Version chains

Chains run oldest to newest: an update writes a new version and points
the old one's `next` at it; index entries name the version they were
inserted for (version TIDs). A reader wanting the newest version walks
forward; an older snapshot stops at the first version it can see.

A version's successor is the version its `next` names, on its own page
or another, only when the named version's inserter is this version's
deleter, as `Writers::precedes` decides it. A `next` naming any other
version names no successor, and the chain ends at the version.

An update is heap-only when it fits on the same page and changes no
field that is a key field of an index whose constructor set contains
this heap's constructor. Field values are compared bytewise, so a
value-level sum field that changes constructor is a change. A heap-only
update adds no index entries; any other update inserts a new entry
into every index whose set contains the constructor. Creating an index
over a constructor set handles broken heap-only chains in those heaps
only.

A version whose header holds `xmin` and `xmax` is visible to a
reader `r` at snapshot `s`, as `Reader::sees` (§4.3) decides it, when:

- `xmin` is `r`, or counts as committed for `s` (§4.3); and
- `xmax` is 0, or is neither `r` nor counts as committed for `s`.

A version is visible to the transaction that wrote it whatever the
command; which of its own versions a statement sees is decided by the
command ids in the transaction's local state. Visibility reads no flag
of §3: a moved version is invisible to newer snapshots by its `xmax`,
like any superseded version. A deleter that aborted leaves the version
visible until vacuum clears its `xmax`.

The heap walks a chain from a TID in a named heap through each `next`,
across the heaps of that heap's relation, which the caller names, and
returns the first version a caller's predicate accepts, with its TID,
the heap id of its page, its header, its flags and its row; or none,
when the chain ends first. The heap reads each version the walk visits,
with its out-of-line values, under the shared latch of its page, and
runs the predicate once the latch is released, so the row returned is
the one read with the header the predicate accepted. A predicate that
fails ends the walk with its failure. A redirect line pointer
([§12.1](#121-page-arrangement)) is followed to the version in the slot
it names; a redirect to a slot holding no version ends the chain. A
slot holding no version ends the chain, as do a page that is not a heap
page of the relation, a version the walk already visited, a
version that is not the successor of the version before it, and a
version on a page of the wrong owner: the first version must
be on a page of the named heap, the successor of a moved version on a
page of another heap of the relation and flagged retagged in, and any
other successor on a page of its predecessor's heap. A version's `next` may name a
successor vacuum freed, and whose slot or page was taken again; an
index entry read before vacuum's index pass may name a slot or page
vacuum freed and something else took, a large-value store's slotted
page among them.

A `next` that names no successor written by the version's deleter is
allowed only when that deleter has resolved: it aborted and vacuum has
not yet cleared it, or it committed and the successor is dead under its
own heap's watermark while the version is not yet freed under its own,
as a retag across heaps with different watermarks leaves. A version
whose deleter is running always names a successor that deleter wrote,
and a version with no deleter names none.

The write layer passes a checked version target containing the TID and the
header whose deleter it checked against the commit log. An update, delete,
retag or restore using that target compares the complete header under the
old page's exclusive latch before changing it. A mismatch returns a changed
version error and commits neither the old-page change nor a successor. A
target whose slot holds no version is a mismatch with no current version. A
target whose page is not a heap page of its heap is damage: the heap answers
a mismatch with no current version, and the retry's read of the version
refuses the page and marks its holder. The write layer treats a mismatch as
a serialization failure, so a registered call retries the whole transaction
at a new snapshot. A restore names the exact header installed by the
statement being undone.

Every caller other than a heap test passes a checked target. A test passing
only a TID excludes concurrent changes to that version for the duration of
the operation.

An update names the key fields of every index whose constructor set
contains the heap's constructor. The heap decides whether the update is
heap-only and reports it; the caller inserts index entries for the new
version exactly when it is not.

Rulings: mvcc/o2n, mvcc/version-tid, mvcc/hot/per-heap

## 6. Retag

Retag keeps the row's key and moves the row atomically into another
constructor's heap. For the update below on the `EmailPass` row with
key `k`:

```adt
update i in identities where i.id == k
set match i
  | EmailPass e -> Google { user: e.user, gid: g }
  | Google o    -> o
  | Apple a     -> a
```

the writing transaction `T`:

1. Inserts the new version in the `Google` heap at `tid'` with
   `xmin = T` and the retagged-in flag.
2. Sets `xmax = T`, the moved flag and `next = tid'` on the old version
   in the `EmailPass` heap.
3. Inserts an entry `(k, Google, tid')` into every index whose
   constructor set contains `Google`. The old entry `(k, EmailPass,
   tid)` stays in every index containing `EmailPass` until vacuum.
4. Checks each new entry against range locks as an insert of a
   `Google` row (§8.2).

Postconditions:

- A retag is never heap-only.
- Each out-of-line value of the new row is written to the store of the
  new heap ([§12.5](#125-large-values)).
- Snapshots older than `T` find the old version through the old entry;
  newer snapshots find the new one.
- A uniqueness probe that finds the old entry skips it because its
  version's deleter is `T` itself.
- A walk of the chain to the newest version (vacuum, `verify`) follows
  `next` across heaps: page ids are global, so the successor's TID
  names its page in the other heap. A transaction that retags a row
  from `A` to `B` and back to `A` leaves each version's `next` naming
  exactly its own successor.

A transaction that finds the old version being updated, deleted or
retagged by `T` waits for `T`. If `T` commits, the waiter fails with a
serialization failure; if `T` aborts, the waiter proceeds on the old
version. A waiter never re-evaluates its statement on a successor.

Rulings: union-index/retag/move, engine/retag-chain/forward-pointer, engine/retag-snapshot/two-entries, mvcc/link/key-relookup, layout/succ/key-probe, mvcc/link/reinsert/in-flag

## 7. Uniqueness checks

An insert into a unique index probes its key range
([indexes.md §2](indexes.md#2-entries)). For each equal entry it
fetches the version from the heap the entry's constructor id names and
checks it against the latest committed state, not the inserter's
snapshot:

| Version found | Outcome |
| --- | --- |
| Live, committed, visible to the inserter's snapshot | Conflict |
| Live, committed after the inserter's snapshot | Serialization failure |
| Inserted by a transaction in progress | Wait for it; serialization failure if it commits, proceed if it aborts |
| Deleted by a transaction committed before the inserter's snapshot | Skipped |
| Deleted by a transaction committed after the inserter's snapshot | Serialization failure |
| Deleted by a transaction in progress, the version visible to the inserter's snapshot | Wait for it; serialization failure if it commits, conflict if it aborts |
| Dead to every snapshot, or deleted by the inserter itself | Skipped |
| Taken back by a failed statement of its own transaction | Skipped |
| Inserted by another write of the same statement | Conflict, reported at the statement boundary |

A wait ends when the awaited transaction commits or aborts; the
inserter then decides the same version again by the table, so a wait
on an inserter that commits ends in a serialization failure, and one on
a deleter that aborts in a conflict. Waits for a writer of a row (§6)
are decided the same way: a version whose `xmax` names a running
transaction waits for it, one whose deleter committed is a
serialization failure, one whose deleter aborted proceeds.

Preconditions:

- The probe and the insert of the inserter's own entry are one atomic
  step with respect to every other insert of the same key, so of two
  concurrent inserters of a key, one finds the other's entry.
- Nothing latched is held across a wait; a wait parks through the
  runtime ([runtime.md §1](runtime.md#1-time-threads-and-randomness)),
  ending with the error of a stop of its statement or of the engine's
  close, or suspends its call. A suspended wait fails the statement, which
  releases its worker and undoes every statement the call ran; once
  the awaited transaction ends, the caller reruns them on the same
  transaction and snapshot. The rerun does not restart the statement
  time limit: the wait counts toward it as a parked wait does. The
  statements before the one that suspended rerun without the limit,
  and the suspended statement's limit is later by the time their rerun
  took, so a suspended and a parked call reach the limit alike.

Postconditions:

- A wait that would close a cycle of transactions waiting for each
  other fails the waiter with a serialization failure instead.
- An inserter never waits for itself, and never fails or conflicts on a
  version it deleted.
- A conflict is a read of the version found: its SIREAD tuple lock is
  taken and the key probed again before the conflict is decided, so a
  transaction that goes on after the refusal conflicts with a concurrent
  update, delete or retag of that version (§8.4).
- A refusal is by the violated constraint of least name
  ([../spec/constraints.md §7](../spec/constraints.md#7-checking-and-violation-reports)),
  so it tells that no other row holds a key the statement inserted into a
  unique of no later name. A statement no constraint refused tells that
  of every key it inserted, though a fault, a limit or a later statement
  of its call then takes it back. Before a statement is taken back, a
  range lock is taken on each key it tells to be free, over every
  constructor of the index.

Invariant: a key may hold several entries, at most one of them for a
live version. No other constructor's heap is locked.

The error a conflict reports is stated in
[../spec/semantics.md §6.6](../spec/semantics.md#66-statements).

Rulings: engine/wait-inserter

## 8. Serializable snapshot isolation

### 8.1 What the transactions layer guarantees

Every transaction is serializable; there is no weaker level
([../spec/transactions.md §1](../spec/transactions.md#1-serializability)).
The transactions layer provides it by serializable snapshot isolation
over the in-heap versions: readers read their snapshot and never block;
a writer that would create a dangerous structure of two consecutive
rw-antidependencies among concurrent transactions aborts one of them
with a serialization failure. A write that meets a row version
committed after the writer's snapshot (an update, delete or retag of a
row a later commit changed, or a wait on such a writer, §6) is a
serialization failure, never a key violation and never a re-evaluation
on the newer version.

A statement reads constructor relations through predicates. Its
denotation depends on `D(r.C)` only through sets `{ v ∈ D(r.C) | P(v) }`
for predicates `P` the transactions layer tracks; a read of `r.S` is a
predicate read of every `r.C` with `C ∈ S`. A write `T'` changes the
matches of a predicate read of `r.C` by `T` when a version `T'`
installs, or the one it replaces, is a row of `r.C` that satisfies `P`.

The dependency graph of a history has the committed transactions as
nodes and an edge `T → T'` when:

| Edge | Condition |
| --- | --- |
| write-write | `T'` installs the next version of an item after a version `T` installed |
| write-read | `T'` reads a version `T` installed, directly or through a predicate |
| read-write | `T'` installs the next version of an item, or changes the matches of a predicate, after the version or state `T` read |

Postcondition: every history the database produces has an acyclic
dependency graph over its committed transactions. A transaction that
would make the graph cyclic does not commit; it fails with a
serialization failure. Each test against a later commit
([../spec/semantics.md §8.3](../spec/semantics.md#83-tests-against-later-commits))
is a read-write edge whose cycle the guarantee forbids.

Consumers may rely on serializability for rules that would otherwise
need their own locks:

- A constraint check, including an at-least-one check, is a read of
  its transaction, so two concurrent deletes that together violate it
  form a dangerous structure and one aborts. Concurrent checks cannot
  jointly admit a violation
  ([../spec/constraints.md](../spec/constraints.md)). The checks of
  [maintenance.md](maintenance.md) need no locks of their own.
- A reference check reads its target, and a retag's recheck of
  referrers reads the referring range; a concurrent insert of a
  referrer typed by the old constructor and the retag conflict through
  those reads.

### 8.2 SIREAD locks

SIREAD locks record reads; they never block. A writer checks the locks
its writes cover and records a rw-antidependency for each.

| Lock | Taken by | Conflicts with |
| --- | --- | --- |
| Tuple `(heap, tid)` | reading a version, or being refused by one that holds the key or unique value inserted (§7) | an update, delete or retag of that version |
| Index range `(index, lo, hi, ctors)` | an index scan or probe, over the gaps between the entries it saw, or a refusal, at each key it tells to be free (§7) | an insert of an entry in `[lo, hi]` whose constructor is in `ctors` |
| Heap `(heap)` | a sequential scan of a heap, from before it lists the heap's pages | any insert into that heap |
| Schema version `(v)` | every statement, for the schema version it runs at | the commit of a migration producing a later version |

A read whose outcome depends on a writer its snapshot does not count
as committed records a rw-antidependency from the reader to that
writer, unless the writer aborted: reading a version whose deleter is
such a writer, and missing a version whose inserter is one. The locks
above cover writes after the read; this covers writes before it.

A version a failed statement took back is one no transaction can ever
see, so nothing another transaction reads or writes comes before or
after it, but for the keys its own transaction learned to be free by it
(§7): a read that meets it records nothing, and a statement's
inserts are checked against the locks only once no constraint refuses
the statement.

Range locks are next-key ranges, not leaf pages. Each range lock
carries the constructor set the query read, as a set over the index's
constructor ids, so a query over `identities.(Google | Apple)` that
scans the key index does not conflict with an `EmailPass` insert into
the range:

```adt
from i in identities.OAuth where i.user == u select i.id
-- range lock on the index over user, ctors {Google, Apple}
```

A lock may be widened to a coarser one (a page, a heap, a whole
index); a widened lock keeps the union of the constructor sets.

A sequential scan that stops once one row decides its query, an
`exists` or `is_empty` that found its row, keeps in place of its heap
lock page locks on the pages it read, widened to a heap lock past the
page limit, whether or not it reached the heap's last page. A page lock
conflicts with an update, delete or retag of a version on that page and
with no insert. A scan that ends without stopping keeps its heap lock.

A retag's new entries (§6) are checked against range locks as
inserts of rows of the new constructor, so a serializable scan of
`identities.Google` that saw no row with key `k` conflicts with a retag
of `k` into `Google`. Tuple locks on the old version conflict as for
any update; they are not copied to the new version.

Applying a migration writes the schema version, so a transaction whose
statements ran at version `n-1` and a migration producing version `n`
form a rw-antidependency, and a transaction that also writes is
serialized against the migration like any other writer.

A bulk load that builds an index over an empty constructor set
([indexes.md §7](indexes.md#7-building-and-rebuilding)) inserts no
entries one by one. Its commit is checked as an insert into every
constructor heap it fills: it conflicts with every heap lock on those
heaps and every range lock, on any index over them, whose constructor
set contains one of them. Its constraint checks take SIREAD locks as
any read does.

A split or merge of constructors replaces the tuple, page and range
locks held on the rewritten heaps and their index ranges by one heap
lock on every heap the operator writes, so later writes to those
constructors conflict with the old readers.

A probe of a hash index ([indexes.md §6.2](indexes.md#62-hash-indexes))
takes a range lock whose two bounds are the probed hash value, with the
probe's constructor set; an insert of a bucket entry is checked as an
insert of an entry whose key is its hash. No hash index is built yet.

Range bounds are encoded keys ([indexes.md §3](indexes.md#3-key-encoding)),
so a scan of the keys with prefix `p` locks from `p` up to the first
byte string past every extension of `p`, and an equality probe locks
`[k, k]`.

### 8.3 Deferrable read-only transactions

Reads on the primary run under SSI and never wait for a safe snapshot.
Only a transaction declared `read_only deferrable` waits for one on
the primary: a snapshot with no concurrent read-write transaction that
could still make it part of a dangerous structure. It then runs without
SIREAD locks and never aborts with a serialization failure. The primary
logs a marker for each safe snapshot it finds
([replication.md §2](replication.md#2-safe-snapshot-markers)).

A read-only snapshot is pending until every read-write transaction
running when it was taken has ended. It is unsafe once one of them
commits with a rw-antidependency on a transaction that committed before
the snapshot; it is safe when all have ended and none did so. A
deferrable transaction waits until its snapshot is decided, parked
through the runtime or with its call suspended, and takes a new
snapshot when it is unsafe. Any
read-only transaction whose snapshot becomes safe drops its SIREAD
locks and records nothing more.

The marker is logged when the serializer finds a snapshot safe, at the
start of a read-only transaction with no concurrent read-write one or
when the last of them ends, and never for an unsafe snapshot. It covers
every commit at or before the commit position of the latest commit the
snapshot reads (§4.2), or, when it reads only commits from before the
commit log was opened, the position the log was durable to then. The
snapshot is encoded as `xmin` and `xmax`, then each in-progress id in
order, each a little-endian `u64`.

### 8.4 Dangerous structures

Two transactions are concurrent when neither committed before the
other's snapshot was taken. A rw-antidependency `T → T'` between
concurrent transactions is recorded at whichever comes second:

- `T` reads a version whose inserter `T'` its snapshot misses, or whose
  deleter `T'` it does not count as committed, and `T'` has not
  aborted;
- `T'` writes what a SIREAD lock of `T` covers.

A dangerous structure is `T1 → T2 → T3` with `T3` the first of the
three to commit (`T1` may be `T3`); if `T1` is read-only, `T3` also
committed before `T1`'s snapshot. When a new rw-antidependency or a
commit would complete one, the transactions layer aborts one
transaction of it with a serialization failure: the pivot `T2` when it
has not committed and is not the caller, else the caller.

Preconditions on the transactions layer's callers:

- A read takes its SIREAD lock before it reads the page, or in one
  atomic step with the read; a write checks the SIREAD locks after its
  change is in the page, or in one atomic step with it.
- A scan ends early with the pages it read only when what it was read
  for depends on no version on another page of the heap.
- Taking a snapshot is atomic with registering the transaction, and
  recording a commit in the commit log is atomic with recording it
  committed, so a transaction counts as committed before a snapshot
  exactly when the snapshot sees it.

Postconditions:

- SIREAD locks and rw-antidependencies of a committed transaction are
  kept until no running transaction is concurrent with it, then
  dropped; an aborted transaction's are dropped at once.
- A transaction chosen to abort fails its next read, write or commit
  with a serialization failure.
- A serialization failure names its cause (a row or key committed
  after the snapshot, a dangerous structure, or a cycle of waits) and
  the xids of the other transactions in the conflict, in order; a
  read-only transaction has no xid and is not named.

Rulings: engine/serializable-only, engine/ssi, engine/write-skew/by-isolation, engine/retag-fk/by-isolation, mvcc/next-key, mvcc/ctor-tagged, mvcc/retag-phantom/as-insert, mvcc/split-locks/promote-heaps, engine/retry/safe-snapshot

## 9. The watermark

Reclamation is bounded by one oldest-snapshot watermark, computed per
heap. Vacuum may remove a version only when it is dead to every
snapshot the heap's watermark admits.

A transaction whose constructor relations are known (a registered
query or transaction, whose plan names them) publishes its snapshot
only to the heaps it can read: the heaps its plan reads, plus every
heap read by the checks and delete actions of the relations it may
write. The set is recomputed when the schema changes. An interactive
transaction, whose reads are unknown, holds back every heap. A report
over `invoices` does not hold back vacuum of `identities`. The
watermark of a heap also includes the oldest snapshot replicas report
for it ([replication.md §4](replication.md#4-vacuum-feedback)).
Versions kept for the time-travel window are handled by §10.3.

The watermark `w(h)` of heap `h` is the least of the next id to be
assigned, the `xmin` of every live snapshot published to `h`, and every
id a replica last reported for `h`.

Invariant: `w(h)` is never past the `xmin` of a live snapshot published
to `h`, nor past a replica's report for `h`.

Invariant: a transaction's hold on its snapshot never outlives the
transaction: abort, and the drop of a transaction not ended (§4.5),
release it under the serializer's lock, and commit releases it once
the serializer's lock is dropped, before it waits for the log to be
durable. The snapshot is released then unless a reader built from the
hold still lives; it is released when the last such reader drops.
Nothing in the types stops a reader that records no SIREAD locks from
reading after its transaction ends. A reader recording SIREAD locks
panics, naming its serializer entry as not running, once the
serializer has dropped that entry: at once after an abort or a drop,
and after a commit once no running transaction needs it, before which
its reads still record locks.

Invariant: a read-write transaction's hold is released only after the
serializer has settled the read-only transactions its end resolves.
Their safe snapshot markers are logged then, or, when the end is a
drop that records nothing (§4.5), by the next end that logs; each
such reader keeps its own hold until it ends.

The `xmin` of a snapshot is the least id running when it is taken. An
id leaves the running transactions at its commit, at its abort whether
or not the commit log records the abort, and when its `Begun` guard
drops ([§4.1](#41-transaction-ids)), so an id whose transaction ended
on any path holds back no snapshot taken after.

`Transactions::take(scope)` returns a `Hold` of a new snapshot, which
publishes the snapshot to the heaps of `scope` until it and every
reader built from it drop, on every path. Nothing else releases a
snapshot.

A `Reader` of versions is built only from a `Hold`
(`Transactions::reader`) or from the `Pinned` marker of a read of the
past (`Transactions::reader_at`, §10.3), and keeps what it is built
from until it drops. `Reader::covers(heap)` holds when the reader's
snapshot is published to `heap`, or for every heap when the reader
reads at a pinned marker.

Precondition: a holder of a `Reader` reads versions of a heap only
when the reader covers it. It drops the reader holding no page latch
and not the lock of the transactions' state: the last reader of a
snapshot takes that lock to release it, and the lock is held while
pages are written. Holding the serializer's lock is allowed.

The executor's store refuses a heap its reader does not cover with an
`Internal` failure naming the heap, instead of reading it, and refuses
an index probe unless the reader covers the heap of every constructor
the probe routes to.

Postcondition: a version of `h` whose `xmax` names a transaction that
committed, with `xmax < w(h)`, is dead to every snapshot published to
`h`, live or taken later; a version whose `xmin` names a transaction
that aborted is dead to every snapshot.

`Transactions::fate(pager, writers, horizon)` is the one statement of
a version's fate under a horizon of its heap: `Remove` (removable
under the horizon's rule), `Clear` (its
deleter aborted), `AllVisible` (visible to every snapshot, live or
taken later, until it is next written) or `Keep`. A `Horizon` holds a
watermark, the window's cutoff and a rule (`Current`, `Moving`,
`Past`), and is built only by `Transactions::horizon_now(heap)`, the
heap's watermark now, and `Transactions::horizon_fixed(heap, cutoff,
rule)`, the least of the heap's watermark and the oldest running
transaction. `Transactions::judge(pager, horizon)` is the closure over
`Writers` that heap pruning takes; vacuum, history, on-access pruning
and the catalog take mvcc's verdict as a value and decide no fate from
a version's writers themselves. Whether a version is live in the latest
state of a database whose commit log is damaged is
`Transactions::latest_live`.

Rulings: mvcc/watermark, mvcc/long-reader/ctor-scoped

## 10. Reclamation

### 10.1 Vacuum

Vacuum runs in the background per sum. Its contract with the indexes
and with the commit log:

- It removes from every index of the sum every entry whose version is
  dead to every snapshot the heap's watermark admits, or whose
  inserter aborted, before it frees that version's slot.
- It frees dead slots, updates the free space map, and sets all-visible
  bits where every remaining version is visible to every snapshot.
- It clears `xmax` of versions whose deleter aborted, with their `next`
  and their moved and hot-updated flags.
- It removes from the heap's directory every page it leaves empty, and
  frees the page.
- It frees every out-of-line value of each heap's large-value store that
  no version of the heap points at any more (§12.5), and removes the
  store's empty pages. It reads only the store pages written or
  released since the sweep that last settled them.

A version is dead to every snapshot the watermark `w(h)` admits when
its inserter aborted, or its deleter committed below `w(h)`. A version
is visible to every snapshot, live or taken later, when its inserter
committed below `w(h)` and it has no deleter; it stays so until it is
next written, and every write to a heap page clears the page's
all-visible bit in the same pager update. Under the `Current` rule a
version the window keeps (§10.3) is kept though dead to every
snapshot; under `Moving` it is removed once vacuum has moved it to
history.

Postconditions of a vacuum of a sum begun when the oldest running
transaction was `x`, or when there was none and `x` was the next id:

- no index entry of the sum names a slot vacuum freed;
- no version of the sum names an aborted or unresolved transaction
  below `x`, in `xmin` or in `xmax`, so the commit log may be truncated
  below `x`, and below the oldest unresolved transaction, once every
  other sum has been vacuumed as well (§4.4);
- a live snapshot reads what it read before.

Writers, readers and on-access pruning of the sum run beside a vacuum.
Each heap is judged for the whole of one vacuum by the least of its
watermark and the oldest transaction running when the vacuum first
judges it: every transaction below that bound had resolved or is
unresolved, whose status stays in progress and which this process
counts aborted, so a version found dead stays dead from the scan that collects it to the
prune that frees it, whatever snapshots are taken meanwhile. That
bound is `Transactions::horizon_fixed`.

Precondition: no other vacuum runs of the sum.

Vacuum's progress, triggers and budget are exposed as described in
[../spec/catalog.md §11.5](../spec/catalog.md#115-vacuum).

### 10.2 Pruning

Between passes, any access holding a heap page exclusively prunes
versions on it that are dead to every snapshot: heap-only versions are
freed, and versions still named by index entries leave a dead slot for
vacuum's index pass. Pruning is logged. A writer finding a page
without room for a new version prunes it before looking further, by
`Transactions::judge` over the heap's `horizon_now`.

A chain on a page starts at its root, the slot index entries name: a
version that is not heap-only, or a redirect to a version. It runs
through the heap-only successor each hot-updated version names on the
page, and ends at a version whose `next` names no successor on it. A
heap-only chain whose leading versions are dead keeps its root
as a redirect to its first live version and frees the others. A
fixed-slot page holds no dead slot or redirect: it frees a chain only
once every version of it is dead and its entries are gone, and keeps a
chain with a live version whole. Pruning never sets an
all-visible bit; a page it changes loses its bit.

### 10.3 History heaps and reads of the past

With a time-travel window
([../spec/derived.md §6](../spec/derived.md#6-reading-the-past)), a
version deleted within the window and dead to every running snapshot
is moved by vacuum into a history heap of its constructor instead of
being freed, so current heaps and indexes do not hold history. Each
sum's history heaps have one key index whose entries are `(key, ctor,
tid)`.

The record of the window lives beside the commit log: the commit time
of every transaction committed within the window, and the safe
snapshot markers taken within it, each with the position its snapshot
stands at and the time of the latest commit it reads, or of the open
when it reads no commit since. Each commit and marker is kept with the life of its position
([storage.md §5.4](storage.md#54-lives)), and `Transactions::markers` lists only those on the
file's history. Commit times never decrease
along positions, across restarts too: a commit records the later of
the clock and the latest commit time the record holds. At most one
marker is kept per position, and none whose snapshot is too long for
one entry of the record.

When a commit leaves no running read-write transaction and retention
is enabled, transactions publish a marker for the resulting snapshot.
The write layer publishes each commit through transactions before
releasing commit serialization.
Retained commit positions and these markers are durable before the
commit is acknowledged. A snapshot taken after an open and before the
first commit since stands at the log's durable end at the open, past
every commit of an earlier open, retained or not. Commit times have
microsecond precision.

A version is kept by the window when its inserter committed, another
transaction deleted it, and the deleter committed at or after the
window's cutoff: the window's length before now, or the time of the
oldest marker a read of the past holds, whichever is earlier
(`Transactions::kept_by_window`). A version of a history heap is
removed, under the `Past` rule, once the window no longer keeps its
deleter.

A read `at commit p` reads at the latest marker at or before `p`
within the window, a function of `p` listed in `sys::safe_snapshots`
([../spec/catalog.md §1.5](../spec/catalog.md#15-commit-times-and-safe-snapshots));
`at instant t` reads at the latest marker whose time is at or before
`t`. A read holds its marker while it runs and takes no SIREAD locks:
`Transactions::pin` and `pin_time` return the marker `Pinned`, held
until it and every reader built from it drop.
It reads the current heap of each constructor it reads and then its
history heap, probing the history key index by key where the current
read would probe the key index, and judges each version by the
marker's snapshot. Versions the window no longer keeps are removed
from history heaps.

The catalog keeps a history heap for every constructor relation and a
history key index, keyed and constructed as the relation's key index,
for every relation, each history heap with its own large-value store,
and the record of the window; it names them in its root page and roots heap
and lists them in its inventory. A migration that rewrites a relation
gives it new history structures, so no history of the relation from
before the migration stays readable. The retention window's length is
the `RetentionWindow` file setting
([../spec/catalog.md §10.2](../spec/catalog.md#102-file-settings)):
history is kept from the open, or the change of the setting, at which
it is first not zero, and a change of its length applies to the
versions vacuum has not yet reclaimed.

A read of the past evaluates its body at a held marker, reading the
current heaps and then the history heaps of what it reads by scans,
and a key lookup falls back to the history key index; it reads no
other index. It is refused with `HistoryUnavailable { oldest }` when
no marker within the window is at or before its position, the position
is after the reader's snapshot, or a heap it reads was made by a
migration the marker does not see and its block is typed at a version
before that migration. Before that a position whose life the file does not list, or that lies
past that life's end, is refused as `PositionNotOnHistory`, or as `HistoryForgotten` when the
file has forgotten lives, whatever its numbers. `oldest` is then the oldest position a read may
name, or the reader's own when none is kept. It is refused with
`WrongVersion { version }`, naming the version at the marker, when a
heap it reads was made by a migration after the version at the marker
or after the version the block is typed at, and not after both. The
version at a marker is that of the latest migration whose transaction
its snapshot sees committed.

A version moved to a history heap is identified by its key and its
writers: its copy has another TID, and a reader of the past or vacuum
finds the copy, or the version it was copied from, by the key and
writers they hold.

Invariants:

- Every version of a history heap had a committed inserter and a
  committed deleter, and every history key index entry names a version
  of its heap.
- No two versions of one key that the window keeps have the same
  writers: a kept version's inserter and deleter differ, and a key has
  at most one live version at a time (§7).
- No pruning, vacuum or expiry frees a version a held marker sees, or
  a version kept by the window, without first copying it to its
  history heap.
- A version of a current heap is flagged kept in the same page update
  that inserts its copy into its history heap.
- Vacuum copies every version it moves, and gives each copy its history
  key index entry, before it deletes the version's entries from the
  current indexes.

Postconditions:

- A read at a marker returns each row the marker's snapshot saw when
  the marker was taken, once, however vacuum moves versions meanwhile.
- A read naming a position of the file's history after the reader's snapshot, or before the
  oldest marker within the window, is refused with the oldest position
  a read may name.
- A crash while vacuum moves versions leaves each version in its
  current heap, its history heap, or both; a later vacuum copies none
  twice and frees it from the current heap.
- A marker is durable before a read of the past reads at it: after a
  crash, a read at a position within the window reads the marker any
  read at it read before.

### 10.4 Removing a constructor

Removing a constructor applies only to a constructor with no live
row, but older snapshots, the time-travel window and index entries may
still name its versions. The remove keeps the heap as history; vacuum
removes its dead versions and their index entries in its batched pass,
moving the versions the window keeps to the constructor's history
heap. The heap is dropped and its pages freed once it holds no version
any snapshot or the time-travel retention window can see: once vacuum
leaves it no page, its remaining pages are freed in one pager update,
applied only once nothing names the heap.
Older snapshots and `at commit` reads keep seeing the constructor's
rows until then, the latter from its history heap after the drop.

Rulings: mvcc/background, mvcc/on-access, union-index/vacuum/batched, derived/time-travel/retention/history-heap, union-index/drop-ctor/after-vacuum

## 11. Index-only scans

Each heap has a visibility map with one all-visible bit per page, set
by vacuum and cleared by any write that changes the page. An index-only scan may
skip fetching a version when the all-visible bit of its page is set in
the visibility map of the heap of the entry's constructor in the
index's relation variable.

Invariants:

- A page's bit is set only while every version on it is visible to
  every snapshot published to its heap, live or taken later, and no
  slot on it is dead.
- A page's bit is set only while the all-visible flag of its page
  header is set ([storage.md §2.1](storage.md#21-page-header)), and
  the flag only while every version on the page is visible to every
  snapshot. Setting the bit sets both in one pager update; clearing
  it clears the bit in an update of its own before the one that
  clears the flag and changes the page.
- No bit is set for a page that is not a page of the heap.

The map is keyed by page id, so a lookup reads no heap page.

Rulings: mvcc/vm-per-heap, btree/ios/vm-per-heap

## 12. Notes for the implementation

Non-binding.

### 12.1 Page arrangement

The heap's schema picks the page arrangement. A constructor whose
fields all have fixed width (including value-level sums stored at
maximum payload, §12.3) has fixed-slot pages; any other constructor has
slotted pages.

Both arrangements start with the page's position in its heap's
directory (§1).

Fixed-slot page:

```text
page header (24 B)
u32 position
u16 width w                      24 + body width, padded to 8
u16 n                            the most slots of width w the page holds
u64 used_slots[ceil(n / 64)]     bit i set: slot i holds a version
u16 slot_flags[n]                the version flags of slot i (§3)
slot[0] slot[1] ... slot[n-1]    from the next multiple of 8, slot i at a fixed offset
```

A TID's slot number is the array index. Freeing a slot clears its bit,
its flags and its bytes; no compaction occurs in a fixed-slot page.

Slotted page:

```text
page header (24 B)
u32 position
u32 upper                        offset of the lowest tuple byte
u16 slot_count
6 B reserved
line pointer[0] ... line pointer[slot_count-1]   8 B each: u16 offset, u16 length, u8 state, u8 reserved, u16 flags
free space
tuples, packed from the end of the page, each at a multiple of 8
```

Offsets and lengths are 16 bits, which covers every page size up to
64 KiB; a tuple is at most a page minus 48 bytes, rounded down to 8.
Line pointer states are unused (0), normal (1), dead (2: pruned, still
named by index entries) and redirect (3: its offset names the slot of
the next live version of a heap-only chain on the page). Tuples move
during in-page compaction without changing their TID. The line
pointer's `flags` are the version flags of §3. Emptying a slot drops
the unused line pointers at the end of the page, so `slot_count` is
one past the last slot in use.

A page's free space for the directory is, in a fixed-slot page, its
free slots times `w`; in a slotted page, the bytes no line pointer or
tuple takes, less one line pointer.

Directory page (§1), of kind free space map and owned by the heap:

```text
page header (24 B)
u16 level
u16 count
u16 capacity                     the directory's fanout, the same on each of its pages
u16 reserved
u64 vm                           the visibility map's root in the directory's root, 0 elsewhere
u64 entry[count]                 page id in bits 0 to 47, free space category in bits 48 to 55
```

A level-0 entry naming page id 0 is a hole: its page was removed. A
hole has category 255, so a search for room finds it; filling it
allocates a page at its position and names it in the entry. A
large-value store's directory is built the same way, with no
visibility map.

Rulings: layout/slots/by-schema

### 12.2 Row body

The row type a heap returns is stated in §1.1; this is its byte layout.

Fields are placed by the engine, not in declaration order: fixed-width
fields are ordered by decreasing alignment to remove padding, ties in
declaration order, then,
when the row has variable-width fields, a table of `u16` end offsets
for them from the next even offset, then a bitmap with one bit per
variable-width field, set when it is out of line (§12.5), then the
variable-width bytes. End offsets count from the start of the body.
The catalog records each field id's offset, so a rename or a move of a
field changes no stored byte.

| Base type | Fixed part |
| --- | --- |
| `I8`, `I16`, `I32`, `I64` | little-endian, aligned to its width |
| `F32`, `F64` | the bits of the canonical value, aligned to its width |
| `Decimal s` | the coefficient as an `i128`, 16 B, aligned to 16 |
| `Instant`, `Time`, `DateTime`, `Duration` | `i64` microseconds |
| `Date` | `i32` days |
| `Period` | `i32` months, then `i32` days, aligned to 4 |
| `Text`, `Bytes`, `SortKey`, `ZonedDateTime` | variable width |

A record field whose fields all have fixed width is placed in the
fixed part by the same rule, padded to its alignment; any other record
field is variable width.

```adt
type Order = { paid: Bool, id: I64, qty: I16, total: Decimal 2 }
```

```text
body:  0 total (16)  16 id (8)  24 qty (2)  26 paid (1)     27 B, padded to 32
```

For a variable field `j`, the bytes are `[end[j-1], end[j])`, with
`end[-1]` the start of the variable area. A `Text`, `Bytes` or
`SortKey` field is its bytes. Any other variable-width field is its
value in the nested encoding: fields in declaration order, fixed-width
base types as in the fixed part, `Text`, `Bytes`, `SortKey` and the
zone of a `ZonedDateTime` (after its `i64` local time) prefixed by
their length as an unsigned LEB128 varint, and a sum as its tag (none
for one constructor), then its constructor's fields.

Rulings: layout/field-order/packed, layout/var-fields/offset-table

### 12.3 Value-level sums in rows

A field whose type is a sum is stored in the layout its shape allows:

| Shape | Layout |
| --- | --- |
| Every constructor fixed width and the largest payload within 64 bytes | tag, then a payload area the size of the largest constructor's payload, at the next multiple of the payloads' alignment; the whole padded to the larger of the tag width and that alignment |
| Otherwise | tag in the fixed part; the payload as a variable-width field |

A payload is its constructor's fields placed as a record's are.

The stored tag is the constructor id, the same number the wire
carries. Where the tag lies in the variable-width part of a row it is
an unsigned LEB128 varint. Where it lies in the fixed part (a fixed-slot
page, or the fixed part of any row) it is a little-endian unsigned
integer of 1, 2 or 4 bytes, the smallest that holds the largest
constructor id of the type when the heap is created; an id outgrowing
it changes the row type's layout (§12.4). Nullary constructors
store only the tag. A one-constructor sum (a record) stores no tag.

```adt
type Status = Draft | Sent { at: Instant } | Paid { at: Instant }
```

```text
status field, fixed: u16 tag | pad 6 | i64 at       16 B; Draft leaves 8 B unused
```

Adding a constructor whose payload is larger, or whose id outgrows
the tag width, copies every relation holding the type into new heaps
(§12.4).

Rulings: layout/vsum/by-shape, layout/vsum-tag/varint, layout/vsum/widen/rewrite, layout/tag-value/catalog-id

### 12.4 Row format changes

Every page of a heap holds rows of the heap's one row type, in the one
heap page format; a heap page whose format field holds another value
is refused as damage. A migration that changes a constructor's fields
or widens a value-level sum reads every row of the relation, applies
the operators' data maps, writes the rows into new heaps of every
constructor of the relation and builds its indexes again, all inside
the migration's transaction; the old heaps' roots rows go. The
migration holds the relation for its duration: nothing converts rows
beside writers.

Per-constructor row heaps are the only storage format; analytic speed
comes from execution.

Rulings: layout/heap-format/copy, project/nongoals/columnar-store

### 12.5 Large values

A value too large for a page goes out of line to the large-value store
of its heap; the row holds a fixed-size pointer to it. Each heap,
current or history, has a store of its own, made with it, and only its
versions point into it, so every page of a store belongs to one heap and
to the constructor relation of that heap. A retag (§6) writes each
out-of-line value of the new row to the store of the heap it moves to.
Vacuum of the sum frees, in each heap's store, the chunks no live or
retained version of that heap references.

While a version exceeds a quarter of a page, its largest inline
variable-width field goes out of line. A field of an update's new row
equal to a value the old version points at keeps that pointer,
whatever its size. A row still longer than the largest
version a page holds is refused.

The pointer is 16 bytes: `u64` length, `u64` TID of the first chunk.
The store's pages are slotted heap pages owned by the store's id,
taken from the heap id space, with a directory of their own built as a
heap's (§1). Each tuple is one chunk:

```text
0   u64  TID of the next chunk, 0 for the last
8   u64  the transaction that wrote the chunk
16  u32  count: in a head, the versions that point at the value
20  u32  role: 0 head, 1 tail
24       bytes
```

A value's first chunk is its head; every later chunk is a tail named
by exactly one chunk's `next`. Chunks are written last first, each in
its own pager update that also makes the chunk written before it a
tail, before the version that points at them; each is written as a
head of count 0 on a page its update marks touched. Before the update
that writes a version, updates of their own count it once more in the
head of every value it points at, so a value shared by an update or a
retag counts each version. Pruning a version counts it off afterwards,
in an update of its own; a head left at count 0 marks its page touched.

The directory's level-0 entries carry the touched mark in bit 56, and
an inner entry carries it when any entry of its child does (§1), so
the sweep descends only into touched subtrees. The sweep settles the
store's directory first, then frees each head of
count 0 on a touched page whose writer has resolved, one chunk per
update, making the next chunk a head of count 0 as it goes, and
unmarks a page left with no head of count 0. A crash anywhere leaves a
head of count 0 on a touched page, or a count too high: the latter
`verify` reports and the mend pass lowers
([verify.md](verify.md#3-the-mend-pass)).

Rulings: layout/large/toast, layout/large/retag/copy

### 12.6 Vacuum phases

Vacuum runs per sum in phases:

1. Scan each constructor heap of the sum, skipping all-visible pages,
   and collect the TIDs of versions dead to every snapshot the heap's
   watermark admits, and of versions whose inserter aborted.
2. Make one pass over each index of the sum, deleting every entry whose
   `(ctor, tid)` is in the collected set.
3. Free the dead slots, update the free space map, set all-visible bits
   where every remaining version is visible to every snapshot, and
   clear `xmax` of versions whose deleter aborted. Versions kept for
   the time-travel window move to history heaps here (§10.3).

The dead set is a radix tree keyed by heap id and page, each
leaf a bitmap of dead slots; a sum's heaps are disjoint subtrees. When
the set reaches its memory budget, phases 2 and 3 run and phase 1
resumes.

Phase 1 collects, per page, the slots index entries name whose chain
on the page holds no live version: dead slots, versions not heap-only
and redirects. Every page it reads is pruned in phase 3, whether or not
it holds dead slots. Phase 3 judges each version again against the
watermark, frees the collected slots and every dead heap-only version
no remaining version or redirect names, and sets the page's bit when
every version left is visible to every snapshot. A page left empty
leaves the directory, freed in the same update. After the last round a
fourth phase sweeps each heap's large-value store (§12.5).

Progress is a row per heap of a running vacuum (`vacuum::Progress`):
the phase, the fraction of the heap's pages scanned, and the dead
versions collected and not yet removed.

The visibility map is a radix tree of visibility map pages owned by the
heap, its root page fixed:

```text
visibility map page
  page header (24 B)
  u16 level
  6 B reserved
  level 0: one bit per page id, span = (page size - 32) * 8 ids from a multiple of span
  level l: u64 child[fanout], fanout = (page size - 32) / 8, 0 for none
```

A root at level `l` covers page ids below `span * fanout^l`; a page id
past it grows the root as the directory's does, moving the root's
contents to a new page that becomes its first child. A leaf and the
inner pages above it are added when a bit under them is first set. The
heap page header's flag bit 0 is the page's all-visible flag, so a
writer touches the map only when it finds the flag set.

Rulings: btree/dead-set/radix

### 12.7 Lock promotion

Under memory pressure tuple locks promote to page locks and then to a
heap lock, and range locks promote to an index lock; promotion keeps
the union of the constructor sets.

Pressure is counted per transaction: more tuple locks on one page than
a threshold become a page lock, more page locks on one heap a heap
lock, more range locks on one index an index lock whose constructor
set is the union of theirs. A lock already covered by a coarser one the
transaction holds is not taken. Beyond a budget on the locks of every
transaction together, the largest holder's locks promote one level:
all its tuple locks to page locks, else its page locks to heap locks,
else its range locks to index locks, until the total is within the
budget or nothing is left to promote. A write checks the tuple, page
and heap locks that cover the version it writes.

### 12.8 Index-only scans

An index-only scan reads `vm[heap][page(tid)]` for each entry and
fetches the version only when the bit is clear. A query that needs only
key fields and the constructor, such as a match whose arms read no
other field, is answered from the index. A heap whose constructor is
rarely written stays all-visible while other constructors of the sum
change.

### 12.9 Reads that record nothing

A read on a safe snapshot takes no SIREAD lock and records no
rw-antidependency: no read-write transaction can make a safe snapshot
unsafe. A past read (`at commit p`, §10.3) reads at a safe snapshot
marker, and a deferrable transaction or a read-only one whose snapshot
became safe (§8.3) reads at a safe snapshot, so none of them records
anything.

A change to a `count` or `sum` in a stored view
([../spec/derived.md §2.4](../spec/derived.md#24-concurrent-maintenance)) is an increment that
records no read.

### 12.10 Sequence generators

A `sequence` key's generator is a per-relation counter, and an insert
that does not supply a generated field gets the counter's next value.
An explicitly supplied value for a `sequence` key advances the
generator past it: after the change set commits, the generator's state
is at least one more than the largest value supplied. The advance is
not undone by a later abort.

Counters are reserved durably, as transaction ids are (§4.1). Each
counter's reservation is the first value past a block it may draw
from, held on a counter page whose page id the catalog records.
Before a counter draws a value at or past its reservation, the write
path logs the page change that extends the reservation and forces
the log. An advance past the reservation extends it the same way
before the statement's change set is checked. After a crash, every
counter resumes at its reservation.

Postconditions:

- A drawn value is never drawn again, across any number of crashes,
  whether the transaction that drew it committed, aborted or was
  running at a crash.
- After the change set commits, the counter stays past every value it
  supplied, after any crash.

The `load` values of rejected rows come from one more counter of the
same page, with the same guarantees.

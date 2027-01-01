# Storage

The pager, the redo log and recovery provide the file, its pages and
the log to the heaps and versions of [mvcc.md](mvcc.md), the indexes of
[indexes.md](indexes.md), replication and backup
([replication.md](replication.md)) and `verify`
([../spec/catalog.md §11.1](../spec/catalog.md#111-verification)).

## 1. The file

### 1.1 One page space

A database is one data file plus its redo log as segment files in a
sibling directory (§5.3). Every heap, index, free space map,
visibility map, commit log page and catalog page is a set of pages in
the data file.

Invariants:

- Page ids form one dense space over the whole file. The buffer pool
  and every TID use that space, so a page id names one page whatever
  heap or index holds it.
- Every page of the file, data and index alike, has the page size
  recorded in the file header. The page size is a power of two of at
  most 64 KiB and is fixed when the file is created.

Adding a constructor gives its heap an empty set of pages; removing one
frees its pages once its heap is dropped
([mvcc.md §10.4](mvcc.md#104-removing-a-constructor)).

Free pages are tracked by an allocation bitmap of one bit per page,
held in bitmap pages of the file. Freed pages are reused for later
allocations. Each bitmap page covers a group of `(page size - 24) * 8`
consecutive page ids; group `g` has its bitmap page at
`max(g * group size, 2)`, inside the group it covers, and its own bit
is set. Page 2 is therefore the first bitmap page.

A group starts in the batch that first allocates in it, which formats
its bitmap page. Groups start in order, so a file holding a page of
group `g` has started every group up to `g`.

Invariants:

- A started group's bitmap page is never blank. A bitmap page that reads
  blank in a started group is damage: it is refused, and no allocation or
  free reads it as free.
- A group is known started when the file header's bitmap group count
  covers it, or its bitmap page lies inside the file once recovery has
  written the pages the log holds.
- Every group the header counts has its starting batch forced to the
  log before the header copy is written, so a crash never leaves a count
  past a group that did not start.
- A header's checkpoint never lies past the batch that started a group
  the header does not count: each open's recovery counts the groups the
  file reaches into, once it has written what the log holds and before
  its checkpoint, and a running checkpoint that captures a lower count
  finds that group's bitmap page dirty.
- The stored count only rises.

### 1.2 File header

The file header is kept as two alternating copies, on pages 0 and 1.
Each copy carries a sequence number and a checksum over the copy (in an
encrypted file, the header stays in clear and keeps its checksum). An
update writes the copy not holding the highest valid sequence number,
with that number plus one, and forces it; opening reads both and uses
the copy that verifies and has the higher sequence number. A torn
header write therefore leaves the other copy intact. An open whose log
ends at a clean close and holds a checkpoint later than the one the copy it
uses names has lost the newest copy, which the close wrote whole: it keeps
the other as a `Checksum` finding of its page. A failing copy older than the
one used may be the tear of an open that crashed, and is not reported.
`verify` reads both copies. Data pages start at page 2.

The header holds a magic number, the file id, the lowest and
highest file formats present, the finalization state of a
format upgrade ([../spec/catalog.md §12.2](../spec/catalog.md#122-upgrades-and-downgrade)),
the location of the last checkpoint record (§6), the root of the
catalog, the encryption parameters when the file is encrypted (§4),
the page of the damage list (§6) with the stale log blocks recovery
found and the list does not hold yet (§7), the page size (§1.1),
whether page writes are atomic on the device (§5.2), the last life of the
file's log with the primary epoch it is written in (§5.4,
[replication.md §6](replication.md#6-epochs-and-fencing)), and an LSN the
log was forced to (§5.4).

The file format numbers the layout of the whole file and its log; the
format field of a page (§2.1) numbers only the layout of its kind's
contents. A build writes one file format
and opens only a file whose lowest and highest formats are both that
format: one with a newer format is refused as too new, naming it, and
any other as too old, naming the lower and saying that the build that wrote it
opens it. Creating a file records the build's format as both.

A header copy occupies the first 4096 bytes of its page; copy 1
starts at the page size, so a reader that finds copy 0 failing
verification finds copy 1 by trying each allowed page size and keeping
the copy whose page size field names its own offset. A read the device
fails of copy 0, of copy 1 at the page size copy 0 names when copy 0
verifies, or of any offset tried when copy 0 does not verify, fails the
open with an I/O failure naming that copy's page, 0 or 1, unreadable. The rest of each page holds the
copy's compaction note (§10.5), padded with zeros to a multiple of 4096
bytes, and is otherwise unused.

```text
offset  size  field
0       8     magic "adtbfile"
8       4     crc32c over the 4096 bytes with this field zeroed, seeded with the copy number (0 or 1)
12      4     layout version of the copy, 3
16      8     sequence number
24      16    file id
40      4     page size
44      4     log block size
48      8     log segment size
56      2     lowest file format present
58      2     highest file format present, the file's format
60      2     format upgrade finalization state: 0 when no upgrade is pending
62      2     flags: bit 0 page writes are atomic on the device
64      8     LSN of the last checkpoint record
72      8     page id of the catalog root, 0 before the catalog exists
80      8     page id of the quarantine marks (§8), 0 before the page exists
88      8     epoch of the file's last life
96      4     encryption scheme, 0 for a plaintext file
100           encryption parameters, to 1024; zero in a plaintext file
1024    8     page id of the damage list (§6), 0 before the page exists
1032    8     stale log blocks past the end of the log (§7) not yet in the damage list, m; at most 62; the top bit set when recovery found more
1040    16m   (u64 LSN of the block, u64 kind 1)
2032    4     length of the compaction note (§10.5) past byte 4096, 0 when the header names none
2036    4     crc32c over the note, seeded with the copy number; 0 with no note
2040    16    zero: a build of format 11 reads a count at 2048, and so finds the format and refuses the file as newer
2056    8     number of the file's last life (§5.4)
2064    8     number of the life before it that logged a batch, 0 for none
2072    8     LSN where that one ended
2080    8     LSN where the last life starts
2088    8     an LSN the log was forced to
2096    8     page id of the newest page of the list of lives, 0 before the page exists
2104    8     the greatest end of a backup taken of the file or that made it, 0 for none
4088    8     allocation bitmap groups started (§1.1) as of the last checkpoint
```

A seed here, and for page checksums, is fed to the CRC-32C first as
eight little-endian bytes.

The integer fields of the header, and of a log block's header (§5.3), are little-endian.

Rulings: layout/files/single-file, buffer/cache/vm-reserve/global-pid, layout/alloc/bitmap, layout/header/version

## 2. Pages

### 2.1 Page header

Every page starts with a header. A plaintext page has:

```text
offset  size  field
0       8     lsn       LSN of the last log record applied to the page
8       4     checksum  CRC-32C over the page with this field zeroed, seeded with the page id
12      2     format    format version of the page's contents
14      2     kind      page kind, below
16      4     owner     heap id of a heap page, index id of an index page, 0 otherwise
20      2     flags     defined by the kind: all-visible (heap), half-dead and incomplete split (index), ...
22      2     reserved, zero
24            kind-specific contents
```

| Kind | Value |
| --- | --- |
| heap fixed-slot | 1 |
| heap slotted | 2 |
| index leaf | 3 |
| index inner | 4 |
| hash bucket | 5 |
| free space map | 6 |
| visibility map | 7 |
| allocation bitmap | 8 |
| commit log | 9 |
| catalog | 10 |
| quarantine marks | 11 |

A page whose bytes are all zero was never written: it reads as zeros
with LSN 0, and verifies.

An encrypted page replaces the checksum by an authentication tag and
adds a nonce and a data key version (§4.1).

The kind-specific contents start at offset 24 in every plaintext page.
A heap or index layout may rely on that offset and on the page LSN,
the checksum and the format version being where the table puts them.

The pager owns bytes 0 to 11, the LSN and the checksum; the layout
that owns the page kind owns bytes 12 to the end, including format,
kind, owner and flags.

### 2.2 Format versions

Rows and pages are little-endian. Index keys use their own
order-preserving encoding
([indexes.md §3](indexes.md#3-key-encoding)), independent of byte order.

Each page states its own format version, the version of the layout
that owns its kind. A heap page's format names the heap page layout,
not a row type: every page of a heap holds rows of the heap's one row
type, and a migration that changes a constructor's fields copies the
relation into new heaps
([mvcc.md §12.4](mvcc.md#124-row-format-changes)).

Postconditions for a layout that owns a page kind:

- The heap, B-tree, commit log and sequence layouts each have one
  format, and refuse a page whose format field holds any other as
  damage.
- A layout that gains a newer format decodes pages of its older
  formats, and rewrites such a page in the newest format only when it
  is next written. The heap page layout gains none for a row type
  change: a heap page of any format but the heap's one is refused.
- The file header records the range of formats present, so a decoder
  can be retired once no page of its format remains.

Rulings: layout/checksum/in-page-32, layout/endian/little, layout/format-version/read-old, layout/heap-format/copy

### 2.3 Page access

Heaps, indexes and every other page layout reach pages only through
the pager, `adtb_store::storage::Pager`. Every operation takes the pager by
`&self`, and any number of threads share it; the latches behind this
section's calls are §2.4.

TODO: an unlogged change of a clean frame, for kill bits (§5.2), is undecided.

```text
pager.read(pid) -> Result<PageShared, PageError>     // a shared latch, read as &[u8]
pager.read_decoded(pid, |page| -> Result<T, Shape>) -> Result<T, PageError>
pager.update(&[pid, ...], |pages: &mut [&mut [u8]]| ...) -> Result<Lsn, PageError>
pager.change(&[(pid, vec![Edit { offset, bytes }]), ...]) -> Result<Lsn, PageError>
pager.allocate(format, kind, owner) -> Result<Pid, PageError>
pager.reserve() -> Reservation
reservation.page(format, kind, owner) -> Result<Pid, PageError>
reservation.image(pid) -> Vec<u8>                  // the page as allocation formats it
reservation.latch(pid) -> PageExclusive            // the reserved page, never read from the file
reservation.free(pid)                              // freed by the same update
pager.update_with(reservation, &[pid, ...], |pages: &mut [&mut [u8]]| ...) -> Result<Lsn, PageError>
pager.update_all_with(reservation, &mut [&mut Exclusive], |pages| ...) -> Result<Lsn, PageError>
pager.free(pid) -> Result<Lsn, PageError>
pager.allocated() -> Result<Vec<Pid>, PageError>
pager.commit(xid, &[pid, ...], |pages: &mut [&mut [u8]]| ...) -> Result<Lsn, PageError>
pager.abort(xid, &[pid, ...], |pages: &mut [&mut [u8]]| ...) -> Result<Lsn, PageError>
pager.reserve_xids(next) -> Lsn
pager.flush_log()
pager.durable() -> Lsn
pager.wait_durable(lsn) -> Position                // group commit; the record's commit position
pager.log_safe_snapshot(position, &snapshot) -> Lsn
pager.catalog_root() -> Pid
pager.set_catalog_root(pid)
pager.wall() -> SystemTime
pager.close()
Pager::open_reading(rt, options) -> Result<(Pager, Opening), OpenError>
PageError { pid, damage: Checksum | Unreadable | Stale { expected, found } | Shape(Shape) }
Shape: Blank | Kind | Owner | Frame | Format
```

A page is latched, resident and unchanged by anyone else for the
duration of the call that names it. `read` returns the whole page,
header included, under a shared latch released when the guard drops.

Preconditions:

- `update`, `change`, `commit` and `abort` name each page once, and
  never pages 0 or 1.
- The pages latched at once, by every thread together, are fewer than
  the pool's frames. An update that allocates also latches one bitmap
  page per allocation bitmap group it allocates from.
- A thread latches at most five pages at once (`LATCHES_PER_THREAD`:
  a B-link operation's four and the bitmap page), and at most the
  pool's frames divided by five threads latch at once. The options
  state the threads; opening a pool too small for them panics. In
  debug builds and under the simulator, taking a sixth latch panics,
  naming the count; a latch the pager takes for a page it reads in or
  allocates counts.
- A thread asks for no latch on a page it holds a guard on, through any
  call: a call that would latch that page again waits forever. In
  debug builds and under the simulator the call panics instead, naming
  the page. An optimistic read beside a shared latch of the same
  thread is allowed.
- They write no byte below offset 12 and none past the page's end.
- `close` is called once every other call on the pager has returned,
  and no call follows it.
- `free` and `reservation.free` name an allocated page that nothing
  refers to once the update is applied.

Postconditions:

- `read`, `update` and `change` hand out no page that fails
  verification (§3); they fail with `PageError` instead, and the page
  is refused from then on. The caller quarantines the heap or index it
  maps the page to (§8). A page the device fails to read is not
  refused: the call fails with `Unreadable`, and the next read of the
  page reads it from the file again.
- `read_decoded` returns what its judge decodes of the page, and
  refuses the page with the shape the judge gives when the judge fails
  under the page's exclusive latch too; a page that changed before that
  latch is read again. Its caller holds no latch on the page and
  neither the log lock nor the meta lock, and the judge takes no latch.
- `update` and `change` change every page they name or, failing, none.
  `update` gives its closure a copy of every page and logs the bytes
  the closure changed; `change` applies the edits as given. Each page
  changed gets one log record and its LSN; the call returns the last.
  They take their latches in page id order.
- `commit` and `abort` change their pages as `update` does and log the
  commit or abort record of `xid` after the page records; they return
  the record's LSN. A `commit` with stamps (§5.1) first latches the
  stamped heap pages in page id order, then the pages it changes beside
  them, commit log pages among them, in page id order. A heap's writer
  holds its page's latch while it reads statuses from commit log pages,
  so no thread holds a commit log page's latch while it waits for a
  heap page's.
- The records of one call are contiguous in the log and in one batch
  (§5.3), so after a crash all of them are replayed or none.
- A change is durable once `durable()` is past the LSN it returned,
  which `flush_log` ensures for everything logged before it.
- `reservation.page` holds a free page that no other reservation or
  allocation gets, and marks nothing; it fails when an allocation
  bitmap page it reads is damaged. It never reads the free page, and
  takes one refused while free unless the device failed its last read
  of it.
  The reservations of a damage list move and of a page LSN map fold
  skip each group whose bitmap page the device cannot read, starting
  a new group when no other has a free page, so neither a fold nor a
  recycle waits on that page.
  `reservation.latch` of a page not resident gives it as
  `reservation.image` does, whatever the file holds, and the caller of
  `update_all_with` latches each reserved page that way. Dropping a
  reservation unused gives its pages back, with nothing logged; a page
  latched through `reservation.latch` goes back once that latch ends
  too. A caller may hold its own latches while it reserves, latches a
  reserved page or allocates, among them the latch of a free page it
  found by a stale read; the allocator latches allocation bitmap pages
  after them.
- `update_with` and `update_all_with` take a reservation whose every
  page is among the pages they change. In the batch that holds the
  change, each reserved page is marked in the allocation bitmap and
  formatted with its format, kind and owner, flags zero and contents
  zero, before the closure sees it. Its record is a full-page image
  that continues no chain (§7), so nothing logged of the page before
  judges it. Each page the reservation frees is cleared in the
  allocation bitmap in the same batch, with a freed record; its
  contents stay until it is allocated again. A crash keeps the
  allocation or the freeing and the change that links or unlinks it, or neither.
- `allocate` is a reservation of one page allocated by an update that
  changes nothing else, and `free` one freed the same way. An
  allocation is not undone when the transaction that made it aborts.
- `allocated` returns, in order, every page the allocation bitmap marks
  allocated, leaving out the pager's own: pages 0 and 1, the bitmap
  pages, the quarantine marks' page (§8), the damage list's pages, those of
  the list of lives (§5.4) and the
  page LSN map's pages, one a checkpoint or a recycle of the log allocates
  meanwhile included. It fails when an allocation bitmap page or a map
  page is damaged.
- A failed write or force, including one that grows the file, crashes
  the process ([README.md §4](README.md#4-errors)); no call returns it.
- `wait_durable(lsn)` returns once the record at `lsn` is durable, with
  its commit position: the primary epoch, `lsn` and the life of the log. A commit is
  acknowledged at durability level local only after it returns.
  Records appended by other threads while a batch is forced are forced
  together in the next batch, by one of the waiters.
- A record appended after `wait_durable` returned for another has a
  later position, so a commit acknowledged before a transaction began
  has an earlier position than that transaction's commit.
- `log_safe_snapshot` logs a safe snapshot marker: the snapshot as the
  transactions layer encodes it, and the commit position up to which
  it covers commits. Markers are durable like any record; recovery
  ignores them and `verify` lists them.
- `catalog_root` returns the page the file header names as the
  catalog's root (§1.2), `Pid::NONE` before one is set.
  `set_catalog_root(pid)` forces the log, then writes and forces a
  header copy naming `pid`; a crash keeps the old root or the new
  one, and the new one only with every record logged before the call.
- `wall` returns the wall-clock time of the runtime the pager was
  created or opened with, the clock commit records carry.
- `close` makes every record logged before it durable, writes every
  changed page and forces the data file, takes a checkpoint, logs and
  forces a closed record, then closes the data file and every log
  segment the pager opened. An open after it replays no page record.
  `close_owing(true)` closes the same way but logs no closed record.
- `open_reading` opens a database to read it alone: every file it opens
  is open for reads, and nothing of the file, its log or their
  directories changes, now or at `close`. A mark or a damage record it
  makes holds in memory alone. It fails with `Unrecovered`, having
  written nothing, when `open` would settle a compaction, replay a page
  record, clear the log's tail, record a stale block of the log or
  allocate the quarantine marks' page. A log ending at a checkpoint that
  owes no page needs none of these, closed record or not. Enforcer: the
  one function that submits a pager's I/O panics on an op that could
  change a file.
- An open's `unclean` is true exactly when its recovery found the log
  ending at a record other than a closed record.
- A `create` or `open` that fails leaves no file of the database open.
- When every frame stays latched past the options' stall bound, the
  page-in waiting for a frame panics, reporting a stalled pool.
- Write-ahead, full-page images and checkpoints (§5.2, §6) are the
  pager's: a layout never writes a page to the file, forces anything
  but the log, or logs a page record itself.

```text
let pid = pager.allocate(1, PageKind::HeapSlotted, heap_id)?;
pager.update(&[pid], |p| slotted::insert(p[0], &row))?;
let commit = pager.commit(xid, &[status_page], |p| set_status(p[0], i, Status::Committed))?;
let position = pager.wait_durable(commit);   // now acknowledge the commit, at `position`
```

### 2.4 Latches

A consumer that holds a page across several steps reaches it through
one of three guards, each over the page state word of
[sys.md §3](sys.md#3-page-state-word):

```text
pager.read(pid)       -> Result<Shared, PageError>      // count 1..252
pager.exclusive(pid)  -> Result<Exclusive, PageError>   // 253
pager.optimistic(pid) -> Result<Optimistic, PageError>  // version, no latch
optimistic.read(|page: &[u8]| ...) -> T             // a copy taken through atomic loads
optimistic.validate() -> bool
exclusive.update(|page: &mut [u8]| ...) -> Lsn      // diffed and logged as in §2.3
exclusive.change(edits) -> Lsn
pager.update_all(&mut [&mut Exclusive], |pages| ...) -> Lsn // several pages in one batch
```

Invariants:

- A page under a shared or exclusive latch is resident and is not
  evicted or written by the pager until the latch is released.
- A resident page's bytes change only by a logged change under its
  exclusive latch, or by one of the writers in `storage/pager.rs`: a
  page-in, recovery's replay of an image or a change, a reservation's
  blank frame, an overwrite of a damaged page that the next logged
  change starts a chain from, and a settle's restore of the file's
  copy. No code outside `storage/pager.rs` holds a latch that can
  write.
- Releasing an exclusive latch after a change increments the version;
  so does eviction.
- The record of a change is appended while its page's exclusive latch
  is held, so the LSN order of one page's records is the order of its
  changes.
- The pager holds a page exclusive while it reads it in or writes it
  out ([sys.md §3](sys.md#3-page-state-word)), and takes no latch on a
  consumer's behalf except by try-lock: eviction skips a latched page.

Preconditions:

- A consumer that holds latches on several pages acquires them in an
  order it defines for its structure, so no cycle of waits forms; a
  B-link tree takes them top-down and left to right. The pager adds no
  order of its own.
- A waiting latch spins only through `yield_now` or `park`
  ([runtime.md §1](runtime.md#1-time-threads-and-randomness)).
- What an optimistic read copied is not trusted until `validate`
  returns true: every length or offset it reads is bounds-checked
  before use ([sys.md §2](sys.md#2-unsafe-invariants)), and a failed
  validation restarts the read.

Postconditions:

- An optimistic read that validates saw the page as one exclusive
  holder left it, with no change between the version read and the
  validation.
- The postconditions of §2.3 hold for each guard's calls: verification
  before a page is handed out, all-or-nothing multi-page changes in one
  batch, durability once `durable()` passes the returned LSN.

```text
// optimistic lock coupling, one level of a B-link descent
loop {
  let node = pager.optimistic(pid)?;
  let child = node.read(|p| blink::child_for(p, &key));
  if !node.validate() { continue; }
  pid = child?;
  break;
}
```

Rulings: buffer/cache/vmcache, btree/latch/racy/atomic-reads, btree/structure/blink

## 3. Corruption detection

Every page read from the file is verified before the pager hands it
out. A page that fails verification is reported to the caller as an
operating error and never handed out as data.

| Fault | Detected by |
| --- | --- |
| Bit rot, latent sector error | Checksum (or tag) mismatch on read |
| Misdirected write | The page id seeds the checksum; a page read from the wrong place fails it |
| Torn write | Checksum mismatch; repaired from a full-page image in the log (§5.2) |
| Truncated file | After recovery, a bit of the allocation bitmap set past the end of the file refuses that page, and a bitmap page of a started group past the end of the file (§1.1) reads blank and is refused as below; at open, each bitmap page past the end of the file with an expected LSN is refused, whatever its group; a page a directory entry, index entry, version chain or out-of-line pointer names that reads all zero is refused on every read and write that reaches it through that name |
| Log segment of another length | A segment file is given the segment size of the file header, and forced with its name, before a batch is written to it. One that is shorter and does not begin with a blank block, and one that is gone or shorter where the batch past the end of the log reaches, while a block of that batch lies in the segment holding the end or that segment is the one gone, has lost what it held (recovery zeroes and forces that segment before it removes the later ones of a discarded batch): recovery refuses the open naming the LSN of the file's end, when the segment is in the range it reads, and `verify` reports the same finding of every retained segment, as it does of a file longer than a segment, whose further bytes nothing reads. A shorter one that is blank is what a crash between its making and its force leaves, and recovery gives it its length. The archive refuses to copy a segment of another length |
| Lost or zeroed bitmap | A blank bitmap page of a started group (§1.1) is refused on every allocation, free and read of the bitmap, before anything is written, and marks the database (§8) |
| Lost write | Page LSN older than the retained log says it must be, in recovery (§7); after recovery, an LSN below the page's expected LSN, the one LSN every check of a copy read from the file compares against: its last record in the retained log, or else its entry in the page LSN map (§6), or the LSN of the last record logged for it since the open. A record the open read before a gap in the retained log still gives its page a least expected LSN. A read refuses such a copy as stale, a backup copies it as damaged, and `verify` and scrub ([../spec/catalog.md §11.1](../spec/catalog.md#111-verification)) report and refuse it; while the database is held quarantined because the open could not prove the retained log (§10.3), only `verify`, scrub and, once it has armed the gate (§8), a `dump` check it. A blank page with an expected LSN is stale with LSN 0. A copy below its expected LSN of a page the allocation bitmap calls free is not refused at read-in: the expected LSN is of the incarnation a free ended (§5.1), whose lost write `verify` reports as a chain break (§7). A page whose bitmap page is refused counts as allocated. The commit log alone reads a stale status page, settles it and writes it back ([mvcc.md §4.2](mvcc.md#42-the-commit-log)) |
| Page out of shape | A page whose checksum and LSN pass but whose bytes are not what the page naming it, or the role it is read for, requires: blank, of another kind, of another owner, with a header or entries outside their bounds (frame), or of an unknown format. A shape fault is refused, and recorded as `Shape`, only by a caller holding the page's exclusive latch that finds it still out of shape there; a page that changed before that latch is recorded as nothing and read again, or, when the caller abandoned its write to take that latch in order, the write fails as changed. The page refused is the one whose bytes are proved wrong under that latch, never an innocent page another one names: a page a directory entry, a directory page or an out-of-line pointer names is refused only when its header claims the role that name gives it (a heap or large-value page of that owner, a directory page of that space at the level below); otherwise the page holding the entry or pointer is. A large-value page is so judged only in an open that checks every page it reads in against its expected LSN; in an open that does not, a copy claiming another role may be a stale copy of the named page, which is refused. Where both pages claim their roles and still disagree, as a directory page a second entry names or a large-value page lacking the chunk a pointer names, the page holding the second entry or the pointer is refused, and both belong to one heap, so the mark is that heap's and names neither page as the sole culprit; `verify` also reports the large-value page as `Structure`, naming the page holding the pointer or the chunk naming it. Its `verify` finding is `Checksum`, or `Structure` for a page of an unknown format |
| Lost or misdirected log write | A batch found only at another position of its segment, forced or not, since the file cannot tell which, stops recovery at a gap at the end of the log, which refuses the open naming that LSN (§7); a page read from the file at or past the end of the log recovery kept, or past the log's next LSN once the open has written the page, refused as stale on every read, write, replay and backup that reads it, and in `verify` and scrub; a page LSN, on the page or as a record's previous LSN, that no retained record wrote: past the page's last record in a log with no gap, or at or past the end of the log recovery kept in a gapless log retained from at or before that end; in `verify` and scrub, as an `Unlogged` log finding (§7), judged from the file's copy on every check, whether or not an earlier check refused the page. A read serves a page past its last record below the end of the log; `verify` and scrub refuse it; a trailing forced batch the device loses whole or in part, with no later force and no page carrying its LSN, since its blocks left read as a batch the crash tore, one misdirected into another file, and one misdirected onto bytes a later torn write overwrites leave no evidence in the file and are not detected past the LSN the header says the log was forced to (§5.4); below it the open is refused |

A page that fails verification on read quarantines the heap or index
holding it (§8).

Outside what the engine detects: a device that drops a forced write of
the last batch of the log before a crash, or damages a block of that
batch, leaves the log ending at the batch before. When the header says the log was
forced past there (§5.4), as it does once a page the batch changed is in the
file or the batch began a segment, the open is refused. Otherwise its commits
were acknowledged and are lost without a report, since recovery cannot tell
the batch from one that was never forced (§7). Earlier in the log the same damage is a gap and stops
recovery.

Rulings: buffer/faults/corrupt-detect, buffer/faults/stale-page/lsn-check

## 4. Encryption sealing

### 4.1 Pages

When a database is encrypted, the pager encrypts every page as it is
written and decrypts it as it is read. Every consumer of the pager sees
plaintext pages only; ciphertext exists only in the file. The cipher is
XChaCha20-Poly1305:

```text
encrypted page
  0     u64  lsn                 in clear
  8     u48  page number         in clear
  14    u16  format              in clear
  16    u16  kind                in clear
  18    u16  reserved
  20    u32  data key version    in clear
  24    ...  ciphertext of the rest of the page
  end-40     24-byte nonce
  end-16     16-byte Poly1305 tag
```

- Each write draws a fresh random 192-bit nonce and stores it in the
  page. The nonce does not depend on the LSN: a page whose frame is
  already dirty may be written again with kill bits
  ([indexes.md §8](indexes.md#8-notes-for-the-implementation)) set
  since its last write and no new LSN. Kill bits set on a clean frame
  log a full-page image first (§5.2).
- The associated data binds the file id (from the file header), the
  page number, the LSN and the data key version, with the other clear
  fields. A page moved to another address or another file, or with its
  LSN altered, fails the tag.
- A page replaced by an older valid ciphertext of itself carries an
  older LSN under a valid tag. Recovery detects it by the LSN check
  against the log (§7); outside recovery, detecting such a rollback
  is out of scope.
- The tag replaces the CRC-32C checksum. A tag that fails is a
  corrupt or forged page and is handled as any corruption (§3).

Data keys are wrapped by a key-encryption key and named by version;
rotating the data key makes new writes use the new version, and older
pages move to it as they are rewritten. Key sources, rotation and the
treatment of backups are in
[../spec/security.md §9](../spec/security.md#9-encryption-at-rest).

### 4.2 Log blocks

In an encrypted database each log block is sealed as a page is:

```text
encrypted log block
  0     u64  lsn                     in clear
  8     u64  batch sequence number   in clear
  16    u32  number of blocks        in clear
  20    u32  block index             in clear
  24    u64  number of the life      in clear
  32    u32  data key version        in clear
  36    ...  ciphertext of bytes used and records
  end-40     24-byte nonce
  end-16     16-byte Poly1305 tag
```

XChaCha20-Poly1305 with a fresh random 192-bit nonce per block write;
the associated data is the file id and every clear field; the tag
replaces the CRC-32C.

Rulings: security/encrypt/page, security/nonce/random, security/integrity/aead

## 5. The log

### 5.1 Records

The log is redo-only. Old row versions stay in their heaps
([mvcc.md](mvcc.md)), so an aborted transaction's versions are invisible
by the commit log and need no undo; vacuum removes them later. A record
describes a change to one page, or a transaction or system event:

| Record | Contents |
| --- | --- |
| page change | page id, the page's LSN before the change, the change |
| full-page image | page id, the page's LSN before the change, the offset and length of the longest run of zero bytes of the page after it, and that page's other bytes |
| commit | xid, wall-clock time of commit; the record's position is the commit position |
| abort | xid |
| xid allocation | the next xid reserved ([mvcc.md §4](mvcc.md#4-transaction-ids-the-commit-log-and-snapshots)) |
| schema operator | an operator of a migration, and the schema version the migration produces ([schema-change.md §3](schema-change.md#3-log-records)) |
| stage transition | an online schema state change ([schema-change.md §2](schema-change.md#2-staged-states)) |
| safe snapshot marker | a snapshot no read-write transaction can make unsafe, as the transactions layer encodes it, and the commit position it covers ([replication.md §2](replication.md#2-safe-snapshot-markers)) |
| logical change | inserted and deleted rows of one constructor relation that has a registered consumer ([replication.md §7](replication.md#7-logical-change-records)) |
| checkpoint | redo LSN and dirty page table (§6) |
| damage | page id and its damage, other than a page the device cannot read (§8) |
| freed | page id of a page a batch frees |
| opened | the number of a life, that of the one before it, where that one ended, and the epoch (§5.4); the first record of a life |
| closed | nothing: the process closed the file owing it no mend pass ([verify.md §3](verify.md#3-the-mend-pass)) |

A damage or freed record is no page record: it changes no page,
continues no page's chain of records and gives no page an expected LSN.

The records of a page from one allocation to its next free are one
incarnation. A full-page image whose previous LSN is unknown starts
one: every allocation logs it, and so does a change of a page
overwritten while damaged (§8). A freed record ends one.

A retag, a split or any multi-page change is several page records in
one transaction. A caller may rely on it being atomic: its versions
become visible only through its commit record.

A commit may stamp fields of versions its transaction inserted with the
commit position: 24 bytes, the epoch, the LSN and the life of its commit
record, each a little-endian `i64`. Each stamp is a page change record logged
in the batch of the commit record, after any full-page image the page
owes (§5.2), and the commit record follows the last stamp with no other
record between. Redo replays a stamp as any page change, so after
recovery a stamped field holds the position of the commit record that
made its version visible, and a stamp of a commit whose batch was not
forced is lost with that commit. The write layer stamps the `position`
field of the `Commit` row of `catalog::audit`
([audit.md](audit.md)).

### 5.2 Full-page images

Invariant: the change that dirties a clean frame, the change that sets
the frame's `rec_lsn` (§6), logs a full image of the page instead of a
page change record. Every write of a page to the file therefore
writes a state whose last full image lies at or after the page's
`rec_lsn`, and so at or after the redo LSN of any checkpoint taken
while the page was dirty. Recovery restores a torn page from that
image.

An image leaves out the page's first longest run of zero bytes and
records the run's offset and length; a page with no zero byte records a
run of length 0. A batch holding an image whose run starts past the
bytes it holds, or whose bytes and run do not add up to the file's page
size, does not decode, and recovery refuses the log. So does a batch
holding a page record that names page 0 or 1, or a page change with an
edit that starts before byte 12 or ends past the page size.

A consumer that dirties a page by a change it does not log as a
record (kill bits, [indexes.md §8](indexes.md#8-notes-for-the-implementation))
relies on this rule: on a clean frame the change logs a full-page
image first.

When the device and file system guarantee atomic writes of a whole
page, no full-page images are logged outside a backup: a page write
either lands whole or not at all, so no page can be torn. The engine
detects the guarantee when it opens the file (for example from the
atomic write unit `statx` reports for direct I/O) and records it in the
file header; a file opened where the guarantee does not hold logs
images again from its next change of each clean frame.

### 5.3 Blocks and segments

The log is a sequence of preallocated segment files in the database's
log directory, `storage::Options::log_dir()` of the options the pager
opens with, named by the LSN of their first byte. The data file and
that directory are every file a database has. The log is written
with direct I/O in whole blocks of the device's logical block size.
Each group commit (§10) is one batch of whole blocks, padded after its
last record.

A create of a file builds it inside a reserved directory beside it, the
file's name with `.creating`. The create makes the directory, then writes
and forces a marker in it holding a fresh create id, which is also the
new file's id; the file and its log directory are named by the id and
made only after the marker is forced. Once the new database is open, the
create forces the log, renames the log directory into the parent under
its own name, forces both directories, renames the file to its own name,
which is the commit point, forces both again, and removes the marker and
the directory. A later create removes what the reserved directory holds
only when its marker is whole and every other entry is the file or the
log directory its id names, the log holding only segments, and on the
host only while it holds the lock on that file, taken without waiting;
it removes the marker last. When the log directory at its own name
begins with a block carrying the marker's id, the later create renames
the file into place instead. A reserved directory that is empty, or
holds only a marker with nothing written, is reused. Anything else
refuses the create and is left as it was, and a create never removes the
log directory at the file's own name.
An open without create of an empty file refuses when a log directory is
at its own name whose first block carries no id a whole marker names. A crash after the commit point
can leave the reserved directory holding only its marker. An open that finds the file whole
removes the marker and the directory when the marker is whole, names the file's id and is the
directory's only entry, on the host only when no symbolic link is at or in the directory, and
leaves anything else; a failure to remove them does not fail the open.

Invariants:

- A block that has been acknowledged is never written again.
- Batches are numbered by a sequence that increases by one per batch.
- The blocks of a batch are written and forced together, and the next
  batch is written only after that force has completed.
- A commit is acknowledged only after its whole batch is forced.

```text
log block
  0   u64  lsn of the block's first byte
  8   u64  batch sequence number
  16  u32  number of blocks in the batch
  20  u32  index of this block within the batch, from 0
  24  u64  number of the life that wrote it (§5.4)
  32  u32  crc32c over the whole block with this field zeroed
  36  u16  bytes used
  38  u16  reserved
  40  16   file id of the file this log belongs to
  56       records; a record may continue into the next block
```

Invariant: recovery replays a log only into the file it belongs to. A
restored file and its log keep the id of the file backed up. Open
answers damage when a valid block recovery reads holds another id. Creating a file claims its log
directory after creating the file and refuses a directory holding
anything else.

A record never continues past the last block of its batch. A segment's
name is the LSN of its first byte as sixteen lowercase hexadecimal
digits; its size, recorded in the file header, is a multiple of the
block size, so a block never spans two segments.

Log segments are preallocated and zero-filled before use, so a write
inside a segment changes no file size, and the force at commit is
`fdatasync`. Creating or recycling a segment file is followed by an
`fsync` of the directory.

Rulings: engine/redo-mvcc, layout/torn/fpw, buffer/io-path/log-align/slot-pad, buffer/force/fdatasync

### 5.4 Lives

A life is the log one open appends. Each open that writes draws a random
number below 2^63 for its life, and every block of the life carries it. The
first record of a life, `opened`, names the life before it that logged a
batch and where that one ended: the end of the log the open found or, after a
restore whose cut dropped records of a batch, the LSN after that of the last
record kept.

Invariants:

- A life has one writer, so a number and an LSN name one byte of log.
- Both header copies name a life before a block of it is written, and before
  a page the open replayed is. No commit is acknowledged before a header
  names a checkpoint of its life.
- No page is in the data file with an LSN at or past the `forced` of every
  forced header copy. A write of such a page first writes a copy whose
  `forced` is all the log then durable.
- The first batch in a segment is durable, and acknowledges, only once a
  forced header copy says so.
- An epoch changes only where a life begins.

The steps of an open, each forced before the next, and what a crash leaves; N
is the life that ended at e, M the one the open begins:

| Step | A crash inside it | A crash after it |
| --- | --- | --- |
| The log kept is forced, and the tail past e zeroed | N to e | N to e |
| One header copy names M, starting at e, forced to e | N to e | N to e, M having logged nothing |
| The other copy names M | the same | the same |
| Replayed pages are written | the same, replayed again | the same |
| The first batches of M: `opened`, the list's change, the checkpoint | N to e, with a discarded batch of M; or M | M |
| A header names that checkpoint | M | M |

An open that begins a life after one that logged nothing names, as the life
before its own, the one that one names.

The file lists its lives on pages of kind lives, the newest named by the
header, each naming the one before it: 32 bytes a life, its number, epoch,
start and end. The open that begins a life adds it, and the end of the one
before it, in the batches between its `opened` record and its checkpoint, so
a header never names a checkpoint whose log or file lacks them. The list
takes at most 64 pages: past them the lives of the oldest page are forgotten
and every page is written, each with those of the page after it. Pages past the 64th, which opens
refused a page may leave once every page reads again, are forgotten too and freed with the write
that stops naming them. An open that cannot write the list goes on, and the next
one adds the life it lacks from the header or the log. An open refused the read of
a page of it goes on without the lives of that page and of every older one: it
reports the page and the LSN the lives left start at, judges as forgotten what it
is asked of the others, and gives an LSN before them a position of life 0. It
writes nothing over that page. A new page, naming it as the one before, takes the
lives from then on when it was the newest, after the one before them with where it ended, so an open
that reads it again knows every life and its end, and fills it before the pages after it. Until then its damage stays a
finding that marks nothing (§8). The list judges no log. It
answers whether the log of a life held an LSN: held, not held, or not known
once lives are forgotten and the number is not listed.

Who asks it:

- An open, of the life of the last whole block of each log segment below the one
  its redo point's batch starts in (§7): the blocks before it in that file are
  of that life or of those before it. It reads the list from the device and asks before it writes anything, so
  an open this refuses changes no file. When a crash tore a page of the list it
  asks again once replay mended the page, after pages of its own log are
  written.
- An incremental backup, of the life and end of the chain's last link, once
  the file ids agree. One not held is refused as of another history, one not
  known as forgotten.
- The archive, of the last block of the run it would go on with (§6).
- A read at a commit position, and a call that asks to read after one. The
  position's life must be listed in its epoch and have held its LSN: else it is
  off the history, or forgotten when the life is not listed and some are not.

A file restored from a dump lists, before its first life, a life of number 0
and the one the dump's snapshot names, which ends at the snapshot. Number 0
says that the lives before are not listed.

What stays silent:

- The log of a file that crashed, lost past the header's `forced` by the
  device, or by an older log of the same life put back beside the data file.
  Commits are missing from its end, at most a segment of them, and what is
  left is a prefix.
- The same with the newest header copy damaged too. The older copy may say
  less of the log was forced, so more may be missing, and a page written
  since may be newer than the log.
- A machine restored with its memory, whose process goes on in the same life.
- Two processes writing one file, which the lock on the file prevents.

## 6. Write-ahead and checkpoints

Invariants:

- A dirty frame is written only after the log is durable to the
  frame's page LSN, and a forced header copy says it is (§5.4).
- A written frame is counted clean, and drops out of the dirty page
  table, only after an `fdatasync` of the data file covers the write.
- The checkpoint never passes a logged change that the file's copy
  lacks, unless a later image of the page was written or a free of it
  since is durable.
- A record and every in-memory consequence of it (the page's dirty
  entry, its expected LSN, its damage record, the LSN map root) are
  made in one hold of the log, so a checkpoint, which takes its
  snapshot in the same hold, sees all of them or none.

The dirty page table holds, per page, the LSN that first dirtied it,
the LSN of its latest full image and, while the frame holds changes
the file lacks, where replay of the page may start once a force covers
its last write. An entry leaves when a data force covers a write of
the page with no change since, or when recovery refuses the page. A
page refused with changes the file lacks keeps its entry and its
`rec_lsn` through every force until a free of it is durable, or a
chain start of it is logged and then written.

Checkpoints are fuzzy and never stop writers. Each dirty frame records
the LSN that first dirtied it (`rec_lsn`). Unless page writes are
atomic, a change to a frame written since its last change logs a full
image when the frame's latest image precedes the checkpoint the file
header names, so a frame logs at most one such image per checkpoint
interval. Once a force of the data file covers that write, the frame's
`rec_lsn` rises to where replay of the page may start: under atomic
page writes its first change since the write, else its latest image at
that change. Every later write of the frame then writes a state whose
last image lies at or after its `rec_lsn` (§5.2). A checkpoint record
holds the dirty page table and the redo LSN, the minimum `rec_lsn` over
it and the LSN of the first record since the last fold that changed the
damage records, when the checkpoint does not fold them (§6); the file
header is updated to point at the record.

Recovery, a create, a backup, a recycle and a close each take a
checkpoint, and so does the checkpointer. From the end of an open's
recovery, or from the publication of a created file, the checkpointer
runs each time the log forced since the last checkpoint reaches the
threshold of `storage::Options::checkpoint_every`: it writes every
changed page, forces the data file and takes a checkpoint. Writers
never wait for it. Unless a record the damage list has not folded holds it, the redo LSN
of each checkpoint the checkpointer takes is at or past the checkpoint
before it, so recovery from the one
the file header names reads at most the log since the one before: the
threshold, what the cycle that took the named one logged, and what
followed it. A page refused while changed in memory is written before
its memory is dropped (§10.3), so it holds the redo LSN only until the
next force. A close stops the checkpointer before its
own checkpoint, waiting for a running checkpoint to end. Once the
open's readers of the log have run, or from the publication of a
created file, a cycle that finds a whole segment below the recycle's
floor (below) recycles, and the recycle's checkpoint is the cycle's; the
floor then comes from the checkpoint before it. Without a pin, an archive behind or
a refused page holding it, the log retained after a cycle starts at the
segment holding the redo LSN of the checkpoint before the one the
header names. The checkpointer never recycles while the database is
quarantined whole. A cycle whose recycle removes nothing only because a
pin holds the log, or removes less because a pin taken while it ran
lowers its floor, owes one: once no pin holds the log, the checkpointer
runs a cycle again without waiting for the threshold. A reader of the log
starting while a recycle runs waits for it to end, so readers run back to
back never hold the log from below a recycle's floor.

Under a steady write load, with no pin, archive, backup or refused page
holding the log, three terms bound what the file and its log hold, each
the same after any number of rounds of writes:

- Log segments: at most the segments of two thresholds of log (the log
  from the redo LSN of the checkpoint before the one the header names),
  those of what was forced since the last cycle, and the segment being
  written.
- Pages of each heap and index: those its live versions fill, times one
  plus the versions it may hold dead over its live ones. A relation is
  due a vacuum once its dead versions reach the greater of its pages and
  50, so it holds at most those dead versions and the ones written while
  its due vacuum waits for its turn.
- Ids past the commit log's truncation bound: at most the sweep lag
  ([mvcc.md §4.4](mvcc.md#44-truncation)), the ids assigned while the vacuums the sweep makes due
  run, and those assigned until the snapshots and pins held when the
  bound was set aside are released.

The truncation bound stays at or below the oldest id any reader can
still ask about. A reader asks the status of an id only when a version
it reads names it, as inserter or deleter. Below the bound every id has
resolved, and no version names an aborted one: each heap's last vacuum
has removed every version whose inserter aborted below the bound and
reset every deleter that aborted below it. So every id below the bound a
version names committed, and the commit log answers committed for it. A
reader that copied a version before the vacuum removed it holds a
snapshot or a pin that was held when the bound was set aside, and the
truncation waits for it ([mvcc.md §4.4](mvcc.md#44-truncation)). A
backup, an archive and a replica copy the commit log's pages and the log
that truncates it, and ask no status of the open database.

```text
checkpoint record
  u64 redo_lsn = min(rec_lsn, first unfolded damage record)
  u32 n
  (u64 page_id, u64 rec_lsn) * n
```

Log before the redo LSN is no longer needed for recovery. A recycle
removes the segments that end at or before the start of the batch
holding the least of: the redo LSN of the last checkpoint the file
header durably names, the start of the current open's log until the
open's readers of the log have run, and the LSN every running backup or
reader of the log holds it from. A backup holds the log from the redo
LSN of its checkpoint, pinned with the record that logs it, until it
has copied the log. It removes
the oldest first and forces the directory after each, so the segments
present always run from the first of them with no hole. An open recycles once
every reader of the log it found has run: recovery, the settling of the
commit log, and the catalog's reads of a damaged commit log. With an
archive set, the open first waits for one archive pass, however long it
takes. An open that creates the file does not recycle. A close never
recycles. Replication and change consumers bound it too once they exist
([replication.md §1](replication.md#1-the-log-stream)).

With a log archive set, the archiver publishes each complete segment, one
whose every block is durable, in a run of the file's id and epoch, a
directory `ID/EPOCH` for the first and `ID/EPOCH.N` for the Nth after it, in
order. An epoch's first segment is the one holding the LSN where
the first life of the epoch starts: 0 for a new file, including one loaded from a
dump, and the backup's end for a file restored from a backup, whose log
continues the backup's epoch. It archives only segments from there, or from the oldest the log
keeps once the list has forgotten that life. A pass
goes on with the run of the pass before, or else the last, when the run is
empty, or the last block of its last segment is of a life of this file that held
it (§5.4) and the log keeps the segment after it. When the list has forgotten the life that held
it, the block must be of the life the log's own copy of that segment ends in there, or of the life
before the first listed: else nothing shows that the run is the file's. Otherwise it begins the
next run at the oldest segment the log keeps. A run is whole when it starts where the epoch does,
unless a compaction made the file, or when a backup of the file ends past its start. Its `archived_through()` is the end of the run it goes on with.
It is set only after the directory holding the last segment is forced; it is
the run's start while the run holds none, and `None` until its first pass since
open has found or begun a run.

Invariant: with an archive set, a recycler keeps every segment while
`archived_through()` is `None` or below the segment's end.

Before an online compaction switches, the old file makes the directory `ID/EPOCH.left` in the
archive, and fails the compaction when it cannot. A restore of a backup of that epoch to the end
is then refused as superseded. The next pass over the epoch removes the directory: the switch did
not happen, or a copy of the old file was put back.

Before removing segments, a recycle folds the last LSN of each page
their batches name into the page LSN map, then takes a checkpoint. A
segment it cannot read whole is kept. The map is a radix tree of pages
of kind `LsnMap`: a leaf holds one LSN per page of the file, and an
interior page holds each child's page id and the least LSN that child
may have. The checkpoint record carries the root's page id, LSN and
height; a checkpoint record without them means no map. The root's LSN
there is that of the root's last change logged before the checkpoint
record. A fold that
makes a new root logs a record naming it in the same batch, and
recovery adopts the later of that record and the checkpoint's root. A
fold covers only pages below the file's end and grows the tree by a
level above the root when the file outgrows it. A map page that fails
its checksum, is no map page, or has an LSN below the one its parent,
or for the root the checkpoint, gives it quarantines the whole database
(§8). One the device cannot read fails the read and is neither marked
nor refused, as any page is. A read of the map that meets either
fails, and so does the listing of allocated pages.

Postconditions of a recycle:

- Recovery from the checkpoint the file header names reads only segments
  it kept.
- No segment a running backup copies, or a reader of the log reads, is
  removed or closed.
- The map holds, for every page below the file's end named by a removed
  segment, at least the LSN of its last record there.

The expected LSNs a pager holds (§10.3) take 8 bytes of memory per page
of the file, plus an entry per page the retained log names past its
map entry.

The pager keeps, for each page, evidence of its current incarnation
(§5.1): the LSN a copy read from the file must reach, whether the page
is refused and why, its damage record (below), and what that damage was
mapped to this open. A chain start or a free ends an incarnation, and
nothing of one incarnation judges another. It drops the page's damage
record and mapping. The expected LSN stays, raised only by later
records, and is not applied to a copy of a free page (§3). At a free, a
refusal as stale ends: it is the ended incarnation's lost write. Any
other refusal but an unreadable page's is the free copy's own damage,
held as below and mapped to nothing with no walk; the page stays
refused. The evidence keeps one entry for
each page whose last record this open logged or replayed is a freed
record, until the page's next allocation or the close.

Every page the pager refuses as damaged, other than one the device
cannot read, is recorded: the detection appends a damage record (§5.1)
in the hold of the log that refuses the page, and forces it before it
returns. The damage
of a page whose last freed record follows its last allocation (§5.1),
in the log the open replayed or wrote, is held in memory instead: it is mapped in that open as a record is, never
logged, and the page's next allocation drops it. Recovery's
detections are recorded once it ends (§7), and a file quarantined whole
records in memory only (§8). The commit log reads a status page it may
settle without refusing it or recording its damage; one it does not
settle is then refused and recorded as any other. A commit log status page settled from the
log is recorded as settled before its rewrite is logged, as a full-page image chained from the
file's copy it was settled from. A checkpoint
folds every record into the damage list, one page of kind damage list the file header names
(§1.2): it takes the records under the log lock with the checkpoint
record, and logs the list page's change after that record, so recovery
from the checkpoint finds in the log every record the list lacks. No
other checkpoint logs its record between the two. A
checkpoint whose records have not changed since the last fold leaves
the page alone. An entry is 24 bytes: the page id with the damage's kind in its top byte,
then two LSNs. A `Shape` entry has its own kind, with the shape in the first LSN, and so
does a damage record of a shape in the log. A binary that does not know that kind reads a list
holding one as damaged, and fails at such a record in the retained log, a malformed record
before the end of the log, for as long as the log retains it. A full-page image of the page logged after its record
removes its entry, unless it is settled; the first record of an
incarnation (§5.1) and a batch that frees the page remove it of any
kind. Nothing else removes one: a
page repaired outside the engine, such as by copying its bytes back,
stays reported until an image or a free. Past the page's capacity the
list records the whole file as damaged and lists no more pages. A list
page that fails its checksum or is no list page quarantines the
database (§8). One the device cannot read at the open marks nothing and
leaves the open unarmed (§8), and the open's records then live in memory
only. A
checkpoint that cannot latch the list page because the device cannot
read it allocates a new list page, unless the file is quarantined whole,
folds every record into it after the checkpoint record, names it in the
file header the checkpoint writes, and then frees the old page, again at
each later checkpoint while the free fails. Until the free commits, the
allocated pages a sweep or `verify` reads leave out both. A crash before
that header write leaves the new page, and one after it before the free
leaves the old page, allocated and named by nothing, which `verify`
reports `Leaked`. The next change of the schema that lets go of a
structure, or that ends one left unfinished, frees that page; a
migration that keeps every structure does not. One that
cannot latch it for its damage, or cannot allocate the new page, folds
nothing into it from then on, and marks nothing. A record no fold has taken holds the redo LSN
of every later checkpoint at or below it, so no recycle removes it and
the next open replays it. The records live in memory, one per page. On a file
quarantined whole a checkpoint folds only the records the log holds
(§8).

The kinds of an entry, and of a damage record in the log:

| Kind | Damage | First LSN | Second LSN |
| --- | --- | --- | --- |
| 1 | `Checksum` | 0 | 0 |
| 2 | `Stale` | expected | found |
| 3 | `LogUnproven` | where the log is damaged | 0 |
| 4 | `Settled` | expected | found |
| 5 | `Shape` | the shape's code, below | 0 |
| 16 | a stale log block past the end of the log (§7), in the list only, its page id 0 | the block's LSN | 0 |

The codes of the shapes:

| Code | Shape |
| --- | --- |
| 0 | `Blank` |
| 1 | `Kind` |
| 2 | `Owner` |
| 3 | `Frame` |
| 4 | `Format` |
| 5 | `Row(Tag)` |
| 6 | `Row(Cut)` |
| 7 | `Row(Trailing)` |
| 8 | `Row(Text)` |
| 9 | `Row(Pointer)` |
| 10 | `Stray` |
| 11 | `Row(Domain)` |

Rulings: buffer/checkpoint/fuzzy

## 7. Recovery

Recovery reads the checkpoint record named by the file header and
replays the log from its redo LSN to the end of the log. When it cannot
read that record, it reads the log from its oldest batch and refuses the
open at a gap where that log stops below the record's LSN, naming the
first batch the device lost with it, or else at damage at the record's
LSN; a foreign block found there names the other file instead. For each
record naming page `p`:

| Condition | Action |
| --- | --- |
| Full-page image | Install the image; the page LSN becomes the record's LSN |
| `p.lsn >= record.lsn` | Skip; the change is already on the page |
| `p.lsn == record.prev_lsn` | Apply the change; the page LSN becomes the record's LSN |
| `p.lsn < record.prev_lsn` | Lost write: quarantine the page's heap or index (§8) |

Replay verifies a page when it first reads it. A page that fails
verification is not corruption if a full-page image of it follows in
the replayed log: replay skips the page's records until that image and
installs it. A page with no such image quarantines its heap or index
(§8).

Each page record names the page's LSN before it. Replay reads the log
from the start of the batch holding the redo LSN, and a record whose
previous LSN is not the LSN of the record before it for the same page
marks a page that was changed from a stale copy: a lost write, which
quarantines the page's heap or index. A full-page image that breaks the
chain at the LSNs of the page's last settled record since its last
chain start is a settle's rewrite: replay installs it. `verify` checks the same chain
over the whole retained log, and that each page's LSN is that of its
last record there.

The retained log runs from the first segment present. Segments missing
before it are recycled, not a gap; a missing segment between two
present ones is a gap. A lost write whose last record lies in a recycled
segment is not detected, and `verify` reports an `Orphan` finding only
while the log is retained from its start.

Under write-ahead logging no page carries an LSN the durable log does
not hold for it. `verify` reports an `Unlogged` log finding naming the
page, the LSN it carries and the LSN it is past:

- the end of the log recovery kept, for a page at or past that end and
  past its last record, when the retained log the open read runs from
  at or before that end with no gap; once the open recycles the log,
  the LSN past the last record it folded, if later;
- otherwise its last record, for a page past its last record that the
  open read after the last gap in the log or that the open logged, or
  for a record's previous LSN past the page's last record in a log with
  no gap.

A check reports at most one `Unlogged` finding of a page's copy, and
`verify` and scrub refuse the page, including a page this open wrote
with no record in the log. A page below that end with no record in a
log the open read retained from its start is an `Orphan` finding. A
page below a record the open read before a gap is stale: the gap hides
only later records. A check while writers run takes a page this open
wrote, at or past the log's end when the check starts, as written since.
A page the check reads from the file at or past the end of the log
recovery kept, or at or past the log's next LSN once the open has written
the page, is stale, and its `Unlogged` finding names that LSN.
Relation-scoped `verify` shows the `Unlogged` findings of the relation's
pages. Recovery
refuses a page it reads at or past the end of the log it kept, unless a
full-page image of it follows. A page it does not redo is refused by the
first read, write or `verify` that reaches it.

A full-page image with an unknown previous LSN, the first record of
an incarnation (§5.1), continues no chain and clears the page's damage.
`verify` reports a chain break of a page the allocation bitmap calls
free while the retained log holds it, unless a settle of the page
logged at those LSNs excuses it.

The end of the log is found by batch. A batch is accepted when all of
its blocks are present, each verifies, and they agree: the file's id,
the same sequence number, block count and life, indexes 0 to count minus 1,
and LSNs that continue one another and the previous batch. Its
sequence number must be one more than the previous batch's, and it must be of
the previous batch's life or begin with the `opened` record of a life that
names that one as the one before it. No batch follows the last life the file
header names in another. Replay
stops at the first batch that is not accepted. That batch and every
block after it are discarded: none of their commits was acknowledged
(§5.3). Before the first new write, the log tail after the last
accepted batch is zeroed and forced, so blocks of a discarded batch can
never be read as a continuation later. A later segment holding none
of the accepted log is removed.

The log must then lead to the life the header names (§5.4). Recovery refuses
the open:

- as `Lost`, naming the end of the log and the header's `forced`, when the
  log ends below it;
- as `OtherLife`, naming the last life of the file and the one found, when the
  log ends in a life that is not the header's last. The one exception is a
  last life that logged nothing: the log then ends in the life before it, where
  the last starts and to where the header says it was forced;
- as `OtherLife` too when a segment below the redo point's ends in a life the
  list does not hold, while the list has forgotten none.

It removes nothing then. The refusal says to put a copy back by removing the
file and its log directory first, or the standing file's own log back.

Past the last accepted batch, with sequence number `n`:

| Block | Meaning |
| --- | --- |
| Zero | Never written |
| Valid, of a life neither accepted, nor named by an accepted `opened` record or by the header | The log of another history: recovery stops |
| Valid, sequence `n + 1` | Part of the discarded batch |
| Valid, sequence `n` or lower | A stale block: reported as log damage |
| Neither zero nor valid where it lies, holding from one of its sectors a block of this file's log valid only for a position at or past the end | The device wrote the batch elsewhere, losing it; recovery stops at a gap at the end |
| Any other block neither zero nor valid where it lies | A torn block of the discarded batch, or damage; not reported |
| Valid, sequence `n + 2` or higher | Batch `n + 1` was forced, so the log is corrupt; recovery stops |

A device writes a misdirected block into the file it was meant for, at
any sector, so recovery also reads the blocks of the segment holding the
end of the log below the batch it starts from, and stops as above at a
block there holding from one of its sectors a block valid only for a
position at or past the end. An unreadable log block in
the range recovery reads also stops it, and the open fails with an I/O
failure naming that block, not as damage to the log. Recovery reads each
batch it accepted a second time to replay it: a block unreadable then
fails the open in the same way, and a block that then reads otherwise,
by its checksum, refuses the open as damage naming that block. A
listing of the log's directory, or an open of a segment, that the
device fails ends the open with an I/O failure naming that path.

The process that wrote a batch, a segment's name or a header copy may
have ended before it forced them, so what an open reads may still be lost
with the power. Before recovery calls the accepted log durable, and so
before it replays a record, writes a page or zeroes the tail, it forces
every segment it keeps, the names in the log's directory and the names in
the directory holding the data file and it. A log that ends at a close is
forced alike: the file may be a copy no one forced, and the close itself
may be unforced. The first header copy a process writes comes after a
force of the data file by that process, since it overwrites the older
copy while the newer one may be unforced.

An open that writes writes over both header copies. A copy it finds failing
its checksum may be one a crash tore as an open or a checkpoint wrote it, or
one damaged since, and it cannot tell which unless the log ends at a close and
the other copy names an older checkpoint: then the copy the close wrote whole
was damaged since. Only that one is a finding of the open, kept in
`sys::verify_findings`. When the last batch of the close entered a new segment
both copies name one checkpoint, and the damage is no finding of the open. `adtb verify`, whose own open writes too, names either.

Invariant: `Log::durable()` is at or below the end of what is forced,
from the open on. An open that only reads forces nothing, writes nothing
and acknowledges no commit, so what it shows may be lost with the power
when the process before it ended without a close.

Before it zeroes the tail, which it does before it replays, recovery adds the stale blocks it found to
those the file header holds, the 62 lowest, sets the header's overflow
bit when there were more, and forces the header. The first checkpoint
that folds the damage list folds them into it, an overflow as the list's
whole-file damage, and clears the header's. Recovery reads the damage
and freed records and the full-page images of the log from the redo LSN
it starts from onto the list, in log order; one the list holds already
leaves it unchanged. The pages it refuses are recorded once
the tail is zeroed, in the batch of its closing checkpoint; a crash
before that batch is durable leaves the page and the retained log as
they were, so the next open finds them again.

Recovery ends with a checkpoint: it writes and forces every page it
replayed, then logs a checkpoint and points the file header at it. The
checkpoint's dirty page table holds only pages the open changed itself, such as
that of the list of lives. The open takes it once it has read the
marks and the damage list.

Recovery reads both log and pages with direct I/O, so it reads what
is on the device and not a stale kernel cache.

A read of the log at open, by recovery or by the open's reads of the
retained log, holds of it one chunk of 64 KiB, one batch and one
decoded record at a time, and recovery 4 bytes more for each block it
accepted. A batch this build writes holds under 256 KiB of records,
then the records of one call of each thread appending and those logged
outside a page change, such as a checkpoint's (§10.1), whatever a
transaction writes.

Postcondition: after recovery the file holds every commit whose batch
was accepted, and the log tail past it is zeroed. Schema operators and
stage transitions are applied in log order with the data
([schema-change.md §3](schema-change.md#3-log-records)). Logical change
records are ignored ([replication.md §7](replication.md#7-logical-change-records)).

Rulings: engine/redo-mvcc

## 8. Quarantine

A constructor heap is the unit a detected corruption stops. When a
heap page fails verification, the heap is quarantined. An index page
holds entries of several constructors, so a bad index page quarantines
the whole index.

An `Order`, `Orphan` or `Missing` finding of `verify` quarantines the
index it names. A page no heap or index holds, such as one of the
catalog or the allocator, quarantines the whole database as a commit log
page does.

A commit log page that fails verification quarantines the whole
database, since the visibility of every relation reads the commit log.
A status page the retained log cannot prove, when the open settles the
ids a crash left in progress, holds the database for that open only and
writes no mark, whatever stopped the proof: a gap or undecodable batch
that left the read-in gate unproven, or no batch starting at the status
page's LSN. A mark held so stops every recycle,
so the next open finds the same log and proves again. Under either,
every transaction is refused with the corruption fault, and the
database opens for `verify` and `dump` only
([mvcc.md §4.2](mvcc.md#42-the-commit-log)).

Opening a file under that mark, postconditions:

- Every call fails with `Quarantined` before its text is checked, except
  one `verify` alone and one `dump` alone. As a call `verify` always runs. As a
  task it needs a session, and `session` reads the roles: on a file whose
  catalog or commit log cannot be read, only a session issued before the damage
  has one.
- A `dump` first checks every page of the commit log and the catalog as
  `verify` does, by checksum and by log position. A finding fails it with
  `Quarantined` naming the database, and it writes nothing. A read of such a
  page or of the retained log that the device fails fails it with `Storage`
  naming the page or the log. Past that check it fails with `Quarantined`
  only where it must read a damaged page, one behind its expected LSN
  included, naming what holds the page, and writes nothing.
- Before either check, a `dump` on an open whose read-in gate is off or
  unproven, or that could not read the damage list, calls
  `pager.check_reads()`. It reads the page LSN map and the retained log
  again and arms the gate, so every page read in from then on, by any
  reader, is checked against its expected LSN; a gap in the log leaves a
  least LSN for the records before it. It then drops every page the pool
  holds that was read unchecked, so the next read of it passes the gate,
  and reads the damage list. When the open could not read that list, each
  page it names is refused, but one a later record ends or a settle keeps.
  A read of these the device fails fails the dump with `Storage` naming
  it; a damaged map page or list page, or a list out of room, with
  `Quarantined` naming the database. The open stays held or unarmed, and
  the pager still changes no page read before or after. On an open that
  armed the gate and read the list, the call does nothing.
- Nothing past the mark is written. A damage found from then on is recorded
  in memory only. A checkpoint still folds into the damage list every
  record the log holds, including those replay reads at the open of a file
  already marked. The open resolves no id, frees no page, allocates no
  counters page and applies no migration. When the catalog was read, it
  compares the logs: a diverged log fails `Diverged`, and otherwise a given
  log longer than the file's fails `MigrationRefused`, whose reason is the
  write path's refusal of the database
  ([embedding.md §2.1](../spec/embedding.md#21-open)). When the catalog was
  not read, the open compares nothing and succeeds. No
  transaction with an id begins, so `verify` keeps no findings and a refused
  call records no `Denied` audit row. Once the mark is durable, this holds of every later open. An open
  that finds the damage only after opening an intact commit log has already
  resolved the ids left in progress.
- Pages 0 and 1 and the log may change on open and close: recovery and the
  close's checkpoint write them. Every other page but the page of marks and
  the damage list stays as it was.
- `verify` answers at least one `Structure` row naming the mark, so a mark
  over a page replay has healed never reads as sound. A mark on one heap or
  index adds no row.
- The open trusts a row of the catalog only when the status of its writer and
  deleter is read from an undamaged status page, or a commit record of the
  retained log proves it committed. A row of an id neither settles leaves the
  whole catalog unread: an uncommitted migration never reads as applied.
- When a page's damage stops the catalog being read, the file still opens,
  with only the engine's own declarations and a commit log of no pages.
  `verify` then checks every page and the retained log. It reports `Checksum`,
  `StalePage` and `Structure` by page number and a `Structure` finding that
  says only those were checked. It cannot report `Order`, `Orphan`, `Missing`
  or `Violation`, and refuses `verify r`.
- A failed open that found no damaged page, or an unreadable one other than
  the page it is unarmed by, still fails.
  So do a file header with neither copy valid, a file that is no adtb file, a
  retained log recovery refuses, and a row that fails to decode on a page
  that verifies.

An open the device stopped from arming the read-in gate (§10.3), from
reading the damage list (§6), or from reading the retained log to settle
the ids a crash left in progress, is unarmed. The failure marks nothing. The
open writes nothing past recovery and its checkpoint: it resolves no id,
frees no page, allocates no counters page and applies no migration, and
writes neither the marks page nor the damage list. In an open whose read-in
gate is off or unproven, held or unarmed, the pager changes no page that open
read in, but by a record starting a new chain: any other change is refused
with `Unchecked` before it is logged, so no later armed open accepts a stale
copy under a fresh LSN.
An open given a log
longer than the file's fails `OpenError::Io` naming the failure. Every call
but one `verify` alone and one `dump` alone first attempts the reads of
arming again, or the read of the damage list, and fails with `Storage`
naming the failure while it still fails.
Once an attempt succeeds, every such call fails with `Storage` saying the
database must be reopened: the pages the open read with the gate off were
never checked, so that open never runs normally, and the next open does.
`verify` keeps no findings, and `dump` arms the gate and checks the commit
log and the catalog first, as under a mark held for an open.

Quarantine is a mark the storage layer sets on one heap, one index or
the whole database, and keeps until the object is repaired. The mapper is
the only writer that sets a mark; every call below holds no page latch:

```text
pager.map_at(point, holders, order) -> BTreeMap<Quarantine, MarkFailure>
                                                  // marks of the unmapped records, at an
                                                  // open or the end of a call or pass
pager.map_committing(holders, ordered) -> BTreeMap<Quarantine, MarkFailure>
                                                  // the same, for a commit
pager.map_fault(fault, holder, order)
    -> Result<BTreeMap<Quarantine, Result<(), MarkFailure>>, Unheld>
                                                  // marks of a fault in hand
pager.replace_contents(page, from, Option<object>) -> Result<(), PageError>
                                                  // page takes from's contents, from is freed
                                                  // and any object's mark goes, in one batch
pager.releasing(gone) -> Result<Option<Release>, (Quarantine, MarkFailure)>
                                                  // the marks of `gone` a commit removes
pager.release_on(release, page)                   // in the commit's batch, under its latch
pager.unrelease(release)                          // the commit failed: set them again in memory
pager.release_gone(gone) -> Result<(), MarkFailure>
                                                  // the marks of heaps and indexes no
                                                  // structure holds go
pager.scrap(page) -> Result<(), PageError>        // free a damaged page, overwriting it
pager.is_quarantined(object) -> bool              // its own mark or the database's
pager.quarantined() -> BTreeSet<Quarantine>
```

The marks live on one page of the file, of kind quarantine marks,
whose id the file header records (§1.2); the database's creation
allocates it, and the damage list (§6) beside it. `verify` and a scrub
report each page the damage list or a record since names as a finding of
that page with its damage, and each stale log block it holds as a log
finding; a full list is a finding of the whole file. A settled status
page is reported and marks nothing. A mark or release is a logged change of that page,
durable when the call returns, so the marks survive a crash and a
restart and are read back at open. A heap or index stays quarantined
across restarts until a repair removes its mark, or a schema change that
drops it or builds it again whole removes the mark in the log batch of its
commit record, with the marks page latched for that commit: the mark goes
exactly when the commit is durable. A marks page that is refused, or that
the open read with no check of its LSN, is not written by a commit:
`releasing` then fails naming a mark the change would remove, and the
catalog refuses the change before its commit. The catalog also removes
the marks of the heaps and indexes no structure holds whenever it frees
what a schema change left unreached. A marks page that fails
verification at open quarantines the database, and every mark then fails
with its damage.

Marking an object already marked writes nothing, and every mapper
returns with the mark durable, also while the open holds a mark for that
open only. A mark held so is never written. A marks page the open read
with no check of its LSN (§10.3) is never written either: every mark of
that open then fails as unverified and lives in memory for that open
only, and the mapper leaves the record it maps unmapped, so the next open
that checks the page maps it again. These are the damage records under
an open-only quarantine; the database is held for that open already. A `verify` finding met in
such an open marks in memory only, and the next `verify` finds it again.
When it fails, the mark still holds in
memory until the pager closes. An I/O failure reading the marks' page at
open fails the open and marks nothing.

The marks of damaged pages are derived from the damage records (§6). One
mapper takes each record not yet mapped this open, maps its page to the
object holding it and marks that object; a record counts as mapped only once
its marks are set. A mapping runs the walks of every object once for all the
records it maps, so it reads a page of an object at most once per run of
that object's walk, however many records it maps. A record whose damage, incarnation or retirement changes
before its marks are set, such as a status page its walks settle, a page
another thread frees or overwrites, or a page of a tree a swap retires, is
superseded: it sets no mark and is not mapped, and the record that replaced it,
or the record itself under its new holder, maps on its own. Which records are mapped is memory state, empty at every
open, so every open maps every record again and a mark a crash lost comes
back. The mapper runs at four points and nowhere else:

- every open, once the catalog loads, whether the open succeeds or fails,
  and again once its migrations apply;
- the end of every API call, holding no page latch and not the
  serialization lock, whatever the call returns, but for a call refused
  because the database is quarantined whole: that refusal reads nothing
  and maps nothing, before or at the call's end;
- the end of every background pass (a vacuum of one relation, a mend, a
  reindex job, a scrub pass and each page of it with a new finding), under
  the same conditions;
- a commit, under its hold of the serialization lock and before it checks
  the marks, while any record is unmapped. It maps only the records
  unmapped when its mapping begins, and leaves out a record whose last
  mapping was incomplete. Its walks of every heap, large-value store and
  index serve every record it maps, each walk up to its bounded number of runs.
  Damage a read of those walks detects, on a page with no record when the
  mapping began, marks nothing of its own: the walk it stopped holds the
  record being mapped, as any walk stopped by damage does. Its record stays
  unmapped, and the next end of a call or pass, commit or open maps it by
  the walks. A record
  another call appends meanwhile, even on a page those walks then read,
  waits for that call's end, the next commit or the next open.

Damage found between these points, such as by a checkpoint's fold or a
read of the page LSN map, is recorded and refuses what met it, and sets
no mark until the next of them maps its record.

A settled status page, a stale log block, `Damage::Unreadable` and
`Damage::Unchecked` map to nothing. A full damage list maps every record to the database. An `Order`,
`Orphan` or `Missing` finding, and an index entry naming an unused slot,
mark their index at the call or pass that finds them. The failure a call
or pass ends with is built as it ends, after its mapping, and names what
its page's record was mapped to, and a failure of the
transactions layer names the database once the database is marked. The
failure of a migration an open applies is built so too, once the open has
mapped its damage, and names the database alone once the database is
marked. Else a page the device cannot read fails the open with that read,
whatever other damage the open marks. A
failure reaches the client once, after the write path maps it. It ends the
transaction when the call failed on a page, an index finding refused it
or the transactions layer failed; a call a mark refused before it read
anything leaves the transaction open. A page maps as follows:

- a page of a constructor's heap, current or history, or of that heap's
  large-value store, marks that heap; a page of an index marks that
  index, and a page of a history key index marks its key index;
- a mark comes only from a page that fails its checksum or log position,
  or that a caller holding its exclusive latch refused as out of shape,
  which maps as a checksum failure does. A walk takes no latch, so a shape
  it cannot follow proves nothing, the object may be changing: the walk
  runs again, a bounded number of times;
- a walk that stops on damage on two runs in a row marks that object;
- a walk that stops on an I/O failure, or still stops on a shape when its
  runs are spent, leaves the mapping incomplete. An incomplete mapping that
  found no holder marks nothing, not even the database, and the call fails
  as a storage failure naming the page; its record stays unmapped, and the
  next open or end of a call or pass maps it again. A commit does not, and the
  page still refuses every read, so no commit writes through it;
- a page of a relation of an engine module marks the database;
- a page of the commit times tree, which records when each transaction kept
  in history committed, marks the database;
- an allocated page a complete walk of every heap and index does not
  reach marks nothing at open and the database once the database runs.
  An open leaves its record unmapped, as does every mapping of an open
  whose reads are not checked against the log, which a stale page can
  leave unreached, so the first mapping once an armed database runs marks
  the database, after a crash too;
- a page of the heap of the catalog's rows, which also holds the kept
  rows, or of its large-value store, marks the database at open and
  nothing once the database runs.
  Once it runs, a walk of that heap stopped by damage leaves the mapping
  incomplete;
- a page the allocation bitmap calls free, read before and after the walk,
  marks nothing. A page whose bitmap page is refused counts as allocated;
- a page of the list of lives (§5.4) marks nothing;
- a page of a tree a swap replaced, retired until its free, marks nothing.
  A retire or unretire changes what holds the page: a record whose page is
  retired or unretired before its marks are set is no longer current and
  maps again;
- `Damage::Unreadable`, an I/O failure, marks nothing and stays a storage
  failure;
- `Damage::Unchecked`, a change refused on a page read with no check of its
  LSN (§8), is never recorded and marks nothing;
- a version of the log with no row of `catalog::migrations` marks the
  database, as a page of that heap failing its checksum does, when a call
  reads that version's hash, the mark set as that read fails. `verify`
  reports the absent row as a `Structure` finding and marks nothing, no
  background pass reads the hash, and an open that reads it fails
  `Corrupt` and marks nothing.

An open maps with the catalog's structures. When the catalog itself does
not open, only a page of its root, its kept-rows heap or the commit log is
mapped, to the database.

An `Order`, `Orphan` or `Missing` finding comes from a check that holds off
vacuum across its index, and vacuum is the one writer that frees a page of a
tree, so concurrent writers cannot make the check's walks follow a freed page.

The planner and the
transactions layer read the marks and rely on them as follows
([execution.md §6](execution.md#6-quarantine)):

- a call whose read set
  ([../spec/queries.md §12.4](../spec/queries.md#124-the-constructors-a-statement-reads))
  includes a quarantined heap fails, whether or not its plan prunes
  that heap;
- no plan uses a quarantined index;
- a write is refused where a constraint or reference check must read
  the quarantined heap, or where it changes a constructor relation a
  quarantined index covers;
- a commit is refused by that rule, applied to the constructors its
  transaction's statements that succeeded wrote. It aborts the transaction
  and leaves nothing visible. What the transaction only read plays no part,
  and a transaction that wrote nothing commits.

Commits and marks are ordered. A commit checks the marks and writes its
commit record under one hold of the serialization lock. Every mark is set by
the mapper with a witness of commit order: under that lock, or by the open
before any commit can run. Postconditions:

- a mark set before that hold refuses the commit;
- a commit whose hold came first stands, ordered before the mark, with its
  commit record below the LSN of the mark's change to the marks' page. A
  repair that starts after the mark reads what it committed.

The error a call receives is in
[../spec/catalog.md §4](../spec/catalog.md#4-error-sums).

```adt
-- identities.Apple quarantined
from i in identities.(EmailPass | Google) select i.id    -- runs
from i in identities select i.id                         -- fails
```

A quarantined object is restored by reindexing (an index) or by
restoring a backup to a new file and swapping it in (a heap). The swap
of a rebuilt index removes the index's mark in the batch that changes its
root page, so a crash leaves the old index with its mark or the new one
without. Neither call reads a damaged page it overwrites; it logs a
full-page image with an unknown previous LSN, which starts the page's
chain of records anew (§7).

Rulings: ops/halt-scope/heap, spec/reads/static/static-types, spec/quarantine/index/cost-only, spec/quarantine/verify/yes, spec/quarantine/unowned/database

## 9. Bulk loads

A load fills new heap and index pages in private memory and logs each
filled page once as a full-page image, with no per-row records. The
images are what a physical replica replays, so replicas receive
the loaded rows. The load's change set is one transaction; its pages
become visible only through its commit record
([../spec/interop.md §4](../spec/interop.md#4-loading)). A load into a
constructor relation of a registered feed also writes logical change
records of the loaded rows
([replication.md §7](replication.md#7-logical-change-records)).

Rulings: interop/load/wal/page-images

## 10. Notes for the implementation

Non-binding.

### 10.1 Group commit

A committing transaction appends its commit record and waits until the
log is durable past it. The first waiter that finds no batch being
forced becomes the leader: under the segments lock it takes every record
appended so far as one batch, writes and forces it, and records it
durable. Appending takes only the log lock, so records keep arriving
while a batch is forced. A call that changes pages and leaves 256 KiB
or more of records unforced forces them before it returns, however many
a transaction writes. It forces holding the exclusive latches of the
pages it changed, so a thread waiting on one of them waits out the force.
Waiters park through the runtime. Each release of the segments lock,
whoever held it, wakes them to check durability before they try to lead;
those the batch covered return with it, and the rest take the next
batch. Under the quorum durability level
([replication.md §5](replication.md#5-commit-acknowledgement)) the
leader also waits for replica acknowledgements of the batch, so one
round trip serves the batch.

Rulings: buffer/group-commit/leader

### 10.2 Flushing

Background flushing writes dirty frames continuously. When the log
written since the redo LSN nears its configured bound, the flusher
writes the frames with the oldest `rec_lsn` first, so a page dirtied
over and over cannot pin the log.

Rulings: buffer/checkpoint/log-pin/flush-oldest

### 10.3 Page cache

The buffer pool reserves anonymous virtual memory the size of the
page-id space; page `p` lives at `base + p * page_size`. A miss reads the
page into its own address; eviction writes it if dirty and releases
the memory with `madvise(MADV_DONTNEED)`. Index entries, chain links
and heap directories all name pages by page id, so any number of
references may name one page. The page state word and the pinning of
pages in flight are in [sys.md §3](sys.md#3-page-state-word).

Replacement is a clock over the resident pages: the hand marks an
unlatched page, and evicts it if it is still marked when the hand
comes back; any latch or optimistic read clears the mark.

The pool reserves the range for `max_pages` page ids when it opens.
The dirty page table, the set of pages changed since their last
write, and the set written since the last data force sit beside the
page memory under one lock. The pager holds the expected LSN of every
page (§3) from the open: the page LSN map's entries in an array of 8
bytes per page of the file, about 1 GiB per TiB of file at 8 KiB pages,
and the LSNs past them that the retained log or a later record gives in
a hash table of one entry per page those records name. Recovery builds
both as its last step, before the open reads any page recovery did not
replay: it reads the whole map, then scans the retained log to the end
recovery kept, decoding only the page and LSN of each record, past a
gap as well. A block missing or a batch whose records do not decode
before that end, or a map page out of shape, quarantines the whole
database for that open and writes no mark for it. A read the device
fails instead, of the log directory, a segment or a block of the retained
log before that end, leaves the gate off and the open unarmed (§8), and
marks nothing. A map page the device fails to read leaves the open
unarmed and marks nothing, but the gate holds the expected LSNs of the
retained log, unproven. While the gate is off or unproven no page read
in is checked against an expected LSN, until a `dump` arms it (§8).
While the database is held quarantined this way or the open is unarmed, `verify` and scrub check
every page against the expected LSNs the open could read, a record
before a gap as a least one, and the marks page is never written: a
mark set in that open, and a damage record it maps, live in memory for that open only (§8). Damaging a page
outside recovery writes its memory first when it holds changes the file
lacks, then drops it, so its entry leaves the dirty page table at the
next force. On a file quarantined whole the memory is dropped unwritten
and the entry stays until a free of the page is durable (§6), so a
checkpoint's redo point stays at or before its oldest change the file
lacks and a recycle removes no segment from it on. A recycle raises
the expected LSNs of the pages it folded to their map entries,
dropping a later LSN that is no longer later. The page LSN map (§6)
is read through the pool like any page, from the root to a leaf,
each page checked against its parent. Group commit is §10.1.
Pages in flight for a read are held exclusive; writes go out under a
shared latch. Recovery and `verify` read the log in chunks of 64 KiB,
holding one chunk, one batch and one decoded record at a time; recovery
reads it twice, once to find the end and once to replay.

Rulings: buffer/cache/vmcache, buffer/cache/vm-reserve/global-pid

### 10.4 Encryption staging

A write encrypts into a staging buffer that is then written; the
frame stays plaintext, so optimistic readers never see ciphertext.
A read decrypts in place in the frame before the frame is published.

Rulings: security/encrypt/io-cost/staging

### 10.5 Compaction

The file shrinks only by compaction, which copies every live version
into a new file:

- Offline, with the database closed. This is also how a setting fixed
  in the file format is changed, the page size among them.
- Online, while serving: each heap is scanned at one snapshot into the
  new file, indexes are built by merging sorted runs
  ([indexes.md §7](indexes.md#7-building-and-rebuilding)), the log
  written since the snapshot is applied, and the database switches to
  the new file at a quiescent point. Both files exist for the
  duration.

```sh
$ adtb compact app.adt --into app.compact.adt
```

Compaction gives versions new TIDs and pages new ids.

The new file's name `into` is the one the command names; the file
is built under a private name beside it. While the job runs, each header
copy of the database file names it in a note. A note is a kind byte and
its fields, each text a u16 length and its UTF-8 bytes:

```text
kind 1  Into      16-byte id of the new file, zero until its build is whole; text into; text private name
kind 2  Replaced  text name of the old file's log directory set aside
```

The header copy is forced when the note is set: `Into` before the build
starts, again with the new file's id once the build is whole and before
it takes the name `into`.

The job first waits until every transaction running when it began has
ended. The copy is then read at a snapshot taken while no commit is in
flight, and from then on each commit keeps the rows its statements
inserted and deleted, with its commit LSN. With no compaction running a
statement and a commit only read one flag. The kept rows are charged to
the job's budget of 64 MiB, never to a statement's grant: a statement
whose rows do not fit keeps none, and a commit of a transaction with
such a statement stops the job. A catch-up pass takes what the commits
since the last pass kept, with a snapshot holding exactly those commits,
and writes into the new file, in one statement, the last change of each
row the kept rows name, in LSN order. That statement checks keys, uniques,
references and domains, and no constraint or check: each commit was judged
by its own statements, and the rows of the snapshot once at the end of the
copy.

Passes repeat while calls run until at most 64 kept rows are left, a pass
leaves no fewer than the one before it, or 8 passes have run; each pass
moves the job's phase and its done. Then the job pauses the program's
metrics callback, first waiting for a running one to return unless one
same transaction stays open for 8 seconds of that wait, and looks for its
moment as below. When more than 64 kept rows are left and fewer than 8
passes have run, or a look finds no moment, it lets calls go and passes
again. It stops when more than 64 kept rows are left after 8 passes, when
a commit kept no rows, or when one same transaction stayed open or one
same call ran for 8 seconds: the database stays the old file, the new one
is removed, and a finding says why, that writes outpaced the copy or that
no moment came with no call running, naming what stayed. Otherwise, while
calls wait, it closes the open window of `sys::query_windows` early
and copies the at most 64 kept rows left, the key generators, and whole
the deployment facts and the kept rows of `verify` and of
`sys::query_windows`, with the counters the engine holds and without the
rows of groups the database no longer holds. A deployment fact replaces
the fact of its key in the new file, and a lease latched expired keeps the
later renewal. The keyed storage holds one deployment fact per bundle and
family, the findings of `verify` and the windows of `sys::query_windows`.
The memory a compaction holds is the base copy, every live row of the
database at once, and at most 64 MiB of kept rows.

An `apply migrations` whose set is applied already looks for no moment.
Otherwise `apply migrations` and a compaction find a moment when no transaction is
open and no call runs in the same way, by looks. A look shuts a door, and
polls every 5 ms until its moment, for at most 8 seconds:

- What would begin a transaction outside every other of the database waits
  at the door, a call that a host function of another database makes among
  them: a call in process, a submit, a Begin, a request of a connection
  that names no transaction, and a submitted call that has yet to begin one or to
  begin its next. It holds no worker and no memory grant, and ends as soon
  as its deadline, cancel or a close would end it.
- What is part of a transaction open, or of a call that runs, passes: the
  statements, Commit and Rollback of an interactive transaction, the calls
  the program's code makes within a statement, command or job of the same
  database, and the reruns of a call within one step. So do the engine's
  own transactions, each of which ends without waiting for a call: a login, the audit row of
  a call that ended, a window of statistics, a seal, a finding, a renewed
  lease.
- A vacuum no call waits for gathers statistics last, at a snapshot. A
  look that finds no other holder has it give the gather up; what the
  vacuum freed stays counted, and the gather is left to the background
  worker. The worker begins it once the looks that stood have ended,
  whatever they came to, and later ones wait for that. Such a gather is
  given up for no look: it runs past the vacuum budget while one waits for
  it, so a relation's statistics come at the second try, and only one that
  takes 8 seconds so refuses a switch.
- Once a poll finds no transaction open and no call running but steps of
  workers, further steps wait too, until those have ended. A step waits
  for no client, and for no call but one a host function's body makes,
  within its statement's transaction, so that ends.
- The wait ends with its refusal, naming it, only once one same holder, a
  transaction open or a call running that is no step, was there at every
  poll for 8 seconds, those of the looks before included. Holders that come
  and go never refuse. After 8 seconds without one the door opens and the
  next look begins.
- What waits at the door, of a session's connection the first of its
  requests that wait, goes in once each look that had begun as it came has
  ended, and a later look, of the same switch or another, finds no moment
  before it has. So a call waits for at most one look of each switch that
  waits as it comes, 8 seconds, and the switch itself. A place at the door
  not looked from for a second no longer keeps a look from its moment. Each
  clone of a session has a place of its own, which the threads that step one
  clone share, so one that steps a clone made anew for each try has none.

A switch that has had its moment may still run a host function, as it builds
an index or checks a constraint, while no call runs that a look could name.
A call such a function makes on another database, on the thread it was called
on, and one a metrics callback makes on a database other than its own, end
with a refusal, `Invalid`, once they have waited there for 8 seconds.
What stops a call holds that count, made as the call begins and shared by
its statements and reruns, and every wait for what another call, a
transaction, a job or the program's code holds looks at what stops it, by one
function that takes it. A call that enters the engine more than once, as a
submitted one does to pass its gates and to write its audit row, counts anew
at each entry. So two switches whose functions call each other's
database end, and so do two callbacks that migrate each other's. A pause a
vacuum makes for its budget is no such wait, but one at a budget of 0 is.

A close asked for there cannot be left half done. It first waits, within the
same 8 seconds, for another close to end, for each metrics callback to
return, and, with the door shut, for the open gate with no job left, and is
refused having stopped nothing. Once it holds these no code of the program
runs on the database, and it goes on as any close. When a switch of the
database gave it a new engine meanwhile, the close goes on with that one,
within the same time. A close that answers another one already runs, as one on
a metrics callback does, marks the database as to close, and a refused close
that finds the mark hands the close to a thread of its own, as a refused drop
of the last handle does. One question decides how long a close may wait,
whether a call or a drop asks for it: not at all within work of its own
database, 8 seconds within work that holds another, else to its end. An engine whose last reference goes on a thread that
may not wait is handed to such a thread whole.

Nothing a look waits for needs what it holds back, but where another
database is between them:

| A call waits for | It is held by | Which |
| --- | --- | --- |
| memory | a call running or of an open transaction | runs on |
| memory | a committed call, or a client yet to take its output | its steps run while the call that waits does; a client that never takes it ends the look by the call that waits |
| memory | a call at the door | gives it back there |
| the vacuum lock | a command, a job or a vacuum a session asked for | runs on a thread of its own or within one step |
| the bundle writer lock | a command in process, or one step | runs on |
| a safe snapshot, a row | a transaction open | passes the door |
| an offline rebuild that holds writes | a reindex job | the job's thread, which no look holds back; it frees them once it has swapped its trees |
| for a resend, the end of the first request of its number | the first request | no look waits for a resend, which holds no transaction, memory or worker as it waits; the first, a call as any other here, frees it as it ends |
| the door of another database | a switch there, which may wait for a call that waits at this door | a look ends within 8 seconds by the call that waits, and what waits at its door then runs on |
| capacity, or a drain | its client | keeps only the call's transaction open, whose steps run; it ends the look by that transaction |

A compaction so looks as often as it takes, one look at least after each
pass, and lets calls go between two looks.

The new file then lists the lives of the database file before its own (§5.4),
the last ended at its durable end, so a commit position of the old file lies on
the new file's history. Its id is new, so no chain of the old file takes a link
of it.
Its header is forced naming `Replaced` with the name `LOG.retired`,
`LOG` the database's log directory, and it is closed; then the database
file is closed. The switch then:

1. renames `LOG` to `LOG.retired` and syncs the directory,
2. renames the new file's log directory to `LOG` and syncs both directories,
3. renames `into` over the database file and syncs both directories, the switch's
   commit point,
4. removes `LOG.retired` when it holds only log segments.

A failure before step 3 leaves the database file as it was: the engine
opens it again, which settles the note. A failure after it leaves the
new file the database, and the engine opens it, which finishes step 4,
and keeps the failure as a finding. An engine that does not open after
the switch fails every later call, naming why.

An open of a file whose header names a note settles it before recovery
reads the log. `Into`: when `LOG.retired` exists, the switch did not
reach step 3, so `LOG` is renamed back to the new file's log directory
unless that exists, and `LOG.retired` back to `LOG`; then the private
name, its log directory and its reservation are removed, and `into` with
its log directory when the file there has the note's id, or its log
directory alone when no file is at `into` and the note's id is not zero:
a crash between the rename of the new file's log and its own leaves it
so. `Replaced`: the
old log directory is removed as in step 4. The open keeps no note, so
its first header write clears it; until then each open settles it
again, which changes nothing.

Rulings: ops/compact/offline-copy, ops/compact/online-copy, layout/files/shrink/reuse-only

### 10.6 Dump and restore memory

A dump, and a restore of a dump this build writes, hold at most the
call's memory grant, the buffers of one spill merge of 64 sorted runs,
a 64 KiB stride and one sealed chunk for each of the two entries open
at once, one record batch of at most 64 KiB of row weight, one
transaction of restored rows that passes 64 KiB by at most one row, the
rows of each violation a failing restore reports, and their catalog
entries (`log`, `ids`, `generators`, `security`, `settings`, `audit` and
`bundles/`) whole; nothing else they hold grows with a relation's rows.
A dump that arms the read-in gate (§8) leaves the pager holding the
expected LSNs an open that armed it holds (§10.3), outside the grant.
A restore writes each distinct row of a data entry once, however many
of its record batches repeat it.
An online compaction holds what a restore holds, and the source's grant: it
reads each constructor's rows from the database at its snapshot, sorted
under that grant, in place of a dump's data entries.
A dump written before this build holds one record batch for each
constructor, and its restore holds that batch whole.

# Audit and ledger

The contract between the engine's audit writer (`adtb`: the catalog's
codec of `catalog::audit` and the server's writers of its rows) and the
store (`adtb-store`: `Transactions` and `Pager`) and heaps (`adtb-heap`)
for the commit position a `Commit` row holds, and the engine's own rules
for the ledger's blocks and the `Truncate` row.

Status: §2.5, §3 and §4 adopted and built, the `verify` of §3.5 and §4 included. A statement about
current code in §2.1 describes it as it stood at main 88972889.

## 1. What the spec requires

From [security.md §8.2](../spec/security.md#82-the-audit-relation):

> `| Commit   { position: Position, origin: Origin, changes: Bytes }`

> `position` is the commit position

> The audit rows of a transaction that commits, its `Commit` row
> included, are written inside that transaction's commit.

> No role may insert, update or delete rows of `catalog::audit`

From [security.md §8.3](../spec/security.md#83-ledger):

> Each commit that writes rows of `catalog::audit` contributes an
> entry, and a commit writing none contributes none.

> A block holds the entries of consecutive commits in commit order, at
> most 1024, and closes within 1 second of its first entry's commit and
> on clean shutdown.

> Verifying recomputes the chain from the file and its audit archives
> and compares it with a digest kept elsewhere

> Tamper evidence detects a change to history before the last exported
> digest; it does not prevent one.

From [transactions.md §8](../spec/transactions.md#8-commit-positions):
a commit position is `Position = { epoch: I64, lsn: I64, history: I64 }`, "its place
in the primary's log", and "each stays below 2^63".

From [interop.md §6.2](../spec/interop.md#62-what-a-restore-preserves):
a restore preserves "equal relations, row for row" and "the audit
relation with its ledger, whose head digest is unchanged", while
"commit history and retained old versions" are not dumped and "no
position of the dumped database is a position of a commit of the
restored one".

From [storage.md §5.1](storage.md#51-records): the commit record's
"position is the commit position". From
[mvcc.md §4.2](mvcc.md#42-the-commit-log): "Commit positions are not in
the commit log; for the time-travel window a separate map gives them
(§10.3)". From [mvcc.md §4.1](mvcc.md#41-transaction-ids): "Transaction
ids are 64 bits and never wrap, so versions are never frozen."

## 2. The commit position of a `Commit` row

### 2.1 The difficulty in current code

Every commit, a catalog transaction's included, goes through the
store's commit of a transaction, which records the commit in the
commit log and in the pager. The pages a commit changes in its batch
are edited by a closure whose edits are taken before the log's append
lock, and the commit record is appended after the page records under
that lock. The commit record's LSN is a function of the bytes appended
before it. So no closure the engine passes today can know the LSN of
its own commit record.

A page change record's length depends only on its edits' lengths, but
a full-page image's length depends on the page's longest run of zero
bytes, and whether a change logs an image is the dirty table's choice.
So writing the position into a page record logged before the commit
record is circular unless that record has a fixed length.

The data write path returns the position as the pager's position of the
commit record. Audit sequence numbers are drawn from a sequence outside
the writing transaction, so `seq` order is not commit order and an
aborted writer leaves a gap.

### 2.2 Option A: the store stamps the position in the commit batch

The engine inserts the `Commit` row with `position` holding a
placeholder and hands the store a stamp target naming that field. A
`Position` record is fixed width, 24 bytes in the row's fixed part
([mvcc.md §12.2](mvcc.md#122-row-body)), at a TID that stays valid
while in-page compaction moves the tuple
([mvcc.md §2](mvcc.md#2-tids)). Under the append lock the pager logs the
commit's other page records, then for each target any full-page image
its page owes, unstamped, then one page change record of one 24-byte
edit per target, whose length is fixed, then the commit record, at the
LSN it computed before writing the targets.

| Concern | Option A |
| --- | --- |
| Redo | The stamp is a page change record in the commit's batch; recovery replays it as any page record ([storage.md §7](storage.md#7-recovery)). A crash keeps the stamp and the commit record or neither, by the batch rule [mvcc.md §4.2](mvcc.md#42-the-commit-log) already states for `commit_changing`. |
| Commit log truncation | Not read: the position is a stored value. |
| Vacuum freeze | None exists; if one were added, not read. |
| Dump and restore | The row is dumped and restored as a value, position included, so the row and the ledger's hashes are unchanged. |
| Compaction | Copied as a value; the new file's list of lives names those of the old file, so the position lies on its history ([storage.md §10.5](storage.md#105-compaction)). |
| Replica | Physical replay carries the stamp with the page. |
| Point-in-time restore | The stamp precedes its commit record, so a cut after a commit record keeps it. |
| Ledger hash | The entry hashes the row as stored, position included. |
| Commit path cost | Under the serializer and append locks: one more latch, one 24-byte change record per target (two per commit with §3.2), and at most one full-page image per target, only when a checkpoint wrote the page out since the row's insert. |
| Owner | The store owns the stamp and its equality with the commit record's LSN; the heap owns locating the field; the engine owns asking for it. |

### 2.3 Option B: the row holds its xid and a read resolves the position

The row's position is not stored; a read of `position` looks up the
row's inserter xid in a map from xid to commit position.

| Concern | Option B |
| --- | --- |
| Redo | One map entry per commit, logged in the commit's batch, as the record of the window is today. |
| Commit log truncation | The commit log holds no position ([mvcc.md §4.2](mvcc.md#42-the-commit-log)); the only map is the time-travel window's, present only when retention is enabled and pruned with the window ([mvcc.md §10.3](mvcc.md#103-history-heaps-and-reads-of-the-past)). B needs a new map kept as long as any audit row of the xid exists, unbounded until `archive audit`. |
| Vacuum freeze | Versions are never frozen, so the inserter xid stays; B depends on that staying true. |
| Dump and restore | Fails: the restored row's inserter is the restore's transaction, whose position is on the new epoch. The dump must write the resolved position and the restore must store it, so restored rows need A's stored field anyway: two representations. |
| Compaction | Fails as dump and restore does: versions are rewritten by the copy's transactions. |
| Replica | Holds if the map is pages; a replica serving reads must keep the map whole. |
| Point-in-time restore | Holds while the map entry precedes the commit record. |
| Ledger hash | The seal must resolve every position through the map; the map is then part of what the ledger trusts. |
| Commit path cost | One map entry per commit, near A's; every read of `catalog::audit` joins the map, so the executor needs a computed column for one catalog relation. |
| Owner | Split: the store keeps the map, the executor resolves the column, the catalog states which field is computed. |

### 2.4 Recommendation

Option A. Option B fails dump and restore and compaction, which the
spec requires to keep rows and the head digest unchanged, and its map
grows without a bound the store owns.

### 2.5 Contract

Invariant: every committed `Commit` row holds, in `position`, the epoch
of the log, the LSN of its transaction's commit record and the life that
logged it. No row a
snapshot sees holds the placeholder.

Enforcers:

- Lint, the zero row `stamp_mints`: a `Stamp`, naming a row's TID and
  the offset of a fixed-width `Position` field in its body, is minted
  only by inserting a `Commit` row through the write path's audit
  writer or a migration's catalog transaction, a descriptor of the
  ledger (§3.2), or the record of a request in `catalog::requests`
  ([server.md §3](server.md#3-request-ids-and-binding)), and committed only
  through the engine's commit of a statement's transaction or the
  catalog transaction's commit. The type alone does not hold this: the
  store and the heap mint a `Stamp` for any TID.
- Type: a commit is recorded as `By` the insert of its `Commit` row or as of
  `NoStatement`, which fails when a statement of it stored any row, of the
  engine's relations included. So a delete action that reaches a user row from
  a row of the catalog has its `Commit` row whichever writer deletes that row.
- Two gates: the write path's commit builds the `Commit` row and calls
  `commit_stamped` in one function, and a migration that rewrites rows
  of a user relation inserts its `Commit` row in its catalog
  transaction, whose commit passes the stamp to `commit_stamped`; no
  other code writes a `Commit` row. `Transactions::commit_with` takes
  no `Stamp`.
- Single gate in the store: `Append` writes every stamp target and the commit record
  in one call, and asserts in every build that the commit record's LSN
  is the one it stamped.
- Search: §5.1.

Preconditions on the engine:

- The `Commit` row is inserted after the transaction's last statement
  and before its commit, with `position` all ones (an `I64` of -1 in
  each field, never a position since each stays below 2^63).
- The transaction reads no `Commit` row it wrote.
- No thread holds a heap page latch while it waits for the serializer
  lock or the transactions' state lock, since the stamp latches the
  row's page under both; and no thread holds a commit log page latch
  while it waits for a heap page latch, since the stamp latches the
  row's page before the commit log pages.

Postconditions of `Transactions::commit_stamped`:

- On success the commit record and every stamp lie in one batch, and
  each target holds the position the call returns.
- On failure nothing is stamped and the transaction is aborted, as
  `commit_with` fails.

### 2.6 Cases A does not hold by itself

- A logical change record of `catalog::audit` would be formed before the
  stamp ([storage.md §5.1](storage.md#51-records)), so a feed never
  names `catalog::audit` (§6).
- Online compaction keeps the rows a statement inserted, with the
  commit's LSN ([storage.md §10.5](storage.md#105-compaction)); the
  kept `Commit` row holds the placeholder. Compaction fills `position`
  of each kept `Commit` row from the commit LSN it keeps.
- A placeholder left in a committed `Commit` row is a finding of
  `adtb ledger verify`, as any position that is not the one its
  descriptor holds (§3.5).

## 3. Ledger blocks

### 3.1 Entries

An entry is one committed transaction that wrote at least one row of
`catalog::audit` (§6): its commit position and the `seq` of each row
it wrote. Its hash is the BLAKE3-256 of its commit position, the epoch
then the LSN, the count of those rows, the `seq` of each, ascending, and
the hash of the rows, the BLAKE3-256 of their wire encodings in `seq`
order (§6). The position is hashed for every entry, whether or not it
holds a `Commit` row. One function, `entry_hash` of the `adtb` api layer,
computes it for the sealer and for every check of `verify`.

### 3.2 Descriptors

Each such commit inserts a descriptor as its own transaction: the
position, stamped by §2.5 as a second target of `commit_stamped`, and
the list of `seq` values, ascending. The write path inserts it after
the `Commit` row, from the rows of `catalog::audit` the transaction's
statements inserted, unless the commit is a restore's or a
compaction's; a migration inserts it in its catalog transaction after
its `SchemaOp` and `Commit` rows. A descriptor is visible exactly when
its commit is, so an audit row that no descriptor names is an edit,
not a gap of an aborted writer.

### 3.3 Blocks and sealing

A block is a run of consecutive descriptors in position order,
numbered from 0. The sealer, a thread of the `adtb` api layer, wakes
each second and, in a transaction of its own, seals the descriptors
past the last seal its snapshot sees, at most 1024 to a block, until
none is open. Once a pass found none open it sleeps until the next
commit that inserts a descriptor is visible. A clean close stops it and seals
once more before the closed record; a seal that fails there fails the
close, unless the database is quarantined, and leaves its descriptors
open. A database opened to write nothing runs no sealer. An entry whose
descriptor names a row that is gone or has no wire encoding is damage
naming the entry's commit and the row: its block is never sealed, each
wake fails at it again, the close fails, and `ledger digest` fails with
it before writing anything.

- A block holds at most 1024 entries. The limit bounds the rows and
  hashes a verify holds for one block.
- A block is sealed within 1 second of its first entry's commit while
  the database runs. The delay bounds how long an entry lies in no
  sealed block, which no exported digest covers.

Sealing reads the rows each descriptor names, computes each entry hash,
the Merkle root over them in position order and the block hash
`BLAKE3-256(previous hash, number, first position, last position,
root)`, and inserts the seal: the number, the count of descriptors, the
first and last position, the catalog version the rows are encoded at,
for each entry its hash and the hash of its rows, the root and the hash.
Block 0's previous hash is 32 zero bytes. A seal is visible only once
its transaction commits, so a crash before then leaves its descriptors
open, and the sealer of the next open seals them. A digest is exported
only for a block whose seal is durable, so a boundary no durable seal
holds was never exported.

Two seals never number one block: the sealer holds a lock across each
seal, and the close seals only after the thread has stopped.

### 3.4 Where boundaries are kept

The ledger is two engine heaps, of descriptors and of seals, that the
catalog's root page names and the catalog lists among its structures,
not a relation: `verify` reaches their pages, damage to them marks
`catalog::audit`, and the vacuum of the catalog's rows sweeps them
with its own heap, so the commit log is truncated past an aborted
descriptor only once it is swept. Each seal stores its boundaries, so they
never depend on the clock or on xids at verify. It stores the hash of each
entry's rows beside the entry's hash, 64 KiB of hashes for a block of 1024
entries, since a descriptor is written before its commit stamps the
position its `Commit` row holds. A dump writes the seals
and open descriptors in its `audit` entry and a restore writes them back
as they are, so the head digest is unchanged; a physical
replica replays their page records. A dump's open descriptors stay
open in the restored file, whose sealer seals them.

Online compaction makes the new file's ledger the source's in its
quiescent step, while calls wait and the new file runs no sealer. Under
the sealer's lock it seals every descriptor open in the source, then
writes each descriptor and seal of the source the new file does not hold
as it is, and removes each the new file holds that the source does not:
one an archive removed since the base copy, or a block the build of the
new file sealed over the descriptors of its snapshot. No commit writes a
descriptor after that, since each is made by a call, so the source seals
nothing more before the switch, the new file's blocks are the source's
and no block holds commits of both files. An entry that cannot be sealed
fails the compaction before the switch, which leaves the database the
old file.

### 3.5 What verify detects

`adtb ledger verify FILE --digest D` rehashes the rows of every entry
whose rows are present and checks them against the hash of them the seal
stores, rehashes every entry from its descriptor's position and numbers
and that stored hash, checks it against the seal's stored entry hash,
recomputes each root and block hash, follows the chain and compares the
block D names with D. It opens the pager to read alone ([storage.md
§2.3](storage.md#23-page-access)) with no engine over it, so no
recovery, checkpoint, mark or seal is written and no thread runs that
could write one, and it refuses a file that needs recovery. It reads the
file at one snapshot and joins it with the archives given. Each check
compares a stored value with the one recomputed from the stored values
of the level below, so an edit is found at the block it edited, and an
edit of a block's hash also at the next block, whose hash covers it; the
findings of one edit do not run on down the chain.

| Edit | Detected by |
| --- | --- |
| A byte of a row in a sealed entry | the hash of the rows differs from the seal's |
| A row deleted | a descriptor names a `seq` with no row and either a row that is left, or no `Truncate` row D covers that reaches it |
| Every row deleted of a commit an archive passed over | its position is past the one the `Truncate` row holds as `reached` |
| A row or a block deleted, and a `Truncate` row that reaches it added | that row's block, past D's |
| A row inserted | a row no descriptor names |
| A commit inserted before D's position, its entry open | a descriptor before the last sealed position that no block holds |
| A commit inserted before D's position in a block past D's | that block starts at or before the last position of a block before it, or of the block the latest `Truncate` row's digest names |
| A descriptor's `seq` list or position | entry hash or block hash differs |
| A stored hash of an entry's rows | entry hash differs |
| Every row of an entry deleted, and its descriptor's `seq` list changed to archived numbers | entry hash differs, before any `Truncate` row accounts for the numbers |
| A stored entry hash | root differs |
| A seal's root, hash or count, a block removed or reordered | the next block's previous hash, or D |
| Rows, entries and seals rewritten consistently | D, for every block at or before D's |

Not detected: an edit of a block after the last exported digest, or of
open descriptors, as security.md §8.3 states. Also not detected, when
the archives are not given: a row archived from a block the archive left
partly in the file, written back as it was. A seal's count stored apart
from its entry hashes does not decode, so the read fails before any
check, and the command cannot run.

A row the file holds that no descriptor names, a row two descriptors
name, a commit two descriptors describe differently, a block two seals
number differently, a block whose count or bounds differ from the
descriptors it holds, a `Commit` row whose position differs from its
descriptor's, a gap in the block numbers, and a descriptor before the
last sealed position that no block holds are each a finding. So are a
block that does not start after every block of a lower number ends, and
one that ends before it starts. A `Commit` row of an open entry must
hold its entry's position too.

The rows of entries no block at or before D's holds are counted and not
judged: `verify` returns the count beside its findings.

`archive audit` never splits an entry, so an entry of which some rows are
gone and some are left is a finding, with the archives or without and
whatever `Truncate` row reaches the rows gone. It names the block, the
commit, the rows gone and the rows left.

Without the archives, an entry whose every row is gone is first rehashed
from its descriptor's position and numbers and the seal's hash of its
rows, and a difference from the seal's entry hash is a finding. It then
counts as archived when, for each row, a `Truncate` row whose `through`
is at least the row's `seq` and whose `reached` is at least the entry's
position lies in a later block numbered at most D's. An archive holds
off the sealer and removes rows of sealed blocks alone, so each block it
took a row of comes before its own row's. When only a `Truncate` row in
a block past D's, or in none yet, reaches the row, no digest vouches for
that row, which an editor could have written: the row gone is a finding
of its own, which says that the digest does not cover the archive and
asks for the archives or a digest exported after it. Else the row gone
is a finding. The same holds for blocks gone: those numbered at most the
block the latest `Truncate` row's digest names, past the one the latest
`Truncate` row at or before D's block names, are that finding.

## 4. The `Truncate` row

`archive audit through n to "path"` archives and removes every row of
`catalog::audit` whose `seq` is at most `n`, in a transaction of its
own that holds off the sealer.

Preconditions, each refused as `Invalid` before anything is written:

- some row with `seq` at most `n` is left;
- no entry holds rows on both sides of `n` (§6); the refusal names
  the greatest number below `n` that splits none;
- every row with `seq` at most `n` lies in an entry of a sealed block;
- that block is numbered at most the block of the digest the latest
  `Export` row holds, and some `Export` row is left; the refusal names
  that row. `ledger digest` writes an `Export` row in its own
  transaction, holding the head digest of the last seal its snapshot
  sees, or the latest `Truncate` row's digest when no seal is left. The
  latest `Export` row is never archived: its entry lies in a block after
  the one it exports, so only a later export lets an archive reach it.

Entries are not in `seq` order across commits, so the blocks whose rows
are all archived need not be a prefix. The seals that leave the file
are those of the blocks numbered below the first block that keeps a
row, the last of them block `A`; a later block whose rows are all
archived keeps its seal and its descriptors. The archive file holds
what a dump's `audit` entry holds: the document of the rows removed,
the descriptors of the entries those rows make up, and the seals that
leave with the descriptors they count. The command's transaction writes
one `Truncate` row, `through` = `n`, `reached` the position of the latest
commit its snapshot reads and `digest` the head digest of the
last block whose seal has left, by this archive or an earlier one, or
no bytes when none has, and that row is ledgered as any. The sealer
numbers and chains the next block from the latest seal, or from the
latest `Truncate` row's digest when no seal is left.

A snapshot reads a prefix of the commits in position order, since a
commit's record is logged and its transaction leaves the running ones under
one lock, the lock a snapshot is taken under (`Taken::reached`). An archive
removes every row numbered at most `n` that its snapshot reads or is refused.
So `reached` and `through` together state exactly what it took. When the
snapshot knows of no commit since the open, `reached` is the log's durable
end at the open, past every commit before it and before every one after.

`verify` starts the chain at the latest `Truncate` row's digest, so
block `A + 1`'s previous hash must equal it. An entry of a later block
whose rows are archived counts by the hash of them the seal stores
(§3.5). A row with
`seq` at most `through` still present is no finding by itself: an audit
row's `seq` is drawn outside the transaction that writes it, so a row
numbered at most `n` may commit after an archive through `n`. Its entry
is checked as any, its deletion is a finding, and a later archive
through its number or above, one below `n` included, takes it once its
block is sealed and exported. Given the archive files, every one of them, it starts the chain
at block 0, rehashes their rows and seals and checks that the block the
anchor names is in them with the anchor's digest.

## 5. Tests

### 5.1 Positions over commits and crashes

Rounds on one file, each crashed at a drawn instant, of four writers
that commit on threads of their own: two in process, one by the text of
a role session and one by the registered call of a bound one. After each
commit the session writers send a call that fails on a key and one of a
role that may not run it, and pages are flushed and checkpoints taken
beside them, so audit pages are written out between insert and commit.
Expected values come from outside the stamp: the writers' ledger of
returned positions, and the commit records read from the retained log.
After each recovery:

- each acknowledged commit has one `Commit` row whose position equals
  the one returned;
- each `Commit` row's position is the LSN of a commit record whose batch
  stamped the row and its descriptor with it, so no row holds the
  placeholder;
- each commit has one descriptor, and every row a descriptor names;
- each user row has one `Commit` row, so a failed or denied call has
  none, and each such call answered has its `Call` or `Denied` row.

Floors in every profile: 64 acknowledged commits checked, 32 of them
over sessions, 16 failed and 16 denied calls answered, 2 crashes
landing after a stamp was appended and before its batch was forced, 2
stamps taking the image path, and 2 batches holding two stamped
commits. Then a dump and restore and an offline compaction of the last
reopened file each keep every row and the head digest.

### 5.2 Ledger edits

A database with at least three sealed blocks past an archive of block 0
and of two entries of block 1, one of several rows and one of one, an
open one and a row of each audit constructor in a sealed block, a digest
exported at the last sealed block, then each edit of §3.5 applied to a
copy of what `verify` reads of the file and to the archive's text, as a
page rewrite with its checksum resealed would leave it once it decodes.
`verify` must report the finding naming the block the test edited; the
unedited copy must pass, with the archive and without. Floor: each edit
kind once per seed and each audit constructor's row edit once, over
three seeds in the default profile. One kind moves the position of an
entry with no `Commit` row to one between its neighbours in its block.

A second search verifies without the archives, over a commit of one row
and one of several whose rows are archived, one of each whose rows are
present in a block before the `Truncate` row's, and one after it. It
applies each edit of the rows and the descriptor alone to each, and each
two edits in order to one of them, to every one in the deep profile: rows
edited or deleted, numbers dropped, added, reordered or changed to
archived ones, the position moved, each of the seal's two hashes flipped
or restated to agree, and the numbers, the hash of the rows, both hashes
or all three exchanged with another commit's. Each commit whose entry the
edits changed must be named by a finding, or its block when the position
moved or the entry's hash was restated. Floors: each edit alone but the
restating of an entry's hash, which changes nothing by itself; all rows
deleted behind archived numbers, with the entry's hash restated and
without, for both commits before the `Truncate` row; and 250 of the 306
ordered pairs. A pair whose second edit changes nothing, or undoes the
first, is not counted.

A third search forges a commit: a `Commit` row, a descriptor and, but for an
open entry, a seal computed as security.md states. It is put within the
archived block, before the first block held, between two blocks, within one,
at the position of another commit and after D's; its entry is open, alone in
a block numbered past the last, in one that runs from it to D's position, in
one that ends before it starts, or added to the block at its position with
every hash restated. Each before D's position is a finding, with the archive
and without. One after it is none and is counted, but in a block D covers,
in a block that ends before it starts, and when its row states another
position. Floor: each place in each form twice per seed.

A commit that drew its number before an archive through a greater one, and
committed between the archive's snapshot and its commit, is deleted from a
copy whose block is cut after it, as a sealer closing the block there would
have left it: the finding names its row.

### 5.3 Truncate

Archive at a block boundary and in the middle of a block; `verify`
passes without and with the archive, fails on an edited archive with
it, and the two refusals of §4 are asserted by reason. Floor: per seed,
one truncation that archives a whole block and one that leaves a block
partly archived.

### 5.4 Races

Three writers commit while a client exports and archives through drawn
numbers, some below an earlier archive's, once beside commits held
between the draw of their `Commit` row's number and their commit, and
once beside an online compaction. Expected values come from the
positions the commits returned and the text of the archives:

- `verify` passes after each archive without the archives, against a digest
  exported once the archive's row is sealed, and at the end against every
  digest exported with every archive;
- each row of each acknowledged commit lies in the file or in one
  archive;
- each row an archive passed over that a sealed block holds is a finding
  once deleted from a copy;
- no block of the compacted file holds commits of both epochs.

Floors: two archives and four digests per seed, one archive through a
number below an earlier one's, three rows archived by a later archive than
the one that passed them over, three such rows deleted, one archive before
the switch and one block sealed after it.

## 6. Rulings of the design

- A `Commit` row is written for each commit that stores a row of a user
  relation, a migration's included, and an entry for each commit writing
  an audit row; an internal commit writing none contributes no entry.
- An entry hashes its commit position, the count and the numbers of its
  rows, then the hash of its rows in `seq` order, encoded at the catalog version their seal records, which
  is this build's or a finding; the root is the Merkle tree hash of
  RFC 6962 with BLAKE3-256, integers as little-endian `u64`.
- `archive audit` through an `n` that splits an entry is refused, naming
  the greatest number below it that splits none.
- The chain is recomputed from the file and its audit archives, since the
  log holds pages and no change sets.
- No feed names `catalog::audit`.
- The `digest` of a `Truncate` row is the head digest of the last block
  whose seal has left the file.

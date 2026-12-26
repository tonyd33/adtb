# Test surface

`adtb::testing` is what the test harness observes of a running engine
that no public interface shows: quarantine marks, damage evidence, log
positions, maintenance counters, the background scrub's cursor and the
findings the engine holds. It also holds the controls a test drives the
engine with where no public call reaches: faults planted beneath the
checks of the write path, flushes, holds and hooks, and the settings an
open takes only in tests. It exists only with the `testing` feature of
`adtb`, which only the tests of `adtb-sim`, `adtb-testkit` and `adtb-shell` enable,
and in `adtb`'s own unit tests.

A test outside `adtb` names of `adtb` its public API, `adtb::testing` and
`adtb::test_world::{open, api, quarantine}` alone. Every layer module of
`adtb` is private; `batch` and `key` are public as the row values the
load and call surfaces take. The compiler refuses a path into a layer
from another crate. A test of the pager or of a structure reaches it
through the crate that owns it, `adtb-store` or `adtb-heap`. A test that
needs the catalog, the write path or another private item of `adtb` is a
unit test of `adtb`, beside the layer it tests; every other test of a
whole database is outside `adtb`, most of them in a test binary of
`adtb-sim`.

The harness the simulator's tests share is two crates (§5):
`adtb-testkit`, which names no engine type, holds the crash loop,
failure searches, byte damage, the loading of rows through a session,
runs of a simulation and the isolation checker; `adtb-simkit` holds the isolation
workload over the engine, the loading of rows through the public API and the database of the
`verify` tests, and passes on the opens and the query helpers of `adtb`'s `test_world`. The
component world, a pager and structures a test builds without a catalog, is the `test_world` of
`adtb-store` and of `adtb-heap`.

## 1. Entry points

```text
Database::testing(&self) -> Testing<'_, R>     // an open database
Testing::probe(self) -> Probe<'_, R>           // the database's pager
Testing::txn_probe(self) -> TxnProbe<'_, R>    // the database's transactions
Probe::of(&Pager<R>) -> Probe<'_, R>           // a pager a test built
TxnProbe::of(&Transactions<R>) -> TxnProbe<'_, R>
```

| Entry | Observations |
| --- | --- |
| `Testing` | `next_xid`, `commit_log_damage`, `charged` (the vacuum pacer's steps), `rebuild_waits`, `vacuum_yields`, `tracked` (the transactions the serializer tracks), `snapshot` (the snapshot a transaction reads, `None` once it has ended), `store` (§2.1), `plan_catalog` (the planner's description of every relation the database runs, as its write path plans with it), `reindex_threads`, `scrub` (the saved cursor), `held_findings`, `retired` (the pages of trees a swap replaced that no sweep has freed) |
| `Probe` | `marks`, `marked`, `refusals`, `records`, `damage_in_log`, `logged_commits`, `safe_snapshots` (each safe snapshot marker as `(LogPosition, Snapshot)`: the commit position it covers and its snapshot), `appended`, `durable`, `checkpoint`, `dirty`, `walks`, `page`, `page_size`, `mapped_to`, `on_history` |
| `TxnProbe` | `next_xid`, `commit_log_damage` |

Controls, all on `Testing`:

| Group | Calls |
| --- | --- |
| Addressing | `heap`, `history`, `large`, `index`, `history_index` (an `Object` by qualified name), `objects`, `holder`, `own_mark`, `owner`, `root`, `pages`, `owned`, `reachable`, `commit_log`, `ctors`, `key_schema` |
| Reading an object | `entries`, `all_entries`, `versions`, `read`, `headers`, `status`, `layout`, `is_free`, `allocated` |
| Changing the engine | `plant(Plant)`, `scribble`, `leak` |
| Durability | `flush`, `flush_log`, `flush_pages`, `checkpoint`, `recycle_log` |
| Holds and hooks | `hold_vacuum`, `hold_page`, `on_reindex_phase`, `take_xid` |
| Checks | `verify_holding`, `verify_pages`, `check_page`, `scrub_page`, `check_indexes`, `probe_heaps`, `refuse_named`, `backup`, `archive_status` |

The module also names the vocabulary its answers carry and the layouts
a test of the file reads, re-exported from the layers:

```text
Damage, LogFinding, Lsn, PageError, PageKind, Pid, LogPosition, Quarantine
Holder                                         // the structure a damaged page maps by, storage.md §8
manifest_hash(&text) -> String                 // the hash a manifest's checksum line holds
Flags, Limits, Snapshot, Xid, Charged
Rewrites, with_rewrites                        // the planner's rewrite hook
panic_text(&payload) -> Option<String>         // the text of a panic payload
page::{HEADER_LEN, FIRST_EDITABLE, Crc32c, kind, lsn, owner, seal}
                                               // the page header, storage.md §2.1
create::{creating, marker, marker_bytes, aside} // the names a create leaves
dump::{read_dump, write_dump, file_schema, read_rows, write_rows, BATCH_LIMIT}
                                               // a dump's entries and their encoding
```

`OpenOptions::testing` carries `Knobs`, the settings only a test gives
an open: `Knobs::without_background_vacuum()` starts no background
vacuum worker, `with_segment_size(bytes)` creates a file whose log
segments are `bytes` each, a positive multiple of the 512-byte log
block, or open fails with an I/O error of kind `InvalidInput`, and
`with_limits(limits)` promotes the serializer's read locks at `limits`
in place of the defaults. An open of an existing file keeps the segment
size it was created with.

## 2. Contract

Postconditions:

- Every observation and control returns a value built at the call: a
  set, a map, a count, an LSN, an id, a flag, a page's bytes, an entry,
  a version or a finding. None returns a reference into the engine, and
  no type of this module holds one past the borrow of the database or
  the pager it was made from. The guards `VacuumHold` and `PageHold`
  hold their lock until dropped and expose nothing of it. `store` is
  the one exception (§2.1).
- The observations of `Testing`, `TxnProbe` and `Probe`, except
  `Probe::page`, `damage_in_log`, `logged_commits` and `safe_snapshots`,
  read memory only and change neither the engine's state nor what a
  later call returns.
- `Probe::page`, and every call that reads an object, reads through the
  pager as any reader does: a refused page answers its `PageError`, and
  a read that meets damage records it as any read records it. None of
  them sets a mark.
- `damage_in_log`, `logged_commits` and `safe_snapshots` read the
  retained log as `verify` does: they pin the log while they read, list
  its directory and open its segments through the runtime, which
  records which segments are open and, under the simulator, takes fault
  draws a later operation would otherwise take. `safe_snapshots` first
  writes and forces every record appended so far. They return nothing when the
  segments cannot be listed or opened. `safe_snapshots` panics at a
  marker or a batch of the retained log that does not decode.
- `marked(object)` holds when the object or the whole database is
  marked, as admission of a call checks it.

Not promised:

- Consistency between two observations. Each is a snapshot of one fact
  at the call, ordered against the engine's threads only by the lock
  that guards that fact.
- The representation behind an observation: `dirty` answers the LSN
  that first dirtied each page, whatever structure keeps it, and
  `records` answers what is recorded, whichever collection
  holds it.

Invariant: no build of a package without its tests has the `testing`
feature. No package of the repository has a normal or build dependency
on `adtb` that enables it, no feature of a package enables it, and
`adtb`'s default features exclude it. `check` fails otherwise.

### 2.1 The store

`store(&txn)` answers the executor's store as the statements of `txn`
read it: at its snapshot, under its entry in the serializer, over the
heaps and indexes the engine's catalog binds. It is the one handle
below the public interface, for the tests of the executor's contract,
which run a plan over a store. `None` once `txn` has ended.

Preconditions:

- `txn` is a transaction of this database, or the call panics.
- The caller only reads through the store, and drops it before `txn`
  ends.

Not promised: what the store reads after `txn` ends or the schema
changes.

## 3. Controls

An `Object` names a structure by the id the catalog gives it: a
constructor's heap, its history heap or large-value store by `HeapId`,
an index or the history key index of a relation by `IndexId`, or one of
the engine's own structures (the commit log, the commit times tree, the
catalog, the heap of the catalog's rows, the counters, the marks page,
the damage list). A test finds
one by qualified name and holds no reference into the engine.

`plant(Plant)`, `scribble` and `leak` change the engine's state
beneath its public calls; each variant of `Plant` is one such change.
`scribble` applies a heap edit to a page as one logged change, and
answers `Failed::Unchanged` when the page holds nothing the edit
applies to. `leak` allocates a page of the kind and owner of a page it
is given, its contents zero, that no structure names, and answers it;
`Failed::Unchanged` when the given page holds no known page kind. The
other controls only drive the engine (write, wait, hold, hook) or read
it, and say below which of them record damage or set marks.

### 3.1 Objects

- A call on an `Object` resolves its id against the engine's current
  catalog at the call. After a rebuild an `Index` names the rebuilt
  tree. An object the catalog no longer holds answers
  `Failed::Absent`; a structure with no listing of pages answers
  `Failed::Unlisted`.
- `objects` answers every heap, history heap, large-value store, index
  and history key index of the database's relations.
- `holder` answers the `Holder` of the object's pages, the structure
  storage.md §8 maps a damaged page by: a relation's heap or index, with
  whether its relation is of an engine module, or the engine structure it
  is. A large-value store answers its heap's.
- `own_mark` answers the mark that names a heap or an index alone, as a
  `Mark` plant sets it and admission of a call checks it; a history heap
  or index answers its relation's heap's or key index's, and a
  large-value store its heap's. An engine structure answers
  `Failed::Shared`.
- `owner`, `root`, `pages`, `owned`, `reachable`, `ctors`, `key_schema`,
  `commit_log`, `entries`, `all_entries`, `versions`, `read`, `headers`,
  `status`, `layout`, `is_free` and `allocated` answer what the
  structure holds at the call, read through the pager.

Not promised: the order of `owned`, or of the pages `reachable` lists;
which pages of a structure a later write reuses.

### 3.2 Plants

- `Refuse { page, damage }` makes every later read of the page fail as
  `damage` says and records the damage; it sets no mark until a call
  maps the damage. `RefuseKeptStore` does that for each page of the
  store of kept findings.
- `Mark` and `Unmark` set and clear a mark durably.
- `Panic { site, message }` panics the engine once at `site` with
  `message`: `BackgroundRead` at the background worker's next read of a
  page, `KeptWrite` at the next write of kept findings after its first
  replacement.
- `AddEntry`, `AddRawEntry`, `DropEntry`, `MisorderLeaf` and `NextTid`
  change an index or a heap beneath every check of the write path. An
  entry change that finds nothing to change answers `Failed::Unchanged`.
- `Write`, `FlipOwner` and `Replace` change a page as one logged change;
  `Free` frees a page in the allocation bitmap whatever names it;
  `NamingSequences` leaves the catalog as a crash inside naming the
  counters page leaves it.
- `Orphan { kind, owner }` allocates a page no structure names, its
  contents zero, and answers `Planted::Page`.
- `Insert { heap, rows }` commits the rows as one transaction of the
  write path, with no index entry and no check, and answers
  `Planted::Tids`.
- `LoadMarks(page)` reads the marks from `page` as an open does and
  replaces the marks held in memory; an unreadable page answers its
  `PageError` and leaves them.
- `FailOn(error)` fails as the write path fails on meeting `error`,
  mapping the damage and setting the marks that sets, and answers
  `Planted::Refused`.

Not promised: that a plant leaves the file in a state a real fault
could reach beyond the one it names. A test reads what the engine does
about the plant, not that the plant was possible. Which thread or order
the engine meets a `Panic` plant in when two could reach its site.

### 3.3 Driving

- `flush` writes the log, then every changed page; `flush_log` writes
  the log; `flush_pages(max)` writes at most `max` changed pages whose
  changes are durable and answers how many; `checkpoint` takes a
  checkpoint; `recycle_log` removes the segments no recovery or archive
  needs and answers how many. None records damage or sets a mark.
- `hold_vacuum` holds the vacuum lock until its guard drops, holding off
  vacuum, the background worker's included, and every rebuild.
  `hold_page` holds the page's exclusive latch until its guard drops.
- `on_reindex_phase` calls its hook with the name of each phase of every
  later rebuild as the phase starts, on the rebuild's thread.
- `take_xid` begins a transaction and aborts it, writing nothing else;
  it answers the id it took.

Not promised: when a write-out the engine starts on its own lands
relative to these calls; the set of phase names `on_reindex_phase`
reports.

### 3.4 Checks

- `verify_holding` runs `verify` over the whole database with the checks
  that hold only with no writer, holding off vacuum for the run and every
  daemon that may change the file for those checks, and answers its rows. It records damage, sets marks and keeps findings as
  `verify` does. Precondition: no other call runs on the database
  meanwhile.
- `verify_pages` checks every page and the retained log; `check_page`
  checks one page against the retained log; `scrub_page` does what the
  background scrub does for one page. Each refuses from now on a page
  whose contents it finds lost, recording the damage, and sets no mark.
  `check_page` and `scrub_page` fail with a read the device failed,
  recording nothing of it.
- `check_indexes` checks the indexes of the relation an index belongs
  to, at a snapshot taken before its callback runs, holding off vacuum
  across each index. `probe_heaps` probes a key index from its
  relation's heaps as a read does while that index is marked.
  `refuse_named` runs a read's check of the version an entry names
  before it refuses the index: a page the heap does not own is refused
  and its damage recorded, and a free slot answers an orphan entry.
  They record damage they meet and set no mark; the caller decides what
  a finding marks. `check_indexes` answers `Failed::Absent` for an
  object that is not an index of a relation the engine holds, and
  `probe_heaps` answers `Failed::NotKey` for an object that is no
  relation's key index.
- `backup` copies the database to a target as a backup does, calling
  its visitor with each page as it is first read; it records damage it
  meets and sets no mark.
- `archive_status` answers the log archive's status as its last pass
  left it, `None` with no archive set. It reads memory only.

Not promised: the findings' order, or their text beyond their kind and
the page or object they name.

## 4. Ownership

The module owns the mapping from engine internals to its answers. When
storage, transactions or maintenance change how they keep a fact, this
module changes and no test does. The answers carry the engine's
vocabulary types (`Pid`, `Lsn`, `Damage`, `Quarantine`, `PageError`,
`Xid`, `LogFinding`, `Charged`, `Entry`, `Version`, `Status`,
the planner's `Catalog` and the findings of the checks) and this module's own
types (`Records`, `Object`, `Plant`, `Planted`, `Site`,
`CommitLogPages`, `Failed`, `Knobs` and the guards `VacuumHold` and
`PageHold`), never a pager, a heap, an index or the write path, except
through the store `store` answers.

## 5. Harness

A test-support crate, one whose manifest says `test-support = true`,
imports the crates that ship, and no crate that ships imports one: it
names one only in `[dev-dependencies]`. `cargo xtask layers` fails on a
shipped crate that reaches one with any of its features on, `testing`
among them. Two exceptions, each an entry of `xtask/src/layers/edges.rs`:

- `adtb-sim`, under the feature `testing` of any shipped crate.
  `adtb-store`, `adtb-heap`, `adtb-exec` and `adtb` each compile
  themselves at the simulator's runtime in `test_world/instances.rs` and
  `api/instances.rs`, and their dependents link those instances in place
  of compiling their own. `adtb-sim` in turn depends on `adtb-sys` alone
  of the workspace outside its `[dev-dependencies]`, and the same stage
  fails otherwise.
- `adtb-heap-cap`, under the feature `testing` of `adtb-shell` and of
  `adtb-codegen`, each directly: the programs tests start hold their heap
  to the cap, and a program is built without `[dev-dependencies]`.

`adtb-testkit` holds what the simulator's tests share above `adtb_sim`
that names no engine type: the crash loop, the failure searches, byte
damage over the file layout, the loading of rows through any session
that runs ad hoc statements, and runs of a simulation. It depends on
`adtb-sim`, `adtb-sys`, `adtb-lang` and
`adtb-reference` only, so `adtb`'s unit tests use it as `adtb-sim`'s
tests do. The opens, the query helpers over the public API and the
database of the quarantine tests are
`adtb::test_world::{open, api, quarantine}`, built under `cfg(test)` and the feature `testing`, one copy that
`adtb`'s unit tests use. `adtb-simkit` re-exports the first two: a unit test of `adtb` cannot depend on
`adtb-simkit`, which links a second `adtb`. `adtb-simkit` holds what
else names the engine, through the public API and `adtb::testing` only:
the loading of rows, the database of the `verify` tests and the
isolation workload over the engine
([runtime.md §6](runtime.md#6-isolation-histories)).
The rest of `adtb`'s `test_world`, under `cfg(test)` only, builds the
catalog and the write path for `adtb`'s unit tests.

- The crash loop recognises a fatal I/O failure by the
  `adtb_sys::runtime::FatalIo` payload.
- Byte damage addresses a page by its number in the file and the page
  size the file was created with. A flip lands in the page body, past
  the page header of `damage::HEADER_LEN` bytes, the engine's
  page header length.

- A test's database is bound by the engine's own catalog: the harness
  assigns no owner, store or constructor id to a structure of an engine
  database. Rows reach it through the public interface, by `load`.
- The write path outside a database is built only inside `adtb`, by
  `test_world::write_path`.

- A test defines no crash loop, world type or byte-damage helper of its
  own. Every crash loop is `crash_loop`, and every round of it runs the
  check. One test crashes a run more than once outside it: the damage
  search, whose crashes are steps of a generated sequence judged after
  the run.
- A test opens a database through `open` or a call of
  `Database::open_in` in its own body, and a world through `Storage`. A
  test may call `Database::open_in` and `Sim::crash_at` directly, to
  test the public open and the simulator.
- Local open helpers remain. `lint/allowlist.toml` counts
  them, in `adtb-sim`'s tests and in `adtb`'s unit-test files
  (`tests.rs`, `tests/`) and `test_world`, by name:
  functions taking parameters whose name begins or ends with an `open`
  form, closures bound to an `open` form, and `fn engine`
  where it opens the engine. A helper under another name is not
  counted. The counts only fall.

`adtb_testkit`:

```text
crash::crash_loop(&mut sim, seed, faults, Rounds::new(count, base, span),
                  workload: FnMut(&mut Round), recovered: FnMut(SimRuntime, &Ledger) -> T)
  -> Crashes<T>                                // T: Reopened (adtb_sim::Recovered)
Crashes::{rounds() -> &[Checked<T>], ledger(), allowed() -> (round, &Violation)..., crashed()}
Checked::{crashed(), allowed() -> &[Violation], reopened() -> &T}
Round::crash(body) -> bool; Round::crash_after_setup(setup, body: FnOnce(rt, T)) -> bool
Round::{seed, index, ledger, sim}
Reopened::{allows(&Violation), settle(&Ledger), last()}
process::{run(&mut sim, body) -> T, once(seed, body) -> T, finished(&mut sim, body),
         switching(name, seeds, body)}
load::{Session, load(&session, &schema, &rows, Running) -> Option<Txn>,
       running(&session, &schema, &rows) -> Txn, rows_of(to, from, &rows),
       relation_of(to, from, rel), staged(&mut to, from),
       made_once(&MADE, decls, &rows, make) -> Files,
       convert(&schema, &ty, &value) -> V}    // V: Textual, through print and parse
damage::DataFile::{new(name, page_size), range(page), bytes, page, page_mut,
                   flip(files, page, at), zero, replace, truncate, extend, cut}
                                             // page: impl Into<u64>, a Pid among them
```

`adtb::test_world::{open, api}`, under `cfg(test)` and the feature `testing`, re-exported by
`adtb_simkit`, and `adtb_simkit::load`:

```text
open::{FILE, options(workers), open, opened}
load::{open(rt, decls), open_with(rt, decls, &OpenOptions),
       rows_with_noise(&db, &schema, &rows) -> AdHocTransaction,
       committed_noise(&db, &schema, &rows), running_noise(&db, &schema, &rows),
       files(decls, &schema, &rows, &OpenOptions)}
api::{printed, sorted, result, query, results, last, failure, is_invalid,
      in_txn_results, in_txn, task, task_rows, task_bound, damaged_dump_part}
```

`adtb`'s `test_world`, under `cfg(test)` but `open`, `api` and `quarantine`:

```text
PAGE, NAME, options(pool_frames), reopen(rt, &Options) -> Result<Pager, OpenError>
fixture::Storage::{create(rt, &Options), reopen(rt, &Layout), layout,
                   commit_log, large, heap, index, tree, pager, split, parts, verify}
fixture::Parts::{new, verify}                // a world a test keeps in its own fields
recovery::verify_after_crash(&pager, &inventory)
rows::{row_type, key_of, pair, replay, Op, Rows, Live}
grants::{catalog_relation, deploy_fields, create_role, deployment_grant,
         DeploymentRow, deployment_row}      // catalog rows of grants and roles
quarantine::{app_db, seed, real_lists, churn_lists, ...}
                                             // the database of the quarantine tests
write_path::{write_files(&fixture), sim(seed, config, &fixture)}
write_path::WritePath::{of(rt, &fixture, pool), loaded(rt, &fixture, pool), reopen(rt, pool),
                        db, schema, program, into_db, ty, prepare}
finished                                     // adtb_testkit::process::finished
```

Postconditions of `crash_loop`:

- Each round runs the workload, which crashes its process through
  `Round::crash` (under `faults`, at `crash_after(seed, round, base,
  span)` from the run's start), through `Round::crash_after_setup` (the
  same, counted from when `setup` returns, so no crash falls in
  `setup`), or ends its run another way through `Round::sim`. The loop
  then runs `recovered` as a process under no faults, with `faults`'s
  sector and atomic unit, and fails, naming the seed and round, unless
  it finishes.
- Every round runs `adtb_sim::check` of what `recovered` returns
  against the loop's ledger, which the workloads of every round record
  their commits in. A violation the reopened database's `allows` does
  not accept fails the loop, naming the seed and round; one it accepts
  is returned with the round, and `Crashes::allowed` lists them all. The check covers `verify`: it holds the
  reopened database's findings. No round skips the check.
- After a passing check the reopened database settles the commits in
  doubt, by default acknowledging those it reports committed and
  aborting the rest, so a later round's check holds them to that fate.
- The loop ends after `count` rounds, or after the first round whose
  reopened database is `last`.

Postconditions of the opens: `open` opens the database in a file of
the simulated device through `Database::open_in`, and `opened` fails
naming the file where `open` returns an error; `options(workers)`
creates the database when it does not exist. `reopen` opens a pager
over its file, recovering it from its log.

Postconditions of `load`:

- `open` opens, through `open::opened`, the database whose first
  migration adds module `app` with the declarations given.
- `committed_noise` loads the rows of a reference database by relation
  module and name, in interactive transactions, holding a read-only
  transaction begun before its first write until its last ends. After
  it each row is the one version of its key a later snapshot sees, and
  the file holds, hidden from that snapshot, the row's earlier value
  and its deleted copy, each committed and deleted by a committed
  transaction, and its aborted copy unless a later write pruned that
  version from a full page. Where a field outside the key is text or an
  instant, the earlier value and the copies differ from the row and
  from one another; otherwise the copies are the row and there is no
  earlier value.
- `running_noise` begins a transaction that replaces each row that has
  an earlier value by a running copy, distinct from the others, and
  deletes each other row, and answers it not ended. Its writes may
  prune committed noise versions from the full pages they reach.
- `rows_with_noise` runs both under one held read-only transaction, so
  every committed noise version is in the file when it returns.
- Each value a session writes is the reference value converted by
  `convert`: printed in `adtb_lang::textual`'s form for its type and
  read back.
- `files` answers a simulator's files after `committed_noise` in a
  database opened with the options given, which start no background
  vacuum, made once per thread for each declarations and rows.
- `WritePath` builds the write path over a file the engine's catalog
  created, migrated and loaded as `committed_noise` loads, with the
  catalog's bindings and counters. It is for the tests of the write
  path's own contract, which drive statements one change set at a
  time. `write_files` answers the simulator's files after that load,
  made once per thread for each declarations and rows, `sim` a
  simulator holding them, and `WritePath::loaded` opens them.

Postconditions of `Storage`:

- `create` makes the file and no structure. Each structure made after
  takes the next owner id of one counter, from 1, so no two structures
  of a world share an owner.
- `layout` answers where each structure lies, as a value that outlives
  the process. `reopen` of it answers a world holding the same
  structures, under the same owners and roots, in the order `create`'s
  world made them.
- `verify`, and `Parts::verify` over the same structures held
  elsewhere, run `verify` over every structure of the world, heap `i`
  as constructor `i` of one sum that every index ranges over, and
  answer what it finds but a leaked page and what the mend pass mends.

Postconditions of `DataFile`: a page's bytes are the page-size run at
its id in the data file ([storage.md §1](storage.md#1-the-file));
`flip(files, pid, at)` inverts byte `at` of the page's body, the bytes
past its header ([storage.md §2.1](storage.md#21-page-header)), and
fails unless `at` lies inside the body. `truncate` keeps the first
`pages` pages, `extend` adds zero pages up to `pages`, `cut` keeps the
first bytes.

Not promised: which damage the engine detects, that a change yields a
given `Damage` on read, or a log segment's layout, which byte damage
does not address.

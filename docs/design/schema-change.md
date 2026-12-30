# Schema changes

Evolution applies schema operators ([../spec/evolution.md](../spec/evolution.md))
as writes. The catalog stores the result and the planner replans
against it.

## 1. The catalog is data

The catalog is a set of relations in the engine's own model, read by
the query language and written by ordinary transactions
([../spec/catalog.md](../spec/catalog.md)).

Invariant: every transaction sees the catalog of its snapshot, so a
schema change is a write like any other.

A schema operator runs in a transaction and commits or rolls back with
the data writes beside it.

Every relation of the `catalog` and `sys` modules, and every relation
a migration declares, is stored as one heap per constructor, with an
index for its key and for each of its uniques and indexes. The file
header names the catalog's root page
([storage.md §1.2](storage.md#12-file-header)), and the root page names
the commit log's root and the heap that holds the root of every other
heap and index, the order key of every constructor of a declared sum
and the text of every migration.

```text
Catalog::create(rt, &pager) -> Result<(Catalog, Transactions), Error>
Catalog::open(rt, &pager)   -> Result<(Catalog, Transactions, Reading), Error>
catalog.migrate(&pager, &txns, text) -> Result<(), Error>
catalog.rows(&pager, &txns, &snapshot, relation) -> Result<[(ctor, row)], PageError>
catalog.schema() -> Schema
catalog.source() -> evolve::Source
catalog.order_keys() -> order key by constructor id
catalog.plan() -> plan::Catalog
catalog.inventory(&commit_log) -> verify::Inventory
catalog::declared(&schema, &source) -> rows by relation
catalog::applied(&schema, &source, applied) -> rows by relation
catalog::version_hash(&source) -> Hash
catalog.version_hash() -> VersionHash
```

Preconditions:

- `create` is given the pager of a new file with nothing allocated.
- `open` is given a recovered pager.

Postconditions:

- After `create` returns, the relations of `catalog` hold, as one
  committed transaction, the rows `declared` gives for the engine's
  own declarations: a row of `types`, `constructors`, `fields`,
  `relations` and `indexes` for each such object with a catalog id,
  keyed by that id; each index's constructor set in `index_ctors`; and
  every write state in `ctor_states` and `value_states`. Every other
  relation is empty.
- `create` sets the file header's catalog root before its transaction
  begins, and names the roots heap in the root page in the log batch of
  that transaction's commit record: the create's commit point. `open`
  of a file whose header names no catalog frees every page and creates
  the catalog again; `open` of one whose root page names no roots heap
  frees every page but the commit log's and the root page, and creates
  the catalog again with the same commit log, so no transaction id is
  assigned twice.
- `migrate` applies the migration numbered one past the source's
  version as one transaction. It maps the rows of every relation whose
  constructors, fields or indexes the migration changes through each
  operator in turn: a field kept by id keeps its value, a constructor of
  a value-level sum keeps its catalog id. It stores each such relation in
  new heaps and indexes, keeps every other relation's, writes the rows
  `declared` gives for the new version and deletes the ones it no longer
  gives, writes the row `applied` gives at the pager's wall-clock time,
  and returns once the migration is durable. It refuses a migration
  whose operators do not resolve (§4.1), that defines a function over a
  Wasm module, which the engine does not run yet, whose result has a constraint with
  no index-bounded incremental check, or whose data contradicts it: a
  removed constructor or relation that holds rows, a disabled
  constructor relation that holds rows, a unique or key that two mapped
  rows share. A refused migration changes nothing.
- Once `migrate` or `open` returns, no page of a structure the
  migration replaced, or created and did not commit, is allocated. A
  `migrate` that keeps every structure, after no change left
  unfinished, looks for no such page, so it meets no damage outside the
  pages it reads and writes.
- `declared` gives, beyond the rows of each object, a row of
  `functions` for each function and aggregate of the user modules,
  and for each migration of the log a row of `migration_ops` for each
  of its operators and of `migration_clauses` for each of their
  clauses, as `Source::resolved` gives them, `Operator` and
  `ClauseBody` constructors taking their catalog ids as tags. A
  function's hash is the BLAKE3-256 hash of the canonical token form of
  its body (of everything after `=`, for an aggregate), or of the
  declared version of a host function.
- `applied(schema, source, t)` gives the row of `migrations` for the
  last migration of `source`, applied at `t` microseconds since
  1970-01-01T00:00:00Z, and nothing for an empty log.
- `version_hash` returns the hash of the version `source` is at: 32
  zero bytes at version 0, and at version `n` the BLAKE3-256 hash of
  the hash at `n - 1` followed by migration `n`'s resolved operators
  in the wire value encoding. It fails with the first migration of the
  log that does not resolve, or the migration model's failure on it.
- `version_hash()` gives the hash of each version up to the catalog's
  as the `hash` of that version's row of `migrations`, which the
  migration that made the version wrote in the transaction that
  committed it, chained from the stored hash of the version before;
  version 0's is 32 zero bytes. It reads the rows on its first ask,
  and a failure to read them is that ask's error. No read recomputes a
  hash from the log; `verify` reports a stored hash that differs from
  `version_hash` of the log. A file's operator encoding is fixed once
  written; changing it needs a catalog version step.
- After a crash during `migrate`, `open` finds either the whole
  migration or none of it, and frees every page the migration
  allocated if it did not commit, or every page of the structures it
  replaced if it did. When a damaged page keeps it from
  finding those pages, `open` fails with that damage and frees none
  of them, and a later `open` over the mended page frees them all.
- `open` finds every heap and index from the file header alone, and
  the schema by folding the stored migrations from the empty schema.
  Heap ids and index order keys are those stored, never computed again.
- The `Reading` an `open` returns holds the rows of the roots heap as
  the open read them, and whether the open created the catalog.
  `deployed`, and the reads of the kept rows and of the history
  structures, take it and read the heap again only after a write to it,
  so a page of it damaged on the device after that read is met by the
  next read of the page.
- `open` fails with `Error::Corrupt` when a stored page or row does
  not read as the catalog writes it, and with `Error::Unaccepted`,
  naming the version, when a stored migration does not parse or apply
  under the running engine, or the source they fold to does not check.
- `program` returns the checked program of `source`, over the schema
  `schema` returns.
- `rows` returns the rows a snapshot sees.
- `plan` describes every relation: a heap for each constructor, no two
  with one heap id, and each index by its catalog id, the key index
  among them.
- `inventory` names every page the catalog allocated, so `verify` over
  it after `create`, `migrate` or `open` reports nothing.

Rulings: engine/catalog-relations, engine/transactional-ddl

### 1.1 Grant rows

`catalog::grants` holds two classes of row in one relation: a `Log`
row for each grant `Source::grants` holds, and a `Deployment` row for
each grant given by an ad hoc statement. Migrations write only `Log`
rows; deployment writes only `Deployment` rows. Both draw row ids from
one durable counter, the counter of `catalog::grants` on the page of
id counters that the write path also draws from.

```text
catalog.counters(&pager) -> Result<Pid, Error>
catalog.migrate(&pager, &txns, text) -> Result<(), Error>
catalog.replay(&pager, &txns, text) -> Result<[Dormant], Error>
catalog.record_grants(&pager, &txns) -> Result<[Dormant], Error>
Dormant { id, grantee, privilege, target }
LogGrant { role, privilege, grant_option, row, dormant }
```

Preconditions:

- No `write::Database` holds the page of id counters while `counters`,
  `migrate`, `replay` or `record_grants` runs; each draws from that
  page directly. The engine calls them during open, before it builds
  the write path, and hands the write path the page `counters`
  returns.

Postconditions:

- `counters` returns the page of id counters the root page names.
  When it names none, `counters` allocates one, advances the counter
  of each relation whose single key field is generated by `sequence`
  past every key its key index holds, and names the page, durably,
  before it returns; a crash before the naming frees the page.
- A `Log` row is `{ id, kind: Log, privilege, target: Some t, grantee,
  grantor: "owner", grant_option, dormant }`. `privilege` is `read`,
  `insert`, `update`, `delete`, `retag` or `call`; `t` is the grant's
  target printed in its current names. An open tags each grant of the
  source with the id of the `Log` row equal to the row the grant
  prints; a stored `Log` row equal to no grant's is damage. A reader
  reads a `Log` row as the grant whose `LogGrant::row` is its id, or,
  after an open that writes nothing and so tags no grant, as the grant
  whose printed row it equals; a row no grant records is `Broken`. A `Deployment` row on a relation
  stores its target as text, which a reader parses to the ids it names
  in the schema it reads; a text that does not parse is damage.
- `migrate` and `replay` first call `record_grants` when a grant of
  the source has no row. They then write, in the migration's
  transaction, a `Log` row for each grant the migration adds, update
  the row of each grant whose privilege, names or grant option it
  changes, and delete the row of each grant it removes. A grant an
  operator keeps (a rename, a carry, a change of grant option) keeps
  its row id, held as `LogGrant::row`; a grant the migration adds, or
  a revert puts back, takes a new id. Each row's `dormant` is its
  grant's `LogGrant::dormant`. They change no `Deployment` row.
- A row id is drawn from the counter with a floor one past the largest
  id of the relation in the drawing transaction's snapshot. A refused
  migration may have drawn ids and writes no row; no id is drawn
  twice, across any number of opens and crashes.
- `migrate` refuses, changing nothing, a migration with a grant
  operator naming a role `catalog::roles` does not hold in the
  migration's snapshot, whether the grant is new or merges into a held
  one, and one that puts back an active grant of such a role. A revoke
  may name a missing role. `replay` applies the migration and makes
  dormant every grant whose role is missing, and returns each grant it
  made dormant.
- Since roles exist only once the engine is open, and the schema owner
  is created after the first open's migrations, a new database refuses
  a log that grants to any role; a deployment opens the file, creates
  the roles, then opens it with the grants.
- `replay` stays as the entry point a restore uses to fold a log onto
  a new file, keeping grants to roles it lacks as dormant rows; the
  engine's open does not call it.
- `record_grants` writes, as one durable transaction, a `Log` row for
  each grant of the source that has none, dormant when its role does
  not exist, and returns the dormant ones. It writes nothing when every
  grant has a row.
- `open` gives each grant of the source the id of the `Log` row whose
  grantee, privilege, target and grant option it projects to; a grant
  with no such row has no id. It fails with `Error::Corrupt` when a
  `Log` row matches no grant.
- Dormancy is grant state of `Source`, outside the version hash, so
  the language's paths carry it. A grant operator naming a held
  privilege clears it; an unlisted grant whose frozen field set differs
  is another privilege and leaves the dormant entry as it is. When
  pruning merges entries, the merged entry is active if any of them is
  and keeps an active entry's row. A grant option held only while
  dormant never becomes active: a merge takes the option of its active
  entries only, and the grant that clears dormancy gives the entry its
  own option. Every inverse restores it exactly:
  reverting a revoke puts the grant back as dormant as it was, and
  reverting the regrant that cleared it makes the row dormant again.
  Creating a role changes no dormant row.
- Each role whose grants `replay` or `record_grants` made dormant is
  recorded with the version in the roots heap, in the same transaction;
  `open` makes every grant of that role dormant once the migration of
  that version folds, so the source of every version, and every
  revert, sees the dormancy it had.

## 2. Staged states

Operators that need intermediate states pass through them as staged
states, each compatible with the last
([../spec/evolution.md §3.4](../spec/evolution.md#34-staged-changes)):

| Object | States |
| --- | --- |
| constructor added by `add constructor` | declared (readers can type it, no writes) then writable, then deprecated, then removed when empty; `disable` returns a writable constructor with no rows to declared |
| constructor of a value-level sum added by `add constructor` | the same states; while declared, no field of any relation stores a value of it |
| constructor created by `add type` | writable from the start |
| product of split, merge, nest or unnest | writable when every source constructor is writable |
| index | write-only, backfilled, readable |

The write state of each constructor is a row of `catalog::ctor_states`,
keyed by (relation variable, constructor).

Invariant: each state is committed and seen by every running
transaction before the next begins.

The user's transaction commits the first state; a background job runs
the rest and records its phase in the catalog.

Postconditions of a migration with staged jobs:

- The first state is one no query at version `n - 1` can observe; the
  migration is pending from its commit.
- The migration's schema version commits only when every staged job
  of the migration completes. The last state commits version `n`
  together with the logical effect of every operator of the migration
  and its `script` writes, computed at that commit's snapshot; only
  then is the migration appended to the log.
- A failed job discards the pending migration: the operator log is
  unchanged, the physical states the job committed are removed, the
  report names the operator and the rows that caused the failure, and
  no inverse operators are appended.
- Every check the migration's operators made when they applied reruns
  at the commit of its last staged job, and a failure discards the
  pending migration as a failed job does.

An embedded open applies its migrations before it serves a call and
runs every staged job of a migration inside that migration's one
transaction, so the first and last states commit together: the
migration is never pending while another transaction can run,
`MigrationInProgress` never arises, and `sys::jobs` never holds a row
for it. A crash before that commit leaves the file at version `n - 1`,
and the next open applies the migration again.

A host function must be bound before any staged job or plan needs it
([../spec/embedding.md §10](../spec/embedding.md#10-host-functions)).

Registered queries pinned to an older schema version keep running
through translation by the operators' inverses while the staged change
rolls out ([../spec/evolution.md §7](../spec/evolution.md#7-version-translation)).

A query `q` registered at version `n` and called at version `m` is
translated once into a query `q'` over `Σ_m`. Postcondition: the
translation is correct when `⟦q'⟧_{Σ_m}(D_m) = ⟦q⟧^{n}(D_m)` for every
valid `D_m`, with `⟦q⟧^{n}` as
[../spec/semantics.md §9.6](../spec/semantics.md#96-version-translation)
defines it.

Registered queries are rechecked by the subsystem that registers them,
not by `Catalog::migrate`, over these calls:

```text
catalog::source_at(source, v) -> Option<Source>
catalog::stale(source, now, &reader) -> Result<Option<ctor>, Error>
catalog.committed_rows(&pager, &txns, relation) -> [(ctor, row)]
catalog.deploy(&pager, &txns, &[Rewrite { relation, deleted, inserted }]) -> Result<(), Error>
```

Preconditions:

- Every relation `deploy` writes is deployment state, such as
  `catalog::bundles` and `catalog::registered`, whose rows no migration
  writes, or `catalog::grants`, where it deletes and inserts only
  `Deployment` rows (§1.1); every row it deletes is a row the latest
  commit holds.

Postconditions:

- `source_at(source, v)` returns the source of version `v` of the log
  `source` holds, `None` for version 0 and for a version past
  `source`'s.
- `stale(source, now, reader)`, with `now` the schema of `source`,
  returns a constructor, written `r.C` for a constructor relation or
  `T.C` for a value-level sum, whose write state in `now` is not
  `Declared`, absent at the reader's version, and that the reader
  would read under the rules by which a live reader blocks its `enable`
  (§2.1); `None` when there is none. It refuses a reader `register`
  refuses for its version or ids.
- `committed_rows` returns the rows of the relation the latest commit
  holds.
- `deploy` deletes and inserts its rows as one transaction and returns
  once that transaction is durable.

Obligations of the registrant, for every bundle it serves:

- It checks each query and transaction at the bundle's pinned version,
  the source `source_at` returns, and refuses the bundle when the
  pinned hash differs from the hash `version_hash()` gives for the
  pinned version or when `stale` names a constructor.
- A live bundle is a reader of the catalog (`Catalog::register`)
  whenever `migrate` runs, except one the running open recorded and has
  not yet registered, and it is released once the bundle is retired,
  superseded or expired.
- A call of a bundle pinned at `v` while the catalog is at `m > v`
  runs only through a translation of the callable from `v` to `m`; a
  callable with no translation is refused `Untranslatable` and never
  runs over `Σ_m` as checked at `v`.

### 2.1 Readers

The catalog holds its live readers, each a `catalog::Reader`: a
bundle, its pinned version, whether it hides new constructors, the
relations it ranges over whole, the references it follows, each with
the field that holds the key, if one does, and the named sets its type
covers, the fields it reads and the constructor relations it can write
into, each by its catalog id at its version. Ranging over a relation reads none of its fields: a
reader that returns, compares or passes on whole rows states each of
their fields as read. A delete writes into no constructor, since a
deprecated constructor's rows can still be deleted.
`Catalog::register` records one and `Catalog::release`
releases it. Whoever registers bundles states their readers through
these calls; the catalog derives nothing from `catalog::bundles`.

Preconditions of `Catalog::register`: the reader's version is one the
log holds, and every id it reads or writes names an object of that
version. Later renames do not change what a reader reads; a field
dropped and added again under its name is another field.

Postconditions of `Catalog::migrate` with live readers:

- A migration whose operators enable, deprecate or disable a
  constructor, a `revert` included, in a way a live reader blocks under
  [../spec/evolution.md §4.3 and §8](../spec/evolution.md#8-readers-first)
  is refused, changing nothing; each reason names the blocking bundle. A
  reference a field holds is judged by the type the field has after the
  migration, and by the sets where the field is gone or none holds it.
- A migration whose operators drop a constraint or check, a `revert`
  of its `add` included, whose object exists at a live reader's version
  applies and produces its version, and the drop is pending:
  `Catalog::pending_drops` lists it with the bundles holding it.
  Validation and admission of every later migration run against the
  schema that keeps each pending-dropped object, carried by the later
  operators; a migration that leaves one without an image is refused,
  naming it. After each migration of its fold that schema takes the version's log
  and gives each index and constraint the migration made, and the version has too, the version's id
  (`Source::numbered_as`), whatever ids its own operators took, so the structures of
  both are one set by id and a `revert` finds what it names. A pending-dropped unique
  stands in for one like it that a later migration adds: that one's own index is built as the
  drop takes effect.
- A migration that drops a unique a live reader's version holds is
  refused, naming the bundle.

Postcondition of `Catalog::release`: every pending drop whose last
holder the released bundle was takes effect, durably.

The pending drops are durable: a migration that makes a drop pending
commits it with its holders, and a release commits before it returns.
`Catalog::open` starts with no readers and with the pending drops the
file holds. `Catalog::settle` derives the holders from the live readers,
whatever the file holds and whenever each was registered: a reader holds
the last drop, after its version, of each object that its version has and
the current one lacks, though it has a relation the object is over, some constructor of its rows
not taken out by a `remove constructor`. A drop left with no holder takes effect, durably. An object a
reader holds whose drop took effect is held again: its index is built and
its rows are checked by it, and by no other constraint. A reader for which that fails, as rows break the object,
is live no more, and `settle` returns why: the open latches its lease as
expired and keeps a finding naming it. A database that is not written
holds nothing again and latches such a lease for the open alone. An open fails for damage or a
refused read met as it holds an object again, and for no object it cannot hold. Whether a
registration finds its version's objects dropped is judged by the same pending drops, by
`Catalog::held_drops`, never by the ids the kept schema gives their images. The end of the
migrations of an open settles too, and so does that of a restore's replay, over the
bundles the dump pins.

A replay of a log, a restore's or a compaction's, judges no constraint, at a
migration or at an object it holds again: the rows come after the log. The restore
judges every constraint, those held included, once every row it writes is in:
those of user relations, of the bundles and the other deployment facts, and of the
audit.

Before it migrates, an embedded open supersedes the bundles of earlier
opens that it does not ship
([../spec/evolution.md §8.4](../spec/evolution.md#84-embedded-databases)),
registers as a reader, at its pin, each bundle it ships that was live
before it and each live bundle a role registered through a role
session, and settles. Only those hold a migration or a drop back; a
bundle the open records for the first time does not. The write path
an open binds is built from `Catalog::checking`: the version's schema
and program with every pending-dropped object kept.

### 2.2 Deployment facts

The roots heap holds, beside the catalog's own rows, the facts of
deployment the engine's registration keeps:

```text
catalog.deployed(&mut reading, &pager, &txns) -> Result<Deployed, Error>
catalog.deploy_with(&pager, &txns, &[Rewrite], &[Fact]) -> Result<(), Error>
catalog.deployment().insert(&pager, xid, &[Fact]) -> Result<(), Error>
Fact = Deployed | Family(family, role id) | Registered(bundle id, Mark)
Mark { role, origin: Open | Command, text }
```

Postconditions:

- `deployed` returns every fact the latest commit holds: whether the
  file records family owners, the owner of each family by role id, and
  the successful registration of each bundle by bundle id.
- `deploy_with` writes its rows and facts as one durable transaction,
  under the preconditions of `deploy`.
- `insert` writes its facts in transaction `xid` of the write path; they
  commit or abort with it. A crash before its commit leaves none.
- The catalog reads nothing into a fact and derives no fact from
  `catalog::bundles`. A file with these rows does not open under an
  engine that predates them.

Rulings: engine/online-states, engine/ddl-online-txn/staged-job, engine/pinned-version

## 3. Log records

Schema operators and stage transitions are log records
([storage.md §5.1](storage.md#51-records)), applied in log order with
the data on recovery and on replicas.

Invariant: a replica applies the operator that declares a constructor
before any row of it, and a stage transition before any change that
depends on it.

A migration whose operators need staged jobs writes the record naming
its schema version only when its last staged job completes; a failed
job discards the pending migration, and the operator log is unchanged.

Applying a migration writes the schema version; the transactions layer
serializes it against the transactions that ran at the previous version
([mvcc.md §8.2](mvcc.md#82-siread-locks)).

Rulings: repl/schema/in-log

## 4. The schema transition

`adtb-lang` provides the type-level transition of a migration
(`evolve.rs`): evolution hands it the schema before a migration and
the migration's text, and receives the schema after it or the reasons
it is refused. The checks of
[../spec/evolution.md §3.2](../spec/evolution.md#32-checks-at-apply)
that read data, bundles, leases or grants of roles are evolution's,
not this function's.

| Entry point | Returns |
| --- | --- |
| `Source::new(decls)` | the source of a schema declared directly, every constructor relation and value-level constructor `Enabled` at version 0 |
| `Source::migrate(m, text)` | the source after migration `m`, whose spans index `text`, numbered `version + 1` and appended to `log`; or a `Refusal` |
| `Source::check()` | the built `Schema` and its `Program` ([kernel.md](kernel.md)) |
| `Source::record(m, text, accepting)` | applies migration `m` as `migrate` does, or as `accept` does when `accepting`, each operator once, and returns the source after it with its `check()`, and a `Recorded`: the steps of each operator, each what it leaves, as a source or its schema, and the `RowMap`s that move rows beyond what each kept field and constructor carries by id, up to the first operator whose steps fail, and the operators as `Source::resolved` resolves them; or a `Refusal` |
| `Source::record_steps(m, text)` | applies migration `m` as `migrate` does, each operator once, without checking the result, and returns the steps of each operator as `Recorded` holds them; or a `Refusal` naming the operators that do not apply |
| `Source::expecting(module, ops)`, `Source::settled()` | prepare a source for the operators `ops` of one migration applied one at a time by `apply`, and end it |

A `Source` holds the declaration texts of every user module, the
modules that hold nothing, the installed extensions, the extension
packages `install` may read, the privileges log grants leave each role
holding, the write state
of each (relation variable, constructor) and of each value-level
(type, constructor) with the version that set it, the catalog id of
each object with the next id of each space, and the log of the
migrations applied to it with the source before each. `Source::new`
numbers its objects as `schema::build` does.

Preconditions of `migrate`:

- `m` parses as a migration file and its operators' spans index `text`.
- `self.check()` succeeds.

Postconditions of `migrate`:

- Each operator applies to the source the operators before it in `m`
  produce, where a `Key r` type may also name a relation variable that
  a later `add relation` of `m` adds. A refused operator leaves that
  source unchanged; the others still apply, so the `Refusal` names
  every failing operator, each at its span.
- On success the result checks: `result.check()` succeeds. Otherwise
  `Refusal.recheck` names every schema object of the result that fails
  to build or check, and `Refusal.result` is that result.
- The result's declarations are the operators' rewrite of the source's
  text. A declaration no operator touches keeps its text.
- Every object keeps its catalog id across the migration, a renamed
  one included. An object the migration creates takes the next id of
  its space, in the order its operators create objects, and an id is
  never given twice. A unique or index whose fields or constructors a
  split, merge, nest or unnest rewrites, and a field `move field`
  moves, is a new object.
- `result.schema()` carries the result's ids and write states
  ([kernel.md §6](kernel.md#6-the-schema-a-term-refers-to)).

Every operator resolves the names it writes in the migration's
module, or the module that qualifies them. Each row states what the
operator requires of the source before it, beyond its names resolving,
and what holds after it. "Its relations" are the relation variables
whose element type is the operator's type.

| Operator | Precondition | Postcondition |
| --- | --- | --- |
| `add module m` | `m` is not `prelude`, `catalog` or `sys` and is no module | `m` is a module with nothing in it |
| `drop module m` | `m` holds no declaration | `m` is no module |
| `install m "v" from "f"` | as `add module`; `packages` holds `f`, as the text of a module file without its `module` line, and each of its declarations checks | `m` is a module and an installed extension holding `f`'s declarations |
| `uninstall m` | `m` is installed; no declaration outside `m` names `m::` | `m` and its declarations are gone |
| `add type`, `add relation`, `add set`, `define fn`, `define aggregate`, `add constraint`, `add check`, `store` | the module exists and declares nothing of that kind and name; a relation name is unqualified; no type is named `Principal` past the first migration | the declaration is the text after the verb; a type's constructors are `Enabled` value-level; a relation's constructors take their value-level state, else `Enabled` |
| `redefine fn` | the function exists | its declaration is the new text |
| `drop type T` | no relation variable, field, function signature or body names `T` | `T` and its value-level states are gone |
| `drop relation r` | no field outside `r`'s own type references `r`; no body names `r` | `r`, its named sets and its states are gone |
| `drop fn`, `drop aggregate`, `drop constraint`, `drop check`, `unstore`, `drop set` | the object exists | it is gone; dependents are left to the recheck |
| `rename type`, `relation`, `set`, `constructor`, `field` | the new name is free in its scope: the module, the relation variable's constructors and sets, or the constructor and header; no type takes the name `Principal` past the first migration | every declaration that names the object names it by the new name, a punned field `{ f }` becoming `{ g: f }`; write states follow the name |
| `add constructor T.C` | `T` is a sum, a record included, not a newtype; `C` is no constructor of `T` and no named set of its relations; a `before`/`after` constructor exists; each `joins r.S` names a named set of one of its relations; each `arm` target has exactly one match whose scrutinee holds `C` at the new version | a record `T = { ... }` becomes `T = T { ... } \| C`; `C` is in `T` at its place; each joined set holds it; each arm ends its match; `C` is `Declared` in each of its relations and value-level |
| `remove constructor T.C` | `C` is `Deprecated` in each of its relations (value-level, when it has none) since an earlier migration; no reference type names a constructor set holding `C` but the whole sum; no named set is `C` alone; no check ranges over `C` alone | `C` is gone from `T`, every named set and listed scope; a unique, index or default over `C` alone is gone; constraints lose their arms for `C`; its states are gone |
| `enable`, `disable`, `deprecate` | `r.C` or `T.C` names one constructor, `r` a relation variable of a user module whichever module declares its type, `T` a type of a user module; `enable` meets one not `Enabled`; `disable` and `deprecate` meet one `Enabled` | its state is `Enabled`, `Declared` or `Deprecated` since this version |
| `split constructor T.C into ...` | the products are no constructors of `T`; the routing is a match over rows of `C`, exhaustive, reading only the row, each arm a product's value, omitted header fields carried; a unique or index over `C` alone with a field no product keeps has replacements stated; a relation variable of `T` holds a unique or index where one is stated; no check whose scope holds `C` reads, directly or through a function it calls, a field the products hold under different names, or under a name other than the one a constructor beside `C` in its scope holds it under, or one a route does not carry whole | the products replace `C` at its place; a scope over `C` alone moves to each product that keeps all its fields, under their new names, and the stated replacements are added; a check over `C` moves to the products with each field it reads renamed to the one name the routing carries it to whole; listed scopes, named sets and reference types over `C` list the products; arm clauses replace `C`'s arms; products take `C`'s states |
| `merge constructor T.(C \| D) into M` | `M` is no constructor of `T`; `M` has exactly one discriminator field; with `by`, the routing is as a split's and gives the discriminator as each row's constructor; without it, fields match by name and by type with a reference to a set holding every source naming `M` in their place; no source is `Deprecated`; no named set, scope or reference type holds some but not all sources; no check ranges over some but not all sources and a constructor outside them; each field a check over sources reads is carried whole to one field of `M` | `M` replaces the sources at the first one's place; a unique over sources becomes a unique over `M` on the discriminator and the fields the routing carries; sets, scopes and reference types holding all sources, `M`'s own fields among them, hold `M` in their place; a check over some but not all sources is a check on `M` matching on the discriminator, `true` for the other sources, with each field renamed to the one the routing carries it to; arm clauses replace the sources' arms; `M` is `Declared` where a source is, else `Enabled` |
| `nest constructor T.(C \| D) into N { f: S }` | `N` has one field, typed by a sum `S` whose constructors have the sources' names and fields; no source is `Deprecated`; scopes and reference types as for a merge | `N` replaces the sources; a scope over one source's field `g` becomes `f.C.g` in `N`; reference types holding all sources hold `N` in their place; states and arms as for a merge |
| `unnest constructor T.N` | `N` has one field of a sum with no header or parameters, whose constructor names are free in `T`; no check whose scope holds `N` reads that field; no default fills that field | `S`'s constructors replace `N`, as `S` writes them; a field `f.C.g` of a scope over `N` becomes `g` in `C`; a check over `N` ranges over the products in its place; states and arms as for a split |
| `add field T.C.f: U fill e` | `f` is no field of `C` or the header (of any constructor, for a header field); `e` checks at `U` over a row of `C`, reading only the row | `f: U` ends the field list |
| `drop field T.C.f` | the field exists | it is gone |
| `move field T.C.f to T fill e` | no other constructor has `f`; `e` is a match over the other constructors' rows at `f`'s type | `f` is a header field and gone from `C` |
| `move field T.f to T.(C \| D)` | `f` is a header field; no fill | each listed constructor has `f`; the header does not |
| `add unique`, `add index`, `add interval index` | none beyond its fields checking | the clause ends the relation's declaration |
| `drop unique`, `drop index` | a clause of that kind exists whose elements the checker resolves to the same trees, each name read as the object it names, and whose `in` names the same constructors and named sets, in any order | it is gone |
| `rekey relation r key (...) carry ...` | the carried fields are exactly the fields whose type holds `Key r` or `Key r.S`, directly or through the key of a relation it references, at any depth, except a field of `r`'s own type whose type holds it directly; at the end of the migration no field of `r`'s own type typed `Key r` lies outside the new key | `r`'s key clause is the new key, with no generator |
| `add default`, `drop default`, `add computed`, `redefine computed`, `drop computed` | the default or computed field exists, for a drop or redefine | the clause is added, replaced or gone |
| `grant`, `revoke` | each relation names a relation variable of a user module; each function a schema function; each listed field is a field of the header or of a selected constructor; no capability or bundle call privilege | `grants` holds each privilege of a `grant` for its role once, by the catalog ids of what it names, with the grant option when any grant of it gave one; a `read` or `update` without a field list holds the ids of the fields its constructors have now, marked unlisted; a `revoke` removes from the role each privilege it lists, and with no field list each unlisted one on the same target; the declarations are unchanged |
| `adopt tzdb` | none | the source is unchanged |
| `script w` | `w` checks as ad hoc text against the schema the operators before it produce | the source is unchanged |
| `revert n` | `n` is in the log and holds no `script`; no later migration names an object `n` creates; each inverse that adds a field the log holds no value for has a `fill` | the inverses of `n`'s operators, last first, apply as the table states, computed against the source before each; an added constructor goes with its arms, a removed one comes back at its place with its states and its constraints' arms, a split or merge is inverted when its routing binds or fixes every field and carries each binding whole and, for a split, routes some row to every product, else refused, a split naming each product no arm reaches |

After each operator, `grants` holds:

- No id of an object that is gone. A grant whose relation variable,
  set or function is gone, or whose constructor list is left empty, is
  gone.
- For each unlisted `read` or `update` on a whole relation variable,
  the fields of each constructor `add constructor` added since; on a
  named set, the fields of each constructor that joined the set since,
  as the constructor had them when added. A listed grant on a named
  set also holds each field of a joining constructor whose name it
  lists.
- Across a split, merge, nest or unnest, each grant covering a
  product's sources: the product, when it covers every source whose
  rows go to the product, with the product's fields that each such
  source's routing gives only by carrying whole a field the grant
  covers, the same fields from each source. A merge's discriminator,
  and the nesting field of a nest of several sources, is covered by a
  `read` grant, and by an `update` grant only when the role holds
  `retag` between every ordered pair of the sources. A nesting field is
  carried from every field of its source; each field of an unnested
  product is carried from the nesting field.
- Across a split or unnest, a `retag` grant whose two sides both cover
  the source, without the role holding `update` on every field of the
  source the routing reads: its targets as written, excepting every
  ordered pair of two products. The routing reads each field a pattern
  constrains, every field of the source and of the header when an arm
  has a guard, and the nesting field for an unnest. A guarded split so
  keeps a retag whole only for a role holding `update` on every field
  of the source and of the header. A constructor added later is
  covered as the targets cover it.
- Across any structural operator, each excepted pair of a `retag`
  grant with each replaced constructor replaced by every product it
  reaches, without a pair of a constructor with itself; a pair naming
  a removed constructor is gone.
- A `read` grant covering a split's or unnest's source covers each
  product, whether or not it covers the fields the routing reads.
- For `move field T.f to T.(C | D)`, each grant on `f` on the field of
  each listed constructor it covers instead.
- For `move field T.C.f to T fill e`, the header field on each grant
  on `C.f` for which `e` gives every other constructor the grant covers
  a field the grant covers, carried whole; no other grant holds it.
- After `revert n`, the grants each inverted operator found. Each
  operator's inverse first removes the grants the operator added,
  naming each object as it was after the operator, and after its
  structural inverse restores the grants the operator removed, an
  object the inverse makes again named by its new id.

A migration is refused while a structural operator leaves a grant
covering some but not all of a product's sources, or covering them
with different fields, or, for a nest, covering some but not all of
a source's fields, or while a merge or nest replaces sources that a
`retag` grant's excepted pairs tell apart (a constructor outside them
excepted with some of them but not all, in one direction), unless a later `grant` of the same migration
gives the same role the same kind of privilege on a target covering
the product. The refusal names the sources and the product.

A `revoke` of a retag removes each held retag with the same targets as
written, whatever pairs it excepts.

Preconditions of `apply` for the operators of one migration
applied one at a time: `expecting` was called with all of them on the
source before the first, and `settled` is called after the last before
the source is checked or migrated again.

Postconditions of the steps of each operator `Recorded` and `record_steps` hold:

- An operator other than `revert` is one step. A `revert` is a step
  per operator of each inverse, last first, and a step per other
  inverse, as the table states.
- Each step's `RowMap`s are stated against the source after the step
  before it, the first's against the source the operators before it
  leave; the last step's source is the source the operator leaves.
- Every object of a step's source has its catalog id, and an object
  keeps its id through every step that keeps it. An object a step adds
  takes the next id of its space; one the declarations hold with no
  id, such as an index a reference field implies once no clause covers
  it, takes it at the first build that holds it. The last step's ids
  are the result's.
- A step's schema may hold a `Key r` type whose `r` a later operator
  of the migration adds: its relation is `RelRef::Ahead(a)`, and
  `Schema::ahead_relation(a)` returns the module and name of `r`.
  `Schema::relations` does not hold it, `Schema::relation_of` refuses a
  read through it, and no row of the step holds a value of that type.
  A committed schema holds no such type, and `Committed::declared`
  panics on one.
- A `Fill` or `Route` is a `RowFn`: a normal query of one parameter,
  the row, checked and normalised against its `schema`, reading only
  the row, with `reads`, the read set of its checked term (§1.2 of
  [kernel.md](kernel.md#12-read-sets)). A `Fill`'s schema is the step's source before it; a
  `Route`'s is that schema with the products appended to the type, and
  its value is a constructor of that schema named as the product the
  row goes to, holding the header and the product's fields.
- `add field` gives a `Fill` of the field over the constructors that
  gain it; `move field` a `Copy` of the field for the constructors that
  keep it and, moving up, a `Fill` for the others; `split` and `merge`
  with `by` a `Route`; `merge` without `by` a `Merge` naming the
  discriminator; `nest` a `Nest`; `unnest` an `Unnest`; `rekey` a
  `Rekey`. Every other operator gives none.

Write states are the source's, not the catalog's: evolution writes
`catalog::ctor_states` and `catalog::value_states` from them. A
refusal of evolution's own checks (data, bundles, readers-first) is
evolution's to report.

### 4.1 Names of operands

The catalog writes each operand written in the language as a `Term`
([../spec/syntax.md §2.9](../spec/syntax.md#29-canonical-token-form)).
`adtb-lang` provides the resolution of its names and the spelling:

| Entry point | Returns |
| --- | --- |
| `Source::names()` | for each declaration `i`, the `Names` of file `i` of `Source::files()`, by span |
| `Logged::names()` | the `Names` of the migration's text, by span; or the operands whose names it cannot resolve |
| `canon::canonical_term(text, span, names)` | the canonical token form of the term at `span` of `text` |
| `Source::resolved(n)` | the operators of migration `n` of the log in ordinal order, each a `Resolved` with its `Clause`s; or the operators whose data the source lacks, or the operands whose names do not resolve |
| `Source::functions()` | every function and aggregate of the user modules: its id, module, name, signature as written, whether it is deterministic, and its `Code` |

Postconditions of `Source::names()` and `Logged::names()`:

- A `Names` holds, at the span of each identifier that names a type,
  constructor, named set, relation variable, function, aggregate,
  constraint or check, the module of the object it resolves to: the
  object it denotes where it is checked, a constructor resolved by its
  expected type included. A declared name resolves to the declaring
  module.
- `Logged::names()` resolves an operand written into a declaration
  (a declaration, a constructor, a field type, an arm, a unique or index
  field, a default, a computed field) as it resolves at the place its
  operator wrote it, in the source after the operator, or in the
  migration's result when that source does not build; the fields of a
  dropped unique or index as in the clause they match before the
  operator; a fill, a routing, a `script` write and a `revert` fill as
  their operator checks them; a grant or revoke target as its operator
  resolves it. The place of an operand never depends on its spelling,
  so an operand whose text recurs elsewhere resolves the same.

Precondition of `Source::resolved(n)`: the log holds migration `n`.

Postconditions of `Source::resolved(n)`:

- Every object an operator creates or names is its catalog id in the
  source after migration `n`; a unique or index an operator adds is the
  clause it appends to its relation.
- Every operand written in the language is its canonical token form,
  names resolved as `Logged::names()` resolves them: the declaration
  after the verb for `add type`, `add relation`, `define fn`,
  `define aggregate`, `add constraint` and `add check`, and the field
  list without its parentheses for `add unique` and `add index`.
- A named set has a `Member` clause for each constructor it lists, in
  order, and a unique or index written with `in r.C` one for each
  constructor of its scope. An added constructor has a `Joins` clause
  for each named set it joins. A merge or nest has a `Member` clause
  for each constructor it replaces, by its id before the migration, and
  a `move field` down one for each constructor it moves the field to.
  An `arm` clause is an `Arm` naming the function, constraint or
  computed field it extends and the arm from its pattern through its
  body; a split's `unique` and `index` clauses are `Replacement`s, each
  the next of the last indexes of the type's relation the migration
  gives new ids; a rekey has a `Carry` for each carried field and a
  revert a `Fill` for each fill, the field by its id after the
  migration. Clauses follow the operator's text in order, `Joins` and
  `Member` clauses before `Arm` clauses. No other operator has
  clauses.
- An operator that drops, renames or removes an object names it by its
  id in the schema before the migration, or, for a rename of an object
  the migration creates, in the schema after it; an operator that
  creates one names it by its id after the migration.
- A constructor definition operand (`add constructor`, the products of
  `split`, the result of `merge` and `nest`) is the definition from its
  name through its record's braces; `add field`'s is the field from its
  name through its type; a fill or routing is its expression or its
  arms from the first pattern to the last body; `rekey`'s is its key
  fields.
- `add default` names the first default its clause creates, in
  constructor order, and the field that default fills; `value` is
  everything after the `=`. A computed field operator's `decl` is the
  field from its name through its expression. A grant's or revoke's
  `privileges` is its privilege list, from the token after the verb to
  the token before `to` or `from`.
- `install` holds the package's contents and `adopt tzdb` the
  release's data, each read from `Source::packages` by the file it
  names; the catalog stores their BLAKE3-256 hashes. An `adopt tzdb`
  whose file `Source::packages` lacks is refused at its span.
- The result depends on the migration's tokens and names, not its
  whitespace or comments.

Postconditions of `Source::functions()`:

- A function written in the language has `Code::Language` with its
  body as written and in canonical token form; an aggregate has
  `Code::Aggregate` with everything after the `=` of its declaration;
  `wasm` and `host` bodies give their module and export, or their
  symbol and version.
- `Code::same` is the only comparison of two codes: language and
  aggregate codes are the same when both their texts are equal, host
  codes when their symbol and version are. Two Wasm codes are never
  the same, since the source holds no hash of a module's bytes.
- A function is deterministic when it is not a host function declared
  without `deterministic` and every function it names, transitively,
  is deterministic; an aggregate when every function it names is.
  A cycle of functions that names nothing nondeterministic is
  deterministic.
- The canonical form depends on the body's tokens and names, not its
  whitespace or comments.

Postcondition of `canonical_term`: a name with a module is spelled
`module::name`, a qualifier written before it dropped; a name of the
prelude, and every other token, as the canonical token form states.
Precondition: `span` lies on token boundaries and `names` resolves
every name in it. Debug builds panic on a type, constructor or named
set name that `names` does not resolve.

# adtb design

This directory states the contracts between the subsystems of the
reference implementation. The specification in [../spec/](../spec/README.md)
states what users and clients observe; this directory states what one
subsystem provides to another and what the other may rely on.

## 1. Tiers

The project's documentation has three tiers.

The first tier is [../spec/](../spec/README.md). It is normative and
states the behaviour users and clients observe: what a query means,
what a commit guarantees, what an error carries, what the wire and the
in-process API accept.

The second tier is this directory. It states the contracts between
subsystems, meaning crates and major components, which only other
subsystems observe. A subsystem may rely on what its counterpart's
design file states, and on nothing else of it. A user cannot observe a
second-tier fact except through its first-tier consequences.

The third tier is what stays inside one subsystem. It lives with the
code. Until the code exists, third-tier notes sit at the end of the
relevant design file under the heading "Notes for the implementation".
They are not binding: the subsystem may change them without telling
anyone.

"Must" in a design file marks an obligation of the side that provides
the contract. A precondition is what the caller must establish; a
postcondition or an invariant is what the caller may rely on.

## 2. Shape of the engine

The engine is a database engine of its own, not a layer over another
database or a key-value store. It owns its pager, its heap and index
formats, its log and its buffer pool. Its core is a library linked into
an application; the server of [../spec/wire.md](../spec/wire.md) is a
client of that library.

The engine targets an application database inside one process, with
many short transactions, and data many times larger than memory on one
node. Linux is the tuned platform; the I/O layer has portable backends
so the library embeds on other systems with slower paths
([runtime.md §2](runtime.md#2-io-interface)).

Rulings: substrate/new-engine, encoding/native, engine/guarantees-only, engine/own-pager, engine/embedded-server, project/workload/embedded-oltp, project/scale/out-of-core, buffer/platform/linux-first

## 3. Crates and boundaries

The implementation is split into crates where a part has different
dependencies, consumers or stability promises, or where a cut keeps an
edit from rebuilding what does not depend on it. Each crate's unit
tests live in it:

| Crate | Contents | Depends on |
| --- | --- | --- |
| `adtb-lang` | Lexer, parser, type checker, exhaustiveness, desugaring to the kernel, the textual value syntax ([kernel.md §9](kernel.md#9-textual-syntax)); no I/O | standard library, Unicode normalisation and regular expression syntax |
| `adtb-file` | The map of a row type to the columns of a file, the reader of CSV and NDJSON files and the writer of CSV by it, over any value type of the textual syntax, and the files a path names ([oracle.md §1](oracle.md#1-evaluation-contract)) | `adtb-lang`, `adtb-sys`, `blake3`, Unicode normalisation |
| `adtb-reference` | The reference interpreter ([oracle.md](oracle.md)) | `adtb-lang`, Unicode, collation, regular expression and zone tables |
| `adtb-sys` | Every `unsafe` block: page memory, direct I/O buffers, `io_uring`, atomic page reads, the CRC-32C instruction ([sys.md](sys.md)); the runtime interfaces: I/O, clock, threads, entropy ([runtime.md](runtime.md)) | `libc` and allowlisted system crates |
| `adtb-store` | The store: keys and their encoding, the file, its pages, log and recovery, transactions and the commit log, B-link trees ([storage.md](storage.md), [mvcc.md](mvcc.md), [indexes.md](indexes.md)), over the I/O interface of [runtime.md](runtime.md); its `testing` feature adds the pager and transaction probes and the pager test world | `adtb-lang`, `adtb-sys`, the hashing, sealing and key derivation crates, Unicode normalisation and the zone tables; its unit tests run over `adtb-sim` and `adtb-testkit` |
| `adtb-heap` | Heaps of row versions, their history and vacuum, structural verification ([mvcc.md](mvcc.md), [verify.md](verify.md)); its `testing` feature adds the component test world; the tests that need no private item of it are in the `storage` binary of `adtb-sim` | `adtb-store`, `adtb-lang`, `adtb-sys`; its unit tests as `adtb-store`'s |
| `adtb-exec` | Physical plans, batches and the executor ([execution.md](execution.md)) | `adtb-heap`, `adtb-store`, `adtb-lang`, `adtb-sys`, the collation, segmentation, case mapping and zone tables; its unit tests as `adtb-store`'s |
| `adtb` | The engine: catalog, write path, constraint and view maintenance, the in-process API; it re-exports what callers name of the crates below it | `adtb-exec`, `adtb-heap`, `adtb-store`, `adtb-lang`, `adtb-file`, `adtb-sys`, `adtb-wire`; `testing` only the `scripts` feature of `adtb-conformance` and the tests of `adtb-sim`, `adtb-testkit` and `adtb-shell` enable, and it exists in its own unit tests, turning on the `testing` feature of each crate below; its unit tests run over `adtb-sim` and `adtb-testkit` |
| `adtb-sim` | Simulated storage, clock, randomness and scheduler, fault injection ([runtime.md §5](runtime.md#5-simulated-storage)), a simulated network ([runtime.md §5.1](runtime.md#51-simulated-network)), and the tests that run the engine and the server over them; only tests and the `adtb-conformance` runner depend on it | `adtb-sys`; its tests `adtb`, `adtb-heap`, `adtb-store`, `adtb-server`, `adtb-client` and `adtb-wire` |
| `adtb-testkit` | The helpers the tests share that name no engine type: fixtures, generators and sweep sizes, crash loop, failure searches, byte damage ([testing.md §5](testing.md#5-harness)), and the isolation checker over list-append histories with its scripted anomaly scenarios ([runtime.md §6](runtime.md#6-isolation-histories)); its module `script` reads conformance files and engine scripts: directives, bodies and rows, the conformance directive table, and the walk of a corpus directory. Only tests, `adtb`'s unit tests among them, and the `adtb-conformance` runner depend on it, and it never depends on `adtb` | `adtb-sim`, `adtb-sys`, `adtb-lang`, with its `testing` feature under its own `testing`, `adtb-reference` |
| `adtb-simkit` | The helpers the simulator's test binaries share that name the engine, the loading of rows and the isolation workload among them; only tests and the `adtb-conformance` runner depend on it | `adtb`, `adtb-sim`, `adtb-lang`, `adtb-reference`, `adtb-testkit` |
| `adtb-conformance` | The snapshot runner: the conformance files of the script format of [../spec/conformance.md](../spec/conformance.md) on the reference and the engine, the engine scripts of `crates/adtb-sim/scripts/` on the engine under its `scripts` feature, and the probe of one text; the suite itself is `conformance/` at the root, one directory per spec part | `adtb-lang`, `adtb-file`, `adtb-reference`, `adtb-sys`, `adtb-testkit`, `adtb`, `adtb-sim`; under `scripts` `adtb` and `adtb-testkit` with `testing` and `adtb-simkit` |
| `adtb-wire` | The frames, primitives, message reassembly, message bodies and value codec of the wire protocol of [../spec/wire.md](../spec/wire.md): types as result descriptors, values encoded and decoded at them; both sides of SCRAM-SHA-256, and what the server and its clients read of a certificate; the server, its clients and the engine's wire encodings depend on it, and it depends on no engine crate | `hmac`, `pbkdf2`, `sha2`, Unicode normalisation |
| `adtb-server` | The server of the wire protocol over `adtb` ([server.md](server.md)): its listeners, its connections on the engine's workers, TLS and authentication | `adtb`, `adtb-sys`, `adtb-wire`, `rustls` |
| `adtb-client` | The Rust client of the wire protocol over the runtime's socket ops: TLS, the handshake, calls, transactions and request numbers | `adtb-sys`, `adtb-wire`, `rustls` |
| `adtb-shell` | The `adtb` binary: the shell over a file or a server, `adtb serve`, `adtb describe`, and the commands over a file, `verify`, `backup`, `ledger` and `audit` among them | `adtb`, `adtb-client`, `adtb-lang`, `adtb-server`, `adtb-sys`, `adtb-wire`, `clap`, `jiff`, `zeroize` |
| `adtb-heap-cap` | The allocator that aborts a test process past its cap of live heap; only test binaries, the programs a test build makes and the `adtb-conformance` runner under its `test-heap-cap` feature link it | `libc` |
| `adtb-tree-sitter` | The editor grammar of `tools/tree-sitter-adtb`, compiled, and the tests that compare it with `adtb-lang` | `tree-sitter-language`, a C compiler at build time; its tests `adtb-lang` and `adtb-testkit` |
| `adtb-codegen` | Rust code generation from a migration log and bundle files ([kernel.md §8](kernel.md#8-code-generators)) | `adtb-lang` |
| `adtb-codegen-tests` | The code generated from fixture schemas and bundles, compiled and called over the simulator, and the Rust examples of the user manual, each run as a test; one build script writes both | `adtb`, `adtb-codegen` at build time |

The engine's layers are the crates `adtb-store`, `adtb-heap`,
`adtb-exec` and `adtb`, and modules inside them. Each boundary is a
contract with a design file of its own, whether a crate or a module
draws it.

| Boundary | Provider | Consumers | Design file | Entry point |
| --- | --- | --- | --- | --- |
| Typed kernel terms | `adtb-lang` | `adtb`, `adtb-reference`, code generators | [kernel.md](kernel.md) | `adtb_lang::kernel`: `Terms`, `Tm` |
| Textual value syntax | `adtb-lang` | `adtb`, `adtb-reference` | [kernel.md §9](kernel.md#9-textual-syntax) | `adtb_lang::textual` |
| File records | `adtb-file` | `adtb`, `adtb-conformance` | [oracle.md §1](oracle.md#1-evaluation-contract) | `adtb_file`: `scan`, `Flat`, `Writer` |
| Safe page memory and I/O buffers | `adtb-sys` | `adtb` | [sys.md](sys.md) | `adtb_sys::pages`: `PageMemory`; `adtb_sys::buf`: `AlignedBuf` |
| Paths confined to a root | `adtb-sys` | `adtb-file` | [sys.md](sys.md) | `adtb_sys::confined`: `Roots`, `Root` |
| I/O, time, threads, randomness | I/O backends, `adtb-sim` | `adtb` | [runtime.md](runtime.md) | `adtb_sys::runtime`: `Runtime`, `Io`; `adtb_sim`: `Sim`, `SimRuntime` |
| File, pages, log, recovery | pager and log | heaps, indexes, replication, backup, verify | [storage.md](storage.md) | `adtb_store::storage`: `Pager` |
| Structural verification | `verify` | catalog, maintenance commands, test harnesses | [verify.md](verify.md) | `adtb_heap::verify`: `Inventory`, `Problem` |
| Row versions and isolation | transactions | heaps, indexes, executor, vacuum | [mvcc.md](mvcc.md) | `adtb_store::mvcc`: `Transactions`, `Snapshot`, `Serializer` |
| Index entries and keys | indexes | heaps, transactions, planner | [indexes.md](indexes.md) | `adtb_store::btree`: `BTree`, `Index`; `adtb_store::key`: `Entry`, `KeySchema` |
| Physical plans and batches | planner | executor, catalog | [execution.md](execution.md) | `adtb_exec::plan`: `Plan`; `adtb_exec::batch`: `Schema`, `Column`; `adtb_exec::exec`: `Program` |
| Constraint and view maintenance | constraint and view compiler | transactions | [maintenance.md](maintenance.md) | `adtb::write`: `CheckPlan` |
| Staged schema changes | evolution | catalog, planner | [schema-change.md](schema-change.md) | `adtb_lang::evolve`: `State`; `adtb::catalog`: `Rewrite` |
| Log stream and replicas | primary | replicas, embedded replicas, backups | [replication.md](replication.md) | `adtb`: `Database`; `adtb_store::storage`: `Pager` |
| Commit positions of audit rows, the ledger | store, `adtb` | `adtb` | [audit.md](audit.md) | `adtb_store::mvcc`: `Transactions::commit_stamped` |
| Calls as tasks | `adtb` | `adtb-server` | [server.md](server.md) | `adtb`: `RoleAuthority`, `RoleSession`, `RoleBinding`, `Task` |
| Typed bundles | `adtb` | generated code | [server.md §4.5](server.md#45-typed-bundles) | `adtb::typed`: `BundleDef`, `Callable` |
| Descriptors and corpus traces | `adtb describe`, `adtb-conformance` | the TypeScript and Python SDKs | [sdk.md](sdk.md) | `adtb describe`, `cargo conformance --parity --export`, `--compare` |
| Histories and anomalies | test harnesses | `adtb-testkit` | [runtime.md §6](runtime.md#6-isolation-histories) | `adtb_testkit::isolation`: `check`, `run`, `Scenario` |
| The test oracle | `adtb-reference` | test harness, `adtb-conformance` | [oracle.md](oracle.md) | `adtb_reference`: `Interpreter`, `Value` |
| Engine observations for tests | `adtb` under the `testing` feature | the tests of `adtb-sim`, `adtb-testkit` and `adtb-shell` | [testing.md](testing.md) | `adtb::testing`: `Testing`, `Probe` |
| Crash loop, failure searches and byte damage | `adtb-testkit` | the tests of `adtb-sim` and `adtb` | [testing.md §5](testing.md#5-harness) | `adtb_testkit`: `crash::crash_loop`, `search`, `damage::DataFile` |
| Opens and rows | `adtb-simkit` | the tests of `adtb-sim` | [testing.md §5](testing.md#5-harness) | `adtb_simkit`: `open`, `load` |

Rulings: project/arch/crates/by-boundary-and-build

## 4. Errors

Errors split in two:

- Operating errors are values of `Result`: the disk refused a read,
  a page failed its checksum, a query exceeded its memory budget, a
  transaction hit a serialization failure. Each is handled, and those
  that reach a client are values of the error sums in
  [../spec/catalog.md §4](../spec/catalog.md#4-error-sums).
- A broken invariant is a bug in the engine. What it does depends on
  what the invariant is over:
  - An invariant over engine state (pages, the log, latches, heap and
    index layout, the stored catalog): the process crashes and the
    database recovers from the log.
  - A guarantee the checker makes about a submitted program (the types
    and normal forms that reach planning, evaluation and write
    evaluation): the statement fails with an internal error, its
    effects are discarded, the transaction stays open and the process
    keeps running. A client receives it as the `Internal` constructor
    of the statement error sum.

A failed write or `fdatasync` of the log or a page is in the second
class. It is not retried. The engine crashes and recovers from the log:
the failed pages are rebuilt from their last durable image plus replay
([storage.md §7](storage.md#7-recovery)).

```text
fn read_page(&mut self, pid: Pid) -> Result<PageRef, IoError>   // the disk said no
assert!(page.lsn() <= self.flushed_lsn);                        // the engine is wrong
```

A subsystem may rely on its counterpart never returning a value that
breaks the counterpart's stated invariants: such a state crashes the
process, or for a checker guarantee fails the statement, before it is
returned.

Every failure the write path returns has one class, decided by what
failed. The class decides whether the failure ends the transaction;
the reply a client receives follows from the failure and agrees with
the class as below.

| Class | Failures | Ends the transaction | Reply |
| --- | --- | --- | --- |
| Retry | a serialization failure; a file read twice in the transaction changed | yes | `Retry` with `Serialization` or `FileChanged` |
| Reject | a rejection of the statement (a violation, a fault, a user `fail`, a statement limit, a cancel or deadline, a denied privilege, a form the engine does not run, a refused constraint, a read of the past outside history or at another version, a closed engine); a missing host function; a spill file that fails | no | `Rejected` with its reason; `Fatal` `MissingFunction` for a missing host function, `Fatal` `Storage` for a spill file |
| Damage | a page that fails verification, a stored structure that does not decode, and the quarantine a page's damage sets | yes | `Fatal` `Storage`, or `Fatal` `Quarantined` once mapped to a mark |
| Transactions | a failure of the transactions layer: a damaged commit log or retention record, spent transaction ids, a closed pager | yes | `Rejected` `Closed` for a closed pager; else `Fatal` `Storage`, or `Fatal` `Quarantined` once the database is marked |
| Found | an index entry naming an unused slot, and the mark it sets on its index | no | `Fatal` `Quarantined` once its index is marked, else `Fatal` `Storage` |
| Refused | a quarantine mark refused the call | no | `Fatal` `Quarantined` |
| Checker | a broken checker guarantee | no | `Rejected` `Internal` |
| Suspended | a statement of a call that suspends must wait for another transaction, the vacuum lock or a safe snapshot | no | none: the call suspends and reruns; a write keeps its transaction, a read with commands begins a new one |

Mapping a failure to the marks its damage sets keeps its class's
answer to whether it ends the transaction.

Rulings: project/arch/errors/fatal-split,
project/arch/errors/checker-guarantee/fail-statement,
buffer/fsync-fail/panic-replay

## 5. Glossary

| Term | Meaning |
| --- | --- |
| constructor id | The number of a declared constructor of a type, as [../spec/wire.md §4.3](../spec/wire.md#43-records-and-sums) assigns it. |
| heap | The pages holding every row version of one constructor relation, keyed by (relation variable, constructor id). Two relation variables of one type have separate heaps. |
| heap id | The number of one heap, current or history ([mvcc.md §10](mvcc.md#10-reclamation)), assigned when the heap is created and never reused. |
| TID | The address of a row version within its heap: a page id and a slot ([mvcc.md §2](mvcc.md#2-tids)). |
| constructor-set index | A B-link tree or hash index over the rows of a set of constructors of one relation variable ([indexes.md](indexes.md)). |
| entry | An index element `(key, ctor, tid)`. |
| key index | The constructor-set index over every constructor of a sum that covers the sum's key. |
| xid | A 64-bit transaction id, never reused. |
| LSN | A byte position in the redo log. |
| commit position | A `Position { epoch, lsn, history }`: the primary epoch, the LSN of a transaction's commit record and the life of the log that holds it. |
| sum | A relation variable with all its constructor heaps and indexes. |

## 6. Running example

Examples use the running schema of
[../spec/README.md](../spec/README.md#conventions) at version 12, after
`Apple` is added and enabled. The engine sees it as one sum `Identity`
with three constructor heaps, `identities.EmailPass`,
`identities.Google` and `identities.Apple`, and three constructor-set
indexes:

```adt
relation identities : Identity
  key id generate uuidv7       -- index over {EmailPass, Google, Apple}
  unique (email) in EmailPass  -- index over {EmailPass}
  unique (gid) in Google       -- index over {Google}
  index (user)                 -- local extension: index over {EmailPass, Google, Apple}
```

## 7. Files

- [kernel.md](kernel.md): the typed kernel terms `adtb-lang` hands to the engine, the reference interpreter and code generators, and the textual value syntax over either's values.
- [sys.md](sys.md): the safe types `adtb-sys` exposes and the unsafe invariants behind them.
- [runtime.md](runtime.md): the I/O interface, the worker loop, time, threads, randomness, and the faults simulated storage injects.
- [storage.md](storage.md): the file, pages, log records and blocks, write-ahead rules, checkpoints, recovery, encryption sealing and format versions.
- [mvcc.md](mvcc.md): heaps per constructor, version headers, the commit log, chains, retag, uniqueness checks, SIREAD locks, the watermark and reclamation.
- [indexes.md](indexes.md): index entries, key encoding, order keys, hashing, indexes on sum fields, hash indexes and index builds.
- [execution.md](execution.md): physical plans, batch layouts for sums, routing and fusion, pruning, stored plans and replanning.
- [maintenance.md](maintenance.md): delta queries for constraints and stored views, derivation counts and commutative increments.
- [schema-change.md](schema-change.md): staged schema jobs, constructor and index states, rechecks and host function binding.
- [replication.md](replication.md): the log stream, safe snapshot markers, vacuum feedback, epochs, logical records and backups.
- [server.md](server.md): how `adtb-server` drives the engine.
- [sdk.md](sdk.md): the descriptor `adtb describe` writes for generators, the corpus traces the SDKs replay and how they are compared, and the SDKs' toolchains, layout and checks.
- [oracle.md](oracle.md): the reference interpreter's contract with the test harness and the conformance runner.
- [audit.md](audit.md): the commit position a `Commit` audit row holds, the ledger's blocks and the `Truncate` row.
- [verify.md](verify.md): the structural `verify` of a whole file, the inventory its caller supplies, the mend pass after an unclean shutdown, the `verify` command under writers, and the rows of volatile relations kept in the file.

## 8. Notes for the implementation

Non-binding.

Cheap assertions run in every build, release included. Expensive
checks, such as verifying a whole B-link tree's order or a heap
against its indexes, run in debug and simulation builds only.

```text
assert!(slot < page.slot_count());
check_expensive!(tree.verify_order());
```

The Rust toolchain is pinned in `rust-toolchain.toml` and by the dev
shell; the pinned version is the minimum supported Rust version.
Raising it is a deliberate commit.

Rulings: project/arch/assertions/tiered, project/arch/msrv/pinned

# Implementation plan

How the reference implementation gets from the specification in
[spec/](spec/README.md) to a first edition. The crate split and the
contracts between subsystems are in [design/](design/README.md), the
test methods in [design/oracle.md](design/oracle.md) and
[design/runtime.md](design/runtime.md);
this file orders the work. Each milestone ends at a state that can be
tested on its own, and names the spec parts it covers.

## Strategy

Two tracks run side by side and meet at milestone 7.

- Language track: front end, then the reference interpreter and the
  conformance runner. The interpreter is the oracle for every later
  query test, so it comes first, and writing it executes the spec:
  every example that fails to parse or type is a spec bug found before
  the engine depends on it.
- Storage track: simulator, pager, log, heaps, indexes, transactions,
  each built under deterministic simulation from its first line. No
  component runs only on the real disk.

The first release is embedded, matching the workload ruling
(`project/workload/embedded-oltp`): one process, in-process API,
schema evolution and bundles. The server, replication and the derived
and interop features follow.

Spec parts are implemented whole where a milestone names them; where
a milestone takes a subset, the subset is listed. A feature left out
of a milestone is refused with an error naming it, never silently
ignored; builds before the first edition do not claim conformance.

## Decisions for the implementation

These are implementation choices, not spec rulings. Each can change
without touching the spec.

| Topic | Choice |
| --- | --- |
| Toolchain | Rust 1.98, edition 2024, pinned in `rust-toolchain.toml` |
| Parser | Hand-written lexer and recursive-descent parser with error recovery; no parser generator |
| Kernel terms | An arena of typed nodes with interned names, shared by the reference interpreter and the planner |
| Batches | Own Arrow-layout buffers in `adtb` (dense unions, the three special shapes of [design/execution.md §2](design/execution.md#2-batches)); the `arrow` crate only at the IPC boundary, and only if it passes the allowlist |
| Decimal | Own `i128` scaled arithmetic for `Decimal k` up to 38 digits |
| Text | `unicode-normalization` for NFC; ICU4X (`icu_segmenter`, `icu_casemap`, `icu_collator`) for graphemes, case folding and collation; `regex` for `matches`; `jiff` for time zones |
| Hashing | `blake3` for version hashes and the ledger; `crc32c` for page and block checksums |
| Encryption | `chacha20poly1305` (XChaCha20-Poly1305), milestone 12 |
| Allowlist | `cargo-deny` with a justification per entry in `deny.toml` |
| Pipelines | Bytecode interpreter only; the machine-code backend stays deferred ([design/execution.md §7.1](design/execution.md#71-adaptive-compilation-and-morsels)) |

## Milestones

### 0. Workspace

- Cargo workspace with the six crates of [design/README.md §3](design/README.md#3-crates-and-boundaries);
  `src/main.rs` goes, `adtb` becomes a library.
- `rust-toolchain.toml`, `clippy.toml` with the disallowed methods,
  `#![forbid(unsafe_code)]` in every crate except `adtb-sys`,
  `deny.toml`.
- Dev shell gains `cargo-deny` and `cargo-nextest`. Miri and
  `cargo-fuzz` need a nightly toolchain beside the pinned stable one;
  they join the shell at milestones 3 and 1, when their first tests
  exist.
- One check command, `check` in the dev shell (also `devenv test`),
  running build, clippy with warnings denied, `cargo fmt --check`,
  tests, and `cargo deny check`.

Exit: the check command passes on an empty workspace.

### 1. Front end (`adtb-lang`)

Covers syntax.md, typing.md, prelude.md (signatures), model.md (static
rules), semantics.md §2, §3 and §10.

1. Lexer and parser for the whole grammar of syntax.md, including
   schema operators, bundle files, grants and commands. Parsing all of
   it early is cheap and finds grammar gaps.
2. Name resolution: modules, the prelude, the root namespace,
   qualified names, reserved names.
3. Type checker: bidirectional inference, joins, variance, generics
   with bounds, literals, records and constructor sets, `Key r`
   references, totality and partiality.
4. Exhaustiveness and unreachable arms.
5. Desugaring to the kernel calculus, with each desugaring rule of
   semantics.md §10 as a function.

Tests:

- Spec corpus: every fenced example in `docs/spec/` is extracted,
  classified (accepted, refused with a named reason, fragment) and run
  through the front end. Each failure is either a front-end bug or a
  spec bug fixed through the usual spec process.
- Front-end fuzzing ([design/oracle.md §5.6](design/oracle.md#56-front-end-fuzzing)) from day one.
- Typing soundness is checked from milestone 2 on: a well-typed term
  never fails in the interpreter with a type error.

Exit: the spec corpus passes; the fuzzer has run for a fixed budget
with no crash.

### 2. Reference interpreter and conformance runner

Covers semantics.md §4 to §8 for a single schema version, queries.md,
writes.md, constraints.md (naive checking), prelude.md (functions),
interop.md §1 (textual values).

- `adtb-reference`: the naive evaluator of [design/oracle.md](design/oracle.md) over
  `BTreeMap<(RelVarId, CtorId), BTreeSet<Row>>`, with change sets,
  delete actions, upsert, retag, faults, `try`, `fix`, grouping,
  aggregates, ordering and top-n.
- Constraints are checked by evaluating every denial query at each
  statement boundary; admission is not the interpreter's concern.
- Transactions are serial; the interpreter defines the outcome that
  any serializable engine must reproduce.
- Conformance runner over the script format of [spec/conformance.md](spec/conformance.md),
  and the first suite: one script directory per spec part, starting
  with model, queries, writes and constraints.

Exit: the first suite passes on the interpreter; typing soundness
holds over the spec corpus and over type-directed generated terms.

### 3. Simulation and I/O

Covers [design/runtime.md](design/runtime.md) §1, §2, §5 and §6.5, and [design/sys.md](design/sys.md).

- `Io` trait and the three backends (`io_uring` and the blocking pool
  in `adtb-sys`, the simulator in `adtb-sim`).
- Simulated clock, randomness and deterministic scheduler.
- `SimStorage` with every fault of [design/runtime.md §3](design/runtime.md#3-faults-a-backend-may-produce).
- Loom tests for the page state word.

Exit: a seeded run replays byte for byte; Loom model tests of the
page state word pass; Miri runs the `adtb-sys` tests of the page table
and aligned buffers clean.

### 4. Pager and log

Covers [design/storage.md](design/storage.md).

- File header on pages 0 and 1, page format, checksums, page kinds.
- vmcache buffer pool: reserved virtual range, frames, eviction,
  optimistic reads through `adtb-sys`.
- Redo-only log with batch framing, segments in `app.adt-log/`,
  full-page images on the first change after a checkpoint, checkpoints,
  recovery.
- Crash replay harness ([design/runtime.md §7.3](design/runtime.md#73-crash-replay)).

Exit: random page-write workloads under simulated crashes and every
injected fault lose no acknowledged write and report every detectable
corruption; crash replay passes for every flush boundary.

### 5. Heaps and indexes

Covers [design/mvcc.md](design/mvcc.md) §1 to §7 and §10 to §12, and
[design/indexes.md](design/indexes.md).

- Per-constructor slotted heaps, the 24-byte version header, the
  `next` TID and moved flag, heap ids.
- Order-preserving key encoding for every key type, `ovarint`
  constructor ids, union index entries `(key, ctor id, tid)`.
- B-link trees with optimistic lock coupling; Loom tests for the
  latch protocol.
- Vacuum: batched dead sets, heap pruning, index cleanup.
- `verify` structural checks.

Exit: model-based tests against `BTreeMap` under simulation; `verify`
clean after every crash.

### 6. Transactions

Covers transactions.md, [design/mvcc.md](design/mvcc.md) §8 and §9,
semantics.md §8.

- 64-bit xids, commit log, snapshots, MVCC visibility.
- SSI: SIREAD locks on heaps and next-key ranges, rw-antidependency
  tracking, safe snapshots, serialization failures at snapshot edges.
- Commit path with group commit; durability level local.
- Isolation checker ([design/runtime.md §6](design/runtime.md#6-isolation-histories)) on the append workload.

Exit: no G0, G1 or G2 cycle over a fixed number of seeds per run;
the write-skew tests abort one side.

### 7. Engine, single version

The tracks meet. Covers model.md, queries.md, writes.md,
constraints.md and transactions.md in the engine, catalog.md §1, §2
and §4 (subset needed to bootstrap), [design/execution.md](design/execution.md),
[design/maintenance.md](design/maintenance.md) §1, §3 and §6, and embedding.md
§1, §2 (no migrations), §5 and §6.

- Bootstrap catalog and system relations with their fixed ids.
- Schema from declarations applied as one first migration (no other
  operators yet).
- Planner from kernel terms: constructor-relation scans, union index
  probes routed by constructor, one pipeline per `match` arm, joins,
  grouping, aggregates, semi-naive `fix`, top-n, and the rewrites that
  the plan-toggle tests switch off.
- Bytecode pipeline executor over batches, morsel scheduler.
- Write path: change sets, retag across heaps, delete actions, upsert,
  key generation (`sequence`, `uuidv7`), defaults.
- Constraints with the admission rule and incremental checks over
  base indexes.
- In-process API: `Database::open`, ad hoc text, `transact`,
  interactive transactions, retry.

Exit: the whole single-version suite passes on the engine; the
differential, constructor-partition, predicate-partition and
plan-toggle tests ([design/oracle.md](design/oracle.md#5-notes-for-the-implementation) §5.2 to §5.5) pass over a fixed
number of seeds per run.

### 8. Evolution and bundles: embedded alpha

Covers evolution.md, applications.md, embedding.md in full except §12,
semantics.md §9, security.md §1 and §4 (principals and definer rights
in process), interop.md §9 (host functions),
[design/schema-change.md](design/schema-change.md) and
[design/kernel.md §8](design/kernel.md#8-code-generators).

- Operator log, version hashes, every schema operator with its data
  map, inverse and declared loss; revert.
- Write states, readers-first, pending drops, staged jobs.
- Bundles and families, registration checks, pinning, translation of
  pinned queries, leases, supersession at open, `hide new
  constructors`.
- Registered queries and transactions with definer rights.
- Embedded open steps, host functions, bulk append.
- Rust code generation from a bundle file (typed calls).
- Schema operator law tests and the schema walk generator
  ([design/oracle.md](design/oracle.md#4-generator-interface) §4, §5.7 and §5.8).

Exit: an application can ship, evolve and reopen an embedded database
through the in-process API alone; operator laws hold over generated
databases. This is the first release.

### 9. Operations: embedded beta

Covers catalog.md §3, §5 to §13, interop.md §6 and §7 (dump, restore,
backup), [design/storage.md](design/storage.md) §8 and §10.5,
[design/indexes.md §7](design/indexes.md#7-building-and-rebuilding).

- Statistics, plan pinning with last-good fallback, `explain`.
- `verify` cross and logical checks, scrub, vacuum scheduling,
  resource control and budgets, configuration, metrics. OpenTelemetry
  export and request traces (catalog.md §13) move to milestone 10b.
- Zone rules and collations in the catalog.
- Dump, restore, online backup, point-in-time restore.
- Fault-injecting file system tests on the real backends
  ([design/runtime.md §7.2](design/runtime.md#72-fault-injection-under-the-real-engine)).
- Reproducible comparative benchmarks against SQLite on embedded OLTP
  workloads, followed by profiling and measured optimization rounds
  ([schedule below](#comparative-benchmarks-and-optimization)).

Exit: the suite and every test method pass; benchmarks are published
with the release.

### 10. Server

Covers wire.md, security.md §2, §3, §5 to §8, catalog.md (the server
parts).

- The worker event loop and a simulated network, so transports run
  under the deterministic simulator first.
- `adtb-server`: transports, framing, handshake and binding, calls,
  transactions, ad hoc text, admission, idempotency, protocol
  versions. Feeds, pushes and compression move to milestone 10b. The
  server grants no `arrow` feature, so every result goes in rows
  format and Append is refused; Arrow results and Append move to
  milestone 10b.
- Roles, authentication sources, grants, peer mappings, audit with
  the ledger. `sys::sessions` and `sys::calls` stay here.
- Real-process isolation checks under kills and pauses.
- A Rust client, and client SDKs for TypeScript and Python, plus the
  existing Rust generator retargeted to the wire. Each SDK has a client
  for the wire protocol: connect and authenticate, calls, transactions
  with retry, and errors. It also has a generator that turns a bundle
  file into typed calls, with ids and ordinals from `adtb-lang`'s
  `signature` ([design/kernel.md §8](design/kernel.md#8-code-generators)).
  Each SDK runs the wire parity tests and an end-to-end test against a
  real server. Embedded bindings for other languages, through a C ABI
  over the in-process API, come later and are tracked separately.
- Extend the comparative benchmarks to client/server peers once the
  first authenticated server path passes parity and lifecycle checks.

Exit: the parity tests between the in-process API and the wire pass
(wire.md §14, embedding.md §11, without Subscribe, FeedAck, Push,
Append and Arrow format results), from the Rust client and from the
TypeScript and Python SDKs.

### 10b. Server: feeds, pushes, Arrow results and further SDKs

Covers wire.md §5.4, §7.3, §9, §10, §12 and the feature `arrow` of
§13.2, embedding.md §4.2, catalog.md §13.

- Feeds and pushes on both sides: `Bundle::subscribe`, `Feed::ack` and
  `Bundle::notices` in process, Subscribe, FeedAck and Push on the
  wire, and feeds in every SDK's client.
- Arrow results on both sides: on the wire the server grants the
  feature `arrow` and sends Arrow format results (wire.md §5.4, §13.2);
  in process a result's batches convert to the Arrow record batches
  `call_arrow` returns (embedding.md §4.2).
- Append on the wire (wire.md §7.3), under the feature `arrow`, with
  its parity against the in-process bulk append.
- Compression of frames.
- OpenTelemetry export of metrics and request traces.
- Client SDKs for Go, Java and Haskell, as milestone 10 states for its
  SDKs.

Exit: the parity tests pass with Subscribe, FeedAck, Push, Append and
Arrow format results, from the Rust client and from every SDK.

### 11. Replication

Covers [spec/replication.md](spec/replication.md),
[design/replication.md](design/replication.md), evolution.md §9, embedding.md §12,
transactions.md §8.

- Log shipping, replicas, safe snapshot markers, replica reads,
  vacuum feedback, lease handling on replicas, forwarding from
  embedded replicas, quorum durability.

Exit: simulated partitions and failovers lose no acknowledged commit
at quorum durability, and replica reads stay serializable.

### 12. Derived features and interop

Covers derived.md, interop.md (the rest), security.md §9 to §11
and [design/maintenance.md](design/maintenance.md) §2, §4 and §5.

- Views, stored views with in-transaction maintenance, computed
  fields, time travel with history heaps and `at commit`.
- External formats, file scans, loading with rejects, export, change
  streams.
- Wasm user-defined functions and aggregates, derived index kinds
  (full-text search).
- SQL schema migration tool.
- Encryption at rest, tenancy and the fleet tool.

### 13. First edition

- The conformance suite covers every normative part.
- The reference interpreter covers evolution and isolation outcomes
  needed by the suite.
- Spec, interpreter and suite are released together as the first
  dated edition.

## Order of work

Milestone 0 first. Then milestones 1 and 3 start together and each
track proceeds in order (1, 2 and 3, 4, 5, 6). Milestone 7 needs 2 and
6. Milestones 8 to 13, with 10b after 10, are sequential, except that
12's derived features may start once 8 is done.

The storage track is the critical path: milestones 4, 5, 6, then 7.
The language track must finish before 7 but is shorter. The storage
track is therefore staffed in parallel where its contracts allow. Once
the page and buffer-pool interface of [design/storage.md](design/storage.md)
and [design/sys.md](design/sys.md) is stated, the B-link tree and the
slotted heap of 5 and the commit log and visibility of 6 are built
against it while the pager of 4 is finished. Each milestone still
exits in order.

The goal of the first release is a real application on adtb, stress
tested under simulated load. Work on the application starts when 7
exits: the engine passes the single-version suite with the
differential and partition tests. Milestone 8 is then proven on that
application, whose first schema changes are the first real
migrations. No application runs on the reference interpreter.

### Comparative benchmarks and optimization

The maintainer schedules the first embedded comparison after the current
authority, permission and checked-binding correctness work is verified
and the campaign workload reliably exercises concurrent writes and
reopen. Run it before broader server expansion; it need not wait for
every operations feature of milestone 9. This early measurement phase
is an exception to the strict milestone sequence above. SQLite is the
first baseline under the embedded OLTP ruling. Select further peers
and supported versions when the benchmark track starts.

Use both ordinary transactional controls and workloads that exercise
constructor selection, relationships, retagging and enforced
invariants. Include startup/reopen and schema evolution separately
from steady-state queries and transactions. Match logical results,
isolation, durability and constraint enforcement; include the cost of
equivalent encodings and checks in each peer. Record unsupported cases
explicitly. Measure through real application APIs and the real runtime;
simulator timing and scheduler microbenchmarks are diagnostic evidence.

Freeze a reproducible baseline before optimization: versioned workload
and data generators, engine revisions, peer versions, hardware and
configuration, cache state, repeated runs and raw results. Report
throughput, latency percentiles including p99, retries/aborts, CPU,
memory, I/O and storage footprint across dataset sizes and concurrency
levels. Count retries and queueing in application latency; report setup
and preparation costs separately. Publish variation, strengths and
losses rather than only a favorable aggregate.

Then repeat a bounded cycle: profile the largest measured bottleneck,
dispatch a principled fix to its owning subsystem, preserve correctness
and durability, and rerun the affected workload plus the comparison
suite. Retain before/after results and reject changes whose improvement
is not repeatable or whose regressions outweigh it. Any correctness
failure preempts tuning and invalidates affected measurements.

Add a separate client/server comparison after the first authenticated
server supports correct binding, bounded admission/results and
cancellation. Match execution models and expose protocol overhead;
keep embedded and server results distinct. Rerun relevant comparisons
after major engine changes and before embedded beta/server releases.
The maintainer reevaluates readiness at each correctness milestone checkpoint.

## Tracking

Each milestone depends on its tasks; a task names the design sections
it implements. Spec bugs found while implementing are fixed in the spec,
after a new ruling from the maintainer when they contradict one, not
worked around in code.

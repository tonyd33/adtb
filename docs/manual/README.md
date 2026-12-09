# The adtb manual

adtb is a database engine whose relations are sums: a relation holds
rows of one type, and each row is one of that type's constructors. This
manual teaches you to use it. It describes what the engine runs today;
the normative rules are in [the specification](../spec/README.md), and
where the two differ the specification is right.

Every example on these pages is run by the test suite, against the
`adtb` shell or, for a Rust program, compiled and run, and the output
shown is the output it prints.

## Tutorial

Read these in order. Each page starts from a database you can create
in two commands, so you can also start at any of them.

- [Getting started](getting-started.md): a quick tour, from nothing to
  a migrated database.
- [1. Declare a schema](tutorial/1-schema.md): modules, record types,
  relations, keys and base types.
- [2. Sums](tutorial/2-sums.md): constructors, header fields,
  enumerations and value-level sums.
- [3. Queries](tutorial/3-queries.md): comprehensions, joins, paths,
  aggregates, grouping and ordering.
- [4. Match](tutorial/4-match.md): patterns, exhaustiveness, guards and
  named constructor sets.
- [5. References and constraints](tutorial/5-references-and-constraints.md):
  `Key` fields, delete actions, uniques, checks and constraints.
- [6. Transactions](tutorial/6-transactions.md): statements, `transact`
  blocks and interactive transactions.
- [7. Migrations](tutorial/7-migrations.md): changing a database that
  holds data.

## Guides

- [Modelling with sums](guides/modelling-with-sums.md)
- [Evolving a schema](guides/evolving-a-schema.md)
- [Writing constraints](guides/writing-constraints.md)
- [Files and CSV scans](guides/files-and-csv.md)
- [Reading the past](guides/reading-the-past.md)
- [Coming from SQL](guides/coming-from-sql.md)

## Concepts

- [Relations are sums](concepts/relations-as-sums.md)
- [No NULL](concepts/no-null.md)
- [Keys and references](concepts/keys-and-references.md)
- [Serializable transactions](concepts/serializable-transactions.md)
- [The migration log](concepts/migration-log.md)

## Reference

- [The shell](reference/shell.md)
- [The language](reference/language.md)
- [The prelude](reference/prelude.md)
- [The Rust API](reference/rust-api.md): opening a database from a
  program, bundles and generated code, calls, transactions,
  cancellation, Arrow results, bulk append and host functions.
- [Errors](reference/errors.md): every error you can meet, what causes
  it and what to do.

## Not yet in this manual

These pages are planned. Some wait for the engine to run what the
specification describes:

- Bundles in the shell: the shell refuses `register bundle` with
  "`register bundle` does not run in this engine yet"; `adtb register`
  registers a bundle file ([the shell](reference/shell.md#other-tools)),
  and a program registers bundles when it opens the database
  ([the Rust API](reference/rust-api.md)).
- Explaining a call of a bundle pinned at an earlier version than the
  database's: the engine refuses `explain B::q(args)` with "`explain`
  does not run in this engine yet".
- Pinning stored plans: the engine refuses `pin plan` and `unpin plan`
  with "does not run in this engine yet".
- Running stored plans: a call plans its query again instead of running
  its row of `catalog::plans`. A query whose plan would run user-defined
  code the planner cannot run yet stores no row, and its calls and
  `explain` of it are refused with "a plan cannot run user-defined code
  yet".
- Translating a pinned bundle across a split, merge, nest, unnest,
  move field, alter field or rekey that its queries reach, across a
  change to a parameter's type, and for queries that read the past or
  read files: the engine refuses such a bundle as `Untranslatable`.
- Reading the past across a migration that rebuilt the relation read:
  the engine refuses it with `HistoryUnavailable`.
- The rest of the in-process API: feeds, notices, encryption and key
  sources, log shipping and embedded replicas.
- Audit archives and key rotation: the engine refuses `archive audit`,
  `rotate key` and `destroy key` with "does not run in this engine
  yet".
- Bundle quotas: a bundle file whose header states a `budget` clause is
  refused with "a bundle's budget clause does not run in this engine
  yet".
- Windowed query history, the collation list and request marks: a read
  of `sys::query_windows`, `sys::collations` or `sys::request_marks` is
  refused with "a read of `sys::query_windows` does not run in this
  engine yet", naming the relation.
- File settings the engine does not read yet: `set setting` of
  `StreamIdleLimit`, `RequestWindow`, `SafePointDelay`, `ReplicaWait`,
  `FeedRetention`, `StatsWindow`, `StatsRetention`,
  `BlockingNoticePeriod` or `ReplicaVacuumWait` is
  refused with "setting S does not take effect in this engine yet".
- Operations: `export` to anything but CSV, `apply migrations` and
  serving over the network, which the engine refuses today with "does
  not run in this engine yet".
- Migration scripts: the engine refuses `script` with "the engine does
  not run a `script` yet".
- Physical storage and incremental maintenance of stored views: `store`
  is accepted and records the view in the catalog, but reads evaluate
  its query. The engine does not yet enforce the index-bounded
  maintenance requirement.

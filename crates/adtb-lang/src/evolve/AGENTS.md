# Migrations in the checker

The contract with the catalog and the planner is
[schema-change.md](../../../../docs/design/schema-change.md); what users observe of a migration,
its refusals and its revert is [evolution.md](../../../../docs/spec/evolution.md).

- `model/` holds a source as declarations keyed by catalog id and applies each operator as a
  function of it.
- An operator that only adds a declaration builds and checks that declaration and what names it,
  and one that changes or removes a declaration builds the whole schema once. The model builds from
  its last build where `Model::extended` of `crates/adtb-lang/src/evolve/model/extend.rs` allows it,
  and whole elsewhere; what changed since is read off the maps two versions of it share
  (`Shared::changed`), so no operator reports it. Hold an object in a `Shared` map and change it
  only through one. The migration's end checks every declaration. In a test build `EXTENDED`,
  `ALONE`, `STEPS`, `LIFTED` and `NAMED` of `crates/adtb-lang/src/sampled.rs` compare what is held
  or built from the last build with what the whole gives.
- A refusal only the rules over normal forms give is one only while every declaration types, so
  `errors_in` of `crates/adtb-lang/src/evolve/model/run.rs` asks the whole before it refuses.
- Text an operator keeps, a body, a default or a check, is a `Term`: each name in it is held as
  the ids it resolves to and printed under the name the model gives those ids now. Never keep a
  written name as a `String`.
- Hold an object with identity by its id inside one module's type, and change it only through
  that type's operations.
- Resolve a name once, through the checker, and keep what it resolved to. Two clauses are one
  only by `schema::same_unique` or `schema::same_index` over those trees; a comparison of their text,
  or a second resolver, disagrees with the build at the edges. An inverse restores a clause from
  its held ids, never from declaration text.
- An operator resolves a type, relation or named set through `Resolving`, which ties the name's
  span to its id. Where the lookup misses it calls `Model::unheld` before refusing, so a name a
  held declaration takes refuses with the declarations' first failure.
- A revert builds its inverses in `model/inverse/`. `Transient::of` decides from the states,
  before any inverse is built, which steps touch only objects the migration both adds and drops
  and no kept step's text names; those steps are cancelled and their inverses never built, since
  an inverse can refuse while built, as one demanding a fill does. A kept step holds each object
  it sets beside its own by id: a structural inverse its checks and its arm clauses by the
  function or constraint they serve, a re-added constructor its set memberships and constraint
  arms. `Inverse::shed` removes those of such objects, and the step keeps the rest. Hold each such
  object by id beside the operator text, never only inside it: `Inverse::shed` does not read the
  text.
- A revert takes each relation variable its migration adds as one a later operator adds once its
  inverse dropped it (`linked`), so a declaration of the migration naming it builds until its own
  inverse drops it.
- The revert law: a revert right after an exact migration restores its schema and rows, and a
  revert of that revert applies it again.
- An inverse holds after any later migration too: it restores what its migration dropped by id
  from the model before it, never by a name re-read now, and refuses a later change it cannot
  undo with a stated reason. Test a revert of an earlier migration after later ones as a case of
  `crates/adtb-lang/tests/reverts/cases.txt`; the revert law right after a migration is searched
  over the generated migrations, with no engine by
  `crates/adtb-testkit/tests/differential/migration_searches/reverts.rs` and with one by the
  migration search.
- A value held on a `Logged` derives only from that `Logged`'s own fields, or is what its one
  application gave, as `resolved_as` takes: every source whose log holds the migration shares it. It assumes no `limit::Limit` a `testing` build holds changes
  while it lives.
- Every open replays the stored log through `Source::migrate`, which refuses what it refuses of a new
  one: a migration refused now and admitted by an earlier build needs a new catalog version. An operator an inverse applies
  again, while the model's `replaying` holds, may meet names a later migration gave or took, so a
  refusal over those applies only while it does not; the engine script
  `crates/adtb-sim/scripts/oplog/a-log-of-every-structural-shape-reopens-keeping-each-check.test`
  applies each structural shape and reopens.
- A finding the migration search can draw but no fix has met is held off by a boolean switch
  in `crates/adtb-testkit/src/schemas/mod.rs`; the fix deletes its switch.

Tests: `cargo nextest run -p adtb-lang -E 'test(/^evolve::/)'`; the engine scripts of the log
and of bundles, `cargo conformance --file-name crates/adtb-sim/scripts/oplog` and
`crates/adtb-sim/scripts/bundles/`; the generated migration search, its floors and switches, in
`crates/adtb-testkit/src/schemas/AGENTS.md`.
- Print a grant's target only through `Granted::text` (grant_text.rs): the catalog row and a
  refusal's suggested revoke share it, so the text a refusal prints is text the checker admits.
  A test of a printed statement runs that statement and expects it to apply.
- Read a stored `Deployment` row's target back only as a grant of its privilege, through the
  parser and `system_privilege` (`RowTarget::deployed`): a second reader of the text is a second
  grammar that drifts from the one users write.

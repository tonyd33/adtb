# Generated schemas and migrations

Schemas, statements and migrations drawn as functions of their seed alone. A drawn operator
either meets the preconditions its operator states, and the model in `migrate/` predicts the
schema and rows after it, or breaks one and must be refused naming it. The operators and their
preconditions are [evolution.md](../../../../docs/spec/evolution.md).

- The searches: `generated_migrations_keep_their_invariants` in
  `crates/adtb-testkit/tests/differential/migrations.rs`, and
  `crates/adtb-testkit/tests/differential/migration_searches.rs`.
- Under deep, `Reached::floors` fails unless every kind of `Kind::ALL` is drawn, committed and
  refused as the broken operator, every shape of `Reach::ALL` is reached, and each kind of
  `TAGGED` and `UNIMAGED` is refused for its reason; the default run needs one operator committed
  and one refused as the broken operator outside the last slots of each case. In every profile the
  search fails unless `kept` judges a catalog row after a committed migration and a committed
  migration sets `dropped` on one. It draws each kind of `EVERY_CTOR`, a check over every
  constructor under each structural kind, in the last slots of each case and fails unless each
  commits and a revert right after it restores its schema and rows; after them it draws the shape
  `SplitFixedNested`, splits fixing fields through `Option` and a type's parameter, and fails
  unless one commits. Nothing checks that `Reach::ALL` and `Reach::STRUCTURAL` together list every
  variant: add a new shape to one.
- `each_structural_shape_applies_as_predicted`, in
  `crates/adtb-testkit/tests/differential/migration_searches/structural.rs`, draws each shape of
  `Reach::STRUCTURAL` over a relation its migration adds, as each kind
  `Reach::kinds` gives it, applies it with no engine, and fails unless each is refused for the
  reason its shape states, or leaves the declarations its model predicts and each migration
  after it in its shape commits or is refused as stated: each way `shapes.txt` states to draw a
  shape as a kind, once by default, eight times under deep, and each way that commits or that
  `REPLAYED` lists named at least once. A broken shape its `REPLAYED` lists, refused only as new text, must also
  apply and check through `Source::migrate`, as an open replays a log holding it, keeping the
  predicate the operator adding the check writes. A shape that commits or that `REPLAYED`
  lists also goes, as drawn, in
  `crates/adtb-sim/scripts/oplog/a-stored-log-of-every-structural-shape-reopens-keeping-each-check-as-written.test`,
  numbered in its header; `the_stored_log_script_holds_each_shape_that_commits_or_replays` fails
  on a shape it misses and on a number naming no shape.
  Under deep the engine search draws the shapes its `STRUCTURAL` lists, in four slots after each case's others.
- A known finding the search can draw is held off by a `SEARCH_*` switch in `mod.rs` set false,
  its doc comment stating the finding; the fix deletes the switch.
- The revert law the search runs: for a migration `Migration::exact` accepts, a revert right
  after it restores its schema and rows and a revert of that revert applies it again. Shapes for
  which `Reach::transient` holds count as exact.
- `a_revert_right_after_a_migration_of_each_kind_restores_the_source_before_it`, in
  `crates/adtb-testkit/tests/differential/migration_searches/reverts.rs`, runs the revert law
  with no engine over migrations `Migration::exact` or `Migration::revertible` accepts, a chain
  of three reverts each restoring the declarations, modules, write states, grants and kept ids
  before it, as the engine search compares them, each revert filling a dropped field it asks a
  fill for with the literal the dropping operator holds. It fails unless every operator the
  catalog logs but those its `UNJUDGED` lists is reverted once by default, eight times under deep,
  a dropped field counted only when a revert of it took a fill. The fixture
  `crates/adtb-lang/tests/reverts/cases.txt` holds a restored revert of a rekey, an install and
  an uninstall each, and its test fails without one.

Default run:
`cargo nextest run -p adtb-testkit --test differential -E 'test(=migrations::generated_migrations_keep_their_invariants)'`.
Deep:
`cargo xtask test --profile deep -E 'binary(=differential) and test(=migrations::generated_migrations_keep_their_invariants)'`.
`ADTB_DIFF_SEED` and `ADTB_DIFF_CASES` choose the seeds, as
`crates/adtb-testkit/tests/differential.rs` reads them.

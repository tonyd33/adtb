# Lint rules

The rules `cargo xtask lint` runs with `tql`. `rules.toml` gives each query its include and
exclude globs, `*` within a path component and `**` across, and its rows, zero or ratchet;
`allowlist.toml` holds each ratchet row's count per file. A rule whose `within` key is `testing` runs
only over the files of its set that a module gated on the feature `testing` holds, and one whose key
is `shipped` only over those no module under a `cfg` implying `test` or the feature `testing` holds;
the runner finds both from the module declarations. A query imports a module from a file beside it named for the
module and headed with its name and the grammar, as `lint/Gates.tql` is. The runner is `xtask/src/lint/mod.rs`.

- A query sees syntax, not types: it matches node kinds and their text. A name imported under an
  alias, a method on an inferred type or a call inside a macro escapes it;
  `capability-names.tql` catches the renames of the capability names. A query's header comment
  names each row and what it counts.
- A query's result for a file is a function of the query, the modules under `lint/`, `tql` and that
  file's path and text: the runner holds it until one of them changes. tql 0.4.0 has no way to read
  another file; a version that has one needs such a query run whole.
- A row a query emits that `rules.toml` does not declare is refused.
- A file a zero row allows a site in is not excluded: the query names the file and the function
  through `past` of `lint/Known.tql`, one entry per site, so one more site there fails.
- Each row declares its `kind`, `why` (the harm it stops, one sentence) and `fix` (what to write
  instead, naming the rewrites that do not count as a fix). `cargo xtask lint` prints both once
  under each failing row's sites and refuses a row lacking either. A row two rules feed declares
  the same text in both. Reviewers judge a lowered count against the row's `fix`.
- A row's query counts every rewrite that keeps the access the row stops: a rename, an alias, a
  helper of another name, a macro, another spelling of the same call. A query's header comment
  lists the forms the row cannot see.
- A ratchet count equals its entry: lower the entry when sites go and delete it at 0; an entry
  at 0 is refused. Counts only fall: `--against` fails an entry above the allowlist at that
  revision, so a rise is a maintainer's act on main. `--counts` prints the allowlist for the
  tree.

Test a query on a fixture under `xtask/src/lint/fixtures/` with a test in
`xtask/src/lint/tests.rs`: `cargo nextest run -p xtask -E 'test(/^lint::/)'`. Run every rule
with `cargo xtask lint`.

`size.toml` is the budget of the size stage of `cargo xtask check`: each member's production and
test tokens, each source past 10000 tokens, each source's bytes under nodes
`rust-code-analysis-cli` cannot parse and each site the stage cannot resolve. It ratchets as the allowlist does, except that a member
below its budget and a source below its entry under `[over]` pass, and a base revision without
the file sets no bound. `cargo xtask size --counts` prints it for the tree.


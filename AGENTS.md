# adtb

A new database engine with native sum types (algebraic data types) at
both the value level (a column whose type is a union) and the relation
level (an entity set partitioned into constructors, with exclusivity,
totality and foreign keys enforced by the engine).

Rust crate, built with `cargo`. The dev shell is devenv (`devenv.nix`),
entered through direnv.

## Agent entry point

This file holds the shared project instructions for coding agents. Read
it directly if your harness does not load `AGENTS.md` automatically.
Keep project guidance here; `CLAUDE.md` imports this file for Claude Code.
Nested `AGENTS.md` files hold each subsystem's working rules; read the nearest one above the
files you change.

## Version control

The repo is jj, colocated with git. Use `jj`, not `git`, for commits,
history and branches: `jj status`, `jj diff`, `jj describe -m`,
`jj new`, `jj log`. Commit messages are one subject line in
conventional form (`feat: ...`, `docs: ...`).

Preserve uncommitted work. Never stash or discard changes to get a clean
tree. Propose a commit subject before committing when a commit is requested.

## Build and checks

Enter the development environment with `direnv allow` or `devenv shell`.
Run commands from the repository root.
For a fresh clone, host prerequisites and optional editor setup, read
[development setup](docs/development.md).

- `cargo build --workspace`: build the workspace.
- `cargo clippy --workspace --all-targets -- -D warnings`: lint Rust.
- `cargo fmt --all --check`: check Rust formatting.
- `cargo xtask test [ARGS]`: run the tests under a memory limit; ARGS go to
  `cargo nextest run`. A failed run removes the check's records of the test binaries it built.
- `cargo xtask check [REVSET] [--all]`: run every check but the nodes whose inputs did not change since they passed, including the Loom models,
  Miri, dependency policy, unused dependencies (the `shear` stage: `cargo shear` offline, locked,
  warnings denied, each false positive ignored in a `cargo-shear` metadata table with the reason
  it is linked), source-size limits, the module layering, the repository stage, the documentation build with
  its link check, `cargo xtask lint` and the editor grammar's generated sources and tests. The
  repository stage, `repo`, reads only the files `git ls-files` lists, never an ignored or untracked one,
  and fails on a nested `AGENTS.md` without a `CLAUDE.md` beside it holding only `@AGENTS.md`, or
  holding an em dash or bold, or naming a path, word, package, test target or nextest profile the
  tracked tree lacks, and on a page under `docs/manual`, `docs/spec` or `docs/design` that
  `docs/SUMMARY.md` omits or a path it lists that is no tracked file, and on any file named
  `*_tests.rs`, printing where the test goes instead, and, under `sdk/`, on a manifest that may declare
  a dependency, the metadata block of a Python script, a lock file, an installed package, an em dash and a source past 1500 lines. With REVSET it
  also checks the lint and structure allowlists, the size budget and the upward references
  against those of the parent of REVSET's root.
  First the check runs `cargo fetch --locked` and fetches cargo-deny's advisory database and,
  every time anew, the crate index entry of each locked crate into `target/deny`, failing with
  their output when either fails; then every stage starts at once, and
  the dependency policy stage runs offline on that index, so it fails on a crate yanked since. Clippy lints the workspace with every target, then, with `-p`, every
  member but `adtb-simkit` and `adtb-codegen-tests`, without test targets and with no feature of any
  member on, so a crate that compiles or lints clean only with test features fails it; a feature one
  of those two uses and does not declare is found by building it alone. No test-support crate is
  linted alone, so nothing finds a feature of an outside crate that one uses and does not declare. One build stage builds the
  test binaries and, in the same graph, the conformance runner and the `adtb` binary they start,
  with `adtb-shell`'s `testing` feature: no stage runs the binary as shipped, which the `nix` job of
  CI builds and starts, failing unless it refuses `serve --only-asked`. Nothing runs the end-to-end
  tests of the SDKs against that binary, which need the certificates of a parity run. The build and clippy stages count the builds of each member from cargo's
  messages and fail past the number `xtask/src/sets.rs` states, one in the build stage and two in
  clippy, and one more in each for a member that a build script links; the suite, the damage profile and the `sdk` stage run them and build nothing, so
  no build runs in the target while a test runs. A node is work the check
  skips when it passed on the same inputs: lint, docs, tree-sitter, loom, miri, each test binary but xtask's, whose
  heap cap test starts every binary, the damage profile and the replay of the
  corpus through the TypeScript and the Python client, which makes the binaries that write its traces run. `xtask/src/nodes/table.rs` states the inputs of
  each: the files it declares, those of the crates it links but the `tests` directories of all but its own, and for every node the toolchain, the lock
  file, every `Cargo.toml`, the configuration of cargo and nextest and any file no node claims. These, the features the build turns on, the variables `xtask/src/nodes/inputs.rs` lets it
  see, among them those a build script's C compiler reads, its command line, its number in the table, the kernel and the core count are its key, and `target/nodes/NODE` holds
  the key it last passed on. The check
  writes that record only when the node passed, for a test binary when the whole suite did, and its inputs are the same after the run as before
  the check, with the same change times, their directories' too, so an edit undone meanwhile leaves none. A check holds `target/check.lock` to its end, and a second one in the target directory fails at once. It removes the record when the node starts, and runs a node with no record, one it cannot read or an input it
  cannot place. It prints which nodes it skips and why each other one runs. In `times.tsv` a skipped
  one has a row `skipped` with no cost, and a suite that skipped a binary is `partial`. Raise a node's number to void its records in every workspace.
  The lint holds a result of each query for each file under `target/nodes/held`, with the hash of the file, of the query, of every module under `lint/` and of
  `tql`, and runs a query only over the files it holds none for; the files a rule is about are found anew each time. A typed `cargo xtask lint` reads and
  writes them too. A result that does not read, of a file that does not parse or of one written while the lint ran is not held, and `--all` removes them all first.
  A test that reads a file of the checkout outside the crates it links names it in its binary's row there:
  `xtask watch`, which starts each test binary, the lint, docs and tree-sitter stages and each step of the replay, fails it by the file's name when a
  process of it opens an undeclared file or a directory over one, and the build stage fails on a source or an input of a build script no linking node declares.
  Where the kernel refuses the watcher, each of these fails and names `--all`, which runs them unwatched and records nothing.
  Nothing finds a file reached only by its metadata, by executing it, through a hard link or through io_uring, an open of an absent file, what a process that outlives its test opens, or a source rustc reads only under Loom or Miri.
  The replay is about the clients and the wire: of `crates/adtb/src` its inputs are what decides the form a client is sent, all of `api` that
  `APART` in that table does not name, `catalog/wire_type.rs` and `write/violation.rs`. A test of xtask fails when a source the replay is not
  about names the wire codec, or in `crates/adtb` the encoder, the error values or the descriptors over it; nothing but review finds one that decides a form otherwise.
  An engine change that alters what a TypeScript or Python client sees but not what the Rust one does is so found by CI
  and not by the local check, unless it changes one of these inputs: CI passes `--all`, which uses no record, runs every node and replays the corpus through all
  three clients. When the check replays, and only then, the suite's parity tests
  also write the trace of each case that passes, but the engine scripts left out of the wire, under `target/sdk/traces`; a call whose result type
  differs from its bundle descriptor's fails them. The `sdk` stage replays each trace as it
  appears through the TypeScript client by `sdk/typescript/test/corpus` and, beside it, the Python one by `sdk/python/tests/corpus`, and with `--all`
  through the Rust one; without it the suite's parity alone sends cases through the Rust client, over the simulated network: each conformance
  file, and each engine script, but one of the areas `authority`, `bundles`, `catalog`, `oplog`, `registration` and `roles` that shows in process
  nothing that no script before it in its test does: a form of step with its prefixes, a type a parameter or a result names, an operation with its
  outcome or its refusal's reason, the order of two operations or a nesting of a result's type. `--all`, by `ADTB_PARITY_EVERY`, and the `deep` profile send
  every script. Each replays against
  `adtb serve --only-asked` children, which do no work of their own, one at a time per core, and the stage compares what each observed with the run in
  process: it fails on a difference at a line `serve-differs.txt` and `parity-differs.txt` do
  not list, on an operation over 60 s that `replay-slow.txt` beside them does not list with why, on a message of the parity table no replay sent and, by name, on a case that exports a trace, was not left out of the wire and
  left none once the suite passed. When the suite does not pass, the check kills the `sdk` stage or does not
  start it. The TypeScript client makes each `call` by the code its generator `sdk/typescript/gen` writes
  from the trace's descriptors, and `tsc` then checks all of that code; the Python one by that of `sdk/python/adtb/gen`,
  which `mypy --strict` checks. In every check, before the replay of each, it checks the types of `sdk/typescript`
  with `tsc`, and its unit tests and its end-to-end tests against `adtb serve` with `node --test`, and
  `sdk/python` alike with `mypy --strict`, whose cache is `target/mypy`, and `unittest`. Before all of them it checks that each edition descriptor under `sdk/editions` is what
  `adtb describe --edition` writes. Each of its steps runs as a process group of its own,
  killed when the step ends, and it removes the traces once it passes.
  In the memory scope on 8 or more cores the build runs beside clippy, which builds into
  `target/clippy`, and once it passes the suite, the damage profile and the `sdk` stage run at once, the damage
  profile on a quarter of the cores' test threads and the suite on a thread for every core; when
  clippy fails, the check kills whichever of the build, the suite, the damage profile and the
  `sdk` stage run,
  reports them stopped and the others as did not run, and marks `target/test.txt` partial when
  the suite was stopped. Otherwise, as in CI, clippy runs first in the shared target, then the
  build, then the suite, then the damage profile, then the `sdk` stage; a failed stage of clippy or the build leaves
  those after it as did not run. Each stage runs in a process group of its own; on SIGINT or
  SIGTERM the check kills every stage running with every process under it, reports them stopped,
  starts no other and fails. `target/test.txt` holds the suite's output, or the build's
  output marked as a build failure, or a line that the suite did not run. Each stage's output goes to
  `target/check/STAGE.log`, and the fetch's and each stage's outcome, wall time, CPU time and user instructions in billions, with the whole check's, to
  `target/check/times.tsv`: the CPU time of a stage is that of each process under it that its parent
  waited for, so a slower stage and a busier machine differ in it. The instructions are those the stage and every
  process under it ran in user space from its start, which a busier machine adds little to; where the kernel refuses the count,
  the check says so once and leaves the column empty. The check prints the three of each stage as it ends and the whole
  log of each that failed, and fails when any stage fails.
- `cargo xtask lint [--against REV] [--counts]`: run the TQL rules under `lint/` with `tql`,
  which the dev shell puts on PATH and which sees no other variable. `lint/rules.toml` declares each query's file set and rows; a
  zero row prints each site as `FILE:LINE: ROW`, and a ratchet row fails when a file's count
  differs from its entry in `lint/allowlist.toml` (none counts as 0): the counts only fall.
  Each row declares `why`, the harm it stops, and `fix`, what to write instead; the lint prints
  both under the row's failures and refuses a row without them.
  `--counts` prints the allowlist for the tree; `--against REV` fails on an entry above the
  allowlist at REV, so a rise is a maintainer's act on main. The rows: the comment rules of
  `house.tql`, child modules a module's root declares visible, lends of write access to a
  type's fields (`&mut` getters, setters, `DerefMut` and its kin, constructors taking every
  field), decode panics, engine names, catalog reads of a user heap outside `catalog::read`,
  parameters of shipped functions that are tuples or taken apart as one, calls of `CatRelId::from_raw` and, outside test code, of an identifier newtype's `from_raw`, schema refusals built outside `Error::schema_refused`, sim test
  open helpers and weak refusal assertions (`is_err()`, `is_ok()`, `matches!(.., Err(_))`, a
  substring of error text, a bare `unwrap_err()`, a call of `refused_with`), with their other
  rewrites counted as loose refusals: assert a refusal with `adtb_testkit::refused_as`, its value
  and whole reason. Two ratchet rows count structure to
  remove: `From` impls in `adtb` of adtb-store types, which carry a storage error without naming
  what failed, and `match` or `matches!` on adtb-lang's kernel `Kind` outside the kernel module.
  The ratchet row `type_equality` counts comparisons of two types for equality outside the type
  module: inlining and constructor sets narrow a type, so a pass reads a fact the kernel states.
  The workspace denies `unreachable_pub`, so a `pub` item is reachable from outside its crate;
  the ratchet row `pub_expects` counts each `expect` or `allow` of it, per file.

Use targeted checks while working and run the checks appropriate to the
change before reporting completion.

## Tools

The `xtask` crate's commands and the conformance runner:

- `cargo xtask test [ARGS]`: the full nextest run, output in `target/test.txt`; prints failures,
  the summary with each failed test's output and the run's peak memory. It first builds the test
  binaries ARGS select with `cargo nextest run --no-run ARGS` and writes their listing, which the heap cap test reads in place
  of building, so no build runs beside a test; a build failure's output goes to `target/test.txt`. `cargo xtask test` and `cargo xtask check` each run in a
  systemd user scope of at most 14G, inside `adtb.slice`, which every run shares, throttled past
  60% of the machine's memory and capped at 75%, no swap. Past a limit the kernel kills a process,
  which nextest reports as SIGKILL, and the run goes on. A typed
  `cargo nextest run` or `cargo test`, the other tools and CI, which has no systemd user manager,
  run without this limit. A test is reported slow at 20 s and killed as hung at 300 s; no test
  may depend on the machine being idle. Never set `RUST_MIN_STACK` where cargo or rustc can see it: it reached rustc and crashed it. Set it only on a spawned test child.
- `cargo xtask` refuses to run while the environment sets a variable that changes how cargo or
  rustc compiles: one whose name ends in `RUSTFLAGS` or `INCREMENTAL`, among them
  `CARGO_ENCODED_RUSTFLAGS` and `CARGO_TARGET_*_RUSTFLAGS`, or starts with `CARGO_PROFILE_`,
  `CARGO_BUILD_` or `RUSTC`, among them `RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER`. The dev
  shell's `CARGO_TARGET_*_LINKER` and a `CARGO_TARGET_DIR` pass.
  The local check and CI so build the test profile alike, incremental as the dev shell leaves it,
  and a stack margin that passes one passes the other.
- `xtask/stack-ratio.sh TEST...`, in the dev shell: for each named test of adtb-sim's `server`
  binary that runs its body in a child on a stack it sets, binary-searches the least
  `RUST_MIN_STACK` the child passes on in the test and the dev profile and prints both and their
  ratio. The stand-in stacks in `server_adhoc.rs` are 2 MiB over that ratio with a margin.
- A test binary caps its own heap: `crates/adtb-heap-cap`, a counting global allocator that each test binary links by naming the crate, with `extern crate adtb_heap_cap as _;` in its root when nothing else names it, aborts the process past 1.5 GiB of live heap, charging each allocation its malloc chunk. A test that needs more calls `adtb_heap_cap::raise_cap(BYTES)` first and declares `threads-required` in `.config/nextest.toml` of at least the cap over the default rounded up; `every_raised_test_holds_its_slots` fails otherwise. `ADTB_TEST_HEAP_CAP` overrides everything, in bytes. It holds for a test binary run directly and for the programs a test build makes: `adtb` under `adtb-shell`'s `testing` feature, which a run without `--features adtb-shell/testing` leaves off, `adtb-codegen` and `adtb-conformance`. The cap is per process and assumes nextest: plain `cargo test` shares a process across a binary's tests and can abort falsely, so set `RUST_TEST_THREADS=1` for a direct run. `cargo build --workspace` has no cap, but a build with `--all-features` or `adtb-shell/testing` does: a `target/debug/adtb` it leaves aborts at the cap and obeys the variable until rebuilt. Miri has none. Page memory, C allocations and freed memory malloc retains are not counted. A new test binary that does not name it, or a program of a test build without the cap, fails `every_test_binary_has_the_heap_cap`.
- `cargo conformance [ARGS]`, from the workspace root: the snapshot runner (an alias in
  `.cargo/config.toml` for the `adtb-conformance` binary in the test profile, heap capped, with the `scripts` feature). With no ARGS it runs every conformance file under
  `conformance/` on the reference and the engine and every engine script under
  `crates/adtb-sim/scripts/` on the engine, and prints each failing case with its differences,
  rows as a diff. `--file-name PATH` (a file or a directory, repeatable), `--include PATTERN`,
  `--reference` or `--engine`, `--jobs N`, `--fail-fast`; `--update` writes the rows each
  differing directive got in place of its expected rows, the reference's for a conformance file;
  `--update=all` also writes the refusal it got in place of the one it states, and for a `plan`
  step the plan's value of each member where it differs, all or nothing per case. `--parity` runs each case in process and through
  the Rust client (`adtb-client`) to a server over the simulated network instead, compares each
  operation's rows, refusal, completion position and attempts, prints the operations compared, the
  steps with no wire form by kind and the messages of wire.md's parity table sent, and with every
  case selected fails when no case sends one of them. A case
  `crates/adtb-conformance/parity-differs.txt` lists with its first difference passes only while it
  differs; one listed as `hangs:` is skipped. The script directives are in the doc
  comment of `crates/adtb-conformance/src/scripted/mod.rs`.
- `cargo conformance probe --schema FILE [--data FILE] [--explain] [--checks NAME] TEXT`: check a text and
  run it on the reference and the engine side by side; `--checks app::c` prints the plan of each
  incremental check of constraint `c`, the text then optional.
- `cargo xtask check` regenerates the grammar in `tools/tree-sitter-adtb/` into
  `target/tree-sitter/generated`, fails on a difference from the checked in `src/` (`scanner.c`
  aside), and runs `tree-sitter test` over its corpus and highlight tests. The tests of
  `adtb-tree-sitter`, in the suite, compare it with `adtb-lang` over the spec and conformance
  texts and the front end fuzzer's programs.
- `cargo xtask check` runs clippy over adtb-sys under `--cfg adtb_loom`, then the Loom models
  of the page state word and of waits for a lock, its unit tests built with that cfg into
  `target/loom`, then adtb-sys's unit tests under Miri with the nightly toolchain in `ADTB_NIGHTLY_BIN`, which the dev shell
  sets; the stable one stays the default. Warm and alone, Loom takes about 2 s and Miri about 30 s
  on one core; beside the suite, Miri's one core is shared and it takes about three times as long.
- `cargo xtask check` counts the tokens of every Rust source of the workspace as
  `rust-code-analysis-cli`, which the dev shell puts on PATH, counts its Halstead length, its
  operators and operands: layout, comments and name lengths do not count, and code inside a
  macro's token tree counts about a fifth less. It counts each `.rs` file git tracks or would
  track and each file a member's module tree reaches through `mod`, a literal `#[path]` or a
  literal `include!`. A literal `#[path]` or `include!` naming a file outside its member or no `.rs`
  file fails it, as do a `#[path]` naming no string literal and a source in no workspace member.
  A site the stage cannot resolve fails it unless `[unresolved]` in `lint/size.toml` lists it, and
  the file it reaches is not counted: an `include!` of anything but a string literal, such as build
  output under `OUT_DIR`, a `#[path]` under `cfg_attr`, a `use` of `include`, a macro call whose
  tokens hold `mod` or `include`, and a `macro_rules!` body holding `mod`, `include`,
  `include_str`, `include_bytes` or `path`. A build script emitting `rustc-cfg=test`, which
  compiles `#[cfg(test)]` code into production, is held by review. Each member has a budget of
  production tokens and one of test tokens in `lint/size.toml`, a test-support crate only the test
  one. A source is test code when only a test target, or code under a `cfg` that implies `test` or
  the feature `testing`, reaches it, or when nothing reaches it and it lies under its member's
  `tests` directory, whatever its name. In a production source, an item, field, variant, match arm,
  statement or expression under such a `cfg` counts as test code too: the predicate the layers
  stage leaves code out by, and a `cfg` that does not parse implies neither. The stage fails on a
  production source that no longer parses with that code blanked.
  The stage fails on a member past either budget, on a source past 10000 tokens without an entry
  under `[over]` or past its entry, and on a source whose bytes under nodes the tool cannot parse,
  whose tokens may go uncounted, differ from its entry. With REVSET it also fails on an entry
  above the one at the parent of REVSET's root, so a budget rises only as a maintainer's act on
  main; without REVSET, as in CI, a raised entry passes, as a raised lint allowlist entry does.
  `cargo xtask size [--against REV] [--counts]` runs the stage alone; `--counts` prints the budget
  for the tree.
- `cargo xtask check` reads with syn the module tree of each library and binary of every package
  whose manifest lacks `test-support = true`, leaving out code under a `cfg` that implies `test` or
  the feature `testing`. Each crate with more than two top-level modules lists them, lowest first,
  under `[order]` in `lint/layers.toml`; the stage fails on a top-level module the order lacks and
  on one it lists that is gone. The crate root's own items form the layer `crate`, above every
  top-level module. adtb-lang's `elab` and `evolve` are gated one level deeper: the keys
  `"adtb-lang::elab"` and `"adtb-lang::evolve"` under `[order]` list each one's child modules,
  lowest first, each module below a child counted in it, and the stage fails on a child the order
  lacks and on one it lists that is gone; the module's own items form the layer `self`, below every
  child, a re-export among them counts nothing, and references to or from modules outside it count
  only at the crate level. The levels differ because a gated module's own items hold the state and
  types every child names, while a crate root is the facade over its modules. Each path the code
  writes, in a `use`, in place, in a macro's tokens or as a macro's name, resolves through the
  crate's imports, re-exports, glob imports, `extern crate self` aliases, `#[macro_export]` and the
  textual scope of `#[macro_use]` modules to the module that defines what it names, so a re-export
  charges the defining module, never the one passing the name on; a macro's name or path names only
  a macro, any other bare name outside a `use` only an item, never a module; a glob import also
  names the module it reaches into. A local binding shadows a bare name as a value only: a
  parameter of a function or closure, or a name a `let`, match arm, `if let`, `while let` or `for`
  pattern binds. A pattern's bare name that names a constant, static, unit or tuple struct or
  variant in scope is a reference to it, not a binding. A method call writes no path and counts nothing: a call on a
  value of a type from a module above counts only where that type or its trait is named. Each
  distinct pair of a module and an item or module it names counts once, and `[upward.CRATE]`, or
  `[upward."CRATE::MODULE"]` for a gated module, holds, for each pair of layers FROM and TO with TO
  above FROM, how many of FROM's references reach TO: the stage fails when a pair holds more or
  fewer. A macro it cannot place that is no standard macro or path into a dependency, an `include!`
  or `use` of `include` that `[unresolved]` in `lint/size.toml` does not list, a `#[path]` on or
  inside an inline module and a module declared in a block fail it. It also fails when the build of
  a package without `test-support = true`, with its default features or any other feature but
  `testing`, reaches through its dependencies other than development ones a
  test-support package or a feature `testing` of any package, read from `cargo
  metadata --offline`. With `testing` on it may reach `adtb-sim` alone, which may depend on `adtb-sys`
  alone of the workspace, but that `adtb-shell` and `adtb-codegen` each link `adtb-heap-cap`: the
  entries of `EXCEPTIONS` in `xtask/src/layers/edges.rs`. With REVSET it also fails on an entry above the one at the parent of REVSET's
  root. `cargo xtask layers [--against REV] [--counts]` runs the stage alone; `--counts` prints the
  file for the tree.
- `cargo xtask check` runs the damage search under `--profile damage`: one case of each page
  kind and fault, unsteered, with its pairs and its concurrent tier. `--profile deep` runs 32
  cases of each, steers write-outs toward rows still unasked, and alone fails on a row of the
  stated table no case asked and on a lasting unreadable page that no restart read again.
- `mdbook build`, `mdbook serve` and `lychee --offline --include-fragments` build, serve and
  link-check the documentation site. A new page under `docs/manual`, `docs/spec` or `docs/design`
  goes in `docs/SUMMARY.md`; the repository stage of `cargo xtask check` fails otherwise.

## Invariants and fixes

Before writing code a correctness rule depends on, state the rule and what enforces it: the type system, a lint, a test that searches, or nothing with a written reason. Prefer them in that order.

- Do not stand a string or a position in for identity, or a panic in for an error, or a per-path check in for one gate.
- An unknown, blank or unparsed case fails closed. Never map it to the nearest harmless variant or answer it with a broad fallback.
- Build a refusal where the fact that failed is known, naming what it is about. A lookup serving several callers says which thing it missed; no caller guesses a message or a blame.
- A bug fix's report states its cause and what stops the next instance of that cause. Fix the cause when it is in reach. If a fix only handles the input in hand, say so.
- A limit states the rule it comes from, not only the value that passes today.

## Test value

A test earns its place by checking behaviour a user or caller relies on, at the level where that contract is stated, that no stronger test already covers. That is a judgement made when writing and reviewing it. Being able to fail is not enough: a test of a constructor fails when an assignment is deleted and is still worthless. Do not break code on purpose to prove a test can fail.

Prefer structure to a test: make a defect impossible or obvious with a type, a single gate or a simpler design, and test only what structure cannot carry. Test through the runners (`cargo conformance` scripts). Internal state is tested by printing it in a probe section; its expected text is a reviewed snapshot, and a change to it is reviewed as a diff. An answer a contract fixes (rows, refusals, findings) is checked against an expected value from outside the engine. A Rust test stays in the crate only for a search, an interleaving, or a function checked over every input. A bug fix tests the contract the bug broke across its class, not only the input in hand. Name the contract each new test checks. A unit test of `foo/mod.rs` goes in `foo/tests.rs`, declared `#[cfg(test)] mod tests;`, one of a leaf `foo.rs` in `tests/foo.rs` beside it, declared with `#[path]`, and either in an inline `mod tests` when short; a whole-database test goes under the member's `tests/` directory. A file named `*_tests.rs` fails the repository stage. Every test costs iteration time: it lengthens the Rust build and the suite every change waits on. When a subsystem needs many tests, simplify the subsystem before adding to them.

A test failure is evidence to assess, not an automatic requirement. Before
changing behavior or architecture to satisfy it, identify the governing contract
and whether the defect is in the implementation, expectation or test harness.
Correct tests that preserve bugs or unjustified implementation details. Identify
constraints imposed by the user or the maintainer's adopted rulings separately from track-local
choices; do not silently relax the former. State migration compatibility
constraints separately from lasting contracts; those scope choices can be
reconsidered. Public contract changes still need a ruling from the
maintainer. Record material decisions in the change's description; routine
fixes need no new artifact or approval.

- Assert the exact outcome: the refusal reason and value, not `is_err` or a substring. Do not compare two answers only with each other when both could be the same wrong answer. Do not repeat the code's own predicate as the expected value. An expected value comes from outside the code under test, except a probe's reviewed snapshot of internal state.
- A loop or sweep checks that it ran, and that it reached the case it is for, with a floor of at
  least 1 in every profile that runs it: a floor scaled by the profile can round to 0. No `|| true`, ignored results or skipped conditions on what is under test. A script's check must report its failure.
- A test of a mechanism that runs beside the code under test (a worker, a pacer, a sweep, an interleaved command) asserts the mechanism ran where the property needs it. Work it cannot observe, such as work after the last measured step, counts as unmeasured, not as zero.
- A name claims only what the test checks.
- For a general property, write the test that searches: every op, every interleaving, generated pairs, n against 2n. One input from a review confirms that input alone.
- Do not pin a detail no contract states, or test the standard library, a derive or a getter. Do not add what a stronger test in the same binary covers. When removing a test, name its valid property and retained or replacement coverage, or explain why its assertion has no contractual property to preserve.

## Public repository

This repository is public. Keep the maintainer's machine details out of tracked files and commit
messages: disks, partitions, other installs, hardware and home paths. Keep them in untracked
local files.

## Comments and reviews

- Default to no comments. Keep comments for non-obvious invariants.
- Stop when the fact is stated; omit appended rationale and conversational
  history. No em dashes, external citations, rule IDs or Markdown bold in
  comments.
- Write doc comments in the imperative, or as "Returns ...". State real
  contracts as labelled preconditions and postconditions. A postcondition
  holds on every return, an early one included.
- Preserve existing `TODO`, `FIXME`, `IMPROVE` and `NOTE` comments through
  refactors. Do not invent speculative notes on the maintainer's behalf.
- An `#[expect]` reason states what would have to change to remove it.
- A doc, comment, test name or report claims only what the code or a command
  shows. "No behaviour change", "held by the type" and "every X" each need that evidence.
- Before finishing, read the diff and run `cargo xtask lint`.

## Specification

The spec is `docs/spec/`, one file per part; `README.md` there is the
index and assigns each topic to one file. Every part is normative and
states only behaviour users and clients observe, declaratively. Where
sources disagree: the conformance suite, then `semantics.md`, then the
other parts. A spec change that contradicts one of the maintainer's
adopted rulings needs a new ruling from the maintainer first. Examples follow `syntax.md`.

Contracts between subsystems live in `docs/design/`, one file per
boundary; a subsystem relies only on what its counterpart's design
file states. Behaviour inside one subsystem lives with its code. A
rule belongs to the lowest tier that can observe it. Treat any spec
change an implementation asks for as suspect: patch the spec only for
undecided or contradictory observable behaviour, never to promote an
internal choice into a promise. A change that adds behaviour users observe, a
refusal or where a result goes, states it in the spec part that owns it.

## Design rulings

Code follows the maintainer's adopted rulings. A change that contradicts
one is a design change and needs a new ruling from the maintainer first.

The settled core, as of the maintainer's adopted rulings (the rulings are
the authority; this is a summary):

- Substrate: a new engine with its own pager, not a layer over another
  database or a KV store. The spec states guarantees over constructor
  relations; heaps and pages are implementation.
- Model: a relation is a variable holding a set of values of a nominal
  type. Every relation is a sum; a record is a one-constructor sum.
  Sums are closed and disjoint-total; overlap is relationships to sums.
  No NULL: optionality is a constructor, and Option is a library sum.
  Identity is a declared key, one key across a sum's constructors. A
  reference is the target key typed by its constructor set, only as a
  direct field. No collection fields; many-valued facts are relations.
- Query language: comprehensions over sets with nested results, a
  fixpoint binder, stratified negation, higher-order functions
  normalised before planning. `match` is exhaustive with every
  constructor named (wildcards only on scalars); it means a disjoint
  union of arm queries over constructor relations and executes as one
  union-index probe routed by constructor. No SQL surface.
- Writes: queries are pure; a write is a change set (inserted and
  deleted relations per constructor) applied as one multiple
  assignment. Retag is assigning a value of another constructor.
- Constraints: every constraint is a query that must return nothing,
  holds at every statement boundary, and is admitted only with an
  index-bounded incremental check.
- Indexes, uniques and FK targets range over constructor sets. One heap
  per constructor; union index entries sort as (key, ctor id, tid),
  ctor ids never reused.
- Engine: serializable only, by SSI over in-heap MVCC with 64-bit xids,
  redo-only WAL with full-page images, B-link trees with optimistic lock
  coupling, vmcache over one database file with direct I/O, adaptive
  push-based morsel execution over Arrow batches.
- Evolution: typed schema modification operators closed under inverses,
  scripts as escape hatch; registered queries are rechecked on change;
  readers upgrade before writers use a new constructor. The log holds
  only author-written migrations; bundle retirement and leases are
  deployment state. Bundles (FAMILY-VERSION) pin versions; ad hoc text
  may write, audited.

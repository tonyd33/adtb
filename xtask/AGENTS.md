# xtask

The `cargo xtask` commands: `check`, `test`, `lint`, `size`, `layers` and their stages.

- Build every cargo call with `Workspace::cargo`, or `Workspace::cargo_of` for another cargo
  such as the nightly one Miri runs under. Both pass `--locked`, so a stale `Cargo.lock` fails
  the check instead of being rewritten. `Workspace::fmt` and `Workspace::shear` are the two calls
  without it: `cargo fmt` resolves no dependencies and refuses `--locked`, and `cargo shear`
  refuses the `--manifest-path` they add and takes `--frozen`, which holds `--locked`. `test::reuse` runs nextest over a listing
  `test::build` wrote, builds nothing and cannot take `--locked`.
  The lint query `lint/cargo-calls.tql` finds a cargo command made any other way, `Workspace::find`
  aside, which runs before a `Workspace` exists and passes `--locked` itself. It catches only a
  program written as the word `cargo`, a literal or a variable so named; review catches any other
  spelling.
- The `xtask` and `conformance` aliases in `.cargo/config.toml` pass `--locked` too.
- Each case of the layers stage is a workspace under `xtask/tests/layers`, its `expected` the
  problems the stage prints for it, one a line, written by hand.

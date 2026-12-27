# The pager, its log and recovery

The contract with heaps, indexes, replication, backup and verify is
[storage.md](../../../../docs/design/storage.md). Its tables of damage kinds and shape codes are
the on-disk format another binary reads: change a code there and in the decoder together; the
tests of `damage_log.rs` read both tables from it.

- Every page record is logged by `Append::change_page`, reached through `Pager::apply` or
  `apply_freeing` everywhere but `quarantine.rs`; `PageExclusive::change`, `Pager::change` and
  `update_with` reach it so. A new writer of pages goes through them.
- Whether a page is allocated is read through `bitmapped` alone; `read_map` stays in `alloc.rs`.
- A frame `admit_unchained` read in while the bitmap called its page free may next change only
  by an image that starts a chain; `DirtyTable::changing` panics otherwise.
- A failed storage operation panics only through `fatal`; the row `storage_io_panics` of
  `lint/rules.toml` finds any other panic over one.
- A decode of page, block or dump bytes returns the damage naming the page, block or part, never
  a panic; the ratchet row `decode_panics` of `lint/rules.toml` counts the panics left in the
  decoders, which guard values the engine built or a surface only tests reach.
- The latch bound and the pool's frame reserve are sums over every holder, the daemons
  included. A new holder of a latch or a frame raises the sum it belongs to, and a test runs every
  holder at its bound at once.
- A value standing for a held resource gives it back on drop, or cannot be dropped unconsumed.
- A lock held while another lock or a page latch is waited for has a rank in the table of
  `crates/adtb-store/src/ranks.rs`, whose text order is the order of all of the engine's locks; any
  other is a leaf. State a lock order there, not in a comment.
- The engine's tests that open a database sit in `crates/adtb-sim/tests/storage/`,
  `crates/adtb-sim/tests/maintenance/` and `crates/adtb-sim/tests/export/`; those that need a
  private item of `adtb` in
  `crates/adtb/src/tests/storage/`, `crates/adtb/src/api/tests/`,
  `crates/adtb/src/api/compact/tests/` and `crates/adtb/src/write/tests/`; those of a pager alone
  in `crates/adtb-store/src/storage/tests/`, but those of log recycling that verify what a file holds,
  in `crates/adtb-sim/tests/storage/log_recycling.rs`.

Tests: `cargo nextest run -p adtb-store -E 'test(/^storage::/)'`;
`cargo nextest run -p adtb-sim --test storage --test maintenance --test export`;
`cargo nextest run -p adtb --lib -E 'test(/^(tests::storage|(api|api::compact|write)::tests)::/)'`; the scripts under
`crates/adtb-sim/scripts/faults/`. The damage search, `crates/adtb-sim/tests/storage/damage_search/`,
runs one case of each page kind and fault under `cargo xtask test --profile damage`. Under
`cargo xtask test --profile deep -E 'binary(=storage) and test(/^damage_search::/)'` it runs 32
cases of each and 4 that reach each cell, fails on a row of the mark table no case asked, and
needs two cases of each second fault. The pager crash table's cells run only under deep:
`cargo xtask test --profile deep -E 'package(=adtb-store) and test(/^storage::tests::pager::every_cell_/)'`.

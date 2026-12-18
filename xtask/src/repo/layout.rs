//! The test layout: a unit test of `foo/mod.rs` sits in `foo/tests.rs`, one of a leaf `foo.rs` in
//! `tests/foo.rs` beside it, declared with `#[path]`, either in an inline `mod tests` when short, and
//! a whole-database test under its member's `tests` directory. The stage reads file names only: a
//! tracked file named `*_tests.rs` fails it, and every other placement is held by review.

use super::Tree;

const SUFFIX: &str = "_tests.rs";

const FIX: &str = "put a unit test of foo/mod.rs in foo/tests.rs, declared `#[cfg(test)] mod tests;`, \
     one of a leaf foo.rs in tests/foo.rs beside it, declared `#[cfg(test)] #[path = \"tests/foo.rs\"] mod tests;`, \
     either in an inline `mod tests` when short, and a whole-database test under the member's tests directory";

/// Returns a line for each tracked file named `*_tests.rs`.
pub(super) fn problems(tree: &Tree) -> Vec<String> {
    tree.files
        .iter()
        .filter(|file| {
            file.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(SUFFIX))
        })
        .map(|file| format!("{}: a file named *{SUFFIX}: {FIX}", file.display()))
        .collect()
}

//! The test layout: a unit test sits in `foo/tests.rs` or an inline `mod tests`, a whole-database
//! test under its member's `tests` directory. A tracked file named `*_tests.rs` fails the stage.

use super::Tree;

const SUFFIX: &str = "_tests.rs";

const FIX: &str = "put a unit test in foo/tests.rs, declared `#[cfg(test)] mod tests;` from foo.rs, \
     or in an inline `mod tests` when short, and a whole-database test under the member's tests directory";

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

//! The variables by which `cargo xtask` tells the tests it starts what it built and what to write.

/// The variable naming the listing of the test binaries `cargo xtask` built.
pub(crate) const TEST_BINARIES: &str = "ADTB_TEST_BINARIES";

/// The variable naming the directory the parity tests write each case's trace under, unset on
/// every command but the check's suite.
pub(crate) const PARITY_TRACES: &str = "ADTB_PARITY_TRACES";

/// The variable whose presence has the parity tests send every engine script over the wire, unset
/// on every command but the suite of `check --all`.
pub(crate) const PARITY_EVERY: &str = "ADTB_PARITY_EVERY";

/// The variable set on every command `cargo xtask` starts.
pub(crate) const UNDER_XTASK: &str = "ADTB_UNDER_XTASK";

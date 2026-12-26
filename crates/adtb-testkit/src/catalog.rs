//! The catalog relations the tests of dumps, restores and compactions compare.

/// Every catalog relation the engine keeps in the file.
pub const EVERY: [&str; 28] = [
    "types",
    "constructors",
    "ctor_states",
    "value_states",
    "fields",
    "relations",
    "named_sets",
    "set_members",
    "indexes",
    "index_ctors",
    "constraints",
    "functions",
    "defaults",
    "computed",
    "plans",
    "settings",
    "roles",
    "bundles",
    "registered",
    "feeds",
    "feed_members",
    "grants",
    "credentials",
    "peer_mappings",
    "audit",
    "migrations",
    "migration_ops",
    "migration_clauses",
];

/// The catalog relations the log alone fills, which a restore of the log reproduces.
pub const LOGGED: [&str; 14] = [
    "types",
    "constructors",
    "ctor_states",
    "value_states",
    "fields",
    "relations",
    "named_sets",
    "set_members",
    "indexes",
    "index_ctors",
    "constraints",
    "functions",
    "defaults",
    "computed",
];

/// The catalog relations of deployment state a dump carries.
pub const DEPLOYED: [&str; 10] = [
    "bundles",
    "registered",
    "feeds",
    "feed_members",
    "roles",
    "credentials",
    "grants",
    "peer_mappings",
    "settings",
    "audit",
];

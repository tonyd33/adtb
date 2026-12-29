//! Assign the catalog ids of a schema's objects.

#[cfg(test)]
mod tests;

mod key;
mod named;
mod objects;
pub use key::{KeyKind, ObjectKey, Owner};
pub use named::{anonymous_row, is_named, named_ids};
pub use objects::Object;
pub(crate) use objects::{ElementRefs, objects};
pub(super) use objects::{besides, declared, engine};
pub use objects::{keyed, placing};

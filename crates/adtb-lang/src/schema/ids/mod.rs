//! Assign the catalog ids of a schema's objects.

#[cfg(test)]
mod tests;

mod key;
mod named;
mod objects;
mod reach;
pub use key::{KeyKind, ObjectKey, Owner, forget};
pub use named::{anonymous_row, is_named, named_ids};
pub(crate) use objects::{ElementRefs, objects};
pub use objects::{Object, assign};
pub(super) use objects::{declared, engine};
pub use objects::{keyed, placing};

//! The reference interpreter: the test oracle for the engine.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod big;
mod boundary;
mod eval;
mod files;
mod num;
mod observe;
mod prim;
mod stmt;
#[cfg(test)]
mod tests;
pub mod textual;
mod time;
mod unicode;
mod value;
mod zone;

pub use eval::{Abort, Change, Closure, Database, Fault, Interpreter, Limit, R};
pub use files::{Files, Record, Records};
pub use observe::{Observe, Whole};
pub use stmt::{Outcome, Rejection, Stage, Supply};
pub use time::days_from_civil;
pub use value::Value;

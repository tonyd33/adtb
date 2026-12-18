//! The reference interpreter: the test oracle for the engine.
#![forbid(unsafe_code)]

mod big;
mod boundary;
mod eval;
#[cfg(test)]
#[path = "tests/fault.rs"]
mod fault_tests;
mod num;
mod observe;
mod prim;
mod stmt;
pub mod textual;
mod time;
mod unicode;
mod value;
mod zone;

pub use adtb_file::{Disk, Files, InMemory};
pub use eval::{Abort, Change, Closure, Database, Fault, Interpreter, Limit, R};
pub use observe::{Observe, Whole};
pub use stmt::{Outcome, Rejection, Stage, Supply};
pub use time::days_from_civil;
pub use value::Value;

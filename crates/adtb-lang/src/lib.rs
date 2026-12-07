//! The language front end: lexer, parser, checker, schema evolution and the typed kernel. No I/O.
#![forbid(unsafe_code)]

#[cfg(feature = "test-heap-cap")]
extern crate adtb_heap_cap as _;

pub mod analysis;
pub mod ast;
pub mod calendar;
pub mod canon;
pub mod capability;
pub mod check;
pub mod collation;
pub mod depends;
mod elab;
pub mod evolve;
pub mod ids;
pub mod kernel;
pub mod lex;
pub mod limit;
pub mod norm;
pub mod parse;
pub mod pattern;
pub mod permission;
pub mod privilege;
pub mod reads;
pub mod refs;
pub mod resolve;
#[cfg(any(test, feature = "testing"))]
pub mod sampled;
pub mod schema;
pub mod signature;
pub mod span;
pub mod textual;
pub mod translate;
pub mod types;
pub mod visit;

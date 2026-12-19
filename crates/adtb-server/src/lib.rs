//! The server of the wire protocol over the engine.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_lang as _;

mod link;
mod server;

pub use link::{Bounds, Service};
pub use server::{Server, Settings};

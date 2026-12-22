//! The wire protocol shared by the server and its clients, free of the engine.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_lang as _;

pub mod cert;
pub mod scram;
pub mod wire;

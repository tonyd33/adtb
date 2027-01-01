//! The server of the wire protocol over the engine.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod conn;
mod link;
mod seats;
mod server;
mod tls;

pub use conn::{Config, Wire};
pub use link::{Bounds, Origin, Served, Service, Settings, Turn};
pub use seats::Seat;
pub use server::{Endpoint, Server};
pub use tls::{ALPN, Secured, Tls};

//! Simulated storage, clock, randomness and scheduler, with fault injection.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

macro_rules! trace {
    ($trace:expr, $($line:tt)+) => {
        if let Some(text) = &mut $trace.0 {
            writeln!(text, $($line)+).expect("a text accepts every write");
        }
    };
}

/// The lines a simulation writes, when it keeps them.
#[derive(Debug)]
struct Trace(Option<String>);

mod check;
mod disk;
mod net;
mod plan;
mod rng;
mod sim;

pub use check::{Fate, Finding, FindingKind, Ledger, Recovered, Violation, check};
pub use disk::{Crashes, Recording};
pub use net::{NetFaults, Node};
pub use plan::{Action, Count, Match, Numbered, OpLog, Plan, Planned, Struck, Submitted};
pub use sim::{Config, Crash, Outcome, Sim, SimIo, SimRuntime};

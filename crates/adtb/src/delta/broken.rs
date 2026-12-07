use std::fmt;

use adtb_lang::kernel::Invalid;

use crate::{exec, plan};

/// A guarantee of the checker or the planner that compiling a schema's incremental checks finds
/// false.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Broken {
    /// Planning an incremental check breaks a guarantee of the checker or the normaliser.
    BoundedPlan(plan::Broken),
    /// Planning the whole query of a constraint or check breaks a guarantee of the checker or the
    /// normaliser.
    WholePlan(plan::Broken),
    /// Compiling a plan breaks a guarantee of the planner.
    Compile(exec::Broken),
    /// A constraint's normal form breaks a kernel typing rule or reads a variable nothing binds.
    IllTyped(Invalid),
    /// The program of a checked schema holds no term of the constraint or check of this
    /// qualified name.
    NoDenial(String),
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Broken::BoundedPlan(b) | Broken::WholePlan(b) => write!(f, "{b}"),
            Broken::Compile(b) => write!(f, "{b}"),
            Broken::IllTyped(e) => write!(
                f,
                "a constraint's kernel term {:?} satisfies its kind's typing rule: {}",
                e.at(),
                e.reason()
            ),
            Broken::NoDenial(name) => write!(f, "constraint or check {name} has a checked term"),
        }
    }
}

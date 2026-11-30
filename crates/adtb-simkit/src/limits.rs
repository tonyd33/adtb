//! The build limits a limit test drives: the shipped value under the nextest profile `deep`, and
//! a small one otherwise, so the test reaches both sides of the limit cheaply.

use adtb_lang::limit::{Held, Limit};
use adtb_testkit::profile;

/// Hold this process to the steps the permission analysis of one root takes at most.
pub fn permission_steps() -> Held {
    tested(&adtb_lang::permission::MAX_STEPS, 1 << 10)
}

/// Hold this process to the terms and steps a normalised root may spend whatever its size.
pub fn base_spend() -> Held {
    tested(&adtb_lang::norm::BASE_SPEND, 1 << 10)
}

/// Hold this process to the most nodes the types of all the terms of an ad hoc text may have
/// together.
pub fn text_type_nodes() -> Held {
    tested(&adtb_lang::check::MAX_TEXT_TYPE_NODES, 1 << 20)
}

/// Returns the most sums `1 + 1` a list may have within `steps` of the permission analysis, which
/// takes five steps a sum, less one.
pub fn sums_within(steps: usize) -> usize {
    (steps + 1) / 5
}

/// Hold `limit` to its shipped value under the nextest profile `deep` and to `small` otherwise.
fn tested(limit: &'static Limit, small: usize) -> Held {
    limit.hold(if profile::every_case() {
        limit.shipped()
    } else {
        small
    })
}

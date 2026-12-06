//! The build limits a limit test drives: the shipped value under the nextest profile `deep`, and
//! a small one otherwise, so the test reaches both sides of the limit cheaply.

use adtb_lang::limit::{Held, Limit};
use adtb_testkit::profile;

/// Hold this process to the spend a text may take whatever its length.
pub fn base_spend() -> Held {
    tested(&adtb_lang::limit::BASE_SPEND, 1 << 16)
}

/// Hold `limit` to its shipped value under the nextest profile `deep` and to `small` otherwise.
fn tested(limit: &'static Limit, small: usize) -> Held {
    limit.hold(if profile::every_case() {
        limit.shipped()
    } else {
        small
    })
}

use std::fmt::Write as _;

use crate::base::*;

pub(crate) fn show(out: &mut String, _: crate::write::Line) -> std::fmt::Result {
    dbg!(write);
    write!(out, "")
}

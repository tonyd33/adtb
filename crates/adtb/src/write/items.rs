use adtb_lang::capability::RootKind;
use adtb_lang::kernel::Tm;

use crate::plan::Pasts;

use super::Runs;

/// Normal forms of roots of one kind, with the normal program of each earlier version a read of
/// the past in them was typed at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Items<'a> {
    items: &'a [Tm],
    kind: RootKind,
    pasts: Pasts<'a>,
    runs: Option<&'a Runs>,
}

impl<'a> Items<'a> {
    pub(crate) fn new(items: &'a [Tm], kind: RootKind) -> Items<'a> {
        Items {
            items,
            kind,
            pasts: Pasts::default(),
            runs: None,
        }
    }

    /// Returns these items, the body of a registered call, running what `runs` holds and
    /// planning nothing.
    pub(crate) fn running(self, runs: Option<&'a Runs>) -> Items<'a> {
        Items { runs, ..self }
    }

    /// Returns what the items run in place of planning, `None` when they plan.
    pub(crate) fn runs(self) -> Option<&'a Runs> {
        self.runs
    }

    /// Returns these items with `pasts` the programs of the earlier versions they read.
    pub(crate) fn with_pasts(self, pasts: Pasts<'a>) -> Items<'a> {
        Items { pasts, ..self }
    }

    /// Returns `items` in place of these, of the same kind and reading the same versions.
    pub(crate) fn over(self, items: &'a [Tm]) -> Items<'a> {
        Items { items, ..self }
    }

    pub(crate) fn kind(self) -> RootKind {
        self.kind
    }

    pub(crate) fn pasts(self) -> Pasts<'a> {
        self.pasts
    }
}

impl std::ops::Deref for Items<'_> {
    type Target = [Tm];

    fn deref(&self) -> &[Tm] {
        self.items
    }
}

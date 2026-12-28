use adtb_lang::capability::RootKind;
use adtb_lang::kernel::Tm;
use adtb_lang::limit::Purse;

use crate::plan::Pasts;

use super::{Leave, Origin};

static AD_HOC: Origin = Origin::AdHoc(Purse::none());

/// Normal forms of roots of one kind, with the normal program of each earlier version a read of
/// the past in them was typed at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Items<'a> {
    items: &'a [Tm],
    kind: RootKind,
    pasts: Pasts<'a>,
    origin: &'a Origin,
    /// Whether their inserts fill each record of their source, and not each element of the set
    /// of the records.
    by_record: bool,
}

impl<'a> Items<'a> {
    pub(crate) fn new(items: &'a [Tm], kind: RootKind) -> Items<'a> {
        Items {
            items,
            kind,
            pasts: Pasts::default(),
            origin: &AD_HOC,
            by_record: false,
        }
    }

    /// Returns these items, of a text of `origin`.
    pub(crate) fn of(self, origin: &'a Origin) -> Items<'a> {
        Items { origin, ..self }
    }

    /// Returns what the items' text is.
    pub(crate) fn origin(self) -> &'a Origin {
        self.origin
    }

    /// Returns these items with `pasts` the programs of the earlier versions they read.
    pub(crate) fn with_pasts(self, pasts: Pasts<'a>) -> Items<'a> {
        Items { pasts, ..self }
    }

    /// Returns these items, their inserts filling each record of their source when `leave` is a
    /// bulk load's: a staged row is a row, equal to another or not.
    pub(super) fn under(self, leave: &Leave) -> Items<'a> {
        Items {
            by_record: leave.loads(),
            ..self
        }
    }

    pub(super) fn by_record(self) -> bool {
        self.by_record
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

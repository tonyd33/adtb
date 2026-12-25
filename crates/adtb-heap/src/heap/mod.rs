//! Hold one heap per constructor: pages, slots, versions, large values and the visibility map.

mod blame;
mod chain;
mod dir;
mod fixed;
mod handle;
mod large;
mod named;
mod page;
mod prune;
mod rooted;
mod row;
#[cfg(any(test, feature = "testing"))]
mod scribble;
mod slotted;
mod stage;
mod undo;
mod version;
mod vm;
mod write;

#[cfg(test)]
mod tests;

pub use chain::{successor, walk};
#[cfg(any(test, feature = "testing"))]
pub use dir::planted::create_directories_with_fanout;
#[cfg(any(test, feature = "testing"))]
pub use handle::Laid;
#[cfg(test)]
pub use handle::Pruned;
pub use handle::{Headed, Heap, HeapNo, Link, Oversize, RowLimits, Slots, Version};
pub use large::{LargeStore, OvercountedHead};
#[cfg(any(test, feature = "testing"))]
pub use named::before_next_refusal;
pub use named::{OrphanEntry, refuse_named, vacant};
#[cfg(any(test, feature = "testing"))]
pub use page::{Slot, slots_of};
#[cfg(any(test, feature = "testing"))]
pub use row::Layout;
#[cfg(test)]
pub use row::Pointer;
pub use row::put_uvarint;
pub use row::{CtorType, FieldType, Unencodable};
#[cfg(any(test, feature = "testing"))]
pub use scribble::{Edit, scribble};
#[cfg(any(test, feature = "testing"))]
pub use undo::Tested;
pub use undo::{Abandons, UncheckedWriter, Undo, Undoable};
#[cfg(test)]
pub(crate) use version::HEADER_LEN;
pub use version::{Flags, Header};

use crate::key::{Tid, Value};
use crate::mvcc::{Conflict, SerialId, Serializer, Xid};
use crate::steps::Change;
use crate::storage::PageError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Page(PageError),
    /// The version a write targets changed between its write check and its exclusive latch.
    Changed(Conflict),
    /// A version of `len` bytes is longer than the `limit` a page holds, even with its large
    /// values out of line.
    TooLarge {
        len: usize,
        limit: usize,
    },
    /// The heap or store was opened at page 0, with no directory to take a page.
    NoDirectory,
    Unencodable(Unencodable),
    /// A retag named a heap outside the sum of the heap it moves a row from.
    OtherSum {
        from: u32,
        to: u32,
    },
}

impl From<PageError> for Error {
    fn from(e: PageError) -> Error {
        Error::Page(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Page(e) => write!(f, "{e}"),
            Error::Changed(_) => {
                f.write_str("the version a write targets changed before its exclusive latch")
            }
            Error::TooLarge { len, limit } => write!(
                f,
                "a version of {len} bytes is longer than the {limit} a page holds"
            ),
            Error::NoDirectory => f.write_str("the heap has no directory"),
            Error::Unencodable(e) => write!(f, "{e}"),
            Error::OtherSum { from, to } => {
                write!(f, "a retag from heap {from} names heap {to} of another sum")
            }
        }
    }
}

/// The failure of a refusal judged again under the page's exclusive latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Page(PageError),
    /// The page no longer holds what was judged of it, and the caller cannot read it again: a
    /// status lookup's version or chunk naming the writer is gone, or a write's stage was
    /// abandoned to latch the page.
    Gone,
}

impl From<PageError> for Refused {
    fn from(e: PageError) -> Refused {
        Refused::Page(e)
    }
}

impl Refused {
    /// Returns this refusal as the failure of a write to heap `heap`: a gone version as a write
    /// whose version changed.
    pub fn of_heap(self, heap: HeapNo) -> Error {
        match self {
            Refused::Page(e) => Error::Page(e),
            Refused::Gone => Error::Changed(Conflict::changed(heap.get(), Vec::new())),
        }
    }
}

/// A version a delete, update or retag gave its deleter, the change in its page.
#[must_use = "check the write against the SIREAD locks, or say why not with `unchecked`"]
#[derive(Debug, PartialEq, Eq)]
pub struct Superseded {
    heap: HeapNo,
    tid: Tid,
    change: Change,
}

impl Superseded {
    pub fn change(&self) -> Change {
        self.change
    }

    /// Record the write by `id` of this version against the SIREAD locks on it.
    pub fn check(self, ser: &mut Serializer, id: SerialId) -> Result<(), Conflict> {
        ser.write_at(id, self.heap.get(), self.tid)
    }

    /// Drop the token without a SIREAD check, for `why`.
    pub fn unchecked(self, _why: &impl UncheckedWriter) {}

    pub fn heap(&self) -> HeapNo {
        self.heap
    }

    pub fn tid(&self) -> Tid {
        self.tid
    }
}

/// A version to change, optionally requiring its header to remain unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteTarget {
    tid: Tid,
    expected: Option<Header>,
}

impl WriteTarget {
    /// Require the version at `tid` to retain `header` until its exclusive latch is held.
    pub fn checked(tid: Tid, header: Header) -> Self {
        Self {
            tid,
            expected: Some(header),
        }
    }

    /// Returns `current`, what holds the version, when there is one and `header` reads the header
    /// required from it. Fail as changed, a write of heap `heap`, otherwise.
    fn check<T>(
        self,
        heap: HeapNo,
        current: Option<T>,
        header: impl Fn(&T) -> Header,
    ) -> Result<T, Error> {
        let found = current.as_ref().map(header);
        match current {
            Some(held) if self.expected.is_none_or(|expected| Some(expected) == found) => Ok(held),
            _ => {
                let deleters = found.and_then(|h| h.writers.deleter());
                Err(Error::Changed(Conflict::changed(
                    heap.get(),
                    deleters.into_iter().collect(),
                )))
            }
        }
    }
}

/// The successor version `xid` writes of the version at `at`, holding `row`.
#[derive(Clone, Copy, Debug)]
pub struct Successor<'r> {
    at: WriteTarget,
    xid: Xid,
    row: &'r [Value],
}

impl<'r> Successor<'r> {
    pub fn of(at: impl Into<WriteTarget>, xid: Xid, row: &'r [Value]) -> Self {
        Successor {
            at: at.into(),
            xid,
            row,
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl From<Tid> for WriteTarget {
    fn from(tid: Tid) -> Self {
        Self {
            tid,
            expected: None,
        }
    }
}

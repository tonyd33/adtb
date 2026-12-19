use adtb_heap::heap::HeapNo;
use adtb_lang::ids::CatIndexId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HeapId(u64);

impl HeapId {
    /// Returns the id plans name heap `no` by.
    pub fn of(no: HeapNo) -> HeapId {
        HeapId(u64::from(no.get()))
    }

    /// Returns the heap id `raw` names, whether or not a heap has that number.
    pub const fn from_raw(raw: u64) -> HeapId {
        HeapId(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IndexId(u64);

impl IndexId {
    /// Returns the id plans name the index of catalog id `id` by.
    pub fn of(id: CatIndexId) -> IndexId {
        IndexId(id.raw())
    }

    /// Returns the index id `raw` names, whether or not an index has that id.
    pub const fn from_raw(raw: u64) -> IndexId {
        IndexId(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// An index into the builds of the query a step belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BuildId(u32);

impl BuildId {
    /// Returns the build id `raw` names, whether or not its query has that build.
    pub const fn from_raw(raw: u32) -> BuildId {
        BuildId(raw)
    }

    /// Returns the id of the build at `position` in its query's builds. Panics at 2^32 and past
    /// it, where a position no longer fits the `u32` a step names its build by.
    ///
    /// Preconditions: `position` is below 2^32.
    pub fn at(position: usize) -> BuildId {
        BuildId(u32::try_from(position).expect("a query holds fewer than 2^32 builds"))
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

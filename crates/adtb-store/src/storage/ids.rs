use crate::key::Tid;

/// A page id: the page's index in the data file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pid(u64);

impl Pid {
    /// The first page id that is not a file header copy.
    pub const FIRST_DATA: Pid = Pid(2);
    /// The stored link that names no page: page 0, a file header copy, which no structure links to.
    pub const NONE: Pid = Pid(0);

    /// Returns the page id `raw` names, whether or not the file holds that page.
    pub const fn from_raw(raw: u64) -> Pid {
        Pid(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the page that holds row version `tid`.
    pub fn of(tid: Tid) -> Pid {
        Pid(tid.page())
    }

    /// Returns the page after this one.
    pub const fn next(self) -> Pid {
        Pid(self.0 + 1)
    }

    /// Returns the page id `to_le_bytes` of `get` stored as `bytes`.
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Pid {
        Pid(u64::from_le_bytes(bytes))
    }
}

impl From<Pid> for u64 {
    fn from(pid: Pid) -> u64 {
        pid.0
    }
}

/// A byte position in the redo log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lsn(u64);

impl Lsn {
    /// The `prev` of a full-page image over a damaged page, whose last LSN cannot be known.
    pub const UNCHAINED: Lsn = Lsn(u64::MAX);
    /// The least log position.
    pub const MIN: Lsn = Lsn(0);
    /// The greatest log position.
    pub const MAX: Lsn = Lsn(u64::MAX);

    /// Returns the log position `raw` names, whether or not the log holds a record there.
    pub const fn from_raw(raw: u64) -> Lsn {
        Lsn(raw)
    }

    /// Returns the log position `to_le_bytes` of `get` stored as `bytes`.
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Lsn {
        Lsn(u64::from_le_bytes(bytes))
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the position after this one.
    pub const fn next(self) -> Lsn {
        Lsn(self.0 + 1)
    }

    /// Returns the position `bytes` after this one.
    pub const fn plus(self, bytes: u64) -> Lsn {
        Lsn(self.0 + bytes)
    }

    /// Returns the position `bytes` before this one.
    pub const fn minus(self, bytes: u64) -> Lsn {
        Lsn(self.0 - bytes)
    }
}

/// The number of a life: the log one open of a file to write appends, drawn at random.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Life(u64);

impl Life {
    /// The number of no life.
    pub const NONE: Life = Life(0);

    /// Returns the life `to_le_bytes` of `get` stored as `bytes`.
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Life {
        Life(u64::from_le_bytes(bytes))
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the life the random bits `raw` number, begun at `start` after `prev`. Lives that
    /// follow one another differ even where `raw` repeats.
    pub(super) fn drawn(raw: u64, prev: Life, start: Lsn) -> Life {
        let after = (prev.0 ^ start.0).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        Life(((raw ^ after) >> 1).max(1))
    }
}

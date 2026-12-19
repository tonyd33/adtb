/// A transaction id. Ids are assigned in increasing order and never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Xid(u64);

impl Xid {
    /// The id the encoding of [`Writers`](super::Writers) holds for a version no transaction deleted.
    pub const NONE: Xid = Xid(0);
    pub const FIRST: Xid = Xid(1);
    /// The ids no `begin` assigns, each free for a caller to give its own meaning.
    pub const SENTINELS: [Xid; 2] = [Xid(u64::MAX - 1), Xid(u64::MAX)];

    /// Returns the transaction id `raw` names, whether or not a transaction took it.
    pub const fn from_raw(raw: u64) -> Xid {
        Xid(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the transaction id `to_le_bytes` of `get` stored as `bytes`.
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Xid {
        Xid(u64::from_le_bytes(bytes))
    }

    /// Returns the id after this one.
    pub const fn next(self) -> Xid {
        Xid(self.0 + 1)
    }

    /// Returns the id before this one.
    pub const fn prev(self) -> Xid {
        Xid(self.0 - 1)
    }
}

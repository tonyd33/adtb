/// The id of a transaction: a random positive 63-bit integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxnId(i64);

impl TxnId {
    /// The id an error carries for work outside every transaction, which no transaction takes.
    pub const NONE: TxnId = TxnId(0);

    /// Returns the transaction id `raw` names, whether or not a transaction took it.
    pub const fn from_raw(raw: i64) -> TxnId {
        TxnId(raw)
    }

    /// Returns the id a client sent as the `u64` `wire`, `None` for one no transaction takes:
    /// zero or at least 2^63.
    pub fn from_wire(wire: u64) -> Option<TxnId> {
        i64::try_from(wire).ok().filter(|n| *n > 0).map(TxnId)
    }

    /// Returns the id as the `u64` a client is sent.
    pub fn to_wire(self) -> u64 {
        self.0.unsigned_abs()
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

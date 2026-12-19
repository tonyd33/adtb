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

    pub const fn get(self) -> i64 {
        self.0
    }
}

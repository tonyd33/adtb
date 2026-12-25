//! Encode index keys and entries, and hash values.

mod codec;
mod ctor_id;
mod entry;
mod hash;
mod ovarint;
mod value;

#[cfg(test)]
mod tests;

pub use codec::{DecodeError, Dir, EncodeError, KeySchema};
pub use ctor_id::{CtorId, catalog, stored};
pub use entry::{Entry, Tid};
pub use hash::{hash32, hash64};
pub use value::{
    AnonRecordType, AnonSumType, CtorType, F32, F64, KeyType, OrderKey, Scalar, SumType, Value,
    hex, hex_digits, listed, zone,
};

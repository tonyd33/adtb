//! Encode and decode the wire protocol: frames, primitives, message reassembly and values.

mod frame;
mod message;
mod primitives;
mod reassembly;
mod value;

pub use frame::{Chunks, Decoder, Direction, FAIR_CHUNK, Frame, Header, Kind, StreamId};
pub use message::{
    Begin, Bind, Call, CallOptions, CallText, ClientMessage, Commit, Durability, End, Format,
    HANDSHAKE_FRAME, Hello, LEAST_CREDIT, PREFACE, Param, Proto, Ready, Refusal, Refused, TextCall,
    auth_body, read_auth, read_nonce, read_opened, read_txn, rows_body,
};
pub use primitives::{Limits, Position, Reader, Space, Version, Writer};
pub use reassembly::{Message, MessageLimits, Reassembler};
pub use value::{Ctor, Ctors, DEPTH, Field, ResultType, Type, Value, decode, encode, levels};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Incomplete {
        needed: usize,
    },
    Overflow,
    NonCanonicalVarint,
    InvalidUtf8,
    NonNfcText,
    InvalidOption(u8),
    UnknownOption(u64),
    OptionOrder {
        previous: u64,
        actual: u64,
    },
    Limit {
        resource: &'static str,
        actual: u64,
        max: u64,
    },
    /// What was read takes more memory than its reader may.
    Memory {
        most: usize,
    },
    /// What was read takes memory its reader may not have now.
    NoRoom,
    InvalidFlags(u8),
    Reserved(u16),
    UnknownKind(u8),
    WrongDirection(u8),
    WrongStream {
        kind: u8,
        stream: u32,
    },
    KindChanged {
        stream: u32,
        expected: u8,
        actual: u8,
    },
    /// An End that does not state `incomplete` follows an unfinished message on its stream.
    Unfinished {
        stream: u32,
    },
    CompressedFrame,
    LengthMismatch {
        declared: u32,
        actual: usize,
    },
    DecoderFailed,
    TrailingBytes(usize),
    UnknownDescriptor(u8),
    InvalidOrdered(u8),
    DuplicateTag(u64),
    UnknownTag(u64),
    EmptySum,
    NonCanonicalFloat,
    SetOrder,
    NotOfType,
    /// A field of a message holds a value its message does not allow.
    InvalidField(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(super) fn limit(resource: &'static str, actual: usize, max: usize) -> Result<()> {
    if actual > max {
        Err(Error::Limit {
            resource,
            actual: actual as u64,
            max: max as u64,
        })
    } else {
        Ok(())
    }
}

//! What a request through a client fails with.

use adtb_sys::runtime::IoError;
use adtb_wire::scram;
use adtb_wire::wire::{self, Kind, Refused, Value};

use crate::{Request, prelude};

/// The constructor ids of `RetryReason`'s `Serialization` and `FatalReason`'s `Storage`.
const SERIALIZATION: u64 = 59;
const STORAGE: u64 = 107;

/// What a client does about a failure: the constructor of the prelude sum `Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Retry,
    Rejected,
    Fatal,
}

/// An Error message the server sent after Ready: one value of the prelude sum `Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub class: Class,
    /// The constructor id of the reason.
    pub reason: u64,
    /// The value's encoding, the class's tag first.
    pub value: Vec<u8>,
}

impl Failure {
    /// Returns the failure an Error body after Ready holds.
    ///
    /// Errors: those of the primitives and `TrailingBytes`, and those of decoding a value:
    /// `UnknownTag` for a class the prelude's `Error` lacks or a reason its class lacks.
    pub fn read(body: &[u8]) -> Result<Failure, wire::Error> {
        let (error, value) = prelude::read(prelude::error(), body)?;
        let Value::Ctor { tag, fields } = error else {
            return Err(wire::Error::NotOfType);
        };
        let [Value::Ctor { tag: reason, .. }] = fields[..] else {
            return Err(wire::Error::NotOfType);
        };
        let class = match tag {
            prelude::RETRY_ID => Class::Retry,
            prelude::REJECTED_ID => Class::Rejected,
            prelude::FATAL_ID => Class::Fatal,
            tag => return Err(wire::Error::UnknownTag(tag)),
        };
        Ok(Failure {
            class,
            reason,
            value: value.to_vec(),
        })
    }

    /// Returns whether it is `Retry { Serialization }`, which a client answers by running its
    /// transaction again.
    pub fn is_serialization(&self) -> bool {
        self.class == Class::Retry && self.reason == SERIALIZATION
    }

    /// Returns whether it is `Fatal { Storage }`, which leaves in doubt whether the request
    /// committed. The one other failure that can answer a request that committed, `Rejected {
    /// RequestCommitted }`, says that it did.
    pub fn is_storage(&self) -> bool {
        self.class == Class::Fatal && self.reason == STORAGE
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A socket op failed: the connect refused or found nothing, or the connection reset.
    Io(IoError),
    /// A send failed before it wrote any byte of its message.
    Unwritten(IoError),
    /// The server closed the connection before the reply.
    Closed,
    /// Nothing arrived within the client's wait.
    TimedOut,
    /// The request states what has no encoding, such as text not in NFC. Nothing of it was sent.
    Unencoded(wire::Error),
    /// The server's bytes break the protocol.
    Malformed(wire::Error),
    /// The server sent a message no request takes, which closes the connection.
    Unexpected { stream: u32, kind: Kind },
    /// The server refused the handshake, for one of its protocol with the version of this client
    /// after what the server says.
    Handshake(Refused),
    /// The TLS session failed: the server's certificate is not trusted, or a record is bad.
    Tls(String),
    /// The server's SCRAM messages do not prove it holds the role's verifier.
    Scram(scram::Failure),
    /// A SCRAM mechanism was asked for over TCP without TLS.
    Plaintext,
    /// The server's certificate is signed by an algorithm whose channel binding data the client
    /// cannot derive.
    Unbindable,
    /// The server answered the request with Error on the request's stream.
    Server(Failure),
    /// The server ended the connection with Error on stream 0, which answers no request.
    Ended(Failure),
    /// A Commit carrying a request number whose outcome the client cannot know, for `cause`.
    /// Send `request` again, on a new connection of the same client id when this one is lost:
    /// its reply says whether it committed.
    Unsettled {
        request: Box<Request>,
        cause: Box<Error>,
    },
}

impl Error {
    /// Returns whether a request carrying a number may have committed although the client got no
    /// reply saying so: a failure after the client wrote a byte of it and before the server's
    /// answer on its stream, and `Fatal { Storage }` there. A Begin, a Rollback and a call inside
    /// an interactive transaction commit nothing, whatever this returns.
    pub fn is_unsettled(&self) -> bool {
        match self {
            Error::Server(f) => f.is_storage(),
            Error::Unwritten(_)
            | Error::Unencoded(_)
            | Error::Handshake(_)
            | Error::Scram(_)
            | Error::Plaintext
            | Error::Unbindable => false,
            Error::Io(_)
            | Error::Closed
            | Error::Ended(_)
            | Error::TimedOut
            | Error::Malformed(_)
            | Error::Unexpected { .. }
            | Error::Tls(_)
            | Error::Unsettled { .. } => true,
        }
    }

    /// Returns whether the server broke the protocol, which ended the connection.
    pub fn is_malformed(&self) -> bool {
        matches!(self, Error::Malformed(_) | Error::Unexpected { .. })
    }
}

impl From<wire::Error> for Error {
    fn from(e: wire::Error) -> Error {
        Error::Malformed(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

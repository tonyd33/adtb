//! What a request through a client fails with.

use adtb_sys::runtime::IoError;
use adtb_wire::scram;
use adtb_wire::wire::{self, Kind, Limits, Reader, Refused};

use crate::Request;

/// The constructor ids of the prelude sum `Error` and of `RetryReason`'s `Serialization` and
/// `Shutdown`.
const RETRY: u64 = 49;
const REJECTED: u64 = 50;
const FATAL: u64 = 51;
const SERIALIZATION: u64 = 59;
const SHUTDOWN: u64 = 481;

/// Returns whether the prelude sum of the reasons of `class` has the constructor id `reason`.
fn has_reason(class: Class, reason: u64) -> bool {
    match class {
        Class::Retry => matches!(reason, 59..=64 | 341 | 481),
        Class::Rejected => {
            matches!(reason, 66..=102 | 342..=345 | 372 | 460 | 465 | 467 | 469 | 471 | 474 | 475)
        }
        Class::Fatal => matches!(reason, 104..=107),
    }
}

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
    /// Errors: those of the primitives, and `InvalidField` for a class tag the prelude's `Error`
    /// lacks or a reason its class lacks.
    pub fn read(body: &[u8]) -> Result<Failure, wire::Error> {
        let limits = Limits {
            bytes: body.len(),
            items: body.len().saturating_add(1),
        };
        let mut r = Reader::new(body, limits);
        let value = r.bytes()?.to_vec();
        r.finish()?;
        let mut v = Reader::new(&value, limits);
        let class = match v.uvarint()? {
            RETRY => Class::Retry,
            REJECTED => Class::Rejected,
            FATAL => Class::Fatal,
            _ => return Err(wire::Error::InvalidField("class")),
        };
        let reason = v.uvarint()?;
        if !has_reason(class, reason) {
            return Err(wire::Error::InvalidField("reason"));
        }
        Ok(Failure {
            class,
            reason,
            value,
        })
    }

    /// Returns whether it is `Retry { Serialization }`, which a client answers by running its
    /// transaction again.
    pub fn is_serialization(&self) -> bool {
        self.class == Class::Retry && self.reason == SERIALIZATION
    }

    /// Returns whether it is `Retry { Shutdown }`, which a call the server stopped while its commit
    /// was being made is answered with.
    pub fn is_shutdown(&self) -> bool {
        self.class == Class::Retry && self.reason == SHUTDOWN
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
    /// The server's bytes break the protocol.
    Malformed(wire::Error),
    /// The server sent a message no request takes, which closes the connection.
    Unexpected { stream: u32, kind: Kind },
    /// The server refused the handshake.
    Handshake(Refused),
    /// The TLS session failed: the server's certificate is not trusted, or a record is bad.
    Tls(String),
    /// The server's SCRAM messages do not prove it holds the role's verifier.
    Scram(scram::Failure),
    /// A SCRAM mechanism was asked for without a password.
    NoPassword,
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
    /// answer on its stream, and `Retry { Shutdown }` there.
    pub fn is_unsettled(&self) -> bool {
        match self {
            Error::Server(f) => f.is_shutdown(),
            Error::Unwritten(_)
            | Error::Handshake(_)
            | Error::Scram(_)
            | Error::NoPassword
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

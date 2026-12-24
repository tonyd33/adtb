//! What the server may send next, from the first byte of a connection on: the messages of the
//! handshake, then the answers to the requests open.

use std::collections::{BTreeMap, VecDeque};

use adtb_wire::wire::{
    self, End, Kind, Limits, Message, Proto, Reader, Ready, Refused, ResultType, read_auth,
    read_nonce, read_opened,
};

use crate::error::{Error, Failure};
use crate::prelude;

/// The one protocol version the client offers.
pub(crate) const PROTO: Proto = Proto { major: 1, minor: 0 };

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    /// The Hello waits for its answer.
    Greeted,
    /// The server's challenge waits for the client's response.
    Challenged,
    /// The client's response waits for its answer.
    Answered,
    /// Ready came.
    Open,
}

/// A request whose final message has not come.
#[derive(Debug)]
struct Asked {
    kind: Kind,
    /// Whether a ResultType came.
    described: bool,
    /// The rows its whole messages count.
    rows: u64,
}

impl Asked {
    fn takes(&self, kind: Kind) -> bool {
        match (self.kind, kind) {
            (_, Kind::Error)
            | (Kind::Begin, Kind::TxnOpened)
            | (Kind::Call, Kind::Rows)
            | (Kind::CallText, Kind::ResultType) => true,
            (Kind::CallText, Kind::Rows) => self.described,
            (k, Kind::End) => k != Kind::Begin,
            _ => false,
        }
    }

    /// Check that `body`, of the End that answers it, reads and is the End of what came before.
    fn ended(&self, body: &[u8]) -> Result<(), wire::Error> {
        let end = End::read(body)?;
        if self.rows != end.rows {
            return Err(wire::Error::InvalidField("rows"));
        }
        if self.kind == Kind::Commit && end.commit.is_none() {
            return Err(wire::Error::InvalidField("commit"));
        }
        Ok(())
    }
}

/// Returns the count that starts the Rows message `r` holds. A set holds at most one element of no
/// bytes, so a count of more elements than bytes follow it is refused, a count of 1 aside.
fn counted(r: &mut Reader<'_>) -> Result<u64, wire::Error> {
    let count = r.uvarint()?;
    let max = r.remaining().len().max(1) as u64;
    if count > max {
        return Err(wire::Error::Limit {
            resource: "rows",
            actual: count,
            max,
        });
    }
    Ok(count)
}

/// The one gate every frame and message of the server passes.
#[derive(Debug)]
pub(crate) struct Streams {
    phase: Phase,
    /// Whether the Hello began a SCRAM exchange.
    scram: bool,
    asked: BTreeMap<u32, Asked>,
    /// The nonce of each Ping whose Pong has not come, in the order sent.
    pings: VecDeque<u64>,
}

impl Streams {
    pub(crate) fn new(scram: bool) -> Streams {
        Streams {
            phase: Phase::Greeted,
            scram,
            asked: BTreeMap::new(),
            pings: VecDeque::new(),
        }
    }

    /// Note that the client answered the server's challenge.
    pub(crate) fn answered(&mut self) {
        self.phase = Phase::Answered;
    }

    /// Note that a request of `kind` opens `stream`.
    pub(crate) fn opened(&mut self, stream: u32, kind: Kind) {
        let asked = Asked {
            kind,
            described: false,
            rows: 0,
        };
        self.asked.insert(stream, asked);
    }

    pub(crate) fn pinged(&mut self, nonce: u64) {
        self.pings.push_back(nonce);
    }

    /// Check that `stream` takes a frame of `kind` now, whether or not it ends its message.
    ///
    /// Errors: `Unexpected`.
    pub(crate) fn takes(&self, stream: u32, kind: Kind) -> Result<(), Error> {
        let taken = match (&self.phase, stream, kind) {
            (Phase::Greeted, 0, Kind::AuthChallenge) => self.scram,
            (Phase::Greeted | Phase::Answered, 0, Kind::Ready)
            | (_, 0, Kind::Error)
            | (Phase::Open, 0, Kind::Push) => true,
            (Phase::Open, 0, Kind::Pong) => !self.pings.is_empty(),
            (Phase::Open, 1..=u32::MAX, _) => {
                self.asked.get(&stream).is_some_and(|a| a.takes(kind))
            }
            _ => false,
        };
        if taken {
            Ok(())
        } else {
            Err(Error::Unexpected { stream, kind })
        }
    }

    /// Read `m`, whose frames its stream takes, but for the elements of Rows. Returns whether
    /// something waits for it: nothing does for a Push.
    ///
    /// Errors: `Malformed` for a body, `Unexpected` for the Pong of another Ping, and `Ended` for
    /// an Error on stream 0 after Ready.
    pub(crate) fn admit(&mut self, m: &Message) -> Result<bool, Error> {
        let (stream, body) = (m.stream.0, &m.body[..]);
        if self.phase != Phase::Open {
            match m.kind {
                Kind::Ready => {
                    self.offered(&Ready::read(body)?)?;
                    self.phase = Phase::Open;
                }
                Kind::AuthChallenge => {
                    read_auth(body)?;
                    self.phase = Phase::Challenged;
                }
                _ => drop(Refused::read(body)?),
            }
            return Ok(true);
        }
        if stream == 0 {
            match m.kind {
                Kind::Push => drop(prelude::read(prelude::notice(), body)?),
                Kind::Error => return Err(Error::Ended(Failure::read(body)?)),
                kind => {
                    if self.pings.pop_front() != Some(read_nonce(body)?) {
                        return Err(Error::Unexpected { stream, kind });
                    }
                }
            }
            return Ok(m.kind != Kind::Push);
        }
        let asked = (self.asked.get_mut(&stream)).expect("a stream that takes a kind is open");
        let limits = Limits {
            bytes: body.len(),
            items: body.len().saturating_add(1),
        };
        let mut r = Reader::new(body, limits);
        match m.kind {
            Kind::Rows => {
                asked.rows += counted(&mut r)?;
                return Ok(true);
            }
            Kind::ResultType => {
                ResultType::read(&mut r)?;
                r.finish()?;
                asked.described = true;
                return Ok(true);
            }
            Kind::TxnOpened => drop(read_opened(body)?),
            Kind::End => asked.ended(body)?,
            _ => drop(Failure::read(body)?),
        }
        self.asked.remove(&stream);
        Ok(true)
    }

    /// Check that `ready` grants only what the Hello offered.
    fn offered(&self, ready: &Ready) -> Result<(), wire::Error> {
        let granted = [
            ("proto", ready.proto == PROTO),
            ("features", ready.features.is_empty()),
            ("codec", ready.codec.is_empty()),
            ("final", self.scram || ready.last.is_empty()),
        ];
        match granted.into_iter().find(|(_, offered)| !offered) {
            Some((field, _)) => Err(wire::Error::InvalidField(field)),
            None => Ok(()),
        }
    }
}

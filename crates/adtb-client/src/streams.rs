//! The requests open on a connection and what the server may answer each with.

use std::collections::{BTreeMap, VecDeque};

use adtb_wire::wire::{End, Kind, Limits, Message, Reader, ResultType, read_nonce, read_txn};

use crate::error::{Error, Failure};

/// A request whose final message has not come.
#[derive(Debug)]
struct Asked {
    kind: Kind,
    /// Whether a ResultType came.
    described: bool,
}

/// The streams open after Ready.
#[derive(Debug, Default)]
pub(crate) struct Streams {
    asked: BTreeMap<u32, Asked>,
    /// The nonce of each Ping whose Pong has not come, in the order sent.
    pings: VecDeque<u64>,
}

impl Streams {
    /// Note that a request of `kind` opens `stream`.
    pub(crate) fn opened(&mut self, stream: u32, kind: Kind) {
        let described = false;
        self.asked.insert(stream, Asked { kind, described });
    }

    pub(crate) fn pinged(&mut self, nonce: u64) {
        self.pings.push_back(nonce);
    }

    /// Check that `m`, neither a Push nor an Error on stream 0, answers a request open: that its
    /// stream takes its kind now and, but for the elements of Rows, that its body reads.
    ///
    /// Errors: `Unexpected` for a kind its stream does not take and for any message on a stream
    /// that is not open, and `Malformed` for a body.
    pub(crate) fn admit(&mut self, m: &Message) -> Result<(), Error> {
        let (stream, kind) = (m.stream.0, m.kind);
        let unexpected = Error::Unexpected { stream, kind };
        if stream == 0 {
            let nonce = self.pings.pop_front().filter(|_| kind == Kind::Pong);
            let nonce = nonce.ok_or_else(|| unexpected.clone())?;
            return if read_nonce(&m.body)? == nonce {
                Ok(())
            } else {
                Err(unexpected)
            };
        }
        let Some(asked) = self.asked.get_mut(&stream) else {
            return Err(unexpected);
        };
        match (asked.kind, kind) {
            (_, Kind::Error) => drop(Failure::read(&m.body)?),
            (Kind::Begin, Kind::TxnOpened) => drop(read_txn(&m.body)?),
            (Kind::Call, Kind::Rows) => return Ok(()),
            (Kind::CallText, Kind::Rows) if asked.described => return Ok(()),
            (Kind::CallText, Kind::ResultType) => {
                let limits = Limits {
                    bytes: m.body.len(),
                    items: m.body.len().saturating_add(1),
                };
                let mut r = Reader::new(&m.body, limits);
                ResultType::read(&mut r)?;
                r.finish()?;
                asked.described = true;
                return Ok(());
            }
            (k, Kind::End) if k != Kind::Begin => drop(End::read(&m.body)?),
            _ => return Err(unexpected),
        }
        self.asked.remove(&stream);
        Ok(())
    }
}

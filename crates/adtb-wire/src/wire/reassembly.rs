use std::collections::BTreeMap;

use super::frame::{Frame, Kind, StreamId};
use super::message::End;
use super::{Error, Result, limit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageLimits {
    pub message_bytes: usize,
    pub buffered_bytes: usize,
    pub partial_streams: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub stream: StreamId,
    pub kind: Kind,
    pub body: Vec<u8>,
}

/// A message whose last frame has not come.
#[derive(Debug)]
struct Partial {
    message: Message,
    /// Whether it ends its stream in place of the rest of another message.
    cut: bool,
}

#[derive(Debug)]
pub struct Reassembler {
    limits: MessageLimits,
    partial: BTreeMap<StreamId, Partial>,
    buffered: usize,
}

impl Reassembler {
    pub fn new(limits: MessageLimits) -> Self {
        Self {
            limits,
            partial: BTreeMap::new(),
            buffered: 0,
        }
    }

    /// Append a validated, uncompressed frame, leaving state unchanged on error.
    /// Precondition: after decompression, clear compressed and set length to the decoded size.
    /// Retain other streams when a caller discards a malformed message's stream.
    ///
    /// An Error, and an End that states `incomplete`, end a stream whose message is unfinished and
    /// discard that message. Fail with `Unfinished` for any other End there and `KindChanged` for
    /// any other kind.
    pub fn push(&mut self, frame: Frame) -> Result<Option<Message>> {
        let header = frame.header;
        if header.compressed {
            return Err(Error::CompressedFrame);
        }
        if u64::from(header.length) != frame.body.len() as u64 {
            return Err(Error::LengthMismatch {
                declared: header.length,
                actual: frame.body.len(),
            });
        }
        let prior = self.partial.get(&header.stream);
        let begun = prior.map_or(0, |p| p.message.body.len());
        let cut = match prior {
            Some(p) if p.message.kind == header.kind => p.cut,
            Some(_) if matches!(header.kind, Kind::End | Kind::Error) => true,
            Some(p) => {
                return Err(Error::KindChanged {
                    stream: header.stream.0,
                    expected: p.message.kind as u8,
                    actual: header.kind as u8,
                });
            }
            None => false,
        };
        let joined = prior.filter(|p| p.message.kind == header.kind);
        let length = joined
            .map_or(0, |p| p.message.body.len())
            .checked_add(frame.body.len())
            .ok_or(Error::Overflow)?;
        limit("message", length, self.limits.message_bytes)?;
        let total = (self.buffered - begun)
            .checked_add(length)
            .ok_or(Error::Overflow)?;
        limit("buffered messages", total, self.limits.buffered_bytes)?;
        if header.more && prior.is_none() {
            limit(
                "partial streams",
                self.partial.len() + 1,
                self.limits.partial_streams,
            )?;
        }
        if cut && header.kind == Kind::End && !header.more {
            let mut body = joined.map_or(Vec::new(), |p| p.message.body.clone());
            body.extend_from_slice(&frame.body);
            if !End::read(&body)?.incomplete {
                return Err(Error::Unfinished {
                    stream: header.stream.0,
                });
            }
        }
        let mut message = match self.partial.remove(&header.stream) {
            Some(p) if p.message.kind == header.kind => p.message,
            _ => Message {
                stream: header.stream,
                kind: header.kind,
                body: Vec::new(),
            },
        };
        message.body.extend(frame.body);
        if header.more {
            self.buffered = total;
            self.partial.insert(header.stream, Partial { message, cut });
            return Ok(None);
        }
        self.buffered -= begun;
        Ok(Some(message))
    }

    pub fn discard(&mut self, stream: StreamId) {
        if let Some(p) = self.partial.remove(&stream) {
            self.buffered -= p.message.body.len();
        }
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered
    }
    pub fn partial_streams(&self) -> usize {
        self.partial.len()
    }

    pub fn finish(&self) -> Result<()> {
        if self.partial.is_empty() {
            Ok(())
        } else {
            Err(Error::Incomplete { needed: 1 })
        }
    }
}

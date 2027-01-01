//! The messages a connection sends of no stream's call, counted in the bytes they hold.

use std::collections::VecDeque;

use adtb::Error;
use adtb_wire::wire::Kind;

use super::frame;
use super::stream::{Msg, error};

#[derive(Default)]
pub(super) struct Replies {
    queue: VecDeque<(u32, Msg)>,
    held: usize,
}

impl Replies {
    pub(super) fn push(&mut self, stream: u32, kind: Kind, body: Vec<u8>) {
        let msg = Msg::new(kind, body);
        self.held += msg.held();
        self.queue.push_back((stream, msg));
    }

    pub(super) fn error(&mut self, stream: u32, e: &Error) {
        let (kind, body) = error(e);
        self.push(stream, kind, body);
    }

    /// Append the frames of its messages to `out` as [`frame`] does, dropping each framed whole.
    /// Returns `None` once one has no room.
    pub(super) fn write(
        &mut self,
        out: &mut Vec<u8>,
        bound: usize,
        to: &mut u64,
        max: u32,
    ) -> Option<()> {
        while let Some((id, msg)) = self.queue.front_mut() {
            frame(out, bound, to, *id, msg, max)?;
            if msg.at == msg.body.len() {
                self.held -= msg.held();
                self.queue.pop_front();
            }
        }
        Some(())
    }

    /// Returns the bytes its messages hold, 0 with none.
    pub(super) fn held(&self) -> usize {
        self.held
    }
}

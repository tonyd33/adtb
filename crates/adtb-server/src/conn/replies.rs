//! The messages a connection sends of no stream's call, counted in the bytes they hold.

use std::collections::VecDeque;

use adtb::Error;
use adtb_wire::wire::Kind;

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

    pub(super) fn front(&mut self) -> Option<&mut (u32, Msg)> {
        self.queue.front_mut()
    }

    pub(super) fn pop(&mut self) {
        self.held -= self.queue.pop_front().map_or(0, |(_, m)| m.held());
    }

    /// Returns the bytes its messages hold, 0 with none.
    pub(super) fn held(&self) -> usize {
        self.held
    }
}

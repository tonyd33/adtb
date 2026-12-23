//! Request numbers, and the writes carrying them, which a client sends again with the same number
//! when it cannot know whether they committed.

use adtb_wire::wire::{Commit, Durability, Kind};

/// The request numbers of one client id.
#[derive(Debug)]
pub struct Numbers {
    /// The number drawn next, none once every number is drawn.
    next: Option<u64>,
}

impl Numbers {
    /// Returns the numbers above `last`.
    ///
    /// Preconditions: `last` is at least every number sent before with the client id.
    pub fn after(last: u64) -> Numbers {
        Numbers {
            next: last.checked_add(1),
        }
    }

    fn draw(&mut self) -> u64 {
        let n = (self.next).expect("a client id draws each number below 2^64 once");
        self.next = n.checked_add(1);
        n
    }
}

/// A write carrying a request number: a Call or CallText outside an interactive transaction, or
/// a Commit. Every send of it carries the same number and body.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    number: u64,
    kind: Kind,
    body: Vec<u8>,
}

/// Shows no byte of the body, which can hold a password.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("number", &self.number)
            .field("kind", &self.kind)
            .field("bytes", &self.body.len())
            .finish()
    }
}

impl Request {
    /// Returns the request of `kind` under the next number of `numbers`, its body as `body` writes
    /// it with that number.
    pub(crate) fn drawn<E>(
        numbers: &mut Numbers,
        kind: Kind,
        body: impl FnOnce(u64) -> Result<Vec<u8>, E>,
    ) -> Result<Request, E> {
        let number = numbers.draw();
        Ok(Request {
            number,
            kind,
            body: body(number)?,
        })
    }

    /// Returns Commit of transaction `txn` at `durability`, under the next number of `numbers`.
    pub fn commit(numbers: &mut Numbers, txn: u64, durability: Option<Durability>) -> Request {
        let number = numbers.draw();
        let commit = Commit {
            txn,
            request: Some(number),
            durability,
        };
        Request {
            number,
            kind: Kind::Commit,
            body: commit.write(),
        }
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.body
    }
}

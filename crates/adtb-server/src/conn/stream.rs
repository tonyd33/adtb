//! A stream of a connection: its call's task, its wire credit, the result data its task has
//! produced and the messages it frames, and its final message.

use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Instant, Runtime};
use adtb::{Completion, Error, FatalReason, Layout, Observation, RejectReason, RetryReason, Task};
use adtb_wire::wire::{End, Kind, Position, Writer};

/// The most task capacity a stream supplies at once.
const SUPPLY: u64 = 64 << 10;

/// A message formed for a stream, framed from `at` on.
#[derive(Debug)]
pub(super) struct Msg {
    pub(super) kind: Kind,
    pub(super) body: Vec<u8>,
    pub(super) at: usize,
    /// The result elements it carries.
    pub(super) rows: u64,
}

impl Msg {
    pub(super) fn new(kind: Kind, body: Vec<u8>) -> Msg {
        Msg {
            kind,
            body,
            at: 0,
            rows: 0,
        }
    }
}

/// Result data a task produced, not yet formed into a message.
enum Unit {
    ResultType(Vec<u8>),
    Row(Vec<u8>),
}

impl Unit {
    fn len(&self) -> usize {
        match self {
            Unit::ResultType(b) | Unit::Row(b) => b.len(),
        }
    }
}

/// Why the server stopped a stream's call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Cancel,
    Shutdown,
    Idle,
    /// The database stopped on this fatal failure.
    Fatal(Box<Error>),
}

pub(super) struct Stream<R: Runtime> {
    task: Task<R>,
    /// Whether it is a CallText's, whose results each begin with a ResultType.
    text: bool,
    credit: u64,
    layout: Option<Arc<Layout>>,
    pending: VecDeque<Unit>,
    pub(super) msgs: VecDeque<Msg>,
    /// The elements of every Rows message framed whole.
    rows: u64,
    /// The elements of every batch the task produced.
    produced_rows: u64,
    /// The ResultType bodies the task's results call for, and those framed whole.
    described: u64,
    described_sent: u64,
    /// Every batch has been observed.
    produced: bool,
    /// The offset, from the connection's first byte, past its last data frame.
    data_end: u64,
    drained: bool,
    supplied: bool,
    done: Option<Completion>,
    stop: Option<Stop>,
    blocked_since: Option<Instant>,
    /// How long it may stay blocked on credit.
    limit: Duration,
}

/// Returns `n` bytes as a `uvarint`'s length.
fn varint_len(n: u64) -> usize {
    let mut w = Writer::new();
    w.uvarint(n);
    w.into_bytes().len()
}

impl<R: Runtime> Stream<R> {
    pub(super) fn new(task: Task<R>, text: bool, credit: u64, limit: Duration) -> Stream<R> {
        Stream {
            task,
            text,
            credit,
            layout: None,
            pending: VecDeque::new(),
            msgs: VecDeque::new(),
            rows: 0,
            produced_rows: 0,
            described: 0,
            described_sent: 0,
            produced: false,
            data_end: 0,
            drained: false,
            supplied: false,
            done: None,
            stop: None,
            blocked_since: None,
            limit,
        }
    }

    pub(super) fn credit(&mut self, increment: u32) {
        self.credit = self.credit.saturating_add(u64::from(increment));
    }

    /// Stop the call for `why`, dropping the result data not begun.
    pub(super) fn stop(&mut self, why: Stop) {
        if self.stop.is_some() || self.done.is_some() {
            return;
        }
        match why {
            Stop::Idle => self.task.expire_idle(self.limit),
            Stop::Cancel | Stop::Shutdown | Stop::Fatal(_) => self.task.cancel(),
        }
        self.stop = Some(why);
        self.drop_unsent();
    }

    fn drop_unsent(&mut self) {
        self.pending.clear();
        self.msgs.retain(|m| m.at > 0);
    }

    /// Take what the task has for it, form the messages its credit allows and supply the task
    /// capacity within that credit. Returns the error to end it with when a batch has no wire
    /// encoding.
    pub(super) fn pump(&mut self, waker: &Waker, sent: u64) -> Result<(), Error> {
        loop {
            if self.done.is_some() {
                return Ok(());
            }
            let sent_all = self.pending.is_empty() && self.msgs.is_empty() && sent >= self.data_end;
            let ready = !self.drained && (sent_all || self.stop.is_some());
            if self.produced && ready {
                self.task.drained();
                self.drained = true;
            }
            match self.task.observe(waker) {
                Observation::Layout(l) => {
                    self.described += u64::from(self.text);
                    if self.text && self.stop.is_none() {
                        let described = l.result_type().unwrap_or_default().to_vec();
                        self.pending.push_back(Unit::ResultType(described));
                    }
                    self.layout = Some(l);
                }
                Observation::Batch(b) => {
                    self.supplied = false;
                    self.produced_rows += b.len() as u64;
                    if self.stop.is_none() {
                        let layout = (self.layout.as_ref())
                            .expect("a task observes a result's layout before its first batch");
                        self.pending
                            .extend(layout.rows(&b)?.into_iter().map(Unit::Row));
                    }
                    b.release();
                }
                Observation::End => {
                    self.produced = true;
                    if !ready {
                        break;
                    }
                }
                Observation::Done(c) => self.done = Some(c),
                Observation::Pending => break,
            }
        }
        self.form();
        // A stopped call that has committed runs on, its batches dropped as they come.
        let room = if self.stop.is_some() {
            SUPPLY
        } else {
            self.credit.min(SUPPLY)
        };
        let idle = self.pending.is_empty() && self.msgs.is_empty();
        if idle && !self.produced && !self.supplied && room > 0 {
            self.task
                .supply(usize::try_from(room).unwrap_or(usize::MAX));
            self.supplied = true;
        }
        Ok(())
    }

    /// Form the result data pending into messages, each within the credit left.
    fn form(&mut self) {
        while let Some(front) = self.pending.front() {
            if let Unit::ResultType(_) = front {
                if (front.len() as u64) > self.credit {
                    return;
                }
                let Some(Unit::ResultType(body)) = self.pending.pop_front() else {
                    unreachable!("the front unit is a ResultType");
                };
                self.credit -= body.len() as u64;
                self.msgs.push_back(Msg::new(Kind::ResultType, body));
                continue;
            }
            let (mut count, mut bytes) = (0u64, 0usize);
            for u in &self.pending {
                let Unit::Row(r) = u else { break };
                let total = varint_len(count + 1) + bytes + r.len();
                if total as u64 > self.credit {
                    break;
                }
                count += 1;
                bytes += r.len();
            }
            if count == 0 {
                return;
            }
            let mut w = Writer::new();
            w.uvarint(count);
            for _ in 0..count {
                let Some(Unit::Row(r)) = self.pending.pop_front() else {
                    unreachable!("the rows counted are pending");
                };
                w.fixed(&r);
            }
            let body = w.into_bytes();
            self.credit -= body.len() as u64;
            self.msgs.push_back(Msg {
                rows: count,
                ..Msg::new(Kind::Rows, body)
            });
        }
    }

    /// Note that the frames of its data messages end at `end` and that `msg` was framed whole.
    pub(super) fn framed(&mut self, end: u64, msg: &Msg) {
        self.data_end = end;
        self.rows += msg.rows;
        self.described_sent += u64::from(msg.kind == Kind::ResultType);
    }

    /// Returns when it has been blocked on credit for its limit, starting its clock at `now` when
    /// it becomes blocked; `None` while it is not.
    pub(super) fn idle_at(&mut self, now: Instant) -> Option<Instant> {
        let waiting = self.done.is_none() && self.stop.is_none() && self.msgs.is_empty();
        let blocked = waiting
            && (self
                .pending
                .front()
                .is_some_and(|u| u.len() as u64 > self.credit)
                || (self.credit == 0 && !self.produced));
        if !blocked {
            self.blocked_since = None;
            return None;
        }
        Some(*self.blocked_since.get_or_insert(now) + self.limit)
    }

    /// Returns the final message once every message formed has been framed and the task has
    /// settled: End, TxnOpened naming the transaction a Begin opened, or Error with the encoded
    /// prelude `Error`.
    pub(super) fn last(&self) -> Option<(Kind, Vec<u8>)> {
        let c = self.done.as_ref()?;
        if !self.msgs.is_empty() {
            return None;
        }
        let incomplete = self.rows < self.produced_rows || self.described_sent < self.described;
        let end = |commit: Option<adtb::Position>,
                   snapshot: Option<adtb::Position>,
                   attempts: u32,
                   incomplete: bool| End {
            rows: self.rows,
            attempts: u64::from(attempts),
            commit: commit.map(wire_position),
            snapshot: snapshot.map(wire_position),
            incomplete,
        };
        let end = match c {
            Completion::Read { snapshot } if !incomplete => end(None, Some(*snapshot), 1, false),
            Completion::Committed {
                position,
                attempts,
                incomplete: cut,
            } => end(Some(*position), None, *attempts, *cut || incomplete),
            Completion::Provisional {
                snapshot,
                incomplete: cut,
            } => end(None, Some(*snapshot), 1, *cut || incomplete),
            Completion::Read { .. } => return Some(error(&self.stopped())),
            Completion::Failed(e) => {
                let cancelled = matches!(
                    e,
                    Error::Rejected {
                        reason: RejectReason::Cancelled
                    }
                );
                return Some(match &self.stop {
                    Some(Stop::Shutdown | Stop::Fatal(_)) if cancelled => error(&self.stopped()),
                    _ => error(e),
                });
            }
            Completion::Begun { txn } => {
                return Some((Kind::TxnOpened, txn.to_wire().to_le_bytes().to_vec()));
            }
            Completion::RolledBack => end(None, None, 1, false),
        };
        Some((Kind::End, end.write()))
    }

    /// Returns the error a call stopped before its result was sent answers.
    fn stopped(&self) -> Error {
        match &self.stop {
            Some(Stop::Shutdown) => shutdown(),
            Some(Stop::Fatal(e)) => (**e).clone(),
            Some(Stop::Idle | Stop::Cancel) | None => Error::Rejected {
                reason: RejectReason::Cancelled,
            },
        }
    }
}

pub(super) fn wire_position(p: adtb::Position) -> Position {
    Position {
        epoch: p.epoch,
        lsn: p.lsn,
    }
}

pub(super) fn shutdown() -> Error {
    Error::Retry {
        reason: RetryReason::Shutdown,
    }
}

/// Returns the Error message of `e`.
pub(super) fn error(e: &Error) -> (Kind, Vec<u8>) {
    let body = e.encoded().unwrap_or_else(|_| {
        let nfc = Error::Fatal {
            reason: FatalReason::Malformed {
                detail: "the error's text is not in NFC".into(),
            },
        };
        nfc.encoded().expect("an error of NFC text encodes")
    });
    let mut w = Writer::new();
    w.bytes(&body);
    (Kind::Error, w.into_bytes())
}

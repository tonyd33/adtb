//! A stream of a connection: its call's task, its wire credit, the result data its task has
//! produced and the messages it frames, and its final message.

use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Instant, Runtime};
use adtb::{
    Completion, Error, FatalReason, Kept, Layout, Observation, RejectReason, ResultBatch,
    RetryReason, Task,
};
use adtb_wire::wire::{End, Kind, Position, Writer};

use super::frame;
use crate::link::Turn;

/// The most task capacity a stream supplies at once.
const SUPPLY: u64 = 64 << 10;

/// The bytes of a stream its client takes to have its whole idle limit again, and those of credit
/// a connection grants to have it for its streams once one ended for want of credit.
pub(super) const TAKEN: u64 = 16 << 10;

/// The least time a stream without credit has once another of its connection ended for want of it,
/// where its idle limit is no less.
const LEAST: Duration = Duration::from_secs(1);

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

    /// Returns the bytes it holds.
    pub(super) fn held(&self) -> usize {
        size_of::<Msg>() + self.body.capacity()
    }
}

/// Result data a task produced, not yet formed into a message.
enum Unit {
    ResultType(Vec<u8>),
    Row(Vec<u8>),
}

/// Why the server stopped a stream's call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Cancel,
    Shutdown,
    Idle,
    /// This failure ends it: a fatal one that stopped the database, or a batch with no wire
    /// encoding.
    Failed(Box<Error>),
}

pub(super) struct Stream<R: Runtime> {
    task: Task<R>,
    /// Whether it is a CallText's, whose results each begin with a ResultType.
    text: bool,
    credit: u64,
    layout: Option<Arc<Layout>>,
    /// The batches that hold, of the call's grant, the bytes of the rows not yet framed.
    batches: Vec<ResultBatch>,
    pending: VecDeque<Unit>,
    msgs: VecDeque<Msg>,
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
    /// The final message, once the task has settled.
    last: Option<Msg>,
    /// The grant of the call, where it is a violation, which covers it.
    grant: Option<Kept>,
    stop: Option<Stop>,
    /// How long its client may keep it waiting until it has taken [`TAKEN`] bytes.
    limit: Duration,
    /// How long it may yet, and until when while it does.
    left: Duration,
    by: Option<Instant>,
    /// What was left as the connection came to owe credit, or as the limit last began again.
    mark: Duration,
    /// The bytes framed toward the next [`TAKEN`].
    run: u64,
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
            batches: Vec::new(),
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
            last: None,
            grant: None,
            stop: None,
            limit,
            left: limit,
            by: None,
            mark: limit,
            run: 0,
        }
    }

    pub(super) fn credit(&mut self, increment: u64) {
        self.credit = self.credit.saturating_add(increment);
    }

    /// Stop the call for `why`, dropping the result data not framed, the rest of a message framed
    /// in part included.
    pub(super) fn stop(&mut self, why: Stop) {
        if self.stop.is_some() || self.last.is_some() {
            return;
        }
        match why {
            Stop::Idle => self.task.expire_idle(self.limit),
            Stop::Cancel | Stop::Shutdown | Stop::Failed(_) => self.task.cancel(),
        }
        self.stop = Some(why);
        self.drop_unsent();
    }

    /// Returns whether the grant of its call covers what it holds, but for the descriptions of its
    /// results.
    pub(super) fn granted(&self) -> bool {
        self.last.is_none() || self.grant.is_some()
    }

    /// Returns the bytes its result data and final message not yet framed hold.
    pub(super) fn held(&self) -> usize {
        let pending =
            (self.pending.iter()).map(|(Unit::ResultType(b) | Unit::Row(b))| b.capacity());
        let msgs = self.msgs.iter().chain(&self.last);
        pending.chain(msgs.map(Msg::held)).sum()
    }

    /// Returns whether all it took of its task is framed or dropped.
    fn framed(&self) -> bool {
        self.pending.is_empty() && self.msgs.is_empty()
    }

    fn drop_unsent(&mut self) {
        self.pending.clear();
        self.msgs.clear();
        self.batches.clear();
    }

    /// Take what the task has for it, form the messages its credit allows and supply the task
    /// capacity within that credit. Stop the call when a batch has no wire encoding.
    pub(super) fn pump(&mut self, waker: &Waker, sent: u64) {
        loop {
            if self.last.is_some() {
                self.drop_unsent();
                return;
            }
            let sent_all = self.framed() && sent >= self.data_end;
            let ready = !self.drained && (sent_all || self.stop.is_some());
            if self.produced && ready {
                self.task.drained();
                self.drained = true;
            }
            match self.task.observe_keeping(waker, &mut self.grant) {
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
                        match layout.rows(&b) {
                            Ok(rows) => {
                                self.pending.extend(rows.into_iter().map(Unit::Row));
                                self.batches.push(b);
                            }
                            Err(e) => self.stop(Stop::Failed(Box::new(e))),
                        }
                    }
                }
                Observation::End => {
                    self.produced = true;
                    if !ready {
                        break;
                    }
                }
                Observation::Done(c) => {
                    let (kind, body) = self.ending(&c);
                    self.last = Some(Msg::new(kind, body));
                }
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
        let idle = self.framed();
        if idle {
            self.batches.clear();
        }
        if idle && !self.produced && !self.supplied && room > 0 {
            self.task
                .supply(usize::try_from(room).unwrap_or(usize::MAX));
            self.supplied = true;
        }
    }

    /// Form the result data pending into messages, up to the first message that passes the credit
    /// left: it is framed in part, and the rest once more credit comes.
    fn form(&mut self) {
        let unframed: usize = self.msgs.iter().map(|m| m.body.len() - m.at).sum();
        let mut left = self.credit.saturating_sub(unframed as u64);
        while left > 0 {
            let msg = match self.pending.pop_front() {
                None => return,
                Some(Unit::ResultType(body)) => Msg::new(Kind::ResultType, body),
                Some(Unit::Row(first)) => self.rows_from(first, left),
            };
            left = left.saturating_sub(msg.body.len() as u64);
            self.msgs.push_back(msg);
        }
    }

    /// Returns a Rows message of `first` and as many of the rows pending after it as `most` bytes
    /// hold with it.
    fn rows_from(&mut self, first: Vec<u8>, most: u64) -> Msg {
        let (mut count, mut bytes) = (1u64, first);
        while let Some(Unit::Row(r)) = self.pending.front() {
            if (varint_len(count + 1) + bytes.len() + r.len()) as u64 > most {
                break;
            }
            bytes.extend_from_slice(r);
            count += 1;
            self.pending.pop_front();
        }
        let mut w = Writer::new();
        w.uvarint(count);
        w.fixed(&bytes);
        Msg {
            rows: count,
            ..Msg::new(Kind::Rows, w.into_bytes())
        }
    }

    /// Append the next frame of its final message, or else of its data, to `out` as [`frame`]
    /// does, the data within its credit, which the frame takes. Returns `None` when it has nothing
    /// to frame or no credit, else whether `out` had room.
    pub(super) fn frame_next(
        &mut self,
        id: u32,
        out: &mut Vec<u8>,
        bound: usize,
        appended: &mut u64,
        max: u32,
    ) -> Option<bool> {
        let (msg, most) = match &mut self.last {
            Some(last) => (last, max),
            None => {
                let most = u32::try_from(self.credit).map_or(max, |c| c.min(max));
                (self.msgs.front_mut().filter(|_| most > 0)?, most)
            }
        };
        let Some(len) = frame(out, bound, appended, id, msg, most) else {
            return Some(false);
        };
        self.run += len as u64;
        if self.run >= TAKEN {
            (self.run, self.left, self.by) = (0, self.limit, None);
            self.mark = self.limit;
        }
        if self.last.is_some() {
            return Some(true);
        }
        self.credit -= len as u64;
        self.data_end = *appended;
        if let Some(msg) = self.msgs.pop_front_if(|m| m.at == m.body.len()) {
            self.rows += msg.rows;
            self.described_sent += u64::from(msg.kind == Kind::ResultType);
        }
        Some(true)
    }

    /// Returns whether its final message is framed whole.
    pub(super) fn ended(&self) -> bool {
        self.last.as_ref().is_some_and(|m| m.at == m.body.len())
    }

    /// Returns whether its client keeps it waiting for credit.
    pub(super) fn starved(&self) -> bool {
        let sent = self.last.is_some() || self.produced && self.framed();
        self.credit == 0 && !sent
    }

    /// Count the time it has while its connection owes credit from `now`.
    pub(super) fn mark(&mut self, now: Instant) {
        self.mark = (self.by).map_or(self.left, |by| by.saturating_since(now));
    }

    /// Stop the call, giving back the grant its error keeps, once its client has kept it waiting for
    /// its limit, and take another turn to answer it. Returns when that will be, or `None` while
    /// the client does not: it does where it leaves the stream without credit, or with bytes not
    /// taken. Credit alone never lengthens the time left, and a client that takes nothing of the
    /// connection has kept every stream waiting since. While its connection `owes` credit, a stream
    /// without any has a tenth of the limit from its mark, and [`LEAST`] at least. Set `cut` when it
    /// is stopped without credit.
    pub(super) fn idle_at(
        &mut self,
        turn: &Turn<'_>,
        owes: bool,
        cut: &mut bool,
    ) -> Option<Instant> {
        let starved = self.starved();
        let waits = if self.last.is_some() || self.stop.is_some() {
            self.grant.is_some()
        } else {
            !self.framed() || turn.sent < self.data_end || self.credit == 0 && !self.produced
        };
        if waits {
            let by = *self.by.get_or_insert(turn.now + self.left);
            let mut left = by.saturating_since(turn.now);
            if starved && owes {
                let most = LEAST.max(self.limit / 10);
                left = left.min(most.saturating_sub(self.mark.saturating_sub(left)));
            }
            let by = turn.now + left;
            let at = turn.stuck.map_or(by, |since| by.min(since + self.limit));
            let at = at.max(turn.spare);
            if at > turn.now {
                return Some(at);
            }
            self.grant = None;
            *cut |= starved;
            self.stop(Stop::Idle);
            self.pump(turn.waker, turn.sent);
            turn.waker.wake_by_ref();
        }
        if let Some(by) = self.by.take() {
            self.left = by.saturating_since(turn.now);
        }
        None
    }

    /// Returns the final message of a task settled as `c`, which ends the stream whatever it has
    /// framed of a message: End, TxnOpened naming the transaction a Begin opened, or Error with the
    /// encoded prelude `Error`.
    fn ending(&self, c: &Completion) -> (Kind, Vec<u8>) {
        let cut = self.rows < self.produced_rows || self.described_sent < self.described;
        let end = End {
            rows: self.rows,
            attempts: 1,
            commit: None,
            snapshot: None,
            incomplete: cut,
        };
        let end = match c {
            Completion::Read { .. } if cut => return error(&self.stopped()),
            Completion::Read { snapshot } => End {
                snapshot: Some(wire_position(*snapshot)),
                ..end
            },
            Completion::Committed {
                position,
                attempts,
                incomplete,
            } => End {
                attempts: u64::from(*attempts),
                commit: Some(wire_position(*position)),
                incomplete: *incomplete || cut,
                ..end
            },
            Completion::Provisional {
                snapshot,
                incomplete,
            } => End {
                snapshot: Some(wire_position(*snapshot)),
                incomplete: *incomplete || cut,
                ..end
            },
            Completion::Failed(e) => {
                let cancelled = matches!(
                    e,
                    Error::Rejected {
                        reason: RejectReason::Cancelled
                    }
                );
                return match &self.stop {
                    Some(Stop::Shutdown | Stop::Failed(_)) if cancelled => error(&self.stopped()),
                    _ => error(e),
                };
            }
            Completion::Begun { txn } => {
                return (Kind::TxnOpened, txn.to_wire().to_le_bytes().to_vec());
            }
            Completion::RolledBack => end,
        };
        (Kind::End, end.write())
    }

    /// Returns the error a call stopped before its result was sent answers.
    fn stopped(&self) -> Error {
        match &self.stop {
            Some(Stop::Shutdown) => shutdown(),
            Some(Stop::Failed(e)) => (**e).clone(),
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
        history: p.history,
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

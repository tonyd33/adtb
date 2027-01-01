//! A stream of a connection: its call's task, its wire credit, the result data its task has
//! produced and the messages it frames, and its final message.

use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Instant, Runtime};
use adtb::{
    Completion, Error, FatalReason, Layout, Observation, RejectReason, ResultBatch, RetryReason,
    Task,
};
use adtb_wire::wire::{End, Kind, Position, Writer};

use super::frame;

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
    done: Option<Completion>,
    stop: Option<Stop>,
    blocked_since: Option<Instant>,
    /// How long its client may keep it waiting.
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
            done: None,
            stop: None,
            blocked_since: None,
            limit,
        }
    }

    pub(super) fn credit(&mut self, increment: u64) {
        self.credit = self.credit.saturating_add(increment);
    }

    /// Stop the call for `why`, dropping the result data not framed, the rest of a message framed
    /// in part included.
    pub(super) fn stop(&mut self, why: Stop) {
        if self.stop.is_some() || self.done.is_some() {
            return;
        }
        match why {
            Stop::Idle => self.task.expire_idle(self.limit),
            Stop::Cancel | Stop::Shutdown | Stop::Failed(_) => self.task.cancel(),
        }
        self.stop = Some(why);
        self.drop_unsent();
    }

    /// Returns the bytes its result data not yet framed holds, within the grant of its call but for
    /// the descriptions of its results.
    pub(super) fn held(&self) -> usize {
        let pending =
            (self.pending.iter()).map(|(Unit::ResultType(b) | Unit::Row(b))| b.capacity());
        pending.chain(self.msgs.iter().map(Msg::held)).sum()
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
            if self.done.is_some() {
                self.drop_unsent();
                return;
            }
            let sent_all = self.framed() && sent >= self.data_end;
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

    /// Append the next frame of its data to `out` as [`frame`] does, within its credit, which the
    /// frame takes. Returns `None` when it has no data to frame or no credit, else whether `out`
    /// had room.
    pub(super) fn frame_data(
        &mut self,
        id: u32,
        out: &mut Vec<u8>,
        bound: usize,
        appended: &mut u64,
        max: u32,
    ) -> Option<bool> {
        let most = u32::try_from(self.credit).map_or(max, |c| c.min(max));
        let msg = self.msgs.front_mut().filter(|_| most > 0)?;
        let Some(len) = frame(out, bound, appended, id, msg, most) else {
            return Some(false);
        };
        self.credit -= len as u64;
        self.data_end = *appended;
        if let Some(msg) = self.msgs.pop_front_if(|m| m.at == m.body.len()) {
            self.rows += msg.rows;
            self.described_sent += u64::from(msg.kind == Kind::ResultType);
        }
        Some(true)
    }

    /// Returns when its client has kept it waiting for its limit: blocked on credit, from `now`
    /// when it becomes so, or with data past the `sent` bytes and none taken since it `took` some.
    pub(super) fn idle_at(
        &mut self,
        now: Instant,
        sent: u64,
        took: Option<Instant>,
    ) -> Option<Instant> {
        if self.done.is_some() || self.stop.is_some() {
            return None;
        }
        let held = !self.framed();
        if self.credit > 0 || !held && self.produced {
            self.blocked_since = None;
        } else {
            self.blocked_since.get_or_insert(now);
        }
        let took = took.filter(|_| held || sent < self.data_end);
        let since = self.blocked_since.into_iter().chain(took).min()?;
        Some(since + self.limit)
    }

    /// Returns the final message once the task has settled, which ends the stream whatever it has
    /// framed of a message: End, TxnOpened naming the transaction a Begin opened, or Error with the encoded
    /// prelude `Error`.
    pub(super) fn last(&self) -> Option<(Kind, Vec<u8>)> {
        let c = self.done.as_ref()?;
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
                    Some(Stop::Shutdown | Stop::Failed(_)) if cancelled => error(&self.stopped()),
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

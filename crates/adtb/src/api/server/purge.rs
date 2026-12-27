//! The purge of the records of requests past the `RequestWindow` setting, which the thread of the
//! windows of query statistics runs, and what it keeps of the mark it leaves each client.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use adtb_sys::gated::GatedWeak;

use crate::catalog::Codec;
use crate::exec::Val;
use crate::runtime::{Instant, Runtime};
use crate::write;

use super::super::door::Entrance;
use super::super::entered::RETRY;
use super::super::{Engine, Entered, Error, TxnId};
use super::requests::{RequestId, RequestRow};
use super::store;

/// The rows a step of the purge reads at most, and so removes in one transaction.
const BATCH: usize = 64;

/// The steps of the purge and the time they take, at most, between two looks of its thread at what
/// else it owes, at each of which a check of the whole file may hold it off.
const SLICE: usize = 4096;
const SLICE_TIME: Duration = Duration::from_millis(50);

/// How long after a slice that removed nothing began the next one begins, so that a pass over
/// records that all stay takes at most a twentieth of a core.
const PACE: Duration = Duration::from_secs(1);

/// How long the purge waits before it looks again for an engine that is there and not refused whole.
const IDLE: Duration = Duration::from_secs(1);

/// The marks of the clients for which the key of `catalog::requests` may not tell one read whether
/// a number lies below the mark: where a record that holds a reply lies below it, or a call may yet
/// leave one there.
#[derive(Debug, Default)]
pub(super) struct Marks {
    of: BTreeMap<[u8; 16], u64>,
    /// Whether a purge has read every record since the open, so that a client absent from `of` has
    /// no record below its mark.
    whole: bool,
}

impl Marks {
    /// Returns whether `id` is known to lie below its client's mark.
    pub(super) fn tells(&self, id: RequestId) -> bool {
        self.of
            .get(&id.client)
            .is_some_and(|mark| *mark > id.number)
    }

    /// Returns whether `id` lies below its client's mark, given that the first record above it holds
    /// a reply, or `None` when only the records above that one tell.
    ///
    /// Precondition: the caller read that record after `id` became known to the gate.
    pub(super) fn above(&self, id: RequestId) -> Option<bool> {
        match self.tells(id) {
            true => Some(true),
            false => self.whole.then_some(false),
        }
    }

    fn raise(&mut self, client: [u8; 16], mark: u64) {
        let of = self.of.entry(client).or_insert(mark);
        *of = mark.max(*of);
    }
}

/// Where a purge is in the records of a client.
struct At {
    client: [u8; 16],
    /// The first number to read next, as the key orders them.
    from: i64,
    /// The row without a reply, or the last of them read.
    left: Option<(RequestRow, Val)>,
    /// The lowest number read whose record stays with its reply.
    kept: Option<u64>,
    /// Whether no call of a number below the mark known as this began was under way.
    quiet: bool,
    purged: bool,
}

/// When a purge goes on.
#[derive(Clone, Copy, Debug)]
pub(in crate::api) enum Next {
    At(Instant),
    /// A period after the pass that has ended began, at this instant.
    Period(Instant),
}

/// The purge of one engine's records, a pass over them at a time.
pub(in crate::api) struct Purge<R: Runtime> {
    entrance: Entrance<R>,
    began: Option<Instant>,
    after: Option<[u8; 16]>,
    at: Option<At>,
    failed: bool,
    /// Whether the slice under way removed a record.
    removed: bool,
}

impl<R: Runtime> Purge<R> {
    pub(in crate::api) fn new() -> Purge<R> {
        Purge {
            entrance: Entrance::beginning(),
            began: None,
            after: None,
            at: None,
            failed: false,
            removed: false,
        }
    }

    /// Go on with the pass under way, or begin one, until it ends, `stopped`, or a slice of it is
    /// made, holding the engine open for one step at a time. Returns when to go on: at once after a
    /// slice that removed a record, [`PACE`] after the start of another, and in a moment while a
    /// switch or a rebuild holds it back, until the pass has ended.
    pub(in crate::api) fn run(
        &mut self,
        rt: &R,
        engine: &GatedWeak<Engine<R>>,
        stopped: &dyn Fn() -> bool,
    ) -> Next {
        let Some(engine) = engine.upgrade() else {
            return Next::At(rt.now() + IDLE);
        };
        let engine = engine.enter();
        let looked = rt.now();
        let began = *self.began.get_or_insert(looked);
        self.removed = false;
        for _ in 0..SLICE {
            if stopped() || rt.now() >= looked + SLICE_TIME {
                break;
            }
            if engine.failed_storage().is_some() || engine.refused_whole().is_some() {
                return Next::At(rt.now() + IDLE);
            }
            let Ok(Some(e)) = engine.stepped(&mut self.entrance) else {
                return Next::At(rt.now() + RETRY);
            };
            if !self.step(&e) {
                self.began = None;
                return Next::Period(began);
            }
        }
        Next::At(if self.removed {
            rt.now()
        } else {
            looked + PACE
        })
    }

    /// Make one step. Returns whether the pass goes on. A client whose records fail to be read or
    /// purged is left to the next pass.
    fn step(&mut self, e: &Entered<'_, R>) -> bool {
        let Some(at) = &mut self.at else {
            match e.next_client(self.after) {
                Ok(Some(client)) => self.at = Some(e.at(client)),
                ended => {
                    let whole = ended.is_ok() && !std::mem::take(&mut self.failed);
                    let requests = &e.activity.requests;
                    requests.marks.lock(&requests.rt).whole |= whole;
                    self.after = None;
                    return false;
                }
            }
            return true;
        };
        let client = at.client;
        let more = e.purge_batch(at);
        self.failed |= more.is_err();
        self.removed |= at.purged;
        if !matches!(more, Ok(true)) {
            self.after = Some(client);
            self.at = None;
        }
        true
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns the first client past `after` that has a record.
    fn next_client(&self, after: Option<[u8; 16]>) -> Result<Option<[u8; 16]>, Error> {
        let codec = Codec::<RequestRow>::new(self.schema());
        let from = after.map(|c| (Val::Bytes(Arc::from(&c[..])), false));
        let mut next = None;
        self.untracked(|tx| {
            (self.db).key_range(tx, codec.relation(), &[], from, None, &mut |v| {
                let row = codec.decode_val(self.schema(), &v);
                next = Some(row.map_err(write::Rot::Catalog)?.client);
                Ok(ControlFlow::Break(()))
            })
        })?;
        Ok(next)
    }

    /// Returns the start of the records of `client`.
    fn at(&self, client: [u8; 16]) -> At {
        let requests = &self.activity.requests;
        let mark = requests.marks.lock(&requests.rt).of.get(&client).copied();
        At {
            client,
            from: i64::MIN,
            left: None,
            kept: None,
            quiet: mark.is_none_or(|mark| !requests.under_way(client, mark)),
            purged: false,
        }
    }

    /// Purge what has expired of the next [`BATCH`] records from `at` on, leaving at the highest
    /// number removed a row without a reply in place of the one before. Returns whether the client
    /// has more records.
    fn purge_batch(&self, at: &mut At) -> Result<bool, Error> {
        let since = self.db.requests_since();
        let mut gone = Vec::from_iter(at.left.clone());
        let mut read = 0;
        let mut last = at.from;
        self.each_request(at.client, at.from..=i64::MAX, &mut |row, v| {
            last = row.number.cast_signed();
            read += 1;
            if row.expired(since) {
                gone.push((row, v));
            } else {
                at.kept = Some(at.kept.map_or(row.number, |k| k.min(row.number)));
            }
            match read < BATCH {
                true => ControlFlow::Continue(()),
                false => ControlFlow::Break(()),
            }
        })?;
        let top = (gone.iter()).max_by_key(|(r, _)| (r.number, r.reply.is_none()));
        if let Some((top, held)) = top {
            let mark = RequestRow {
                reply: None,
                ..top.clone()
            };
            let held = match top.reply {
                None => held.clone(),
                Some(_) => mark.value(&Codec::new(self.schema())),
            };
            if gone.iter().any(|(_, v)| *v != held) {
                at.purged = true;
                self.leave(&gone, &mark, &held)?;
            }
            at.left = Some((mark, held));
        }
        if read == BATCH
            && let Some(from) = last.checked_add(1)
        {
            at.from = from;
            return Ok(true);
        }
        let requests = &self.activity.requests;
        let mut marks = requests.marks.lock(&requests.rt);
        match (&at.left, at.kept) {
            (Some((mark, _)), Some(kept)) if kept < mark.number => {
                marks.raise(at.client, mark.number);
            }
            _ if at.quiet && !at.purged => drop(marks.of.remove(&at.client)),
            _ => {}
        }
        Ok(false)
    }

    /// Replace the records `gone` of a client by `mark`, whose value is `held`. The mark is known
    /// before the records are gone, so no read finds a number neither recorded nor below it.
    fn leave(
        &self,
        gone: &[(RequestRow, Val)],
        mark: &RequestRow,
        held: &Val,
    ) -> Result<(), Error> {
        let requests = &self.activity.requests;
        (requests.marks.lock(&requests.rt)).raise(mark.client, mark.number);
        let rel = Codec::<RequestRow>::new(self.schema()).relation();
        store::run(self, true, &mut |_, _, _, changes| {
            for (_, v) in gone.iter().filter(|(_, v)| v != held) {
                changes.delete(rel, v.clone());
            }
            if !gone.iter().any(|(_, v)| v == held) {
                changes.insert(rel, held.clone());
            }
            Ok(())
        })
    }

    /// Returns what `read` reads of the state now, in a read of the engine's own.
    pub(super) fn untracked(
        &self,
        read: impl FnOnce(&write::Txn) -> Result<(), write::Error>,
    ) -> Result<(), Error> {
        let done = self.db.begin_untracked().and_then(|tx| {
            let done = read(&tx);
            self.db.end_untracked(tx);
            done
        });
        done.map_err(|e| self.write_error(TxnId::NONE, e))
    }
}

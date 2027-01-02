//! Request ids: the one gate a call carrying one passes, the calls running under each id, and
//! the record of each that committed, a row of `catalog::requests` its own transaction inserts.

use std::collections::BTreeMap;
use std::ops::{ControlFlow, RangeInclusive};
use std::sync::Arc;
use std::task::Waker;

use adtb_lang::ids::engine_ctor as k;
use adtb_lang::schema::Schema;
use adtb_lang::types::Ty;
use adtb_sys::lock::Lock;
use adtb_wire::wire::{self, Limits, Reader, ResultType, Value, Writer};

use crate::api::entered::{Enters, Handle};
use crate::catalog::{Codec, Ctor, Decode, Field, Fields, Relation, ctor_fields, field, relation};
use crate::exec::{Grant, Val};
use crate::key::hex_digits;
use crate::runtime::Runtime;
use crate::write::{self, Txn};

use super::super::command::word;
use super::super::error_value::unwired;
use super::super::text::{DynRows, Prepared, rows};
use super::super::wire::{Unencoded, Unwired, from_wire, outdated_zone, result_type, structure};
use super::super::{Entered, Error, Position, RejectReason, TxnId, Unreturned};
use super::call::Work;
use super::ending::Reply;
use super::purge::Marks;
use super::result::Completion;
use super::session::RoleSession;
use super::store::Changes;
use super::tables::{CallOrigin, RoleId};

/// The id a client gives a request it may resend: its client id and the request's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId {
    pub(super) client: [u8; 16],
    pub(super) number: u64,
}

impl RequestId {
    /// Returns the id of request `number` of the client `client`.
    ///
    /// Fail with `Malformed` for the all-zero client id, which names no client.
    pub fn new(client: [u8; 16], number: u64) -> Result<RequestId, Error> {
        if client == [0; 16] {
            return Err(Error::malformed(
                "a request number needs a client id other than all zeros",
            ));
        }
        Ok(RequestId { client, number })
    }
}

/// A row of `catalog::requests`: the reply of a committed request, or with no reply the mark one
/// above which the client's numbers are still recorded.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Clone)]
pub(crate) struct RequestRow {
    pub(super) client: [u8; 16],
    pub(super) number: u64,
    /// The hash of the role, the call and its arguments.
    pub(super) call: [u8; 32],
    pub(super) position: Position,
    pub(super) attempts: u32,
    /// The instant of the commit, in microseconds.
    pub(super) committed: i64,
    /// The type and the rows of each result, as [`reply`] writes them; `None` once the reply is
    /// purged.
    pub(super) reply: Option<Vec<u8>>,
}

const REQUEST: Fields = ctor_fields(
    k::REQUEST,
    &[
        "client",
        "number",
        "call",
        "position",
        "attempts",
        "committed",
        "reply",
    ],
);
const CLIENT: Field = field(REQUEST, "client");
const NUMBER: Field = field(REQUEST, "number");
const CALL: Field = field(REQUEST, "call");
const POSITION: Field = field(REQUEST, "position");
const ATTEMPTS: Field = field(REQUEST, "attempts");
const COMMITTED: Field = field(REQUEST, "committed");
const REPLY: Field = field(REQUEST, "reply");

impl Relation for relation::Requests {
    type Row = RequestRow;
}

impl Decode for RequestRow {
    type Relation = relation::Requests;
    const CTORS: &'static [Ctor<RequestRow>] = &[Ctor::new(REQUEST, |r| {
        let [epoch, lsn, history] = r.position(POSITION)?.map(i64::cast_unsigned);
        Ok(RequestRow {
            client: (r.bytes(CLIENT)?.try_into()).map_err(|_| r.bad(CLIENT))?,
            number: r.int(NUMBER)?.cast_unsigned(),
            call: (r.bytes(CALL)?.try_into()).map_err(|_| r.bad(CALL))?,
            position: Position {
                epoch,
                lsn,
                history,
            },
            attempts: u32::try_from(r.int32(ATTEMPTS)?).map_err(|_| r.bad(ATTEMPTS))?,
            committed: r.instant(COMMITTED)?,
            reply: r.optional_bytes(REPLY)?.map(<[u8]>::to_vec),
        })
    })];
}

impl RequestRow {
    pub(super) fn value(&self, codec: &Codec<RequestRow>) -> Val {
        let bytes = |b: &[u8]| Val::Bytes(Arc::from(b));
        let position = write::position_value(self.position.stored());
        let (c, fields) = codec.encode(
            k::REQUEST,
            [
                (CLIENT, bytes(&self.client)),
                (NUMBER, Val::Int(self.number.cast_signed())),
                (CALL, bytes(&self.call)),
                (POSITION, position),
                (ATTEMPTS, Val::Int(i64::from(self.attempts))),
                (COMMITTED, Val::Instant(self.committed)),
                (
                    REPLY,
                    self.reply
                        .as_deref()
                        .map_or_else(Val::none, |r| Val::some(bytes(r))),
                ),
            ],
        );
        Val::ctor(c, fields)
    }

    /// Returns the results of the reply, each with the type it was recorded with: as elements of
    /// the type `now` gives the result when that has the same wire type, else of the type of its
    /// recorded values, naming no declaration.
    ///
    /// Refuse with `RequestCommitted` a result whose recorded type is not that of `now` where `now`
    /// needs it, a zoned date-time whose offset the adopted zone rules do not give, and a damaged
    /// reply. Fail with an internal error for a result that decodes by its recorded type and is
    /// read as no other for none of these reasons.
    pub(super) fn results(&self, now: &Now<'_>) -> Result<Vec<DynRows>, Error> {
        let recorded = recorded(self.reply.as_deref().unwrap_or_default())
            .map_err(|_| self.unreturned(Unreturned::Damaged))?;
        let counted = recorded.len() == now.types.len();
        if now.fixed && !counted {
            return Err(self.unreturned(Unreturned::Retyped));
        }
        (recorded.into_iter().enumerate())
            .map(|(i, Recorded { of, rows: vals })| {
                let ResultType { ty: w, ordered } = of;
                let same = (now.types.get(i))
                    .filter(|ty| counted && result_type(now.schema, ty).as_ref() == Some(&w));
                if now.fixed && same.is_none() {
                    return Err(self.unreturned(Unreturned::Retyped));
                }
                let read = |ty: Ty| {
                    let vals = vals.iter().map(|v| from_wire(now.schema, &ty, &w, v));
                    vals.collect::<Option<Vec<Val>>>().map(|vals| (ty, vals))
                };
                let formed = (same.and_then(|ty| read(ty.clone())))
                    .or_else(|| (!now.fixed).then(|| read(structure(&w))).flatten());
                let Some((ty, formed)) = formed else {
                    if vals.iter().any(outdated_zone) {
                        return Err(self.unreturned(Unreturned::ZoneRulesChanged));
                    }
                    let read = Unwired::Recorded(same.cloned().unwrap_or_else(|| structure(&w)));
                    return Err(Error::rejected(unwired(read, Unencoded::NotOfType)));
                };
                Ok(rows(now.schema, ty, formed).wired(w).delivered(ordered))
            })
            .collect()
    }

    /// Returns whether the reply of the request is no longer returned, as that of one that committed
    /// before `since` is not.
    pub(super) fn expired(&self, since: i64) -> bool {
        self.reply.is_none() || self.committed < since
    }

    /// Returns what of the row a reply that does not decode by the types it holds damages, `None`
    /// for one that does.
    pub(in crate::api) fn damage(&self) -> Option<String> {
        let failed = recorded(self.reply.as_deref()?).err()?;
        let client = hex_digits(&self.client);
        let number = self.number;
        Some(format!(
            "catalog::requests client {client}, number {number}: its reply does not decode: {failed}"
        ))
    }

    /// Returns the refusal of a resend of the committed request, for `unreturned`.
    pub(super) fn unreturned(&self, unreturned: Unreturned) -> Error {
        Error::rejected(RejectReason::RequestCommitted {
            position: self.position,
            unreturned,
        })
    }

    /// Returns how the committed request completed.
    pub(super) fn completion(&self) -> Completion {
        Completion::Committed {
            position: self.position,
            attempts: self.attempts,
            incomplete: false,
        }
    }
}

/// What a call that resends a request takes its results as.
pub(super) struct Now<'c> {
    pub(super) schema: &'c Schema,
    /// The type of the elements of each result the call would form now.
    pub(super) types: Vec<Ty>,
    /// Whether the call takes elements of these types alone.
    pub(super) fixed: bool,
}

/// A result of a recorded reply.
struct Recorded {
    of: ResultType,
    rows: Vec<Value>,
}

/// Returns the results `reply` holds, each decoded by the type it holds for it. Only damage leaves
/// bytes that hold none: a build opens only files whose replies [`reply`] wrote as it does here.
fn recorded(reply: &[u8]) -> Result<Vec<Recorded>, wire::Error> {
    let limits = Limits {
        bytes: reply.len(),
        items: reply.len().saturating_add(1),
    };
    let mut r = Reader::new(reply, limits);
    let results = r.list(|r| {
        let of = ResultType::read(r)?;
        let rows = r.list(|r| {
            let mut row = Reader::new(r.bytes()?, limits);
            let v = wire::decode(&of.ty, &mut row)?;
            row.finish().map(|()| v)
        })?;
        Ok(Recorded { of, rows })
    });
    results.and_then(|results| r.finish().map(|()| results))
}

/// Returns the reply of a request that returned `results`, values at `schema`: the type of each
/// as its client is sent it, then its rows in their wire encoding.
pub(super) fn reply(schema: &Schema, results: &[DynRows]) -> Result<Vec<u8>, Error> {
    let mut w = Writer::new();
    w.uvarint(results.len() as u64);
    for r in results {
        w.fixed(&r.result_type()?);
        w.list(&r.encoded(schema)?, |w, row| w.bytes(row));
    }
    Ok(w.into_bytes())
}

/// Returns the hash identifying a call of `origin` with arguments hashing to `args`, made by
/// the role of id `role`, which no later role takes: a resend matches its request only when all
/// three are the same.
fn call_hash(role: RoleId, origin: &CallOrigin, args: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(&role.0.to_le_bytes());
    match origin {
        CallOrigin::Registered { bundle, query } => {
            h.update(b"registered");
            h.update(&(bundle.len() as u64).to_le_bytes());
            h.update(bundle.as_bytes());
            h.update(&query.to_le_bytes());
        }
        CallOrigin::Function { name } => {
            h.update(b"function");
            h.update(name.as_bytes());
        }
        CallOrigin::AdHoc(text) => {
            h.update(b"adhoc");
            h.update(text);
        }
        CallOrigin::Interactive => {
            h.update(b"commit");
        }
        CallOrigin::Textless => {
            h.update(b"textless");
        }
        CallOrigin::Migration { version } => {
            h.update(b"migration");
            h.update(&version.to_le_bytes());
        }
    }
    h.update(args);
    *h.finalize().as_bytes()
}

/// The request a call is sent under.
pub(super) struct Sent<R: Runtime> {
    came: Came<R>,
    /// The hash of its arguments, or why they are none of the call.
    pub(super) args: Result<[u8; 32], Error>,
    /// The hash its record and its running call hold, once its arguments have one.
    hash: Option<[u8; 32]>,
    /// Whether its number is below the client's low-water mark, with no record and no running call.
    pub(super) expired: bool,
    /// The request of the same number, role, call and arguments that committed or runs.
    pub(super) resent: Option<Resent<R>>,
    /// Whether a request of the same number committed that is another role's, call's or of other
    /// arguments.
    reused: bool,
}

/// How the call of a request ended.
#[derive(Clone)]
enum Ended {
    Committed(Arc<RequestRow>),
    Failed(Error),
}

/// A call running under a request id, and what the calls that resend it wait for.
pub(super) struct Running<R: Runtime> {
    rt: R,
    hash: [u8; 32],
    ended: Lock<(Option<Ended>, Vec<Waker>)>,
}

impl<R: Runtime> Running<R> {
    /// Returns how the call ended, or `None` with `waker` woken once it ends.
    fn outcome(&self, waker: &Waker) -> Option<Ended> {
        let mut ended = self.ended.lock(&self.rt);
        if ended.0.is_none() {
            ended.1.push(waker.clone());
        }
        ended.0.clone()
    }
}

/// What is known of a request id outside its record while a call of it runs or passes the gate.
struct Known<R: Runtime> {
    running: Option<Arc<Running<R>>>,
    /// The calls that came to the gate and are not admitted yet.
    coming: usize,
    /// The record of the call of the id that committed since the first of them came, which the
    /// read each made may have missed.
    committed: Option<Arc<RequestRow>>,
}

type KnownIds<R> = Arc<Lock<BTreeMap<RequestId, Known<R>>>>;

/// The calls running under a request id, by id, and the marks the purge leaves.
pub(in crate::api) struct Requests<R: Runtime> {
    pub(super) rt: R,
    known: KnownIds<R>,
    pub(super) marks: Lock<Marks>,
}

impl<R: Runtime> Requests<R> {
    pub(in crate::api) fn new(rt: R) -> Requests<R> {
        Requests {
            rt,
            known: Arc::new(Lock::new(BTreeMap::new())),
            marks: Lock::default(),
        }
    }

    /// Returns whether a call of `client` numbered below `mark` runs or is between the gate and its
    /// admission.
    pub(super) fn under_way(&self, client: [u8; 16], mark: u64) -> bool {
        let below = |number| RequestId { client, number };
        let known = self.known.lock(&self.rt);
        known.range(below(0)..below(mark)).next().is_some()
    }

    /// Returns the mark of a call of `id` come to the gate, with the call running under `id`.
    fn come(&self, id: RequestId) -> (Came<R>, Option<Arc<Running<R>>>) {
        let mut known = self.known.lock(&self.rt);
        let of = known.entry(id).or_insert(Known {
            running: None,
            coming: 0,
            committed: None,
        });
        of.coming += 1;
        let running = of.running.clone();
        drop(known);
        let came = Came {
            id,
            rt: self.rt.clone(),
            known: self.known.clone(),
        };
        (came, running)
    }
}

/// A call between the gate and its admission: what commits under its id meanwhile stays known.
struct Came<R: Runtime> {
    id: RequestId,
    rt: R,
    known: KnownIds<R>,
}

impl<R: Runtime> Drop for Came<R> {
    fn drop(&mut self) {
        let mut known = self.known.lock(&self.rt);
        if let Some(of) = known.get_mut(&self.id) {
            of.coming -= 1;
            if of.coming == 0 {
                of.committed = None;
                if of.running.is_none() {
                    known.remove(&self.id);
                }
            }
        }
    }
}

/// What the gate decided for a call carrying a request id.
pub(super) enum Admission<R: Runtime> {
    /// The call runs, recording its reply as it commits.
    Runs(Runs<R>),
    /// The call resends a request that committed or still runs, and does not run.
    Resent(Resent<R>),
}

/// A call resending a request, which returns that request's outcome.
pub(super) enum Resent<R: Runtime> {
    /// The request committed: the call returns its recorded reply.
    Replays(Arc<RequestRow>),
    /// A call of the same request runs: the call waits for it and returns its outcome.
    Joins(Arc<Running<R>>),
}

impl<R: Runtime> Resent<R> {
    /// Returns the record of the request once it committed, or the failure it ended with;
    /// `None` while it runs, with `waker` woken once it ends.
    pub(super) fn outcome(&self, waker: &Waker) -> Option<Result<Arc<RequestRow>, Error>> {
        match self {
            Resent::Replays(row) => Some(Ok(row.clone())),
            Resent::Joins(running) => match running.outcome(waker)? {
                Ended::Committed(row) => Some(Ok(row)),
                Ended::Failed(err) => Some(Err(err)),
            },
        }
    }
}

/// The claim of a running call on its request id, released with its outcome once it ends.
pub(super) struct Runs<R: Runtime> {
    id: RequestId,
    running: Arc<Running<R>>,
    known: KnownIds<R>,
    /// The row the call's transaction inserted, its position stamped as it commits.
    recorded: Option<RequestRow>,
}

impl<R: Runtime> Runs<R> {
    /// Insert into `tx`, the transaction `id` of the call's attempt `attempts`, the row recording
    /// its reply `reply`, charged to `grant`.
    pub(super) fn record(
        &mut self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: &Txn,
        reply: Vec<u8>,
        attempts: u32,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        let row = RequestRow {
            client: self.id.client,
            number: self.id.number,
            call: self.running.hash,
            position: Position {
                epoch: u64::MAX,
                lsn: u64::MAX,
                history: u64::MAX,
            },
            attempts,
            committed: e.clock(),
            reply: Some(reply),
        };
        let codec = Codec::<RequestRow>::new(e.schema());
        let mut changes = Changes::default();
        changes.insert(codec.relation(), row.value(&codec));
        let (ctor, at) = codec.place(POSITION);
        (e.db)
            .insert_stamped(tx, codec.relation(), ctor, at, || {
                changes.apply(e, tx, grant, e.waited())
            })
            .map_err(|error| e.write_error(id, error))?;
        self.recorded = Some(row);
        Ok(())
    }

    /// End the request as `reply` says.
    pub(super) fn ended(mut self, reply: &Reply) {
        match (reply.get(), self.recorded.take()) {
            (Ok(Completion::Committed { position, .. }), Some(mut row)) => {
                row.position = *position;
                self.end(Ended::Committed(Arc::new(row)));
            }
            (Err(err), _) => self.failed(err),
            (Ok(_), _) => unreachable!("a numbered request that ends has committed"),
        }
    }

    /// End a request its submit refuses with `err`, unless it has ended.
    pub(super) fn failed(&self, err: &Error) {
        self.end(Ended::Failed(err.clone()));
    }

    fn end(&self, outcome: Ended) {
        let committed = match &outcome {
            Ended::Committed(row) => Some(row.clone()),
            Ended::Failed(_) => None,
        };
        let wakers = {
            let mut ended = self.running.ended.lock(&self.running.rt);
            if ended.0.is_some() {
                return;
            }
            ended.0 = Some(outcome);
            std::mem::take(&mut ended.1)
        };
        let mut known = self.known.lock(&self.running.rt);
        if let Some(of) = known.get_mut(&self.id) {
            of.running = None;
            of.committed = committed.filter(|_| of.coming > 0);
            if of.coming == 0 {
                known.remove(&self.id);
            }
        }
        drop(known);
        for w in wakers {
            w.wake();
        }
    }
}

impl<R: Runtime> Drop for Runs<R> {
    fn drop(&mut self) {
        let ended = &self.running.ended;
        assert!(
            std::thread::panicking() || ended.lock(&self.running.rt).0.is_some(),
            "a request that runs under a number ends it"
        );
        self.failed(&Error::closed());
    }
}

/// What the records of a client say of a number no running call has.
enum Record {
    /// The request of the number committed.
    Of(RequestRow),
    /// The number's own record is past the window, or it lies below the client's low-water mark.
    Expired,
    None,
}

impl<R: Runtime> Entered<'_, R> {
    /// Admit the request of `sent`, whose role, call and arguments hash to `hash`, which its gate
    /// found not to be resent, as the first rule that applies says:
    ///
    /// 1. a request that committed is not run again: it replays the recorded reply when `hash`
    ///    is the recorded one, and is refused `RequestReused` otherwise;
    /// 2. a request still running is joined when `hash` is its own, and is refused
    ///    `RequestReused` otherwise;
    /// 3. a request whose own record is past the `RequestWindow` setting, or that is numbered below
    ///    the client's low-water mark, which the purge of such records leaves, is refused
    ///    `RequestExpired`;
    /// 4. any other request runs.
    fn admit_request(sent: &Sent<R>, hash: [u8; 32]) -> Result<Admission<R>, Error> {
        let Came { id, rt, known: ids } = &sent.came;
        let mut known = ids.lock(rt);
        let of = known
            .get_mut(id)
            .expect("an id is known while a call of it is between the gate and its admission");
        let reused = || Err(Error::rejected(RejectReason::RequestReused));
        if sent.reused {
            return reused();
        }
        if let Some(row) = &of.committed {
            return match row.call == hash {
                true => Ok(Admission::Resent(Resent::Replays(row.clone()))),
                false => reused(),
            };
        }
        if let Some(r) = &of.running {
            return match r.hash == hash {
                true => Ok(Admission::Resent(Resent::Joins(r.clone()))),
                false => reused(),
            };
        }
        if sent.expired {
            return Err(Error::rejected(RejectReason::RequestExpired));
        }
        let running = Arc::new(Running {
            rt: rt.clone(),
            hash,
            ended: Lock::new((None, Vec::new())),
        });
        of.running = Some(running.clone());
        Ok(Admission::Runs(Runs {
            id: *id,
            running,
            known: ids.clone(),
            recorded: None,
        }))
    }

    /// Returns what the records of the client of `id` say of its number, one that committed only
    /// once its commit is durable.
    ///
    /// The first record from that number up is its own, or tells whether it lies below the mark: it
    /// is the row without a reply, or [`Marks`] knows of one above. Until the first purge since the
    /// open has ended, read on to that row.
    fn record_of(&self, id: RequestId) -> Result<Record, Error> {
        let since = self.db.requests_since();
        let requests = &self.activity.requests;
        // Rows removed below the mark stay in the key until a vacuum, so do not read past them.
        let below = (requests.marks.lock(&requests.rt)).tells(id);
        let mut found = None;
        // The key orders numbers past `i64::MAX` first, as negative ones.
        let above = id.number.cast_signed();
        let ranges = if below {
            [Some(above..=above), None]
        } else if above < 0 {
            [Some(above..=-1), None]
        } else {
            [Some(above..=i64::MAX), Some(i64::MIN..=-1)]
        };
        for range in ranges.into_iter().flatten() {
            if found.is_none() {
                self.each_request(id.client, range, &mut |row, _| {
                    found = if row.number == id.number {
                        Some(match row.expired(since) {
                            true => Record::Expired,
                            false => Record::Of(row),
                        })
                    } else if row.reply.is_none() {
                        Some(Record::Expired)
                    } else {
                        let below = requests.marks.lock(&requests.rt).above(id);
                        below.map(|below| match below {
                            true => Record::Expired,
                            false => Record::None,
                        })
                    };
                    match found {
                        Some(_) => ControlFlow::Break(()),
                        None => ControlFlow::Continue(()),
                    }
                })?;
            }
        }
        if let Some(Record::Of(row)) = &found {
            self.db.wait_durable(row.position.stored());
        }
        Ok(found.unwrap_or(if below { Record::Expired } else { Record::None }))
    }

    /// Pass each row of `catalog::requests` of `client` whose number the key holds in `numbers`,
    /// with its value, to `each` in the order of the key until it breaks, as they are now.
    pub(super) fn each_request(
        &self,
        client: [u8; 16],
        numbers: RangeInclusive<i64>,
        each: &mut dyn FnMut(RequestRow, Val) -> ControlFlow<()>,
    ) -> Result<(), Error> {
        let codec = Codec::<RequestRow>::new(self.schema());
        let client = [Val::Bytes(Arc::from(&client[..]))];
        let end = |n: &i64| Some((Val::Int(*n), true));
        let (from, to) = (end(numbers.start()), end(numbers.end()));
        self.untracked(|tx| {
            (self.db).key_range(tx, codec.relation(), &client, from, to, &mut |v| {
                let row = (codec.decode_val(self.schema(), &v)).map_err(write::Rot::Catalog)?;
                Ok(each(row, v))
            })
        })
    }
}

impl<R: Runtime> RoleSession<R> {
    /// Returns whether request `id` runs, has a record or has expired, each of which answers it
    /// before its rights do.
    pub(super) fn known(&self, e: &Handle<R>, id: RequestId) -> Result<bool, Error> {
        let e = e.call()?;
        let (_came, running) = e.activity.requests.come(id);
        Ok(running.is_some() || !matches!(e.record_of(id)?, Record::None))
    }

    /// Returns the request a call of `origin` carrying number `id`, if any, is sent under, with
    /// arguments hashing to `args`: the one gate a request number passes first, before the call's
    /// text, bundle or rights are judged.
    pub(super) fn sent(
        &self,
        e: &Handle<R>,
        id: Option<RequestId>,
        origin: &CallOrigin,
        args: impl FnOnce(&Schema) -> Result<[u8; 32], Error>,
    ) -> Result<Option<Sent<R>>, Error> {
        let Some(id) = id else {
            return Ok(None);
        };
        let e = e.call()?;
        let args = args(e.schema());
        let hash = (args.as_ref().ok()).map(|args| call_hash(self.id, origin, args));
        let (came, running) = e.activity.requests.come(id);
        let mut sent = Sent {
            came,
            args,
            hash,
            expired: false,
            resent: None,
            reused: false,
        };
        if let Some(r) = running {
            sent.resent = (hash == Some(r.hash)).then(|| Resent::Joins(r));
            return Ok(Some(sent));
        }
        match e.record_of(id)? {
            Record::Of(row) if hash == Some(row.call) => {
                sent.resent = Some(Resent::Replays(Arc::new(row)));
            }
            Record::Of(_) => sent.reused = true,
            Record::Expired => sent.expired = true,
            Record::None => {}
        }
        Ok(Some(sent))
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Admit the request a call of `p` doing `work` is sent under, `sent`. Returns `None` for ad
    /// hoc text that only reads, which ignores its number.
    ///
    /// Refuse a request number on text holding a command or a statement of roles or peer mappings
    /// with `Invalid` naming the first such statement, whether the text writes or only reads.
    /// Fail with `Malformed` for one on a registered call that only reads; otherwise
    /// as [`Entered::admit_request`] does.
    pub(super) fn admit_call(
        &self,
        p: &Prepared,
        work: &Work,
        sent: Sent<R>,
    ) -> Result<Option<Admission<R>>, Error> {
        if let Some(resent) = sent.resent {
            return Ok(Some(Admission::Resent(resent)));
        }
        let malformed = |what: &str| Err(Error::malformed(format!("a request number on {what}")));
        let statement = match work {
            Work::Manage(issued) => Some(issued.statement.word()),
            Work::Text | Work::Registered(_) | Work::Replays(_) => {
                p.commands().first().map(|c| word(&c.command))
            }
        };
        if let Some(statement) = statement {
            return Err(Error::invalid(format!("a request number on `{statement}`")));
        }
        if !p.writes {
            return match work {
                Work::Text => Ok(None),
                Work::Registered(_) | Work::Manage(_) | Work::Replays(_) => {
                    malformed("a call that only reads")
                }
            };
        }
        self.admit_new(sent).map(Some)
    }

    fn admit_new(&self, sent: Sent<R>) -> Result<Admission<R>, Error> {
        if let Err(refused) = &sent.args {
            return Err(refused.clone());
        }
        let hash = sent
            .hash
            .expect("arguments that have a hash give the request one");
        Self::admit_request(&sent, hash)
    }

    /// Admit the Commit of an interactive transaction `sent` under a request number.
    pub(super) fn admit_commit(&self, sent: Sent<R>) -> Result<Admission<R>, Error> {
        match sent.resent {
            Some(resent) => Ok(Admission::Resent(resent)),
            None => self.admit_new(sent),
        }
    }
}

/// Returns the refusal of a request number on a call of an interactive transaction.
pub(super) fn numbered_in_txn() -> Error {
    Error::malformed(
        "a request number on a call of an interactive transaction, whose Commit carries it",
    )
}

#[cfg(test)]
#[path = "tests/requests.rs"]
mod tests;

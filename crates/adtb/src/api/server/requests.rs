//! Request ids: the one gate a call carrying one passes, the calls running under each id, and
//! the record of each that committed, a row of `catalog::requests` its own transaction inserts.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::task::Waker;

use adtb_lang::ids::{engine_ctor as k, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::types::Ty;
use adtb_sys::lock::Lock;
use adtb_wire::wire::{self, Limits, Reader, ResultType, Value, Writer};

use crate::api::entered::{Enters, Handle};
use crate::catalog::StoredPosition;
use crate::catalog::{
    Codec, Ctor, Decode, Field, Fields, Relation, Rot, ctor_fields, engine_relation, field,
    relation,
};
use crate::exec::{Grant, Val};
use crate::key::hex_digits;
use crate::runtime::Runtime;
use crate::write::{self, Txn};

use super::super::command::word;
use super::super::text::{DynRows, Prepared, rows};
use super::super::wire::{from_wire, outdated_zone, result_type, structure};
use super::super::{Entered, Error, Position, RejectReason, TxnId, Unreturned};
use super::call::Work;
use super::ending::Reply;
use super::result::Completion;
use super::session::RoleSession;
use super::store::{self, Changes};
use super::tables::{CallOrigin, RoleId};

/// The id a client gives a request it may resend: its client id and the request's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId {
    client: [u8; 16],
    number: u64,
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
    client: [u8; 16],
    number: u64,
    /// The hash of the role, the call and its arguments.
    call: [u8; 32],
    position: Position,
    attempts: u32,
    /// The instant of the commit, in microseconds.
    committed: i64,
    /// The type and the rows of each result, as [`reply`] writes them; `None` once the reply is
    /// purged.
    reply: Option<Vec<u8>>,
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
        let StoredPosition { epoch, lsn } = r.position(POSITION)?;
        Ok(RequestRow {
            client: (r.bytes(CLIENT)?.try_into()).map_err(|_| r.bad(CLIENT))?,
            number: r.int(NUMBER)?.cast_unsigned(),
            call: (r.bytes(CALL)?.try_into()).map_err(|_| r.bad(CALL))?,
            position: Position {
                epoch: epoch.cast_unsigned(),
                lsn: lsn.cast_unsigned(),
            },
            attempts: u32::try_from(r.int32(ATTEMPTS)?).map_err(|_| r.bad(ATTEMPTS))?,
            committed: r.instant(COMMITTED)?,
            reply: r.optional_bytes(REPLY)?.map(<[u8]>::to_vec),
        })
    })];
}

impl RequestRow {
    fn value(&self, codec: &Codec<RequestRow>) -> Val {
        let bytes = |b: &[u8]| Val::Bytes(Arc::from(b));
        let position = Val::ctor(
            0,
            vec![
                Val::Int(self.position.epoch.cast_signed()),
                Val::Int(self.position.lsn.cast_signed()),
            ],
        );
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
    /// reply.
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
                    return Err(self.unreturned(match vals.iter().any(outdated_zone) {
                        true => Unreturned::ZoneRulesChanged,
                        false => Unreturned::Retyped,
                    }));
                };
                Ok(rows(now.schema, ty, formed).wired(w).delivered(ordered))
            })
            .collect()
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
        CallOrigin::Migration { version } => {
            h.update(b"migration");
            h.update(&version.to_le_bytes());
        }
    }
    h.update(args);
    *h.finalize().as_bytes()
}

/// What `catalog::requests` holds of a client.
struct Held {
    /// Its rows with a reply.
    replied: Vec<RequestRow>,
    /// Its low-water mark: one above the highest number whose reply is purged.
    low: u64,
}

impl Held {
    fn of(rows: impl IntoIterator<Item = RequestRow>) -> Held {
        let (replied, marks): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.reply.is_some());
        let low = marks.iter().map(|r| r.number.saturating_add(1)).max();
        Held {
            replied,
            low: low.unwrap_or(0),
        }
    }
}

/// The request a call is sent under.
pub(super) struct Sent<R: Runtime> {
    id: RequestId,
    /// The hash of its arguments, or why they are none of the call.
    pub(super) args: Result<[u8; 32], Error>,
    /// The hash its record and its running call hold, once its arguments have one.
    hash: Option<[u8; 32]>,
    /// Whether its number is below the client's low-water mark, with no record and no running call.
    pub(super) expired: bool,
    /// The request of the same number, role, call and arguments that committed or runs.
    pub(super) resent: Option<Resent<R>>,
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

/// The calls running under a request id, by id.
pub(in crate::api) struct Requests<R: Runtime> {
    rt: R,
    running: Arc<Lock<BTreeMap<RequestId, Arc<Running<R>>>>>,
}

impl<R: Runtime> Requests<R> {
    pub(in crate::api) fn new(rt: R) -> Requests<R> {
        Requests {
            rt,
            running: Arc::new(Lock::new(BTreeMap::new())),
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
    map: Arc<Lock<BTreeMap<RequestId, Arc<Running<R>>>>>,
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
                changes.apply(e, tx, grant)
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
        let wakers = {
            let mut ended = self.running.ended.lock(&self.running.rt);
            if ended.0.is_some() {
                return;
            }
            ended.0 = Some(outcome);
            std::mem::take(&mut ended.1)
        };
        let mut map = self.map.lock(&self.running.rt);
        if map
            .get(&self.id)
            .is_some_and(|r| Arc::ptr_eq(r, &self.running))
        {
            map.remove(&self.id);
        }
        drop(map);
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

impl<R: Runtime> Entered<'_, R> {
    /// Returns the request `id` that committed or runs when its call hashes to `hash`, and whether
    /// `id` has expired. Purge first the replies of the client's requests committed longer ago than
    /// the `RequestWindow` setting, which raises its low-water mark one above the highest purged.
    fn resent(
        &self,
        id: RequestId,
        hash: Option<[u8; 32]>,
    ) -> Result<(Option<Resent<R>>, bool), Error> {
        let requests = &self.activity.requests;
        if let Some(r) = requests.running.lock(&requests.rt).get(&id) {
            let same = hash == Some(r.hash);
            return Ok((same.then(|| Resent::Joins(r.clone())), false));
        }
        let Held { replied, low } = self.purge_requests(id.client)?;
        Ok(match replied.into_iter().find(|r| r.number == id.number) {
            Some(row) => {
                let same = hash == Some(row.call);
                (same.then(|| Resent::Replays(Arc::new(row))), false)
            }
            None => (None, id.number < low),
        })
    }

    /// Admit request `id` of a call whose role, call and arguments hash to `hash`, as the first
    /// rule that applies says:
    ///
    /// 1. a request that committed is not run again: it replays the recorded reply when `hash`
    ///    is the recorded one, and is refused `RequestReused` otherwise;
    /// 2. a request still running is joined when `hash` is its own, and is refused
    ///    `RequestReused` otherwise;
    /// 3. a request numbered below the client's low-water mark is refused `RequestExpired`;
    /// 4. any other request runs.
    fn admit_request(&self, id: RequestId, hash: [u8; 32]) -> Result<Admission<R>, Error> {
        let requests = &self.activity.requests;
        let running = {
            let mut map = requests.running.lock(&requests.rt);
            if let Some(r) = map.get(&id) {
                return match r.hash == hash {
                    true => Ok(Admission::Resent(Resent::Joins(r.clone()))),
                    false => Err(Error::rejected(RejectReason::RequestReused)),
                };
            }
            let r = Arc::new(Running {
                rt: requests.rt.clone(),
                hash,
                ended: Lock::new((None, Vec::new())),
            });
            map.insert(id, r.clone());
            r
        };
        let runs = Runs {
            id,
            running,
            map: requests.running.clone(),
            recorded: None,
        };
        let held = Held::of(
            self.requests_of(id.client)
                .inspect_err(|err| runs.failed(err))?,
        );
        let refused = match (held.replied.into_iter()).find(|r| r.number == id.number) {
            Some(row) if row.call == hash => {
                let row = Arc::new(row);
                runs.end(Ended::Committed(row.clone()));
                return Ok(Admission::Resent(Resent::Replays(row)));
            }
            Some(_) => RejectReason::RequestReused,
            None if id.number < held.low => RejectReason::RequestExpired,
            None => return Ok(Admission::Runs(runs)),
        };
        let refused = Error::rejected(refused);
        runs.failed(&refused);
        Err(refused)
    }

    /// Returns the rows of `catalog::requests` of `client`.
    fn requests_of(&self, client: [u8; 16]) -> Result<Vec<RequestRow>, Error> {
        Ok(self
            .request_rows()?
            .into_iter()
            .filter(|(r, _)| r.client == client)
            .map(|(r, _)| r)
            .collect())
    }

    /// Returns each row of `catalog::requests` with its value, read in a transaction of its own.
    fn request_rows(&self) -> Result<Vec<(RequestRow, Val)>, Error> {
        let codec = Codec::<RequestRow>::new(self.schema());
        store::run(self, false, &mut |e, tx, id, _| {
            let rows = (e.db.relation_rows(tx, codec.relation(), None))
                .map_err(|error| e.write_error(id, error))?;
            rows.into_iter()
                .map(|v| {
                    let row = codec
                        .decode_val(e.schema(), &v)
                        .map_err(|r: Rot| e.write_error(id, write::Rot::Catalog(r).into()))?;
                    Ok((row, v))
                })
                .collect()
        })
    }

    /// Purge the replies of `client` committed longer ago than the `RequestWindow` setting,
    /// leaving one row without a reply at the highest number purged in place of every other
    /// such row. Returns what is left.
    fn purge_requests(&self, client: [u8; 16]) -> Result<Held, Error> {
        let window = self.settings.lock(&self.rt).requests;
        let window = i64::try_from(window.as_micros()).unwrap_or(i64::MAX);
        let before = self.clock().saturating_sub(window);
        let held: Vec<(RequestRow, Val)> = (self.request_rows()?.into_iter())
            .filter(|(r, _)| r.client == client)
            .collect();
        let purged: Vec<&(RequestRow, Val)> = (held.iter())
            .filter(|(r, _)| r.reply.is_none() || r.committed < before)
            .collect();
        let left = Held::of(held.iter().map(|(r, _)| RequestRow {
            reply: r.reply.clone().filter(|_| r.committed >= before),
            ..r.clone()
        }));
        if purged.iter().all(|(r, _)| r.reply.is_none()) {
            return Ok(left);
        }
        let Some((top, _)) = purged.iter().copied().max_by_key(|(r, _)| r.number) else {
            return Ok(left);
        };
        let mark = RequestRow {
            reply: None,
            ..top.clone()
        };
        let codec = Codec::<RequestRow>::new(self.schema());
        let rel = engine_relation(self.schema(), engine_rel::REQUESTS);
        store::run(self, true, &mut |_, _, _, changes| {
            for (_, v) in &purged {
                changes.delete(rel, v.clone());
            }
            changes.insert(rel, mark.value(&codec));
            Ok(())
        })?;
        Ok(left)
    }
}

impl<R: Runtime> RoleSession<R> {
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
        let (resent, expired) = e.resent(id, hash)?;
        Ok(Some(Sent {
            id,
            args,
            hash,
            expired,
            resent,
        }))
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
        sent.args?;
        let hash = sent
            .hash
            .expect("arguments that have a hash give the request one");
        self.admit_request(sent.id, hash)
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

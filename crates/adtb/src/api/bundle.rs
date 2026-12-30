//! Bundles: the header of a bundle file, the rows of `catalog::bundles` and `catalog::registered`
//! that hold their deployment state, leases, retirement and supersession.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use adtb_lang::ast::{self, BundleHeader, BundleName, ExprKind, HeaderClause, Lit};
use adtb_lang::check::Command;
use adtb_lang::ids::{CatCtorId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::parse::reads_as_bundle_name;
use adtb_lang::schema::Schema;
use adtb_lang::span::Diag;
use adtb_lang::types::{RelId, Ty};
use adtb_sys::lock::{Lock, LockGuard};

use crate::catalog::{
    self, Catalog, Codec, Ctor, Decode, Deployed, Fact, Field, Fields, Kind, Mark, Origin, Reading,
    Relation, Rewrite, Rot, Sum, ctor_fields, field, nullary, payload, relation, saturated, sum,
};
use crate::exec::{self, F64, Val};
use crate::key::{Scalar, Value};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Halt, HoldWait, OnWait, Share};
use adtb_store::storage::Pager;

use super::cause::Corruption;
use super::error::{Error, RejectReason};
use super::server::CommitBy;
use super::settings::Settings;
use super::statements::Refusal;
use super::text::{DynRows, Prepared, rows};
use super::{Engine, Entered, OWNER_ID, OWNER_ROLE, OpenError, corrupt};

#[cfg(test)]
#[path = "tests/bundle.rs"]
mod tests;

/// The edition of the specification this engine implements.
pub(super) const EDITION: &str = "2026-10";

/// The header of a bundle file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) name: String,
    pub(super) family: String,
    pub(super) version: String,
    pub(super) pins: u64,
    /// The pinned version's hash, 64 lowercase hex digits.
    pub(super) hash: String,
    pub(super) catalog: Option<u64>,
    pub(super) edition: String,
    /// The lease the header states, in microseconds.
    pub(super) lease: Option<i64>,
    pub(super) hides_new: bool,
    pub(super) priority: exec::Priority,
    /// What the budget clause states of the bundle's running calls.
    share: Share,
}

impl Header {
    /// Returns the header `h` states, refusing a clause this engine does not run and a pinned
    /// version with no hash at its line and column in `src`.
    ///
    /// Preconditions: `h` is the header of the bundle file `src`.
    pub(super) fn of(h: &BundleHeader, src: &str) -> Result<Header, Error> {
        let hash = h.pins.hash.as_ref().ok_or_else(|| {
            let unhashed = Diag::new(
                h.pins.span,
                "a bundle header states its pinned version's hash",
            );
            Error::diagnostic(unhashed, src)
        })?;
        let mut header = Header {
            name: format!("{}-{}", h.name.family, h.name.version),
            family: h.name.family.clone(),
            version: h.name.version.clone(),
            pins: h.pins.number,
            hash: hash.to_ascii_lowercase(),
            catalog: h.catalog.as_ref().map(|v| v.number),
            edition: h.edition.clone(),
            lease: None,
            hides_new: false,
            priority: exec::Priority::Regular,
            share: Share::default(),
        };
        for clause in &h.clauses {
            match clause {
                HeaderClause::Lease(e) => header.lease = Some(lease(e)?),
                HeaderClause::Priority(p) => {
                    header.priority = priority(&p.text)
                        .filter(|c| *c != exec::Priority::AdHoc)
                        .ok_or_else(|| {
                            Error::invalid(format!(
                                "a bundle's priority is background or regular, not `{}`",
                                p.text
                            ))
                        })?;
                }
                HeaderClause::HideNewConstructors => header.hides_new = true,
                HeaderClause::Budget(r) => header.share = super::quota::share(r)?,
            }
        }
        Ok(header)
    }

    /// Returns what the budget clause states of the bundle's running calls.
    pub(super) fn share(&self) -> Share {
        self.share
    }

    /// Returns the lease duration, in microseconds, under the file settings `s`.
    fn lease(&self, s: &Settings) -> i64 {
        self.lease.unwrap_or(s.lease)
    }
}

/// Returns the microseconds of the duration literal `e`.
fn lease(e: &ast::Expr) -> Result<i64, Error> {
    let ExprKind::Lit(Lit::Duration { amount, unit }) = &e.kind else {
        return Err(Error::invalid("a lease is a duration literal"));
    };
    ast::duration_unit(unit)
        .and_then(|per| i64::try_from(*amount).ok()?.checked_mul(per))
        .filter(|&d| d > 0)
        .ok_or_else(|| Error::invalid(format!("`{amount}{unit}` is no lease")))
}

/// Each priority class with the word that names it.
const PRIORITIES: [(&str, exec::Priority); 3] = [
    ("AdHoc", exec::Priority::AdHoc),
    ("Background", exec::Priority::Background),
    ("Regular", exec::Priority::Regular),
];

/// A value the engine built as a row of `catalog::bundles` or `catalog::registered` that is no
/// constructor's value.
#[derive(Debug)]
pub(super) enum BadRow {
    NotARow(Val),
}

impl fmt::Display for BadRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BadRow::NotARow(v) => write!(f, "a catalog row is {v}"),
        }
    }
}

/// Returns the priority class the word `p` names, in any case.
fn priority(p: &str) -> Option<exec::Priority> {
    PRIORITIES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(p))
        .map(|(_, c)| *c)
}

/// Returns the fixed id of the constructor of `catalog::Priority` that names class `c`.
fn priority_ctor(c: exec::Priority) -> CatCtorId {
    match c {
        exec::Priority::AdHoc => k::PRIORITY_AD_HOC,
        exec::Priority::Background => k::PRIORITY_BACKGROUND,
        exec::Priority::Regular => k::PRIORITY_REGULAR,
    }
}

/// The state of a bundle's row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Active,
    Superseded(i64),
    Retired(i64),
}

/// A row of `catalog::bundles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(super) id: i64,
    pub(super) header: Header,
    pub(super) owner: String,
    /// The last renewal of the lease, in microseconds since the epoch.
    pub(super) renewed: i64,
    pub(super) state: State,
    /// Whether the lease stays expired whatever the settings, until a registration renews it.
    pub(super) latched: bool,
}

impl Row {
    pub(super) fn retired(&self) -> bool {
        matches!(self.state, State::Retired(_))
    }

    /// Returns the fact that latches this renewal of its lease as expired.
    fn expiry(&self) -> Fact {
        Fact::Expired(self.id, self.renewed)
    }

    /// Returns whether the lease is latched as expired or has run out at `now` under the file
    /// settings `s`, with the primary's grace.
    fn expired(&self, now: i64, s: &Settings) -> bool {
        self.latched || now >= self.renewed + self.header.lease(s) + s.grace
    }

    /// Returns whether the bundle is live at `now` under the file settings `s`: neither retired,
    /// superseded nor expired.
    pub(super) fn live(&self, now: i64, s: &Settings) -> bool {
        self.state == State::Active && !self.expired(now, s)
    }

    /// Returns whether a bind or call at `now` writes a renewal: an eighth of the lease has
    /// passed since the last, and the lease has not run out.
    fn renewal_due(&self, now: i64, s: &Settings) -> bool {
        let lease = self.header.lease(s);
        now - self.renewed >= lease / 8 && now < self.renewed + lease
    }

    /// Returns when the lease runs out under the file settings `s`, in microseconds since the
    /// epoch, before the primary's grace.
    pub(super) fn lease_until(&self, s: &Settings) -> i64 {
        self.renewed + self.header.lease(s)
    }

    /// Returns why a bind or call of the bundle is refused at `now`, the call's query named
    /// `query`, if it is.
    fn refusal(&self, now: i64, s: &Settings, query: &str) -> Option<RejectReason> {
        let bundle = self.header.name.clone();
        match self.state {
            State::Retired(_) => Some(RejectReason::Retired { bundle }),
            State::Superseded(_) => Some(RejectReason::BundleSuperseded { bundle }),
            State::Active if self.expired(now, s) => Some(RejectReason::BundleExpired {
                bundle,
                query: query.to_owned(),
            }),
            State::Active => None,
        }
    }
}

/// A bundle whose registration passed every check: its header, calls and file text.
pub(super) struct Passed<'a> {
    pub(super) header: &'a Header,
    pub(super) calls: Vec<CallRow>,
    pub(super) text: &'a str,
}

/// What a registered call is: a query, a transaction or an imported function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Callable {
    Query,
    Txn,
    Fn,
}

impl Callable {
    /// Returns the fields of the constructor of `catalog::Registered` a call of this kind is a
    /// row of.
    fn fields(self) -> Call {
        match self {
            Callable::Query => QUERY,
            Callable::Txn => TXN,
            Callable::Fn => IMPORTED_FN,
        }
    }
}

/// One registered call of a bundle, as a row of `catalog::registered` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CallRow {
    pub(super) kind: Callable,
    pub(super) name: String,
    pub(super) ordinal: i64,
    pub(super) signature: String,
    pub(super) text: String,
}

/// That a text is one a database holds, which [`Stored`] alone finds.
pub(super) struct HeldText(());

/// The rows of `catalog::bundles` and `catalog::registered`, by bundle name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Stored {
    pub(super) bundles: BTreeMap<String, Row>,
    /// The registered calls of each bundle, by bundle id, with their row ids.
    calls: BTreeMap<i64, Vec<(i64, CallRow)>>,
    pub(super) deployed: Deployed,
}

impl Stored {
    /// Returns `sys::pending_drops` of `schema` and its rows: each drop of `drops`, once with each
    /// bundle holding it.
    ///
    /// Fail as corrupt when a bundle holding a drop has no row of `catalog::bundles`.
    pub(super) fn pending_drops(
        &self,
        schema: &Schema,
        drops: Vec<catalog::PendingDrop>,
    ) -> Result<(RelId, BTreeSet<Val>), OpenError> {
        let layout = write::EngineRow::new(
            schema,
            k::PENDING_DROP,
            [
                f::PENDING_DROP_OBJECT,
                f::PENDING_DROP_DROPPED,
                f::PENDING_DROP_BLOCKING,
            ],
        )
        .map_err(corrupt)?;
        let mut rows = BTreeSet::new();
        for d in drops {
            for bundle in d.blocking {
                let Some(row) = self.bundles.get(&bundle) else {
                    let object = d.object;
                    return Err(corrupt(Corruption::UnstoredHolder { object, bundle }));
                };
                rows.insert(layout.row([
                    Val::text(&d.object),
                    Val::Int(saturated(d.dropped)),
                    Val::Int(row.id),
                ]));
            }
        }
        let rel = catalog::engine_relation(schema, engine_rel::PENDING_DROPS);
        Ok((rel, rows))
    }

    /// Returns each active bundle whose lease and grace ran out at `now` under the file settings `s`
    /// and is not latched as expired.
    fn ended(&self, now: i64, s: &Settings) -> Vec<Row> {
        let ended = |r: &&Row| r.state == State::Active && !r.latched && r.expired(now, s);
        self.bundles.values().filter(ended).cloned().collect()
    }

    /// Returns the name of each bundle live at `now` under the file settings `s`.
    pub(super) fn live(&self, now: i64, s: &Settings) -> BTreeSet<String> {
        self.bundles
            .values()
            .filter(|r| r.live(now, s))
            .map(|r| r.header.name.clone())
            .collect()
    }

    /// Returns the name of each bundle live at `now` under the file settings `s` that a
    /// registration has succeeded for, which migrations check against.
    pub(super) fn readers(&self, now: i64, s: &Settings) -> BTreeSet<String> {
        self.bundles
            .values()
            .filter(|r| r.live(now, s) && self.deployed.registered.contains_key(&r.id))
            .map(|r| r.header.name.clone())
            .collect()
    }

    /// Returns the text of each live bundle at `now`, under the file settings `s`, that a role
    /// registered by the command, by name.
    pub(super) fn commanded(&self, now: i64, s: &Settings) -> BTreeMap<String, String> {
        self.bundles
            .values()
            .filter(|r| r.live(now, s))
            .filter_map(|r| {
                let m = self.deployed.registered.get(&r.id)?;
                (m.origin == Origin::Command).then(|| (r.header.name.clone(), m.text.clone()))
            })
            .collect()
    }

    /// Returns that the file holds `r`, a bundle of its name registered from its text, `None` when
    /// it does not.
    pub(super) fn holds(&self, r: &super::Registration) -> Option<HeldText> {
        let rows = self.bundles.values();
        let held = r.header().is_some()
            && rows.filter(|row| row.header.name == r.name()).any(|row| {
                let held = self.deployed.registered.get(&row.id);
                held.is_some_and(|m| m.text == r.text())
            });
        held.then_some(HeldText(()))
    }

    /// Returns the text the bundle of row id `id` was registered from, `None` when none is held.
    pub(super) fn text_of(&self, id: i64) -> Option<(&str, HeldText)> {
        let m = self.deployed.registered.get(&id)?;
        Some((&m.text, HeldText(())))
    }

    /// Returns the id of the role bundle row `row` runs as.
    pub(super) fn owner_of(&self, row: &Row) -> i64 {
        self.deployed
            .registered
            .get(&row.id)
            .map_or(OWNER_ID, |m| m.role)
    }

    pub(super) fn next_bundle(&self) -> i64 {
        self.bundles.values().map(|r| r.id).max().unwrap_or(0) + 1
    }

    pub(super) fn next_call(&self) -> i64 {
        self.calls
            .values()
            .flatten()
            .map(|(id, _)| *id)
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Returns the row id of call `name` of bundle `bundle`.
    pub(super) fn call_id(&self, bundle: &str, name: &str) -> Option<i64> {
        let b = self.bundles.get(bundle)?.id;
        let calls = self.calls.get(&b)?;
        calls
            .iter()
            .find(|(_, c)| c.name == name)
            .map(|(id, _)| *id)
    }

    /// Returns the calls stored for bundle `id`, without their row ids.
    pub(super) fn calls_of(&self, id: i64) -> Vec<&CallRow> {
        self.calls
            .get(&id)
            .map(|cs| cs.iter().map(|(_, c)| c).collect())
            .unwrap_or_default()
    }
}

const BUNDLE: Fields = ctor_fields(
    k::BUNDLE,
    &[
        "id",
        "name",
        "family",
        "owner",
        "pins",
        "hash",
        "edition",
        "catalog",
        "hides_new",
        "lease",
        "renewed",
        "priority",
        "memory_share",
        "workers",
        "state",
    ],
);
const BUNDLE_ID: Field = field(BUNDLE, "id");
const BUNDLE_NAME: Field = field(BUNDLE, "name");
const FAMILY: Field = field(BUNDLE, "family");
const OWNER: Field = field(BUNDLE, "owner");
const PINS: Field = field(BUNDLE, "pins");
const HASH: Field = field(BUNDLE, "hash");
const EDITION_F: Field = field(BUNDLE, "edition");
const CATALOG: Field = field(BUNDLE, "catalog");
const HIDES_NEW: Field = field(BUNDLE, "hides_new");
const LEASE: Field = field(BUNDLE, "lease");
const RENEWED: Field = field(BUNDLE, "renewed");
const MEMORY_SHARE: Field = field(BUNDLE, "memory_share");
const WORKERS: Field = field(BUNDLE, "workers");
const PRIORITY: Sum = sum(
    field(BUNDLE, "priority"),
    &[
        nullary(k::PRIORITY_AD_HOC),
        nullary(k::PRIORITY_BACKGROUND),
        nullary(k::PRIORITY_REGULAR),
    ],
);
const AT: &[&str] = &["at"];
const AT_KIND: &[Kind] = &[Kind::Scalar(Scalar::Instant)];
const STATE: Sum = sum(
    field(BUNDLE, "state"),
    &[
        nullary(k::BUNDLE_ACTIVE),
        payload(k::BUNDLE_SUPERSEDED, AT, AT_KIND),
        payload(k::BUNDLE_RETIRED, AT, AT_KIND),
    ],
);

impl Relation for relation::Bundles {
    type Row = Row;
}

impl Decode for Row {
    type Relation = relation::Bundles;
    const CTORS: &'static [Ctor<Row>] =
        &[Ctor::new(BUNDLE, bundle_row).with_sums(&[PRIORITY, STATE])];
}

/// Returns the bundle row `r` holds, its lease not latched.
fn bundle_row(r: &catalog::Row<'_>) -> Result<Row, Rot> {
    let (name, family) = (r.text(BUNDLE_NAME)?, r.text(FAMILY)?);
    if !reads_as_bundle_name(name) {
        return Err(r.refused(format!(
            "names `{name}`, not a bundle name of a family, a hyphen and a version"
        )));
    }
    let (named, version) = name
        .rsplit_once('-')
        .expect("a bundle name holds a hyphen before its version");
    if named != family {
        return Err(r.refused(format!(
            "names bundle `{name}` under family `{family}`, not `{named}`"
        )));
    }
    let catalog = match r.optional_int(CATALOG)? {
        Some(c) => Some(u64::try_from(c).map_err(|_| r.bad(CATALOG))?),
        None => None,
    };
    let priority = match r.ctor(PRIORITY)?.0 {
        k::PRIORITY_AD_HOC => exec::Priority::AdHoc,
        k::PRIORITY_BACKGROUND => exec::Priority::Background,
        k::PRIORITY_REGULAR => exec::Priority::Regular,
        other => return Err(r.unlisted(PRIORITY, other)),
    };
    let workers = match r.optional_int32(WORKERS)? {
        Some(w) => Some(usize::try_from(w).map_err(|_| r.bad(WORKERS))?),
        None => None,
    };
    let state = match r.ctor(STATE)? {
        (k::BUNDLE_ACTIVE, _) => State::Active,
        (k::BUNDLE_SUPERSEDED, at) => State::Superseded(r.payload_instant(STATE, at)?),
        (k::BUNDLE_RETIRED, at) => State::Retired(r.payload_instant(STATE, at)?),
        (other, _) => return Err(r.unlisted(STATE, other)),
    };
    Ok(Row {
        id: r.int(BUNDLE_ID)?,
        header: Header {
            name: name.to_owned(),
            family: family.to_owned(),
            version: version.to_owned(),
            pins: u64::try_from(r.int(PINS)?).map_err(|_| r.bad(PINS))?,
            hash: r.bytes(HASH)?.iter().map(|x| format!("{x:02x}")).collect(),
            catalog,
            edition: r.text(EDITION_F)?.to_owned(),
            lease: r.optional_duration(LEASE)?,
            hides_new: r.flag(HIDES_NEW)?,
            priority,
            share: Share::new(r.optional_f64(MEMORY_SHARE)?, workers),
        },
        owner: r.text(OWNER)?.to_owned(),
        renewed: r.instant(RENEWED)?,
        state,
        latched: false,
    })
}

/// A row of `catalog::registered`: a call with its row id and its bundle's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Registered {
    id: i64,
    bundle: i64,
    call: CallRow,
}

impl Registered {
    /// Returns the id of the call's bundle.
    pub(super) fn bundle(&self) -> i64 {
        self.bundle
    }
}

const CALL: &[&str] = &[
    "id",
    "bundle",
    "name",
    "ordinal",
    "signature",
    "text",
    "limit",
];

/// The fields of one constructor of `catalog::registered`.
#[derive(Clone, Copy)]
struct Call {
    id: Field,
    bundle: Field,
    name: Field,
    ordinal: Field,
    signature: Field,
    text: Field,
    limit: Field,
}

/// Returns the fields of constructor `ctor` of `catalog::registered`.
const fn call(ctor: CatCtorId) -> Call {
    let fields = ctor_fields(ctor, CALL);
    Call {
        id: field(fields, "id"),
        bundle: field(fields, "bundle"),
        name: field(fields, "name"),
        ordinal: field(fields, "ordinal"),
        signature: field(fields, "signature"),
        text: field(fields, "text"),
        limit: field(fields, "limit"),
    }
}

const QUERY: Call = call(k::REGISTERED_QUERY);
const TXN: Call = call(k::REGISTERED_TXN);
const IMPORTED_FN: Call = call(k::REGISTERED_IMPORTED_FN);

impl Relation for relation::Registered {
    type Row = Registered;
}

impl Decode for Registered {
    type Relation = relation::Registered;
    const CTORS: &'static [Ctor<Registered>] = &[
        Ctor::new(QUERY.id.fields(), |r| registered(r, Callable::Query)),
        Ctor::new(TXN.id.fields(), |r| registered(r, Callable::Txn)),
        Ctor::new(IMPORTED_FN.id.fields(), |r| registered(r, Callable::Fn)),
    ];
}

/// Returns the registered call of kind `kind` that `r` holds.
fn registered(r: &catalog::Row<'_>, kind: Callable) -> Result<Registered, Rot> {
    let h = kind.fields();
    Ok(Registered {
        id: r.int(h.id)?,
        bundle: r.int(h.bundle)?,
        call: CallRow {
            kind,
            name: r.text(h.name)?.to_owned(),
            ordinal: r.int32(h.ordinal)?,
            signature: r.text(h.signature)?.to_owned(),
            text: r.text(h.text)?.to_owned(),
        },
    })
}

/// The relations the deployment rows live in, with their codecs.
struct Tables<'s> {
    schema: &'s Schema,
    bundle_codec: Codec<Row>,
    call_codec: Codec<Registered>,
    bundles: RelId,
    registered: RelId,
}

impl<'s> Tables<'s> {
    fn of(schema: &'s Schema) -> Tables<'s> {
        let bundle_codec = Codec::<Row>::new(schema);
        let call_codec = Codec::<Registered>::new(schema);
        Tables {
            schema,
            bundles: bundle_codec.relation(),
            registered: call_codec.relation(),
            bundle_codec,
            call_codec,
        }
    }

    /// Returns the value of `row`.
    fn bundle_value(&self, row: &Row) -> Val {
        let h = &row.header;
        let codec = &self.bundle_codec;
        let state = match row.state {
            State::Active => Val::ctor(codec.tag(STATE, k::BUNDLE_ACTIVE), Vec::new()),
            State::Superseded(at) => Val::ctor(
                codec.tag(STATE, k::BUNDLE_SUPERSEDED),
                vec![Val::Instant(at)],
            ),
            State::Retired(at) => {
                Val::ctor(codec.tag(STATE, k::BUNDLE_RETIRED), vec![Val::Instant(at)])
            }
        };
        let priority = codec.tag(PRIORITY, priority_ctor(h.priority));
        let (c, fields) = codec.encode(
            k::BUNDLE,
            [
                (BUNDLE_ID, Val::Int(row.id)),
                (BUNDLE_NAME, Val::text(&h.name)),
                (FAMILY, Val::text(&h.family)),
                (OWNER, Val::text(&row.owner)),
                (PINS, Val::Int(int(h.pins))),
                (HASH, Val::Bytes(unhex(&h.hash).into())),
                (EDITION_F, Val::text(&h.edition)),
                (
                    CATALOG,
                    h.catalog
                        .map_or_else(Val::none, |c| Val::some(Val::Int(int(c)))),
                ),
                (HIDES_NEW, Val::bool(h.hides_new)),
                (
                    LEASE,
                    h.lease
                        .map_or_else(Val::none, |l| Val::some(Val::Duration(l))),
                ),
                (RENEWED, Val::Instant(row.renewed)),
                (PRIORITY.field(), Val::ctor(priority, Vec::new())),
                (
                    MEMORY_SHARE,
                    (h.share.memory()).map_or_else(Val::none, |m| Val::some(Val::F64(F64::new(m)))),
                ),
                (
                    WORKERS,
                    (h.share.workers()).map_or_else(Val::none, |w| {
                        Val::some(Val::Int(i64::try_from(w).unwrap_or(i64::MAX)))
                    }),
                ),
                (STATE.field(), state),
            ],
        );
        Val::ctor(c, fields)
    }

    /// Returns the value of call `c`, row `id` of bundle `bundle`.
    fn call_value(&self, id: i64, bundle: i64, c: &CallRow) -> Val {
        let h = c.kind.fields();
        let (kind, fields) = self.call_codec.encode(
            h.id.fields().ctor(),
            [
                (h.id, Val::Int(id)),
                (h.bundle, Val::Int(bundle)),
                (h.name, Val::text(&c.name)),
                (h.ordinal, Val::Int(c.ordinal)),
                (h.signature, Val::text(&c.signature)),
                (h.text, Val::text(&c.text)),
                (h.limit, Val::none()),
            ],
        );
        Val::ctor(kind, fields)
    }

    /// Returns the stored form of `v`, a row of `rel`.
    fn stored(&self, rel: RelId, v: &Val) -> Result<(u32, Vec<Value>), OpenError> {
        let Val::Ctor(c, fs) = v else {
            return Err(corrupt(BadRow::NotARow(v.clone())));
        };
        let fields = exec::row(self.schema, rel, *c)
            .iter()
            .zip(fs.iter())
            .map(|((_, t), v)| exec::to_stored(&exec::field_type(self.schema, t), v))
            .collect::<Result<Vec<_>, _>>()
            .map_err(corrupt)?;
        Ok((*c, fields))
    }
}

fn int(n: u64) -> i64 {
    i64::try_from(n).expect("a version fits 63 bits")
}

/// Returns the bytes of the hex digits `h`.
fn unhex(h: &str) -> Vec<u8> {
    (0..h.len() / 2)
        .filter_map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// Returns the rows of `catalog::bundles` and `catalog::registered` the latest commit holds.
pub(super) fn stored<R: Runtime>(
    catalog: &Catalog,
    reading: &mut Reading,
    pager: &Pager<R>,
    txns: &Transactions<R>,
) -> Result<Stored, OpenError> {
    let schema = catalog.schema();
    let mut out = Stored::default();
    let bundles = catalog.committed(pager, txns, &Codec::<Row>::new(schema));
    for row in bundles.map_err(corrupt)? {
        out.bundles.insert(row.header.name.clone(), row);
    }
    let calls = catalog.committed(pager, txns, &Codec::<Registered>::new(schema));
    for r in calls.map_err(corrupt)? {
        out.calls.entry(r.bundle).or_default().push((r.id, r.call));
    }
    for calls in out.calls.values_mut() {
        calls.sort_by_key(|(_, c)| c.ordinal);
    }
    out.deployed = catalog.deployed(reading, pager, txns).map_err(corrupt)?;
    for row in out.bundles.values_mut() {
        row.latched = out.deployed.expired.get(&row.id) == Some(&row.renewed);
    }
    Ok(out)
}

/// The rows one deployment write puts in place: each bundle row with the row it replaces, and
/// the calls it adds.
#[derive(Default)]
pub(super) struct Writes {
    bundles: Vec<(Option<Row>, Row)>,
    calls: Vec<Registered>,
    facts: Vec<Fact>,
}

impl Writes {
    /// Write these rows as one durable transaction.
    pub(super) fn commit<R: Runtime>(
        self,
        catalog: &Catalog,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<(), OpenError> {
        if self.bundles.is_empty() && self.calls.is_empty() && self.facts.is_empty() {
            return Ok(());
        }
        let t = Tables::of(catalog.schema());
        let mut bundles = Rewrite {
            relation: t.bundles,
            deleted: Vec::new(),
            inserted: Vec::new(),
        };
        for (old, new) in &self.bundles {
            if let Some(old) = old {
                bundles
                    .deleted
                    .push(t.stored(t.bundles, &t.bundle_value(old))?);
            }
            bundles
                .inserted
                .push(t.stored(t.bundles, &t.bundle_value(new))?);
        }
        let calls = Rewrite {
            relation: t.registered,
            deleted: Vec::new(),
            inserted: self
                .calls
                .iter()
                .map(
                    |Registered {
                         id,
                         bundle: b,
                         call: c,
                     }| t.stored(t.registered, &t.call_value(*id, *b, c)),
                )
                .collect::<Result<_, _>>()?,
        };
        catalog
            .deploy_with(pager, txns, &[bundles, calls], &self.facts)
            .map(drop)
            .map_err(corrupt)
    }
}

/// Record each bundle of `headers` that is not recorded yet, and supersede every active bundle
/// an open registered that they do not name, as one durable transaction. On a file without
/// family owners yet, give the schema owner every family it holds a bundle of.
pub(super) fn record<R: Runtime>(
    catalog: &Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
    stored: &mut Stored,
    headers: &[&Header],
    now: i64,
    ending: Option<&Settings>,
) -> Result<(), OpenError> {
    let mut writes = Writes::default();
    let mut next = stored.next_bundle();
    for h in headers {
        if !stored.bundles.contains_key(&h.name) {
            let row = Row {
                id: next,
                header: (*h).clone(),
                owner: OWNER_ROLE.to_owned(),
                renewed: now,
                state: State::Active,
                latched: false,
            };
            next += 1;
            writes.bundles.push((None, row));
        }
    }
    writes.facts = legacy(stored);
    let ended = ending.map_or_else(Vec::new, |s| stored.ended(now, s));
    writes.facts.extend(ended.iter().map(Row::expiry));
    for row in stored.bundles.values() {
        let opened = stored
            .deployed
            .registered
            .get(&row.id)
            .is_none_or(|m| m.origin == Origin::Open);
        if opened
            && row.state == State::Active
            && !headers.iter().any(|h| h.name == row.header.name)
        {
            let mut next = row.clone();
            next.state = State::Superseded(now);
            writes.bundles.push((Some(row.clone()), next));
        }
    }
    let changed: Vec<Row> = writes.bundles.iter().map(|(_, r)| r.clone()).collect();
    let facts = writes.facts.clone();
    writes.commit(catalog, pager, txns)?;
    for row in changed {
        stored.bundles.insert(row.header.name.clone(), row);
    }
    for row in ended {
        let held = stored.bundles.get_mut(&row.header.name);
        held.expect("a bundle of the rows").latched = true;
    }
    stored.deployed.record(&facts);
    Ok(())
}

/// Returns the facts that give the schema owner every family `stored` holds a bundle of, and
/// mark the file as recording family owners, when it does not yet.
fn legacy(stored: &Stored) -> Vec<Fact> {
    if stored.deployed.marked {
        return Vec::new();
    }
    let families: BTreeSet<&String> = stored.bundles.values().map(|r| &r.header.family).collect();
    std::iter::once(Fact::Deployed)
        .chain(
            families
                .into_iter()
                .map(|f| Fact::Family(f.clone(), OWNER_ID)),
        )
        .collect()
}

/// Refuse the registration of `header` with `calls`: a retired bundle's name with `Retired`,
/// and a name recorded with other content.
pub(super) fn admitted(stored: &Stored, header: &Header, calls: &[CallRow]) -> Result<(), Error> {
    let family = &header.family;
    if !stored.deployed.families.contains_key(family) && reads_as_bundle_name(family) {
        return Err(Error::invalid(format!(
            "family `{family}` of bundle {} reads as a bundle name",
            header.name
        )));
    }
    let Some(row) = stored.bundles.get(&header.name) else {
        return Ok(());
    };
    if let State::Retired(_) = row.state {
        return Err(Error::rejected(RejectReason::Retired {
            bundle: header.name.clone(),
        }));
    }
    let before = stored.calls_of(row.id);
    let same_calls = before.is_empty() || before.iter().copied().eq(calls.iter());
    if row.header != *header || !same_calls {
        return Err(Error::invalid(format!(
            "bundle {} is registered with different content; a new release is a bundle of a new name",
            header.name
        )));
    }
    Ok(())
}

/// Returns the refusal of registering `header` at `now`, under the file settings `s`, because its
/// pin is too old by `why`: `BundleExpired` for a bundle whose lease ran out, or one lapsed whose
/// pin holds an object dropped since, else `BundleStale` naming the constructor enabled since or
/// the object dropped since.
pub(super) fn stale(
    stored: &Stored,
    header: &Header,
    now: i64,
    s: &Settings,
    why: catalog::Stale,
) -> Error {
    let bundle = header.name.clone();
    let ran_out = stored
        .bundles
        .get(&bundle)
        .is_some_and(|r| r.state == State::Active && r.expired(now, s));
    let dropped = matches!(why, catalog::Stale::Dropped(_));
    if ran_out || (dropped && lapsed(stored, header, now, s)) {
        return Error::rejected(RejectReason::BundleExpired {
            bundle,
            query: String::new(),
        });
    }
    let (catalog::Stale::Enabled(ctor) | catalog::Stale::Dropped(ctor)) = why;
    Error::rejected(RejectReason::BundleStale { bundle, ctor })
}

/// Returns whether registering the bundle of `header` at `now`, under the file settings `s`, makes
/// it live: no earlier registration succeeded, or it lapsed since.
pub(super) fn going_live(stored: &Stored, header: &Header, now: i64, s: &Settings) -> bool {
    lapsed(stored, header, now, s)
        || stored
            .bundles
            .get(&header.name)
            .is_none_or(|r| !stored.deployed.registered.contains_key(&r.id))
}

/// Returns whether the bundle of `header` is registered again after it was superseded, or after
/// its lease ran out at `now` under the file settings `s`.
pub(super) fn lapsed(stored: &Stored, header: &Header, now: i64, s: &Settings) -> bool {
    stored
        .bundles
        .get(&header.name)
        .is_some_and(|r| match r.state {
            State::Superseded(_) => true,
            State::Active => r.expired(now, s),
            State::Retired(_) => false,
        })
}

/// Returns the rows as they stand once each bundle of `regs`, given to an open, is live as
/// [`claim`] makes it for the schema owner, at `now` under the file settings `s`, and the writes
/// that make it so.
pub(super) fn register(
    mut stored: Stored,
    regs: &[Passed<'_>],
    now: i64,
    s: &Settings,
) -> (Stored, Writes) {
    let owner = Registrant {
        id: OWNER_ID,
        name: OWNER_ROLE,
    };
    let mut claims = Vec::with_capacity(regs.len());
    for p in regs {
        assert!(
            stored.bundles.contains_key(&p.header.name),
            "bundle {} is recorded before it registers",
            p.header.name
        );
        let c = claim(&stored, p, owner, Origin::Open, now, s);
        c.record(&mut stored);
        claims.push(c);
    }
    let mut writes = Writes::default();
    for c in claims {
        if c.changed() {
            writes.bundles.push((c.old, c.row.clone()));
        }
        let bundle = c.row.id;
        writes.calls.extend(
            c.calls
                .into_iter()
                .map(|(id, call)| Registered { id, bundle, call }),
        );
        writes.facts.extend(c.facts);
    }
    (stored, writes)
}

/// The role a bundle registers as: its id and name.
#[derive(Clone, Copy, Debug)]
pub(super) struct Registrant<'a> {
    pub(super) id: i64,
    pub(super) name: &'a str,
}

/// The writes of making a bundle live: its row, the row it had, the id of the role it runs as
/// and whether an earlier successful registration fixed it, its new calls with their row ids,
/// and the deployment facts.
pub(super) struct Claim {
    pub(super) old: Option<Row>,
    pub(super) row: Row,
    pub(super) owner: i64,
    pub(super) owned: bool,
    pub(super) calls: Vec<(i64, CallRow)>,
    pub(super) facts: Vec<Fact>,
}

/// Returns the writes registering `p` over `stored` as `by`, through `origin`, at `now` under
/// the file settings `s`.
///
/// Postconditions:
/// - A bundle with no successful registration becomes `by`'s; one registered before keeps its
///   owner.
/// - A bundle that is not live gets a new lease, and one whose renewal is due is renewed.
/// - The renewal of a latched bundle differs from the one its latch names.
/// - A bundle with no stored calls stores those of `p`.
/// - The first successful registration of a family gives `by` the family.
pub(super) fn claim(
    stored: &Stored,
    p: &Passed<'_>,
    by: Registrant<'_>,
    origin: Origin,
    now: i64,
    s: &Settings,
) -> Claim {
    let old = stored.bundles.get(&p.header.name).cloned();
    let marked = old
        .as_ref()
        .and_then(|r| stored.deployed.registered.get(&r.id));
    let mut row = old.clone().unwrap_or_else(|| Row {
        id: stored.next_bundle(),
        header: p.header.clone(),
        owner: by.name.to_owned(),
        renewed: now,
        state: State::Active,
        latched: false,
    });
    if marked.is_none() {
        row.owner = by.name.to_owned();
    }
    if !row.live(now, s) || row.renewal_due(now, s) {
        row.renewed = if row.latched {
            now.max(row.renewed + 1)
        } else {
            now
        };
        row.state = State::Active;
        row.latched = false;
    }
    let calls = if stored.calls_of(row.id).is_empty() {
        let next = stored.next_call();
        (next..).zip(p.calls.iter().cloned()).collect()
    } else {
        Vec::new()
    };
    let mut facts = Vec::new();
    if marked.is_none() {
        let mark = Mark {
            role: by.id,
            origin,
            text: p.text.to_owned(),
        };
        facts.push(Fact::Registered(row.id, mark));
    }
    if !stored.deployed.families.contains_key(&p.header.family) {
        facts.push(Fact::Family(p.header.family.clone(), by.id));
    }
    Claim {
        old,
        row,
        owner: marked.map_or(by.id, |m| m.role),
        owned: marked.is_some(),
        calls,
        facts,
    }
}

impl Claim {
    fn changed(&self) -> bool {
        self.old.as_ref() != Some(&self.row)
    }

    /// Pass each row the claim deletes, with `false`, and inserts, with `true`, to `write` with
    /// its relation, over the engine's `schema`.
    pub(super) fn rows(&self, schema: &Schema, write: &mut impl FnMut(RelId, bool, Val)) {
        let t = Tables::of(schema);
        if self.changed() {
            if let Some(old) = &self.old {
                write(t.bundles, false, t.bundle_value(old));
            }
            write(t.bundles, true, t.bundle_value(&self.row));
        }
        for (id, c) in &self.calls {
            write(t.registered, true, t.call_value(*id, self.row.id, c));
        }
    }

    /// Hold the claim's rows in `stored`, once they commit.
    pub(super) fn record(&self, stored: &mut Stored) {
        stored
            .bundles
            .insert(self.row.header.name.clone(), self.row.clone());
        if !self.calls.is_empty() {
            stored.calls.insert(self.row.id, self.calls.clone());
        }
        stored.deployed.record(&self.facts);
    }
}

pub(super) fn bundle_name(b: &BundleName) -> String {
    format!("{}-{}", b.family, b.version)
}

impl<R: Runtime> Engine<R> {
    /// Refuse a bind or call of bundle `name`, the call's query `query`, when the bundle is
    /// retired, superseded or expired. Returns whether a renewal of its lease is due. A name
    /// that is no bundle's is not refused.
    pub(super) fn admit(&self, name: &str, query: &str) -> Result<bool, Error> {
        let now = self.clock();
        let s = *self.settings.lock(&self.rt);
        let deployed = self.deployed.read(&self.rt);
        let Some(row) = deployed.bundles.get(name) else {
            return Ok(false);
        };
        match row.refusal(now, &s, query) {
            Some(reason) => Err(Error::rejected(reason)),
            None => Ok(row.renewal_due(now, &s)),
        }
    }

    pub(super) fn bundle_rows(&self, row: &Row) -> DynRows {
        let t = Tables::of(self.schema());
        let elem = Ty::Data {
            def: self.schema().relation(t.bundles).elem_def,
            args: Vec::new(),
            ctors: None,
        };
        rows(self.schema(), elem, vec![t.bundle_value(row)])
    }
}

/// A [`Stored`] shared by reads, and the lock of its writers.
pub(super) struct StoredLock {
    stored: Lock<Arc<Stored>>,
    /// Held across every write of a call or a replan that replaces or deletes a row of
    /// `catalog::bundles`, `settings`, `plans`, `grants`, `roles`, `credentials` or
    /// `peer_mappings`, so that the row a writer reads from `stored` is the one its write
    /// replaces, and none waits for another transaction's write of the row. A holder takes its
    /// memory grant first, and asks the query memory budget for none until it lets go.
    writer: Lock<()>,
}

/// A holder of the writer lock of an engine's [`StoredLock`], the one way to change what it
/// stores.
pub(super) struct BundleWriter<'a, R: Runtime> {
    engine: &'a Engine<R>,
    _held: LockGuard<'a, ()>,
    _rows: Option<write::OwnRowsHold<'a, R>>,
}

impl StoredLock {
    pub(super) fn new(stored: Stored) -> StoredLock {
        StoredLock {
            stored: Lock::new(Arc::new(stored)),
            writer: Lock::ranked(crate::ranks::BUNDLE_WRITER, ()),
        }
    }

    /// Returns what the latest commit holds.
    pub(super) fn read<R: Runtime>(&self, rt: &R) -> Arc<Stored> {
        self.stored.lock(rt).clone()
    }

    /// Returns the writer lock once no other has it, a thread of the engine's waiting past every
    /// stop.
    ///
    /// Fail as [`write::Database::pause`] does, but with `Closed` once the engine closes.
    pub(super) fn write<R: Runtime>(
        &self,
        rt: &R,
        db: &write::Database<R>,
        stop: &write::Stop,
    ) -> Result<LockGuard<'_, ()>, write::Error> {
        // A stop that joins an engine's thread needs the release to wake it.
        if adtb_sys::fatal::serves() {
            return Ok(self.writer.lock(rt));
        }
        crate::ranks::BUNDLE_WRITER.check();
        loop {
            if let Some(held) = self.writer.try_lock() {
                return Ok(held);
            }
            db.rebuild_stopped().map_err(|_| write::Error::Closed)?;
            db.pause_past_close(stop, "another call that writes deployment state")?;
        }
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns the writer of the deployed bundles once no other holds its lock, for a caller that
    /// writes under `_grant`.
    ///
    /// Fail with `Blocked` for a call that suspends, while another does or an offline rebuild
    /// holds writes, else with what `stop` stops the wait by.
    pub(super) fn bundle_writer(
        &self,
        stop: &write::Stop,
        _grant: &Arc<exec::Grant>,
    ) -> Result<BundleWriter<'_, R>, write::Error> {
        match stop.wait {
            OnWait::Park(_) => Ok(BundleWriter {
                engine: self,
                _held: self.deployed.write(&self.rt, &self.db, stop)?,
                _rows: None,
            }),
            OnWait::Suspend(rerun) => (self.try_bundle_writer()).ok_or(write::Error::Blocked {
                on: write::Awaited::BundleWriter,
                rerun,
            }),
        }
    }

    /// Returns the writer of the deployed bundles, its rows waiting for no rebuild, unless another
    /// holds its lock or an offline rebuild holds writes.
    pub(super) fn try_bundle_writer(&self) -> Option<BundleWriter<'_, R>> {
        Some(BundleWriter {
            engine: self,
            _rows: Some(self.db.hold_own_rows(write::OwnRows::Deployed)?),
            _held: self.deployed.writer.try_lock()?,
        })
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns [`Engine::bundle_writer`] for a call of the program's own, which writes under a
    /// grant outside the query memory budget.
    pub(super) fn own_writer(&self) -> Result<BundleWriter<'_, R>, Error> {
        let stop = write::Stop {
            waited: self.waited(),
            ..write::Stop::here()
        };
        let writer = self.bundle_writer(&stop, &self.db.engine_grant());
        writer.map_err(|e| self.write_error(super::TxnId::NONE, e))
    }

    /// Renew the lease of bundle `name` when a renewal is due and no other write of a bundle's
    /// row is under way.
    pub(super) fn renew(&self, name: &str) {
        let Some(writer) = self.try_bundle_writer() else {
            return;
        };
        let now = self.clock();
        let s = *self.settings.lock(&self.rt);
        let Some(row) = self.deployed.read(&self.rt).bundles.get(name).cloned() else {
            return;
        };
        if row.refusal(now, &s, "").is_some() || !row.renewal_due(now, &s) {
            return;
        }
        let mut next = row.clone();
        next.renewed = now;
        // A renewal that fails leaves the lease as it was, for a later call to renew.
        if writer
            .replace_bundle(self, &row, &next, &self.db.engine_grant())
            .is_ok()
        {
            writer.put(next);
        }
    }

    /// Supersede bundle `name` by `by`, a live bundle of its family, under the call's `grant`.
    /// Returns the row of `name`.
    fn supersede(
        &self,
        writer: &BundleWriter<'_, R>,
        name: &str,
        by: &str,
        grant: &Arc<exec::Grant>,
    ) -> Result<DynRows, Error> {
        let now = self.clock();
        let settings = *self.settings.lock(&self.rt);
        let (row, successor) = {
            let deployed = self.deployed.read(&self.rt);
            (
                known(&deployed.bundles, name)?.clone(),
                deployed.bundles.get(by).cloned(),
            )
        };
        let replaces = |other: &Row| {
            name != by && other.header.family == row.header.family && other.live(now, &settings)
        };
        if !successor.as_ref().is_some_and(replaces) {
            return Err(Error::invalid(format!(
                "bundle {name} is superseded only by another live bundle of family {}",
                row.header.family
            )));
        }
        if let State::Retired(_) = row.state {
            return Err(Error::invalid(format!("bundle {name} is retired")));
        }
        let mut next = row.clone();
        if row.state == State::Active {
            next.state = State::Superseded(now);
            writer.replace_bundle(self, &row, &next, grant)?;
        }
        let out = self.bundle_rows(&next);
        writer.put(next);
        Ok(out)
    }

    /// Refuse a bind of bundle `name` when it is retired, superseded or expired, and renew its
    /// lease when a renewal is due. A name that is no bundle's is not refused.
    pub(super) fn bind(&self, name: &str) -> Result<(), Error> {
        if self.admit(name, "")? {
            self.renew(name);
        }
        Ok(())
    }

    /// Run `c` when it is a command on deployment state, `retire bundle`, `supersede bundle` or
    /// `register bundle`, which no transaction holds, the rows it writes charged to the
    /// call's `grant`, a file it reads read within the file roots when `bounds` confine it, or refuse
    /// `apply migrations`, which runs in no call. Returns its rows, `None` for any other command.
    ///
    /// Fail as [`Engine::bundle_writer`] does, having taken no effect.
    pub(super) fn deployment_command(
        &self,
        c: &Command,
        p: &Prepared,
        grant: &Arc<exec::Grant>,
        bounds: &Bounds,
    ) -> Result<Option<DynRows>, Halt<Refusal>> {
        let writer = || self.bundle_writer(&HoldWait::of(bounds).stop(self.rt.now()), grant);
        let done = match c {
            Command::RetireBundle(b) => self.retire(&writer()?, &bundle_name(b), p, grant),
            Command::RegisterBundle(path) => {
                self.register_file(&writer()?, path, p, grant, bounds.confined)
            }
            Command::ApplyMigrations(_) => Err(Error::invalid(
                "`apply migrations` runs only in process, as a text of its own",
            )),
            Command::SupersedeBundle(b, by) => {
                self.supersede(&writer()?, &bundle_name(b), &bundle_name(by), grant)
            }
            _ => return Ok(None),
        };
        done.map(Some).map_err(|e| Halt::Refused(Refusal::own(e)))
    }

    /// Retire bundle `name` for the issuer of `p`, the row and its `Retire` audit row committing
    /// together under the call's `grant`. Returns its row.
    fn retire(
        &self,
        writer: &BundleWriter<'_, R>,
        name: &str,
        p: &Prepared,
        grant: &Arc<exec::Grant>,
    ) -> Result<DynRows, Error> {
        let now = self.clock();
        let row = known(&self.deployed.read(&self.rt).bundles, name)?.clone();
        let mut next = row.clone();
        if !matches!(row.state, State::Retired(_)) {
            next.state = State::Retired(now);
            let t = Tables::of(self.schema());
            let role = p.issuer.as_ref().map_or(OWNER_ROLE, |i| &i.role);
            writer.retire_row(
                self,
                t.bundles,
                t.bundle_value(&row),
                t.bundle_value(&next),
                CommitBy {
                    role,
                    caller: p.caller(),
                    origin: &p.audit,
                },
                name,
                grant,
            )?;
        }
        let out = self.bundle_rows(&next);
        writer.put(next);
        Ok(out)
    }
}

impl<'a, R: Runtime> BundleWriter<'a, R> {
    /// Returns the engine whose bundles this writes.
    pub(super) fn engine(&self) -> &'a Engine<R> {
        self.engine
    }

    /// Apply `f` to the stored rows, once the write it mirrors has committed.
    pub(super) fn change(&self, f: impl FnOnce(&mut Stored)) {
        let e = self.engine;
        f(Arc::make_mut(&mut e.deployed.stored.lock(&e.rt)));
    }

    /// Latch each active bundle expired under the current settings, in a transaction of its own,
    /// before a lease setting changes.
    pub(super) fn latch_expired(&self) -> Result<(), write::Error> {
        let e = self.engine;
        let now = e.clock();
        let s = *e.settings.lock(&e.rt);
        let due: Vec<Row> = e.deployed.read(&e.rt).ended(now, &s);
        if due.is_empty() {
            return Ok(());
        }
        let facts: Vec<Fact> = due.iter().map(Row::expiry).collect();
        let tx = e.db.begin()?;
        let w = tx
            .catalog_writer()
            .expect("a write transaction of the write path has an id");
        if let Err(err) = e.deployment.insert(&e.pager, e.db.txns(), w, &facts) {
            return Err(e.db.abandoned(tx, err.into()));
        }
        e.db.commit(tx, write::Recorded::NoStatement)?;
        self.change(|s| s.deployed.record(&facts));
        for mut row in due {
            row.latched = true;
            self.put(row);
        }
        Ok(())
    }

    /// Hold `row`, once it commits, as its bundle's row.
    fn put(&self, row: Row) {
        self.change(|s| {
            s.bundles.insert(row.header.name.clone(), row);
        });
    }

    /// Replace the row `old` of `catalog::bundles` by `new`, in a transaction of its own under
    /// `grant`.
    fn replace_bundle(
        &self,
        e: &Entered<'_, R>,
        old: &Row,
        new: &Row,
        grant: &Arc<exec::Grant>,
    ) -> Result<(), Error> {
        let old = super::command::Old::Rows([Tables::of(e.schema()).bundle_value(old)].into());
        let t = Tables::of(e.schema());
        e.swap_rows(
            e.schema(),
            t.bundles,
            old,
            [t.bundle_value(new)].into(),
            grant,
        )
        .map_err(|err| e.write_error(super::TxnId::NONE, err))
    }
}

/// Returns the row of bundle `name`, or `UnknownBundle`.
fn known<'d>(deployed: &'d BTreeMap<String, Row>, name: &str) -> Result<&'d Row, Error> {
    deployed.get(name).ok_or_else(|| {
        Error::rejected(RejectReason::UnknownBundle {
            bundle: name.to_owned(),
        })
    })
}

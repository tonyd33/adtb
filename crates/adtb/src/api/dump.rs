//! The command `dump`, and the restore of a dump into a new database file.

use adtb_lang::capability::RootKind;
use adtb_sys::worker::{HeldWait, OwnThread};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::{
    BESIDE, CatRelId, EngineRel, Stored, engine_ctor as k, engine_field, engine_rel, held_id,
};
use adtb_lang::kernel::{Build, Terms};
use adtb_lang::schema::{Committed, Generator, Schema};
use adtb_lang::textual::{Form, Header, print, read_document};
use adtb_lang::types::{RelId, Ty};

use crate::batch::IpcError;
use crate::catalog::{
    self, Codec, Ctor, Decode, Deployed, Dormant, Fact, Field, Fields, GrantKind, GrantOf, KeptRow,
    LedgerRead, Mark, OWNER_ROLE, Origin, Reading, Relation, RoleGrant, RoleRow, Rot, SettingRow,
    ctor_fields, engine_relation, field, relation, relation_name,
};
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Items, Local, Text, Txn};
use adtb_store::storage::{self, BackupError, DumpManifest, Envelope, Passphrase, Quarantine};

use super::arrows;
use super::backup::{CATALOG_VERSION, Destination, RestorePoint, refused};
use super::bundle::{self, EDITION, Registered};
use super::cause::Failure;
use super::compact::settled;
use super::entered::Enters;
use super::error::{FatalReason, RejectReason};
use super::server::DecoyRow;
use super::settings::Settings;
use super::statements::Refusal;
use super::{
    CallOptions, CreateOptions, Database, Engine, Entered, Error, Log, OWNER_ID, OpenError,
    OpenOptions, Position, Registration, Replay, micros, registered,
};

#[cfg(test)]
#[path = "tests/dump/codec.rs"]
mod tests;

/// The catalog version whose positions name no history, the oldest a restore reads.
pub(super) const NO_HISTORY: u64 = 8;

const LOG: &str = "log";
const IDS: &str = "ids";
const GENERATORS: &str = "generators";
const SECURITY: &str = "security";
const SETTINGS: &str = "settings";
const REQUESTS: &str = "requests";
const AUDIT: &str = "audit";
const BUNDLES: &str = "bundles/";
/// The extension of a data entry in the Arrow form, which a restore reads.
const ARROWS: &str = "arrows";
/// The extension of a data entry in the text form, which a restore reads only in place of an Arrow
/// form of catalog version 8, whose positions name no history and whose keys are in name order.
const TEXT: &str = "txt";
/// The entry naming every bundle of a dump, with the owners of their families and their leases
/// latched as expired. A bundle's name holds a `-`, so no bundle's entry takes this name.
const INDEX: &str = "bundles/index";

/// The catalog relations holding the key of every catalog object but a constructor.
const KEYED: [EngineRel; 9] = [
    engine_rel::TYPES,
    engine_rel::FIELDS,
    engine_rel::RELATIONS,
    engine_rel::NAMED_SETS,
    engine_rel::INDEXES,
    engine_rel::CONSTRAINTS,
    engine_rel::FUNCTIONS,
    engine_rel::DEFAULTS,
    engine_rel::COMPUTED,
];
/// The catalog relations of the `security` entry, whose `grants` are its `Deployment` rows.
const SECURED: [EngineRel; 5] = [
    engine_rel::ROLES,
    engine_rel::CREDENTIALS,
    engine_rel::GRANTS,
    engine_rel::PEER_MAPPINGS,
    engine_rel::DECOY,
];
/// The catalog relations of a `security` entry a build before `catalog::decoy` wrote.
const UNDECOYED: [EngineRel; 4] = [
    engine_rel::ROLES,
    engine_rel::CREDENTIALS,
    engine_rel::GRANTS,
    engine_rel::PEER_MAPPINGS,
];
/// The catalog relations whose keys the engine draws from a counter of its own.
const DRAWN: [EngineRel; 1] = [engine_rel::AUDIT];
/// The relations of [`DRAWN`] a dump holds the counter of only with its `security` entry.
const SECURED_DRAWN: [EngineRel; 2] = [engine_rel::ROLES, engine_rel::GRANTS];
/// The catalog relations a restore of a dump writes anew and a compaction copies whole.
const KEPT: [EngineRel; 2] = [engine_rel::PLANS, engine_rel::MIGRATIONS];
/// The catalog relations of a bundle's entry, each holding the rows of that bundle alone.
const BUNDLED: [EngineRel; 4] = [
    engine_rel::BUNDLES,
    engine_rel::REGISTERED,
    engine_rel::FEEDS,
    engine_rel::FEED_MEMBERS,
];

fn damaged(part: &str) -> Error {
    Error::rejected(RejectReason::DumpDamaged {
        part: part.to_owned(),
    })
}

fn dump_refused(e: BackupError) -> Error {
    match e {
        BackupError::Damaged { part } => damaged(&part),
        other => refused(other),
    }
}

fn header(e: &Envelope) -> Header {
    Header {
        edition: e.edition.clone(),
        version: e.schema_version,
        hash: e.schema_hash.clone(),
    }
}

fn header_line(e: &Envelope) -> String {
    format!(
        "text {} pins {} ({})\n",
        e.edition, e.schema_version, e.schema_hash
    )
}

/// Returns the relations a dump holds the rows of: every stored relation of a user module.
pub(super) fn dumped(schema: &Schema) -> impl Iterator<Item = RelId> + '_ {
    (0..schema.relations.len())
        .map(|i| RelId(u32::try_from(i).expect("a schema has fewer than 2^32 relations")))
        .filter(|&r| {
            let rel = schema.relation(r);
            !rel.volatile && !schema.module(rel.module).engine
        })
}

/// Returns the relations a role must hold `read` on to dump besides those `print schema` reads.
pub(super) fn read_by_dump(schema: &Schema) -> Vec<RelId> {
    let catalog = [&[engine_rel::SETTINGS, engine_rel::AUDIT][..], &BUNDLED].concat();
    dumped(schema)
        .chain(catalog_relations(schema, &catalog))
        .collect()
}

fn catalog_relations(schema: &Schema, ids: &[EngineRel]) -> Vec<RelId> {
    ids.iter().map(|&id| engine_relation(schema, id)).collect()
}

/// Returns the relations whose next key a `generators` entry holds, in ascending order, those of
/// [`SECURED_DRAWN`] only when `secured`.
pub(super) fn generated(schema: &Schema, secured: bool) -> Vec<RelId> {
    let mut out: Vec<RelId> = dumped(schema).filter(|&r| sequenced(schema, r)).collect();
    out.extend(catalog_relations(schema, &DRAWN));
    if secured {
        out.extend(catalog_relations(schema, &SECURED_DRAWN));
    }
    out.sort();
    out
}

/// Returns the rows of `r` as a document: `head`, a `data` line naming `r` with its module, then
/// one row per line in ascending order.
fn document(schema: &Schema, r: RelId, rows: &BTreeSet<Val>, head: &str) -> String {
    let rel = schema.relation(r);
    let form = Form::of(schema, &rel.elem);
    let module = &schema.module(rel.module).name;
    let mut out = format!("{head}data {module}::{}\n", rel.name);
    for row in rows {
        let line = print(row, &form)
            .unwrap_or_else(|e| panic!("every stored value has a textual form: {e:?}"));
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Returns an entry holding `rows`, a document for each relation.
pub(super) fn sections_text(e: &Envelope, schema: &Schema, rows: &Rows) -> String {
    let mut out = header_line(e);
    for (&r, rows) in rows {
        out.push_str(&document(schema, r, rows, ""));
    }
    out
}

/// The rows of each of several relations.
pub(super) type Rows = BTreeMap<RelId, BTreeSet<Val>>;

fn rows_of<E>(
    schema: &Schema,
    ids: &[EngineRel],
    mut rows: impl FnMut(RelId) -> Result<Vec<Val>, E>,
) -> Result<Rows, E> {
    catalog_relations(schema, ids)
        .into_iter()
        .map(|r| Ok((r, rows(r)?.into_iter().collect())))
        .collect()
}

/// Returns the rows an entry of [`sections_text`] holds, once it holds a document for exactly
/// the relations `ids`.
pub(super) fn read_sections(
    schema: &Schema,
    text: &str,
    e: &Envelope,
    ids: &[EngineRel],
) -> Option<Rows> {
    sections(schema, text.strip_prefix(&header_line(e))?, ids)
}

/// Returns the rows of `rest`, once it holds a document for exactly the relations `ids`.
pub(super) fn sections(schema: &Schema, rest: &str, ids: &[EngineRel]) -> Option<Rows> {
    let mut sections: Vec<String> = Vec::new();
    for line in rest.split_inclusive('\n') {
        if line.starts_with("data ") {
            sections.push(String::new());
        }
        sections.last_mut()?.push_str(line);
    }
    let mut out = Rows::new();
    for section in &sections {
        let doc = read_document::<Val>(schema, section).ok()?;
        out.insert(doc.relation, doc.rows).is_none().then_some(())?;
    }
    let wanted: BTreeSet<RelId> = catalog_relations(schema, ids).into_iter().collect();
    out.keys().copied().eq(wanted).then_some(out)
}

fn log_text(e: &Envelope, log: &[adtb_lang::evolve::Logged]) -> String {
    let mut out = header_line(e);
    for l in log {
        out.push_str(&format!(
            "migration {} {}\n{}\n",
            l.number(),
            l.text().len(),
            l.text()
        ));
    }
    out
}

/// Returns the texts of the migrations of a `log` entry, in version order from version 1.
fn read_log(text: &str, e: &Envelope) -> Option<Vec<String>> {
    let mut rest = text.strip_prefix(&header_line(e))?;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n')?;
        let (version, len) = line.strip_prefix("migration ")?.split_once(' ')?;
        let (version, len): (u64, usize) = (version.parse().ok()?, len.parse().ok()?);
        if version != out.len() as u64 + 1 {
            return None;
        }
        let body = after.get(..len)?;
        rest = after.get(len..)?.strip_prefix('\n')?;
        out.push(body.to_owned());
    }
    (out.len() as u64 == e.schema_version).then_some(out)
}

/// Returns the next value of each key generator of a `generators` entry, by catalog relation id.
fn read_generators(text: &str, e: &Envelope) -> Option<Vec<(CatRelId, i64)>> {
    let rest = text.strip_prefix(&header_line(e))?;
    rest.lines()
        .map(|l| {
            let (rel, next) = l.strip_prefix("generator ")?.split_once(' ')?;
            Some((Stored::new(rel.parse().ok()?).id(), next.parse().ok()?))
        })
        .collect()
}

/// An entry of a dump as text.
struct TextEntry {
    name: String,
    text: String,
}

/// Returns the entry of each bundle of `rows`, rows of [`BUNDLED`], holding its registration mark
/// of `d` and its rows, then the [`INDEX`] entry, which names as expired each lease latched or
/// `ran_out`.
fn bundle_entries(
    e: &Envelope,
    schema: &Schema,
    rows: &Rows,
    d: &Deployed,
    ran_out: impl Fn(&bundle::Row) -> bool,
) -> Result<Vec<TextEntry>, Rot> {
    let b = Bundled::new(schema);
    let (mut index, mut out) = (header_line(e), Vec::new());
    for (bundle, row) in decoded(schema, &b.bundles, rows)? {
        let (n, name) = (&bundle.id, &bundle.header.name);
        let mine = b.owned(schema, rows, *n, row)?;
        let mut text = header_line(e);
        if let Some(m) = d.registered.get(n) {
            let origin = match m.origin {
                Origin::Open => "open",
                Origin::Command => "command",
            };
            text.push_str(&format!(
                "mark {} {origin} {}\n{}\n",
                m.role,
                m.text.len(),
                m.text
            ));
        }
        for (&r, rows) in &mine {
            text.push_str(&document(schema, r, rows, ""));
        }
        index.push_str(&format!("bundle {name}\n"));
        let ran_out = ran_out(&bundle).then_some(&bundle.renewed);
        if let Some(renewed) = d.expired.get(n).or(ran_out) {
            index.push_str(&format!("expired {n} {renewed}\n"));
        }
        out.push(TextEntry {
            name: format!("{BUNDLES}{name}"),
            text,
        });
    }
    for (family, role) in &d.families {
        index.push_str(&format!("family {role} {family}\n"));
    }
    out.push(TextEntry {
        name: INDEX.to_owned(),
        text: index,
    });
    Ok(out)
}

/// Returns each row of `codec`'s relation in `rows` with its typed row.
fn decoded<'r, T: Decode>(
    schema: &Schema,
    codec: &Codec<T>,
    rows: &'r Rows,
) -> Result<Vec<(T, &'r Val)>, Rot> {
    rows.get(&codec.relation())
        .into_iter()
        .flatten()
        .map(|v| Ok((codec.decode_val(schema, v)?, v)))
        .collect()
}

/// The codecs of the relations of [`BUNDLED`].
struct Bundled {
    bundles: Codec<bundle::Row>,
    registered: Codec<Registered>,
    feeds: Codec<FeedRow>,
    members: Codec<FeedMemberRow>,
}

impl Bundled {
    fn new(schema: &Schema) -> Bundled {
        Bundled {
            bundles: Codec::new(schema),
            registered: Codec::new(schema),
            feeds: Codec::new(schema),
            members: Codec::new(schema),
        }
    }

    /// Returns the rows of `rows` that bundle `id`, whose row is `row`, holds, by relation.
    fn owned(&self, schema: &Schema, rows: &Rows, id: i64, row: &Val) -> Result<Rows, Rot> {
        let fed = decoded(schema, &self.feeds, rows)?;
        let fed: Vec<_> = fed.into_iter().filter(|(f, _)| f.bundle == id).collect();
        let feeds: BTreeSet<i64> = fed.iter().map(|(f, _)| f.id).collect();
        let calls = decoded(schema, &self.registered, rows)?;
        let members = decoded(schema, &self.members, rows)?;
        let calls = calls.into_iter().filter(|(c, _)| c.bundle() == id);
        let members = members.into_iter().filter(|(m, _)| feeds.contains(&m.feed));
        Ok(Rows::from([
            (self.bundles.relation(), BTreeSet::from([row.clone()])),
            (
                self.registered.relation(),
                calls.map(|(_, v)| v.clone()).collect(),
            ),
            (
                self.members.relation(),
                members.map(|(_, v)| v.clone()).collect(),
            ),
            (
                self.feeds.relation(),
                fed.into_iter().map(|(_, v)| v.clone()).collect(),
            ),
        ]))
    }
}

/// A row of `catalog::feeds`, the fields a dump reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FeedRow {
    id: i64,
    bundle: i64,
}

const FEED: Fields = ctor_fields(
    k::FEED,
    &["id", "bundle", "name", "ordinal", "relation", "set"],
);
const FEED_ID: Field = field(FEED, "id");
const FEED_BUNDLE: Field = field(FEED, "bundle");

impl Relation for relation::Feeds {
    type Row = FeedRow;
}

impl Decode for FeedRow {
    type Relation = relation::Feeds;
    const CTORS: &'static [Ctor<FeedRow>] = &[Ctor::new(FEED, |r| {
        Ok(FeedRow {
            id: r.int(FEED_ID)?,
            bundle: r.int(FEED_BUNDLE)?,
        })
    })];
}

/// A row of `catalog::feed_members`, the field a dump reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FeedMemberRow {
    feed: i64,
}

const MEMBER: Fields = ctor_fields(k::FEED_MEMBER, &["feed", "relation", "ctor"]);
const MEMBER_FEED: Field = field(MEMBER, "feed");

impl Relation for relation::FeedMembers {
    type Row = FeedMemberRow;
}

impl Decode for FeedMemberRow {
    type Relation = relation::FeedMembers;
    const CTORS: &'static [Ctor<FeedMemberRow>] = &[Ctor::new(MEMBER, |r| {
        Ok(FeedMemberRow {
            feed: r.int(MEMBER_FEED)?,
        })
    })];
}

/// Returns the rows of every bundle the [`INDEX`] entry names, by relation of `schema`, the
/// schema of a file holding no migration, and the deployment facts of the dump; `live` tells
/// whether a bundle of no latched lease is.
///
/// Fail with `DumpDamaged` naming the first entry under `bundles/` that does not decode, that the
/// index names and `entries` lacks, that the index does not name, or whose mark names a role
/// outside `roles`, then naming the index when it names a bundle twice, an owner outside `roles`,
/// or a family or latched bundle of no bundle it names.
fn read_bundles<'t>(
    schema: &Schema,
    e: &Envelope,
    roles: &BTreeSet<i64>,
    entry: impl Fn(&str) -> Result<&'t str, Error>,
    entries: impl Iterator<Item = &'t String>,
    live: impl Fn(&bundle::Row) -> bool,
) -> Result<ReadBundles, Error> {
    let (mut rows, mut facts, mut named, mut index) =
        (Rows::new(), Vec::new(), BTreeSet::new(), Vec::new());
    let mut pins = BTreeMap::new();
    let text = entry(INDEX)?.strip_prefix(&header_line(e));
    for line in text.ok_or_else(|| damaged(INDEX))?.lines() {
        let number = |n: &str| n.parse::<i64>().ok();
        let fact = match line
            .split_once(' ')
            .map(|(k, rest)| (k, rest.split_once(' ')))
        {
            Some(("bundle", _)) => {
                if named.insert(format!("{BUNDLES}{}", &line["bundle ".len()..])) {
                    continue;
                }
                None
            }
            Some(("family", Some((role, family)))) => {
                number(role).map(|r| Fact::Family(family.to_owned(), r))
            }
            Some(("expired", Some((b, at)))) => number(b)
                .zip(number(at))
                .map(|(b, at)| Fact::Expired(b, at)),
            _ => None,
        };
        index.push(fact.ok_or_else(|| damaged(INDEX))?);
    }
    if let Some(stray) = entries
        .filter(|n| n.starts_with(BUNDLES))
        .find(|n| *n != INDEX && !named.contains(*n))
    {
        return Err(damaged(stray));
    }
    let (mut ids, mut families) = (BTreeSet::new(), BTreeSet::new());
    for name in &named {
        let text = entry(name)?.strip_prefix(&header_line(e));
        let ReadBundle {
            row,
            mark,
            rows: mine,
        } = text
            .and_then(|t| read_bundle(schema, t, &name[BUNDLES.len()..]))
            .filter(|r| r.mark.as_ref().is_none_or(|m| roles.contains(&m.role)))
            .ok_or_else(|| damaged(name))?;
        ids.insert(row.id);
        let latched = index.contains(&Fact::Expired(row.id, row.renewed));
        if mark.is_some() && live(&row) && !latched {
            pins.insert(row.header.name, row.header.pins);
        }
        families.insert(row.header.family);
        facts.extend(mark.map(|m| Fact::Registered(row.id, m)));
        for (r, held) in mine {
            rows.entry(r).or_default().extend(held);
        }
    }
    let known = |f: &Fact| match f {
        Fact::Family(family, role) => families.contains(family) && roles.contains(role),
        Fact::Expired(bundle, _) => ids.contains(bundle),
        _ => false,
    };
    if !index.iter().all(known) {
        return Err(damaged(INDEX));
    }
    facts.extend(index);
    Ok(ReadBundles { rows, facts, pins })
}

/// The bundles of a dump: their rows, by relation, their deployment facts and, by name, the version
/// each live one pins.
struct ReadBundles {
    rows: Rows,
    facts: Vec<Fact>,
    pins: BTreeMap<String, u64>,
}

/// A bundle an entry holds.
struct ReadBundle {
    row: bundle::Row,
    mark: Option<Mark>,
    rows: Rows,
}

/// Returns bundle `name` from `text`, its entry
/// after the header line, once its `catalog::bundles` holds `name`'s row alone, its other rows
/// are that bundle's and its mark's text is a bundle file of that row's header.
fn read_bundle(schema: &Schema, text: &str, name: &str) -> Option<ReadBundle> {
    let (mut rest, mut mark) = (text, None);
    if let Some(after) = rest.strip_prefix("mark ") {
        let (line, after) = after.split_once('\n')?;
        let mut words = line.splitn(3, ' ');
        let role = words.next()?.parse().ok()?;
        let origin = match words.next()? {
            "open" => Origin::Open,
            "command" => Origin::Command,
            _ => return None,
        };
        let len = words.next()?.parse().ok()?;
        let text = after.get(..len)?.to_owned();
        rest = after.get(len..)?.strip_prefix('\n')?;
        mark = Some(Mark { role, origin, text });
    }
    let rows = sections(schema, rest, &BUNDLED)?;
    let b = Bundled::new(schema);
    let [(bundle, row)] = &decoded(schema, &b.bundles, &rows).ok()?[..] else {
        return None;
    };
    let owned = b.owned(schema, &rows, bundle.id, row).ok()?;
    let marked = mark.as_ref().is_none_or(|m| {
        Registration::bundle(m.text.as_str()).is_ok_and(|r| r.header() == Some(&bundle.header))
    });
    (bundle.header.name == name && owned == rows && marked).then_some(ReadBundle {
        row: bundle.clone(),
        mark,
        rows,
    })
}

fn sequenced(schema: &Schema, r: RelId) -> bool {
    let rel = schema.relation(r);
    rel.generate == Some(Generator::Sequence) && rel.key.len() == 1
}

/// Returns the name of the entry holding the rows of constructor `ctor` of `r` in the form whose
/// extension is `form`.
fn data_name(schema: &Schema, r: RelId, ctor: u32, form: &str) -> String {
    let rel = schema.relation(r);
    let ctor = &schema.ty(rel.elem_def).ctors()[ctor as usize].name;
    let module = &schema.module(rel.module).name;
    format!("data/{module}::{}.{ctor}.{form}", rel.name)
}

/// Restore the dump at `source`, encrypted under `phrase` when given, as the new database file
/// `path` of runtime `rt`, which opens with `options`. Returns the dump's manifest and each
/// dormant grant of the restored file.
pub(super) fn restore_dump<R: Runtime>(
    rt: &R,
    source: &str,
    phrase: Option<&Passphrase>,
    path: &str,
    to: RestorePoint,
    options: &OpenOptions,
) -> Result<(DumpManifest, Vec<Dormant>), Error> {
    let mut dump = storage::DumpReader::open(rt, source, phrase).map_err(dump_refused)?;
    let manifest = dump.manifest().clone();
    let e = &manifest.envelope;
    if e.edition != EDITION || !(NO_HISTORY..=CATALOG_VERSION).contains(&e.catalog_version) {
        return Err(Error::invalid(format!(
            "this engine does not read a dump of edition {} and catalog version {}: it reads \
             catalog versions {NO_HISTORY} to {CATALOG_VERSION}, and refuses a dump of another development build \
             by its catalog version",
            e.edition, e.catalog_version
        )));
    }
    let snapshot = Position::from(manifest.snapshot);
    if to != RestorePoint::Latest && to != RestorePoint::Position(snapshot) {
        return Err(Error::rejected(RejectReason::RestorePointUnavailable {
            oldest: snapshot,
            newest: snapshot,
        }));
    }
    let mut whole = BTreeMap::new();
    for part in &manifest.parts {
        if !part.name.starts_with(DATA) {
            let bytes = dump.whole(&part.name).map_err(dump_refused)?;
            whole.insert(part.name.clone(), bytes);
        }
    }
    let input = Input {
        manifest: &manifest,
        whole: &whole,
        names: manifest.parts.iter().map(|p| p.name.clone()).collect(),
        data: &mut dump,
        kept: Rows::new(),
        carried: &[],
    };
    let dormant = restore_entries(rt, input, path, options)?;
    Ok((manifest, dormant))
}

/// A dump of a database for a compaction: the entries its directory would hold but the manifest
/// and those of `data/`, held in memory, the reader of the rows of its constructor relations at
/// its snapshot, and the rows of [`KEPT`] by relation of the engine's schema.
pub(super) struct Copy<'s, 'e, R: Runtime> {
    envelope: Envelope,
    snapshot: storage::Position,
    entries: Vec<(String, Vec<u8>)>,
    rows: Snapshot<'s, 'e, R>,
    kept: Rows,
    /// The kept rows of `verify` a compaction carries.
    carried: Vec<KeptRow>,
}

/// The rows of each constructor relation of an open database at the snapshot of `tx`, the
/// transaction `id`, by the name of its Arrow entry in a dump.
struct Snapshot<'s, 'e, R: Runtime> {
    e: &'s Entered<'e, R>,
    id: super::TxnId,
    tx: &'s Txn,
    grant: Arc<exec::Grant>,
    names: BTreeMap<String, (RelId, u32)>,
}

/// Write the new database file `path` of runtime `rt` from `copy`, as a restore of its dump
/// does, each relation of [`KEPT`] holding the rows of `copy`. Returns each grant of the new file
/// that is dormant.
pub(super) fn restore_copy<S: Runtime, R: Runtime>(
    rt: &R,
    copy: Copy<'_, '_, S>,
    path: &str,
    options: &OpenOptions,
) -> Result<Vec<Dormant>, Error> {
    copy.read(|input| restore_entries(rt, input, path, options))
}

/// Build the new database file `aside` of runtime `rt`, with its log directory, from `copy` as
/// [`restore_copy`] does, publishing it under no other name.
///
/// Postcondition: on a failure, files the build made may be left under `aside`'s names.
pub(super) fn build_copy<S: Runtime, R: Runtime>(
    rt: &R,
    copy: Copy<'_, '_, S>,
    aside: &str,
    options: &OpenOptions,
) -> Result<(), Error> {
    let mut named = || Ok(aside.to_owned());
    let built = settled(|| copy.read(|input| build_entries(rt, input, &mut named, options)));
    built?.map(drop)
}

impl<R: Runtime> Copy<'_, '_, R> {
    /// Returns what `build` returns of what a restore builds a database from.
    fn read<T>(mut self, build: impl FnOnce(Input<'_>) -> T) -> T {
        let manifest = DumpManifest {
            envelope: self.envelope,
            snapshot: self.snapshot,
            parts: Vec::new(),
            sealing: None,
        };
        let whole = self.entries.into_iter().collect::<BTreeMap<_, _>>();
        build(Input {
            manifest: &manifest,
            names: whole
                .keys()
                .chain(self.rows.names.keys())
                .cloned()
                .collect(),
            whole: &whole,
            data: &mut self.rows,
            kept: self.kept,
            carried: &self.carried,
        })
    }
}

/// What a restore builds a database from: a dump's manifest, each entry but those of `data/`
/// whole, the name of every entry, the reader of its Arrow entries, the rows of each relation of
/// [`KEPT`] and the kept rows of `verify` a compaction carries.
struct Input<'a> {
    manifest: &'a DumpManifest,
    whole: &'a BTreeMap<String, Vec<u8>>,
    names: BTreeSet<String>,
    data: &'a mut dyn Data,
    kept: Rows,
    carried: &'a [KeptRow],
}

/// The prefix of the name of every entry holding a relation's rows.
const DATA: &str = "data/";

/// The Arrow entries of a dump a restore reads, a record batch at a time.
trait Data {
    /// Call `each` with the rows of each record batch of the Arrow entry `name`, rows of
    /// constructor `c` of `r` of `schema`.
    ///
    /// Fail with `DumpDamaged` naming `name` when the entry is no such stream.
    fn batches(
        &mut self,
        schema: &Schema,
        name: &str,
        r: RelId,
        c: u32,
        each: &mut dyn FnMut(Vec<Val>) -> Result<(), Error>,
    ) -> Result<(), Error>;
}

/// Why the rows of an Arrow entry stopped being read.
enum Unread {
    Ipc,
    Stopped(Error),
}

impl From<IpcError> for Unread {
    fn from(_: IpcError) -> Unread {
        Unread::Ipc
    }
}

impl<R: Runtime> Data for Snapshot<'_, '_, R> {
    fn batches(
        &mut self,
        _: &Schema,
        name: &str,
        _: RelId,
        _: u32,
        each: &mut dyn FnMut(Vec<Val>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let &(r, c) = self.names.get(name).ok_or_else(|| damaged(name))?;
        let db = &self.e.db;
        let mut rows = Vec::new();
        let mut held = 0;
        let mut put = |rows: &mut Vec<Val>| each(std::mem::take(rows)).map_err(Refusal::own);
        let read = db.each_sorted_row(self.tx, r, c, &self.grant, |row| {
            held += row.size();
            rows.push(row);
            if held >= DUMP_BATCH {
                held = 0;
                put(&mut rows).map_err(Stopped::Refused)?;
            }
            Ok(())
        });
        match read.and_then(|()| Ok(db.admit_heaps(r)?)) {
            Ok(()) => put(&mut rows).map_err(Refusal::into_error),
            Err(Stopped::Write(e)) => Err(self.e.write_error(self.id, e)),
            Err(Stopped::Refused(r)) => Err(r.into_error()),
        }
    }
}

impl<R: Runtime> Data for storage::DumpReader<R> {
    fn batches(
        &mut self,
        schema: &Schema,
        name: &str,
        r: RelId,
        c: u32,
        each: &mut dyn FnMut(Vec<Val>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let older = self.manifest().envelope.catalog_version == NO_HISTORY;
        let mut entry = self.entry(name).map_err(dump_refused)?;
        let len = usize::try_from(entry.plain_len()).map_err(|_| damaged(name))?;
        let mut begun = false;
        let read = arrows::each_batch(schema, r, c, &mut entry, len, |rows| {
            begun = true;
            each(rows).map_err(Unread::Stopped)
        });
        if older && !begun && matches!(read, Err(Unread::Ipc)) && entry.failure().is_none() {
            drop(entry);
            // The columns of a `Position` lack its history, and those of a composite key may be in
            // name order. The text form holds the same rows.
            let name = data_name(schema, r, c, TEXT);
            let text = self.whole(&name).map_err(dump_refused)?;
            let text = String::from_utf8(text).map_err(|_| damaged(&name))?;
            let rows = read_document::<Val>(schema, &text).map_err(|_| damaged(&name))?;
            return each(rows.rows.into_iter().collect());
        }
        let failed = match read {
            Ok(()) => return Ok(()),
            Err(Unread::Ipc) => entry.failure().map_or_else(|| damaged(name), dump_refused),
            Err(Unread::Stopped(e)) => e,
        };
        Err(entry.rest_checked().map_or_else(dump_refused, |()| failed))
    }
}

/// Write the new database file `path` of runtime `rt` from `entries`, the entries of the dump
/// `manifest` describes, each relation of `kept` holding its rows of `kept`. Returns each grant of
/// the new file that is dormant.
fn restore_entries<R: Runtime>(
    rt: &R,
    input: Input<'_>,
    path: &str,
    options: &OpenOptions,
) -> Result<Vec<Dormant>, Error> {
    let log_dir = options.restore_storage(path)?.log_dir();
    let mut chosen = None;
    let mut choose = || {
        let (aside, made) = storage::restore_aside(rt, path, &log_dir).map_err(refused)?;
        let aside_log = options.restore_storage(&aside)?.log_dir();
        chosen = Some((aside.clone(), aside_log, made));
        Ok(aside)
    };
    let built = settled(|| build_entries(rt, input, &mut choose, options)).flatten();
    let Some((aside, aside_log, made)) = chosen else {
        return built;
    };
    let built = built.and_then(|dormant| {
        storage::publish_database(rt, &aside, &aside_log, path, &log_dir)
            .map(|()| dormant)
            .map_err(refused)
    });
    if built.is_err() {
        let creating = storage::creating(&aside);
        storage::discard_aside(rt, &[&aside, &aside_log, &creating], &made);
    }
    built
}

/// Write a new database file of runtime `rt`, with its log directory, from `entries` as
/// [`restore_entries`] does, at the name `aside` gives once the entries check, publishing it
/// under no other name. Fail with `DumpDamaged` naming a bundle's entry when an open of the file
/// built would refuse that bundle's registration.
fn build_entries<R: Runtime>(
    rt: &R,
    input: Input<'_>,
    aside: &mut dyn FnMut() -> Result<String, Error>,
    options: &OpenOptions,
) -> Result<Vec<Dormant>, Error> {
    let Input {
        manifest,
        whole: entries,
        names,
        data,
        kept,
        carried,
    } = input;
    let e = &manifest.envelope;
    let entry = |name: &str| {
        entries
            .get(name)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(|| damaged(name))
    };
    let log = read_log(entry(LOG)?, e).ok_or_else(|| damaged(LOG))?;
    let generators = read_generators(entry(GENERATORS)?, e).ok_or_else(|| damaged(GENERATORS))?;
    let schema = catalog::engine_schema();
    let section = |name: &str, ids: &[EngineRel]| {
        read_sections(&schema, entry(name)?, e, ids).ok_or_else(|| damaged(name))
    };
    let security = entries
        .get(SECURITY)
        .map(|_| security_rows(&schema, entry(SECURITY)?, e));
    let (security, ids) = security.transpose()?.unwrap_or_default();
    let roles = ids.into_iter().chain([OWNER_ID]).collect();
    let settings = section(SETTINGS, &[engine_rel::SETTINGS])?;
    let requests = (entries.get(REQUESTS))
        .map(|_| section(REQUESTS, &[engine_rel::REQUESTS]))
        .transpose()?;
    let (settings, in_effect) = settings_rows(&schema, settings)?;
    let now = micros(rt.wall());
    let live = |row: &bundle::Row| row.live(now, &in_effect);
    let ReadBundles { rows, facts, pins } =
        read_bundles(&schema, e, &roles, entry, entries.keys(), live)?;
    let deployed = (settings.into_iter()).chain(requests.into_iter().flatten());
    let (audit, ledger) =
        super::ledger::read_ledger_text(entry(AUDIT)?).ok_or_else(|| damaged(AUDIT))?;
    let audit =
        read_sections(&schema, audit, e, &[engine_rel::AUDIT]).ok_or_else(|| damaged(AUDIT))?;
    let deployed = deployed.chain(audit).chain(rows).chain(kept).collect();
    let mut ids = section(IDS, &[&KEYED[..], &[engine_rel::GRANTS]].concat())?;
    let grants = Codec::<RoleGrant>::new(&schema);
    let logged = ids.remove(&grants.relation()).unwrap_or_default();
    let held = dormant_grants(&schema, &grants, &logged).ok_or_else(|| damaged(IDS))?;
    let grants = held
        .into_iter()
        .map(|d| GrantOf {
            grantee: d.grantee,
            privilege: d.privilege,
            target: d.target,
        })
        .collect();
    let parsed = Parsed {
        schema,
        ids,
        logged,
        deployed,
        facts,
        ledger,
    };
    let aside = aside()?;
    let opening = OpenOptions {
        create: Some(CreateOptions {
            after: Some(manifest.snapshot),
            replay: Some(Replay { grants, pins }),
            page_size: None,
        }),
        registrations: Vec::new(),
        ..options.clone()
    };
    let unopened = |e| unopened(&aside, e);
    let open = |log: Log, options: &OpenOptions| {
        Database::open_in(rt.clone(), &aside, &log, options).map_err(unopened)
    };
    open(Log::default(), &opening)
        .and_then(|db| {
            let secured = db
                .engine
                .call()
                .and_then(|e| e.replace_rows(on(&parsed.schema, e.schema(), security), &[]));
            let closed = db.close();
            secured.and(closed)
        })
        .and_then(|()| open(Log::new(log), &opening))
        .and_then(|db| {
            let filled = fill(&db, manifest, &names, data, parsed, &generators);
            let filled = filled.and_then(|dormant| {
                if carried.is_empty() {
                    return Ok(dormant);
                }
                db.engine
                    .call()?
                    .verifier
                    .carry_rows(carried)
                    .map(|()| dormant)
            });
            let filled = filled.and_then(|dormant| {
                let refused = |e| match e {
                    OpenError::RegistrationRefused {
                        bundle,
                        reason: Error::Rejected { reason },
                    } if !matches!(reason, RejectReason::Internal { .. }) => {
                        damaged(&format!("{BUNDLES}{bundle}"))
                    }
                    e => unopened(e),
                };
                let engine = db.engine.call()?;
                reregistered(&engine).map_err(refused)?;
                Ok(dormant)
            });
            let closed = db.close();
            filled.and_then(|dormant| closed.map(|()| dormant))
        })
}

/// Returns the error of a restore or a compaction whose built file, `aside`, does not open, failing
/// with `e`.
pub(super) fn unopened(aside: &str, e: OpenError) -> Error {
    match e {
        OpenError::HostFnMissing { name } => Error::Fatal {
            reason: FatalReason::MissingFunction { function: name },
        },
        OpenError::Io(error) => Error::storage(Failure::Open {
            path: aside.to_owned(),
            error,
        }),
        refused @ OpenError::Corrupt { .. } => Error::storage(Failure::Aside {
            path: aside.to_owned(),
            refused,
        }),
        OpenError::MigrationRefused {
            reason:
                reason @ Error::Rejected {
                    reason: RejectReason::Internal { .. },
                },
            ..
        } => reason,
        OpenError::MigrationRefused {
            reason: Error::Rejected { .. },
            ..
        } => damaged(LOG),
        OpenError::MigrationRefused { reason, .. } => reason,
        e @ (OpenError::Locked { .. }
        | OpenError::AlreadyOpen
        | OpenError::NotFound
        | OpenError::KeyRequired
        | OpenError::WrongKey
        | OpenError::FormatTooNew { .. }
        | OpenError::FormatTooOld { .. }) => Error::invalid(format!(
            "the file the restore builds, `{aside}`, does not open: {e}"
        )),
        e @ (OpenError::Diverged { .. }
        | OpenError::RegistrationRefused { .. }
        | OpenError::HostFnMismatch { .. }
        | OpenError::DowngradeRefused { .. }
        | OpenError::PastLimits { .. }
        | OpenError::NotAdmitted { .. }) => {
            Error::invalid(format!("the dumped log does not open: {e}"))
        }
    }
}

/// Check each bundle of `e` that an open registers again, a live bundle a role registered by the
/// command, as the open does, writing nothing.
fn reregistered<R: Runtime>(e: &Engine<R>) -> Result<(), OpenError> {
    let (stored, s) = super::settings::deployed_state(
        &e.catalog,
        &mut Reading::default(),
        &e.pager,
        e.db.txns(),
    )?;
    let now = e.clock();
    let regs = super::commanded(&[], &stored, now, &s)?;
    let over = registered::Over::new(&e.source, &e.compiled, &e.hash, &e.held_drops);
    registered::register(&over, &regs, &stored, now, &s).map(drop)
}

/// Returns `rows`, the `settings` entry's.
///
/// Fail with `DumpDamaged` naming `settings` when they hold two rows of one setting, or no row of
/// a setting.
fn settings_rows(schema: &Schema, rows: Rows) -> Result<(Rows, Settings), Error> {
    let codec = Codec::<SettingRow>::new(schema);
    let read = decoded(schema, &codec, &rows).map_err(|_| damaged(SETTINGS))?;
    let ctors: BTreeSet<_> = read.iter().map(|(s, _)| s.ctor()).collect();
    let read: Vec<SettingRow> = read.into_iter().map(|(s, _)| s).collect();
    if ctors.len() != read.len() || codec.unheld(&read).is_some() {
        return Err(damaged(SETTINGS));
    }
    if let Some(setting) = super::settings::not_in_effect(&codec, &read) {
        return Err(Error::invalid(format!(
            "setting {setting} does not take effect in this engine yet"
        )));
    }
    Ok((rows, Settings::of(&read)))
}

/// Returns the rows of `text`, a `security` entry, by relation of `schema`, the schema of a file
/// holding no migration, with the id of each role. An entry a build before `catalog::decoy`
/// wrote holds no document of it, and its rows hold none of that relation.
///
/// Fail with `DumpDamaged` naming `security` when a role, grant or decoy row is not one, its
/// schema owner has another name, its grants hold a row of the log, or its document of
/// `catalog::decoy` holds other than one row.
fn security_rows(schema: &Schema, text: &str, e: &Envelope) -> Result<(Rows, Vec<i64>), Error> {
    let rows = read_sections(schema, text, e, &SECURED)
        .or_else(|| read_sections(schema, text, e, &UNDECOYED))
        .ok_or_else(|| damaged(SECURITY))?;
    let decoy = Codec::<DecoyRow>::new(schema);
    if rows.contains_key(&decoy.relation())
        && decoded(schema, &decoy, &rows).map_or(true, |keys| keys.len() != 1)
    {
        return Err(damaged(SECURITY));
    }
    let (roles, grants) = (
        Codec::<RoleRow>::new(schema),
        Codec::<RoleGrant>::new(schema),
    );
    let roles = decoded(schema, &roles, &rows).map_err(|_| damaged(SECURITY))?;
    let grants = decoded(schema, &grants, &rows).map_err(|_| damaged(SECURITY))?;
    let roles: Vec<(i64, String)> = roles
        .into_iter()
        .map(|(r, _)| {
            let RoleRow { id, name, .. } = r;
            (id, name)
        })
        .collect();
    let owned = roles
        .iter()
        .any(|(id, name)| *id == OWNER_ID && name == OWNER_ROLE);
    if !owned
        || grants
            .iter()
            .any(|(g, _)| g.kind() != GrantKind::Deployment)
    {
        return Err(damaged(SECURITY));
    }
    Ok((rows, roles.into_iter().map(|(id, _)| id).collect()))
}

/// Check the opened database against the dump's version, parts and `ids`, write every dumped row
/// unchecked, validate the whole database once, and resume every generator. Returns each dormant
/// grant it wrote.
fn fill<R: Runtime>(
    db: &Database<R>,
    manifest: &DumpManifest,
    entries: &BTreeSet<String>,
    source: &mut dyn Data,
    parsed: Parsed,
    generators: &[(CatRelId, i64)],
) -> Result<Vec<Dormant>, Error> {
    let engine = &db.engine.call()?;
    let e = &manifest.envelope;
    if header(&engine.envelope()?) != header(e) {
        return Err(damaged(LOG));
    }
    let schema = engine.schema();
    let data: Vec<(RelId, u32, String)> = dumped(schema)
        .flat_map(|r| {
            let ctors = schema.ty(schema.relation(r).elem_def).ctors().len();
            (0..u32::try_from(ctors).expect("a sum has fewer than 2^32 constructors"))
                .map(move |c| (r, c, data_name(schema, r, c, ARROWS)))
        })
        .collect();
    if let Some((_, _, missing)) = data.iter().find(|(_, _, n)| !entries.contains(n)) {
        return Err(damaged(missing));
    }
    let mut allowed: BTreeSet<String> = [LOG, IDS, GENERATORS, SECURITY, SETTINGS, REQUESTS, AUDIT]
        .map(str::to_owned)
        .into();
    for (r, c, name) in &data {
        allowed.extend([name.clone(), data_name(schema, *r, *c, TEXT)]);
    }
    let expected = |n: &str| allowed.contains(n) || n.starts_with(BUNDLES);
    if let Some(unexpected) = entries.iter().find(|n| !expected(n)) {
        return Err(damaged(unexpected));
    }
    let read = |r: RelId| {
        let text = relation_name(schema, r);
        let rows = db
            .query_text(&text, &[], &CallOptions::default())?
            .items
            .pop();
        rows.into_iter()
            .flatten()
            .collect::<Result<Vec<Val>, Error>>()
    };
    let codec = Codec::<RoleGrant>::new(schema);
    let grants = codec.relation();
    let kept = paired(schema, &codec, read(grants)?, parsed.logged).ok_or_else(|| damaged(IDS))?;
    let mut held = rows_of(schema, &KEYED, read)?;
    if e.catalog_version == NO_HISTORY {
        // What version 9 added: the field of `Position`, then that of `HistoryForgotten`, and each
        // index beside one with a path.
        let first = engine_field::POSITION_HISTORY.raw();
        for (rel, new) in [
            (engine_rel::FIELDS, first..first + 2),
            (engine_rel::INDEXES, BESIDE..u64::MAX),
        ] {
            let old = |v: &Val| match v.fields() {
                Ok([Val::Int(id), ..]) => !new.contains(&id.cast_unsigned()),
                _ => true,
            };
            held.entry(engine_relation(schema, rel))
                .or_default()
                .retain(old);
        }
    }
    if on(&parsed.schema, schema, parsed.ids) != held {
        return Err(damaged(IDS));
    }
    let mut deployed = on(&parsed.schema, schema, parsed.deployed);
    deployed.insert(grants, kept);
    let settings = Codec::<SettingRow>::new(schema);
    let ctor = |v: &Val| settings.decode_val(schema, v).map(SettingRow::ctor);
    let stated = deployed.entry(settings.relation()).or_default();
    let held: BTreeSet<_> = stated
        .iter()
        .map(ctor)
        .collect::<Result<_, _>>()
        .map_err(|_| damaged(SETTINGS))?;
    for row in read(settings.relation())? {
        if !held.contains(&ctor(&row).map_err(|_| damaged(SETTINGS))?) {
            stated.insert(row);
        }
    }
    let resumed: BTreeMap<RelId, i64> = generators
        .iter()
        .filter_map(|&(id, next)| Some((schema.ids().relation_of(id)?, next)))
        .collect();
    if resumed.len() != generators.len()
        || !resumed
            .keys()
            .copied()
            .eq(generated(schema, entries.contains(SECURITY)))
    {
        return Err(damaged(GENERATORS));
    }
    let failed = |w| engine.write_error(super::TxnId::NONE, w);
    let restoring = engine.db.admit_restored_rows();
    for (r, c, name) in &data {
        restoring.write_distinct(*r, *c, failed, |each| {
            source.batches(schema, name, *r, *c, each)
        })?;
    }
    let dormant = dormant_grants(schema, &codec, &deployed[&grants]).ok_or_else(|| damaged(IDS))?;
    engine.replace_rows(deployed, &parsed.facts)?;
    engine.restore_ledger(&parsed.ledger)?;
    restoring
        .validate(&engine.catalog, &dumped(schema).collect::<Vec<_>>())
        .map_err(failed)?;
    for (r, next) in resumed {
        engine
            .db
            .resume_sequence(r, next)
            .map_err(|w| engine.write_error(super::TxnId::NONE, w))?;
    }
    Ok(dormant)
}

/// Returns the rows of `catalog::grants`, `replayed` with each of its `Log` rows given the id of
/// the row of `logged` that differs from it only in id and, when the replayed row is dormant, in
/// dormancy, or `None` when the two do not pair or `codec` refuses a row.
fn paired(
    schema: &Schema,
    codec: &Codec<RoleGrant>,
    replayed: Vec<Val>,
    logged: BTreeSet<Val>,
) -> Option<BTreeSet<Val>> {
    let read = |v: &Val| codec.decode_val(schema, v).ok();
    let mut logged: Vec<RoleGrant> = logged.iter().map(read).collect::<Option<_>>()?;
    let mut out = BTreeSet::new();
    for row in replayed {
        let g = read(&row)?;
        if g.kind() == GrantKind::Deployment {
            out.insert(row);
            continue;
        }
        let at = logged.iter().position(|d| d.pairs(&g))?;
        if logged[at].dormant() && !g.dormant() {
            return None;
        }
        let from = logged.remove(at);
        out.insert(RoleGrant::keyed(codec, &row, from.id()));
    }
    logged.is_empty().then_some(out)
}

/// Returns `rows`, rows of catalog relations of `from`, by the relations of `to` of those ids.
fn on(from: &Schema, to: &Schema, rows: Rows) -> Rows {
    let same = |r: RelId| {
        let id = held_id(from.ids().relation_id(r));
        to.ids()
            .relation_of(id)
            .unwrap_or_else(|| panic!("the schema declares engine relation {id}"))
    };
    rows.into_iter().map(|(r, v)| (same(r), v)).collect()
}

/// The rows a swap removes from a relation and those it inserts.
pub(super) struct Swap {
    pub(super) rel: RelId,
    /// Every row for `None`.
    pub(super) removed: Option<BTreeSet<Val>>,
    pub(super) inserted: BTreeSet<Val>,
}

/// The rows a swap of rows removes from each relation, every row for `None`, and the rows it
/// inserts.
pub(super) type Swaps = Vec<Swap>;

/// The most [`arrows::RowsWriter`] weight of a record batch of a dumped Arrow entry, and the
/// bytes of a stream a dump holds before it writes them.
const DUMP_BATCH: usize = 64 << 10;

/// Where a dump's entries go as they are built.
trait Sink {
    type Entry: std::marker::Copy;

    fn open(&mut self, name: &str) -> Result<Self::Entry, Refusal>;

    fn put(&mut self, e: Self::Entry, bytes: &[u8]) -> Result<(), Refusal>;

    fn close(&mut self, e: Self::Entry) -> Result<(), Refusal>;

    /// Write the entry `name` holding `bytes`.
    fn whole(&mut self, name: &str, bytes: &[u8]) -> Result<(), Refusal> {
        let e = self.open(name)?;
        self.put(e, bytes)?;
        self.close(e)
    }
}

impl Sink for Vec<(String, Vec<u8>)> {
    type Entry = usize;

    fn open(&mut self, name: &str) -> Result<usize, Refusal> {
        self.push((name.to_owned(), Vec::new()));
        Ok(self.len() - 1)
    }

    fn put(&mut self, e: usize, bytes: &[u8]) -> Result<(), Refusal> {
        self[e].1.extend_from_slice(bytes);
        Ok(())
    }

    fn close(&mut self, _: usize) -> Result<(), Refusal> {
        Ok(())
    }
}

/// A dump's writer and the refusal of each of its failures.
struct Writing<R: Runtime, F> {
    w: storage::DumpWriter<R>,
    refused: F,
}

impl<R: Runtime, F: Fn(BackupError) -> Refusal> Sink for Writing<R, F> {
    type Entry = storage::EntryId;

    fn open(&mut self, name: &str) -> Result<storage::EntryId, Refusal> {
        self.w.open(name).map_err(&self.refused)
    }

    fn put(&mut self, e: storage::EntryId, bytes: &[u8]) -> Result<(), Refusal> {
        self.w.write(e, bytes).map_err(&self.refused)
    }

    fn close(&mut self, e: storage::EntryId) -> Result<(), Refusal> {
        self.w.close(e).map_err(&self.refused)
    }
}

/// Why a dump's rows stopped being written.
enum Stopped {
    Write(write::Error),
    Refused(Refusal),
}

impl From<write::Error> for Stopped {
    fn from(e: write::Error) -> Stopped {
        Stopped::Write(e)
    }
}

/// The catalog rows a restore parsed before it made its file, by relation of `schema`.
struct Parsed {
    schema: Committed,
    ids: Rows,
    logged: BTreeSet<Val>,
    deployed: Rows,
    facts: Vec<Fact>,
    ledger: LedgerRead,
}

/// Returns each dormant row of `rows`, rows of `catalog::grants`, as a restore reports it, or
/// `None` when `codec` refuses a row or a dormant row has no target.
fn dormant_grants(
    schema: &Schema,
    codec: &Codec<RoleGrant>,
    rows: &BTreeSet<Val>,
) -> Option<Vec<Dormant>> {
    let mut out = Vec::new();
    for v in rows {
        let g = codec.decode_val(schema, v).ok()?;
        if g.dormant() {
            out.push(Dormant {
                id: g.id(),
                grantee: g.grantee().to_owned(),
                privilege: g.privilege(),
                target: g.printed_target()?.to_owned(),
            });
        }
    }
    Some(out)
}

impl<'e, R: Runtime> Entered<'e, R> {
    /// On an open that refuses every other call, have the pager check every page read from now
    /// on, then the pages the schema and the visibility of a row are read from.
    ///
    /// Fail with `Quarantined` naming the database when one of those fails its check against the
    /// retained log, the retained log cannot settle an id in progress, or what the check reads is
    /// damaged. Fail with the storage failure of a read of these the device failed.
    fn admit_dump(&self) -> Result<(), Error> {
        if self.db.admit_database().is_ok() {
            return Ok(());
        }
        let quarantined = || {
            let e = write::Error::admitted(Quarantine::Database);
            self.write_error(super::TxnId::NONE, e)
        };
        let page = |e: storage::PageError| match e.damage {
            storage::Damage::Unreadable => Error::storage(Failure::Page(e)),
            _ => quarantined(),
        };
        self.pager.check_reads().map_err(|e| match e {
            storage::Uncheckable::Unread(why) => Error::storage(Failure::Unarmed(why)),
            storage::Uncheckable::Damaged => quarantined(),
        })?;
        let pages = (self.catalog.read_from(&self.pager, self.db.txns())).map_err(page)?;
        let log = self.pager.read_log(true);
        if let Some(e) = log.unread() {
            return Err(Error::storage(Failure::Log(e.clone())));
        }
        (self.db.txns().commit_log().unresolved(&self.pager)).map_err(page)?;
        for pid in pages {
            let checked = self.pager.check_page(pid, &log);
            if !checked.map_err(page)?.is_empty() {
                return Err(quarantined());
            }
        }
        Ok(())
    }

    /// Refuse a dump no restore would take as the database `tx` reads: one with a constraint that
    /// reads a relation the dump leaves out, or with a row that references a row of it.
    fn admit_restorable(&self, id: super::TxnId, tx: &Txn) -> Result<(), Refusal> {
        let schema = self.schema();
        let plans = engine_relation(schema, engine_rel::PLANS);
        if let Some(name) = self.db.read_by(plans) {
            return Err(Refusal::own(Error::invalid(format!(
                "constraint {name} reads catalog::plans, which no dump holds, so a restore could not \
                 check it: drop it before the dump and add it after the restore"
            ))));
        }
        for (r, _) in schema.ids().relation_ids() {
            for f in schema.reference_fields(r) {
                if schema.is_engine(r) || schema.declared(f.target) != plans {
                    continue;
                }
                let mut names = false;
                let read = self.db.each_row_of(tx, r, 64, |row| {
                    names |= f.ctors.contains(&row.ctor_of()?)
                        && !(f.optional && row.fields()?[f.at].fields()?.is_empty());
                    Ok::<_, write::Error>(())
                });
                read.map_err(|e| self.met(id, e))?;
                if names {
                    return Err(Refusal::own(Error::invalid(format!(
                        "a row of {} references by {} a row of catalog::plans, which no dump \
                         holds: clear the field or delete the row before the dump",
                        schema.relation(r).name,
                        f.field
                    ))));
                }
            }
        }
        Ok(())
    }

    /// Replace every row of each relation of `rows` by its rows and write `facts`, as one
    /// transaction.
    ///
    /// Precondition: each relation is one no migration writes.
    fn replace_rows(&self, rows: Rows, facts: &[Fact]) -> Result<(), Error> {
        let swaps = rows
            .into_iter()
            .map(|(r, rows)| Swap {
                rel: r,
                removed: None,
                inserted: rows,
            })
            .collect();
        self.swap_rows_of(swaps, facts, write::Recorded::Restore)
    }

    /// Replace the rows of each relation of `swaps`, those it names or every one for `None`, by
    /// its rows and write `facts`, as one statement of one transaction recorded as `recorded` says.
    ///
    /// Precondition: each relation is one no migration writes.
    pub(super) fn swap_rows_of(
        &self,
        swaps: Swaps,
        facts: &[Fact],
        recorded: write::Recorded<'_>,
    ) -> Result<(), Error> {
        let mut terms = Terms::default();
        let mut params = Vec::new();
        let mut changes = Vec::new();
        for Swap {
            rel: r,
            removed: old,
            inserted: rows,
        } in swaps
        {
            let set = Ty::Set(Box::new(Ty::Data {
                def: self.schema().relation(r).elem_def,
                args: Vec::new(),
                ctors: None,
            }));
            let x = terms.var("row·", set.clone());
            params.push((x, Val::set(rows)));
            let y = old.map(|old| {
                let y = terms.var("old·", set.clone());
                params.push((y, Val::set(old)));
                y
            });
            let mut b = Build::new(self.schema(), &mut terms);
            let gone = match y {
                Some(y) => b.var(y),
                None => b.rel(r, None),
            };
            changes.push(b.delete(r, gone));
            let new = b.var(x);
            changes.push(b.insert(r, new));
        }
        let all = Build::new(self.schema(), &mut terms).par(changes);
        let text = Text {
            schema: self.schema(),
            terms: &Arc::new(terms),
            items: Items::new(std::slice::from_ref(&all), RootKind::Adhoc),
            params: &params,
            clock: self.clock(),
            caller: None,
        };
        let failed = |w| self.write_error(super::TxnId::NONE, w);
        let tx = self.db.begin().map_err(failed)?;
        let w = tx
            .catalog_writer()
            .expect("a write transaction of the write path has an id");
        let written = self
            .db
            .statements(
                write::Leave::system(),
                &tx,
                text,
                &mut Local::default(),
                Bounds::parking(OwnThread::held_by(HeldWait::PrivateDatabase)),
            )
            .map_err(|f| f.error)
            .and_then(|_| {
                let facts = self
                    .deployment
                    .insert(&self.pager, self.db.txns(), w, facts);
                facts.map_err(write::Error::from)
            });
        match written {
            Ok(()) => self.db.commit(tx, recorded).map(drop).map_err(failed),
            Err(e) => Err(failed(self.db.abandoned(tx, e))),
        }
    }

    /// Write the database as `tx` reads it to the dump directory `to`, with `security` and
    /// `requests` entries when `secured`, encrypted under `phrase` when given, sorting its rows
    /// under `grant`. Returns its manifest.
    pub(super) fn dump_to(
        &self,
        id: super::TxnId,
        tx: &Txn,
        to: &Destination<'_>,
        secured: bool,
        phrase: Option<&Passphrase>,
        grant: &Arc<exec::Grant>,
    ) -> Result<DumpManifest, Refusal> {
        self.admit_dump().map_err(Refusal::own)?;
        self.admit_restorable(id, tx)?;
        let refused = |e| Refusal::own(self.refused_at(to, e));
        let w = storage::DumpWriter::begin(&self.rt, to.root.as_deref(), &to.target, phrase)
            .map_err(refused)?;
        let mut sink = Writing { w, refused };
        let (envelope, snapshot) = self.copy_into(id, tx, secured, Some(grant), &mut sink)?;
        let Writing { w, refused } = sink;
        w.finish(envelope, snapshot).map_err(refused)
    }

    /// Returns the copy of the database a compaction writes as `tx` reads it, with `security` and
    /// `requests` entries, the rows of [`KEPT`] and no text form of a constructor relation's rows.
    pub(super) fn copy<'s>(
        &'s self,
        id: super::TxnId,
        tx: &'s Txn,
    ) -> Result<Copy<'s, 'e, R>, Refusal> {
        self.admit_dump().map_err(Refusal::own)?;
        let failed = |e| self.met(id, e);
        let grant = self
            .db
            .grant_of(tx, &Bounds::parking(OwnThread::current()))
            .map_err(failed)?;
        let mut entries = Vec::new();
        let (envelope, snapshot) = self.copy_into(id, tx, true, None, &mut entries)?;
        let schema = self.schema();
        let rows = |r| self.db.relation_rows(tx, r, None).map_err(failed);
        let kept = on(
            schema,
            &catalog::engine_schema(),
            rows_of(schema, &KEPT, rows)?,
        );
        let carried = self
            .verifier
            .carried_rows(schema)
            .map_err(|e| self.met(id, e.into()))?;
        let names = dumped(schema)
            .flat_map(|r| {
                let ctors = schema.ty(schema.relation(r).elem_def).ctors().len();
                (0..u32::try_from(ctors).expect("a sum has fewer than 2^32 constructors"))
                    .map(move |c| (data_name(schema, r, c, ARROWS), (r, c)))
            })
            .collect();
        let rows = Snapshot {
            e: self,
            id,
            tx,
            grant,
            names,
        };
        Ok(Copy {
            envelope,
            snapshot,
            entries,
            rows,
            kept,
            carried,
        })
    }

    /// Write to `sink` the entries of a dump of the database as `tx` reads it, with `security`
    /// and `requests` entries when `secured`, and with `rows`, each constructor relation's rows sorted under it.
    /// Returns the dump's envelope and snapshot.
    ///
    /// Precondition: [`Entered::admit_dump`] admitted the dump.
    fn copy_into<S: Sink>(
        &self,
        id: super::TxnId,
        tx: &Txn,
        secured: bool,
        rows_under: Option<&Arc<exec::Grant>>,
        sink: &mut S,
    ) -> Result<(Envelope, storage::Position), Refusal> {
        let envelope = self.envelope().map_err(Refusal::own)?;
        let failed = |e| self.met(id, e);
        let rotten = |r: Rot| failed(write::Error::from(write::Rot::Catalog(r)));
        let rows = |r| self.db.relation_rows(tx, r, None).map_err(failed);
        let schema = self.schema();
        let grants = Codec::<RoleGrant>::new(schema);
        let (mut logged, mut given) = (BTreeSet::new(), BTreeSet::new());
        for g in rows(grants.relation())? {
            match grants.decode_val(schema, &g).map_err(rotten)?.kind() {
                GrantKind::Log => logged.insert(g),
                GrantKind::Deployment => given.insert(g),
            };
        }
        let mut ids = rows_of(schema, &KEYED, rows)?;
        ids.insert(grants.relation(), logged);
        let mut sections = vec![(IDS, ids)];
        if secured {
            let mut security = rows_of(schema, &SECURED, rows)?;
            security.insert(grants.relation(), given);
            sections.push((SECURITY, security));
            sections.push((REQUESTS, rows_of(schema, &[engine_rel::REQUESTS], rows)?));
        }
        sections.push((SETTINGS, rows_of(schema, &[engine_rel::SETTINGS], rows)?));
        sections.push((AUDIT, rows_of(schema, &[engine_rel::AUDIT], rows)?));
        sink.whole(LOG, log_text(&envelope, self.source.log()).as_bytes())?;
        let ledger = self.db.ledger_seen(tx).map_err(failed)?;
        for (name, rows) in sections {
            let mut text = sections_text(&envelope, schema, &rows);
            if name == AUDIT {
                text.push_str(&super::ledger::ledger_text(&ledger));
            }
            sink.whole(name, text.as_bytes())?;
        }
        let mut generators = header_line(&envelope);
        for r in generated(schema, secured) {
            let next = self.db.sequence_next(r);
            let id = held_id(schema.ids().relation_id(r));
            generators.push_str(&format!("generator {id} {next}\n"));
        }
        sink.whole(GENERATORS, generators.as_bytes())?;
        let deployed = self.db.deployed(tx, &self.deployment);
        let deployed = deployed.map_err(|e| self.met(id, e.into()))?;
        let bundled = rows_of(schema, &BUNDLED, rows)?;
        let (now, settings) = (self.clock(), *self.settings.lock(&self.rt));
        let ran_out =
            |row: &bundle::Row| row.state == bundle::State::Active && !row.live(now, &settings);
        let bundles =
            bundle_entries(&envelope, schema, &bundled, &deployed, ran_out).map_err(rotten)?;
        for TextEntry { name, text } in bundles {
            sink.whole(&name, text.as_bytes())?;
        }
        if let Some(grant) = rows_under {
            for r in dumped(schema) {
                let ctors = schema.ty(schema.relation(r).elem_def).ctors().len();
                for c in 0..u32::try_from(ctors).expect("a sum has fewer than 2^32 constructors") {
                    self.dump_rows(id, tx, r, c, header_line(&envelope), grant, sink)?;
                }
            }
            for r in dumped(schema) {
                self.db.admit_heaps(r).map_err(failed)?;
            }
        }
        Ok((envelope, self.db.reached(tx)))
    }

    /// Write to `sink` the rows of constructor `c` of `r` as `tx` reads them, in ascending order
    /// sorted under `grant`: as an Arrow entry and as a text entry under the header line `head`.
    fn dump_rows<S: Sink>(
        &self,
        id: super::TxnId,
        tx: &Txn,
        r: RelId,
        c: u32,
        head: String,
        grant: &Arc<exec::Grant>,
        sink: &mut S,
    ) -> Result<(), Refusal> {
        let schema = self.schema();
        let rel = schema.relation(r);
        let form = Form::of(schema, &rel.elem);
        let text = sink.open(&data_name(schema, r, c, TEXT))?;
        let module = &schema.module(rel.module).name;
        sink.put(
            text,
            format!("{head}data {module}::{}\n", rel.name).as_bytes(),
        )?;
        let arrows = sink.open(&data_name(schema, r, c, ARROWS))?;
        let mut out = Vec::new();
        let mut stream = arrows::RowsWriter::new(schema, r, c, DUMP_BATCH, &mut out);
        let written = self.db.each_sorted_row(tx, r, c, grant, |row| {
            let mut line = print(&row, &form)
                .unwrap_or_else(|e| panic!("every stored value has a textual form: {e:?}"));
            line.push('\n');
            sink.put(text, line.as_bytes()).map_err(Stopped::Refused)?;
            stream.push(&row, &mut out);
            if out.len() >= DUMP_BATCH {
                sink.put(arrows, &out).map_err(Stopped::Refused)?;
                out.clear();
            }
            Ok(())
        });
        match written {
            Ok(()) => {}
            Err(Stopped::Write(e)) => return Err(self.met(id, e)),
            Err(Stopped::Refused(r)) => return Err(r),
        }
        stream.finish(&mut out);
        sink.put(arrows, &out)?;
        sink.close(arrows)?;
        sink.close(text)
    }
}

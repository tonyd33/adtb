use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, LazyLock, OnceLock};

use adtb_lang::evolve::{
    ArmTarget, Clause, IndexKind, Place, Replaying, Resolved, ResolvedBody, ResolvedCtor,
    ResolvedField, ResolvedOp, Source, Target,
};
use adtb_lang::ids::engine_ctor as k;
use adtb_lang::schema::Schema;

use crate::heap::{FieldType, put_uvarint};
use crate::key::{Scalar, Value};

use super::codec::{Codec, Field, Nested, Payload, nullary};
use super::operators::{
    self as o, MIGRATION_OP_OP, MigrationOpRow, OP_CLAUSE_BODY, OpClauseRow, flag, optional,
};
use super::{Broken, Error};

/// A BLAKE3-256 hash.
pub(crate) type Hash = [u8; 32];

/// A reader of the hash each migration of a file's log stores in its row of
/// `catalog::migrations`.
pub(super) trait StoredHashes: Send + Sync {
    /// Returns the hash of each version a row holds, by version.
    fn read(&self) -> Result<BTreeMap<u64, Hash>, Error>;

    /// Returns the failure of a read of the hash of `version`, which no row holds.
    fn missing(&self, version: u64) -> Error;
}

/// The rows of a log with no migration.
struct Unmigrated;

impl StoredHashes for Unmigrated {
    fn read(&self) -> Result<BTreeMap<u64, Hash>, Error> {
        Ok(BTreeMap::new())
    }

    fn missing(&self, version: u64) -> Error {
        Broken::Unlogged(version).into()
    }
}

/// The hash of each version of a log up to one, read at most once and shared by every clone.
#[derive(Clone)]
pub(crate) struct VersionHash {
    version: u64,
    hash: Arc<OnceLock<Hash>>,
    /// The hash of each version from 1, once read.
    log: Arc<OnceLock<BTreeMap<u64, Hash>>>,
    stored: Arc<dyn StoredHashes>,
}

impl fmt::Debug for VersionHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VersionHash")
            .field("version", &self.version)
            .field("hash", &self.hash.get())
            .finish_non_exhaustive()
    }
}

impl VersionHash {
    /// Returns the hashes of the empty log.
    pub(super) fn empty() -> VersionHash {
        VersionHash {
            version: 0,
            hash: Arc::new(OnceLock::from([0; 32])),
            log: Arc::new(OnceLock::from(BTreeMap::new())),
            stored: Arc::new(Unmigrated),
        }
    }

    /// Returns the hashes of a log at `version` whose migrations' rows `stored` reads, on the
    /// first call that needs one.
    pub(super) fn stored(version: u64, stored: Arc<dyn StoredHashes>) -> VersionHash {
        VersionHash {
            version,
            hash: Arc::default(),
            log: Arc::default(),
            stored,
        }
    }

    /// Returns the hashes of this log with one more migration, whose version has hash `hash`.
    pub(super) fn after(&self, hash: Hash) -> VersionHash {
        let version = self.version + 1;
        let log = self.log.get().map_or_else(OnceLock::new, |log| {
            let mut log = log.clone();
            log.insert(version, hash);
            OnceLock::from(log)
        });
        VersionHash {
            version,
            hash: Arc::new(OnceLock::from(hash)),
            log: Arc::new(log),
            stored: self.stored.clone(),
        }
    }

    /// Returns the hashes of this log up to version `v`.
    ///
    /// Preconditions: `v` is at most [`VersionHash::version`].
    pub(crate) fn upto(&self, v: u64) -> VersionHash {
        assert!(v <= self.version, "a log holds the versions up to its own");
        if v == self.version {
            return self.clone();
        }
        VersionHash {
            version: v,
            hash: Arc::default(),
            log: self.log.clone(),
            stored: self.stored.clone(),
        }
    }

    /// Returns the hash of the version.
    pub(crate) fn get(&self) -> Result<Hash, Error> {
        if let Some(h) = self.hash.get() {
            return Ok(*h);
        }
        let h = self.logged(self.version)?;
        Ok(*self.hash.get_or_init(|| h))
    }

    /// Read the hash of every version, so that no later [`VersionHash::get`] or
    /// [`VersionHash::at`] fails.
    pub(crate) fn read(&self) -> Result<(), Error> {
        for v in 1..=self.version {
            self.at(v)?;
        }
        Ok(())
    }

    /// Returns the version the log is at.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// Returns the hash of version `v` of the log, `None` for a version after its own.
    pub(crate) fn at(&self, v: u64) -> Result<Option<Hash>, Error> {
        if v > self.version {
            return Ok(None);
        }
        if v == self.version {
            return self.get().map(Some);
        }
        self.logged(v).map(Some)
    }

    fn logged(&self, v: u64) -> Result<Hash, Error> {
        if v == 0 {
            return Ok([0; 32]);
        }
        let log = match self.log.get() {
            Some(log) => log,
            None => {
                let log = self.stored.read()?;
                self.log.get_or_init(|| log)
            }
        };
        log.get(&v).copied().ok_or_else(|| self.stored.missing(v))
    }
}

/// A resolved operator as a value of `catalog::Operator`, with its clauses as values of
/// `catalog::ClauseBody` in clause order.
///
/// Only [`Log::rows`] builds one, from values its codecs store.
#[derive(Clone, Debug)]
pub(super) struct OperatorRow {
    op: Value,
    clauses: Vec<Value>,
}

impl OperatorRow {
    pub(super) fn op(&self) -> &Value {
        &self.op
    }

    pub(super) fn clauses(&self) -> &[Value] {
        &self.clauses
    }
}

/// Returns the hash of the version `source` is at: `h(0)` is 32 zero bytes, and `h(n)` the hash
/// of `h(n - 1)` followed by the encoding of migration `n`'s resolved operators.
///
/// Fail with the diagnostics of the first migration of the log that does not resolve, or the
/// migration model's failure on it.
pub fn version_hash(source: &Source) -> Replaying<Hash> {
    chain(source, |_, _, _| {})
}

/// Returns the hash [`version_hash`] returns, giving `each` the version each migration of the
/// log leaves, in order, with its operators and its hash.
pub(super) fn chain(
    source: &Source,
    mut each: impl FnMut(u64, &[OperatorRow], Hash),
) -> Replaying<Hash> {
    let log = &*LOG;
    let mut h = [0; 32];
    for l in source.log() {
        let ops = log.rows(&source.resolved(l.number())?);
        h = log.chained(h, &ops);
        each(l.number(), &ops, h);
    }
    Ok(h)
}

/// Returns the hash of the version `source` is at, chained over `previous`, the hash of the
/// version before it.
///
/// Fail as [`version_hash`] does on the last migration of the log.
pub(crate) fn chained_last(previous: Hash, source: &Source) -> Replaying<Hash> {
    let log = &*LOG;
    let ops = log.rows(&source.resolved(source.version())?);
    Ok(log.chained(previous, &ops))
}

/// A version whose stored hash is not the one its log chains to.
pub(super) struct Unchained {
    pub(super) version: u64,
    pub(super) stored: Option<Hash>,
    pub(super) chained: Hash,
}

/// Returns each version of the log of `source` whose hash in `stored` is absent or differs from
/// the one [`version_hash`] chains to, with the stored hash and the chained one, in version order,
/// giving `each` the operators of each migration with its version.
///
/// Fail as [`version_hash`] does.
pub(super) fn unchained(
    source: &Source,
    stored: &BTreeMap<u64, Hash>,
    mut each: impl FnMut(u64, &[OperatorRow]),
) -> Replaying<Vec<Unchained>> {
    let mut out = Vec::new();
    chain(source, |v, ops, h| {
        each(v, ops);
        let s = stored.get(&v).copied();
        if s != Some(h) {
            out.push(Unchained {
                version: v,
                stored: s,
                chained: h,
            });
        }
    })?;
    Ok(out)
}

/// Returns the hash of the version after one whose hash is `previous`, migrated by `ops`.
#[cfg(any(test, feature = "testing"))]
pub fn chained(schema: &Schema, previous: Hash, ops: &[ResolvedOp]) -> Hash {
    let log = Log::new(schema);
    log.chained(previous, &log.rows(ops))
}

/// Returns the resolved operators of migration `number` of `source` in ordinal order.
///
/// Panics:
/// - The migration does not resolve.
#[cfg(test)]
pub(super) fn operators(log: &Log, source: &Source, number: u64) -> Vec<OperatorRow> {
    let ops = source
        .resolved(number)
        .unwrap_or_else(|ds| panic!("logged migration {number} resolves: {ds:?}"));
    log.rows(&ops)
}

/// The codecs of the rows of `migration_ops` and `migration_clauses`.
pub(super) struct Log {
    ops: Codec<MigrationOpRow>,
    clauses: Codec<OpClauseRow>,
}

/// The codecs over every schema, each of which holds the engine's declarations first and alike.
pub(super) static LOG: LazyLock<Log> = LazyLock::new(|| Log::new(super::engine_declarations()));

impl Log {
    /// Preconditions: no field the codecs encode is of type `ZonedDateTime`, whose encoding the
    /// hash does not define.
    pub(super) fn new(schema: &Schema) -> Log {
        let log = Log {
            ops: Codec::new(schema),
            clauses: Codec::new(schema),
        };
        let op = log.ops.field_type(MIGRATION_OP_OP.field());
        let clause = log.clauses.field_type(OP_CLAUSE_BODY.field());
        assert!(
            !zoned(op) && !zoned(clause),
            "a catalog operator declares no zoned date-time field"
        );
        log
    }

    pub(super) fn ops(&self) -> &Codec<MigrationOpRow> {
        &self.ops
    }

    pub(super) fn clauses(&self) -> &Codec<OpClauseRow> {
        &self.clauses
    }

    /// Returns `ops` as stored values of `catalog::Operator` with their clauses.
    pub(super) fn rows(&self, ops: &[ResolvedOp]) -> Vec<OperatorRow> {
        ops.iter()
            .map(|op| {
                let clauses = op
                    .clauses
                    .iter()
                    .map(|c| self.clauses.stored(OP_CLAUSE_BODY, &clause(c)));
                OperatorRow {
                    op: self.ops.stored(MIGRATION_OP_OP, &operator(&op.op)),
                    clauses: clauses.collect(),
                }
            })
            .collect()
    }

    /// Returns the hash of `previous` followed by the encoding of `ops`.
    pub(super) fn chained(&self, previous: Hash, ops: &[OperatorRow]) -> Hash {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&previous);
        hasher.update(&self.encoded(ops));
        *hasher.finalize().as_bytes()
    }

    /// Returns the encoding of a migration's operators: their count, then each operator, the
    /// count of its clauses and each clause, in the wire value encoding.
    pub(super) fn encoded(&self, ops: &[OperatorRow]) -> Vec<u8> {
        let op_ty = self.ops.field_type(MIGRATION_OP_OP.field());
        let clause_ty = self.clauses.field_type(OP_CLAUSE_BODY.field());
        let mut out = Vec::new();
        put_uvarint(ops.len() as u64, &mut out);
        for OperatorRow { op, clauses } in ops {
            encode(op_ty, op, &mut out);
            put_uvarint(clauses.len() as u64, &mut out);
            for c in clauses {
                encode(clause_ty, c, &mut out);
            }
        }
        out
    }
}

/// Returns whether a value of type `t` can hold a zoned date-time.
fn zoned(t: &FieldType) -> bool {
    match t {
        FieldType::Scalar(s) => *s == Scalar::ZonedDateTime,
        FieldType::Record(ts) => ts.iter().any(zoned),
        FieldType::Sum(cs) => cs.iter().any(|c| c.fields.iter().any(zoned)),
    }
}

fn id(n: u64) -> Nested {
    Nested::int(n)
}

fn text(s: &str) -> Nested {
    Nested::text(s)
}

fn one(p: Payload, f: Field, object: u64) -> Nested {
    Nested::of(p, [(f, id(object))])
}

fn two(p: Payload, f: Field, object: u64, g: Field, t: &str) -> Nested {
    Nested::of(p, [(f, id(object)), (g, text(t))])
}

/// Returns `op` as a value of `catalog::Operator`.
fn operator(op: &Resolved) -> Nested {
    match op {
        Resolved::AddModule { module } => {
            Nested::of(o::ADD_MODULE, [(o::ADD_MODULE_MODULE, text(module))])
        }
        Resolved::DropModule { module } => {
            Nested::of(o::DROP_MODULE, [(o::DROP_MODULE_MODULE, text(module))])
        }
        Resolved::AddType { sum, decl } => {
            two(o::ADD_TYPE, o::ADD_TYPE_SUM, *sum, o::ADD_TYPE_DECL, decl)
        }
        Resolved::DropType { sum } => one(o::DROP_TYPE, o::DROP_TYPE_SUM, *sum),
        Resolved::RenameType { sum, name } => two(
            o::RENAME_TYPE,
            o::RENAME_TYPE_SUM,
            *sum,
            o::RENAME_TYPE_NAME,
            name,
        ),
        Resolved::AddRelation { relation: r, decl } => two(
            o::ADD_RELATION,
            o::ADD_RELATION_RELATION,
            *r,
            o::ADD_RELATION_DECL,
            decl,
        ),
        Resolved::DropRelation { relation: r } => {
            one(o::DROP_RELATION, o::DROP_RELATION_RELATION, *r)
        }
        Resolved::RenameRelation { relation: r, name } => two(
            o::RENAME_RELATION,
            o::RENAME_RELATION_RELATION,
            *r,
            o::RENAME_RELATION_NAME,
            name,
        ),
        Resolved::AddSet {
            set,
            relation,
            name,
        } => Nested::of(
            o::ADD_SET,
            [
                (o::ADD_SET_SET, id(*set)),
                (o::ADD_SET_RELATION, id(*relation)),
                (o::ADD_SET_NAME, text(name)),
            ],
        ),
        Resolved::DropSet { set } => one(o::DROP_SET, o::DROP_SET_SET, *set),
        Resolved::RenameSet { set, name } => two(
            o::RENAME_SET,
            o::RENAME_SET_SET,
            *set,
            o::RENAME_SET_NAME,
            name,
        ),
        Resolved::AddUnique {
            index,
            relation,
            fields,
        } => Nested::of(
            o::ADD_UNIQUE,
            [
                (o::ADD_UNIQUE_INDEX, id(*index)),
                (o::ADD_UNIQUE_RELATION, id(*relation)),
                (o::ADD_UNIQUE_FIELDS, text(fields)),
            ],
        ),
        Resolved::AddIndex {
            index,
            relation,
            interval,
            fields,
        } => Nested::of(
            o::ADD_INDEX,
            [
                (o::ADD_INDEX_INDEX, id(*index)),
                (o::ADD_INDEX_RELATION, id(*relation)),
                (o::ADD_INDEX_INTERVAL, flag(*interval)),
                (o::ADD_INDEX_FIELDS, text(fields)),
            ],
        ),
        Resolved::DropUnique { index } => one(o::DROP_UNIQUE, o::DROP_UNIQUE_INDEX, *index),
        Resolved::DropIndex { index } => one(o::DROP_INDEX, o::DROP_INDEX_INDEX, *index),
        Resolved::Rekey {
            relation,
            key,
            fields,
        } => Nested::of(
            o::REKEY,
            [
                (o::REKEY_RELATION, id(*relation)),
                (o::REKEY_KEY, id(*key)),
                (o::REKEY_FIELDS, text(fields)),
            ],
        ),
        Resolved::Body(op) => body_operator(op),
        Resolved::Ctor(op) => ctor_operator(op),
        Resolved::Field(op) => field_operator(op),
        Resolved::Revert { migration } => one(o::REVERT, o::REVERT_MIGRATION, *migration),
        Resolved::Grant {
            privilege,
            target,
            grantee,
            grant_option,
        } => Nested::of(
            o::GRANT,
            [
                (o::GRANT_PRIVILEGE, text(privilege)),
                (o::GRANT_TARGET, optional(Some(target))),
                (o::GRANT_GRANTEE, text(grantee)),
                (o::GRANT_GRANT_OPTION, flag(*grant_option)),
            ],
        ),
        Resolved::Revoke {
            privilege,
            target,
            grantee,
        } => Nested::of(
            o::REVOKE,
            [
                (o::REVOKE_PRIVILEGE, text(privilege)),
                (o::REVOKE_TARGET, optional(Some(target))),
                (o::REVOKE_GRANTEE, text(grantee)),
            ],
        ),
        Resolved::Install {
            module,
            version,
            package,
        } => Nested::of(
            o::INSTALL,
            [
                (o::INSTALL_MODULE, text(module)),
                (o::INSTALL_VERSION, text(version)),
                (o::INSTALL_PACKAGE, hashed(package)),
            ],
        ),
        Resolved::Uninstall { module } => {
            Nested::of(o::UNINSTALL, [(o::UNINSTALL_MODULE, text(module))])
        }
        Resolved::AdoptTzdb { release, data } => Nested::of(
            o::ADOPT_TZDB,
            [
                (o::ADOPT_TZDB_RELEASE, text(release)),
                (o::ADOPT_TZDB_DATA, hashed(data)),
            ],
        ),
        Resolved::Script { write } => Nested::of(o::SCRIPT, [(o::SCRIPT_WRITE, text(write))]),
    }
}

fn body_operator(op: &ResolvedBody) -> Nested {
    match op {
        ResolvedBody::DefineFn { function: f, decl } => two(
            o::DEFINE_FN,
            o::DEFINE_FN_FUNCTION,
            *f,
            o::DEFINE_FN_DECL,
            decl,
        ),
        ResolvedBody::RedefineFn { function: f, decl } => two(
            o::REDEFINE_FN,
            o::REDEFINE_FN_FUNCTION,
            *f,
            o::REDEFINE_FN_DECL,
            decl,
        ),
        ResolvedBody::DropFn { function: f } => one(o::DROP_FN, o::DROP_FN_FUNCTION, *f),
        ResolvedBody::DefineAggregate { function: f, decl } => two(
            o::DEFINE_AGGREGATE,
            o::DEFINE_AGGREGATE_FUNCTION,
            *f,
            o::DEFINE_AGGREGATE_DECL,
            decl,
        ),
        ResolvedBody::DropAggregate { function: f } => {
            one(o::DROP_AGGREGATE, o::DROP_AGGREGATE_FUNCTION, *f)
        }
        ResolvedBody::AddConstraint {
            constraint: c,
            body,
        } => two(
            o::ADD_CONSTRAINT,
            o::ADD_CONSTRAINT_CONSTRAINT,
            *c,
            o::ADD_CONSTRAINT_BODY,
            body,
        ),
        ResolvedBody::DropConstraint { constraint: c } => {
            one(o::DROP_CONSTRAINT, o::DROP_CONSTRAINT_CONSTRAINT, *c)
        }
        ResolvedBody::AddCheck {
            constraint: c,
            body,
        } => two(
            o::ADD_CHECK,
            o::ADD_CHECK_CONSTRAINT,
            *c,
            o::ADD_CHECK_BODY,
            body,
        ),
        ResolvedBody::DropCheck { constraint: c } => {
            one(o::DROP_CHECK, o::DROP_CHECK_CONSTRAINT, *c)
        }
        ResolvedBody::DeprecateRule { constraint: c } => {
            one(o::DEPRECATE_RULE, o::DEPRECATE_RULE_CONSTRAINT, *c)
        }
        ResolvedBody::EnableRule { constraint: c } => {
            one(o::ENABLE_RULE, o::ENABLE_RULE_CONSTRAINT, *c)
        }
        ResolvedBody::Store {
            view,
            function,
            decl,
        } => Nested::of(
            o::STORE,
            [
                (o::STORE_VIEW, id(*view)),
                (o::STORE_FUNCTION, id(*function)),
                (o::STORE_DECL, text(decl)),
            ],
        ),
        ResolvedBody::Unstore { view } => one(o::UNSTORE, o::UNSTORE_VIEW, *view),
    }
}

fn ctor_operator(op: &ResolvedCtor) -> Nested {
    match op {
        ResolvedCtor::Add {
            ctor,
            sum: of,
            decl,
            place,
        } => Nested::of(
            o::ADD_CONSTRUCTOR,
            [
                (o::ADD_CONSTRUCTOR_CTOR, id(*ctor)),
                (o::ADD_CONSTRUCTOR_SUM, id(*of)),
                (o::ADD_CONSTRUCTOR_DECL, text(decl)),
                (o::ADD_CONSTRUCTOR_PLACE, placed(place)),
            ],
        ),
        ResolvedCtor::Remove { ctor } => {
            one(o::REMOVE_CONSTRUCTOR, o::REMOVE_CONSTRUCTOR_CTOR, *ctor)
        }
        ResolvedCtor::Rename { ctor, name } => two(
            o::RENAME_CONSTRUCTOR,
            o::RENAME_CONSTRUCTOR_CTOR,
            *ctor,
            o::RENAME_CONSTRUCTOR_NAME,
            name,
        ),
        ResolvedCtor::Enable { target: t } => {
            Nested::of(o::ENABLE, [(o::ENABLE_TARGET, target(t))])
        }
        ResolvedCtor::Disable { target: t } => {
            Nested::of(o::DISABLE, [(o::DISABLE_TARGET, target(t))])
        }
        ResolvedCtor::Deprecate { target: t } => {
            Nested::of(o::DEPRECATE, [(o::DEPRECATE_TARGET, target(t))])
        }
        ResolvedCtor::Split {
            ctor,
            decl,
            routing,
        } => Nested::of(
            o::SPLIT,
            [
                (o::SPLIT_CTOR, id(*ctor)),
                (o::SPLIT_DECL, text(decl)),
                (o::SPLIT_ROUTING, text(routing)),
            ],
        ),
        ResolvedCtor::Merge {
            ctor,
            decl,
            routing,
        } => Nested::of(
            o::MERGE,
            [
                (o::MERGE_CTOR, id(*ctor)),
                (o::MERGE_DECL, text(decl)),
                (o::MERGE_ROUTING, optional(routing.as_deref())),
            ],
        ),
        ResolvedCtor::Nest { ctor, decl } => two(o::NEST, o::NEST_CTOR, *ctor, o::NEST_DECL, decl),
        ResolvedCtor::Unnest { ctor } => one(o::UNNEST, o::UNNEST_CTOR, *ctor),
    }
}

fn field_operator(op: &ResolvedField) -> Nested {
    match op {
        ResolvedField::Add {
            field,
            owner,
            decl,
            fill,
        } => Nested::of(
            o::ADD_FIELD,
            [
                (o::ADD_FIELD_FIELD, id(*field)),
                (o::ADD_FIELD_OWNER, id(*owner)),
                (o::ADD_FIELD_DECL, text(decl)),
                (o::ADD_FIELD_FILL, text(fill)),
            ],
        ),
        ResolvedField::Drop { field } => one(o::DROP_FIELD, o::DROP_FIELD_FIELD, *field),
        ResolvedField::Alter { field, action } => two(
            o::ALTER_FIELD,
            o::ALTER_FIELD_FIELD,
            *field,
            o::ALTER_FIELD_ACTION,
            action,
        ),
        ResolvedField::Rename { field, name } => two(
            o::RENAME_FIELD,
            o::RENAME_FIELD_FIELD,
            *field,
            o::RENAME_FIELD_NAME,
            name,
        ),
        ResolvedField::Move {
            field,
            header,
            fill,
        } => Nested::of(
            o::MOVE_FIELD,
            [
                (o::MOVE_FIELD_FIELD, id(*field)),
                (o::MOVE_FIELD_HEADER, flag(*header)),
                (o::MOVE_FIELD_FILL, optional(fill.as_deref())),
            ],
        ),
        ResolvedField::AddDefault {
            default,
            relation,
            field,
            value,
        } => Nested::of(
            o::ADD_DEFAULT,
            [
                (o::ADD_DEFAULT_DEFAULT, id(*default)),
                (o::ADD_DEFAULT_RELATION, id(*relation)),
                (o::ADD_DEFAULT_FIELD, id(*field)),
                (o::ADD_DEFAULT_VALUE, text(value)),
            ],
        ),
        ResolvedField::DropDefault { default } => {
            one(o::DROP_DEFAULT, o::DROP_DEFAULT_DEFAULT, *default)
        }
        ResolvedField::AddComputed {
            computed,
            relation,
            name,
            decl,
        } => Nested::of(
            o::ADD_COMPUTED,
            [
                (o::ADD_COMPUTED_COMPUTED, id(*computed)),
                (o::ADD_COMPUTED_RELATION, id(*relation)),
                (o::ADD_COMPUTED_NAME, text(name)),
                (o::ADD_COMPUTED_DECL, text(decl)),
            ],
        ),
        ResolvedField::RedefineComputed { computed, decl } => two(
            o::REDEFINE_COMPUTED,
            o::REDEFINE_COMPUTED_COMPUTED,
            *computed,
            o::REDEFINE_COMPUTED_DECL,
            decl,
        ),
        ResolvedField::DropComputed { computed } => {
            one(o::DROP_COMPUTED, o::DROP_COMPUTED_COMPUTED, *computed)
        }
    }
}

/// Returns the BLAKE3-256 hash of `data` as a `Bytes` value.
fn hashed(data: &str) -> Nested {
    Nested::Scalar(Value::Bytes(
        blake3::hash(data.as_bytes()).as_bytes().to_vec(),
    ))
}

fn target(t: &Target) -> Nested {
    match t {
        Target::InRelation { relation, ctor } => Nested::of(
            o::IN_RELATION,
            [
                (o::IN_RELATION_RELATION, id(*relation)),
                (o::IN_RELATION_CTOR, id(*ctor)),
            ],
        ),
        Target::OfType { ctor } => one(o::OF_TYPE, o::OF_TYPE_CTOR, *ctor),
    }
}

fn placed(place: &Place) -> Nested {
    match place {
        Place::Last => Nested::of(o::LAST, []),
        Place::Before { ctor } => one(o::BEFORE, o::BEFORE_CTOR, *ctor),
        Place::After { ctor } => one(o::AFTER, o::AFTER_CTOR, *ctor),
    }
}

fn clause(c: &Clause) -> Nested {
    match c {
        Clause::Member { ctor } => one(o::MEMBER, o::MEMBER_CTOR, *ctor),
        Clause::Joins { set } => one(o::JOINS, o::JOINS_SET, *set),
        Clause::Scope { set } => one(o::SCOPE, o::SCOPE_SET, *set),
        Clause::Arm { target, arm } => {
            let target = match target {
                ArmTarget::OfFn { function } => one(o::OF_FN, o::OF_FN_FUNCTION, *function),
                ArmTarget::OfConstraint { constraint } => {
                    one(o::OF_CONSTRAINT, o::OF_CONSTRAINT_CONSTRAINT, *constraint)
                }
                ArmTarget::OfComputed { computed } => {
                    one(o::OF_COMPUTED, o::OF_COMPUTED_COMPUTED, *computed)
                }
            };
            Nested::of(o::ARM, [(o::ARM_TARGET, target), (o::ARM_ARM, text(arm))])
        }
        Clause::Replacement {
            index,
            kind,
            fields,
        } => {
            let kind = match kind {
                IndexKind::Unique => k::INDEX_UNIQUE,
                IndexKind::Plain => k::INDEX_PLAIN,
                IndexKind::Interval => k::INDEX_INTERVAL,
            };
            Nested::of(
                o::REPLACEMENT,
                [
                    (o::REPLACEMENT_INDEX, id(*index)),
                    (o::REPLACEMENT_KIND, Nested::of(nullary(kind), [])),
                    (o::REPLACEMENT_FIELDS, text(fields)),
                ],
            )
        }
        Clause::Carry { field } => one(o::CARRY, o::CARRY_FIELD, *field),
        Clause::Fill { field, fill } => two(o::FILL, o::FILL_FIELD, *field, o::FILL_FILL, fill),
        Clause::Privilege { privilege, target } => Nested::of(
            o::PRIVILEGE,
            [
                (o::PRIVILEGE_PRIVILEGE, text(privilege)),
                (o::PRIVILEGE_TARGET, optional(Some(target))),
            ],
        ),
    }
}

/// Append `v`, a value stored as `t`, in the wire value encoding: a constructor of a sum of two
/// or more constructors tagged by its catalog id.
fn encode(t: &FieldType, v: &Value, out: &mut Vec<u8>) {
    match (t, v) {
        (FieldType::Scalar(_), v) => scalar(v, out),
        (FieldType::Record(ts), Value::Record(vs)) if ts.len() == vs.len() => {
            for (t, v) in ts.iter().zip(vs) {
                encode(t, v, out);
            }
        }
        (FieldType::Sum(cs), Value::Sum { ctor, fields }) => {
            let c = cs
                .get(*ctor as usize)
                .unwrap_or_else(|| panic!("constructor {ctor} of a sum of {}", cs.len()));
            if cs.len() > 1 {
                put_uvarint(u64::from(c.id.get()), out);
            }
            assert_eq!(
                c.fields.len(),
                fields.len(),
                "a sum value gives every field of its constructor"
            );
            for (t, v) in c.fields.iter().zip(fields) {
                encode(t, v, out);
            }
        }
        (t, v) => panic!("{v:?} is a value of {t:?}"),
    }
}

fn bytes(b: &[u8], out: &mut Vec<u8>) {
    put_uvarint(b.len() as u64, out);
    out.extend_from_slice(b);
}

fn scalar(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::I8(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::I16(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::I32(n) | Value::Date(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::I64(n)
        | Value::Instant(n)
        | Value::Time(n)
        | Value::DateTime(n)
        | Value::Duration(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::F32(x) => out.extend_from_slice(&x.get().to_bits().to_le_bytes()),
        Value::F64(x) => out.extend_from_slice(&x.get().to_bits().to_le_bytes()),
        Value::Decimal(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::Text(s) => bytes(s.as_bytes(), out),
        Value::Bytes(b) | Value::SortKey(b) => bytes(b, out),
        Value::Period { months, days } => {
            out.extend_from_slice(&months.to_le_bytes());
            out.extend_from_slice(&days.to_le_bytes());
        }
        Value::ZonedDateTime { .. } => panic!("a catalog operator holds no zoned date-time"),
        Value::Record(_) | Value::Sum { .. } => panic!("{v:?} is a value of a scalar field type"),
    }
}

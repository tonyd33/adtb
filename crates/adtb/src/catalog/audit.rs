//! The codec of `catalog::audit`, and the `SchemaOp` and `Commit` rows a migration writes to it.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use adtb_lang::ids::{CatCtorId, CatFieldId, CatRelId, engine_ctor as k, held_id};
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;
use adtb_store::storage::Stamp;

use crate::exec::{self, Val};
use crate::key::Value;
use crate::runtime::Runtime;
use crate::sequence::{CounterError, Sequences};

use super::hosts::classify;
use super::ids::relation as relation_of;
use super::read::Snapshot;
use super::{
    Broken, Catalog, Codec, Ctor, Decode, Error, Field, Fields, Migrating, Relation, ctor_fields,
    field, micros, relation,
};

/// A row of `catalog::audit`, its codec encoding the rows the engine writes.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct AuditRow {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "only the codec's read-back test reads it; remove it once the engine reads an audit row"
        )
    )]
    seq: i64,
}

/// Declare the list of each event's fields: the header's, then those that hold no value of a row
/// of a user relation, then those that hold one, or a hash of them.
macro_rules! events {
    ($($name:ident $ctor:ident [$($plain:literal)*] [$($held:literal)*])*) => {
        $(const $name: Fields = ctor_fields(
            k::$ctor,
            &["seq", "at", "role", "principal", $($plain,)* $($held),*],
        );)*

        const HELD: &[(CatCtorId, &str)] = &[$($((k::$ctor, $held),)*)*];
    };
}

events! {
    LOGIN AUDIT_LOGIN ["source" "listener" "outcome"] []
    GRANT AUDIT_GRANT ["statement"] []
    REGISTER AUDIT_REGISTER ["bundle" "version"] []
    RETIRE AUDIT_RETIRE ["bundle"] []
    SCHEMA_OP AUDIT_SCHEMA_OP ["version"] []
    CALL AUDIT_CALL ["origin" "reason"] ["args" "outcome"]
    DENIED AUDIT_DENIED ["origin"] []
    COMMIT AUDIT_COMMIT ["position" "origin"] ["changes"]
    TRUNCATE AUDIT_TRUNCATE ["through" "reached"] ["digest"]
    EXPORT AUDIT_EXPORT [] ["digest"]
}

/// The ids every schema gives the columns of `catalog::audit` that hold values of rows, or a hash
/// of them.
pub(crate) static HOLDING_ROWS: LazyLock<BTreeSet<CatFieldId>> = LazyLock::new(|| {
    let schema = super::engine_declarations();
    let id = |&(ctor, name)| {
        let c = schema.ids().ctor_of(ctor)?;
        schema
            .ids()
            .field_id(schema.ty(c.def()).field(Some(c), name)?)
    };
    HELD.iter().map(|of| held_id(id(of))).collect()
});

/// The `seq`, `at`, `role` and `principal` fields of one audit constructor's list of fields.
#[derive(Clone, Copy)]
pub(crate) struct Head {
    pub(crate) seq: Field,
    pub(crate) at: Field,
    pub(crate) role: Field,
    pub(crate) principal: Field,
}

/// Returns the header fields of `fields`. Fails to compile in a constant when it lists one not.
const fn head(fields: Fields) -> Head {
    Head {
        seq: field(fields, "seq"),
        at: field(fields, "at"),
        role: field(fields, "role"),
        principal: field(fields, "principal"),
    }
}

pub(crate) const LOGIN_HEAD: Head = head(LOGIN);
pub(crate) const GRANT_HEAD: Head = head(GRANT);
pub(crate) const REGISTER_HEAD: Head = head(REGISTER);
pub(crate) const RETIRE_HEAD: Head = head(RETIRE);
const SCHEMA_OP_HEAD: Head = head(SCHEMA_OP);
pub(crate) const CALL_HEAD: Head = head(CALL);
pub(crate) const DENIED_HEAD: Head = head(DENIED);
pub(crate) const TRUNCATE_HEAD: Head = head(TRUNCATE);
pub(crate) const EXPORT_HEAD: Head = head(EXPORT);

pub(crate) const LOGIN_SOURCE: Field = field(LOGIN, "source");
pub(crate) const LOGIN_LISTENER: Field = field(LOGIN, "listener");
pub(crate) const LOGIN_OUTCOME: Field = field(LOGIN, "outcome");
pub(crate) const GRANT_STATEMENT: Field = field(GRANT, "statement");
pub(crate) const REGISTER_BUNDLE: Field = field(REGISTER, "bundle");
pub(crate) const REGISTER_VERSION: Field = field(REGISTER, "version");
pub(crate) const RETIRE_BUNDLE: Field = field(RETIRE, "bundle");
pub(crate) const CALL_ORIGIN: Field = field(CALL, "origin");
pub(crate) const CALL_ARGS: Field = field(CALL, "args");
pub(crate) const CALL_OUTCOME: Field = field(CALL, "outcome");
pub(crate) const CALL_REASON: Field = field(CALL, "reason");
pub(crate) const DENIED_ORIGIN: Field = field(DENIED, "origin");
pub(crate) const COMMIT_HEAD: Head = head(COMMIT);
pub(crate) const COMMIT_POSITION: Field = field(COMMIT, "position");
pub(crate) const COMMIT_ORIGIN: Field = field(COMMIT, "origin");
pub(crate) const COMMIT_CHANGES: Field = field(COMMIT, "changes");
pub(crate) const TRUNCATE_THROUGH: Field = field(TRUNCATE, "through");
pub(crate) const TRUNCATE_DIGEST: Field = field(TRUNCATE, "digest");
pub(crate) const TRUNCATE_REACHED: Field = field(TRUNCATE, "reached");
pub(crate) const EXPORT_DIGEST: Field = field(EXPORT, "digest");

/// The codec of `catalog::audit` over every schema, each of which holds the engine's declarations
/// first and alike.
pub(crate) static AUDIT: LazyLock<Codec<AuditRow>> =
    LazyLock::new(|| Codec::new(super::engine_declarations()));

impl Relation for relation::Audit {
    type Row = AuditRow;
}

impl Decode for AuditRow {
    type Relation = relation::Audit;
    const CTORS: &'static [Ctor<AuditRow>] = &[
        Ctor::new(LOGIN, |r| {
            Ok(AuditRow {
                seq: r.int(LOGIN_HEAD.seq)?,
            })
        }),
        Ctor::new(GRANT, |r| {
            Ok(AuditRow {
                seq: r.int(GRANT_HEAD.seq)?,
            })
        }),
        Ctor::new(REGISTER, |r| {
            Ok(AuditRow {
                seq: r.int(REGISTER_HEAD.seq)?,
            })
        }),
        Ctor::new(RETIRE, |r| {
            Ok(AuditRow {
                seq: r.int(RETIRE_HEAD.seq)?,
            })
        }),
        Ctor::new(SCHEMA_OP, |r| {
            Ok(AuditRow {
                seq: r.int(SCHEMA_OP_HEAD.seq)?,
            })
        }),
        Ctor::new(CALL, |r| {
            Ok(AuditRow {
                seq: r.int(CALL_HEAD.seq)?,
            })
        }),
        Ctor::new(DENIED, |r| {
            Ok(AuditRow {
                seq: r.int(DENIED_HEAD.seq)?,
            })
        }),
        Ctor::new(COMMIT, |r| {
            Ok(AuditRow {
                seq: r.int(COMMIT_HEAD.seq)?,
            })
        }),
        Ctor::new(TRUNCATE, |r| {
            Ok(AuditRow {
                seq: r.int(TRUNCATE_HEAD.seq)?,
            })
        }),
        Ctor::new(EXPORT, |r| {
            Ok(AuditRow {
                seq: r.int(EXPORT_HEAD.seq)?,
            })
        }),
    ];
}

const SCHEMA_OP_VERSION: Field = field(SCHEMA_OP, "version");

/// The role that appended a migration to the log and the canonical text of its principal, as the
/// migration's `SchemaOp` rows state them, and the builder of its `Commit` row.
#[derive(Clone, Copy)]
pub(crate) struct Author<'a> {
    pub(crate) role: &'a str,
    pub(crate) principal: &'a str,
    pub(crate) commit: CommitRow<'a>,
    /// The texts of the migrations its open applies after it, in order.
    pub(crate) later: &'a [String],
}

/// A migration's rewrite of the rows of user relations: each row it deletes, of `before`, the
/// schema it migrates from, and each it inserts, of `after`, the schema it produces, with the
/// relation it is a row of.
pub(crate) struct Rewritten<'a> {
    pub(crate) before: &'a Schema,
    pub(crate) deleted: Vec<(RelId, Val)>,
    pub(crate) after: &'a Schema,
    pub(crate) inserted: Vec<(RelId, Val)>,
}

/// What a migration's `Commit` row states beside its change set: its number, the time it is
/// written, and the schema version the migration produces.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Numbered {
    pub(crate) seq: i64,
    pub(crate) at: i64,
    pub(crate) version: i64,
}

/// Returns the `Commit` row of `catalog::audit` of a migration rewriting rows as its first
/// argument states, a row of its `after` schema whose position is all ones, or why it has none.
pub(crate) type CommitRow<'a> = &'a dyn Fn(&Rewritten<'_>, Numbered) -> Result<Val, String>;

impl Codec<AuditRow> {
    /// Returns the position of `SchemaOp` and the stored row numbered `seq`, written at `at`, of
    /// an operator `author` appended producing `version`.
    pub(crate) fn schema_op(
        &self,
        seq: i64,
        at: i64,
        author: Author<'_>,
        version: i64,
    ) -> (u32, Vec<Value>) {
        let head = SCHEMA_OP_HEAD;
        self.encode(
            k::AUDIT_SCHEMA_OP,
            [
                (head.seq, Value::I64(seq)),
                (head.at, Value::Instant(at)),
                (head.role, Value::Text(author.role.to_owned())),
                (head.principal, Value::Text(author.principal.to_owned())),
                (SCHEMA_OP_VERSION, Value::I64(version)),
            ],
        )
    }
}

impl Catalog {
    /// Returns the page of id counters, which numbers the rows of `catalog::audit`, allocating it
    /// when the catalog has none.
    pub(super) fn audit_counters<R: Runtime>(
        &mut self,
        m: &Migrating<'_, R>,
    ) -> Result<Sequences, Error> {
        let page = match self.sequences() {
            Some(page) => page,
            None => {
                let page = self.counter_page(m.pager)?;
                self.sequences = page;
                page
            }
        };
        Ok(Sequences::open(m.pager, page)?)
    }

    /// Returns the next number of a row of `catalog::audit`, drawn from `counters`.
    fn audit_seq<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        counters: &mut Sequences,
    ) -> Result<i64, Error> {
        let relation = AUDIT.relation();
        counters.draw(m.pager, relation.0, 1).map_err(|e| match e {
            CounterError::Exhausted => Error::Refused(vec![
                "the sequence numbers of catalog::audit are spent".to_owned(),
            ]),
            e @ (CounterError::Page(_) | CounterError::Index(_) | CounterError::Full(_)) => {
                e.into()
            }
        })
    }

    /// Write, as `m.x`, the `Commit` row of a migration from `before`, this catalog's source,
    /// that `author` appended producing this catalog's version, written at `at`, when it rewrites
    /// a row of a user relation, the relations `rewritten` names, its position all ones. Returns
    /// its `seq` and the stamp of its position, `None` when it rewrites no such row.
    ///
    /// Precondition: this catalog holds what the migration wrote, readable at `m`'s snapshot
    /// with its writes, and `before` holds the rows before it.
    pub(super) fn record_commit<R: Runtime>(
        &mut self,
        m: &Migrating<'_, R>,
        counters: &mut Sequences,
        before: &Catalog,
        rewritten: &BTreeSet<CatRelId>,
        author: Author<'_>,
        at: i64,
    ) -> Result<Option<(i64, Stamp)>, Error> {
        let deleted = before.user_rows(&Snapshot::of(m), rewritten)?;
        let inserted = self.user_rows(&Snapshot::writing(m), rewritten)?;
        if deleted.is_empty() && inserted.is_empty() {
            return Ok(None);
        }
        let numbered = Numbered {
            seq: self.audit_seq(m, counters)?,
            at,
            version: i64::try_from(self.source.version())
                .map_err(|_| Error::Refused(vec!["the schema's versions are spent".to_owned()]))?,
        };
        let rewrite = Rewritten {
            before: before.schema(),
            deleted,
            after: self.schema(),
            inserted,
        };
        let row = (author.commit)(&rewrite, numbered).map_err(Broken::MigrationCommit)?;
        let codec = &*AUDIT;
        let (ctor, field) = codec.place(COMMIT_POSITION);
        let Val::Ctor(c, fields) = &row else {
            return Err(
                Broken::MigrationCommit(format!("the row is no constructor: {row}")).into(),
            );
        };
        if *c != ctor {
            return Err(
                Broken::MigrationCommit(format!("the row is no `Commit` row: {row}")).into(),
            );
        }
        let stored = exec::row(self.schema(), codec.relation(), ctor)
            .iter()
            .zip(fields.iter())
            .map(|((_, t), v)| exec::to_stored(&exec::field_type(self.schema(), t), v))
            .collect::<Result<Vec<Value>, _>>()
            .map_err(|e| classify("a migration's `Commit` row", e, Broken::Converted))?;
        let tid = self.insert_one(m, codec.relation(), ctor, &stored)?;
        let stamp = (self.heap(codec.relation(), ctor).stamp(tid, field)).ok_or_else(|| {
            Broken::MigrationCommit("its heap stores no position in its fixed part".to_owned())
        })?;
        Ok(Some((numbered.seq, stamp)))
    }

    /// Returns each row of the user relations `rewritten` names that `at` sees, with its
    /// relation.
    fn user_rows<R: Runtime>(
        &self,
        at: &Snapshot<'_, R>,
        rewritten: &BTreeSet<CatRelId>,
    ) -> Result<Vec<(RelId, Val)>, Error> {
        let schema = self.schema();
        let mut out = Vec::new();
        for &rid in rewritten {
            let Some(r) = relation_of(schema, rid) else {
                continue;
            };
            if schema.is_engine(r) {
                continue;
            }
            for (c, row) in self.rows(at, r)? {
                let convs = super::row_convs(schema, r, c);
                let fields = exec::from_stored_row(&convs, &row)
                    .map_err(|e| classify("a migrated row", e, Broken::Converted))?;
                out.push((r, Val::ctor(c, fields)));
            }
        }
        Ok(out)
    }

    /// Write, as `m.x`, the audit rows of the migration `author` applied over `before` to give
    /// this catalog, none when it has no author, of `count` operators, which rewrote the relations
    /// `rewritten` names, and their descriptor in the ledger. Returns the stamps of its `Commit`
    /// row, when it writes one, and of its descriptor.
    pub(super) fn record_migration<R: Runtime>(
        &mut self,
        m: &Migrating<'_, R>,
        before: &Catalog,
        rewritten: &BTreeSet<CatRelId>,
        author: Option<Author<'_>>,
        count: usize,
    ) -> Result<Vec<Stamp>, Error> {
        let mut stamps = Vec::new();
        let Some(author) = author else {
            return Ok(stamps);
        };
        let at = micros(m.pager.wall());
        let mut counters = self.audit_counters(m)?;
        let mut seqs = self.record_schema_ops(m, &mut counters, author, at, count)?;
        let commit = self.record_commit(m, &mut counters, before, rewritten, author, at)?;
        if let Some((seq, s)) = commit {
            seqs.push(seq);
            stamps.push(s);
        }
        if !seqs.is_empty() {
            let ledger =
                (self.ledger.as_ref()).ok_or(Broken::Ledger("a migrated catalog holds it"))?;
            stamps.push(ledger.describe(m.pager, m.txns, m.x, &seqs)?);
        }
        Ok(stamps)
    }

    /// Write, as `m.x`, one `SchemaOp` row of `catalog::audit` at `at` for each of the `count`
    /// operators `author` appended producing this catalog's version, each numbered by a draw from
    /// `counters`. Returns the number of each.
    pub(super) fn record_schema_ops<R: Runtime>(
        &mut self,
        m: &Migrating<'_, R>,
        counters: &mut Sequences,
        author: Author<'_>,
        at: i64,
        count: usize,
    ) -> Result<Vec<i64>, Error> {
        let codec = &*AUDIT;
        let version = i64::try_from(self.source.version())
            .map_err(|_| Error::Refused(vec!["the schema's versions are spent".to_owned()]))?;
        let mut seqs = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = self.audit_seq(m, counters)?;
            let (c, row) = codec.schema_op(seq, at, author, version);
            self.insert(m, codec.relation(), c, &row)?;
            seqs.push(seq);
        }
        Ok(seqs)
    }
}

#[cfg(test)]
mod tests {
    use adtb_lang::ids::engine_ctor as k;
    use adtb_lang::schema::Schema;

    use crate::catalog::testing::{Sample, Sampled};
    use crate::key::Value;

    use super::AuditRow;

    impl Sampled for AuditRow {
        fn samples(_: &Schema) -> Vec<Sample<AuditRow>> {
            [
                k::AUDIT_LOGIN,
                k::AUDIT_GRANT,
                k::AUDIT_REGISTER,
                k::AUDIT_RETIRE,
                k::AUDIT_SCHEMA_OP,
                k::AUDIT_CALL,
                k::AUDIT_DENIED,
                k::AUDIT_COMMIT,
                k::AUDIT_TRUNCATE,
                k::AUDIT_EXPORT,
            ]
            .into_iter()
            .zip(11..)
            .map(|(id, seq)| (id, vec![("seq", Value::I64(seq))], AuditRow { seq }))
            .collect()
        }
    }
}

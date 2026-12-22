//! The codec of `catalog::audit`.

use adtb_lang::ids::engine_ctor as k;

use super::{Ctor, Decode, Field, Fields, Relation, ctor_fields, field, relation};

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

const LOGIN: Fields = ctor_fields(
    k::AUDIT_LOGIN,
    &[
        "seq",
        "at",
        "role",
        "principal",
        "source",
        "listener",
        "outcome",
    ],
);
const GRANT: Fields = ctor_fields(
    k::AUDIT_GRANT,
    &["seq", "at", "role", "principal", "statement"],
);
const REGISTER: Fields = ctor_fields(
    k::AUDIT_REGISTER,
    &["seq", "at", "role", "principal", "bundle", "version"],
);
const RETIRE: Fields = ctor_fields(
    k::AUDIT_RETIRE,
    &["seq", "at", "role", "principal", "bundle"],
);
const SCHEMA_OP: Fields = ctor_fields(
    k::AUDIT_SCHEMA_OP,
    &["seq", "at", "role", "principal", "version"],
);
const CALL: Fields = ctor_fields(
    k::AUDIT_CALL,
    &[
        "seq",
        "at",
        "role",
        "principal",
        "origin",
        "args",
        "outcome",
    ],
);
const DENIED: Fields = ctor_fields(
    k::AUDIT_DENIED,
    &["seq", "at", "role", "principal", "origin"],
);
const COMMIT: Fields = ctor_fields(
    k::AUDIT_COMMIT,
    &[
        "seq",
        "at",
        "role",
        "principal",
        "position",
        "origin",
        "changes",
    ],
);
const TRUNCATE: Fields = ctor_fields(
    k::AUDIT_TRUNCATE,
    &["seq", "at", "role", "principal", "through", "digest"],
);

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
const COMMIT_HEAD: Head = head(COMMIT);
const TRUNCATE_HEAD: Head = head(TRUNCATE);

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
pub(crate) const DENIED_ORIGIN: Field = field(DENIED, "origin");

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
    ];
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
            ]
            .into_iter()
            .zip(11..)
            .map(|(id, seq)| (id, vec![("seq", Value::I64(seq))], AuditRow { seq }))
            .collect()
        }
    }
}

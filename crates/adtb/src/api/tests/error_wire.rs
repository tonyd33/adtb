use std::time::Duration;

use adtb_lang::types::{Base, Ty};

use crate::exec::Val;

use super::super::error::{ConflictOn, Error, Limit, RejectReason, Report, RetryReason};
use super::super::{Position, TxnId};

fn i64le(n: i64) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

/// An error is its value of the prelude sum `Error` in the wire value encoding: the
/// constructor's catalog id, the reason's id, then the reason's fields, each nested value with no
/// prefix of its own and the report of `Violated` as `bytes`. Each expected encoding is written
/// by hand from the specified constructor ids and value encoding.
#[test]
fn an_error_encodes_as_its_prelude_value() {
    let report = Report::new(
        Ty::Base(Base::I64),
        vec![Val::Int(1)],
        vec![0x04],
        vec![1, 1, 0, 0, 0, 0, 0, 0, 0],
    );
    let cases: Vec<(Error, Vec<u8>)> = vec![
        (
            Error::Retry {
                reason: RetryReason::Shutdown,
            },
            vec![0x31, 0xe1, 0x03],
        ),
        (
            Error::Retry {
                reason: RetryReason::Overloaded {
                    retry_after: Duration::from_millis(5),
                },
            },
            [vec![0x31, 0x3d], i64le(5000)].concat(),
        ),
        (
            Error::Retry {
                reason: RetryReason::Serialization {
                    txn: TxnId::from_raw(7),
                    on: ConflictOn::Catalog,
                },
            },
            [vec![0x31, 0x3b], i64le(7), b"\x07catalog".to_vec()].concat(),
        ),
        (
            Error::Rejected {
                reason: RejectReason::TooOld {
                    oldest: Position {
                        epoch: 2,
                        lsn: 9,
                        history: 6,
                    },
                },
            },
            [vec![0x32, 0x5d], i64le(2), i64le(9), i64le(6)].concat(),
        ),
        (
            Error::Rejected {
                reason: RejectReason::StatementLimit {
                    limit: Limit::Memory { bytes: 64 },
                },
            },
            [vec![0x32, 0x51, 0xcf, 0x03], i64le(64)].concat(),
        ),
        (
            Error::Rejected {
                reason: RejectReason::Violated {
                    constraint: "m::c".into(),
                    report,
                    redacted: 3,
                },
            },
            [
                vec![
                    0x32, 0x42, 4, b'm', b':', b':', b'c', 10, 0x04, 1, 1, 0, 0, 0, 0, 0, 0, 0,
                ],
                i64le(3),
            ]
            .concat(),
        ),
    ];
    for (error, want) in cases {
        assert_eq!(error.encoded(), Ok(want), "{error:?}");
    }
}

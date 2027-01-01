//! The statement limit and the deadline of each request that takes one, at the ends of their
//! values. Each expected value is the one wire.md and catalog.md state.

use adtb_wire::wire::{Begin, Commit, read_txn};

use super::*;

const INVALID: u64 = 73;
const DEADLINE_EXCEEDED: u64 = 80;

/// The values drawn: the ends, each side of zero, and where microseconds pass the range of an
/// instant in nanoseconds.
const VALUES: [i64; 8] = [
    i64::MIN,
    -(1 << 54),
    -1,
    1 << 52,
    1 << 54,
    1 << 62,
    i64::MAX - 1,
    i64::MAX,
];

/// Send a request of `kind` on `stream` with `limit` and `deadline`. Returns its final message, for
/// a Begin it opens that of its Commit.
fn answer(
    c: &mut Client,
    stream: u32,
    kind: Kind,
    (limit, deadline): (Option<i64>, Option<i64>),
) -> Message {
    let options = CallOptions {
        limit,
        deadline,
        ..CallOptions::default()
    };
    let body = match kind {
        Kind::CallText => text_with("from x in [1] select x", vec![], CREDIT, options),
        Kind::Call => call(1, &[], CREDIT, options),
        _ => {
            let b = Begin {
                limit,
                deadline,
                ..Begin::default()
            };
            b.write()
        }
    };
    c.message(stream, kind, &body);
    if kind != Kind::Begin {
        return until_final(c, stream).1;
    }
    let m = c.next();
    if m.kind != Kind::TxnOpened {
        return m;
    }
    let commit = Commit {
        txn: read_txn(&m.body).expect("an id"),
        request: None,
        durability: None,
    };
    c.message(stream + 1, Kind::Commit, &commit.write());
    until_final(c, stream + 1).1
}

/// Contract: a limit below 0 is refused with `Invalid`, a deadline passed with
/// `DeadlineExceeded`, and a limit or deadline however far stops nothing; whatever the value, the
/// server goes on answering.
#[test]
fn a_time_at_the_ends_of_its_values_is_refused_or_stops_nothing() {
    served(51, 1, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let mut stream = 1;
        for kind in [Kind::CallText, Kind::Call, Kind::Begin] {
            for at in VALUES {
                for time in [(Some(at), None), (None, Some(at))] {
                    let m = answer(&mut c, stream, kind, time);
                    stream += 2;
                    let case = format!("{kind:?} with {time:?}: {m:?}");
                    if at >= 0 {
                        assert_eq!(Kind::End, m.kind, "{case}");
                    } else if time.0.is_some() {
                        assert!(has_detail(&m, REJECTED, INVALID), "{case}");
                    } else {
                        let want = reason(REJECTED, DEADLINE_EXCEEDED, &[]);
                        assert_eq!(want, error_of(&m), "{case}");
                    }
                }
            }
        }
        c.close();
        Vec::new()
    });
}

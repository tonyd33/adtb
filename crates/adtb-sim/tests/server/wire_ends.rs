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

#[derive(Clone, Copy, Debug)]
enum Takes {
    Limit,
    Deadline,
}

#[derive(Clone, Copy, Debug)]
enum By {
    Text,
    Call,
    Begin,
}

/// Returns the options of a call, or of a Begin, whose time `takes` names is `at`.
fn timed(takes: Takes, at: i64) -> (Option<i64>, Option<i64>) {
    match takes {
        Takes::Limit => (Some(at), None),
        Takes::Deadline => (None, Some(at)),
    }
}

/// Send the request `by` on `stream` with `(limit, deadline)`. Returns its final message, for a
/// Begin it opens that of its Commit.
fn answer(
    c: &mut Client,
    stream: u32,
    by: By,
    (limit, deadline): (Option<i64>, Option<i64>),
) -> Message {
    let options = CallOptions {
        limit,
        deadline,
        ..CallOptions::default()
    };
    match by {
        By::Text => {
            let t = CallText {
                text: "from x in [1] select x".into(),
                format: wire::Format::Rows,
                credit: CREDIT,
                params: Vec::new(),
                options,
            };
            c.message(stream, Kind::CallText, &t.write().expect("it encodes"));
        }
        By::Call => c.message(stream, Kind::Call, &call(1, &[], CREDIT, options)),
        By::Begin => {
            let b = Begin {
                limit,
                deadline,
                ..Begin::default()
            };
            c.message(stream, Kind::Begin, &b.write());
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
            return until_final(c, stream + 1).1;
        }
    }
    until_final(c, stream).1
}

/// Contract: a limit below 0 is refused with `Invalid`, a deadline passed with
/// `DeadlineExceeded`, and a limit or deadline however far stops nothing; whatever the value, the
/// server goes on answering.
#[test]
fn a_time_at_the_ends_of_its_values_is_refused_or_stops_nothing() {
    served(51, 1, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let mut stream = 1;
        let (mut refused, mut ran) = (0, 0);
        for takes in [Takes::Limit, Takes::Deadline] {
            for by in [By::Text, By::Call, By::Begin] {
                for at in VALUES {
                    let m = answer(&mut c, stream, by, timed(takes, at));
                    stream += 2;
                    let case = format!("{by:?} with {takes:?} {at}: {m:?}");
                    match (takes, at < 0) {
                        (_, false) => {
                            assert_eq!(Kind::End, m.kind, "{case}");
                            ran += 1;
                        }
                        (Takes::Limit, true) => {
                            assert!(has_detail(&m, REJECTED, INVALID), "{case}");
                            refused += 1;
                        }
                        (Takes::Deadline, true) => {
                            let want = reason(REJECTED, DEADLINE_EXCEEDED, &[]);
                            assert_eq!(want, error_of(&m), "{case}");
                            refused += 1;
                        }
                    }
                }
            }
        }
        assert_eq!((18, 30), (refused, ran), "every value was drawn");
        c.close();
        Vec::new()
    });
}

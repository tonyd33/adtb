//! Interactive transactions over the wire: Begin and its TxnOpened, calls naming a transaction,
//! Commit and Rollback, and the refusals of a transaction unknown, busy or expired. Each expected
//! value is the one wire.md and catalog.md's constructor ids state.

use std::collections::BTreeMap;

use adtb_wire::wire::{Begin, Commit, read_txn};

use super::hostile::{may_cancel, terminate};
use super::stop::served_db;
use super::*;

const DENIED: u64 = 72;
const TRANSACTION_EXPIRED: u64 = 82;
const TRANSACTION_BUSY: u64 = 83;
/// The id of the prelude's `True`.
const TRUE: u64 = 2;
/// The points a Cancel arrives at past its call: in the call's write, then after each step.
const CANCEL_POINTS: u32 = 24;
const CANCEL_STEP: Duration = Duration::from_micros(1);
/// The seeds each running every point, which interleave the call's steps and its Cancel apart.
const CANCEL_SEEDS: std::ops::Range<u64> = 37..41;

/// Returns the id of the transaction a Begin with `b` on `stream` opens.
#[track_caller]
fn begin(c: &mut Client, stream: u32, b: &Begin) -> u64 {
    c.message(stream, Kind::Begin, &b.write());
    let m = c.next();
    assert_eq!(
        (StreamId(stream), Kind::TxnOpened),
        (m.stream, m.kind),
        "{m:?}"
    );
    let id = read_txn(&m.body).expect("TxnOpened holds a transaction id");
    assert!(0 < id && id < 1 << 63, "a positive id below 2^63: {id}");
    id
}

fn inside(txn: u64) -> CallOptions {
    CallOptions {
        txn: Some(txn),
        ..CallOptions::default()
    }
}

fn commit(txn: u64) -> Vec<u8> {
    Commit {
        txn,
        request: None,
        durability: None,
    }
    .write()
}

/// Returns the final message of each of `streams`, taking every message on them until each has
/// one, and the data messages of each.
#[track_caller]
fn finals(c: &mut Client, streams: &[u32]) -> BTreeMap<u32, (Vec<Message>, Message)> {
    let mut data: BTreeMap<u32, Vec<Message>> = BTreeMap::new();
    let mut done = BTreeMap::new();
    while done.len() < streams.len() {
        let m = c.next();
        let id = m.stream.0;
        assert!(streams.contains(&id) && !done.contains_key(&id), "{m:?}");
        if matches!(m.kind, Kind::End | Kind::Error) {
            done.insert(id, (data.remove(&id).unwrap_or_default(), m));
        } else {
            data.entry(id).or_default().push(m);
        }
    }
    done
}

/// Returns the sorted names that `names` answers on `stream` with `options`, and its End.
#[track_caller]
fn names(c: &mut Client, stream: u32, options: CallOptions) -> (Vec<String>, End) {
    c.message(stream, Kind::Call, &call(1, &[], CREDIT, options));
    let (data, last) = until_final(c, stream);
    let mut got: Vec<String> = data
        .iter()
        .flat_map(|m| texts(rows_of(m, &Type::Text)))
        .collect();
    got.sort();
    (got, end_of(&last))
}

/// Returns the encoded prelude `Error` that `body` of `kind` on `stream` is answered with.
#[track_caller]
fn refused(c: &mut Client, stream: u32, kind: Kind, body: &[u8]) -> Vec<u8> {
    c.message(stream, kind, body);
    let (data, last) = until_final(c, stream);
    assert!(data.is_empty(), "{data:?}");
    error_of(&last)
}

#[test]
fn a_transaction_reads_its_own_writes_in_order_and_commit_makes_them_visible() {
    served(30, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let (mut other, _) = ready(rt, addr, bound());
        let t = begin(&mut c, 1, &Begin::default());
        c.message(
            3,
            Kind::Call,
            &call(3, &text_arg("held"), CREDIT, inside(t)),
        );
        c.message(5, Kind::Call, &call(1, &[], CREDIT, inside(t)));
        let got = finals(&mut c, &[3, 5]);
        let (added, add_end) = &got[&3];
        let keys: Vec<Value> = added.iter().flat_map(|m| rows_of(m, &Type::I64)).collect();
        assert_eq!(
            vec![Value::Int(1)],
            keys,
            "the first customer's sequence key"
        );
        let add_end = end_of(add_end);
        assert_eq!(
            (1, None, false),
            (add_end.rows, add_end.commit, add_end.incomplete)
        );
        let (read, _) = &got[&5];
        let read: Vec<String> = read
            .iter()
            .flat_map(|m| texts(rows_of(m, &Type::Text)))
            .collect();
        assert_eq!(
            vec!["held".to_owned()],
            read,
            "the later call reads the earlier's write"
        );
        assert_eq!(
            Vec::<String>::new(),
            names(&mut other, 1, CallOptions::default()).0
        );
        c.message(7, Kind::Commit, &commit(t));
        let end = end_of(&until_final(&mut c, 7).1);
        assert_eq!(
            (0, 1, None, false),
            (end.rows, end.attempts, end.snapshot, end.incomplete)
        );
        assert!(end.commit.is_some(), "Commit answers its position: {end:?}");
        assert_eq!(
            vec!["held".to_owned()],
            names(&mut other, 3, CallOptions::default()).0
        );
        let unknown = reason(REJECTED, UNKNOWN_TRANSACTION, &[]);
        assert_eq!(
            unknown,
            refused(&mut c, 9, Kind::Commit, &commit(t)),
            "a committed one"
        );
        c.close();
        other.close();
        Vec::new()
    });
}

/// Texts of one transaction whose frames arrive together: each is checked against the temp
/// relations the ones before it declared, reads none of their rows under a relation of its own,
/// and is refused in its turn on its own stream.
#[test]
fn texts_sent_in_one_write_are_checked_in_the_order_received() {
    served(38, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, None);
        let t = begin(&mut c, 1, &Begin::default());
        let sent = |stream: u32, text: &str| {
            let call = CallText {
                text: text.into(),
                format: wire::Format::Rows,
                credit: CREDIT,
                params: Vec::new(),
                options: inside(t),
            };
            framed(
                stream,
                Kind::CallText,
                &call.write().expect("the CallText encodes"),
            )
        };
        let batch = [
            sent(3, "temp relation t : { n: I64 }\ninsert t { n: 7 }"),
            sent(
                5,
                "temp relation u : { name: Text }\nfrom r in u select r.name\nfrom r in t select r.n",
            ),
            sent(7, "from r in v select r.n"),
        ];
        c.send(&batch.concat());
        let got = finals(&mut c, &[3, 5, 7]);
        assert_eq!((0, 1), (end_of(&got[&3].1).rows, end_of(&got[&5].1).rows));
        let rows: Vec<&Message> = (got[&5].0.iter())
            .filter(|m| m.kind == Kind::Rows)
            .collect();
        assert_eq!(1, rows.len(), "{rows:?}");
        assert_eq!(vec![Value::Int(7)], rows_of(rows[0], &Type::I64));
        let denied = text_arg("role `web` may not run this text");
        assert_eq!(reason(REJECTED, DENIED, &denied), error_of(&got[&7].1));
        c.send(&sent(
            9,
            "from r in t, s in u select r.n\nfrom r in t select r.n",
        ));
        assert_eq!(
            1,
            end_of(&until_final(&mut c, 9).1).rows,
            "both relations stay"
        );
        c.close();
        Vec::new()
    });
}

#[test]
fn rollback_discards_and_an_ended_unknown_or_foreign_transaction_is_unknown() {
    served(31, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let unknown = reason(REJECTED, UNKNOWN_TRANSACTION, &[]);
        let t = begin(&mut c, 1, &Begin::default());
        c.message(
            3,
            Kind::Call,
            &call(3, &text_arg("gone"), CREDIT, inside(t)),
        );
        end_of(&until_final(&mut c, 3).1);
        c.message(5, Kind::Rollback, &t.to_le_bytes());
        let end = end_of(&until_final(&mut c, 5).1);
        assert_eq!(
            End {
                attempts: 1,
                ..End::default()
            },
            end
        );
        assert_eq!(
            Vec::<String>::new(),
            names(&mut c, 7, CallOptions::default()).0
        );
        let mut stream = 9;
        let mut ask = |c: &mut Client, kind, body: Vec<u8>| {
            stream += 2;
            refused(c, stream - 2, kind, &body)
        };
        for id in [t, 0, 1 << 63, u64::MAX, 7] {
            let call_in = call(1, &[], CREDIT, inside(id));
            assert_eq!(unknown, ask(&mut c, Kind::Call, call_in), "Call in {id:#x}");
            assert_eq!(
                unknown,
                ask(&mut c, Kind::Commit, commit(id)),
                "Commit {id:#x}"
            );
            let rollback = id.to_le_bytes().to_vec();
            assert_eq!(
                unknown,
                ask(&mut c, Kind::Rollback, rollback),
                "Rollback {id:#x}"
            );
        }
        let t = begin(&mut c, stream, &Begin::default());
        let (mut unbound, _) = ready(rt, addr, None);
        let all = "from c in shop::customers select c.name";
        let in_t = CallText {
            text: all.into(),
            format: wire::Format::Rows,
            credit: CREDIT,
            params: Vec::new(),
            options: inside(t),
        };
        let in_t = in_t.write().expect("the CallText encodes");
        assert_eq!(unknown, refused(&mut unbound, 1, Kind::CallText, &in_t));
        assert_eq!(unknown, refused(&mut unbound, 3, Kind::Commit, &commit(t)));
        unbound.close();
        c.message(stream + 2, Kind::Commit, &commit(t));
        let end = end_of(&until_final(&mut c, stream + 2).1);
        assert!(end.commit.is_some(), "its own binding commits it: {end:?}");
        c.close();
        Vec::new()
    });
}

#[test]
fn a_call_in_a_transaction_stating_what_begin_or_commit_states_and_a_bad_begin_are_malformed() {
    served(32, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let t = begin(&mut c, 1, &Begin::default());
        let options = [
            CallOptions {
                retry: Some(1),
                ..inside(t)
            },
            CallOptions {
                after: Some(wire::Position {
                    epoch: 1,
                    lsn: 1,
                    history: 1,
                }),
                ..inside(t)
            },
            CallOptions {
                durability: Some(wire::Durability::Quorum),
                ..inside(t)
            },
            CallOptions {
                request: Some(1),
                ..inside(t)
            },
            CallOptions {
                assert: Some(Vec::new()),
                ..inside(t)
            },
        ];
        let mut stream = 3;
        for o in options {
            let e = refused(&mut c, stream, Kind::Call, &call(1, &[], CREDIT, o.clone()));
            let mut r = Reader::new(&e, LIMITS);
            let head = (r.uvarint(), r.uvarint());
            assert_eq!((Ok(FATAL), Ok(MALFORMED)), head, "{o:?}");
            stream += 2;
        }
        for body in [vec![1], vec![1, 9, 0], vec![2, 1, 0, 1, 0]] {
            let e = refused(&mut c, stream, Kind::Begin, &body);
            assert!(e.starts_with(&reason(FATAL, MALFORMED, &[])), "{body:?}");
            stream += 2;
        }
        assert_eq!(
            Vec::<String>::new(),
            names(&mut c, stream, inside(t)).0,
            "the transaction stays open"
        );
        c.close();
        Vec::new()
    });
}

#[test]
fn a_transaction_busy_on_one_connection_is_refused_on_another_then_continues_there() {
    served(33, 3000, |rt, addr| {
        let (mut a, _) = ready(rt, addr, bound());
        let (mut b, _) = ready(rt, addr, bound());
        let t = begin(&mut a, 1, &Begin::default());
        a.message(3, Kind::Call, &call(1, &[], CREDIT, inside(t)));
        let (data, last) = until_stalled(&mut a, 3);
        assert!(
            !data.is_empty() && last.is_none(),
            "the call stalls on its credit"
        );
        let busy = reason(REJECTED, TRANSACTION_BUSY, &[]);
        let call_in = call(3, &text_arg("b"), CREDIT, inside(t));
        assert_eq!(busy, refused(&mut b, 1, Kind::Call, &call_in));
        assert_eq!(busy, refused(&mut b, 3, Kind::Commit, &commit(t)));
        assert_eq!(busy, refused(&mut b, 5, Kind::Rollback, &t.to_le_bytes()));
        let last = loop {
            a.message(3, Kind::Credit, &(1u32 << 20).to_le_bytes());
            let (_, last) = until_stalled(&mut a, 3);
            if let Some(last) = last {
                break last;
            }
        };
        assert_eq!(3000, end_of(&last).rows);
        b.message(7, Kind::Call, &call_in);
        end_of(&until_final(&mut b, 7).1);
        b.message(9, Kind::Commit, &commit(t));
        assert!(end_of(&until_final(&mut b, 9).1).commit.is_some());
        a.message(
            5,
            Kind::Call,
            &call(2, &text_arg("b"), CREDIT, CallOptions::default()),
        );
        let (data, _) = until_final(&mut a, 5);
        let got: Vec<Value> = data.iter().flat_map(|m| rows_of(m, &Type::Text)).collect();
        assert_eq!(
            vec![Value::Text("b".into())],
            got,
            "the other connection's call committed"
        );
        a.close();
        b.close();
        Vec::new()
    });
}

#[test]
fn a_transaction_outlives_its_connection_and_continues_on_another() {
    served(34, 0, |rt, addr| {
        let (mut a, _) = ready(rt, addr, bound());
        let t = begin(&mut a, 1, &Begin::default());
        a.message(
            3,
            Kind::Call,
            &call(3, &text_arg("kept"), CREDIT, inside(t)),
        );
        end_of(&until_final(&mut a, 3).1);
        a.close();
        let (mut b, _) = ready(rt, addr, bound());
        assert_eq!(vec!["kept".to_owned()], names(&mut b, 1, inside(t)).0);
        b.message(3, Kind::Commit, &commit(t));
        assert!(end_of(&until_final(&mut b, 3).1).commit.is_some());
        assert_eq!(
            vec!["kept".to_owned()],
            names(&mut b, 5, CallOptions::default()).0
        );
        b.close();
        Vec::new()
    });
}

#[test]
fn a_transaction_idle_past_its_limit_answers_transaction_expired() {
    const LIMIT: Duration = Duration::from_millis(50);
    let idle = move |_: &SimRuntime, db: Database<SimRuntime>| {
        let ms = LIMIT.as_millis();
        write(
            &db,
            &format!("set setting IdleLimit = {{ limit: Some {{ value: {ms}ms }} }}"),
        );
        db
    };
    served_to(35, 0, Ending::Shutdown, idle, |rt, addr| {
        let (mut c, r) = ready(rt, addr, bound());
        assert_eq!(Some(LIMIT.as_micros() as i64), r.idle_limit);
        let t = begin(&mut c, 1, &Begin::default());
        assert!(
            c.next_within(LIMIT * 2).is_none(),
            "nothing arrives while it idles"
        );
        let fields = [(LIMIT.as_micros() as i64).to_le_bytes().to_vec(), uv(TRUE)].concat();
        let expired = reason(REJECTED, TRANSACTION_EXPIRED, &fields);
        let call_in = call(1, &[], CREDIT, inside(t));
        assert_eq!(expired, refused(&mut c, 3, Kind::Call, &call_in));
        assert_eq!(expired, refused(&mut c, 5, Kind::Commit, &commit(t)));
        c.close();
        Vec::new()
    });
}

/// Cancel on a Begin, Commit or Rollback stream leaves it to its own reply. A call inside a
/// transaction cancelled while queued behind another answers `Cancelled` and leaves nothing; one
/// cancelled once its statements have ended answers End `incomplete` and keeps its write.
#[test]
fn cancel_leaves_begin_commit_and_rollback_their_replies_and_a_call_inside_its_rule() {
    served(36, 3000, |rt, addr| {
        let (mut c, _) = ready(rt, addr, None);
        c.message(1, Kind::Begin, &Begin::default().write());
        c.message(1, Kind::Cancel, &[]);
        let m = c.next();
        assert_eq!((StreamId(1), Kind::TxnOpened), (m.stream, m.kind), "{m:?}");
        let t = read_txn(&m.body).expect("TxnOpened holds a transaction id");
        let text_in = |text: &str| {
            let call = CallText {
                text: text.into(),
                format: wire::Format::Rows,
                credit: CREDIT,
                params: Vec::new(),
                options: inside(t),
            };
            call.write().expect("the CallText encodes")
        };
        c.message(3, Kind::CallText, &text_in(WRITE_THEN_READ));
        let (data, last) = until_stalled(&mut c, 3);
        assert!(
            !data.is_empty() && last.is_none(),
            "the text stalls on its credit"
        );
        c.message(
            5,
            Kind::CallText,
            &text_in("insert shop::customers { name: \"never\" }"),
        );
        c.message(5, Kind::Cancel, &[]);
        let (_, last) = until_final(&mut c, 5);
        assert_eq!(
            reason(REJECTED, CANCELLED, &[]),
            error_of(&last),
            "the queued call"
        );
        c.message(3, Kind::Cancel, &[]);
        let (_, last) = until_final(&mut c, 3);
        let end = end_of(&last);
        assert_eq!((None, true), (end.commit, end.incomplete), "{end:?}");
        c.message(7, Kind::Commit, &commit(t));
        c.message(7, Kind::Cancel, &[]);
        let end = end_of(&until_final(&mut c, 7).1);
        assert!(
            end.commit.is_some(),
            "the cancelled Commit commits: {end:?}"
        );
        let t = begin(&mut c, 9, &Begin::default());
        c.message(11, Kind::Rollback, &t.to_le_bytes());
        c.message(11, Kind::Cancel, &[]);
        let end = end_of(&until_final(&mut c, 11).1);
        assert_eq!(
            End {
                attempts: 1,
                ..End::default()
            },
            end
        );
        let both = "from c in shop::customers where c.name == \"late\" or c.name == \"never\" \
                    select c.name";
        c.message(13, Kind::CallText, &text(both, Vec::new(), CREDIT));
        let (data, _) = until_final(&mut c, 13);
        let got: Vec<String> = (data[1..].iter())
            .flat_map(|m| texts(rows_of(m, &Type::Text)))
            .collect();
        assert_eq!(
            vec!["late".to_owned()],
            got,
            "only the ended call's write is kept"
        );
        c.close();
        Vec::new()
    });
}

/// A call inside a transaction with Cancel arriving at each point from the same write as the
/// call to past its end answers `Cancelled` and leaves nothing, or answers End and keeps its
/// write; the transaction goes on either way.
#[test]
fn a_call_cancelled_at_any_point_keeps_its_write_only_when_it_ends() {
    let (counted, counts) = std::sync::mpsc::channel();
    let seeds = adtb_testkit::profile::sweep(CANCEL_SEEDS);
    for seed in seeds.clone() {
        let counted = counted.clone();
        served(seed, 0, move |rt, addr| {
            let got = cancelled_at_each_point(rt, addr, seed);
            counted.send(got).expect("the counts are received");
            Vec::new()
        });
    }
    drop(counted);
    let (mut cancelled, mut ended) = ([0, 0], 0);
    for ([first, later], end) in counts {
        cancelled[0] += first;
        cancelled[1] += later;
        ended += end;
    }
    let runs = seeds.end - seeds.start;
    assert!(
        cancelled[0] == runs && cancelled[1] >= 2 && ended >= 2,
        "cancelled in the call's write and in a later one {cancelled:?}, ended {ended}, over \
         seeds {seeds:?}"
    );
}

/// Run a call with Cancel arriving at each point inside a transaction of the server at `addr`,
/// checking each outcome. Returns how many were cancelled with the call's write and after it, and
/// how many ended.
fn cancelled_at_each_point(rt: &SimRuntime, addr: &Addr, seed: u64) -> ([u64; 2], u64) {
    let (mut c, _) = ready(rt, addr, None);
    let t = begin(&mut c, 1, &Begin::default());
    let text_in = |text: &str| {
        let call = CallText {
            text: text.into(),
            format: wire::Format::Rows,
            credit: CREDIT,
            params: Vec::new(),
            options: inside(t),
        };
        call.write().expect("the CallText encodes")
    };
    let (mut cancelled, mut ended) = ([0, 0], 0);
    for at in 0..CANCEL_POINTS {
        let s = 3 + 4 * at;
        let name = format!("at {at}");
        let call = text_in(&format!(
            "insert shop::customers {{ name: \"{name}\" }}\nfrom c in shop::customers select c.name"
        ));
        if at == 0 {
            let mut both = framed(s, Kind::CallText, &call);
            both.extend(framed(s, Kind::Cancel, &[]));
            c.send(&both);
        } else {
            c.message(s, Kind::CallText, &call);
            stop::nap(rt, CANCEL_STEP * (at - 1));
            c.message(s, Kind::Cancel, &[]);
        }
        let (_, last) = until_final(&mut c, s);
        let kept = match last.kind {
            Kind::Error => {
                let got = error_of(&last);
                assert_eq!(reason(REJECTED, CANCELLED, &[]), got, "seed {seed} at {at}");
                cancelled[usize::from(at > 0)] += 1;
                false
            }
            _ => {
                end_of(&last);
                ended += 1;
                true
            }
        };
        let read = format!("from c in shop::customers where c.name == \"{name}\" select c.name");
        c.message(s + 2, Kind::CallText, &text_in(&read));
        let (data, last) = until_final(&mut c, s + 2);
        end_of(&last);
        let got: Vec<String> = (data[1..].iter())
            .flat_map(|m| texts(rows_of(m, &Type::Text)))
            .collect();
        let want = if kept { vec![name] } else { Vec::new() };
        assert_eq!(want, got, "seed {seed} at {at}");
    }
    c.close();
    (cancelled, ended)
}

/// Contract: a terminated session's open transaction is aborted once the call of another session that
/// holds it has run to its end: it is then unknown, and another session writes the row it wrote
/// without a wait for it. A deferrable Begin that waits is answered Terminated.
#[test]
fn a_termination_lets_a_call_of_another_session_end_and_stops_a_begin_that_waits() {
    let update = |name: &str, options: CallOptions| {
        let t = format!("update c in shop::customers set {{ c with name: \"{name}\" }}");
        text_with(&t, Vec::new(), CREDIT, options)
    };
    served_db(55, 1, Ending::Shutdown, may_cancel, move |rt, addr, _| {
        let (mut other, _) = ready(rt, addr, bound());
        let (mut a, of_a) = ready(rt, addr, bound());
        let (mut b, _) = ready(rt, addr, bound());
        let (mut c, of_c) = ready(rt, addr, bound());
        let writer = begin(&mut other, 1, &Begin::default());
        other.message(2, Kind::CallText, &update("back", inside(writer)));
        end_of(&until_final(&mut other, 2).1);
        let t = begin(&mut a, 1, &Begin::default());
        b.message(1, Kind::CallText, &update("lost", inside(t)));
        let deferrable = Begin {
            read_only: true,
            deferrable: true,
            ..Begin::default()
        };
        c.message(1, Kind::Begin, &deferrable.write());
        assert!(c.next_within(PAUSE).is_none(), "it waits for the writers");
        assert!(b.next_within(PAUSE).is_none(), "it waits for the writer");
        terminate(&mut other, 3, &of_a);
        terminate(&mut other, 4, &of_c);
        assert_eq!(reason(REJECTED, 79, &[]), error_of(&c.next()));
        other.message(5, Kind::Rollback, &writer.to_le_bytes());
        end_of(&until_final(&mut other, 5).1);
        end_of(&until_final(&mut b, 1).1);
        let unknown = reason(REJECTED, UNKNOWN_TRANSACTION, &[]);
        assert_eq!(unknown, refused(&mut b, 2, Kind::Commit, &commit(t)));
        other.message(6, Kind::CallText, &update("kept", CallOptions::default()));
        let wrote = other.next_within(Duration::from_millis(100));
        end_of(&wrote.expect("it waits for no transaction"));
        let (read, _) = names(&mut other, 7, CallOptions::default());
        assert_eq!(vec!["kept".to_owned()], read);
        [other, a, b, c].into_iter().for_each(Client::close);
    });
}

//! Result messages larger than the credit left or than a frame, split across frames, and streams
//! that end inside one. Each expected value is the one wire.md states.

use std::collections::BTreeSet;

use adtb_testkit::{Rng, profile};

use super::*;

const DEADLINE_EXCEEDED: u64 = 80;

/// A read of the one text `p`.
const ONE: &str = "from x in [1] select p";
/// A write that commits, then a read of the one text `p`.
const WRITE_ONE: &str = "insert shop::customers { name: \"late\" }\nfrom x in [1] select p";

fn texts_named(all: Vec<(String, String)>) -> Vec<Param> {
    (all.into_iter())
        .map(|(name, value)| Param {
            name,
            ty: Type::Text,
            value: Value::Text(value),
        })
        .collect()
}

pub(super) fn param(value: String) -> Vec<Param> {
    texts_named(vec![("p".into(), value)])
}

/// Returns a client past its Ready that accepts frames of at most `max_frame` bytes.
fn accepting(rt: &SimRuntime, addr: &Addr, max_frame: u32) -> Client {
    let mut c = Client::connect(rt, addr);
    c.greet(&Hello {
        max_frame,
        ..hello(None, "peer", "web")
    });
    assert_eq!(Kind::Ready, c.next().kind);
    c
}

/// What a stream that ran to its final message sent.
struct Ran {
    data: Vec<Message>,
    last: Message,
    /// The kind of each frame that left more of its message to come because the credit ran out,
    /// and because the frame was as large as the client accepts.
    by_credit: Vec<Kind>,
    by_frame: Vec<Kind>,
}

/// Read `stream` to its final message, granting again only what arrived, and only once every byte
/// granted has: `back` cuts each such grant in parts. Check that each frame takes all the credit
/// left at it, the client's largest frame or the rest of its message, whichever is least.
#[track_caller]
fn drained(
    c: &mut Client,
    stream: u32,
    credit: u64,
    max_frame: u32,
    back: &mut dyn FnMut(u64) -> u64,
) -> Ran {
    let begun = c.frames.len();
    let mut grants = VecDeque::from([credit]);
    let (mut granted, mut owed) = (credit, 0);
    let mut data = Vec::new();
    let sent = |c: &Client| -> u64 {
        (c.frames[begun..].iter())
            .filter(|h| matches!(h.kind, Kind::ResultType | Kind::Rows))
            .map(|h| u64::from(h.length))
            .sum()
    };
    let by = c.rt.now() + WAIT;
    let last = loop {
        match c.next_within(PAUSE) {
            Some(m) if matches!(m.kind, Kind::End | Kind::Error) => break m,
            Some(m) => data.push(m),
            None if granted != sent(c) => {
                assert!(c.rt.now() < by, "it stalls only with no credit left");
            }
            None => {
                owed += grants.back().copied().unwrap_or_default();
                let more = back(owed).clamp(1, owed);
                owed -= more;
                granted += more;
                grants.push_back(more);
                let increment = u32::try_from(more).expect("a grant is a u32");
                c.message(stream, Kind::Credit, &increment.to_le_bytes());
            }
        }
    };
    let mut left = 0;
    let (mut by_credit, mut by_frame) = (Vec::new(), Vec::new());
    for h in &c.frames[begun..] {
        assert_eq!(StreamId(stream), h.stream);
        if !matches!(h.kind, Kind::ResultType | Kind::Rows) {
            continue;
        }
        if left == 0 {
            left = grants.pop_front().expect("a frame within the credit");
        }
        let length = u64::from(h.length);
        let most = left.min(u64::from(max_frame));
        assert!(length > 0 && length <= most, "{length} of {most}");
        if h.more {
            assert_eq!(most, length, "a split frame takes all it may");
            by_credit.extend((length == left).then_some(h.kind));
            by_frame.extend((length < left).then_some(h.kind));
        }
        left -= length;
    }
    Ran {
        data,
        last,
        by_credit,
        by_frame,
    }
}

/// Returns the sizes around `at` and one many times it.
fn around(at: u64) -> [u64; 4] {
    [at - 1, at, at + 1, 3 * at + 3]
}

/// The body of a Rows message of one text of `n` bytes.
fn row_size(n: u64) -> u64 {
    1 + varint(n) + n
}

fn varint(n: u64) -> u64 {
    uv(n).len() as u64
}

/// Returns the length of the text whose Rows message of one element has `size` bytes.
fn text_of(size: u64) -> u64 {
    let n = (size - 4..size)
        .find(|n| row_size(*n) == size)
        .expect("a text of that size");
    assert_eq!(size, row_size(n));
    n
}

/// Returns the length of the field name for which the ResultType of an anonymous record of one
/// `I64` has `size` bytes: its kind, empty name and count of one, the name, its type and the flag.
fn name_of(size: u64) -> u64 {
    (size - 8..size)
        .find(|n| 3 + varint(*n) + n + 2 == size)
        .expect("a name for that size")
}

/// The size of the ResultType of a set of texts.
const TEXT_TYPE: u64 = 2;

/// The size of each message that split because the credit ran out, and because the frame was as
/// large as the client accepts.
#[derive(Default)]
struct Split {
    by_credit: BTreeSet<u64>,
    by_frame: BTreeSet<u64>,
}

impl Split {
    /// Note whether the message of `kind` of `size` bytes split in `ran`.
    fn note(&mut self, kind: Kind, size: u64, ran: &Ran) {
        let split = |by: &[Kind]| by.contains(&kind).then_some(size);
        self.by_credit.extend(split(&ran.by_credit));
        self.by_frame.extend(split(&ran.by_frame));
    }
}

/// Ask on `stream` for one text whose Rows message has `size` bytes, and read it whole.
fn row_whole(c: &mut Client, (stream, credit, max_frame): (u32, u64, u32), size: u64) -> Ran {
    let long = "x".repeat(text_of(size) as usize);
    let body = text(ONE, param(long.clone()), credit);
    c.message(stream, Kind::CallText, &body);
    let ran = drained(c, stream, credit, max_frame, &mut |n| n);
    let case = format!("a row of {size}, {credit} credit, frames of {max_frame}");
    assert_eq!(size, ran.data[1].body.len() as u64, "{case}");
    let got: Vec<_> = (ran.data[1..].iter())
        .flat_map(|m| texts(rows_of(m, &Type::Text)))
        .collect();
    assert!(got == [long], "{case}: the row is whole");
    let end = end_of(&ran.last);
    assert_eq!((1, false), (end.rows, end.incomplete), "{case}");
    ran
}

/// Ask on `stream` for a result whose ResultType has `size` bytes, and read it whole.
fn type_whole(c: &mut Client, (stream, credit, max_frame): (u32, u64, u32), size: u64) -> Ran {
    let name = "n".repeat(name_of(size) as usize);
    let read = format!("from x in [1] select {{ {name}: x }}");
    c.message(stream, Kind::CallText, &text(&read, Vec::new(), credit));
    let ran = drained(c, stream, credit, max_frame, &mut |n| n);
    let case = format!("a type of {size}, {credit} credit, frames of {max_frame}");
    let [described, rows] = &ran.data[..] else {
        panic!("{case}: {} messages, then {:?}", ran.data.len(), ran.last);
    };
    assert_eq!(
        (Kind::ResultType, Kind::Rows),
        (described.kind, rows.kind),
        "{case}"
    );
    assert_eq!(size, described.body.len() as u64, "{case}");
    let named = (described.body.windows(name.len())).any(|w| w == name.as_bytes());
    assert!(named, "{case}: the type is whole");
    assert_eq!(1, end_of(&ran.last).rows, "{case}");
    ran
}

type Ask = fn(&mut Client, (u32, u64, u32), u64) -> Ran;

/// Contract: a ResultType or Rows message splits at exactly the credit left or the client's
/// largest frame, whichever is less, and arrives whole for a client that grants back only what
/// it receives.
#[test]
fn a_result_message_of_any_size_splits_at_the_credit_left_and_the_largest_frame() {
    served(41, 0, |rt, addr| {
        let past = |at: u64| BTreeSet::from([at + 1, 3 * at + 3]);
        for max_frame in [1 << 14, 1 << 16] {
            let mut c = accepting(rt, addr, max_frame);
            let mut stream = 0;
            let asks: [(Kind, Ask); 2] = [(Kind::Rows, row_whole), (Kind::ResultType, type_whole)];
            for (kind, ask) in asks {
                let first = match kind {
                    Kind::Rows => CREDIT - TEXT_TYPE,
                    _ => CREDIT,
                };
                let frame = u64::from(max_frame);
                for (credit, at) in [(CREDIT, first), (5 * frame, frame)] {
                    let mut split = Split::default();
                    for size in around(at) {
                        stream += 1;
                        let ran = ask(&mut c, (stream, credit, max_frame), size);
                        split.note(kind, size, &ran);
                    }
                    let got = if credit == CREDIT {
                        split.by_credit
                    } else {
                        split.by_frame
                    };
                    assert_eq!(past(at), got, "{credit} credit, frames of {max_frame}");
                }
            }
            c.close();
        }
        Vec::new()
    });
}

/// What a client whose credit ran out inside a message sees next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Cancel,
    Idle,
    /// The call's deadline passes, before the stream idle limit.
    Deadline,
}

/// Ask for a row of `size` bytes with [`CREDIT`] by `call`, and read until its credit has run out
/// inside that row's message.
#[track_caller]
fn cut_inside(c: &mut Client, stream: u32, call: &str, size: u64, options: CallOptions) {
    let begun = c.frames.len();
    let value = "x".repeat(text_of(size) as usize);
    let body = CallText {
        text: call.into(),
        format: wire::Format::Rows,
        credit: CREDIT,
        params: param(value),
        options,
    };
    c.message(stream, Kind::CallText, &body.write().expect("it encodes"));
    let used = |c: &Client| -> u64 { c.frames[begun..].iter().map(|h| u64::from(h.length)).sum() };
    while used(c) < CREDIT {
        if let Some(m) = c.next_within(Duration::from_micros(100)) {
            assert_eq!(Kind::ResultType, m.kind, "the row does not fit: {m:?}");
        }
    }
    let last = c.frames.last().expect("a frame");
    assert_eq!((Kind::Rows, true, CREDIT), (last.kind, last.more, used(c)));
}

/// Returns whether `last` ends a call whose row was cut: the End of one that committed, of no row
/// and `incomplete`, or the Error `refused` of one that only read.
fn ends_cut(last: &Message, wrote: bool, refused: &[u8]) -> bool {
    if !wrote {
        return error_of(last) == refused;
    }
    let end = end_of(last);
    end.commit.is_some() && end.incomplete && end.rows == 0
}

/// Contract: a stream whose credit ran out inside a message ends at once, with no credit, by the
/// Error of an uncommitted call or the End `incomplete` of a committed one, which counts no row
/// of that message; and the connection serves the next call.
#[test]
fn a_stream_that_ends_inside_a_message_answers_without_credit_and_leaves_its_connection_serving() {
    let limit = (IDLE.as_micros() as i64).to_le_bytes();
    let cuts = [
        (Cut::Cancel, reason(REJECTED, CANCELLED, &[])),
        (Cut::Idle, reason(RETRY, STREAM_IDLE, &limit)),
        (Cut::Deadline, reason(REJECTED, DEADLINE_EXCEEDED, &[])),
    ];
    served(50, 0, move |rt, addr| {
        let (mut c, _) = ready(rt, addr, None);
        let (mut stream, mut written) = (0, 0);
        for (cut, refused) in cuts {
            for size in [CREDIT - TEXT_TYPE + 1, CREDIT, 5 * CREDIT] {
                for wrote in [false, true] {
                    let case = format!("{cut:?}, a row of {size}, wrote {wrote}");
                    let now = rt.wall().duration_since(std::time::UNIX_EPOCH);
                    let now = now.expect("a time past the epoch").as_micros() as i64;
                    let options = CallOptions {
                        deadline: (cut == Cut::Deadline).then_some(now + 20_000),
                        ..CallOptions::default()
                    };
                    let read = if wrote { WRITE_ONE } else { ONE };
                    cut_inside(&mut c, stream + 1, read, size, options);
                    if cut == Cut::Cancel {
                        c.message(stream + 1, Kind::Cancel, &[]);
                    }
                    let (data, last) = until_final(&mut c, stream + 1);
                    assert!(data.is_empty(), "{case}: no row comes whole");
                    assert!(ends_cut(&last, wrote, &refused), "{case}: {last:?}");
                    written += usize::from(wrote);
                    let names = "from c in shop::customers select key c";
                    c.message(stream + 2, Kind::CallText, &text(names, Vec::new(), CREDIT));
                    let (_, last) = until_final(&mut c, stream + 2);
                    let end = end_of(&last);
                    let got = (end.rows, end.incomplete);
                    assert_eq!((written as u64, false), got, "{case}: the next call");
                    stream += 2;
                }
            }
        }
        c.close();
        Vec::new()
    });
}

/// As above for a server that shuts down, whose connections then close.
#[test]
fn a_shutdown_answers_each_stream_it_finds_inside_a_message() {
    served(51, 0, |rt, addr| {
        let main = rt.current();
        let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (rt2, addr, seen) = (rt.clone(), addr.clone(), stalled.clone());
        let t = rt.spawn("client", move || {
            let (mut c, _) = ready(&rt2, &addr, None);
            for (stream, read) in [(1, ONE), (2, WRITE_ONE)] {
                cut_inside(&mut c, stream, read, 2 * CREDIT, CallOptions::default());
            }
            seen.store(true, std::sync::atomic::Ordering::Release);
            rt2.unpark(main);
            for _ in 0..2 {
                let last = c.next();
                let refused = reason(RETRY, SHUTDOWN, &[]);
                let wrote = last.stream == StreamId(2);
                assert!(ends_cut(&last, wrote, &refused), "wrote {wrote}: {last:?}");
            }
            assert!(c.closed_within(WAIT), "the connection closes");
            c.close();
        });
        while !stalled.load(std::sync::atomic::Ordering::Acquire) {
            rt.park();
        }
        vec![t]
    });
}

/// Contract: every result of a text arrives whole and in order for a client that grants back only
/// what it receives, in grants of any size, whatever the sizes of its rows.
#[test]
fn rows_of_every_size_arrive_whole_however_small_the_grants() {
    let mut splits = 0;
    let mut small = 0;
    profile::sweep_until(0..8, &mut |seed| {
        let reached = Arc::new(std::sync::Mutex::new((0, 0)));
        let seen = reached.clone();
        served(seed, 0, move |rt, addr| {
            let mut rng = Rng::new(seed);
            let max_frame = *rng.pick(&[1 << 14, 40_000, 1 << 16]);
            let mut c = accepting(rt, addr, max_frame);
            let sizes = [0, 1, 127, 128, 9_000, 16_380, 16_384, 40_000];
            let rows: Vec<String> = (0..12)
                .map(|i| {
                    let n = *rng.pick(&sizes) + rng.below(3);
                    char::from(b'a' + i).to_string().repeat(n as usize)
                })
                .collect();
            let items: Vec<String> = (0..12)
                .step_by(3)
                .map(|i| format!("from x in [p{i}, p{}, p{}] select x", i + 1, i + 2))
                .collect();
            let params = (rows.iter().enumerate())
                .map(|(i, r)| (format!("p{i}"), r.clone()))
                .collect();
            let body = text(&items.join("\n"), texts_named(params), CREDIT);
            c.message(1, Kind::CallText, &body);
            let mut few = 40;
            let mut back = |owed: u64| {
                if few > 0 && rng.below(2) == 0 {
                    few -= 1;
                    return 1 + rng.below(3);
                }
                owed
            };
            let ran = drained(&mut c, 1, CREDIT, max_frame, &mut back);
            let mut results: Vec<Vec<String>> = Vec::new();
            for m in &ran.data {
                match m.kind {
                    Kind::ResultType => results.push(Vec::new()),
                    _ => (results.last_mut().expect("a ResultType first"))
                        .extend(texts(rows_of(m, &Type::Text))),
                }
            }
            let got: Vec<BTreeSet<String>> = results
                .into_iter()
                .map(|r| r.into_iter().collect())
                .collect();
            let want: Vec<BTreeSet<String>> = rows
                .chunks(3)
                .map(|r| r.iter().cloned().collect())
                .collect();
            assert!(got == want, "seed {seed}: every row is whole");
            let count: usize = want.iter().map(BTreeSet::len).sum();
            let end = end_of(&ran.last);
            assert_eq!(
                (count as u64, false),
                (end.rows, end.incomplete),
                "seed {seed}"
            );
            *seen.lock().expect("unpoisoned") = (ran.by_credit.len(), 40 - few);
            c.close();
            Vec::new()
        });
        let (by_credit, few) = *reached.lock().expect("unpoisoned");
        splits += by_credit;
        small += few;
        splits < 20 || small < 20
    });
    assert!(
        splits >= 20 && small >= 20,
        "{splits} splits, {small} small grants"
    );
}

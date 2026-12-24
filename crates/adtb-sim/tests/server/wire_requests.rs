//! The server against every row of the table of bodies a client may send that break the protocol:
//! the bytes of each kind of message with a body wire.md does not allow it, each answered
//! Malformed as wire.md says. The table's bytes are literal, and the kinds a client sends are
//! those wire.md's table of kinds names.

use std::collections::{BTreeMap, BTreeSet};

use adtb_testkit::profile;
use serde_json::Value as Json;

use super::*;

const TABLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/server/malformed_requests.json"
);
const SPEC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/spec/wire.md");

/// Enough names that a read of them all passes [`CREDIT`].
const MANY: usize = 1500;

/// Where a message of a kind is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// In place of the Hello.
    Hello,
    /// In answer to a SCRAM challenge.
    Scram,
    /// On stream 0 after Ready.
    Zero,
    /// On the stream of a call that waits for credit.
    Open,
    /// On a stream of its own.
    New,
}

impl Phase {
    fn named(name: &str) -> Phase {
        match name {
            "hello" => Phase::Hello,
            "scram" => Phase::Scram,
            "zero" => Phase::Zero,
            "open" => Phase::Open,
            "new" => Phase::New,
            name => panic!("no phase is named {name}"),
        }
    }
}

/// A kind of message a client sends, with a body the server reads, `None` for one it does not
/// serve, and the bodies it must refuse.
struct Row {
    kind: Kind,
    phase: Phase,
    good: Option<Vec<u8>>,
    bad: Vec<(String, Vec<u8>)>,
}

/// Returns each kind wire.md's table says a client sends, by name.
pub(super) fn sent_by_clients() -> BTreeMap<String, Kind> {
    let spec = std::fs::read_to_string(SPEC).expect("wire.md is there");
    let after = spec.split("### 2.4 Message kinds").nth(1);
    let section = after
        .and_then(|s| s.split("### ").next())
        .expect("wire.md states the kinds");
    let mut kinds = BTreeMap::new();
    for line in section.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if let ["", byte, name, "client" | "either", ..] = cells[..] {
            let byte = byte.strip_prefix("0x").expect("a kind in hexadecimal");
            let byte = u8::from_str_radix(byte, 16).expect("a kind in hexadecimal");
            let kind = Kind::try_from(byte).expect("a kind of the protocol");
            assert_eq!(None, kinds.insert(name.to_owned(), kind), "{name} twice");
        }
    }
    profile::assert_reached("a kind a client sends", kinds.len(), 1);
    kinds
}

fn bytes_of(hex: &str) -> Vec<u8> {
    let digits: String = hex.split_whitespace().collect();
    assert!(digits.len().is_multiple_of(2), "whole bytes: {hex}");
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).expect("hexadecimal"))
        .collect()
}

fn table() -> Vec<Row> {
    let text = std::fs::read_to_string(TABLE).expect("the table is there");
    let table: Json = serde_json::from_str(&text).expect("the table is JSON");
    let kinds = sent_by_clients();
    let string = |j: &Json| j.as_str().expect("a string").to_owned();
    let read = |row: &Json| Row {
        kind: kinds[&string(&row["kind"])],
        phase: Phase::named(&string(&row["phase"])),
        good: (!row["good"].is_null()).then(|| bytes_of(&string(&row["good"]))),
        bad: (row["bad"].as_array().expect("an array").iter())
            .map(|b| (string(&b["what"]), bytes_of(&string(&b["body"]))))
            .collect(),
    };
    let rows = table["kinds"].as_array().expect("the table holds kinds");
    rows.iter().map(read).collect()
}

/// Returns whether a connection of `addr` that sends `body` as a message of `kind` in `phase`
/// is answered Malformed, on the stream of the message or, for one on stream 0 or before Ready,
/// on stream 0 before the server closes. Require any other connection served on.
fn refused(
    (rt, addr): (&SimRuntime, &Addr),
    (kind, phase): (Kind, Phase),
    body: &[u8],
    case: &str,
) -> bool {
    let mut c = match phase {
        Phase::Hello | Phase::Scram => Client::connect(rt, addr),
        Phase::Zero | Phase::Open | Phase::New => ready(rt, addr, bound()).0,
    };
    let stream = match phase {
        Phase::Hello => {
            c.send(&PREFACE);
            0
        }
        Phase::Scram => {
            let first = adtb_wire::scram::Client::first(&[7; adtb_wire::scram::NONCE], false).1;
            c.greet(&Hello {
                initial: first,
                ..hello(None, "SCRAM-SHA-256", "web")
            });
            assert_eq!(Kind::AuthChallenge, c.next().kind, "{case}");
            0
        }
        Phase::Zero => 0,
        Phase::Open => {
            let all = call(1, &[], CREDIT, CallOptions::default());
            c.message(1, Kind::Call, &all);
            assert_eq!(Kind::Rows, c.next().kind, "{case}");
            1
        }
        Phase::New => 1,
    };
    c.message(stream, kind, body);
    let error = loop {
        match c.next_within(WAIT) {
            Some(m) if m.kind == Kind::Error => {
                assert_eq!(StreamId(stream), m.stream, "{case}: {m:?}");
                break Some(m);
            }
            Some(m)
                if matches!(
                    m.kind,
                    Kind::Ready | Kind::Pong | Kind::End | Kind::TxnOpened
                ) =>
            {
                break None;
            }
            Some(_) => {}
            None => break None,
        }
    };
    let malformed = error.is_some_and(|m| match phase {
        Phase::Hello | Phase::Scram => {
            let refused = Refused::read(&m.body).expect("a refusal before Ready decodes");
            refused.reason == Refusal::Malformed
        }
        Phase::Zero | Phase::Open | Phase::New => is_malformed(&m),
    });
    if malformed && stream == 0 {
        assert!(c.closed_within(WAIT), "{case}: the connection closes");
    } else if malformed {
        c.message(0, Kind::Ping, &[7; 8]);
        let pong = c.next();
        assert_eq!(Kind::Pong, pong.kind, "{case}: the connection serves on");
    }
    c.close();
    malformed
}

/// Contract: a message whose body does not read as its kind's is answered Malformed, whatever
/// kind a client sends. The body the table gives a kind as good is not, so that each bad one is
/// refused for what it changes.
#[test]
fn a_bad_body_of_every_kind_a_client_sends_is_answered_malformed() {
    let rows = table();
    let named: BTreeSet<u8> = rows.iter().map(|r| r.kind as u8).collect();
    let want: BTreeSet<u8> = sent_by_clients().values().map(|k| *k as u8).collect();
    assert_eq!(want, named, "the table holds each kind a client sends");
    served(210, MANY, move |rt, addr| {
        for row in rows {
            let at = (row.kind, row.phase);
            profile::assert_reached(&format!("a bad {:?}", row.kind), row.bad.len(), 1);
            if let Some(good) = &row.good {
                let case = format!("the good {:?}", row.kind);
                assert!(!refused((rt, addr), at, good, &case), "{case} is refused");
            }
            for (what, body) in &row.bad {
                let case = format!("{:?} with {what}", row.kind);
                assert!(refused((rt, addr), at, body, &case), "{case} is let pass");
            }
        }
        Vec::new()
    });
}

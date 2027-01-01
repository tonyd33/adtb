//! Clients that take no reply, beside a second client whose calls are answered within a stated
//! time.

use adtb_simkit::api::query;

use super::stop::{nap, served_db};
use super::*;

/// How long a call that waits for nothing takes at most, on the simulated clock.
const PROMPT: Duration = Duration::from_millis(100);

/// Streams of two clients that grant all the credit there is and take no byte hold the whole
/// query memory for no longer than the idle limit, and `terminate session` and `cancel call`
/// run and free it before.
#[test]
fn a_client_that_takes_no_bytes_holds_up_another_for_the_idle_limit_or_until_it_is_stopped() {
    let hour = Duration::from_secs(3600);
    for (seed, stop) in [
        (40, None),
        (41, Some("terminate session")),
        (42, Some("cancel call")),
    ] {
        let limit = if stop.is_some() { hour } else { IDLE };
        let prepare = move |db: &Database<SimRuntime>| {
            for c in [adtb::Capability::Cancel, adtb::Capability::Monitor] {
                (db.role_authority().grant_capability("web", c, false)).expect("it grants");
            }
            let long = "x".repeat(2000);
            let text =
                "insert shop::customers from (from c in shop::customers select { name: c.name ++ ";
            write(db, &format!("{text}\"{long}\" }})"));
            let ms = limit.as_millis();
            write(
                db,
                &format!("set setting StreamIdleLimit = {{ limit: {ms}ms }}"),
            );
        };
        served_db(seed, 200, Ending::Shutdown, prepare, move |rt, addr, db| {
            let (mut other, _) = ready(rt, addr, bound());
            let none = call(2, &text_arg("none"), CREDIT, CallOptions::default());
            let every = text("from c in shop::customers select c.name", vec![], 1 << 40);
            let mut silent: Vec<(Client, Ready)> = Vec::new();
            let mut ids = String::new();
            for _ in 0..2 {
                let (mut c, r) = ready(rt, addr, bound());
                for s in 1..=MAX_STREAMS {
                    c.message(s, Kind::CallText, &every);
                }
                nap(rt, IDLE / 4);
                if silent.is_empty() && stop == Some("cancel call") {
                    ids = query(&db, "from c in sys::calls select c.id").join("\n");
                }
                silent.push((c, r));
            }
            other.message(1, Kind::Call, &none);
            if let Some(stop) = stop {
                assert!(
                    other.next_within(PROMPT).is_none(),
                    "{stop}: nothing is free"
                );
                let of = match stop {
                    "cancel call" => format!("sys::{}", ids.lines().next().expect("a call runs")),
                    _ => format!("sys::sessions.key({})", silent[0].1.connection),
                };
                other.message(
                    2,
                    Kind::CallText,
                    &text(&format!("{stop} {of}"), vec![], CREDIT),
                );
                let mut ends = 0;
                while ends < 2 {
                    let m = other.next_within(PROMPT).expect("both are answered");
                    assert_ne!(Kind::Error, m.kind, "{stop} {of}: {m:?}");
                    ends += usize::from(m.kind == Kind::End);
                }
            } else {
                end_of(
                    &other
                        .next_within(limit + PROMPT)
                        .expect("the limit frees memory"),
                );
                let idle = (limit.as_micros() as i64).to_le_bytes();
                for (at, (c, _)) in (3..).zip(&mut silent) {
                    c.message(MAX_STREAMS + 1, Kind::CallText, &every);
                    nap(rt, limit / 4);
                    other.message(at, Kind::Call, &none);
                    end_of(&other.next_within(PROMPT).expect("a new stream holds none"));
                }
                let (c, _) = &mut silent[0];
                let mut idled = 0;
                while idled < MAX_STREAMS {
                    let m = c.next();
                    if m.kind == Kind::Error {
                        assert_eq!(reason(RETRY, STREAM_IDLE, &idle), error_of(&m));
                        idled += 1;
                    }
                }
            }
            other.close();
            silent.into_iter().for_each(|(c, _)| c.close());
        });
    }
}

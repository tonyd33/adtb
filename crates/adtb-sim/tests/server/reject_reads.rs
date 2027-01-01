//! Every field list of a role over a load with `rejects into`: what the load prints holds no value
//! of a field the role may not read, and only a role reading the whole source loads.

use adtb::{Capability, Error, Log, RejectReason, TaskOptions};
use adtb_sim::{Config, Sim};
use adtb_simkit::open::{self, options};
use adtb_testkit::process::run;

use super::server_files::finish;

const SCHEMA: &str = r"module app
add module app
add type Src { id: I64, head: Text } = A { left: Text } | B { right: Text }
add relation srcs : Src key id
add type Out = { n: I64 }
add relation outs : Out key n
";

/// The value of each field of the rows loaded, by its name.
const HELD: [(&str, &str); 4] = [
    ("A.head", "ahead"),
    ("A.left", "aleft"),
    ("B.head", "bhead"),
    ("B.right", "bright"),
];

/// Each source of a load with the constructors whose rows it holds.
const SOURCES: [(&str, &str); 3] = [("srcs", "AB"), ("srcs.A", "A"), ("srcs.B", "B")];

/// What each write of a load ends with before its `rejects into`.
const WRITES: [&str; 2] = ["", " unless conflict on key else update old set new"];

/// Returns the fields of `held`, a set of places in [`HELD`], of constructor `c`.
fn fields(held: u32, c: &str) -> Vec<&'static str> {
    (0..HELD.len())
        .filter(|i| held >> i & 1 == 1)
        .filter_map(|i| HELD[i].0.strip_prefix(c)?.strip_prefix('.'))
        .collect()
}

#[test]
fn a_load_with_rejects_shows_no_role_a_field_it_may_not_read() {
    let mut sim = Sim::new(833, Config::default());
    let (loaded, refused) = run(&mut sim, |rt| {
        let roles = 1u32 << HELD.len();
        let db = open::open(&rt, "rejects.adt", &Log::new([SCHEMA]), &options(2)).expect("open");
        let authority = db.role_authority();
        for held in 0..roles {
            let role = format!("r{held}");
            authority.create_role(&role).expect("the role");
            authority
                .grant_capability(&role, Capability::Adhoc, false)
                .expect("adhoc");
        }
        db.close().expect("close");
        let mut grants = "module app\n".to_owned();
        for held in 0..roles {
            for c in ["A", "B"] {
                let listed = [vec!["id"], fields(held, c)].concat().join(", ");
                grants += &format!("grant read srcs.{c} ({listed}) to r{held}\n");
            }
        }
        let log = Log::new([SCHEMA, grants.as_str()]);
        let db = open::open(&rt, "rejects.adt", &log, &options(2)).expect("open");
        let say = |role: &str, text: &str| {
            let session = db.role_authority().session(role).expect("the session");
            let task = session.submit_text(text, &[], TaskOptions::default())?;
            finish(&rt, &task)
        };
        say(
            "owner",
            "insert srcs.A { id: 1, head: \"ahead\", left: \"aleft\" }\n\
             insert srcs.B { id: 2, head: \"bhead\", right: \"bright\" }",
        )
        .expect("the rows");
        let (mut loaded, mut refused) = (0, 0);
        for held in 0..roles {
            let role = format!("r{held}");
            for (at, (source, ctors)) in SOURCES.into_iter().enumerate() {
                let write = WRITES[(held as usize + at) % WRITES.len()];
                let text = format!(
                    "temp relation o : {{ n: I64 }} key n\n\
                     temp relation j : RejectedRow key (load, line)\n\
                     insert o from (from s in {source} select (if s.id > 0 then reject \"no\" \
                     else {{ n: s.id }})){write} rejects into j\n\
                     from r in j select r.raw"
                );
                let case = format!("{role} holding {held:04b}: `{text}`");
                let of_source = |i: &usize| ctors.contains(&HELD[*i].0[..1]);
                let whole = (0..HELD.len())
                    .filter(of_source)
                    .all(|i| held >> i & 1 == 1);
                match say(&role, &text) {
                    Ok(shown) => {
                        assert!(whole, "{case}: shows {shown:?}");
                        for (i, (_, value)) in HELD.iter().enumerate() {
                            let shows = shown.iter().any(|r| r.contains(value));
                            assert_eq!(of_source(&i), shows, "{case}: {shown:?}");
                        }
                        loaded += 1;
                    }
                    Err(Error::Rejected {
                        reason: RejectReason::Denied { detail },
                    }) => {
                        assert!(!whole, "{case}: refused a role reading all of it");
                        assert_eq!(format!("role `{role}` may not run this text"), detail);
                        refused += 1;
                    }
                    Err(other) => panic!("{case}: {other:?}"),
                }
            }
        }
        db.close().expect("close");
        (loaded, refused)
    });
    assert_eq!((9, 39), (loaded, refused));
}

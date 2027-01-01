//! Contract: a live bundle has no translation to a version that closes a constructor of a value
//! exactly where a transaction of it can store a value of that constructor, and a constructor a
//! delete action stores is not closed.

use std::collections::BTreeSet;

use adtb::Value as Val;
use adtb_lang::signature::{ReplayError, replay, replay_one};
use adtb_lang::translate::{Pinned as Translation, Untranslatable};

use super::*;

const FIRST: &str = "module app
add module app
add type S = Lo | Old
add type N = { a: I64, t: S }
add type X { id: I64, s: S } = A { u: S, n: N } | B { k: S, n: N, u: S, o: Option S }
add relation xs : X key id
add type Y = { id: I64, v: S, s: S }
add relation ys : Y key id
define fn same (s: S) -> S = s
define fn flip (s: S) -> S = match s | Lo -> Old | Old -> Lo
define fn shut (s: S) -> S = Lo
define fn wrap (s: S) -> N = N { a: 1, t: s }
";

const ROWS: [&str; 2] = [
    "insert xs from [A { id: 1, s: Old, u: Old, n: N { a: 1, t: Old } }, A { id: 2, s: Old, u: Lo, n: wrap(Lo) }, B { id: 3, s: Old, k: Lo, n: wrap(Old), u: Old, o: Some { value: Old } }, B { id: 4, s: Lo, k: Lo, n: wrap(Old), u: Lo, o: None }]",
    "insert ys from [Y { id: 1, v: Old, s: Old }, Y { id: 2, v: Lo, s: Old }]",
];

/// The fields of a row of each constructor of `X`.
const FIELDS: [(&str, &[&str]); 2] = [("A", &["n", "s", "u"]), ("B", &["k", "n", "o", "s", "u"])];

/// What the later version adds to `X`, after the constructors that hold it and the field its fill
/// copies, if it cannot give `Old` otherwise. A fill that reads inside the value of a field can.
const ADDED: [&str; 8] = [
    ":",
    "AB s:add field X.w: S fill match\n  | A a -> a.s\n  | B b -> b.s",
    "B:add field X.B.w: S fill Old",
    "B s:add field X.B.w: S fill match\n  | B b -> b.s",
    "AB:add field X.w: S fill Old",
    "A:add field X.A.w: S fill match\n  | A a -> a.n.t",
    "B:add field X.B.w: S fill Lo\nadd default xs.B.w = Old",
    "A u:add field X.A.w: Option S fill match\n  | A a -> Some { value: a.u }",
];

/// Values of `S`. `^` is before one that can store an `Old`, and `~` before one that can where the
/// write does not replace the row it reads. `R` is the row, `P` the field given and `Q` another. The
/// first four of each store none.
const BARE: [&str; 8] = [
    "Lo",
    "shut(s)",
    "flip(Old)",
    "(match same(Lo) | Lo -> Lo | Old -> s)",
    "^Old",
    "^flip(s)",
    "(if c then Lo else ^wrap(s).t)",
    "(match same(s) | Lo -> Lo | Old -> ^s)",
];
const HELD: [&str; 8] = [
    "~R.P",
    "Lo",
    "same(~R.P)",
    "(if c then ~R.P else Lo)",
    "wrap(~R.P).t",
    "^flip(R.P)",
    "(if c then ~R.P else ^R.Q)",
    "(match same(R.Q) | Lo -> ~R.P | Old -> ^s)",
];
const NESTED: [&str; 4] = [
    "N { a: 2, t: T }",
    "wrap(T)",
    "~R.n",
    "N { ~R.n with a: 5 }",
];
const OPTION: [&str; 3] = ["None", "Some { value: T }", "~R.o"];

/// The writes, with the rows and values to draw.
const FORMS: [&str; 8] = [
    "insert xs.NEW",
    "insert xs from (from q in xs.CTOR where q.id == id and (c or q.s == Old) select COPY)",
    "insert ys from (from q in ys where q.id == id select Y { id: q.id + 20, v: OF_Q, s: Lo })",
    "update x in xs.CTOR where x.id == id set ONE",
    "update x in xs where x.id == id set match x | A a -> OF_A | B b -> OF_B",
    "insert xs.HELD unless conflict on key else update old set match old | A a -> OF_A | B b -> OF_B",
    "delete x in xs where x.id == id and x.s == s",
    "update y in ys where y.id == id set Y { y with v: OF_Y }",
];

struct Draw {
    rng: Rng,
    added: &'static str,
    /// Whether to draw no value that can store an `Old`.
    quiet: bool,
}

impl Draw {
    /// Returns a value of field `f` beside row `r`, if there is one.
    fn value(&mut self, r: &str, f: &str) -> String {
        let bare = r.is_empty() || self.quiet && r == "q";
        let most = if self.quiet { 4 } else { 8 };
        let from = match f {
            "n" => &NESTED[..if bare { 2 } else { 4 }],
            "o" => &OPTION[..if bare { 2 } else { 3 }],
            _ if bare || f == "o.value" => &BARE[..most],
            _ => &HELD[..most],
        };
        let text = self.rng.pick(from).replace('R', r).replace('P', f);
        let text = text.replace('Q', if f == "s" { "u" } else { "s" });
        match f {
            "n" => text.replace('T', &self.value(r, "n.t")),
            "o" => text.replace('T', &self.value(r, "o.value")),
            _ => text,
        }
    }

    /// Returns a row of constructor `to` beside row `r` of `of`, every row replaced one of it when
    /// `alone`. An `id` is that of a new row.
    fn row(&mut self, to: usize, r: &str, of: usize, id: &str, alone: bool) -> String {
        let (ctor, fields) = FIELDS[to];
        let with = id.is_empty() && to == of && self.rng.below(2) == 0;
        let one = *self.rng.pick(fields);
        let on = self.added.split(':').next().unwrap();
        let mut old = !on.contains(' ');
        let lead = if with {
            format!("{r} with ")
        } else {
            id.to_owned()
        };
        let mut given = String::new();
        for &f in fields {
            let value = if with && f != one {
                format!("~{r}.{f}")
            } else {
                let value = self.value(if FIELDS[of].1.contains(&f) { r } else { "" }, f);
                given += &format!(", {f}: {value}");
                value
            };
            old |= on.contains(f) && value.contains(['^', '~']);
        }
        let filled = on.contains(ctor) && !(alone && to == of);
        let mark = if filled && old { "!" } else { "" };
        format!("{mark}{ctor} {{ {lead}{} }}", &given[2..])
    }

    fn write(&mut self, form: &str) -> String {
        let [c, to] = [0; 2].map(|_| self.rng.below(2) as usize);
        form.replace("CTOR", FIELDS[c].0)
            .replace("NEW", &self.row(c, "", 0, "id: id + 20, ", false))
            .replace("HELD", &self.row(c, "", 0, "id: id, ", false))
            .replace("COPY", &self.row(to, "q", c, "id: q.id + 20, ", false))
            .replace("OF_Y", &self.value("y", "v"))
            .replace("ONE", &self.row(to, "x", c, "", true))
            .replace("OF_A", &self.row(to, "a", 0, "", false))
            .replace("OF_B", &self.row(c, "b", 1, "", false))
            .replace("OF_Q", &self.value("q", "v"))
    }
}

/// Call each of `writes` on a file of `log` and a bundle of them pinned at version 1, on each row of
/// that version, and roll it back.
fn called(log: [String; 2], hash: &str, writes: &[String]) {
    let head = format!("bundle web-1.0 pins 1 ({hash}) edition \"2026-10\"\nimport app\n");
    let bundle = Registration::bundle(head + &writes.concat());
    let opts = OpenOptions {
        registrations: vec![bundle.expect("a bundle")],
        ..creating()
    };
    let mut sim = Sim::new(0, Config::default());
    migrations::opened(&mut sim, &log[..1], |db| {
        write(db, &ROWS.map(str::to_owned));
    })
    .expect("version 1 opens");
    process(&mut sim, |rt| {
        let db = Database::open_in(rt, "differential.adt", &Log::new(log), &opts);
        let db = db.expect("version 2 opens");
        let web = db.registered("web-1.0").expect("it is served");
        for (n, text) in (1..).zip(writes) {
            for id in 1..5 {
                let bits = id + n;
                let args = [
                    Val::Int(id.into()),
                    Val::tag(bits & 1),
                    Val::tag(bits >> 1 & 1),
                ];
                let mut t = db.begin(&TxnOptions::default()).expect("it begins");
                if let Err(e) = t.call(&web, n, &args, &TxnCallOptions::default()) {
                    panic!("{text}over {args:?}: {e:?}");
                }
                t.rollback().expect("it rolls back");
            }
        }
        close(db);
    });
}

#[test]
fn a_closing_is_refused_exactly_where_a_write_of_a_bundle_can_store_the_value() {
    let mut reached = BTreeSet::new();
    let close = "module app\ndeprecate S.Old\n";
    let pins = [vec![FIRST], vec![FIRST, close]].map(|log| replay(log).expect("the pin replays"));
    let hash = migrations::hex(&adtb::version_hash(&pins[0]).expect("the log resolves"));
    let deep = profile::every_case();
    let seeds: Vec<u64> = match deep {
        true => (0..16).chain(17..24).collect(),
        false => vec![0, 1, 26, 22],
    };
    for seed in seeds {
        // The pin of a seed past 16 has the constructor closed, so a write fails there by what it
        // gives and here by what the version adds.
        let before = seed > 16;
        let source = &pins[usize::from(before)];
        let close = if before { "" } else { "deprecate S.Old" };
        let why = Refused::Untranslatable(Untranslatable {
            operator: (!before).then(|| close.to_owned()),
            reason: "it writes `S.Old`, which is deprecated now".to_owned(),
        });
        let pin = source.check().expect("the pin checks");
        let rng = Rng::new(seed);
        let added = ADDED[seed as usize % ADDED.len()];
        let mut draw = Draw {
            rng,
            added,
            quiet: true,
        };
        let operators = added.split_once(':').unwrap().1;
        let later = format!("module app\n{operators}\n{close}\n");
        let now = replay_one(source, 2, &later).expect("the later version replays");
        let checked = now.check().expect("the later version checks");
        let translation = Translation::new(pin.schema(), source, &checked, &now, false);
        let translation = translation.expect("a map");
        let mut passing = Vec::new();
        for (i, form) in FORMS
            .repeat(if deep { 8 } else { 1 + usize::from(seed == 0) })
            .iter()
            .enumerate()
        {
            draw.quiet = i < FORMS.len();
            let marked = draw.write(form);
            let given = marked.contains('^') || marked.contains("~q");
            let stores = marked.contains('!') || given && !before;
            let text = marked.replace(['^', '~', '!'], "");
            let head = format!("txn w{} (id: I64, c: Bool, s: S) -> I64", passing.len());
            let item = format!("{head} = transact\n  {text}\n  return 0\n");
            let (txn, reads) = pinned::normal(&pin, &item).expect("the text checks");
            let got = translation.query(&txn, &reads).err();
            assert_eq!(stores.then_some(&why), got.as_ref(), "{added} {item}");
            reached.insert((added, stores, before));
            reached.insert((*form, stores, false));
            passing.extend((!stores).then_some(item));
        }
        if !before && (deep || seed == 0) {
            called([FIRST.to_owned(), later], &hash, &passing);
        }
    }
    // Each form and addition drawn both ways, but a delete, which stores nothing.
    assert_eq!(if deep { 45 } else { 23 }, reached.len(), "{reached:?}");
}

#[test]
fn a_constructor_is_closed_unless_a_delete_action_gives_or_defaults_a_field_to_it() {
    for (gives, default, stores) in [
        ("v: Lo", "Old", false),
        ("v: Old", "Lo", true),
        ("", "Lo", false),
        ("", "flip(Lo)", true),
    ] {
        let acting = format!(
            "module app
add module app
add type S = Lo | Old
define fn flip (s: S) -> S = match s | Lo -> Old | Old -> Lo
add type U = {{ id: Key us }}
add relation us : U key id
add type Z {{ id: I64, s: S }} = P {{ of: Key us on delete retag Q {{ {gives} }} }} | Q {{ v: S }}
add relation zs : Z key id
add default zs.Q.v = {default}
"
        );
        let message = "`disable S.Old` is refused: a delete action of `zs` stores it".to_owned();
        let want = stores.then_some(ReplayError::Refused {
            migration: 2,
            message,
        });
        let got = replay([acting.as_str(), "module app\ndisable S.Old\n"]);
        assert_eq!(want, got.err(), "{acting}");
    }
}

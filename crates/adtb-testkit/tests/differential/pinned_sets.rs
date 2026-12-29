//! Contract: a constructor added beside a live bundle leaves its every answer what it was at the
//! pin, and enabling it is refused exactly while a live bundle reads the relation whole or follows
//! a reference whose type at the new version admits it. The members of the sets the references are
//! typed by are drawn, and each constructor added joins others of them; which bundles block is
//! decided from those alone, and the expected rows are those of the same text ad hoc at the pin.
//!
//! One more bundle, which in some seeds hides new constructors, passes keys on inside values and
//! writes them, beside the constructors added; its rows are those the same text writes at the pin.
//!
//! Not drawn: a followed key taken out of a record that holds another, and a parameter typed by a
//! set or list that holds another set whole. Such a key is held to the other too, so an enable may
//! be refused for it though its own type gains nothing.

use adtb_testkit::refused_as;

use super::*;

/// The fields of `Link` that hold a key of `ids`: typed by the set `Fed`, by the set `Oth`, by a
/// list of the members of `Fed` and by the relation.
const FIELDS: [&str; 4] = ["fed", "oth", "listed", "any"];

const CTORS: [&str; 3] = ["Google", "Email", "Pw"];

/// The constructors added, with the sets each joins.
const ADDED: [(&str, &[&str]); 4] = [
    ("Apple", &[]),
    ("Berry", &["Fed"]),
    ("Cherry", &["Oth"]),
    ("Date", &["Fed", "Oth", "Arg"]),
];

struct Sets {
    seed: u64,
    every: &'static [&'static str],
    fed: Vec<&'static str>,
    oth: Vec<&'static str>,
}

/// How a query reads `ids`.
enum Reads {
    Whole,
    /// It follows the keys these fields hold.
    Follows(Vec<&'static str>),
    /// It follows its parameter, a `Key ids.Arg`.
    Given,
}

/// A query of a bundle of its own.
struct Asked {
    /// The declarations before it.
    given: String,
    /// The text that asks the same with no declaration, where there is one.
    pin: &'static str,
    params: &'static str,
    result: &'static str,
    text: String,
    reads: Reads,
}

impl Sets {
    /// Returns the sets of `seed`, each holding `Google`. `Fed` holds every constructor in one of
    /// two seeds and not in the other, and `Oth` what `Fed` does in two of three.
    fn drawn(seed: u64) -> Sets {
        let rng = &mut Rng::new(seed);
        let every = &CTORS[..2 + rng.below(2) as usize];
        let mut proper = || -> Vec<&'static str> {
            let without = 1 + rng.below(every.len() as u64 - 1) as usize;
            let held = every.iter().enumerate().filter(|(i, _)| *i != without);
            held.map(|(_, c)| *c).collect()
        };
        let (fed, other) = (proper(), proper());
        let fed = match seed.is_multiple_of(2) {
            true => every.to_vec(),
            false => fed,
        };
        let oth = if seed % 3 == 2 { other } else { fed.clone() };
        Sets {
            seed,
            every,
            fed,
            oth,
        }
    }

    fn members(&self, field: &str) -> &[&'static str] {
        match field {
            "oth" => &self.oth,
            "any" => self.every,
            _ => &self.fed,
        }
    }

    /// Returns the schema, the addition of every constructor of [`ADDED`] and their enables.
    fn log(&self) -> Vec<String> {
        let types: Vec<String> = (self.every.iter())
            .map(|c| format!("{c} {{ in_{c}: I64 }}"))
            .collect();
        let (types, fed, oth) = (
            types.join(" | "),
            self.fed.join(" | "),
            self.oth.join(" | "),
        );
        let arg = self.every[self.every.len() - 1];
        let mut add = "module app\n".to_owned();
        for (c, sets) in ADDED {
            let sets: Vec<String> = sets.iter().map(|s| format!("ids.{s}")).collect();
            let joins = match sets.is_empty() {
                true => String::new(),
                false => format!("\n  joins {}", sets.join(", ")),
            };
            add += &format!("add constructor Id.{c} {{ in_{c}: I64 }}{joins}\n");
        }
        vec![
            format!(
                "module app
add module app
add type Id {{ id: I64, n: I64 }} = {types}
add relation ids : Id key id
add set Oth of ids = {oth}
add set Fed of ids = {fed}
add set Arg of ids = {arg}
add type Link = {{ id: I64, fed: Key ids.Fed, oth: Key ids.Oth, listed: Key ids.({fed}), any: Key ids, may: Option (Key ids.Fed) }}
add relation links : Link key id
add relation copies : Link key id
add type Box a = {{ id: I64, item: a }}
add relation boxes : Box (Key ids.Fed) key id
add relation crates : Box (Key ids) key id
add relation boxed : Box (Key ids.Fed) key id
"
            ),
            add,
            ADDED.iter().fold("module app\n".to_owned(), |all, (c, _)| {
                format!("{all}enable ids.{c}\n")
            }),
        ]
    }

    /// Returns the insert of a link `id` whose field `f` names the first constructor `of(f)`.
    fn link(id: u64, of: &dyn Fn(&str) -> &'static str) -> String {
        let [fed, oth, listed, any] = FIELDS.map(of);
        format!(
            "insert links from (from f in ids.{fed}, o in ids.{oth}, l in ids.{listed}, a in ids.{any} select {{ id: {id}, fed: key f, oth: key o, listed: key l, any: key a, may: Some {{ value: key f }} }})"
        )
    }

    /// Returns the rows at the pin: one of each constructor and two links.
    fn rows(&self) -> Vec<String> {
        let ids = (1..).zip(self.every);
        ids.map(|(i, c)| format!("insert ids.{c} {{ id: {i}, n: {i}0, in_{c}: {i} }}"))
            .chain([
                Sets::link(1, &|f| self.members(f)[0]),
                Sets::link(2, &|f| self.members(f)[self.members(f).len() - 1]),
                "insert boxes from (from l in links select { id: l.id, item: l.fed })".to_owned(),
                "insert crates from (from l in links select { id: l.id, item: l.any })".to_owned(),
            ])
            .collect()
    }

    /// Returns writes once `added` is enabled, of rows that leave the answer of each query that
    /// does not block the enable: a link names `added` wherever its type admits it.
    fn writes(&self, added: (&'static str, &[&str])) -> Vec<String> {
        let of = |f: &str| match admits(f, added.1) {
            true => added.0,
            false => self.members(f)[0],
        };
        vec![
            format!("insert ids.{0} {{ id: 9, n: 90, in_{0}: 9 }}", added.0),
            Sets::link(9, &of),
            "insert boxes from (from l in links where l.id == 9 select { id: 9, item: l.fed })"
                .to_owned(),
            "insert crates from (from l in links where l.id == 9 select { id: 9, item: l.any })"
                .to_owned(),
        ]
    }

    /// Returns queries that pass a key on inside a value, each with the type of its result: the
    /// first ones, and a sixth of the rest a seed.
    fn passed(&self) -> Vec<(String, String)> {
        let set = |t: &str| format!("Set ({t})");
        let mut out = vec![
            (set("Link"), "from l in links select l".to_owned()),
            (
                set("Key ids.Fed"),
                "from b in boxes select b.item".to_owned(),
            ),
            (
                set("Key ids.Fed"),
                "from l in links select match l.may | Some { value: k } -> k | None -> l.fed"
                    .to_owned(),
            ),
        ];
        if self.fed == self.oth {
            let two = "(from l in links select { i: l.id, k: l.fed }) union (from l in links select { i: l.id, k: l.oth })";
            out.insert(0, (set("{ i: I64, k: Key ids.Fed }"), two.to_owned()));
            out.insert(
                0,
                (
                    set("I64"),
                    format!("fix up = {two} in (from x in up select x.i)"),
                ),
            );
        }
        out.push((
            set("Key ids"),
            "fix up = (from l in links select l.fed) union (from l in links select l.any) union (from k in up select k) in (from k in up select k)".to_owned(),
        ));
        let first = out.len() as u64;
        for f in FIELDS {
            let t = &match f {
                "fed" => "Key ids.Fed".to_owned(),
                "oth" => "Key ids.Oth".to_owned(),
                "listed" => format!("Key ids.({})", self.fed.join(" | ")),
                _ => "Key ids".to_owned(),
            };
            out.extend([
                (set(t), format!("from l in links select l.{f}")),
                (
                    set(&format!("{{ k: {t} }}")),
                    format!("from l in links select {{ k: l.{f} }}"),
                ),
                (
                    set(&format!("Option ({t})")),
                    format!("from l in links select Some {{ value: l.{f} }}"),
                ),
                (
                    set(t),
                    format!(
                        "from l in links select match l.id == 1 | true -> l.{f} | false -> l.{f}"
                    ),
                ),
                (
                    set(&format!("{{ s: Set ({t}) }}")),
                    format!("from l in links select {{ s: (from m in links select m.{f}) }}"),
                ),
                (
                    set(t),
                    format!(
                        "fix up = (from l in links select l.{f}) union (from k in up select k) in (from k in up select k)"
                    ),
                ),
                (
                    set("I64"),
                    format!(
                        "from l in links group l by {{ k: l.{f}, i: l.id }} into g select g.key.i"
                    ),
                ),
                (
                    set("I64"),
                    format!(
                        "from x in (from l in links select {{ i: l.id, k: l.{f} }}) group x by x.i into g select count(y for y in g)"
                    ),
                ),
                (
                    set(&format!("Option ({t})")),
                    format!("[max(l.{f} for l in links)]"),
                ),
            ]);
        }
        let mut at = self.seed..;
        out.retain(|_| {
            let i = at.next().expect("endless");
            i < self.seed + first || i.is_multiple_of(6)
        });
        out
    }

    /// Returns writes into `copies` and `boxed` of keys inside a value, and one that upserts a row
    /// of `ids` by the row it conflicts with.
    fn written(&self) -> Vec<String> {
        let row = |fed: &str, may: &str| {
            format!(
                "insert copies from (from l in links select {{ id: l.id, fed: {fed}, oth: l.oth, listed: l.listed, any: l.any, may: {may} }})"
            )
        };
        let arms: String = (self.every.iter())
            .map(|c| format!(" | {c} x -> update x set {c} {{ x with n: x.n }}"))
            .collect();
        vec![
            row("l.fed", "l.may"),
            row("l.fed", "Some { value: l.fed }"),
            row("(match l.may | Some { value: k } -> k | None -> l.fed)", "None"),
            row("(if l.id == 1 then l.fed else l.fed)", "max(m.fed for m in links)"),
            "insert copies from (from l in links select l)".to_owned(),
            "insert copies from (from i in ids.Fed, l in links where l.id == 1 select { id: i.id, fed: key i, oth: l.oth, listed: l.listed, any: key i, may: Some { value: key i } })".to_owned(),
            "insert boxed from (from l in links select { id: l.id, item: l.fed })".to_owned(),
            "insert boxed from (from b in boxes select { id: b.id, item: b.item })".to_owned(),
            format!(
                "insert ids.Google {{ id: 1, n: 0, in_Google: 0 }} unless conflict on key else match old{arms}"
            ),
        ]
    }

    fn asked(&self) -> Vec<Asked> {
        let follows = |fields: &[&'static str], text: String| Asked {
            given: String::new(),
            pin: "",
            params: "",
            result: "Set I64",
            text,
            reads: Reads::Follows(fields.to_vec()),
        };
        let keys = |f: &str| format!("(from l in links select l.{f})");
        let mut out = vec![
            follows(&[], "from i in ids.Fed select i.n".to_owned()),
            follows(&[], "from i in ids.Fed select (key i).n".to_owned()),
            follows(
                &["fed"],
                "from l in links select match l.may | Some { value: k } -> k.n | None -> 0"
                    .to_owned(),
            ),
            Asked {
                given:
                    "fn mk (l: Link) -> Box (Key ids.Oth) = Box { id: l.id + 50, item: l.oth }\n"
                        .to_owned(),
                pin: "from k in ((from l in links select l.fed) union (from l in links select l.oth)) select k.n",
                ..follows(
                    &["fed", "oth"],
                    "from b in (boxes union (from l in links select mk(l))) select b.item.n"
                        .to_owned(),
                )
            },
            follows(&["any"], "from b in crates select b.item.n".to_owned()),
            Asked {
                reads: Reads::Whole,
                ..follows(&[], "from i in ids where i.n < 90 select i.n".to_owned())
            },
            Asked {
                given: "fn n_of (k: Key ids.Oth) -> I64 = k.n\n".to_owned(),
                pin: "from l in links select l.oth.n",
                ..follows(&["oth"], "from l in links select n_of(l.oth)".to_owned())
            },
            Asked {
                params: "k: Key ids.Arg",
                reads: Reads::Given,
                ..follows(&[], "[k.n]".to_owned())
            },
        ];
        for (i, f) in FIELDS.into_iter().enumerate() {
            let arms: String = (self.members(f).iter())
                .map(|c| format!(" | {c} x -> x.in_{c}"))
                .collect();
            out.extend([
                follows(&[f], format!("from l in links select l.{f}.n")),
                follows(&[f], format!("from l in links select match l.{f}{arms}")),
                follows(&[f], format!("from k in {} select k.n", keys(f))),
                follows(
                    &[f],
                    format!("from l in links group l by l.{f} into g select g.key.n"),
                ),
                Asked {
                    result: "Bool",
                    ..follows(&[], format!("exists l in links where l.{f} == l.{f}"))
                },
            ]);
            for g in FIELDS.into_iter().skip(i + 1) {
                out.push(follows(
                    &[f, g],
                    format!("from k in ({} union {}) select k.n", keys(f), keys(g)),
                ));
                out.push(follows(
                    &[f, g],
                    format!("from l in links select (if l.id == 1 then l.{f} else l.{g}).n"),
                ));
            }
        }
        out
    }
}

/// Returns whether the type of `field` admits a row of a constructor that joins `sets`.
fn admits(field: &str, sets: &[&str]) -> bool {
    match field {
        "fed" => sets.contains(&"Fed"),
        "oth" => sets.contains(&"Oth"),
        "listed" => false,
        _ => true,
    }
}

/// Returns how `asked` blocks the enable of a constructor that joins `sets`.
fn blocks(asked: &Asked, sets: &[&str]) -> Option<&'static str> {
    let follows = match &asked.reads {
        Reads::Whole => return Some("reads ids whole"),
        Reads::Follows(fields) => fields.iter().any(|f| admits(f, sets)),
        Reads::Given => sets.contains(&"Arg"),
    };
    follows.then_some("follows a reference that admits ids.")
}

/// The bundle that asks [`Sets::passed`] and runs [`Sets::written`].
const PASSING: &str = "passes-1.0";

/// Returns the rows of `ids` and those a write put into `copies` and `boxed`, and empties these.
fn copied(db: &Database<SimRuntime>) -> Vec<String> {
    let names = ["ids", "copies", "boxed"].map(str::to_owned);
    let rows = contents(db, &names).unwrap_or_else(|e| panic!("{e}"));
    write(db, &["copies", "boxed"].map(|r| format!("delete r in {r}")));
    rows
}

impl Sets {
    /// Returns the bundle [`PASSING`], pinned at the version of hash `hash`, which hides new
    /// constructors in one of two seeds of each kind of `Fed`.
    fn forms(&self, hash: &str) -> Registration {
        let queries: String = (0..)
            .zip(self.passed())
            .map(|(i, (t, q))| format!("query q{i} () -> {t} =\n  {q}\n"))
            .collect();
        let writes: String = (0..)
            .zip(self.written())
            .map(|(i, w)| format!("txn w{i} () -> I64 = transact\n  {w}\n  return 0\n"))
            .collect();
        let hides = match self.seed % 4 {
            1 | 2 => " hide new constructors",
            _ => "",
        };
        let text = format!(
            "bundle {PASSING} pins 1 ({hash}) edition \"2026-10\"{hides}\nimport app\n{queries}{writes}"
        );
        Registration::bundle(&text).unwrap_or_else(|e| panic!("no bundle: {e:?}\n{text}"))
    }

    /// Returns what each of [`Sets::passed`] and then of [`Sets::written`] gives ad hoc on `db`,
    /// at the pin.
    fn at_the_pin(&self, db: &Database<SimRuntime>) -> Vec<Vec<String>> {
        let ask = |(_, q): (String, String)| {
            ad_hoc(db, &q).unwrap_or_else(|| panic!("`{q}` fails at the pin"))
        };
        let run = |w: String| {
            write(db, &[w]);
            copied(db)
        };
        let mut out: Vec<Vec<String>> = self.passed().into_iter().map(ask).collect();
        out.extend(self.written().into_iter().map(run));
        out
    }

    /// Fail unless [`PASSING`] gives on `db` what `pinned` holds.
    fn passes(&self, db: &Database<SimRuntime>, pinned: &[Vec<String>]) {
        let texts: Vec<String> = (self.passed().into_iter().map(|(_, q)| q))
            .chain(self.written())
            .collect();
        assert_eq!(
            texts.len(),
            pinned.len(),
            "each text has its rows at the pin"
        );
        let bundle = db.registered(PASSING).expect("it is served");
        for (i, (text, want)) in (1..).zip(texts.iter().zip(pinned)) {
            let got = match bundle.call(i, &[], &CallOptions::default()) {
                Ok(Called::Rows(rows)) => rows_of(rows.value).map_err(|e| e.to_string()),
                Ok(Called::Committed(_)) => Ok(copied(db)),
                other => Err(format!("{other:?}")),
            };
            assert_eq!(
                Ok(want),
                got.as_ref(),
                "`{text}` over\n{}",
                self.log().join("\n")
            );
        }
    }
}

#[test]
fn an_added_constructor_changes_no_pinned_answer_and_its_enable_is_refused_for_each_bundle_that_may_meet_it()
 {
    let (mut every, mut same) = (0, 0);
    let (mut blocking, mut free) = (0, 0);
    profile::sweep_until(0..2, &mut |seed| {
        let sets = Sets::drawn(seed);
        let log = sets.log();
        let hash = {
            let source = adtb_lang::signature::replay([log[0].as_str()]).expect("the log replays");
            migrations::hex(&adtb::version_hash(&source).expect("the log resolves"))
        };
        // A seed asks the first six and an eighth of the rest.
        let asked: Vec<Asked> = (sets.asked().into_iter().enumerate())
            .filter(|(i, _)| *i < 6 || (*i as u64 + seed).is_multiple_of(8))
            .map(|(_, a)| a)
            .collect();
        let name = |i: usize| format!("b{i:02}-1.0");
        let bundle = |(i, a): (usize, &Asked)| {
            Registration::bundle(format!(
                "bundle {} pins 1 ({hash}) edition \"2026-10\"\nimport app\n{}query q ({}) -> {} =\n  {}\n",
                name(i), a.given, a.params, a.result, a.text
            ))
            .unwrap_or_else(|e| panic!("seed {seed}: `{}` is no bundle: {e:?}", a.text))
        };
        let opened = |rt: &SimRuntime,
                      log: &[String],
                      beside: &[Registration],
                      kept: &dyn Fn(&Asked) -> bool| {
            let kept = asked.iter().enumerate().filter(|(_, a)| kept(a));
            let options = OpenOptions {
                create: Some(CreateOptions::default()),
                registrations: kept.map(bundle).chain(beside.iter().cloned()).collect(),
                ..OpenOptions::default()
            };
            Database::open_in(
                rt.clone(),
                "differential.adt",
                &Log::new(log.to_vec()),
                &options,
            )
        };
        let answers = |db: &Database<SimRuntime>, i: usize| {
            let bundle = db.registered(&name(i)).expect("it is served");
            match bundle.call(1, &[], &CallOptions::default()) {
                Ok(Called::Rows(rows)) => rows_of(rows.value).map_err(|e| e.to_string()),
                other => Err(format!("{other:?}")),
            }
        };
        let mut sim = Sim::new(seed, Config::default());
        let forms = sets.forms(&hash);
        let (want, pinned): (Vec<Option<Vec<String>>>, Vec<_>) = process(&mut sim, |rt| {
            let db = open(rt, &log[..1]);
            write(&db, &sets.rows());
            let want = (asked.iter())
                .map(|a| {
                    let text = &a.text;
                    let q = if a.pin.is_empty() { text } else { a.pin };
                    a.params.is_empty().then(|| {
                        ad_hoc(&db, q).unwrap_or_else(|| panic!("seed {seed}: `{text}` fails"))
                    })
                })
                .collect();
            let pinned = sets.at_the_pin(&db);
            close(db);
            (want, pinned)
        });
        let held = |db: &Database<SimRuntime>, when: &str, kept: &dyn Fn(&Asked) -> bool| {
            for (i, (a, want)) in asked.iter().zip(&want).enumerate() {
                if let Some(want) = want.as_ref().filter(|_| kept(a)) {
                    let got = answers(db, i);
                    assert_eq!(
                        Ok(want),
                        got.as_ref(),
                        "seed {seed}, {when}: `{}` over\n{}",
                        a.text,
                        log.join("\n")
                    );
                }
            }
        };
        process(&mut sim, |rt| {
            let db = opened(&rt, &log[..2], &[forms], &|_| true)
                .unwrap_or_else(|e| panic!("seed {seed}: {e:?} over\n{}", log.join("\n")));
            held(&db, "once it is added", &|_| true);
            sets.passes(&db, &pinned);
            close(db);
        });
        let refusal: Vec<String> = (ADDED.iter())
            .flat_map(|(c, joined)| {
                let blocked = move |(i, a)| Some((i, blocks(a, joined)?));
                let blocked = asked.iter().enumerate().filter_map(blocked);
                blocked.map(move |(i, how)| (*c, i, how))
            })
            .map(|(c, i, how)| {
                let how = how.replace("ids.", &format!("ids.{c}"));
                format!(
                    "`enable ids.{c}` is refused: bundle {}, pinned at version 1, {how}; a bundle stops blocking only when it is released",
                    name(i)
                )
            })
            .collect();
        let got = process(&mut sim, |rt| match opened(&rt, &log, &[], &|_| true) {
            Ok(_) => Ok(()),
            Err(OpenError::MigrationRefused { version: 3, reason }) => Err(reason),
            Err(e) => panic!("seed {seed}: the open ends otherwise: {e:?}"),
        });
        let operator = "enable ids.Apple".to_owned();
        let stated: Vec<String> = refusal
            .iter()
            .map(|l| format!("`{operator}`: {l}"))
            .collect();
        let expected = Error::Rejected {
            reason: RejectReason::SchemaRefused {
                operator,
                detail: refusal.join("\n"),
            },
        };
        println!("seed {seed}: {blocking} {free} over\n{}", log.join("\n"));
        for (i, a) in asked.iter().enumerate() {
            println!("{}: {}", name(i), a.text);
        }
        refused_as(got, &expected, &stated.join("\n"));
        let added = ADDED[(seed as usize + 1) % ADDED.len()];
        let mut alone = log[..2].to_vec();
        alone.push(format!("module app\nenable ids.{}\n", added.0));
        let unblocked = |a: &Asked| blocks(a, added.1).is_none();
        process(&mut sim, |rt| {
            let db = opened(&rt, &alone, &[], &unblocked)
                .unwrap_or_else(|e| panic!("seed {seed}: the enable is refused: {e:?}"));
            write(&db, &sets.writes(added));
            held(&db, "once one is enabled", &unblocked);
            close(db);
        });
        if sets.fed.len() == sets.every.len() {
            every += asked.len();
        } else if sets.fed == sets.oth {
            same += asked.len();
        }
        blocking += refusal.len();
        free += asked.len() * ADDED.len() - refusal.len();
        [every, same].contains(&0)
    });
    profile::assert_reached("a text over a set of every constructor", every, 5);
    profile::assert_reached(
        "a text over two sets of the same constructors but one",
        same,
        5,
    );
    profile::assert_reached("a constructor a bundle blocks", blocking, 20);
    profile::assert_reached("a constructor a bundle does not block", free, 20);
}

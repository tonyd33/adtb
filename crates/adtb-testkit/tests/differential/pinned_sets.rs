//! Contract: a constructor added beside a live bundle leaves its every answer what it was at the
//! pin, and enabling it is refused exactly while a live bundle reads the relation whole or follows
//! a reference whose type at the new version admits it. The members of the sets the references are
//! typed by are drawn, and each constructor added joins others of them; which bundles block is
//! decided from those alone, and the expected rows are those of the same text ad hoc at the pin.
//!
//! Not drawn: a parameter typed by a set or list that holds another set whole. Such a key is held
//! to the other set too, so an enable may be refused for it though its own type gains nothing.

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
        Sets { every, fed, oth }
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
        ]
    }

    fn asked(&self) -> Vec<Asked> {
        let follows = |fields: &[&'static str], text: String| Asked {
            given: String::new(),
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
                reads: Reads::Whole,
                ..follows(&[], "from i in ids where i.n < 90 select i.n".to_owned())
            },
            Asked {
                given: "fn n_of (k: Key ids.Oth) -> I64 = k.n\n".to_owned(),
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
        // A seed asks the first four and a sixth of the rest.
        let asked: Vec<Asked> = (sets.asked().into_iter().enumerate())
            .filter(|(i, _)| *i < 4 || (*i as u64 + seed).is_multiple_of(6))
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
        let opened = |rt: &SimRuntime, log: &[String], kept: &dyn Fn(&Asked) -> bool| {
            let kept = asked.iter().enumerate().filter(|(_, a)| kept(a));
            let options = OpenOptions {
                create: Some(CreateOptions::default()),
                registrations: kept.map(bundle).collect(),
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
        let want: Vec<Option<Vec<String>>> = process(&mut sim, |rt| {
            let db = open(rt, &log[..1]);
            write(&db, &sets.rows());
            let want = (asked.iter())
                .map(|a| {
                    let text = &a.text;
                    let q = match a.given.is_empty() {
                        true => text.clone(),
                        false => "from l in links select l.oth.n".to_owned(),
                    };
                    a.params.is_empty().then(|| {
                        ad_hoc(&db, &q).unwrap_or_else(|| panic!("seed {seed}: `{text}` fails"))
                    })
                })
                .collect();
            close(db);
            want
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
            let db = opened(&rt, &log[..2], &|_| true)
                .unwrap_or_else(|e| panic!("seed {seed}: {e:?} over\n{}", log.join("\n")));
            held(&db, "once it is added", &|_| true);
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
        let got = process(&mut sim, |rt| match opened(&rt, &log, &|_| true) {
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
            let db = opened(&rt, &alone, &unblocked)
                .unwrap_or_else(|e| panic!("seed {seed}: the enable is refused: {e:?}"));
            write(&db, &sets.writes(added));
            held(&db, "once one is enabled", &unblocked);
            close(db);
        });
        every += usize::from(sets.fed.len() == sets.every.len());
        same += usize::from(sets.fed == sets.oth && sets.fed.len() < sets.every.len());
        blocking += refusal.len();
        free += asked.len() * ADDED.len() - refusal.len();
        [every, same].contains(&0)
    });
    profile::assert_reached("a set of every constructor", every, 1);
    profile::assert_reached("two sets of the same constructors but one", same, 1);
    profile::assert_reached("a constructor a bundle blocks", blocking, 20);
    profile::assert_reached("a constructor a bundle does not block", free, 20);
}

//! Contract: a statement ends as semantics.md states it for its delete actions and for every
//! constraint judged over the whole state it leaves, whatever checks the engine compiles, and a
//! constraint added over rows is admitted when they keep it. A model of its own judges each, over
//! drawn schemas of two to five relations that reference one another, themselves and grants.

mod bound;
mod draw;
mod model;

use std::collections::{BTreeMap, BTreeSet};

use adtb::Value as Val;
use adtb::testing::Knobs;

use super::*;
use bound::within;
use draw::{Draw, Form, GRANTS};
use model::{Change, Constraint, Effect, End, Prior, Row, State, run};

/// The seeds of every run, which meet each floor sooner than the first ones do.
const SEEDS: [u64; 4] = [58, 597, 701, 790];

/// The seeds the nextest profile `deep` adds.
const MORE: Range<u64> = 1000..1040;

/// The constraints drawn once a schema holds rows.
const CONSTRAINTS: usize = 6;

/// The statements before the constraints are added, and after.
const STATEMENTS: [usize; 2] = [10, 38];

/// The roles whose grants rows reference, each given `adhoc`, and by the log a read.
const ROLES: [&str; 2] = ["w0", "w1"];

/// Open the simulated file with `log`, the engine doing no work of its own.
fn opened(rt: SimRuntime, log: &[String]) -> Result<Database<SimRuntime>, OpenError> {
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        testing: Knobs::without_own_work(),
        ..OpenOptions::default()
    };
    Database::open_in(rt, "constraints.adt", &Log::new(log.to_vec()), &options)
}

/// Returns how the engine ends a statement that gives `got`.
fn ended<T>(got: Result<T, Error>) -> Result<End, Error> {
    let reason = match got {
        Ok(_) => return Ok(End::Kept),
        Err(Error::Rejected { reason }) => reason,
        Err(e) => return Err(e),
    };
    Ok(match reason {
        RejectReason::Faulted { .. } => End::Fault,
        RejectReason::KeyViolation { .. } => End::Key,
        RejectReason::Violated {
            constraint, report, ..
        } => {
            let id = |v: &Val| match v {
                Val::Int(n) => Some(*n),
                _ => None,
            };
            let ids = report.rows().iter().map(id).collect();
            End::Violated(constraint, report.rows().len(), ids)
        }
        reason => return Err(Error::Rejected { reason }),
    })
}

#[derive(Default)]
struct Met(BTreeMap<String, usize>);

impl Met {
    fn meet(&mut self, what: impl Into<String>) {
        *self.0.entry(what.into()).or_default() += 1;
    }
}

/// A drawn constraint with its name, its text and what its text holds.
struct Drawn {
    name: String,
    constraint: Constraint,
    text: String,
    /// Its text with its generators in the other order, when it has several, added under a name
    /// of its own.
    flipped: Option<String>,
    forms: BTreeSet<Form>,
    /// Whether the indexes declared put it within the bound of admission.
    within: bool,
}

/// A database, the log it is opened with and what the model holds of it.
struct World {
    rt: SimRuntime,
    db: Option<Database<SimRuntime>>,
    log: Vec<String>,
    draw: Draw,
    state: State,
    constraints: Vec<(String, Constraint)>,
    texts: String,
    drawn: usize,
    met: Met,
}

impl World {
    fn db(&self) -> &Database<SimRuntime> {
        self.db.as_ref().expect("the database is open")
    }

    fn what(&self, text: &str) -> String {
        let schema = self.draw.schema();
        format!("{schema}{}over {:?}\n{text}\n", self.texts, self.state)
    }

    /// Open the database with migration `text` too. Returns why it is refused, the database then
    /// closed and the log without it.
    fn migrate(&mut self, text: &str) -> Option<String> {
        if let Some(db) = self.db.take() {
            close(db);
        }
        self.log.push(text.to_owned());
        match opened(self.rt.clone(), &self.log) {
            Ok(db) => {
                self.db = Some(db);
                None
            }
            Err(OpenError::MigrationRefused {
                reason:
                    Error::Rejected {
                        reason: RejectReason::SchemaRefused { detail, .. },
                    },
                ..
            }) => {
                self.log.pop();
                Some(detail)
            }
            Err(e) => panic!("{}opens as {e:?}", self.what(text)),
        }
    }

    /// Returns whether the rows held break `d`.
    fn breaks(&self, d: &Drawn) -> bool {
        let change = Change {
            rels: &self.draw.rels,
            before: &self.state,
            after: &self.state,
            prior: Prior::Whole,
        };
        !change.broken(&d.constraint).is_ok_and(|ids| ids.is_empty())
    }

    /// Apply `before`, then drawn constraints, as one migration, leaving out those refused: for
    /// their form, or because the rows break them, each as the model says. Leave out at the start
    /// those the rows break unless `breaking`, sparing an open.
    fn constrain(&mut self, before: &str, breaking: bool) {
        let mut drawn: Vec<Drawn> = (0..CONSTRAINTS)
            .map(|_| {
                self.drawn += 1;
                let (constraint, [text, flipped]) = self.draw.constraint();
                Drawn {
                    within: within(&self.draw.rels, &constraint),
                    name: format!("c{}", self.drawn),
                    constraint,
                    flipped: (flipped != text).then_some(flipped),
                    text,
                    forms: self.draw.forms.clone(),
                }
            })
            .collect();
        drawn.retain(|d| breaking || !self.breaks(d));
        loop {
            let adds = drawn.iter().flat_map(|d| {
                let flipped = d.flipped.as_ref();
                let other = flipped.map(|t| format!("add constraint {}r = {t}\n", d.name));
                [format!("add constraint {} = {}\n", d.name, d.text)]
                    .into_iter()
                    .chain(other)
            });
            let adds: String = adds.collect();
            let refused = self.migrate(&format!("{before}{adds}"));
            let what = self.what(&adds);
            let Some(why) = refused else {
                for d in drawn {
                    assert!(!self.breaks(&d), "{what}the rows break {}", d.name);
                    self.met.meet("added over rows");
                    if d.within {
                        self.met.meet("admitted within the bound");
                        if d.forms.contains(&Form::Spanning) {
                            self.met.meet("Spanning within the bound");
                        }
                    }
                    if d.flipped.is_some() {
                        self.met.meet("added in both orders");
                    }
                    for form in d.forms {
                        self.met.meet(format!("{form:?}"));
                    }
                    self.texts += &format!("constraint {} = {}\n", d.name, d.text);
                    if let Some(text) = d.flipped {
                        self.texts += &format!("constraint {}r = {text}\n", d.name);
                    }
                    self.constraints
                        .push((format!("m::{}", d.name), d.constraint));
                }
                return;
            };
            if why.starts_with("the text spends past this build's limits") {
                assert!(drawn.len() > 1, "{what}{why}");
                drawn.truncate(drawn.len() / 2);
                continue;
            }
            let told = |name: &str, how: &str| why.contains(&format!("constraint m::{name} {how}"));
            for d in drawn.iter().filter(|d| d.flipped.is_some()) {
                for how in ["is not admitted: ", "is violated by "] {
                    let both = [&d.name, &format!("{}r", d.name)].map(|name| told(name, how));
                    assert_eq!(both[0], both[1], "{what}{} in two orders: {why}", d.name);
                    if both[0] && how == "is not admitted: " {
                        self.met.meet("refused in both orders");
                    }
                }
            }
            let named = |d: &Drawn, how: &str| told(&d.name, how);
            let unadmitted = |d: &Drawn| named(d, "is not admitted: ");
            let form = drawn.iter().any(unadmitted);
            for d in drawn.iter().filter(|d| unadmitted(d)) {
                assert!(!d.within, "{what}{} is within the bound: {why}", d.name);
            }
            assert!(!why.contains("read under"), "{what}{why}");
            for d in &drawn {
                let told = named(d, "is violated by ");
                assert_eq!(!form && self.breaks(d), told, "{what}{}: {why}", d.name);
            }
            let left = drawn.len();
            drawn.retain(|d| match form {
                true => !unadmitted(d),
                false => !self.breaks(d),
            });
            assert!(drawn.len() < left, "{what}{why}");
            let what = if form {
                "not admitted"
            } else {
                "broken by rows"
            };
            (drawn.len()..left).for_each(|_| self.met.meet(what));
        }
    }

    /// Hold the key of each grant standing whose privilege is `privilege` as a row of relation
    /// [`GRANTS`]. Returns the keys, by role.
    fn grants(&mut self, privilege: &str) -> Vec<(String, i64)> {
        let grants = "from g in catalog::grants select { k: g.id, p: g.privilege, w: g.grantee }";
        let mut out = Vec::new();
        for row in self.rows(grants) {
            let fields: Vec<&str> = row.split('"').collect();
            if fields[1] != privilege {
                continue;
            }
            let key = fields[0].split(['(', ')']).nth(1).expect("a key");
            let key = key.parse().expect("a key is a number");
            let row = Row {
                ctor: 0,
                fields: Vec::new(),
            };
            self.state[GRANTS].insert(key, row);
            out.push((fields[3].to_owned(), key));
        }
        assert_eq!(
            ROLES.len(),
            out.len(),
            "a grant of `{privilege}` to each role"
        );
        out
    }

    fn rows(&self, text: &str) -> Vec<String> {
        let mut done = (self.db().query_text(text, &[], &CallOptions::default()))
            .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
        let rows = done.items.pop().expect("one result");
        let form = rows.form().clone();
        rows.map(|r| textual::print(&r.expect("a row"), &form).expect("a row prints"))
            .collect()
    }

    /// Check that the engine holds the state of the model, after `text`.
    fn holds(&self, text: &str) {
        for (r, rel) in self.draw.rels.iter().enumerate().skip(1) {
            let mut got = self.rows(&format!("from x in {} select x", rel.name));
            got.sort();
            let mut want: Vec<String> = (self.state[r].iter())
                .map(|(k, u)| self.draw.row(r, *k, u))
                .collect();
            want.sort();
            assert_eq!(want, got, "{}", self.what(&format!("after {text}")));
        }
    }

    /// Judge `got`, how the engine ended the statement `text` of `effects`, and take its state.
    fn judge(&mut self, text: &str, got: Result<End, Error>, effects: &[Effect]) {
        let what = self.what(text);
        let under = |prior| {
            let (rels, constraints) = (&self.draw.rels, &self.constraints);
            run(rels, &self.state, effects, constraints, prior)
        };
        let (want, after, acted) = under(Prior::Whole);
        for misread in [Prior::WithoutDeleted, Prior::WithInserted] {
            if under(misread).0 != want {
                self.met.meet(format!("{misread:?} ends otherwise"));
            }
        }
        let got = got.unwrap_or_else(|e| panic!("{what}fails with {e:?}"));
        match &want {
            End::Key => assert_ne!(End::Kept, got, "{what}"),
            // A report of a reference or a unique holds whole rows.
            End::Violated(name, n, None) => {
                let same = matches!(&got, End::Violated(m, k, _) if m == name && k == n);
                assert!(same, "{what}want {want:?}, got {got:?}");
            }
            want => assert_eq!(*want, got, "{what}"),
        }
        self.state = after;
        self.holds(text);
        self.met.meet("statements");
        if want == End::Kept {
            for a in acted {
                self.met.meet(format!("{a:?}"));
            }
        }
        self.met.meet(match want {
            End::Kept => "kept",
            End::Fault => "faulted",
            End::Key => "key broken",
            End::Violated(_, _, Some(_)) => "constraint broken",
            End::Violated(name, ..) if name.contains("unique") => "unique broken",
            End::Violated(..) => "reference broken",
        });
    }

    fn write(&mut self) {
        let Some((text, effects, writes)) = self.draw.statement(&self.state) else {
            return;
        };
        if writes > 1 {
            self.met.meet("statements of several writes");
        }
        let got = self.db().query_text(&text, &[], &CallOptions::default());
        self.judge(&text, ended(got), &effects);
    }

    /// Revoke the grant of key `k` of `adhoc` to `role`.
    fn revoke(&mut self, role: &str, k: i64) {
        let text = format!("revoke adhoc from {role}");
        let authority = self.db().role_authority();
        let owner = authority.session("owner").expect("the owner");
        let got = ended(authority.revoke(&owner, &text));
        let kept = matches!(got, Ok(End::Kept));
        self.met
            .meet(if kept { "revoke" } else { "revoke refused" });
        self.judge(&text, got, &[Effect::Delete(GRANTS, k)]);
    }

    /// Revoke the grant of key `k` of a read to `role` by a migration, which is refused, naming
    /// each field, when a row references it.
    fn revoke_in_log(&mut self, role: &str, k: i64) {
        let mut want = Vec::new();
        for (r, rel) in self.draw.rels.iter().enumerate() {
            for (f, field) in rel.fields.iter().enumerate() {
                let to = field.refs.as_ref().is_some_and(|t| t.to == GRANTS);
                if to && self.state[r].values().any(|u| u.fields[f] == Some(k)) {
                    let of = field.ctor.map(|c| format!("{}.", rel.ctors[c]));
                    let rows = (self.state[r].iter()).filter(|(_, u)| u.fields[f] == Some(k));
                    want.push((
                        format!(
                            "constraint m::{}.{}{} is violated by ",
                            rel.name,
                            of.unwrap_or_default(),
                            field.name
                        ),
                        rows.map(|(k, u)| self.draw.row(r, *k, u))
                            .collect::<Vec<_>>(),
                    ));
                }
            }
        }
        let text = format!("module m\nrevoke read r1 from {role}\n");
        let got = self.migrate(&text).unwrap_or_default();
        let what = self.what(&text);
        let got: Vec<&str> = got.lines().collect();
        assert_eq!(want.len(), got.len(), "{what}{got:?}");
        for ((head, rows), got) in want.iter().zip(got) {
            let mut rest = got.strip_prefix(head.as_str()).unwrap_or(got).to_owned();
            for row in rows {
                assert!(rest.contains(row), "{what}want {head}{row}, got {got}");
                rest = rest.replacen(row, "", 1);
            }
            assert_eq!(", ".repeat(rows.len() - 1), rest, "{what}{got}");
        }
        self.met.meet(match want.is_empty() {
            true => "revoke in the log",
            false => "revoke in the log refused",
        });
    }
}

/// The least times a run meets each.
const FLOORS: [(&str, usize); 39] = [
    ("Aggregate(Count)", 1),
    ("Aggregate(Max)", 1),
    ("Aggregate(Min)", 1),
    ("Aggregate(Sum)", 2),
    ("Backlink", 2),
    ("Cascade", 4),
    ("Clear", 2),
    ("Constant", 4),
    ("Exists", 3),
    ("Join", 2),
    ("Narrow", 1),
    ("NestedJoin", 2),
    ("NotExists", 2),
    ("Retag", 1),
    ("Sides", 3),
    ("Spanning within the bound", 1),
    ("Through", 2),
    ("Transition", 5),
    ("Union", 2),
    ("WithInserted ends otherwise", 1),
    ("WithoutDeleted ends otherwise", 1),
    ("added in both orders", 4),
    ("added over rows", 7),
    ("admitted within the bound", 6),
    ("broken by rows", 1),
    ("constraint broken", 10),
    ("faulted", 2),
    ("kept", 50),
    ("key broken", 4),
    ("not admitted", 2),
    ("reference broken", 6),
    ("refused in both orders", 2),
    ("revoke", 1),
    ("revoke in the log", 1),
    ("revoke in the log refused", 1),
    ("revoke refused", 1),
    ("statements", 73),
    ("statements of several writes", 45),
    ("unique broken", 2),
];

#[test]
fn a_statement_ends_as_the_definitions_of_constraints_and_delete_actions_say() {
    let mut met = Met::default();
    let more = MORE.filter(|_| profile::every_case());
    for seed in SEEDS.into_iter().chain(more) {
        met = process(&mut Sim::new(seed, Config::default()), |rt| {
            let grants = seed % 2 == 0;
            let draw = Draw::new(seed, grants);
            let mut w = World {
                rt,
                db: None,
                log: Vec::new(),
                state: vec![BTreeMap::new(); draw.rels.len()],
                draw,
                constraints: Vec::new(),
                texts: format!("seed {seed}\n"),
                drawn: 0,
                met,
            };
            let schema = w.draw.schema();
            assert_eq!(None, w.migrate(&schema), "{schema}");
            let mut before = "module m\n".to_owned();
            let mut adhoc = Vec::new();
            if grants {
                let authority = w.db().role_authority();
                let owner = authority.session("owner").expect("the owner");
                for role in ROLES {
                    authority.create_role(role).expect("a role is created");
                    let text = format!("grant adhoc to {role}");
                    authority.grant(&owner, &text).expect("a grant is given");
                    before += &format!("grant read r1 to {role}\n");
                }
                adhoc = w.grants("adhoc");
            }
            (0..STATEMENTS[0]).for_each(|_| w.write());
            w.constrain(&before, seed % 5 == 1);
            let mut logged = Vec::new();
            if grants {
                logged = w.grants("read");
            }
            for (role, k) in &adhoc {
                (0..STATEMENTS[1] / 4).for_each(|_| w.write());
                w.revoke(role, *k);
            }
            (0..STATEMENTS[1] - STATEMENTS[1] / 4 * adhoc.len()).for_each(|_| w.write());
            if let Some((role, k)) = logged.first() {
                w.revoke_in_log(role, *k);
            }
            if let Some(db) = w.db.take() {
                close(db);
            }
            w.met
        });
    }
    for (what, floor) in FLOORS {
        let n = met.0.get(what).copied().unwrap_or_default();
        profile::assert_reached(what, n, floor);
    }
}

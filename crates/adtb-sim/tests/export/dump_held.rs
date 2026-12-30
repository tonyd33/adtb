//! The drops the live bundles of a file hold, at each open and in the file a restore builds of its dump.

use std::collections::BTreeSet;
use std::fmt::Write;

use adtb::{
    ArchiveTarget, CallOptions, Database, Error, Log, OpenError, Registration, RejectReason,
    RestorePoint, restore_in,
};
use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options, parse_migration};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, count, draw_until};

const FILE: &str = "app.adt";
const COPY: &str = "copy.adt";
const FIRST: &str = "module app
add module app
add type X0 = { id: I64, h: I64, k: I64 }
add type X1 = { id: I64, h: I64, k: I64 }
add type X2 = { id: I64, h: I64, k: I64 }
add relation a0 : X0 key id
  unique (h)
add constraint low0 = from x in a0 where x.k > 2 select x.id
add relation a1 : X1 key id
add relation a2 : X2 key id
";
const KEYS: [&[&str]; 6] = [&["id"], &["k"], &["id", "k"], &["h", "k"], &["id"], &["id"]];

/// A relation as a version has it.
#[derive(Clone, Debug)]
struct Rel {
    id: usize,
    name: String,
    key: &'static [&'static str],
    /// The version that added its unique, and that of its constraint.
    unique: Option<u64>,
    rule: Option<u64>,
}

/// A bundle a role registered, live in the file, at the version it pins.
#[derive(Debug)]
struct Live {
    name: String,
    pins: u64,
    late: bool,
}

/// What a version enforces of a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Object {
    Key(&'static [&'static str]),
    Unique,
    Rule,
}

/// A drop a live bundle holds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Hold {
    rel: usize,
    object: Object,
    row: (String, u64, String),
}

/// Returns what one operator, drawn for `rel` of the version before `version`, takes it to, and its
/// text.
fn operator(rng: &mut Rng, rel: &Rel, version: u64) -> (Option<Rel>, String) {
    let mut to = rel.clone();
    let Rel { id, name, .. } = rel;
    let text = match rng.below(9) {
        0..=3 => {
            to.key = rng.pick(&KEYS);
            let key = to.key.join(", ");
            format!("rekey relation {name} key ({key})")
        }
        4 | 5 => {
            let verb = rel.unique.map_or("add", |_| "drop");
            to.unique = rel.unique.is_none().then_some(version);
            format!("{verb} unique (h) in {name}")
        }
        6 if rel.rule.is_some() => {
            to.rule = None;
            format!("drop constraint low{id}")
        }
        6 => {
            to.rule = Some(version);
            format!("add constraint low{id} = from x in {name} where x.k > 2 select x.id")
        }
        7 => {
            to.name = format!("a{id}v{version}");
            format!("rename relation {name} to {}", to.name)
        }
        _ => return (None, format!("drop relation {name}")),
    };
    (Some(to), text)
}

/// Returns whether the key `new` of a relation implies its key `old`.
fn implies(new: &[&str], old: &[&str]) -> bool {
    new.iter().all(|f| old.contains(f))
}

/// Returns the drops the bundles of `live` hold at the last of `versions`: of what the pinned version
/// has and the last one, still with its relation, lacks, the last drop.
fn held(versions: &[Vec<Rel>], live: &[Live]) -> BTreeSet<Hold> {
    let at = |v: u64, id: usize| versions[v as usize - 1].iter().find(|r| r.id == id);
    let last = versions.len() as u64;
    let mut out = BTreeSet::new();
    for l in live {
        for old in &versions[l.pins as usize - 1] {
            let mut lacks = |has: &dyn Fn(&Rel) -> bool, of: &dyn Fn(&Rel) -> (Object, String)| {
                if at(last, old.id).is_none_or(has) {
                    return;
                }
                let had = (l.pins..last).rev().find_map(|v| {
                    let (object, name) = of(at(v, old.id).filter(|r| has(r))?);
                    Some(Hold {
                        rel: old.id,
                        object,
                        row: (format!("app::{name}"), v + 1, l.name.clone()),
                    })
                });
                out.insert(had.expect("the pinned version has it"));
            };
            if old.unique.is_some() {
                lacks(&|r| r.unique == old.unique, &|r| {
                    (Object::Unique, format!("{} unique (h)", r.name))
                });
            }
            if old.rule.is_some() {
                lacks(&|r| r.rule == old.rule, &|r| {
                    (Object::Rule, format!("low{}", r.id))
                });
            }
            lacks(&|r| implies(r.key, old.key), &|r| {
                let clause = match r.key {
                    [one] => (*one).to_owned(),
                    key => format!("({})", key.join(", ")),
                };
                (Object::Key(r.key), format!("{} key {clause}", r.name))
            });
        }
    }
    out
}

/// A row of a relation: its `id`, `h` and `k`.
type Row = [u64; 3];

/// Returns whether `row` may stand beside `rows` where `object` is enforced.
fn admits(object: Object, rows: &[Row], row: Row) -> bool {
    let differs = |fields: &[&str]| {
        let at = |f: &str| ["id", "h", "k"].iter().position(|n| *n == f).unwrap();
        (rows.iter()).all(|r| fields.iter().any(|f| r[at(f)] != row[at(f)]))
    };
    match object {
        Object::Key(fields) => differs(fields),
        Object::Unique => differs(&["h"]),
        Object::Rule => row[2] <= 2,
    }
}

/// Returns the rows of `sys::pending_drops` in `db` as [`held`] gives them.
fn pending(db: &Database<SimRuntime>) -> BTreeSet<(String, u64, String)> {
    let text = "from d in sys::pending_drops from b in catalog::bundles where d.blocking == b.id
        select { object: d.object, dropped: d.dropped, by: b.name }";
    let parts = |row: String| {
        let parts: Vec<&str> = row.split('"').collect();
        let digits = parts[2].trim_matches(|c: char| !c.is_ascii_digit());
        let dropped = digits.parse().expect("a version");
        (parts[1].to_owned(), dropped, parts[3].to_owned())
    };
    api::query(db, text).into_iter().map(parts).collect()
}

fn run(db: &Database<SimRuntime>, text: &str) -> Result<(), Error> {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

/// Returns bundle `name` pinned at the last version of `log`.
fn bundle(name: &str, log: &[String]) -> Registration {
    let mut source = Source::default();
    for text in log {
        let file = parse_migration(text, Options::default()).ok().unwrap();
        source = source.migrate(&file, text).unwrap();
    }
    let mut hash = String::new();
    for b in &adtb::version_hash(&source).unwrap() {
        write!(hash, "{b:02x}").unwrap();
    }
    let pins = log.len();
    let text =
        format!("bundle {name} pins {pins} ({hash}) edition \"2026-10\"\nquery q () -> I64 = 1\n");
    Registration::bundle(text).unwrap()
}

/// What the cases of the search reached.
#[derive(Debug, Default)]
struct Reached {
    late: usize,
    /// Holds of a bundle registered after the drop, once each bundle live at the drop is retired.
    outlived: usize,
    refused: usize,
    dropped: usize,
    renamed: usize,
    returned: usize,
    several: usize,
    kept: usize,
    broken: usize,
}

/// A drawn database: each version, its log, the live bundles and the rows of each relation.
struct World {
    versions: Vec<Vec<Rel>>,
    log: Vec<String>,
    live: Vec<Live>,
    rows: Vec<Vec<Row>>,
}

impl World {
    fn last(&self) -> &[Rel] {
        self.versions.last().expect("a version")
    }

    /// Returns the file opened, or the panic naming `label`, `log` and the live bundles.
    fn checked(
        &self,
        db: Result<Database<SimRuntime>, OpenError>,
        label: &str,
    ) -> Database<SimRuntime> {
        let of = || format!("{label}: {:#?}, {:?}", self.log, self.live);
        let db = db.unwrap_or_else(|e| panic!("{e:?}: {}", of()));
        let want = held(&self.versions, &self.live);
        let want: BTreeSet<_> = want.into_iter().map(|h| h.row).collect();
        assert_eq!(want, pending(&db), "{}", of());
        db
    }

    /// Insert a drawn row in `db`, refused exactly when it breaks what the version or a held drop
    /// enforces. Returns whether a held drop alone refuses it.
    fn insert(
        &mut self,
        rng: &mut Rng,
        db: &Database<SimRuntime>,
        holds: &[Hold],
        label: &str,
    ) -> bool {
        let last = self.versions.last().expect("a version");
        let Some(r) = rng.pick_some(last) else {
            return false;
        };
        let row = [5, 9, 5].map(|n| rng.below(n));
        let rows = &mut self.rows[r.id];
        let named = |object| match object {
            Object::Key([one]) => format!("app::{}.key {one}", r.name),
            Object::Key(key) => format!("app::{}.key ({})", r.name, key.join(", ")),
            Object::Unique => format!("app::{}.unique(h)", r.name),
            Object::Rule => format!("app::low{}", r.id),
        };
        let unique = r.unique.map(|_| Object::Unique);
        let rule = r.rule.map(|_| Object::Rule);
        let own = unique.into_iter().chain(rule);
        let mut own = BTreeSet::from_iter(own.filter(|o| !admits(*o, rows, row)).map(named));
        if !admits(Object::Key(r.key), rows, row) {
            own.insert(format!("app::{}", r.name));
        }
        let of_holds = holds.iter().filter(|h| h.rel == r.id).map(|h| h.object);
        let of_holds = of_holds.filter(|o| !admits(*o, rows, row)).map(named);
        let every: BTreeSet<String> = own.iter().cloned().chain(of_holds).collect();
        let text = format!(
            "insert {} {{ id: {}, h: {}, k: {} }}",
            r.name, row[0], row[1], row[2]
        );
        let broke = match run(db, &text) {
            Ok(()) => None,
            Err(Error::Rejected {
                reason: RejectReason::Violated { constraint, .. },
            }) => Some(constraint),
            Err(Error::Rejected {
                reason: RejectReason::KeyViolation { relation, .. },
            }) => Some(relation),
            Err(e) => panic!("{label}: {text}: {e:?}"),
        };
        let one = broke.as_ref().map_or(every.first(), |c| every.get(c));
        assert_eq!(broke.as_ref(), one, "{label}: {text}: breaks {every:?}");
        let all = every.is_empty();
        if all {
            rows.push(row);
        }
        own.is_empty() && !all
    }
}

/// Register `reg` on `db` as the owner.
fn register(db: &Database<SimRuntime>, reg: &Registration) -> Result<(), Error> {
    let authority = db.role_authority();
    let owner = authority.session("owner").expect("the owner");
    authority.register(&owner, reg).map(drop)
}

/// Run on `rt` drawn migrations and sessions that register, retire and insert, each over the file
/// opened anew, then dump the file, restore it and hold the copy to the same model.
fn case(rt: &SimRuntime, seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let rel = |id| Rel {
        id,
        name: format!("a{id}"),
        key: &["id"],
        unique: (id == 0).then_some(1),
        rule: (id == 0).then_some(1),
    };
    let mut w = World {
        versions: vec![(0..3).map(rel).collect()],
        log: vec![FIRST.to_owned()],
        live: Vec::new(),
        rows: vec![Vec::new(); 3],
    };
    // The names of the bundles registered once each version was the last.
    let mut then: Vec<BTreeSet<String>> = vec![BTreeSet::new()];
    for step in 0..14 {
        let label = format!("seed {seed}, step {step}");
        let now = w.last().to_vec();
        let version = w.versions.len() as u64;
        if rng.below(2) == 0 {
            let mut text = "module app\n".to_owned();
            let mut next = Vec::new();
            for r in &now {
                let drawn = (rng.below(2) == 0).then(|| operator(&mut rng, r, version + 1));
                let Some((to, op)) = drawn else {
                    next.push(r.clone());
                    continue;
                };
                if to.is_none() {
                    let db = w.checked(
                        open::open(rt, FILE, &Log::new(&w.log), &open::options(2)),
                        &label,
                    );
                    run(&db, &format!("delete x in {} where true", r.name)).unwrap();
                    db.close().unwrap();
                    w.rows[r.id].clear();
                }
                next.extend(to);
                text = format!("{text}{op}\n");
            }
            w.log.push(text);
            match open::open(rt, FILE, &Log::new(&w.log), &open::options(2)) {
                Ok(db) => {
                    db.close().unwrap();
                    w.versions.push(next);
                    then.push(w.live.iter().map(|l| l.name.clone()).collect());
                }
                Err(OpenError::MigrationRefused { .. }) => drop(w.log.pop()),
                Err(e) => panic!("{label}: {e:?}"),
            }
            continue;
        }
        let db = w.checked(
            open::open(rt, FILE, &Log::new(&w.log), &open::options(2)),
            &label,
        );
        let holds = Vec::from_iter(held(&w.versions, &w.live));
        for act in 0..4 {
            match rng.below(5) {
                0 | 1 if w.live.len() < 3 => {
                    let of_live = w.live.first().map(|l| l.pins).filter(|_| rng.below(2) == 0);
                    let pins = of_live.unwrap_or_else(|| rng.below(version) + 1);
                    let late = pins < version;
                    let name = format!("b{step}x{act}-1.0");
                    let reg = bundle(&name, &w.log[..pins as usize]);
                    let new = Live { name, pins, late };
                    let needs = held(&w.versions, std::slice::from_ref(&new));
                    let is = |need: &Hold, by: &Hold| {
                        need.rel == by.rel
                            && match (need.object, by.object) {
                                (Object::Key(old), Object::Key(key)) => implies(key, old),
                                (need, by) => need == by,
                            }
                    };
                    let kept = needs.iter().all(|n| holds.iter().any(|h| is(n, h)));
                    match register(&db, &reg) {
                        Ok(()) if kept => w.live.push(new),
                        Err(Error::Rejected {
                            reason: RejectReason::BundleStale { .. },
                        }) if !kept => reached.refused += 1,
                        got => panic!("{label}: {new:?} needs {needs:?} of {holds:?}: {got:?}"),
                    }
                }
                2 if !w.live.is_empty() => {
                    let gone = w.live.remove(0);
                    run(&db, &format!("retire bundle {}", gone.name)).unwrap();
                }
                _ => {
                    let broken = w.insert(&mut rng, &db, &holds, &label);
                    reached.broken += usize::from(broken);
                }
            }
        }
        db.close().unwrap();
        for h in held(&w.versions, &w.live) {
            let first = &then[h.row.1 as usize - 1];
            reached.outlived += usize::from(!w.live.iter().any(|l| first.contains(&l.name)));
        }
    }
    let label = format!("seed {seed}, the copy");
    let source = w.checked(
        open::open(rt, FILE, &Log::new(&w.log), &open::options(2)),
        &label,
    );
    run(&source, "dump to \"d\"").unwrap();
    source.close().unwrap();
    let archive = ArchiveTarget::path("d").unwrap();
    let options = open::options(2);
    restore_in(rt.clone(), &archive, COPY, RestorePoint::Latest, &options)
        .unwrap_or_else(|e| panic!("{label}: {e:?}, {:#?}, {:?}", w.log, w.live));
    let copy = w.checked(
        open::open(rt, COPY, &Log::new(&w.log), &open::options(2)),
        &label,
    );
    let holds = Vec::from_iter(held(&w.versions, &w.live));
    for r in w.last() {
        let mut rows: Vec<String> = (w.rows[r.id].iter())
            .map(|[id, h, k]| format!("{{ id: {id}, h: {h}, k: {k} }}"))
            .collect();
        rows.sort();
        let mut got = api::query(
            &copy,
            &format!("from x in {} select {{ id: x.id, h: x.h, k: x.k }}", r.name),
        );
        got.sort();
        assert_eq!(rows, got, "{label}: {}", r.name);
    }
    for _ in 0..8 {
        let broken = w.insert(&mut rng, &copy, &holds, &label);
        reached.broken += usize::from(broken);
    }
    copy.close().unwrap();
    reached.kept += usize::from(!holds.is_empty());
    for l in &w.live {
        reached.several += usize::from(holds.iter().filter(|h| h.row.2 == l.name).count() > 1);
        let since = &w.versions[l.pins as usize - 1..];
        let of = |v: &[Rel], id: usize| v.iter().find(|r| r.id == id).cloned();
        for old in since[0].iter().filter(|_| l.late) {
            reached.late += 1;
            let Some(new) = of(w.last(), old.id) else {
                reached.dropped += 1;
                continue;
            };
            reached.renamed += usize::from(new.name != old.name);
            let left = |v: &Vec<Rel>| of(v, old.id).is_some_and(|r| !implies(r.key, old.key));
            reached.returned += usize::from(implies(new.key, old.key) && since.iter().any(left));
        }
    }
}

/// Contract: no order of migrating, registering and retiring leaves a file an open refuses; each open,
/// and one of a file restored from a dump, holds for each live bundle the last drop of each constraint,
/// unique and key that its version has and the last one lacks, whenever the bundle was registered. A
/// write is refused exactly when it breaks what the version or a held drop enforces, and a
/// registration when a drop its version lies before has taken effect.
///
/// Space: 14 drawn steps, each a migration of up to three relations by a rekey, a unique or a constraint
/// added or dropped, a rename or a drop, or a session of four acts: the registration of a bundle
/// pinned at any version, up to three live at once, the retirement of the one registered first or an insert.
#[test]
fn a_file_opens_and_holds_the_drops_its_live_bundles_rely_on_and_no_others() {
    let mut reached = Reached::default();
    let kept = count(3);
    draw_until(0..kept, kept..96, &mut |seed| {
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| case(&rt, seed, &mut reached));
        let r = &reached;
        let least = [
            r.outlived, r.refused, r.dropped, r.renamed, r.returned, r.several, r.kept, r.broken,
        ];
        least.contains(&0)
    });
    let floor = |what, count| assert_reached(what, count, 1);
    floor(
        "a relation of a bundle registered after its pin",
        reached.late,
    );
    floor("a drop held by none that was live at it", reached.outlived);
    floor(
        "a registration refused for a drop that took effect",
        reached.refused,
    );
    floor("a relation dropped since the pin", reached.dropped);
    floor("one renamed since the pin", reached.renamed);
    floor("one whose key left and came back", reached.returned);
    floor("a bundle that holds several drops", reached.several);
    floor("a copy that holds a drop", reached.kept);
    floor("a write only a held drop refuses", reached.broken);
}

//! The drops the live bundles of a dumped file hold, in the file a restore builds of the dump.

use std::collections::BTreeSet;
use std::fmt::Write;

use adtb::{
    ArchiveTarget, CallOptions, Database, Log, OpenError, OpenOptions, Registration, RestorePoint,
    restore_in,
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
add relation a1 : X1 key id
add relation a2 : X2 key id
";
const KEYS: [&[&str]; 5] = [&["id"], &["k"], &["id", "k"], &["h", "k"], &["id"]];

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

/// A bundle live in the file, at the version it pins.
#[derive(Debug)]
struct Live {
    pins: u64,
    late: bool,
    reg: Registration,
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

/// Returns the object, version and holder of each drop the bundles of `live` hold at the last of
/// `versions`: of what the pinned version has and the last one, still with its relation, lacks, the
/// last drop.
fn held(versions: &[Vec<Rel>], live: &[Live]) -> BTreeSet<(String, u64, String)> {
    let at = |v: u64, id: usize| versions[v as usize - 1].iter().find(|r| r.id == id);
    let last = versions.len() as u64;
    let mut out = BTreeSet::new();
    for l in live {
        for old in &versions[l.pins as usize - 1] {
            let mut lacks = |has: &dyn Fn(&Rel) -> bool, object: &dyn Fn(&Rel) -> String| {
                if at(last, old.id).is_none_or(has) {
                    return;
                }
                let had = (l.pins..last).rev().find_map(|v| {
                    let r = at(v, old.id).filter(|r| has(r))?;
                    Some((format!("app::{}", object(r)), v + 1))
                });
                let (object, dropped) = had.expect("the pinned version has it");
                out.insert((object, dropped, l.reg.name().to_owned()));
            };
            if old.unique.is_some() {
                lacks(&|r| r.unique == old.unique, &|r| {
                    format!("{} unique (h)", r.name)
                });
            }
            if old.rule.is_some() {
                lacks(&|r| r.rule == old.rule, &|r| format!("low{}", r.id));
            }
            lacks(&|r| implies(r.key, old.key), &|r| match r.key {
                [one] => format!("{} key {one}", r.name),
                key => format!("{} key ({})", r.name, key.join(", ")),
            });
        }
    }
    out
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

fn options(live: &[Live]) -> OpenOptions {
    OpenOptions {
        registrations: live.iter().map(|l| l.reg.clone()).collect(),
        ..open::options(2)
    }
}

/// Returns `text` run on `db`, its refusal printed.
fn run(db: &Database<SimRuntime>, text: &str) -> Result<(), String> {
    let done = db.query_text(text, &[], &CallOptions::default());
    done.map(drop).map_err(|e| format!("{e:?}"))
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
    dropped: usize,
    renamed: usize,
    returned: usize,
    several: usize,
    alike: usize,
}

/// Run on `rt` drawn migrations, registrations, retirements and inserts, dump the file, restore it and
/// compare what it holds.
fn case(rt: &SimRuntime, seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let rel = |id| Rel {
        id,
        name: format!("a{id}"),
        key: &["id"],
        unique: None,
        rule: None,
    };
    let mut versions = vec![Vec::from_iter((0..3).map(rel))];
    let mut log = vec![FIRST.to_owned()];
    let mut live: Vec<Live> = Vec::new();
    for step in 0..16 {
        let now = versions.last().expect("a version").clone();
        let version = versions.len() as u64;
        match rng.below(10) {
            0..=4 => {
                let mut text = "module app\n".to_owned();
                let mut next = Vec::new();
                for r in &now {
                    if rng.below(2) == 0 {
                        next.push(r.clone());
                        continue;
                    }
                    let (to, op) = operator(&mut rng, r, version + 1);
                    if to.is_none() {
                        let db = open::opened(rt, FILE, &Log::new(&log), &options(&live));
                        run(&db, &format!("delete x in {} where true", r.name)).unwrap();
                        db.close().unwrap();
                    }
                    next.extend(to);
                    text = format!("{text}{op}\n");
                }
                log.push(text);
                match open::open(rt, FILE, &Log::new(&log), &options(&live)) {
                    Ok(db) => {
                        db.close().unwrap();
                        versions.push(next);
                    }
                    Err(OpenError::MigrationRefused { .. }) => drop(log.pop()),
                    Err(e) => panic!("seed {seed}, step {step}: {e:?}"),
                }
            }
            5 | 6 => {
                let pins = rng.below(version) + 1;
                let reg = bundle(&format!("b{step}-1.0"), &log[..pins as usize]);
                let late = pins < version;
                live.push(Live { pins, late, reg });
            }
            7 if !live.is_empty() => {
                live.remove(rng.below(live.len() as u64) as usize);
            }
            _ => {
                let db = open::opened(rt, FILE, &Log::new(&log), &options(&live));
                for _ in 0..3 {
                    if let Some(r) = rng.pick_some(&now) {
                        run(&db, &insert(&mut rng, &r.name)).ok();
                    }
                }
                db.close().unwrap();
            }
        }
        loop {
            match open::open(rt, FILE, &Log::new(&log), &options(&live)) {
                Ok(db) => break db.close().unwrap(),
                Err(OpenError::RegistrationRefused { bundle, .. }) => {
                    live.retain(|l| l.reg.name() != bundle);
                }
                Err(e) => panic!("seed {seed}, step {step}: {e:?}"),
            }
        }
    }
    let label = format!("seed {seed}: {log:#?}\n{live:?}");
    let want = held(&versions, &live);
    let source = open::opened(rt, FILE, &Log::new(&log), &options(&live));
    run(&source, "dump to \"d\"").unwrap();
    let objects = |rows: &BTreeSet<(String, u64, String)>| -> BTreeSet<(String, u64)> {
        rows.iter().map(|(o, v, _)| (o.clone(), *v)).collect()
    };
    let of_source = objects(&pending(&source));
    assert!(
        objects(&want).is_subset(&of_source),
        "{want:?}, {of_source:?}, {label}"
    );
    let archive = ArchiveTarget::path("d").unwrap();
    restore_in(
        rt.clone(),
        &archive,
        COPY,
        RestorePoint::Latest,
        &options(&live),
    )
    .unwrap_or_else(|e| panic!("{e:?}, {label}"));
    let copy = open::opened(rt, COPY, &Log::new(&log), &options(&live));
    assert_eq!(want, pending(&copy), "{label}");
    let last = versions.last().expect("a version");
    for r in last {
        let rows = format!("from x in {} select x", r.name);
        assert_eq!(
            api::query(&source, &rows),
            api::query(&copy, &rows),
            "{label}"
        );
    }
    if !want.is_empty() && objects(&want) == of_source {
        for _ in 0..12 {
            let Some(r) = rng.pick_some(last) else { break };
            let text = insert(&mut rng, &r.name);
            assert_eq!(run(&source, &text), run(&copy, &text), "{text}, {label}");
        }
        reached.alike += 1;
    }
    source.close().unwrap();
    copy.close().unwrap();
    for l in &live {
        let name = l.reg.name();
        reached.several += usize::from(want.iter().filter(|w| w.2 == name).count() > 1);
        let since = &versions[l.pins as usize - 1..];
        let of = |v: &[Rel], id: usize| v.iter().find(|r| r.id == id).cloned();
        for old in since[0].iter().filter(|_| l.late) {
            reached.late += 1;
            let Some(new) = of(last, old.id) else {
                reached.dropped += 1;
                continue;
            };
            reached.renamed += usize::from(new.name != old.name);
            let left = |v: &Vec<Rel>| of(v, old.id).is_some_and(|r| !implies(r.key, old.key));
            reached.returned += usize::from(implies(new.key, old.key) && since.iter().any(left));
        }
    }
}

fn insert(rng: &mut Rng, relation: &str) -> String {
    let [id, h, k] = [5, 9, 5].map(|n| rng.below(n));
    format!("insert {relation} {{ id: {id}, h: {h}, k: {k} }}")
}

/// Contract: a file restored from a dump holds the rows of the dumped one, and for each live bundle the
/// last drop of each constraint, unique and key that its version has and the last one lacks, whenever
/// the bundle was registered; a write breaking one is refused as the dumped file refuses it.
///
/// Space: 16 drawn steps, each a migration of up to three relations by a rekey, a unique or a constraint
/// added or dropped, a rename or a drop; the registration of a bundle pinned at any version; a
/// retirement; or inserts.
#[test]
fn a_restored_file_holds_the_drops_its_live_bundles_rely_on_and_no_others() {
    let mut reached = Reached::default();
    let kept = count(2);
    draw_until(0..kept, kept..64, &mut |seed| {
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| case(&rt, seed, &mut reached));
        let r = &reached;
        let least = [r.dropped, r.renamed, r.returned, r.several, r.alike];
        least.contains(&0)
    });
    assert_reached(
        "a relation of a bundle registered after its pin",
        reached.late,
        1,
    );
    assert_reached("one dropped since the pin", reached.dropped, 1);
    assert_reached("one renamed since the pin", reached.renamed, 1);
    assert_reached("one whose key left and came back", reached.returned, 1);
    assert_reached("a bundle that holds several drops", reached.several, 1);
    assert_reached(
        "a file and its copy holding the same drops",
        reached.alike,
        1,
    );
}

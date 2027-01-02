//! The drops a file refuses while a live bundle uses what they take, at each migration, registration
//! and copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::ops::Range;
use std::time::Duration;

use adtb::runtime::{Clock, Instant};
use adtb::{
    ArchiveTarget, CallOptions, Called, Database, Error, Log, OpenError, OpenOptions, Registration,
    RejectReason, RestorePoint, compact_in, restore_in,
};
use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options, parse_migration};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, draw_until, every_case};

const FILE: &str = "app.adt";
const COPY: &str = "copy.adt";
const HOUR: Duration = Duration::from_secs(3600);
const FIRST: &str = "module app
add module app
define fn bad0 (k: I64) -> Bool = k > 2
define fn bad1 (k: I64) -> Bool = k > 2
define fn bad2 (k: I64) -> Bool = k > 2
define fn over (k: I64) -> Bool = k > 3
add type Age = new I64 where not over(self)
add type X0 = { id: I64, h: I64, k: I64, a: Age }
add type H = { id: I64 }
add relation hs : H key id
add type X1 = { id: I64, h: Key hs, k: I64 }
add type X2 { id: I64, h: I64, k: I64 } = A { z: I64 } | B
add relation a0 : X0 key id
  unique (h)
  index (abs(k))
add constraint low0 = from x in a0 where bad0(x.k) select x.id
add relation a1 : X1 key (id, h)
  unique (h)
add relation a2 : X2 key id
  unique (h) in A
";
const KEYS: [&[&str]; 4] = [&["id"], &["k"], &["id", "h"], &["h", "k"]];

/// A relation as a version has it.
#[derive(Clone, Debug)]
struct Rel {
    id: usize,
    name: String,
    key: &'static [&'static str],
    /// The version that added its unique, and that of its constraint.
    unique: Option<u64>,
    rule: Option<u64>,
    /// The greatest `k` its constraint allows.
    limit: u64,
    /// The greatest `Age` there is, which each row of relation 0 holds its `k` as.
    age: u64,
    /// The constructor its rows and its unique are of, when its type has two.
    ctor: Option<String>,
    /// Which of its unique, its constraint and the domain of `Age` are deprecated.
    marks: BTreeSet<&'static str>,
}

const UNIQUE: &str = " unique ";
const RULE: &str = "constraint";
const DOMAIN: &str = "domain";

/// An object of a relation, named as a refusal names it.
type Object = (&'static str, String);

impl Rel {
    /// Returns the field `h` of a row that holds `h`: of relation 1 a reference, which a unique
    /// over it serves and an index of its own once that goes.
    fn field(&self, h: u64) -> String {
        if self.id == 1 {
            format!("hs.key({h})")
        } else {
            h.to_string()
        }
    }

    /// Returns what its rows are inserted into.
    fn target(&self) -> String {
        let of = self.ctor.as_ref().map(|c| format!(".{c}"));
        format!("{}{}", self.name, of.unwrap_or_default())
    }

    fn unique_shown(&self) -> String {
        let of = self.ctor.as_ref().map(|c| format!(" in {c}"));
        format!("app::{} unique (h){}", self.name, of.unwrap_or_default())
    }

    fn key_shown(&self) -> String {
        match self.key {
            [one] => format!("app::{} key {one}", self.name),
            key => format!("app::{} key ({})", self.name, key.join(", ")),
        }
    }

    /// Returns the relation with the rules its version promises alone.
    fn promised(&self) -> Rel {
        let kept = |kind: &str| !self.marks.contains(kind);
        Rel {
            unique: self.unique.filter(|_| kept(UNIQUE)),
            rule: self.rule.filter(|_| kept(RULE)),
            age: if kept(DOMAIN) { self.age } else { u64::MAX },
            ..self.clone()
        }
    }

    /// Returns the names of its deprecated rules.
    fn marked(&self) -> impl Iterator<Item = String> + '_ {
        self.marks.iter().map(|kind| match *kind {
            UNIQUE => self.unique_rule(),
            RULE => format!("app::low{}", self.id),
            _ => "app::Age.domain".to_owned(),
        })
    }

    /// Returns its unique named as a violation names it.
    fn unique_rule(&self) -> String {
        self.unique_shown().replace(" unique ", ".unique")
    }

    /// Returns what of the rules this version promises on the relation `new`, a later version of it,
    /// drops or changes, each named as `shown`, a version between the two, has it.
    fn lost(&self, new: &Rel, shown: &Rel) -> BTreeSet<Object> {
        let mut out = BTreeSet::new();
        let promised = self.promised();
        if promised.unique.is_some() && new.unique != self.unique {
            out.insert(("dropped", shown.unique_shown()));
        }
        let low = format!("constraint app::low{}", self.id);
        if promised.rule.is_some() && new.rule != self.rule {
            out.insert(("dropped", low));
        } else if promised.rule.is_some() && new.limit != self.limit {
            out.insert(("changed", low));
        }
        if self.id == 0 && promised.age == self.age && new.age != self.age {
            out.insert(("changed", "domain of app::Age".to_owned()));
        }
        let stands = new.unique.is_some() && new.ctor.is_none() && self.key.contains(&"h");
        if !implies(new.key, self.key) && !stands {
            let shown = if shown.key == self.key { shown } else { self };
            out.insert(("dropped", shown.key_shown()));
        }
        out
    }

    /// Returns what of this version's rules on the relation `row` breaks beside `rows`, named as a
    /// violation names it.
    fn broken(&self, rows: &[Row], row: Row) -> BTreeSet<String> {
        let taken = |fields: &[&str]| {
            let at = |f: &str| ["id", "h", "k"].iter().position(|n| *n == f).unwrap();
            (rows.iter()).any(|r| fields.iter().all(|f| r[at(f)] == row[at(f)]))
        };
        let mut out = BTreeSet::new();
        if taken(self.key) {
            out.insert(format!("app::{}", self.name));
        }
        if self.unique.is_some() && taken(&["h"]) {
            out.insert(self.unique_rule());
        }
        if self.rule.is_some() && row[2] > self.limit {
            out.insert(format!("app::low{}", self.id));
        }
        if self.id == 0 && row[2] > self.age {
            out.insert("app::Age.domain".to_owned());
        }
        out
    }

    /// Returns whether `rows` satisfy this version's rules on the relation.
    fn holds(&self, rows: &[Row]) -> bool {
        (0..rows.len()).all(|i| self.broken(&rows[..i], rows[i]).is_empty())
    }
}

/// What a bundle does with a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Read,
    /// Read the constructor that holds no row, when the relation has two.
    Other,
    Insert,
    Delete,
}

/// A bundle live in the file.
#[derive(Clone, Debug)]
struct Live {
    name: String,
    pins: u64,
    uses: BTreeMap<usize, Use>,
    /// When its lease and the grace run out.
    until: Option<Instant>,
    reg: Registration,
    /// Whether the program gives it to each open; a role registered it otherwise.
    shipped: bool,
}

impl Live {
    /// Returns the position of its call over relation `id`, from 1.
    fn call(&self, id: usize) -> u32 {
        let at = self.uses.keys().position(|k| *k == id).expect("it uses it");
        u32::try_from(at).unwrap() + 2
    }

    /// Returns whether it uses a relation of `old` a constructor of which `new` split, or that `new`
    /// lacks, across which the engine translates no call.
    fn untranslated(&self, old: &[Rel], new: &[Rel]) -> bool {
        self.uses.keys().any(|id| {
            let of = |v: &[Rel]| v.iter().find(|r| r.id == *id).map(|r| r.ctor.clone());
            of(old) != of(new)
        })
    }
}

/// Returns the declaration of the call that does `how` with `rel`.
fn entry(rel: &Rel, how: Use) -> String {
    let Rel { id, name, .. } = rel;
    let empty = rel
        .ctor
        .as_ref()
        .map_or(name.clone(), |_| format!("{name}.B"));
    let h = if *id == 1 { "value(x.h)" } else { "x.h" };
    match how {
        Use::Read => format!(
            "query q{id} () -> Set {{ id: I64, h: I64, k: I64 }} =\n  from x in {name} select {{ id: x.id, h: {h}, k: x.k }}"
        ),
        Use::Other => format!("query q{id} () -> Set I64 = from x in {empty} select x.id"),
        Use::Insert => format!(
            "txn q{id} (i: I64) -> I64 = transact\n    insert {empty} {{ id: i, h: {}, k: 0{} }}\n    return 0",
            rel.field(0),
            if *id == 0 { ", a: Age(0)" } else { "" },
        ),
        Use::Delete => format!(
            "txn q{id} (i: I64) -> I64 = transact\n    delete x in {empty} where x.id == i\n    return 0"
        ),
    }
}

/// Returns what one operator, drawn for `rel` of the version before `version`, takes it to, and its
/// text.
fn operator(rng: &mut Rng, rel: &Rel, version: u64) -> (Option<Rel>, String) {
    let mut to = rel.clone();
    let Rel { id, name, .. } = rel;
    let at = if rel.ctor.is_some() && rng.below(2) == 0 {
        10
    } else {
        3
    };
    let rules = [
        rel.unique
            .map(|_| (UNIQUE, at, format!("unique (h) in {}", rel.target()))),
        rel.rule.map(|_| (RULE, 5, format!("constraint low{id}"))),
        (*id == 0).then(|| (DOMAIN, 6, "domain Age".to_owned())),
    ];
    let rules: Vec<_> = rules.into_iter().flatten().collect();
    // Two in three operators of a relation with a deprecated rule drop or change that, or split the
    // constructor its unique ranges over.
    let marked = (rules.iter())
        .find(|(kind, ..)| rel.marks.contains(kind))
        .filter(|_| rng.below(3) > 0);
    let text = match marked.map_or_else(|| rng.below(16), |(_, at, _)| *at) {
        0..=2 => {
            to.key = match rel.key {
                ["id"] => rng.pick(&KEYS),
                _ if rng.below(2) == 0 => &["id"],
                _ => rng.pick(&KEYS),
            };
            let key = to.key.join(", ");
            format!("rekey relation {name} key ({key})")
        }
        3 | 4 => {
            let verb = rel.unique.map_or("add", |_| "drop");
            to.marks.remove(UNIQUE);
            to.unique = rel.unique.is_none().then_some(version);
            format!("{verb} unique (h) in {}", rel.target())
        }
        5 if rel.rule.is_some() => {
            to.rule = None;
            to.marks.remove(RULE);
            format!("drop constraint low{id}")
        }
        5 => {
            to.rule = Some(version);
            format!("add constraint low{id} = from x in {name} where bad{id}(x.k) select x.id")
        }
        6 | 7 => {
            let (of, limit, held) = if *id == 0 && rng.below(2) == 0 {
                ("over".to_owned(), 7 - rel.age, &mut to.age)
            } else {
                (format!("bad{id}"), 5 - rel.limit, &mut to.limit)
            };
            let body = |limit: u64| format!("fn {of} (k: I64) -> Bool = k > {limit}");
            let was = *held;
            match rng.below(4) {
                0 => format!("redefine {}\nredefine {}", body(limit), body(was)),
                1 => format!("drop fn {of}\ndefine {}", body(was)),
                how => {
                    *held = limit;
                    if how == 2 {
                        format!("redefine {}", body(limit))
                    } else {
                        format!("drop fn {of}\ndefine {}", body(limit))
                    }
                }
            }
        }
        8 | 9 => {
            to.name = format!("a{id}v{version}");
            format!("rename relation {name} to {}", to.name)
        }
        10 | 11 if rel.ctor.is_some() => {
            let from = rel.ctor.as_deref().expect("a constructor");
            let into = format!("A{version}");
            let text = format!(
                "split constructor X{id}.{from} into {into} {{ z: I64 }}\n  by match\n    \
                 | {from} {{ z }} -> {into} {{ z: z }}"
            );
            to.ctor = Some(into);
            // The unique takes a new id with its new constructor.
            to.unique = rel.unique.map(|_| version);
            text
        }
        12..=15 if !rules.is_empty() => {
            let (kind, _, rule) = rng.pick(&rules);
            if to.marks.remove(kind) {
                format!("enable {rule}")
            } else {
                to.marks.insert(kind);
                format!("deprecate {rule}")
            }
        }
        _ => {
            let types = if rel.id == 0 {
                "\ndrop type X0\ndrop type Age"
            } else {
                ""
            };
            return (None, format!("drop relation {name}{types}"));
        }
    };
    (Some(to), text)
}

/// Returns what `revert` of the last of `versions` takes it to, `None` when that added or split
/// a relation's constructor or dropped a relation.
fn reverted(versions: &[Vec<Rel>]) -> Option<Vec<Rel>> {
    let [.., before, last] = versions else {
        return None;
    };
    let made = versions.len() as u64 + 1;
    // An object added again is a new one.
    let back = |was: Option<u64>, is: Option<u64>| if was == is { is } else { was.map(|_| made) };
    let of = |old: &Rel| {
        let new = last.iter().find(|r| r.id == old.id)?;
        (new.ctor == old.ctor).then(|| Rel {
            unique: back(old.unique, new.unique),
            rule: back(old.rule, new.rule),
            ..old.clone()
        })
    };
    before.iter().map(of).collect()
}

/// Returns whether the key `new` of a relation implies its key `old`.
fn implies(new: &[&str], old: &[&str]) -> bool {
    new.iter().all(|f| old.contains(f))
}

/// A row of a relation: its `id`, `h` and `k`.
type Row = [u64; 3];

/// Returns `row` as a call returning its fields prints it, by field name.
fn printed([id, h, k]: Row) -> String {
    format!("({h}, {id}, {k})")
}

fn run(db: &Database<SimRuntime>, text: &str) -> Result<(), Error> {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

/// Returns the hash of the last version of `log`, in hex.
pub(super) fn version_hash(log: &[String]) -> String {
    let mut source = Source::default();
    for text in log {
        let file = parse_migration(text, Options::default()).ok().unwrap();
        source = source.migrate(&file, text).unwrap();
    }
    let mut hash = String::new();
    for b in &adtb::version_hash(&source).unwrap() {
        write!(hash, "{b:02x}").unwrap();
    }
    hash
}

/// Returns bundle `name` pinned at version `pins`, whose hash is `hash`.
pub(super) fn bundle(name: &str, pins: usize, hash: &str, lease: &str) -> Registration {
    bundle_of(
        name,
        pins,
        hash,
        lease,
        &["query q () -> I64 = 1".to_owned()],
    )
}

fn bundle_of(name: &str, pins: usize, hash: &str, lease: &str, calls: &[String]) -> Registration {
    let head = format!("bundle {name} pins {pins} ({hash}) edition \"2026-10\"{lease}");
    Registration::bundle(format!("{head}\nimport app\n{}\n", calls.join("\n"))).unwrap()
}

/// Register `reg` on `db` as the owner.
pub(super) fn register(db: &Database<SimRuntime>, reg: &Registration) -> Result<(), Error> {
    let authority = db.role_authority();
    let owner = authority.session("owner").expect("the owner");
    authority.register(&owner, reg).map(drop)
}

/// What the cases of the search reached.
#[derive(Debug, Default)]
struct Reached {
    /// The refusals for a live bundle, by what they name: an object dropped or changed.
    refused: BTreeMap<(&'static str, &'static str), usize>,
    /// Those naming several bundles, and those of a bundle that inserts into the relation, deletes
    /// from it, or reads only its other constructor.
    several: usize,
    writers: usize,
    deleters: usize,
    others: usize,
    /// Those of a revert.
    reverts: usize,
    /// The drops applied beside a live bundle pinned before them that uses another relation, and
    /// those a bundle retired, superseded or expired would have held back.
    ignored: usize,
    released: BTreeMap<&'static str, usize>,
    /// The registrations refused for a drop, and those past one of a relation the bundle does not use.
    stale: usize,
    passed: usize,
    /// The refusals of a registration an open is given.
    unopened: usize,
    renamed: usize,
    split: usize,
    /// The functions stated again as they were beside a live bundle.
    kept: usize,
    /// The drops and changes, by kind, applied beside a live bundle that uses what they take and
    /// pins a version that deprecates it.
    marked: BTreeMap<&'static str, usize>,
    /// The versions that deprecate a rule whose drop or change is refused, past the one its bundle
    /// pins, and before that.
    before: usize,
    enabled: usize,
    /// The drops of a unique refused that stands for the key a live bundle pins.
    fallen: usize,
    /// The rows live bundles read back through a version before the last.
    answered: usize,
    restored: usize,
    compacted: usize,
}

/// A drawn database: each version, its log, the live bundles and the rows of each relation.
struct World {
    versions: Vec<Vec<Rel>>,
    log: Vec<String>,
    live: Vec<Live>,
    /// The bundles live no more, with why.
    gone: Vec<(&'static str, Live)>,
    rows: Vec<Vec<Row>>,
    /// The hash of each version a bundle has pinned.
    hashes: BTreeMap<u64, String>,
    made: usize,
}

impl World {
    fn last(&self) -> &[Rel] {
        self.versions.last().expect("a version")
    }

    fn at(&self, version: u64, id: usize) -> Option<&Rel> {
        let rels = &self.versions[version as usize - 1];
        rels.iter().find(|r| r.id == id)
    }

    /// Returns the objects of the version `l` pins, over relations it uses, that `next` drops or
    /// changes, each with the relation's name there; named as the last version has them, or, when
    /// `pinned`, as its own does.
    fn lost(&self, l: &Live, next: &[Rel], pinned: bool) -> BTreeSet<(Object, String)> {
        let mut out = BTreeSet::new();
        for id in l.uses.keys() {
            let old = self.at(l.pins, *id).expect("its version has what it uses");
            let last = self.last().iter().find(|r| r.id == *id);
            let (Some(new), Some(last)) = (next.iter().find(|r| r.id == *id), last) else {
                continue;
            };
            let lost = old.lost(new, if pinned { old } else { last });
            out.extend(lost.into_iter().map(|o| (o, new.name.clone())));
        }
        out
    }

    /// Take out of the live bundles those whose lease and grace ran out at `now`.
    fn expire(&mut self, now: Instant) {
        let gone = |l: &mut Live| l.until.is_some_and(|t| t <= now);
        let gone = self.live.extract_if(.., gone).map(|l| ("expired", l));
        self.gone.extend(gone);
    }

    /// Returns the options of an open with `more` and the bundles the program ships, one of them given
    /// no more now and then, which supersedes it.
    fn options(&mut self, rng: &mut Rng, more: Option<&Registration>) -> OpenOptions {
        if rng.below(5) == 0
            && let Some(at) = self.live.iter().position(|l| l.shipped)
        {
            self.gone.push(("superseded", self.live.remove(at)));
        }
        let shipped = self.live.iter().filter(|l| l.shipped).map(|l| &l.reg);
        OpenOptions {
            registrations: shipped.chain(more).cloned().collect(),
            ..open::options(2)
        }
    }

    /// Returns `db`, or the panic naming `label`, the log and the live bundles.
    fn checked(
        &self,
        db: Result<Database<SimRuntime>, OpenError>,
        label: &str,
    ) -> Database<SimRuntime> {
        db.unwrap_or_else(|e| panic!("{label}: {e:?}: {:#?}, {:#?}", self.log, self.live))
    }

    /// Call each live bundle of `db` that reads a relation: its answer is the rows, and they satisfy
    /// the rules of the version it pins.
    fn answers(
        &mut self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        label: &str,
        reached: &mut Reached,
    ) {
        let marks = "from c in catalog::constraints where c.stage == Deprecated and c.dropped == None select \"app::\" ++ c.name";
        let marked = self.last().iter().flat_map(Rel::marked);
        let want: BTreeSet<_> = marked.map(|n| format!("{n:?}")).collect();
        let got = api::query(db, marks).into_iter().collect();
        assert_eq!(want, got, "{label}: the marks of {:#?}", self.log);
        let last = self.versions.len() as u64;
        for l in &mut self.live {
            let mut called = false;
            for (id, _) in l.uses.iter().filter(|(_, how)| **how == Use::Read) {
                let of = || format!("{label}: q{id} of {} pinned at {}", l.name, l.pins);
                let bound = db
                    .registered(&l.name)
                    .unwrap_or_else(|e| panic!("{}: {e:?}", of()));
                let got = match bound.call(l.call(*id), &[], &CallOptions::default()) {
                    Ok(Called::Rows(rows)) => rows.value,
                    Ok(other) => panic!("{}: {other:?}", of()),
                    Err(e) => panic!("{}: {e:?}", of()),
                };
                let mut got: Vec<String> = got
                    .into_iter()
                    .map(|v| v.expect("a row").to_string())
                    .collect();
                let rows = &self.rows[*id];
                let mut want: Vec<String> = rows.iter().copied().map(printed).collect();
                got.sort();
                want.sort();
                assert_eq!(want, got, "{}", of());
                let rels = &self.versions[l.pins as usize - 1];
                let rel = rels.iter().find(|r| r.id == *id).expect("what it reads");
                assert!(
                    rel.promised().holds(rows),
                    "{}: {got:?} break a rule of {rel:?}",
                    of()
                );
                reached.answered += usize::from(l.pins < last && !got.is_empty());
                called = true;
            }
            if called && l.until.is_some() {
                l.until = Some(rt.now() + 6 * HOUR);
            }
        }
    }

    /// Insert a drawn row in `db`, refused exactly when it breaks what the version enforces.
    fn insert(&mut self, rng: &mut Rng, db: &Database<SimRuntime>, label: &str) {
        let last = self.versions.last().expect("a version");
        let Some(r) = rng.pick_some(last) else {
            return;
        };
        let row = [5, 9, 5].map(|n| rng.below(n));
        let rows = &mut self.rows[r.id];
        let broken = r.broken(rows, row);
        let text = format!(
            "insert {} {{ id: {}, h: {}, k: {}{} }}",
            r.target(),
            row[0],
            r.field(row[1]),
            row[2],
            match r.id {
                0 => format!(", a: Age({})", row[2]),
                2 => ", z: 0".to_owned(),
                _ => String::new(),
            },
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
        let one = broke.as_ref().map_or(broken.first(), |c| broken.get(c));
        assert_eq!(broke.as_ref(), one, "{label}: {text}: breaks {broken:?}");
        if broken.is_empty() {
            rows.push(row);
        }
    }

    /// Draw a bundle over relations of a drawn version, given to an open when `shipped`.
    fn draw(&mut self, rng: &mut Rng, now: Instant, shipped: bool) -> Live {
        let version = self.versions.len() as u64;
        let of_live = self
            .live
            .first()
            .map(|l| l.pins)
            .filter(|_| rng.below(3) == 0);
        let pins = of_live.unwrap_or_else(|| match rng.below(3) {
            0 => rng.below(version) + 1,
            _ => version,
        });
        let mut uses = BTreeMap::new();
        let mut calls = vec!["query q () -> I64 = 1".to_owned()];
        for r in &self.versions[pins as usize - 1] {
            let how = match rng.below(9) {
                0..=3 if r.ctor.is_some() && rng.below(2) == 0 => Use::Other,
                0..=3 => Use::Read,
                4 => Use::Insert,
                5 => Use::Delete,
                _ => continue,
            };
            uses.insert(r.id, how);
            calls.push(entry(r, how));
        }
        self.made += 1;
        let name = format!("b{}x-1.0", self.made);
        let leased = !shipped && rng.below(2) == 0;
        let lease = if leased { " lease 5h" } else { "" };
        let pinned = &self.log[..pins as usize];
        let hash = (self.hashes.entry(pins)).or_insert_with(|| version_hash(pinned));
        let reg = bundle_of(&name, pinned.len(), hash, lease, &calls);
        Live {
            name,
            pins,
            uses,
            until: leased.then(|| now + 6 * HOUR),
            reg,
            shipped,
        }
    }

    /// Check `got`, the registration of `new`: refused exactly when it uses a relation split or
    /// dropped since, or one a rule of its version is dropped or changed over, which it names.
    fn registered(
        &mut self,
        new: Live,
        got: Result<(), Error>,
        label: &str,
        reached: &mut Reached,
    ) {
        let lost = self.lost(&new, self.last(), true);
        let old = &self.versions[new.pins as usize - 1];
        match got {
            Ok(()) => {
                let of = || format!("{label}: {new:#?} registers over {lost:?}: {:#?}", self.log);
                assert!(
                    lost.is_empty() && !new.untranslated(old, self.last()),
                    "{}",
                    of()
                );
                let every = Live {
                    uses: old.iter().map(|r| (r.id, Use::Read)).collect(),
                    ..new.clone()
                };
                reached.passed += usize::from(!self.lost(&every, self.last(), true).is_empty());
                self.live.push(new);
            }
            Err(Error::Rejected {
                reason: RejectReason::BundleStale { bundle, ctor },
            }) => {
                assert_eq!(new.name, bundle);
                let named = lost.iter().any(|((_, object), _)| *object == ctor);
                assert!(
                    named,
                    "{label}: {new:#?} is stale for {ctor}, not of {lost:?}"
                );
                reached.stale += 1;
            }
            Err(Error::Rejected {
                reason: RejectReason::Untranslatable { .. },
            }) if new.untranslated(old, self.last()) => {}
            Err(e) => panic!("{label}: {new:#?} loses {lost:?}: {e:?}: {:#?}", self.log),
        }
    }
}

/// Returns the bundle, the relation and the object of each line of `detail` that refuses a drop or
/// change for a live bundle.
fn blamed(detail: &str) -> BTreeSet<(String, (Object, String))> {
    let line = |l: &str| {
        let (_, l) = l.split_once("` is refused: bundle ")?;
        let (bundle, l) = l.split_once(", pinned at version ")?;
        let (_, l) = l.split_once(", reads or writes ")?;
        let (relation, l) = l.split_once(", which the ")?;
        let (object, _) = l.split_once(" ranges over; ")?;
        let (how, object) = object.split_once(' ')?;
        let how = if how == "changed" {
            "changed"
        } else {
            "dropped"
        };
        Some((
            bundle.to_owned(),
            ((how, object.to_owned()), relation.to_owned()),
        ))
    };
    detail.lines().filter_map(line).collect()
}

/// A drawn migration, the last text of the log of a [`World`], and what the model says of it.
struct Drawn {
    next: Vec<Rel>,
    reverts: bool,
    /// Each live bundle, with what of its version's rules over a relation it uses `next` drops or
    /// changes.
    lost: BTreeSet<(String, (Object, String))>,
    /// The live bundles a call of which has no translation to `next`.
    untranslated: BTreeSet<String>,
}

/// Draw a migration of the file on `rt`, and add its text to the log.
fn drawn(w: &mut World, rt: &SimRuntime, rng: &mut Rng, label: &str) -> Drawn {
    let now = w.last().to_vec();
    let version = w.versions.len() as u64;
    let mut text = "module app\n".to_owned();
    let mut next = Vec::new();
    for r in &now {
        let drawn = (rng.below(2) == 0).then(|| operator(rng, r, version + 1));
        let Some((to, op)) = drawn else {
            next.push(r.clone());
            continue;
        };
        if to.is_none() {
            let options = w.options(rng, None);
            let db = w.checked(open::open(rt, FILE, &Log::new(&w.log), &options), label);
            run(&db, &format!("delete x in {} where true", r.name)).unwrap();
            db.close().unwrap();
            w.rows[r.id].clear();
        }
        next.extend(to);
        text = format!("{text}{op}\n");
    }
    let revert = reverted(&w.versions).filter(|_| next.len() == now.len() && rng.below(3) == 0);
    let reverts = revert.is_some();
    if let Some(to) = revert {
        (next, text) = (to, format!("module app\nrevert {version:04}\n"));
    }
    w.log.push(text);
    Drawn {
        next,
        reverts,
        lost: BTreeSet::new(),
        untranslated: BTreeSet::new(),
    }
}

/// Apply to the file on `rt` a drawn migration, which is refused for the live bundles exactly when the
/// model says one uses what it drops or changes, naming each and what.
fn migrated(w: &mut World, rt: &SimRuntime, rng: &mut Rng, label: &str, reached: &mut Reached) {
    let mut m = drawn(w, rt, rng, label);
    let options = w.options(rng, None);
    for l in &w.live {
        let lost = w.lost(l, &m.next, false).into_iter();
        m.lost.extend(lost.map(|o| (l.name.clone(), o)));
        if l.untranslated(&w.versions[l.pins as usize - 1], &m.next) {
            m.untranslated.insert(l.name.clone());
        }
    }
    match open::open(rt, FILE, &Log::new(&w.log), &options) {
        Ok(db) => {
            applied(w, m, label, reached);
            w.answers(rt, &db, label, reached);
            db.close().unwrap();
        }
        Err(OpenError::MigrationRefused {
            reason:
                Error::Rejected {
                    reason: RejectReason::SchemaRefused { detail, .. },
                },
            ..
        }) => {
            refused(w, &m, &detail, label, reached);
            w.log.pop();
        }
        Err(e) => panic!("{label}: {e:?}: {:#?}, {:#?}", w.log, w.live),
    }
}

/// Take `w` past `m`, which applied: no live bundle holds it back, and every row satisfies the rules
/// of the version it makes.
fn applied(w: &mut World, m: Drawn, label: &str, reached: &mut Reached) {
    let of = || format!("{label}: {:#?}, {:#?}", w.log, w.live);
    let held = (&m.lost, &m.untranslated);
    assert!(
        held.0.is_empty() && held.1.is_empty(),
        "applies past {held:?}: {}",
        of()
    );
    assert!(m.next.iter().all(|r| r.holds(&w.rows[r.id])), "{}", of());
    for (why, l) in &w.gone {
        let held = !w.lost(l, &m.next, false).is_empty() && w.lost(l, w.last(), false).is_empty();
        *reached.released.entry(why).or_default() += usize::from(held);
    }
    for l in &w.live {
        let every = w.versions[l.pins as usize - 1].iter();
        let others = every.filter(|r| !l.uses.contains_key(&r.id));
        let others = Live {
            uses: others.map(|r| (r.id, Use::Read)).collect(),
            ..l.clone()
        };
        reached.ignored += usize::from(!w.lost(&others, &m.next, false).is_empty());
        for id in l.uses.keys() {
            let Some(new) = m.next.iter().find(|r| r.id == *id) else {
                continue;
            };
            let old = w.at(l.pins, *id).expect("its version has what it uses");
            let mut old = old.clone();
            old.marks.clear();
            for (_, object) in old.lost(new, &old) {
                *reached.marked.entry(kind(&object)).or_default() += 1;
            }
        }
    }
    let was = |r: &Rel| w.last().iter().find(|n| n.id == r.id).cloned();
    let renamed = |r: &Rel| was(r).is_some_and(|n| n.name != r.name);
    reached.renamed += usize::from(!w.live.is_empty() && m.next.iter().any(renamed));
    let split = |r: &Rel| was(r).is_some_and(|n| n.ctor != r.ctor && n.marks.contains(UNIQUE));
    reached.split += usize::from(m.next.iter().any(split));
    let text = w.log.last().expect("its text");
    let restated = ["define fn bad", "define fn over"]
        .iter()
        .any(|f| text.contains(f));
    let limits = |rels: &[Rel]| {
        rels.iter()
            .map(|r| (r.id, r.limit, r.age))
            .collect::<Vec<_>>()
    };
    let same = limits(w.last()) == limits(&m.next);
    reached.kept += usize::from(restated && same && !w.live.is_empty());
    w.versions.push(m.next);
}

/// Returns the kind of the object a refusal names `object`.
fn kind(object: &str) -> &'static str {
    let mut kinds = [RULE, UNIQUE, " key ", DOMAIN].into_iter();
    kinds.find(|k| object.contains(k)).expect("a kind")
}

/// Check that `m` is refused by `detail` for what the model says of it.
fn refused(w: &World, m: &Drawn, detail: &str, label: &str, reached: &mut Reached) {
    let shown = || format!("{label}: {detail}: {:#?}, {:#?}", w.log, w.live);
    let named = blamed(detail);
    if named.is_empty() {
        let untranslated = |l: &str| Some(l.strip_prefix("bundle ")?.split(' ').next()?.to_owned());
        let untranslated: BTreeSet<String> = detail.lines().filter_map(untranslated).collect();
        // What the migration's own text is refused for comes before the bundles, and what its rows
        // are refused for after them.
        let own = [" names it", "is the key of"]
            .iter()
            .any(|w| detail.contains(w));
        let rows = !m.next.iter().all(|r| r.holds(&w.rows[r.id]));
        let after = untranslated == m.untranslated;
        let after = after && (!untranslated.is_empty() || rows && m.lost.is_empty());
        assert!(own || after, "{:?}: {}", m.lost, shown());
        return;
    }
    assert_eq!(m.lost, named, "{}", shown());
    for (bundle, ((how, object), relation)) in &named {
        let kind = kind(object);
        *reached.refused.entry((how, kind)).or_default() += 1;
        let l = w.live.iter().find(|l| l.name == *bundle);
        let l = l.expect("a live bundle");
        let rel = m.next.iter().find(|r| r.name == *relation);
        let rel = rel.expect("a relation of the next version");
        let of = l.uses[&rel.id];
        reached.writers += usize::from(of == Use::Insert);
        reached.deleters += usize::from(of == Use::Delete);
        reached.others += usize::from(of == Use::Other);
        for (version, rels) in (1..).zip(&w.versions) {
            if rels
                .iter()
                .any(|r| r.id == rel.id && r.marks.contains(kind))
            {
                if version > l.pins {
                    reached.before += 1;
                } else {
                    reached.enabled += 1;
                }
            }
        }
        let keyed = w.last().iter().any(|r| r.id == rel.id && r.key == rel.key);
        reached.fallen += usize::from(kind == " key " && keyed);
    }
    let bundles: BTreeSet<&String> = named.iter().map(|(b, _)| b).collect();
    reached.several += usize::from(bundles.len() > 1);
    reached.reverts += usize::from(m.reverts);
}

/// Register, retire and insert in one session of the file on `rt`, opened by step `step`.
fn session(w: &mut World, rt: &SimRuntime, rng: &mut Rng, label: &str, reached: &mut Reached) {
    if w.live.len() < 4 && rng.below(3) == 0 {
        let new = w.draw(rng, rt.now(), true);
        let options = w.options(rng, Some(&new.reg));
        // A split since is an enabled constructor to a bundle that reads the relation whole.
        let of = |r: &&Rel| {
            let was = w.at(new.pins, r.id).expect("a relation of its version");
            new.uses.get(&r.id) == Some(&Use::Read) && r.ctor != was.ctor
        };
        let split = w.last().iter().find(of).map(|r| {
            let (Live { name, pins, .. }, ctor) = (&new, r.ctor.as_ref().expect("a constructor"));
            format!(
                "bundle {name}, pinned at version {pins}, reads {0} whole: {0}.{ctor} is enabled since",
                r.name
            )
        });
        let got = match open::open(rt, FILE, &Log::new(&w.log), &options) {
            Ok(db) => {
                db.close().unwrap();
                Ok(())
            }
            Err(OpenError::DowngradeRefused { cause }) => {
                assert_eq!(split, Some(cause), "{label}: {new:#?}");
                return;
            }
            Err(OpenError::RegistrationRefused { bundle, reason }) => {
                assert_eq!(new.name, bundle);
                reached.unopened += 1;
                Err(reason)
            }
            Err(e) => panic!("{label}: {e:?}"),
        };
        w.registered(new, got, label, reached);
    }
    let options = w.options(rng, None);
    let db = w.checked(open::open(rt, FILE, &Log::new(&w.log), &options), label);
    for _ in 0..4 {
        match rng.below(6) {
            0..=2 if w.live.len() < 4 => {
                let new = w.draw(rng, rt.now(), false);
                let got = register(&db, &new.reg);
                w.registered(new, got, label, reached);
            }
            3 if !w.live.is_empty() => {
                let gone = w.live.remove(0);
                run(&db, &format!("retire bundle {}", gone.name)).unwrap();
                w.gone.push(("retired", gone));
            }
            _ => w.insert(rng, &db, label),
        }
    }
    w.answers(rt, &db, label, reached);
    db.close().unwrap();
}

/// Dump the file on `rt`, restore it or compact it, and hold the copy to the same model.
fn copied(w: &mut World, rt: &SimRuntime, rng: &mut Rng, label: &str, reached: &mut Reached) {
    let options = w.options(rng, None);
    let source = w.checked(open::open(rt, FILE, &Log::new(&w.log), &options), label);
    if rng.below(3) == 0 {
        sleep(rt, 8 * HOUR);
        w.expire(rt.now());
    }
    run(&source, "dump to \"d\"").unwrap();
    source.close().unwrap();
    let archive = ArchiveTarget::path("d").unwrap();
    let options = open::options(2);
    let of = || format!("{label}: {:#?}, {:#?}", w.log, w.live);
    if rng.below(2) == 0 {
        let existing = OpenOptions {
            create: None,
            ..options
        };
        compact_in(rt.clone(), FILE, COPY, &existing).unwrap_or_else(|e| panic!("{e:?}: {}", of()));
        reached.compacted += usize::from(!w.live.is_empty());
    } else {
        restore_in(rt.clone(), &archive, COPY, RestorePoint::Latest, &options)
            .unwrap_or_else(|e| panic!("{e:?}: {}", of()));
        reached.restored += usize::from(!w.live.is_empty());
    }
    let options = w.options(rng, None);
    let copy = w.checked(open::open(rt, COPY, &Log::new(&w.log), &options), label);
    w.answers(rt, &copy, label, reached);
    for _ in 0..4 {
        w.insert(rng, &copy, label);
    }
    let found = api::query(&copy, "verify");
    assert!(found.is_empty(), "{label}: verify finds {found:?}");
    copy.close().unwrap();
}

/// Run on `rt` drawn migrations and sessions, each over the file opened anew, then copy the file.
fn case(rt: &SimRuntime, seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let rel = |id| Rel {
        id,
        name: format!("a{id}"),
        key: KEYS[usize::from(id == 1) * 2],
        unique: Some(1),
        rule: (id == 0).then_some(1),
        limit: 2,
        age: 3,
        ctor: (id == 2).then(|| "A".to_owned()),
        marks: BTreeSet::new(),
    };
    let mut w = World {
        versions: vec![(0..3).map(rel).collect()],
        log: vec![FIRST.to_owned()],
        live: Vec::new(),
        gone: Vec::new(),
        rows: vec![Vec::new(); 3],
        hashes: BTreeMap::new(),
        made: 0,
    };
    let grace = "set setting LeaseGrace = { grace: 1h }";
    let db = open::opened(rt, FILE, &Log::new(&w.log), &open::options(2));
    run(&db, grace).unwrap();
    for id in 0..9 {
        run(&db, &format!("insert hs {{ id: {id} }}")).unwrap();
    }
    db.close().unwrap();
    for step in 0..12 {
        let label = format!("seed {seed}, step {step}");
        if rng.below(5) == 0 {
            sleep(rt, 8 * HOUR);
        }
        w.expire(rt.now());
        if rng.below(2) == 0 {
            migrated(&mut w, rt, &mut rng, &label, reached);
        } else {
            session(&mut w, rt, &mut rng, &label, reached);
        }
    }
    let label = format!("seed {seed}, the copy");
    copied(&mut w, rt, &mut rng, &label, reached);
}

/// The seeds of every run, which meet each floor sooner than the first ones do.
const SEEDS: [u64; 4] = [20183, 20841, 22358, 23232];

/// The seeds the nextest profile `deep` adds.
const MORE: Range<u64> = 0..30;

/// Contract: a migration that drops a constraint, a unique or a key, or by whose end a constraint
/// or the domain of a newtype means otherwise, is refused exactly while a live bundle pinned at a
/// version that has it, not deprecated, uses its relation, and names each such bundle and object; a
/// registration is refused exactly when its version has such an object since dropped or changed. So
/// every open succeeds, a restored and a compacted file's too, and what a live bundle reads
/// satisfies every rule of the version it pins promises. A key is kept by one of fewer of its
/// fields and by a unique of them over every constructor. The catalog gives as deprecated what the
/// operators left so.
///
/// Space: 12 drawn steps, some after 8 hours, each a migration of up to three relations by a rekey,
/// a unique or a constraint added or dropped, one of them or a domain deprecated or enabled, the
/// function a constraint or a domain calls redefined, or dropped and defined again, to another body
/// or the same, a rename, a split or a drop, or a revert of the last migration; or a session of
/// four acts: the registration of a bundle pinned at any version that reads, inserts into, deletes
/// from or ignores each relation, by a role, some for a lease of 5 hours, or by the open, up to
/// four live at once, the retirement of the one registered first, or an insert. An open now and
/// then ships a bundle no more.
#[test]
fn a_drop_is_refused_exactly_while_a_live_bundle_uses_what_it_ranges_over() {
    let mut reached = Reached::default();
    let more = MORE.filter(|_| every_case());
    draw_until(SEEDS.into_iter().chain(more), 200..260, &mut |seed| {
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| case(&rt, seed, &mut reached));
        floors(&reached).iter().any(|(_, n)| *n == 0)
    });
    for (what, count) in floors(&reached) {
        assert_reached(what, count, 1);
    }
}

/// Returns what the search must reach, with how often it did.
fn floors(r: &Reached) -> Vec<(&'static str, usize)> {
    let refused = |how, kind| r.refused.get(&(how, kind)).copied().unwrap_or_default();
    let marked = |kind| r.marked.get(kind).copied().unwrap_or_default();
    let released = |why| r.released.get(why).copied().unwrap_or_default();
    vec![
        ("a drop of a unique refused", refused("dropped", " unique ")),
        ("a relaxing rekey refused", refused("dropped", " key ")),
        (
            "a drop of a constraint refused",
            refused("dropped", "constraint"),
        ),
        ("a redefinition refused", refused("changed", "constraint")),
        ("one of a domain refused", refused("changed", "domain")),
        ("a drop of a deprecated unique", marked(UNIQUE)),
        ("one of a deprecated constraint", marked(RULE)),
        ("a change of a deprecated domain", marked(DOMAIN)),
        ("one refused for a bundle from before the mark", r.before),
        ("one refused for a bundle from after an enable", r.enabled),
        ("a drop of a unique that stands for a key refused", r.fallen),
        ("a redefinition back beside a live bundle", r.kept),
        ("a refusal naming several bundles", r.several),
        ("a refusal for a bundle that only inserts", r.writers),
        ("one that only deletes", r.deleters),
        ("one that reads only the other constructor", r.others),
        ("a revert refused", r.reverts),
        ("a drop beside a live bundle of another relation", r.ignored),
        ("a drop past a retired bundle", released("retired")),
        ("a drop past a superseded bundle", released("superseded")),
        ("a drop past an expired bundle", released("expired")),
        ("a registration refused for a drop", r.stale),
        ("a registration past a drop it does not use", r.passed),
        ("a registration an open refuses", r.unopened),
        ("a rename under a live bundle", r.renamed),
        ("a split under a deprecated unique", r.split),
        ("an answer through an earlier version", r.answered),
        ("a restore with a live bundle", r.restored),
        ("a compaction with one", r.compacted),
    ]
}

/// Contract: a lease that ran out before a migration that drops what its bundle relies on stays
/// expired, though the clock is then set back to before it ended.
#[test]
fn a_lease_a_drop_was_judged_past_stays_expired_when_the_clock_is_set_back() {
    let first = "module app\nadd module app\nadd type X = { id: I64, h: I64 }\nadd relation xs : X key id\n  unique (h)\n";
    let dropped = "module app\ndrop unique (h) in xs\n";
    let logs = [first, dropped].map(str::to_owned);
    let calls = ["query q () -> Set I64 = from x in xs select x.h".to_owned()];
    let reg = bundle_of("w-1.0", 1, &version_hash(&logs[..1]), " lease 5h", &calls);
    let mut sim = Sim::new(7, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new(&logs[..1]), &open::options(2));
        run(&db, "set setting LeaseGrace = { grace: 1h }").unwrap();
        register(&db, &reg).unwrap();
        db.close().unwrap();
        sleep(&rt, 8 * HOUR);
        let db = open::opened(&rt, FILE, &Log::new(&logs), &open::options(2));
        run(&db, "insert xs from [X { id: 1, h: 1 }, X { id: 2, h: 1 }]").unwrap();
        db.close().unwrap();
    });
    let back = Config {
        wall_origin: Config::default().wall_origin + HOUR,
        ..Config::default()
    };
    let mut sim = Sim::with_files(8, back, sim.files());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new(&logs), &open::options(2));
        let bound = db.registered("w-1.0").map(drop);
        let Err(Error::Rejected {
            reason: RejectReason::BundleExpired { bundle, .. },
        }) = bound
        else {
            panic!("{bound:?}");
        };
        assert_eq!("w-1.0", bundle);
        db.close().unwrap();
    });
}

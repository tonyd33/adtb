use std::collections::{BTreeMap, BTreeSet};

use super::ids::{Desc, by_desc, type_name};
use super::revert::headed;
use super::*;
use crate::evolve::resolved::Reached;
use crate::ids::{Obj, Space};

/// The fixture holding the source the cases start from, the operators refused alone on it, and
/// the cases of reverts after later migrations; its format is its header.
const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/reverts/cases.txt");

/// A case of the fixture: a migration, after those it needs first, and its revert.
#[derive(Default)]
struct Case {
    label: String,
    /// The migrations applied before the case's, in order.
    first: Vec<String>,
    text: String,
    /// A migration applied after the case's and before its revert.
    then: Option<String>,
    /// The migration that takes the source before the case to the one its revert restores.
    expect: Option<String>,
    /// The `fill` clauses its revert states.
    fills: Vec<String>,
    /// The reason its revert is refused for, with the placeholders the fixture states.
    refused: Option<String>,
}

impl Case {
    /// Returns the first line of the case's operators, then its label.
    fn name(&self) -> String {
        let line = self.text.lines().nth(1).unwrap_or_default();
        format!("{line} [{}]", self.label)
    }
}

/// The source of the fixture, the operators it states refused alone, and its cases.
struct Fixture {
    start: Source,
    alone: Vec<String>,
    cases: Vec<Case>,
}

/// Returns the fixture read from [`FIXTURE`]. Fail on a block it does not read.
fn fixture() -> Fixture {
    let text = std::fs::read_to_string(FIXTURE).unwrap_or_else(|e| panic!("{FIXTURE}: {e}"));
    let (mut schema, mut setup) = (String::new(), Vec::new());
    let mut start = Fixture {
        start: Source::default(),
        alone: Vec::new(),
        cases: Vec::new(),
    };
    let mut packages = Vec::new();
    let mut lines = text.lines().filter(|l| !l.starts_with('#')).peekable();
    while let Some(head) = lines.next() {
        let mut body = String::new();
        while let Some(l) = lines.next_if(|l| l.starts_with("  ")) {
            body.push_str(&l[2..]);
            body.push('\n');
        }
        let (word, rest) = head.split_once(' ').unwrap_or((head, ""));
        let case = start.cases.last_mut();
        match (word, case) {
            ("", _) => {}
            ("schema", _) => schema = body,
            ("package", _) => packages.push((rest.to_string(), body.trim_end().to_string())),
            ("setup", _) => setup.push(headed(&body)),
            ("alone", _) => start.alone.push(body.trim_end().to_string()),
            ("case", _) => start.cases.push(Case {
                label: rest.to_string(),
                ..Case::default()
            }),
            ("after", Some(c)) => c.first.push(headed(&body)),
            ("migrate", Some(c)) => c.text = headed(&body),
            ("then", Some(c)) => c.then = Some(headed(&body)),
            ("expect", Some(c)) => c.expect = Some(headed(&body)),
            ("fill", Some(c)) => {
                let more: String = body.lines().map(|l| format!("\n  {l}")).collect();
                c.fills.push(format!("{rest}{more}"));
            }
            ("refused", Some(c)) => c.refused = Some(rest.to_string()),
            _ => panic!("{FIXTURE}: `{head}` is no block or section of a case"),
        }
    }
    start.start = source(&schema);
    start.start.packages.extend(packages);
    for t in setup {
        let s = migrate(&start.start, &t).unwrap_or_else(|e| panic!("{t}\nrefused: {e:?}"));
        start.start = s;
    }
    start
}

/// What of a source a revert must restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Aspect {
    /// The declarations and their texts.
    Decls,
    /// The user modules and the installed ones.
    Modules,
    /// The stage of each constructor relation's write state.
    States,
    /// The stage of each value-level constructor's write state.
    ValueStates,
    /// The privileges each role holds, by the names of what they name.
    Grants,
    /// The catalog id of each object.
    Ids,
    /// A migration that applied does not resolve.
    Unresolved,
}

/// Returns the declarations of `s` by their meaning, as [`meaning::decls`] gives them.
fn decls(s: &Source) -> Vec<(String, String)> {
    meaning::decls(&s.decls)
}

/// A schema object with a catalog id: a clause of a relation by the relation and the clause's
/// text, and for a default the field it fills; any other by its description.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Object {
    Named(Desc),
    Clause(Space, String, String, Option<Desc>),
}

impl Object {
    fn space(&self) -> Space {
        match self {
            Object::Named(d) => d.space(),
            Object::Clause(space, ..) => *space,
        }
    }
}

/// The texts of the clauses of a relation declaration: its uniques and indexes, its defaults
/// and its computed fields, each in written order.
#[derive(Default)]
struct Clauses {
    indexes: Vec<String>,
    defaults: Vec<String>,
    computed: Vec<String>,
}

fn clauses(s: &Source, relation: &str) -> Option<Clauses> {
    let (m, name) = relation.split_once("::").expect("a qualified relation");
    let i = s.find("relation", m, name)?;
    let (_, all) = meaning::relation_clauses(&s.decls[i].text);
    let mut out = Clauses::default();
    for clause in all {
        match clause.split(' ').next() {
            Some("unique" | "interval" | "index") => out.indexes.push(clause),
            Some("default") => out.defaults.push(clause),
            Some("computed") => out.computed.push(clause),
            _ => {}
        }
    }
    Some(out)
}

/// Returns every object of `s` that has a catalog id, with its id, a clause after the first of
/// the same text numbered in written order.
fn objects(s: &Source, what: &str) -> BTreeMap<Object, u64> {
    let schema = s
        .schema()
        .unwrap_or_else(|e| panic!("{what}: builds: {e:?}"));
    let mut texts: BTreeMap<String, Option<Clauses>> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (d, id) in by_desc(&schema, what) {
        let mut clause = |r: &str, pick: fn(&Clauses) -> &Vec<String>, at: usize| {
            let c = texts.entry(r.to_string()).or_insert_with(|| clauses(s, r));
            c.as_ref().map(|c| {
                pick(c)
                    .get(at)
                    .unwrap_or_else(|| panic!("{what}: `{r}` has no clause {at} of {d:?}"))
                    .clone()
            })
        };
        let user = match &d {
            Desc::Index(r, at) => clause(r, |c| &c.indexes, *at)
                .map(|t| Object::Clause(Space::Index, r.clone(), t, None)),
            Desc::Default(r, f) => texts
                .entry(r.to_string())
                .or_insert_with(|| clauses(s, r))
                .as_ref()
                .map(|c| {
                    let value = default_value(&c.defaults, f)
                        .unwrap_or_else(|| panic!("{what}: `{r}` has no default of {f:?}"));
                    Object::Clause(Space::Default, r.clone(), value, Some((**f).clone()))
                }),
            Desc::Computed(r, at) => clause(r, |c| &c.computed, *at)
                .map(|t| Object::Clause(Space::Computed, r.clone(), t, None)),
            _ => None,
        };
        let mut o = user.unwrap_or_else(|| Object::Named(d.clone()));
        if let Object::Clause(_, _, text, _) = &mut o {
            let written = text.clone();
            let mut n = 1;
            while out.contains_key(&o) {
                n += 1;
                if let Object::Clause(_, _, text, _) = &mut o {
                    *text = format!("{written} #{n}");
                }
            }
        }
        if let Some(other) = out.insert(o.clone(), id) {
            panic!("{what}: {o:?} holds {other} and {id}");
        }
    }
    out
}

/// Returns the value of the clause of `defaults`, `default` clauses with their tokens joined by
/// spaces, that fills field `f`.
fn default_value(defaults: &[String], f: &Desc) -> Option<String> {
    let Desc::Field(_, ctor, name) = f else {
        return None;
    };
    defaults.iter().find_map(|d| {
        let (target, value) = d.strip_prefix("default ")?.split_once(" = ")?;
        let fills = match target.split_once(" . ") {
            Some((c, x)) => Some(c) == ctor.as_deref() && x == name,
            None => target == name,
        };
        fills.then(|| value.to_string())
    })
}

/// Returns object `o` with the number a twin clause takes cut.
fn unnumbered(o: &Object) -> Object {
    match o {
        Object::Clause(space, r, text, d) => {
            let text = match text.rsplit_once(" #") {
                Some((t, n)) if n.parse::<usize>().is_ok() => t,
                _ => text,
            };
            Object::Clause(*space, r.clone(), text.to_string(), d.clone())
        }
        o => o.clone(),
    }
}

/// Returns the ids of the objects of `m` that `d` describes with the number a twin takes cut,
/// in written order.
fn twins(m: &BTreeMap<Object, u64>, d: &Object) -> Vec<u64> {
    let mut found: Vec<(usize, u64)> = m
        .iter()
        .filter(|(o, _)| unnumbered(o) == *d)
        .map(|(o, &id)| {
            let n = match o {
                Object::Clause(_, _, text, _) => text
                    .rsplit_once(" #")
                    .and_then(|(_, n)| n.parse().ok())
                    .unwrap_or(1),
                _ => 1,
            };
            (n, id)
        })
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, id)| id).collect()
}

/// Returns object `o` with the constructor of a field cut, so a header field and a field of a
/// constructor of one type and name compare equal.
fn unowned(o: &Object) -> Object {
    match o {
        Object::Named(Desc::Field(t, _, f)) => {
            Object::Named(Desc::Field(t.clone(), None, f.clone()))
        }
        o => o.clone(),
    }
}

/// The objects a privilege names, with ids replaced by the objects that hold them, and lists
/// of constructors and fields as sets.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Privilege {
    Read(Target, BTreeSet<Option<Object>>, bool),
    Insert(Target),
    Update(Target, BTreeSet<Option<Object>>, bool),
    Delete(Target),
    Retag(
        Box<(Target, Target)>,
        BTreeSet<(Option<Object>, Option<Object>)>,
    ),
    CallFn(Option<Object>),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Whole(Option<Object>),
    Ctors(Option<Object>, BTreeSet<Option<Object>>),
    Set(Option<Object>, Option<Object>),
}

/// A privilege as a role holds it: role, privilege, grant option and dormancy.
type Held = (String, Privilege, bool, bool);

fn grants(s: &Source, objects: &BTreeMap<Object, u64>) -> Vec<Held> {
    let by_id: BTreeMap<Obj, &Object> = objects
        .iter()
        .map(|(o, id)| (o.space().obj(*id), o))
        .collect();
    let of = |space: Space, id: u64| by_id.get(&Obj { space, id }).map(|o| (*o).clone());
    let shared = |id: &u64| of(Space::Shared, *id);
    let target = |t: &GrantTarget| {
        let rel = shared(&t.relation);
        match &t.sel {
            GrantSel::Whole => Target::Whole(rel),
            GrantSel::Ctors(cs) => Target::Ctors(rel, cs.iter().map(shared).collect()),
            GrantSel::Set(set) => Target::Set(rel, of(Space::Set, *set)),
        }
    };
    let fields = |fs: &GrantFields| fs.ids.iter().map(|id| of(Space::Field, *id)).collect();
    let mut out: Vec<Held> = s
        .grants
        .iter()
        .map(|g| {
            let p = match &g.privilege {
                Granted::Read(t, fs) => Privilege::Read(target(t), fields(fs), fs.listed),
                Granted::Insert(t) => Privilege::Insert(target(t)),
                Granted::Update(t, fs) => Privilege::Update(target(t), fields(fs), fs.listed),
                Granted::Delete(t) => Privilege::Delete(target(t)),
                Granted::Retag(a, b, except) => Privilege::Retag(
                    Box::new((target(a), target(b))),
                    except
                        .iter()
                        .map(|CtorPair { from: x, to: y }| (shared(x), shared(y)))
                        .collect(),
                ),
                Granted::CallFn(f) => Privilege::CallFn(of(Space::Function, *f)),
            };
            (g.role.clone(), p, g.grant_option, g.dormant)
        })
        .collect();
    out.sort();
    out
}

/// Returns how the ids `on` of the objects of `now`, after a revert of the operator that took `was`
/// to `mid`, differ from those `ow` of `was`: an object `mid` holds the id of keeps it, the objects
/// `mid` lacks are created again by the inverse with ids its space gave out after `mid`, a type
/// before its constructors and constructors in listed order, and an object a later migration
/// created, whose id in `was` `base` does not hold, keeps the id `mid` gives it. A field `mid`
/// describes under another part of its type (a header field the revert makes a record field) is
/// matched by type and name among the objects whose ids a later migration gave: ids `mid` holds and
/// `cased`, the source after the case, and `base` do not. Twins, clauses of one text, are compared
/// as a sequence in written order: those of `now` that `base` lacks against those of `mid` a later
/// migration gave.
fn id_changes(
    [ow, on]: [&BTreeMap<Object, u64>; 2],
    mid: &Source,
    now: &Source,
    [base, cased]: [&Source; 2],
) -> Vec<(Aspect, String)> {
    let om = objects(mid, "after the operator");
    let held_base: BTreeSet<Obj> = objects(base, "before the case")
        .iter()
        .map(|(o, id)| o.space().obj(*id))
        .collect();
    let held = |m: &BTreeMap<Object, u64>| -> BTreeSet<Obj> {
        m.iter().map(|(o, id)| o.space().obj(*id)).collect()
    };
    let (held_was, held_mid) = (held(ow), held(&om));
    let held_cased = held(&objects(cased, "after the case"));
    let later = |o: &Object, id: u64| {
        !held_cased.contains(&o.space().obj(id)) && !held_base.contains(&o.space().obj(id))
    };
    let mut out = Vec::new();
    let mut twinned = BTreeSet::new();
    for (o, &id) in ow {
        let got = on.get(o).copied();
        if !held_base.contains(&o.space().obj(id)) {
            let d = unnumbered(o);
            if [ow, &om, on].iter().any(|m| twins(m, &d).len() > 1) {
                if twinned.insert(d.clone()) {
                    let want: Vec<u64> = twins(&om, &d)
                        .into_iter()
                        .filter(|&i| later(&d, i))
                        .collect();
                    let now: Vec<u64> = twins(on, &d)
                        .into_iter()
                        .filter(|&i| !held_base.contains(&d.space().obj(i)))
                        .collect();
                    if now != want {
                        out.push(format!(
                            "{d:?}, twins created by a later migration, hold {now:?} in written order, not {want:?}"
                        ));
                    }
                }
                continue;
            }
            let want = later_id(&om, o, &later);
            if want.is_none() || got != want {
                out.push(format!("{o:?}, created by a later migration, keeps no id"));
            }
        } else if held_mid.contains(&o.space().obj(id)) {
            if got != Some(id) {
                out.push(format!("{o:?} keeps no id"));
            }
        } else if got.is_some_and(|g| {
            held_was.contains(&Obj {
                space: o.space(),
                id: g,
            }) || held_mid.contains(&o.space().obj(g))
        }) {
            out.push(format!("{o:?} is created again with an id held before"));
        } else if got.is_none() {
            out.push(format!("{o:?} is gone"));
        }
    }
    for o in on.keys() {
        if !ow.contains_key(o) {
            out.push(format!("{o:?} is new"));
        }
    }
    out.extend(fresh_order([mid, now], on, &held_was, &held_mid));
    out.extend(ctor_order(now, on, &held_was, &held_mid));
    out.into_iter().map(|l| (Aspect::Ids, l)).collect()
}

/// Returns the id `mid` gives `o`, or else the one id a later migration gave an object of `mid`
/// that differs from `o` only in the part of its type that holds it.
fn later_id(
    mid: &BTreeMap<Object, u64>,
    o: &Object,
    later: &dyn Fn(&Object, u64) -> bool,
) -> Option<u64> {
    if let Some(&m) = mid.get(o) {
        return Some(m);
    }
    let mut moved = mid
        .iter()
        .filter(|(m, i)| unowned(m) == unowned(o) && later(m, **i));
    match (moved.next(), moved.next()) {
        (Some((_, &i)), None) => Some(i),
        _ => None,
    }
}

/// Returns each id space of `now` whose ids neither `was` nor `mid` held do not lie between the
/// next id of `mid` and that of `now`.
fn fresh_order(
    [mid, now]: [&Source; 2],
    on: &BTreeMap<Object, u64>,
    held_was: &BTreeSet<Obj>,
    held_mid: &BTreeSet<Obj>,
) -> Vec<String> {
    let mut fresh: BTreeMap<Space, Vec<u64>> = BTreeMap::new();
    for (o, &id) in on {
        if !held_was.contains(&o.space().obj(id)) && !held_mid.contains(&o.space().obj(id)) {
            fresh.entry(o.space()).or_default().push(id);
        }
    }
    let mut out = Vec::new();
    for (space, ids) in fresh {
        let first = mid.next.get(&space).copied().unwrap_or(1024);
        let end = now.next.get(&space).copied().unwrap_or(1024);
        if ids.iter().any(|id| !(first..end).contains(id)) {
            out.push(format!(
                "{space:?}: the ids created again are not the next ones"
            ));
        }
    }
    out
}

/// Returns each type of `now` whose constructors, created again, do not take ids in listed
/// order after the type's.
fn ctor_order(
    now: &Source,
    on: &BTreeMap<Object, u64>,
    held_was: &BTreeSet<Obj>,
    held_mid: &BTreeSet<Obj>,
) -> Vec<String> {
    let schema = now.schema().unwrap_or_else(|e| panic!("builds: {e:?}"));
    let fresh = |id: u64| {
        !held_was.contains(&Space::Shared.obj(id)) && !held_mid.contains(&Space::Shared.obj(id))
    };
    let mut out = Vec::new();
    for (i, t) in schema.types.iter().enumerate() {
        let name = type_name(&schema, TypeId(i as u32));
        let ty = on.get(&Object::Named(Desc::Type(name.clone()))).copied();
        let ctors: Vec<u64> = t
            .ctors()
            .iter()
            .filter_map(|c| on.get(&Object::Named(Desc::Ctor(name.clone(), c.name.clone()))))
            .copied()
            .filter(|&id| fresh(id))
            .collect();
        let after_type = ty.is_none_or(|ty| !fresh(ty) || ctors.iter().all(|&c| c > ty));
        if !after_type || ctors.windows(2).any(|w| w[0] > w[1]) {
            out.push(format!(
                "{name}: its constructors are created again out of order"
            ));
        }
    }
    out
}

/// Returns each difference of `now`, the revert of the operator that took `was` to `mid`, from
/// `was`, the objects whose ids `was` holds and `base` does not being those a later migration
/// created.
fn differences(
    was: &Source,
    mid: &Source,
    now: &Source,
    sources: [&Source; 2],
) -> Vec<(Aspect, String)> {
    let mut out = Vec::new();
    let (dw, dn) = (decls(was), decls(now));
    for (m, t) in dw.iter().filter(|d| !dn.contains(d)) {
        out.push((Aspect::Decls, format!("-[{m}] {t}")));
    }
    for (m, t) in dn.iter().filter(|d| !dw.contains(d)) {
        out.push((Aspect::Decls, format!("+[{m}] {t}")));
    }
    if (&was.modules, &was.installed) != (&now.modules, &now.installed) {
        out.push((
            Aspect::Modules,
            format!(
                "{:?} {:?} -> {:?} {:?}",
                was.modules, was.installed, now.modules, now.installed
            ),
        ));
    }
    let (sw, sn) = (named_states(was), named_states(now));
    for (aspect, a, b) in [
        (Aspect::States, &sw.0, &sn.0),
        (Aspect::ValueStates, &sw.1, &sn.1),
    ] {
        let keys: BTreeSet<&StateNames> = a.keys().chain(b.keys()).collect();
        for k in keys {
            let (x, y) = (a.get(k).map(|s| s.stage), b.get(k).map(|s| s.stage));
            if x != y {
                out.push((aspect, format!("{k:?} {x:?} -> {y:?}")));
            }
        }
    }
    let (ow, on) = (objects(was, "before"), objects(now, "after the revert"));
    let (gw, gn) = (grants(was, &ow), grants(now, &on));
    for g in gw.iter().filter(|g| !gn.contains(g)) {
        out.push((Aspect::Grants, format!("-{g:?}")));
    }
    for g in gn.iter().filter(|g| !gw.contains(g)) {
        out.push((Aspect::Grants, format!("+{g:?}")));
    }
    out.extend(id_changes([&ow, &on], mid, now, sources));
    out
}

/// Returns each object an operator of `logged` resolves to, `ops` in order, that neither the
/// source before the operator nor the next source after it that builds holds, `states` being the
/// source before the first operator and after each, and `next` the source after the migration.
fn outside(logged: &Logged, states: Vec<Source>, next: &Source, ops: &[ResolvedOp]) -> Vec<String> {
    let mut sources = states;
    sources.push(next.clone());
    let held = |s: &Source| -> BTreeSet<Reached> {
        s.ids
            .iter()
            .map(|(k, &id)| Reached::Object(k.kind().space(), id))
            .chain(s.modules.iter().cloned().map(Reached::Module))
            .collect()
    };
    let mut out = Vec::new();
    for (k, op) in ops.iter().enumerate() {
        let after = sources[k + 1..]
            .iter()
            .find(|s| s.schema().is_ok())
            .expect("the source after the migration builds");
        let around = &held(&sources[k]) | &held(after);
        for o in op.operands() {
            if !around.contains(&o) {
                let shown = logged.text()[logged.operators()[k].span.range()]
                    .lines()
                    .next()
                    .unwrap_or_default();
                out.push(format!(
                    "`{shown}` resolves to {o:?}, held by no source around it"
                ));
            }
        }
    }
    out
}

/// The messages of a refused migration.
#[derive(Debug, PartialEq)]
struct Refused(Vec<String>);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

/// Apply migration `text` to `src`, recording in `unresolved` why it does not resolve when it
/// applies, each object an operator resolves to that neither the source before it nor the next
/// that builds after it holds, and each name of its text outside its operators.
fn resolving(
    src: &Source,
    text: &str,
    unresolved: &mut Vec<(Aspect, String)>,
) -> Result<Source, Vec<String>> {
    let next = migrate(src, text)?;
    let logged = next.log.last().expect("a migration is logged");
    let replay = match model::replay(logged) {
        Ok(replay) => replay,
        Err(Failed::Refused(ds)) => {
            unresolved.extend(ds.into_iter().map(|d| (Aspect::Unresolved, d.message)));
            return Ok(next);
        }
        Err(Failed::Broken(d)) => panic!("{}", d.message),
    };
    match &replay.names {
        Ok(names) => {
            let ops: Vec<Span> = logged.operators().iter().map(|o| o.span).collect();
            unresolved.extend(
                names
                    .spans()
                    .filter(|s| !ops.iter().any(|o| o.start <= s.start && s.end <= o.end))
                    .map(|s| {
                        let at = format!("a name at {s:?} lies outside every operator");
                        (Aspect::Unresolved, at)
                    }),
            );
        }
        Err(ds) => {
            let why = ds.iter().map(|d| (Aspect::Unresolved, d.message.clone()));
            unresolved.extend(why);
        }
    }
    let ops = replay.got.resolved();
    unresolved.extend(
        outside(logged, replay.states(), &next, &ops)
            .into_iter()
            .map(|o| (Aspect::Unresolved, o)),
    );
    Ok(next)
}

/// Returns what case `c` over `start` shows otherwise than it states: a migration before its
/// revert refused, a revert refused, each difference of the source a revert leaves from the one
/// it restores, and each migration that applies but does not resolve. Fail when its revert is
/// refused other than as it states.
fn judged(start: &Source, c: &Case) -> Vec<String> {
    let mut unresolved = Vec::new();
    let mut was = start.clone();
    for first in &c.first {
        match resolving(&was, first, &mut unresolved) {
            Ok(s) => was = s,
            Err(e) => return vec![format!("`{first}` is refused: {e:?}")],
        }
    }
    let before = format!("{:04}", was.log.last().map_or(0, Logged::number));
    let mid = match resolving(&was, &c.text.replace("{first}", &before), &mut unresolved) {
        Ok(s) => s,
        Err(e) => return vec![format!("it is refused: {e:?}")],
    };
    let number = mid.log.last().expect("the case is logged").number();
    let (base, cased) = (was.clone(), mid.clone());
    let (mid, target) = match &c.then {
        None => (mid, was),
        Some(then) => {
            let applied = resolving(&mid, then, &mut unresolved).and_then(|m| {
                let target = match &c.expect {
                    Some(e) => migrate(&was, e)?,
                    None => was,
                };
                Ok((m, target))
            });
            match applied {
                Ok(both) => both,
                Err(e) => return vec![format!("`{then}` or its expectation is refused: {e:?}")],
            }
        }
    };
    let fills: String = c.fills.iter().map(|f| format!("\n  fill {f}")).collect();
    let revert = format!("module auth\nrevert {number:04}{fills}");
    let got = resolving(&mid, &revert, &mut unresolved);
    let mut out: Vec<String> = match (got, &c.refused) {
        (got, Some(reason)) => {
            let reason = reason
                .replace("{case}", &format!("{number:04}"))
                .replace("{first}", &before)
                .replace("{then}", &format!("{:04}", number + 1));
            let want = Refused(vec![reason.clone()]);
            adtb_testkit::refused_as(got.map_err(Refused), &want, &reason);
            Vec::new()
        }
        (Ok(now), None) => differences(&target, &mid, &now, [&base, &cased])
            .into_iter()
            .map(|(a, d)| format!("{a:?}: {d}"))
            .collect(),
        (Err(e), None) => vec![format!("its revert is refused: {e:?}")],
    };
    out.extend(unresolved.into_iter().map(|(a, d)| format!("{a:?}: {d}")));
    out
}

/// The operators whose revert the search over generated migrations does not judge, each of
/// which a case of the fixture reverts.
const UNDRAWN: [&str; 3] = ["\nrekey ", "\ninstall ", "\nuninstall "];

/// Each case of the fixture, over its source: its revert restores the source before it, with
/// the case's `expect` applied when it states one, or is refused for the reason it states, and
/// each migration that applies resolves.
#[test]
fn a_revert_after_later_migrations_restores_its_source_or_is_refused_as_stated() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = fixture();
    let next = AtomicUsize::new(0);
    let judge = || {
        let mut out = Vec::new();
        while let Some(c) = f.cases.get(next.fetch_add(1, Ordering::Relaxed)) {
            let name = c.name();
            out.extend(
                judged(&f.start, c)
                    .into_iter()
                    .map(|d| format!("`{name}`: {d}")),
            );
        }
        out
    };
    let failures: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..SEARCHING).map(|_| scope.spawn(judge)).collect();
        (workers.into_iter())
            .flat_map(|w| w.join().expect("a judging thread"))
            .collect()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let stated = f.cases.iter().filter(|c| c.refused.is_some()).count();
    assert!(
        stated > 0 && stated < f.cases.len(),
        "the fixture holds cases of both outcomes: {stated} refused of {}",
        f.cases.len()
    );
    for op in UNDRAWN {
        let restores = |c: &Case| c.refused.is_none() && c.text.contains(op);
        assert!(
            f.cases.iter().any(restores),
            "no case restores the source after `{op}`"
        );
    }
}

/// Returns each script under the engine's script corpus, as its path and text.
fn scripts() -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adtb-sim/scripts"
    ))];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("the script directory reads") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "test") {
                let text = std::fs::read_to_string(&path).expect("a script reads");
                out.push((path, text));
            }
        }
    }
    out.sort();
    out
}

/// Returns the migrations of the `migrate` directives of `script` that apply to the version
/// before them, in order, each starting at its `module` line.
fn script_migrations(script: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut inside = false;
    for line in script.lines() {
        if line == "migrate" || (line.starts_with("migrate ") && !line.starts_with("migrate at ")) {
            inside = true;
            continue;
        }
        match line.strip_prefix("  ") {
            Some(body) if inside => {
                if body.starts_with("module ") {
                    out.push(String::new());
                }
                if let Some(m) = out.last_mut() {
                    m.push_str(body);
                    m.push('\n');
                }
            }
            _ => inside = false,
        }
    }
    out
}

/// How many threads a search over the fixture or the script corpus runs on.
const SEARCHING: usize = 4;

/// What the laws over one migration saw.
#[derive(Default)]
struct Seen {
    applied: usize,
    refused: usize,
    revert_steps: usize,
}

/// Returns `text` as its tokens joined by single spaces.
fn token_form(text: &str) -> String {
    tokens(text)
        .into_iter()
        .map(|(_, r)| &text[r])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Apply migration `text` to `src` and check the laws a migration keeps, counting what it saw in
/// `seen`. Returns the source it leaves, when it applies.
///
/// The laws:
/// - Ids are fresh: `next` of each space never falls, and an id the result holds that `src` did
///   not is drawn from `src`'s `next` of its space and is below the result's.
/// - Each step of an applied `revert` states its row maps and resolves against the step before
///   it, and its last step leaves the source the revert leaves.
/// - Each recheck failure in text an operator copied points to text whose tokens are those of
///   the span of the migration it names.
/// - Each refusal of an operator lies within that operator's span.
fn lawful(src: &Source, text: &str, seen: &mut Seen) -> Option<Source> {
    let m = parse_migration(text, Options::default()).ok().ok()?;
    match src.record(&m, text) {
        Ok(Migrated {
            source: next,
            recorded,
            ..
        }) => {
            seen.applied += 1;
            for (space, &n) in &src.next {
                assert!(
                    next.next.get(space).is_some_and(|&m| m >= n),
                    "{text}\nnext of {space:?} falls"
                );
            }
            let held: BTreeSet<Obj> = src
                .ids
                .iter()
                .map(|(k, &id)| k.kind().space().obj(id))
                .collect();
            for (k, &id) in &next.ids {
                let space = k.kind().space();
                if id < crate::ids::FIRST_LOG_ID || held.contains(&Obj { space, id }) {
                    continue;
                }
                let from = src
                    .next
                    .get(&space)
                    .copied()
                    .unwrap_or(crate::ids::FIRST_LOG_ID);
                let to = next
                    .next
                    .get(&space)
                    .copied()
                    .unwrap_or(crate::ids::FIRST_LOG_ID);
                assert!(
                    from <= id && id < to,
                    "{text}\n{k:?} takes id {id} outside {from}..{to}"
                );
            }
            for (op, steps) in m.operators.iter().zip(recorded.steps()) {
                if !matches!(op.kind, OperatorKind::Revert { .. }) {
                    continue;
                }
                let steps = steps
                    .as_ref()
                    .unwrap_or_else(|ds| panic!("{text}\nan applied revert's steps fail: {ds:?}"));
                seen.revert_steps += steps.len();
                if m.operators.len() == 1 {
                    let last = steps.last().expect("a revert takes a step").after.source();
                    assert_eq!(
                        (
                            &next.ids,
                            next.decls
                                .iter()
                                .map(|d| token_form(&d.text))
                                .collect::<Vec<_>>()
                        ),
                        (
                            &last.ids,
                            last.decls
                                .iter()
                                .map(|d| token_form(&d.text))
                                .collect::<Vec<_>>()
                        ),
                        "{text}\nthe last step leaves the revert's result"
                    );
                }
            }
            Some(next)
        }
        Err(Failed::Broken(d)) => panic!("{text}\nthe model fails: {}", d.message),
        Err(Failed::Refused(r)) => {
            seen.refused += 1;
            for d in &r.operators {
                assert!(
                    m.operators
                        .iter()
                        .any(|op| op.span.start <= d.span.start && d.span.end <= op.span.end),
                    "{text}\nrefusal outside every operator: {d:?}"
                );
            }
            None
        }
    }
}

/// Every migration of one script in eight of the engine's corpus, and of every script under the
/// nextest profile `deep`, each script's applied in order from an empty source, keeps the laws
/// [`lawful`] states.
#[test]
fn the_migrations_of_the_script_corpus_keep_their_laws() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut scripts: Vec<Vec<String>> = scripts()
        .into_iter()
        .map(|(path, script)| {
            let migrations = script_migrations(&script);
            assert!(
                !script.contains("\nmigrate\n") || !migrations.is_empty(),
                "{path:?} reads as no migration"
            );
            migrations
        })
        .collect();
    scripts.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let step = if adtb_testkit::profile::every_case() {
        1
    } else {
        8
    };
    let scripts: Vec<Vec<String>> = scripts.into_iter().step_by(step).collect();
    let mut users: BTreeMap<String, usize> = BTreeMap::new();
    for script in &scripts {
        let mut prefix = String::new();
        for text in script {
            prefix.push_str(text);
            prefix.push('\0');
            *users.entry(prefix.clone()).or_default() += 1;
        }
    }
    users.retain(|_, n| *n > 1);
    // Each prefix several scripts share, with the scripts yet to reach it and its source once
    // applied; it is dropped when the last of them takes it.
    type Shared = BTreeMap<String, (usize, Option<Option<Source>>)>;
    let applied: Mutex<Shared> =
        Mutex::new(users.into_iter().map(|(p, n)| (p, (n, None))).collect());
    let next_job = AtomicUsize::new(0);
    let work = || {
        let mut seen = Seen::default();
        loop {
            let Some(script) = scripts.get(next_job.fetch_add(1, Ordering::Relaxed)) else {
                return seen;
            };
            let mut src = Source::new(Vec::new()).expect("an empty source builds");
            let mut prefix = String::new();
            for text in script {
                prefix.push_str(text);
                prefix.push('\0');
                let held = {
                    let mut shared = applied.lock().expect("the applied prefixes");
                    match shared.get_mut(&prefix) {
                        Some((left, held)) => {
                            *left -= 1;
                            let got = held.clone();
                            if *left == 0 {
                                shared.remove(&prefix);
                            }
                            got
                        }
                        None => None,
                    }
                };
                src = match held {
                    Some(next) => next.unwrap_or(src),
                    None => {
                        let next = lawful(&src, text, &mut seen);
                        let mut shared = applied.lock().expect("the applied prefixes");
                        if let Some((_, held)) = shared.get_mut(&prefix) {
                            *held = Some(next.clone());
                        }
                        next.unwrap_or(src)
                    }
                };
            }
        }
    };
    let mut seen = Seen::default();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..SEARCHING)
            .map(|_| scope.spawn(|| crate::sampled::checking_every_hit(work)))
            .collect();
        for w in workers {
            let s = w.join().expect("a searching thread");
            seen.applied += s.applied;
            seen.refused += s.refused;
            seen.revert_steps += s.revert_steps;
        }
    });
    assert!(
        seen.applied > 0 && seen.refused > 0 && seen.revert_steps > 0,
        "the search reaches each law: {} applied, {} refused, {} revert steps",
        seen.applied,
        seen.refused,
        seen.revert_steps,
    );
}

/// An operator refused alone: its text, its refusals, and whether its refusal poisons its name.
type RefusedAlone = (String, Vec<String>, bool);

/// Returns each operator of `alone` with the messages of its refusal when it applies alone to
/// `start`, in module `auth`, and whether a refusal of it poisons the name it adds, as an added
/// type, function or relation variable's does. Fail on one that applies or is refused for a
/// recheck.
fn failing_alone(start: &Source, alone: &[String]) -> Vec<RefusedAlone> {
    let mut out = Vec::new();
    for op in alone {
        let text = format!("module auth\n{op}\n");
        let m = parse_migration(&text, Options::default())
            .ok()
            .expect("an operator of the fixture parses");
        match start.migrate(&m, &text) {
            Err(Failed::Broken(d)) => panic!("{text}\nthe model fails: {}", d.message),
            Err(Failed::Refused(r)) if r.recheck.is_empty() && !r.operators.is_empty() => {
                let kind = &m.operators[0].kind;
                let poisons = expected::poisons(kind).is_some()
                    || matches!(kind, OperatorKind::AddRelation(_));
                let why = r.operators.into_iter().map(|d| d.message).collect();
                out.push((op.clone(), why, poisons));
            }
            Ok(_) | Err(Failed::Refused(_)) => {
                panic!("{text}\nis not refused alone for its operator alone")
            }
        }
    }
    out
}

/// How many migrations of operators each refused alone the refusal list law checks per default
/// run, [`adtb_testkit::profile::deep`] sized.
const COMBINED: u64 = 60;

/// A migration of 2 to 4 operators, each refused alone on the source of the fixture with
/// `ts.A`'s default dropped and its delete granted, is
/// refused listing the refusals of each, in order, each within its operator's span: every
/// operator that does not apply, every grant a merge cannot carry and every failure of an added
/// declaration's own text. At most one added declaration whose refusal poisons its name is
/// among them, at any position, and no operator naming a constructor a merge before it replaces.
/// Returns `k` distinct operators of `pool` that `draw` picks, at most one of them poisoning and
/// none naming `ts.A` or `ts.B` after a merge.
fn pick(pool: &[RefusedAlone], k: usize, draw: &mut dyn FnMut(usize) -> usize) -> Vec<usize> {
    let mut picked: Vec<usize> = Vec::new();
    while picked.len() < k {
        let j = draw(pool.len());
        let poisoning = pool[j].2 && picked.iter().any(|&p| pool[p].2);
        let merged = ["ts.A", "ts.B"].iter().any(|c| pool[j].0.contains(c))
            && picked.iter().any(|&p| pool[p].0.starts_with("merge "));
        if !picked.contains(&j) && !poisoning && !merged {
            picked.push(j);
        }
    }
    picked
}

/// Assert that the migration of the operators `picked` of `pool`, applied to `start`, is
/// refused with each operator's refusals, in order, each within its operator's span.
fn assert_refused_in_order(start: &Source, pool: &[RefusedAlone], picked: &[usize]) {
    let mut text = String::from("module auth\n");
    let mut spans = Vec::new();
    let mut want = Vec::new();
    for &p in picked {
        let start = text.len();
        text.push_str(&pool[p].0);
        spans.push(start..text.len());
        text.push('\n');
        want.extend(pool[p].1.iter().cloned().map(|w| (spans.len() - 1, w)));
    }
    let m = parse_migration(&text, Options::default())
        .ok()
        .expect("the combined migration parses");
    let r = match start.migrate(&m, &text) {
        Ok(_) => panic!("{text}\napplies"),
        Err(Failed::Broken(d)) => panic!("{text}\nthe model fails: {}", d.message),
        Err(Failed::Refused(r)) => r,
    };
    assert_eq!(
        want.iter().map(|(at, _)| *at).collect::<Vec<_>>(),
        r.blame(),
        "{text}\nthe operator each refusal names"
    );
    let got: Vec<(usize, String)> = r
        .operators
        .into_iter()
        .map(|d| {
            let at = spans
                .iter()
                .position(|s| s.contains(&(d.span.start as usize)))
                .unwrap_or_else(|| panic!("{text}\nrefusal outside every operator: {d:?}"));
            (at, d.message)
        })
        .collect();
    assert_eq!(want, got, "{text}");
    assert!(r.recheck.is_empty(), "{text}\nrechecked: {:?}", r.recheck);
}

#[test]
fn a_migration_of_operators_each_refused_alone_lists_every_refusal_in_order() {
    let f = fixture();
    let start = migrate(
        &f.start,
        "module auth\ndrop default ts.A.x\ngrant delete ts.A to support",
    )
    .expect("the start applies");
    let pool = failing_alone(&start, &f.alone);
    assert!(
        pool.iter()
            .any(|(op, why, _)| op.starts_with("merge ") && why.len() > 1),
        "the pool holds a merge refused for several grants: {pool:?}"
    );
    assert!(
        pool.iter()
            .any(|(op, why, _)| op.starts_with("add type") && why.len() > 1),
        "the pool holds an added declaration refused several times: {pool:?}"
    );
    assert!(pool.len() >= 8, "the pool holds few operators: {pool:?}");
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut draw = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % n
    };
    let failure = |p: usize| match &pool[p] {
        (op, why, _) if op.starts_with("merge ") && why.len() > 1 => "a merge's grants",
        (_, why, _) if why.len() > 1 => "a declaration's several failures",
        _ => "one failure",
    };
    let mut failures: BTreeMap<&str, usize> = BTreeMap::new();
    let mut poisoned_at: BTreeMap<&str, usize> = BTreeMap::new();
    for i in 0..adtb_testkit::profile::deep(COMBINED) as usize {
        let k = 2 + i % 3;
        let picked = pick(&pool, k, &mut draw);
        assert_refused_in_order(&start, &pool, &picked);
        for &p in &picked {
            *failures.entry(failure(p)).or_default() += 1;
        }
        if let Some(at) = picked.iter().position(|&p| pool[p].2) {
            let at = match at {
                0 => "first",
                _ if at == k - 1 => "last",
                _ => "between",
            };
            *poisoned_at.entry(at).or_default() += 1;
        }
    }
    let reached = |by: &BTreeMap<&str, usize>, case: &str| by.get(case).copied().unwrap_or(0);
    for (kind, floor) in [
        ("a declaration's several failures", 8),
        ("a merge's grants", 9),
        ("one failure", 72),
    ] {
        adtb_testkit::profile::assert_reached(
            &format!("an operator refused for {kind}"),
            reached(&failures, kind),
            floor,
        );
    }
    for (at, floor) in [("first", 15), ("between", 7), ("last", 1)] {
        let what = format!("a poisoning declaration placed {at}");
        adtb_testkit::profile::assert_reached(&what, reached(&poisoned_at, at), floor);
    }
}

//! What a statement does and which constraints it breaks, by nested loops over whole states and
//! by the definition of delete actions, sharing no code with the engine or the reference.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Action {
    Restrict,
    Cascade,
    Clear,
    Retag,
}

pub(super) struct Ref {
    pub(super) to: usize,
    pub(super) ctors: Vec<usize>,
    pub(super) optional: bool,
    pub(super) action: Action,
}

pub(super) struct Field {
    pub(super) name: String,
    /// The constructor it is a field of, `None` for the header's.
    pub(super) ctor: Option<usize>,
    /// What it references, `None` for an integer.
    pub(super) refs: Option<Ref>,
}

pub(super) struct Rel {
    pub(super) name: String,
    pub(super) ctors: Vec<&'static str>,
    /// The header's `g` and `n` first.
    pub(super) fields: Vec<Field>,
    /// Whether no two rows share `g` and `n`.
    pub(super) unique: bool,
    /// Whether an index or a unique leads with `g`, and whether an index does with `n`.
    pub(super) pair: bool,
    pub(super) by_n: bool,
    /// The constructor every `retag` action gives, its own fields optional references.
    pub(super) retag: usize,
}

impl Rel {
    pub(super) fn has(&self, ctor: usize, field: usize) -> bool {
        self.fields[field].ctor.is_none_or(|c| c == ctor)
    }
}

/// A row: its constructor and each field of the relation, `None` for one its constructor lacks
/// and for an optional reference to nothing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Row {
    pub(super) ctor: usize,
    pub(super) fields: Vec<Option<i64>>,
}

pub(super) type State = Vec<BTreeMap<i64, Row>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum When {
    After,
    Prior,
    Inserted,
    Deleted,
}

#[derive(Clone)]
pub(super) struct Source {
    pub(super) rel: usize,
    pub(super) ctors: Vec<usize>,
    pub(super) when: When,
    /// The variable and the field by which this is a backlink of the variable's row.
    pub(super) back: Option<(usize, usize)>,
    /// Whether it is written as the union of its first constructor and the others.
    pub(super) split: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    Eq,
    Ne,
    Lt,
    Gt,
}

impl Op {
    fn holds(self, a: i64, b: i64) -> bool {
        match self {
            Op::Eq => a == b,
            Op::Ne => a != b,
            Op::Lt => a < b,
            Op::Gt => a > b,
        }
    }
}

/// An integer. A variable is its depth among those bound around it.
#[derive(Clone, Copy)]
pub(super) enum Num {
    Lit(i64),
    Id(usize),
    Field(usize, usize),
    /// Field `.2` of the row that field `.1` of variable `.0` references.
    Through(usize, usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Agg {
    Count,
    Sum,
    Min,
    Max,
}

pub(super) enum Cond {
    Is(bool),
    Cmp(Num, Op, Num),
    /// Field `.1` of variable `.0` references the row of variable `.2`; `.3` says that an
    /// optional one is compared whole and not taken apart.
    Names(usize, usize, usize, bool),
    SameKey(usize, usize, bool),
    Or(Box<Cond>, Box<Cond>),
    /// A `match` on the variable, each arm binding its row again.
    Match(usize, Vec<(usize, Cond)>),
    /// What field `.2` of the row an optional reference names compares to, or `.5` for none.
    Followed(usize, usize, usize, Op, i64, bool),
    Exists(Nested, bool),
    /// The aggregate of a number over the bindings, or `.4` for the least or greatest of none.
    Aggregate(Agg, Nested, Num, (Op, i64), bool),
}

pub(super) struct Nested {
    pub(super) gens: Vec<Source>,
    pub(super) conds: Vec<Cond>,
}

/// A constraint: the ids of the rows of the variable it selects, for each side of its union.
pub(super) struct Constraint {
    pub(super) sides: Vec<(Nested, usize)>,
}

/// The failure of reading a row through a reference that names none.
#[derive(Debug)]
pub(super) struct NoRow;

type Bound = (usize, i64, Row);

/// What a read of `prior` gives: the rows before the statement, or one of two misreadings a run
/// compares with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Prior {
    Whole,
    WithoutDeleted,
    WithInserted,
}

pub(super) struct Change<'a> {
    pub(super) rels: &'a [Rel],
    pub(super) before: &'a State,
    pub(super) after: &'a State,
    pub(super) prior: Prior,
}

impl Change<'_> {
    fn rows(&self, s: &Source) -> Vec<Bound> {
        let (of, other) = match s.when {
            When::After | When::Inserted => (self.after, self.before),
            When::Prior | When::Deleted => (self.before, self.after),
        };
        let whole = matches!(s.when, When::After | When::Prior);
        let prior = |p| s.when == When::Prior && self.prior == p;
        let moved = |(k, u): &(&i64, &Row), from: &State| from[s.rel].get(k) != Some(*u);
        let inserted = (self.after[s.rel].iter())
            .filter(|_| prior(Prior::WithInserted))
            .filter(|row| moved(row, self.before));
        (of[s.rel].iter())
            .filter(|row| match prior(Prior::WithoutDeleted) {
                true => !moved(row, self.after),
                false => whole || moved(row, other),
            })
            .chain(inserted)
            .filter(|(_, u)| s.ctors.contains(&u.ctor))
            .map(|(k, u)| (s.rel, *k, u.clone()))
            .collect()
    }

    fn target(&self, rel: usize, field: usize, row: &Row) -> Result<Option<&Row>, NoRow> {
        let r = self.rels[rel].fields[field]
            .refs
            .as_ref()
            .expect("a reference");
        let Some(k) = row.fields[field] else {
            return Ok(None);
        };
        let u = self.after[r.to]
            .get(&k)
            .filter(|u| r.ctors.contains(&u.ctor));
        u.map(Some).ok_or(NoRow)
    }

    fn num(&self, n: Num, env: &[Bound]) -> Result<i64, NoRow> {
        let int = |u: &Row, f: usize| u.fields[f].expect("an integer");
        Ok(match n {
            Num::Lit(n) => n,
            Num::Id(x) => env[x].1,
            Num::Field(x, f) => int(&env[x].2, f),
            Num::Through(x, f, g) => {
                let (rel, _, row) = &env[x];
                int(
                    self.target(*rel, f, row)?.expect("no optional reference"),
                    g,
                )
            }
        })
    }

    fn all(&self, conds: &[Cond], env: &mut Vec<Bound>) -> Result<bool, NoRow> {
        for c in conds {
            if !self.holds(c, env)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn bindings<T>(
        &self,
        of: &Nested,
        env: &mut Vec<Bound>,
        each: &mut dyn FnMut(&mut Vec<Bound>) -> Result<T, NoRow>,
    ) -> Result<Vec<T>, NoRow> {
        self.bound(&of.gens, of, env, each)
    }

    fn bound<T>(
        &self,
        gens: &[Source],
        of: &Nested,
        env: &mut Vec<Bound>,
        each: &mut dyn FnMut(&mut Vec<Bound>) -> Result<T, NoRow>,
    ) -> Result<Vec<T>, NoRow> {
        let mut out = Vec::new();
        let [first, rest @ ..] = gens else {
            if self.all(&of.conds, env)? {
                out.push(each(env)?);
            }
            return Ok(out);
        };
        for row in self.rows(first) {
            if let Some((x, f)) = first.back
                && row.2.fields[f] != Some(env[x].1)
            {
                continue;
            }
            env.push(row);
            let found = self.bound(rest, of, env, each);
            env.pop();
            out.extend(found?);
        }
        Ok(out)
    }

    fn holds(&self, c: &Cond, env: &mut Vec<Bound>) -> Result<bool, NoRow> {
        Ok(match c {
            Cond::Is(b) => *b,
            Cond::Cmp(a, op, b) => op.holds(self.num(*a, env)?, self.num(*b, env)?),
            Cond::Names(x, f, y, _) => env[*x].2.fields[*f] == Some(env[*y].1),
            Cond::SameKey(x, y, same) => (env[*x].1 == env[*y].1) == *same,
            Cond::Or(a, b) => self.holds(a, env)? || self.holds(b, env)?,
            Cond::Match(x, arms) => {
                let row = env[*x].clone();
                let (_, arm) = (arms.iter().find(|(c, _)| *c == row.2.ctor)).expect("an arm");
                env.push(row);
                let held = self.holds(arm, env);
                env.pop();
                held?
            }
            Cond::Followed(x, f, g, op, n, none) => {
                let (rel, _, row) = &env[*x];
                match self.target(*rel, *f, row)? {
                    Some(u) => op.holds(u.fields[*g].expect("an integer"), *n),
                    None => *none,
                }
            }
            Cond::Exists(of, some) => self.bindings(of, env, &mut |_| Ok(()))?.is_empty() != *some,
            Cond::Aggregate(agg, of, num, (op, n), none) => {
                let all = self.bindings(of, env, &mut |env| self.num(*num, env))?;
                let got = match agg {
                    Agg::Count => Some(all.len() as i64),
                    Agg::Sum => Some(all.iter().sum()),
                    Agg::Min => all.iter().min().copied(),
                    Agg::Max => all.iter().max().copied(),
                };
                got.map_or(*none, |v| op.holds(v, *n))
            }
        })
    }

    /// Returns the ids `c` returns: none when it holds.
    pub(super) fn broken(&self, c: &Constraint) -> Result<BTreeSet<i64>, NoRow> {
        let mut out = BTreeSet::new();
        for (of, x) in &c.sides {
            out.extend(self.bindings(of, &mut Vec::new(), &mut |env| Ok(env[*x].1))?);
        }
        Ok(out)
    }
}

pub(super) enum Effect {
    Insert(usize, i64, Row),
    Replace(usize, i64, Row),
    Delete(usize, i64),
}

/// How a statement ends.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum End {
    /// It leaves the state after.
    Kept,
    Fault,
    /// Two rows of one key: a refusal, whose choice among constraints read over such a state is
    /// not judged.
    Key,
    /// The violated constraint of least name, with how many rows it returns, and their ids for a
    /// declared one.
    Violated(String, usize, Option<BTreeSet<i64>>),
}

/// Returns how a statement of `effects` over `before` ends under `constraints`, each with its
/// name, that read `prior` as `prior` says, and the state after, and whether an action or a cascade
/// reached a row.
pub(super) fn run(
    rels: &[Rel],
    before: &State,
    effects: &[Effect],
    constraints: &[(String, Constraint)],
    prior: Prior,
) -> (End, State, BTreeSet<Action>) {
    type At = (usize, i64);
    let (mut plus, mut gone_rows) = (BTreeSet::<(At, Row)>::new(), BTreeSet::<At>::new());
    let mut inserted = BTreeSet::<At>::new();
    for e in effects {
        match e {
            Effect::Insert(r, k, u) => {
                plus.insert(((*r, *k), u.clone()));
                inserted.insert((*r, *k));
            }
            Effect::Replace(r, k, u) => {
                if before[*r].get(k) != Some(u) {
                    plus.insert(((*r, *k), u.clone()));
                    gone_rows.insert((*r, *k));
                }
            }
            Effect::Delete(r, k) => {
                gone_rows.insert((*r, *k));
            }
        }
    }
    let kept: BTreeSet<At> = plus.iter().map(|(at, _)| *at).collect();
    let mut gone: BTreeSet<At> = gone_rows.difference(&kept).copied().collect();
    let mut cascaded = BTreeSet::<At>::new();
    let names = |gone: &BTreeSet<At>, r: usize, u: &Row| -> Vec<usize> {
        (0..rels[r].fields.len())
            .filter(|&f| {
                let refs = rels[r].fields[f].refs.as_ref();
                refs.zip(u.fields[f])
                    .is_some_and(|(t, k)| gone.contains(&(t.to, k)))
            })
            .collect()
    };
    let action = |r: usize, f: usize| rels[r].fields[f].refs.as_ref().map(|t| t.action);
    let of = |r: usize, fs: &[usize], a: Action| fs.iter().any(|&f| action(r, f) == Some(a));
    let rows =
        || (before.iter().enumerate()).flat_map(|(r, m)| m.iter().map(move |(k, u)| ((r, *k), u)));
    loop {
        let more: Vec<At> = rows()
            .filter(|(at, _)| !gone_rows.contains(at) && !cascaded.contains(at))
            .filter(|((r, _), u)| of(*r, &names(&gone, *r, u), Action::Cascade))
            .map(|(at, _)| at)
            .collect();
        if more.is_empty() {
            break;
        }
        gone.extend(more.iter().filter(|at| !inserted.contains(at)));
        cascaded.extend(more);
    }
    let mut acted = BTreeSet::new();
    if !cascaded.is_empty() {
        acted.insert(Action::Cascade);
    }
    let written = gone_rows.clone();
    for ((r, k), u) in rows() {
        if written.contains(&(r, k)) || cascaded.contains(&(r, k)) {
            continue;
        }
        let reached = names(&gone, r, u);
        let mut new = u.clone();
        if of(r, &reached, Action::Retag) {
            acted.insert(Action::Retag);
            new.ctor = rels[r].retag;
            for (f, v) in new.fields.iter_mut().enumerate() {
                *v = v.filter(|_| rels[r].fields[f].ctor.is_none());
            }
        }
        for &f in &reached {
            if action(r, f) == Some(Action::Clear) {
                acted.insert(Action::Clear);
                new.fields[f] = None;
            }
        }
        if new != *u {
            gone_rows.insert((r, k));
            plus.insert(((r, k), new));
        }
    }
    let mut after = before.clone();
    for (r, k) in gone_rows.iter().chain(&cascaded) {
        after[*r].remove(k);
    }
    for ((r, k), u) in plus {
        if after[r].insert(k, u).is_some() {
            return (End::Key, before.clone(), acted);
        }
    }
    let mut broken: BTreeMap<String, (usize, Option<BTreeSet<i64>>)> = BTreeMap::new();
    let change = Change {
        rels,
        before,
        after: &after,
        prior,
    };
    for (r, rel) in rels.iter().enumerate() {
        for (f, field) in rel
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| f.refs.is_some())
        {
            let bad = |u: &&Row| rel.has(u.ctor, f) && change.target(r, f, u).is_err();
            let n = after[r].values().filter(bad).count();
            if n > 0 {
                let ctor = field
                    .ctor
                    .map_or(String::new(), |c| format!("{}.", rel.ctors[c]));
                let name = format!("m::{}.{ctor}{}", rel.name, field.name);
                broken.insert(name, (n, None));
            }
        }
        let shared = |u: &&Row| {
            let same = |v: &&Row| v.fields.iter().take(2).eq(u.fields.iter().take(2));
            after[r].values().filter(same).count() > 1
        };
        let n = after[r].values().filter(shared).count();
        if rel.unique && n > 0 {
            broken.insert(format!("m::{}.unique(g, n)", rel.name), (n, None));
        }
    }
    for (name, c) in constraints {
        match change.broken(c) {
            Err(NoRow) => return (End::Fault, before.clone(), acted),
            Ok(ids) if ids.is_empty() => {}
            Ok(ids) => {
                broken.insert(name.clone(), (ids.len(), Some(ids)));
            }
        }
    }
    match broken.pop_first() {
        Some((name, (n, ids))) => (End::Violated(name, n, ids), before.clone(), acted),
        None => (End::Kept, after, acted),
    }
}

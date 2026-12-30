//! Draw schemas, constraints and statements of the model, and write each as text.

use std::collections::BTreeSet;

use adtb_testkit::Rng;

use super::model::{
    Action, Agg, Cond, Constraint, Effect, Field, Nested, Num, Op, Ref, Rel, Row, Source, State,
    When,
};

/// The relation of the catalog a drawn field may reference: relation 0 of every schema.
pub(super) const GRANTS: usize = 0;

const KEYS: u64 = 5;

/// What a drawn text holds that the run states a floor for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Form {
    Join,
    Exists,
    NotExists,
    Aggregate(Agg),
    /// Two generators in one `exists` or aggregate.
    NestedJoin,
    /// Such generators of which one alone reads the state before the statement.
    Spanning,
    /// An optional reference to some constructors compared with a row of the whole relation.
    Narrow,
    /// A constructor set read as the union of its parts.
    Union,
    Backlink,
    Transition,
    Through,
    Sides,
    /// A field fixed by a constant, which may be all that fixes a row.
    Constant,
}

pub(super) struct Draw {
    pub(super) rng: Rng,
    pub(super) rels: Vec<Rel>,
    pub(super) forms: BTreeSet<Form>,
    transition: bool,
    /// Whether a comprehension is written with its generators in the other order.
    flipped: bool,
}

#[derive(Clone)]
struct Var {
    rel: usize,
    ctors: Vec<usize>,
}

impl Draw {
    /// Returns a drawn schema of two to five relations, referencing grants when `grants`.
    pub(super) fn new(seed: u64, grants: bool) -> Draw {
        let mut rng = Rng::new(seed);
        let n = 2 + rng.below(4) as usize;
        let ctors: Vec<Vec<&'static str>> = (0..=n)
            .map(|_| ["A", "B", "C"][..=rng.below(3) as usize].to_vec())
            .collect();
        let mut rels = vec![Rel {
            name: "grants".to_owned(),
            ctors: vec!["RoleGrant"],
            fields: Vec::new(),
            unique: false,
            pair: false,
            by_n: false,
            retag: 0,
        }];
        let mut made = 0;
        for r in 1..=n {
            let int = |name: &str| Field {
                name: name.to_owned(),
                ctor: None,
                refs: None,
            };
            let mut fields = vec![int("g"), int("n")];
            let owners = (0..ctors[r].len()).map(Some);
            for owner in std::iter::once(None).chain(owners) {
                for _ in 0..rng.below(3).min(1 + owner.map_or(0, |_| rng.below(2))) {
                    let to = match grants && rng.below(3) == 0 {
                        true => GRANTS,
                        false => 1 + rng.below(n as u64) as usize,
                    };
                    let all: Vec<usize> =
                        (0..if to == GRANTS { 1 } else { ctors[to].len() }).collect();
                    let some = all.len() > 1 && rng.below(2) == 0;
                    let one = rng.below(all.len() as u64) as usize;
                    let optional = rng.below(2) == 0;
                    let retags = ctors[r].len() > 1 && owner.is_some_and(|c| c > 0);
                    let action = match rng.below(8) {
                        0 => Action::Restrict,
                        1..=3 if optional => Action::Clear,
                        4..=6 if retags => Action::Retag,
                        _ => Action::Cascade,
                    };
                    made += 1;
                    fields.push(Field {
                        name: format!("f{made}"),
                        ctor: owner,
                        refs: Some(Ref {
                            to,
                            ctors: if some { vec![one] } else { all },
                            // A retag gives the first constructor, whose own fields are left out.
                            optional: optional || owner == Some(0) && ctors[r].len() > 1,
                            action,
                        }),
                    });
                }
            }
            rels.push(Rel {
                name: format!("r{r}"),
                ctors: ctors[r].clone(),
                fields,
                unique: false,
                pair: rng.below(4) > 0,
                by_n: rng.below(4) > 0,
                retag: 0,
            });
        }
        for rel in rels.iter_mut().skip(1) {
            rel.unique = rel.pair && rng.below(4) == 0;
        }
        Draw {
            rng,
            rels,
            forms: BTreeSet::new(),
            transition: false,
            flipped: false,
        }
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.rng.below(n) == 0
    }

    pub(super) fn schema(&self) -> String {
        let mut out = "module m\nadd module m\n".to_owned();
        for (r, rel) in self.rels.iter().enumerate().skip(1) {
            let record = |owner: Option<usize>| -> String {
                let own = rel.fields.iter().filter(|f| f.ctor == owner);
                own.map(|f| format!(", {}: {}", f.name, self.field(r, f)))
                    .collect()
            };
            let ctors: Vec<String> = (rel.ctors.iter().enumerate())
                .map(|(c, name)| match record(Some(c)).as_str() {
                    "" => (*name).to_owned(),
                    own => format!("{name} {{ {} }}", &own[2..]),
                })
                .collect();
            out += &format!(
                "add type T{r} {{ id: I64{} }} = {}\nadd relation {} : T{r} key id{}{}\n",
                record(None),
                ctors.join(" | "),
                rel.name,
                match (rel.unique, rel.pair) {
                    (true, _) => " unique (g, n)",
                    (_, true) => " index (g, n)",
                    _ => "",
                },
                if rel.by_n { " index (n)" } else { "" },
            );
        }
        out
    }

    fn field(&self, r: usize, f: &Field) -> String {
        let Some(t) = &f.refs else {
            return "I64".to_owned();
        };
        let key = match t.to {
            GRANTS => "Key catalog::grants".to_owned(),
            to => format!("Key {}", self.scope(to, &t.ctors)),
        };
        let key = if t.optional {
            format!("Option ({key})")
        } else {
            key
        };
        let action = match t.action {
            Action::Restrict => "restrict".to_owned(),
            Action::Cascade => "cascade".to_owned(),
            Action::Clear => "clear".to_owned(),
            Action::Retag => {
                let rel = &self.rels[r];
                let own = rel.fields.iter().filter(|f| f.ctor == Some(rel.retag));
                let none: Vec<String> = own.map(|f| format!("{}: None", f.name)).collect();
                format!("retag {} {{ {} }}", rel.ctors[rel.retag], none.join(", "))
            }
        };
        format!("{key} on delete {action}")
    }

    pub(super) fn scope(&self, r: usize, ctors: &[usize]) -> String {
        let rel = &self.rels[r];
        let names: Vec<&str> = ctors.iter().map(|&c| rel.ctors[c]).collect();
        match names[..] {
            _ if names.len() == rel.ctors.len() => rel.name.clone(),
            [one] => format!("{}.{one}", rel.name),
            _ => format!("{}.({})", rel.name, names.join(" | ")),
        }
    }

    /// Returns a constraint and its text, then its text with the generators of each comprehension
    /// in the other order.
    pub(super) fn constraint(&mut self) -> (Constraint, [String; 2]) {
        self.forms.clear();
        let n = 1 + usize::from(self.one_in(5));
        if n > 1 {
            self.forms.insert(Form::Sides);
        }
        let sides: Vec<_> = (0..n).map(|_| self.side()).collect();
        let texts = [false, true].map(|flipped| {
            self.flipped = flipped;
            let side = |(of, x): &(Nested, usize)| {
                let of = self.nested_text(of, &mut Vec::new());
                format!("(from {of} select x{x}.id)")
            };
            sides.iter().map(side).collect::<Vec<_>>().join(" union ")
        });
        (Constraint { sides }, texts)
    }

    fn side(&mut self) -> (Nested, usize) {
        let mut vars = Vec::new();
        let (mut gens, mut conds) = (Vec::new(), Vec::new());
        self.transition = self.one_in(3);
        if self.transition {
            self.forms.insert(Form::Transition);
            let when = *self.rng.pick(&[When::Inserted, When::Deleted]);
            let first = self.source(None, when);
            let rel = first.rel;
            self.bind(first, &mut gens, &mut vars);
            if !self.one_in(3) {
                let when =
                    *self
                        .rng
                        .pick(&[When::Prior, When::After, When::Deleted, When::Inserted]);
                let other = self.source(Some(rel), when);
                self.bind(other, &mut gens, &mut vars);
                conds.push(Cond::SameKey(0, 1, true));
                let op = *self.rng.pick(&[Op::Ne, Op::Lt, Op::Gt]);
                let f = self.rng.below(2) as usize;
                conds.push(Cond::Cmp(Num::Field(0, f), op, Num::Field(1, f)));
            }
        } else {
            let first = self.source(None, When::After);
            self.bind(first, &mut gens, &mut vars);
            if self.one_in(3) {
                self.forms.insert(Form::Join);
                let to = self.linked(&vars[0]);
                let other = self.source(to, When::After);
                self.bind(other, &mut gens, &mut vars);
                conds.push(self.link(&vars, 1, 0));
                if vars[0].rel == vars[1].rel {
                    conds.push(Cond::SameKey(0, 1, false));
                }
            }
        }
        if self.one_in(4) {
            let x = self.rng.below(vars.len() as u64) as usize;
            conds.push(self.fixed(x));
        }
        for _ in 0..=self.rng.below(2) {
            let x = self.rng.below(vars.len() as u64) as usize;
            conds.push(match self.one_in(3) {
                true => self.local(&mut vars, x, 0),
                false => self.nested(&mut vars, x, 0),
            });
        }
        let x = self.rng.below(vars.len() as u64) as usize;
        (Nested { gens, conds }, x)
    }

    fn bind(&self, s: Source, gens: &mut Vec<Source>, vars: &mut Vec<Var>) {
        vars.push(Var {
            rel: s.rel,
            ctors: s.ctors.clone(),
        });
        gens.push(s);
    }

    fn source(&mut self, rel: Option<usize>, when: When) -> Source {
        let any = 1 + self.rng.below(self.rels.len() as u64 - 1) as usize;
        let rel = rel.unwrap_or(any);
        let n = self.rels[rel].ctors.len();
        let ctors = match self.one_in(3) {
            true => vec![self.rng.below(n as u64) as usize],
            false => (0..n).collect(),
        };
        Source {
            rel,
            ctors,
            when,
            back: None,
            split: false,
        }
    }

    /// Returns the fields every row `v` ranges over holds, with what each references.
    fn reach(&self, v: &Var) -> Vec<(usize, &Ref)> {
        let of = |f: &Field| f.ctor.is_none_or(|c| v.ctors == [c]);
        (self.rels[v.rel].fields.iter().enumerate())
            .filter(|(_, f)| of(f))
            .filter_map(|(i, f)| f.refs.as_ref().map(|t| (i, t)))
            .collect()
    }

    /// Returns a relation a row of `v` references or is of, some of the time.
    fn linked(&mut self, v: &Var) -> Option<usize> {
        let mut to: Vec<usize> = self.reach(v).iter().map(|(_, t)| t.to).collect();
        to.push(v.rel);
        to.retain(|&r| r != GRANTS);
        let to = *self.rng.pick(&to);
        (!self.one_in(2)).then_some(to)
    }

    /// Returns a condition that joins variable `y` to variable `x`.
    fn link(&mut self, vars: &[Var], y: usize, x: usize) -> Cond {
        let mut by = Vec::new();
        for (a, b) in [(y, x), (x, y)] {
            for (f, t) in self.reach(&vars[a]) {
                if t.to == vars[b].rel {
                    let narrow = t.optional && !vars[b].ctors.iter().all(|c| t.ctors.contains(c));
                    let weight = if narrow { 3 } else { 1 };
                    by.extend([(a, f, b, narrow)].repeat(weight));
                }
            }
        }
        if let Some(&(a, f, b, narrow)) = self.rng.pick_some(&by)
            && !self.one_in(4)
        {
            if narrow {
                self.forms.insert(Form::Narrow);
            }
            let whole = self.one_in(3);
            return Cond::Names(a, f, b, whole);
        }
        if vars[x].rel == vars[y].rel && self.one_in(3) {
            return Cond::SameKey(y, x, true);
        }
        let on = *self
            .rng
            .pick(&[Num::Field(y, 0), Num::Field(y, 1), Num::Id(y)]);
        let to = *self
            .rng
            .pick(&[Num::Field(x, 0), Num::Field(x, 1), Num::Id(x)]);
        Cond::Cmp(on, Op::Eq, to)
    }

    fn num(&mut self, vars: &[Var], x: usize) -> Num {
        let keys: Vec<usize> = (self.reach(&vars[x]).iter())
            .filter(|(_, t)| !t.optional && t.to != GRANTS)
            .map(|(f, _)| *f)
            .collect();
        let g = self.rng.below(2) as usize;
        match self.rng.pick_some(&keys) {
            Some(&f) if self.one_in(3) => {
                self.forms.insert(Form::Through);
                Num::Through(x, f, g)
            }
            _ if self.one_in(6) => Num::Id(x),
            _ => Num::Field(x, g),
        }
    }

    fn op(&mut self) -> Op {
        *self.rng.pick(&[Op::Eq, Op::Ne, Op::Lt, Op::Gt])
    }

    /// Returns a condition that fixes a field of the row of variable `x` by a constant.
    fn fixed(&mut self, x: usize) -> Cond {
        self.forms.insert(Form::Constant);
        let on = *(self.rng).pick(&[Num::Field(x, 0), Num::Field(x, 1), Num::Id(x)]);
        Cond::Cmp(on, Op::Eq, Num::Lit(self.rng.below(3) as i64))
    }

    /// Returns a condition on the row of variable `x`.
    fn local(&mut self, vars: &mut Vec<Var>, x: usize, depth: usize) -> Cond {
        let followed: Vec<usize> = (self.reach(&vars[x]).iter())
            .filter(|(_, t)| t.optional && t.to != GRANTS)
            .map(|(f, _)| *f)
            .collect();
        match self.rng.below(8) {
            0 | 1 if vars[x].ctors.len() > 1 && depth < 2 => {
                let var = vars[x].clone();
                let mut arms = Vec::new();
                for c in var.ctors {
                    vars.push(Var {
                        rel: var.rel,
                        ctors: vec![c],
                    });
                    let v = vars.len() - 1;
                    let cond = match self.rng.below(4) {
                        0 => Cond::Is(self.one_in(2)),
                        1 | 2 if depth == 0 => self.nested(vars, v, depth + 1),
                        _ => self.local(vars, v, depth + 1),
                    };
                    vars.pop();
                    arms.push((c, cond));
                }
                Cond::Match(x, arms)
            }
            2 | 3 if !followed.is_empty() => {
                let f = *self.rng.pick(&followed);
                let (g, n) = (self.rng.below(2) as usize, self.rng.below(3) as i64);
                Cond::Followed(x, f, g, self.op(), n, self.one_in(3))
            }
            4 if depth < 2 => Cond::Or(
                Box::new(self.local(vars, x, depth + 1)),
                Box::new(self.local(vars, x, depth + 1)),
            ),
            _ => {
                let a = self.num(vars, x);
                let b = Num::Lit(self.rng.below(3) as i64);
                Cond::Cmp(a, self.op(), b)
            }
        }
    }

    /// Returns a condition that reads other rows for the row of variable `x`.
    fn nested(&mut self, vars: &mut Vec<Var>, x: usize, depth: usize) -> Cond {
        let at = vars.len();
        let (mut gens, mut conds) = (Vec::new(), Vec::new());
        let back: Vec<(usize, usize)> = (self.rels.iter().enumerate())
            .flat_map(|(r, rel)| (0..rel.fields.len()).map(move |f| (r, f)))
            .filter(|&(r, f)| {
                let refs = self.rels[r].fields[f].refs.as_ref();
                refs.is_some_and(|t| t.to == vars[x].rel)
            })
            .collect();
        let when = match self.transition && self.one_in(3) {
            true => When::Prior,
            false => When::After,
        };
        let first = match self.rng.pick_some(&back).copied() {
            Some((rel, f)) if self.one_in(4) => {
                self.forms.insert(Form::Backlink);
                let all = (0..self.rels[rel].ctors.len()).collect();
                Source {
                    rel,
                    ctors: self.rels[rel].fields[f].ctor.map_or(all, |c| vec![c]),
                    when: When::After,
                    back: Some((x, f)),
                    split: false,
                }
            }
            _ => {
                let to = self.linked(&vars[x]);
                let mut s = self.source(to, when);
                s.split = when == When::After && s.ctors.len() > 1 && self.one_in(2);
                if s.split {
                    self.forms.insert(Form::Union);
                }
                s
            }
        };
        let linked = first.back.is_some();
        let when = first.when;
        self.bind(first, &mut gens, vars);
        let mut near = at;
        let constant = !linked && self.one_in(8);
        if constant || self.one_in(4) {
            conds.push(self.fixed(at));
        }
        if self.one_in(4) {
            self.forms.insert(Form::NestedJoin);
            let to = self.linked(&vars[at]);
            let when = match (self.transition && self.one_in(2), when) {
                (false, _) => when,
                (true, When::Prior) => When::After,
                (true, _) => When::Prior,
            };
            if gens.iter().any(|s: &Source| s.when != when) {
                self.forms.insert(Form::Spanning);
            }
            let other = self.source(to, when);
            self.bind(other, &mut gens, vars);
            // The one the outer row connects to is written first or last.
            if !linked && self.one_in(2) {
                near = at + 1;
            }
            conds.push(self.link(vars, at, at + 1));
        }
        if !linked && !constant {
            conds.push(self.link(vars, near, x));
        }
        for _ in 0..self.rng.below(3) {
            let y = at + self.rng.below(gens.len() as u64) as usize;
            conds.push(match depth == 0 && self.one_in(3) {
                true => self.nested(vars, y, depth + 1),
                false => self.local(vars, y, depth + 1),
            });
        }
        if self.one_in(3) {
            conds.reverse();
        }
        let of = Nested { gens, conds };
        let num = match self.one_in(2) {
            true => Num::Field(at, self.rng.below(2) as usize),
            false => Num::Id(at),
        };
        let test = (self.op(), self.rng.below(4) as i64);
        let cond = match self.rng.below(8) {
            0..=2 => {
                self.forms.insert(Form::Exists);
                Cond::Exists(of, true)
            }
            3 | 4 => {
                self.forms.insert(Form::NotExists);
                Cond::Exists(of, false)
            }
            k => {
                // An index holds the least and the greatest `n` of the rows of one `g` alone.
                let agg = match k {
                    5 => Agg::Count,
                    6 => Agg::Sum,
                    _ => *self.rng.pick(&[Agg::Min, Agg::Max]),
                };
                let num = match agg {
                    Agg::Count | Agg::Sum => num,
                    Agg::Min | Agg::Max => Num::Field(at, 1),
                };
                self.forms.insert(Form::Aggregate(agg));
                Cond::Aggregate(agg, of, num, test, self.one_in(2))
            }
        };
        vars.truncate(at);
        cond
    }

    fn nested_text(&self, of: &Nested, env: &mut Vec<usize>) -> String {
        let at = env.len();
        let mut gens = Vec::new();
        for s in &of.gens {
            gens.push(format!("x{} in {}", env.len(), self.source_text(s)));
            env.push(s.rel);
        }
        if self.flipped {
            gens.reverse();
        }
        let conds: Vec<String> = of.conds.iter().map(|c| self.cond_text(c, env)).collect();
        env.truncate(at);
        match conds.as_slice() {
            [] => format!("{} where true", gens.join(", ")),
            conds => format!("{} where {}", gens.join(", "), conds.join(" and ")),
        }
    }

    fn source_text(&self, s: &Source) -> String {
        let of = self.scope(s.rel, &s.ctors);
        if let Some((x, f)) = s.back {
            return format!("x{x}.<{of}.{}", self.rels[s.rel].fields[f].name);
        }
        match s.when {
            When::After if s.split => {
                let (one, others) = s.ctors.split_at(1);
                format!(
                    "({} union {})",
                    self.scope(s.rel, one),
                    self.scope(s.rel, others)
                )
            }
            When::After => of,
            When::Prior => format!("prior({of})"),
            When::Inserted => format!("inserted({of})"),
            When::Deleted => format!("deleted({of})"),
        }
    }

    fn num_text(&self, n: Num, env: &[usize]) -> String {
        let name = |r: usize, f: usize| &self.rels[r].fields[f].name;
        match n {
            Num::Lit(n) => n.to_string(),
            Num::Id(x) => format!("x{x}.id"),
            Num::Field(x, f) => format!("x{x}.{}", name(env[x], f)),
            Num::Through(x, f, g) => format!("x{x}.{}.{}", name(env[x], f), ["g", "n"][g]),
        }
    }

    fn cond_text(&self, c: &Cond, env: &mut Vec<usize>) -> String {
        let field = |x: usize, f: usize| &self.rels[env[x]].fields[f];
        match c {
            Cond::Is(b) => b.to_string(),
            Cond::Cmp(a, o, b) => {
                let [a, b] = [a, b].map(|n| self.num_text(*n, env));
                format!("{a} {} {b}", op_text(*o))
            }
            Cond::Names(x, f, y, whole) => {
                let f = field(*x, *f);
                let optional = f.refs.as_ref().is_some_and(|t| t.optional);
                let of = format!("x{x}.{}", f.name);
                match (optional, whole) {
                    (false, _) => format!("{of} == key x{y}"),
                    (true, true) => format!("{of} == Some {{ value: key x{y} }}"),
                    (true, false) => {
                        format!(
                            "(match {of} | Some {{ value: k }} -> k == key x{y} | None -> false)"
                        )
                    }
                }
            }
            Cond::SameKey(x, y, same) => {
                format!("key x{x} {} key x{y}", if *same { "==" } else { "!=" })
            }
            Cond::Or(a, b) => {
                format!("({} or {})", self.cond_text(a, env), self.cond_text(b, env))
            }
            Cond::Match(x, arms) => {
                let rel = env[*x];
                let at = env.len();
                let mut out = format!("(match x{x}");
                env.push(rel);
                for (c, arm) in arms {
                    let arm = self.cond_text(arm, env);
                    out += &format!(" | {} x{at} -> {arm}", self.rels[rel].ctors[*c]);
                }
                env.pop();
                out + ")"
            }
            Cond::Followed(x, f, g, o, n, none) => format!(
                "(match x{x}.{} | Some {{ value: k }} -> k.{} {} {n} | None -> {none})",
                field(*x, *f).name,
                ["g", "n"][*g],
                op_text(*o)
            ),
            Cond::Exists(of, some) => {
                let not = if *some { "" } else { "not " };
                format!("{not}(exists {})", self.nested_text(of, env))
            }
            Cond::Aggregate(agg, of, num, (o, n), none) => {
                let text = self.nested_text(of, env);
                let at = env.len();
                env.extend(of.gens.iter().map(|s| s.rel));
                let num = self.num_text(*num, env);
                env.truncate(at);
                let o = op_text(*o);
                match agg {
                    Agg::Count => format!("count({num} for {text}) {o} {n}"),
                    Agg::Sum => format!("sum({num} for {text}) {o} {n}"),
                    Agg::Min | Agg::Max => {
                        let agg = if *agg == Agg::Min { "min" } else { "max" };
                        format!(
                            "(match {agg}({num} for {text}) | Some {{ value: w }} -> w {o} {n} | None -> {none})"
                        )
                    }
                }
            }
        }
    }

    /// Returns the key `k` of relation `r` as a text names it.
    fn key(&self, r: usize, k: i64) -> String {
        match r {
            GRANTS => format!("catalog::grants.key({k})"),
            _ => format!("{}.key({k})", self.rels[r].name),
        }
    }

    /// Returns row `u` of key `k` of relation `r` as the engine prints it.
    pub(super) fn row(&self, r: usize, k: i64, u: &Row) -> String {
        let rel = &self.rels[r];
        let held = (0..rel.fields.len()).filter(|&f| rel.has(u.ctor, f));
        let fields: Vec<String> = held
            .map(|f| {
                let value = self.value(r, f, u.fields[f]).replace("catalog::", "");
                format!(", {}: {value}", rel.fields[f].name)
            })
            .collect();
        format!("{} {{ id: {k}{} }}", rel.ctors[u.ctor], fields.concat())
    }

    fn value(&self, r: usize, f: usize, v: Option<i64>) -> String {
        match (&self.rels[r].fields[f].refs, v) {
            (_, None) => "None".to_owned(),
            (None, Some(n)) => n.to_string(),
            (Some(t), Some(k)) if t.optional => format!("Some {{ value: {} }}", self.key(t.to, k)),
            (Some(t), Some(k)) => self.key(t.to, k),
        }
    }

    /// Returns a value for field `f` of relation `r`, nearly always one its constraint allows,
    /// or `None` when `state` holds no row a field must reference.
    fn refers(&mut self, r: usize, f: usize, state: &State) -> Option<Option<i64>> {
        let Some(t) = &self.rels[r].fields[f].refs else {
            return Some(Some(self.rng.below(3) as i64));
        };
        let live: Vec<i64> = (state[t.to].iter())
            .filter(|(_, u)| t.ctors.contains(&u.ctor))
            .map(|(k, _)| *k)
            .collect();
        let optional = t.optional;
        if optional && self.one_in(3) {
            return Some(None);
        }
        if self.one_in(25) {
            return Some(Some(1 + self.rng.below(KEYS) as i64));
        }
        match self.rng.pick_some(&live) {
            Some(k) => Some(Some(*k)),
            None => optional.then_some(None),
        }
    }

    fn write(&mut self, state: &State) -> Option<(String, Vec<Effect>)> {
        let r = 1 + self.rng.below(self.rels.len() as u64 - 1) as usize;
        let held: Vec<i64> = state[r].keys().copied().collect();
        let name = self.rels[r].name.clone();
        let insert = held.is_empty() || self.rng.below(5) < if held.len() > 2 { 1 } else { 3 };
        let ctors = self.rels[r].ctors.len() as u64;
        if insert {
            let free: Vec<i64> = (1..=KEYS as i64).filter(|k| !held.contains(k)).collect();
            let k = match self.rng.pick_some(&free) {
                Some(k) if !self.one_in(12) => *k,
                _ => 1 + self.rng.below(KEYS) as i64,
            };
            let ctor = self.rng.below(ctors) as usize;
            let (mut fields, mut gens, mut runs) = (Vec::new(), Vec::new(), true);
            let mut texts = vec![format!("id: {k}")];
            for f in 0..self.rels[r].fields.len() {
                if !self.rels[r].has(ctor, f) {
                    fields.push(None);
                    continue;
                }
                let v = self.refers(r, f, state)?;
                fields.push(v);
                let mut text = self.value(r, f, v);
                // A key of some constructors is written only from a row of one.
                if let (Some(t), Some(to)) = (&self.rels[r].fields[f].refs, v)
                    && t.ctors.len() < self.rels[t.to].ctors.len()
                {
                    let z = format!("z{}", gens.len());
                    let of = self.scope(t.to, &t.ctors);
                    gens.push((
                        format!("{z} in {of}"),
                        format!("key {z} == {}", self.key(t.to, to)),
                    ));
                    text = match t.optional {
                        true => format!("Some {{ value: key {z} }}"),
                        false => format!("key {z}"),
                    };
                    runs &= state[t.to]
                        .get(&to)
                        .is_some_and(|u| t.ctors.contains(&u.ctor));
                }
                texts.push(format!("{}: {text}", self.rels[r].fields[f].name));
            }
            let into = format!("insert {name}.{}", self.rels[r].ctors[ctor]);
            let row = format!("{{ {} }}", texts.join(", "));
            let (from, wheres): (Vec<String>, Vec<String>) = gens.into_iter().unzip();
            let text = match from.is_empty() {
                true => format!("{into} {row}"),
                false => format!(
                    "{into} from (from {} where {} select {row})",
                    from.join(", "),
                    wheres.join(" and ")
                ),
            };
            let row = Row { ctor, fields };
            return Some((
                text,
                runs.then_some(Effect::Insert(r, k, row))
                    .into_iter()
                    .collect(),
            ));
        }
        let k = *self.rng.pick(&held);
        let g = self.rng.below(3) as i64;
        let (pred, one) = match self.one_in(4) {
            true => (format!("x.g == {g}"), false),
            false => (format!("key x == {}", self.key(r, k)), true),
        };
        let hit = |at: &i64, u: &Row| {
            if one {
                *at == k
            } else {
                u.fields[0] == Some(g)
            }
        };
        if self.one_in(2) {
            let hits = state[r].iter().filter(|(at, u)| hit(at, u));
            let gone = hits.map(|(at, _)| Effect::Delete(r, *at)).collect();
            return Some((format!("delete x in {name} where {pred}"), gone));
        }
        let from = state[r][&k].ctor;
        let to = match self.one_in(2) {
            true => self.rng.below(ctors) as usize,
            false => from,
        };
        let mut set: Vec<(usize, Option<i64>)> = Vec::new();
        for f in 0..self.rels[r].fields.len() {
            let own = self.rels[r].fields[f].ctor.is_some();
            let must = own && to != from;
            if !self.rels[r].has(to, f) || !must && self.one_in(2) {
                continue;
            }
            let narrow = self.rels[r].fields[f].refs.as_ref();
            let narrow = narrow.is_some_and(|t| t.ctors.len() < self.rels[t.to].ctors.len());
            let v = match narrow {
                true => None,
                false => self.refers(r, f, state)?,
            };
            if v.is_none() && !self.rels[r].fields[f].refs.as_ref()?.optional {
                return None;
            }
            set.push((f, v));
        }
        if set.is_empty() {
            return None;
        }
        let texts: Vec<String> = (set.iter())
            .map(|&(f, v)| format!("{}: {}", self.rels[r].fields[f].name, self.value(r, f, v)))
            .collect();
        let effects = (state[r].iter())
            .filter(|(at, u)| u.ctor == from && hit(at, u))
            .map(|(at, u)| {
                let mut new = Row {
                    ctor: to,
                    fields: u.fields.clone(),
                };
                for (f, v) in new.fields.iter_mut().enumerate() {
                    *v = v.filter(|_| self.rels[r].has(to, f));
                }
                for &(f, v) in &set {
                    new.fields[f] = v;
                }
                Effect::Replace(r, *at, new)
            })
            .collect();
        let names = &self.rels[r].ctors;
        let text = format!(
            "update x in {name}.{} where {pred} set {} {{ x with {} }}",
            names[from],
            names[to],
            texts.join(", ")
        );
        Some((text, effects))
    }

    /// Returns a statement of one to four writes over `state`, or `None` when none is drawn.
    pub(super) fn statement(&mut self, state: &State) -> Option<(String, Vec<Effect>, usize)> {
        let n = *self.rng.pick(&[1, 1, 2, 3, 4]);
        let writes: Vec<_> = (0..n).filter_map(|_| self.write(state)).collect();
        let n = writes.len();
        let (texts, effects): (Vec<String>, Vec<Vec<Effect>>) = writes.into_iter().unzip();
        let text = match texts.as_slice() {
            [] => return None,
            [one] => one.clone(),
            many => format!("transact\n  {}", many.join("\n  ")),
        };
        Some((text, effects.into_iter().flatten().collect(), n))
    }
}

fn op_text(op: Op) -> &'static str {
    match op {
        Op::Eq => "==",
        Op::Ne => "!=",
        Op::Lt => "<",
        Op::Gt => ">",
    }
}

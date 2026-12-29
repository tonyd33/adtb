//! Contract: a read, an update, a delete, a constraint's check and a reference find every row they
//! range over, and a fault a query has is raised, whatever indexes a relation declares. Each
//! expected answer is worked out here over the rows as Rust values, by neither the engine nor the
//! reference interpreter.

use std::collections::BTreeSet;

use super::*;

/// The declarations but the indexes, which follow `ts`'s key clause.
const DECLS: &str = "\
type St ordered = Draft | Sent { at: I64 } | Paid { at: I64, ref: I64 }
type U = { id: Key us, k: I64 }
type T { id: Key ts, n: I64, m: I64, f: F64, s: Text, o: Option I64, u: Key us, st: St }
  = A { k: I64 } | B { k: I64 } | C
define fn opt (o: Option I64) -> Option I64 = o
define fn stv (s: St) -> St = s
relation us : U key id generate sequence
relation ts : T key id generate sequence";

/// The targets, the last named by one row alone, which every index of a path leaves out.
const US: i64 = 4;
const TEXTS: [&str; 5] = ["", "a", "A", "b", "ab"];
const FLOATS: [f64; 4] = [-1.5, 0.0, 0.5, 2.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Draft,
    Sent { at: i64 },
    Paid { at: i64, by: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ctor {
    A,
    B,
    C,
}

#[derive(Clone, Debug)]
struct Row {
    id: i64,
    ctor: Ctor,
    n: i64,
    /// The divisor of the conditions that may fault.
    m: i64,
    f: f64,
    s: &'static str,
    o: Option<i64>,
    u: i64,
    st: Status,
    /// The field of constructors `A` and `B`.
    k: i64,
}

/// A field every constructor has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    N,
    F,
    S,
    O,
    U,
    St,
}

const FIELDS: [Field; 6] = [Field::N, Field::F, Field::S, Field::O, Field::U, Field::St];

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum V {
    Int(i64),
    Float(f64),
    Text(&'static str),
    Opt(Option<i64>),
    Key(i64),
    St(Status),
}

fn small(rng: &mut Rng) -> i64 {
    rng.below(3) as i64
}

fn status(rng: &mut Rng) -> Status {
    let at = small(rng);
    match rng.below(3) {
        0 => Status::Draft,
        1 => Status::Sent { at },
        _ => Status::Paid { at, by: small(rng) },
    }
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::N => "n",
            Field::F => "f",
            Field::S => "s",
            Field::O => "o",
            Field::U => "u",
            Field::St => "st",
        }
    }

    fn of(self, r: &Row) -> V {
        match self {
            Field::N => V::Int(r.n),
            Field::F => V::Float(r.f),
            Field::S => V::Text(r.s),
            Field::O => V::Opt(r.o),
            Field::U => V::Key(r.u),
            Field::St => V::St(r.st),
        }
    }

    /// Returns a value of the field, the same as some row's one time in two or more.
    fn draw(self, rng: &mut Rng, rows: &[Row]) -> V {
        match rng.pick_some(rows) {
            Some(r) if rng.below(2) == 0 => self.of(r),
            _ => self.of(&Row::draw(rng, 0)),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::Draft => f.write_str("Draft"),
            Status::Sent { at } => write!(f, "Sent {{ at: {at} }}"),
            Status::Paid { at, by } => write!(f, "Paid {{ at: {at}, ref: {by} }}"),
        }
    }
}

impl fmt::Display for V {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            V::Int(n) => write!(f, "{n}"),
            V::Float(x) => write!(f, "({x:?})"),
            V::Text(s) => write!(f, "{s:?}"),
            V::Opt(None) => f.write_str("opt(None)"),
            V::Opt(Some(n)) => write!(f, "opt(Some {{ value: {n} }})"),
            V::Key(k) => write!(f, "us.key({k})"),
            V::St(s) => write!(f, "stv({s})"),
        }
    }
}

impl Row {
    fn draw(rng: &mut Rng, id: i64) -> Row {
        Row {
            id,
            ctor: *rng.pick(&[Ctor::A, Ctor::B, Ctor::C]),
            n: small(rng),
            m: 1 + small(rng),
            f: *rng.pick(&FLOATS),
            s: rng.pick(&TEXTS),
            o: (rng.below(3) != 0).then(|| small(rng)),
            u: 1 + rng.below(US as u64 - 1) as i64,
            st: status(rng),
            k: small(rng),
        }
    }

    /// Returns the row as the constructor expression an insert takes.
    fn text(&self) -> String {
        let Row {
            id,
            n,
            m,
            s,
            u,
            st,
            k,
            ..
        } = self;
        let o = match self.o {
            Some(v) => format!("Some {{ value: {v} }}"),
            None => "None".to_owned(),
        };
        let own = match self.ctor {
            Ctor::A | Ctor::B => format!(", k: {k}"),
            Ctor::C => String::new(),
        };
        format!(
            "{:?} {{ id: ts.key({id}), n: {n}, m: {m}, f: ({:?}), s: {s:?}, o: {o}, u: us.key({u}), st: {st}{own} }}",
            self.ctor, self.f
        )
    }
}

/// An element of an index: its text and whether a row has a value for it.
type Element = (&'static str, fn(&Row) -> bool);

const ELEMENTS: [Element; 14] = [
    ("n", |_| true),
    ("f", |_| true),
    ("s", |_| true),
    ("o", |_| true),
    ("u", |_| true),
    ("st", |_| true),
    ("m", |_| true),
    ("n + 1", |_| true),
    ("lower(s)", |_| true),
    ("tag(st)", |_| true),
    ("st.Sent.at", |r| matches!(r.st, Status::Sent { .. })),
    ("st.Paid.at", |r| matches!(r.st, Status::Paid { .. })),
    ("st.Paid.ref", |r| matches!(r.st, Status::Paid { .. })),
    ("o.Some.value", |r| r.o.is_some()),
];

/// The elements of [`ELEMENTS`] that are fields, and those that leave out rows.
const PLAIN: Range<usize> = 0..6;
const LEAVING: Range<usize> = 10..14;

/// An index of one to three elements over the constructors `ctors`, unique through a last element
/// `id` when `unique`.
#[derive(Clone, Debug)]
struct Index {
    elements: Vec<Element>,
    ctors: &'static [Ctor],
    unique: bool,
}

const EVERY: &[Ctor] = &[Ctor::A, Ctor::B, Ctor::C];

impl Index {
    fn draw(rng: &mut Rng) -> Index {
        let within = |rng: &mut Rng, r: Range<usize>| {
            ELEMENTS[r.start + rng.below((r.end - r.start) as u64) as usize]
        };
        let mut elements = vec![match rng.below(4) {
            0 => within(rng, 0..ELEMENTS.len()),
            _ => within(rng, PLAIN),
        }];
        for _ in 0..rng.below(3) {
            let e = match rng.below(2) {
                0 => within(rng, LEAVING),
                _ => within(rng, 0..ELEMENTS.len()),
            };
            if elements.iter().all(|(t, _)| *t != e.0) {
                elements.push(e);
            }
        }
        let ctors = match rng.below(5) {
            0 => &[Ctor::A] as &[Ctor],
            1 => &[Ctor::A, Ctor::B],
            _ => EVERY,
        };
        if ctors.len() < 3 {
            elements.insert(rng.below(2) as usize, ("k", |_| true));
        }
        Index {
            elements,
            ctors,
            unique: rng.below(6) == 0,
        }
    }

    fn text(&self) -> String {
        let mut elements: Vec<&str> = self.elements.iter().map(|(t, _)| *t).collect();
        if self.unique {
            elements.push("id");
        }
        let verb = if self.unique { "unique" } else { "index" };
        let scope = match self.ctors {
            [Ctor::A] => " in A",
            [_, _] => " in (A | B)",
            _ => "",
        };
        format!("{verb} ({}){scope}", elements.join(", "))
    }

    /// Returns whether it leads with `f` over every constructor and has no entry for `r`.
    fn leaves_out(&self, f: Field, r: &Row) -> bool {
        self.leads(f) && !self.elements.iter().all(|(_, has)| has(r))
    }

    fn leads(&self, f: Field) -> bool {
        self.ctors.len() == 3 && self.elements[0].0 == f.name()
    }
}

/// Returns drawn indexes, no two alike, one time in two with none leading with the reference but
/// one that leaves out rows.
fn indexes(rng: &mut Rng) -> Vec<Index> {
    let mut out: Vec<Index> = Vec::new();
    for _ in 0..8 {
        let i = Index::draw(rng);
        if out.iter().all(|j| j.text() != i.text()) {
            out.push(i);
        }
    }
    if rng.below(2) == 0 {
        let path = ELEMENTS[LEAVING.start + rng.below(LEAVING.len() as u64) as usize];
        out.retain(|i| !i.leads(Field::U));
        out.push(Index {
            elements: vec![("u", |_| true), path],
            ctors: EVERY,
            unique: rng.below(2) == 0,
        });
    }
    out
}

/// The constructor an arm that yields rows names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Live {
    Sent,
    Paid,
    Some,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Eq,
    Lt,
    Ge,
}

/// A condition over the variables bound, each by its position.
#[derive(Clone, Debug)]
enum Cond {
    Cmp(usize, Field, Op, V),
    /// The integer `n + 1`, the text `lower(s)` or the tag of `st` equal to a value's.
    Next(usize, i64),
    Lower(usize, &'static str),
    Tag(usize, Status),
    /// A match whose arm of `Live` compares its field, `ref` for `Paid`, and asks `and` too.
    Arm(usize, Live, i64, Option<Box<Cond>>),
    /// A match on the row whose arm `A` compares `k`.
    Own(usize, i64),
    /// The variable's field equal to that of the first.
    Join(usize, Field),
    /// `6 / m > v`, which faults where `m` is 0.
    Div(usize, i64),
}

const VARS: [&str; 2] = ["a", "b"];

fn arms(var: usize, live: Live, yields: &str, not: &str) -> String {
    let (field, ctor, others): (_, _, &[&str]) = match live {
        Live::Sent => ("st", "Sent", &["Draft", "Paid _"]),
        Live::Paid => ("st", "Paid", &["Draft", "Sent _"]),
        Live::Some => ("o", "Some", &["None"]),
    };
    let others: String = others.iter().map(|c| format!(" | {c} -> {not}")).collect();
    format!(
        "(match {}.{field} | {ctor} w -> {yields}{others})",
        VARS[var]
    )
}

impl Live {
    /// Returns the integer the arm compares, `None` for a row of another arm.
    fn value(self, r: &Row) -> Option<i64> {
        match (self, r.st) {
            (Live::Sent, Status::Sent { at }) => Some(at),
            (Live::Paid, Status::Paid { by, .. }) => Some(by),
            (Live::Some, _) => r.o,
            _ => None,
        }
    }
}

impl Cond {
    /// Returns a condition that never faults on variable `var`, a row of one of `ctors`.
    fn draw(rng: &mut Rng, var: usize, ctors: &[Ctor], rows: &[Row]) -> Cond {
        match rng.below(12) {
            0 => Cond::Next(var, 1 + small(rng)),
            1 => Cond::Lower(var, rng.pick(&["a", "b", "ab"])),
            2 => Cond::Tag(var, status(rng)),
            3..=5 => {
                let live = *rng.pick(&[Live::Sent, Live::Paid, Live::Some]);
                let and = (rng.below(2) == 0).then(|| Box::new(Cond::cmp(rng, var, rows)));
                Cond::Arm(var, live, small(rng), and)
            }
            6 if ctors.len() == 3 => Cond::Own(var, small(rng)),
            _ => Cond::cmp(rng, var, rows),
        }
    }

    fn cmp(rng: &mut Rng, var: usize, rows: &[Row]) -> Cond {
        let f = *rng.pick(&FIELDS);
        let op = match f {
            Field::O | Field::U => Op::Eq,
            _ => *rng.pick(&[Op::Eq, Op::Eq, Op::Eq, Op::Lt, Op::Ge]),
        };
        Cond::Cmp(var, f, op, f.draw(rng, rows))
    }

    fn text(&self) -> String {
        match self {
            Cond::Cmp(x, f, op, v) => {
                let op = match op {
                    Op::Eq => "==",
                    Op::Lt => "<",
                    Op::Ge => ">=",
                };
                format!("{}.{} {op} {v}", VARS[*x], f.name())
            }
            Cond::Next(x, v) => format!("{}.n + 1 == {v}", VARS[*x]),
            Cond::Lower(x, v) => format!("lower({}.s) == {v:?}", VARS[*x]),
            Cond::Tag(x, v) => format!("tag({}.st) == tag(stv({v}))", VARS[*x]),
            Cond::Arm(x, live, v, and) => {
                let field = match live {
                    Live::Sent => "at",
                    Live::Paid => "ref",
                    Live::Some => "value",
                };
                let and = and.iter().map(|c| format!(" and {}", c.text()));
                let and: String = and.collect();
                arms(*x, *live, &format!("(w.{field} == {v}{and})"), "false")
            }
            Cond::Own(x, v) => format!(
                "(match {} | A w -> w.k == {v} | B _ -> false | C _ -> false)",
                VARS[*x]
            ),
            Cond::Join(x, f) => format!("{}.{} == a.{}", VARS[*x], f.name(), f.name()),
            Cond::Div(x, v) => format!("6 / {}.m > {v}", VARS[*x]),
        }
    }

    /// Returns whether the condition holds of `rows`, one for each variable, `None` when it
    /// faults.
    fn holds(&self, rows: &[&Row]) -> Option<bool> {
        Some(match self {
            Cond::Cmp(x, f, op, v) => {
                let got = f.of(rows[*x]);
                match op {
                    Op::Eq => got == *v,
                    Op::Lt => got < *v,
                    Op::Ge => got >= *v,
                }
            }
            Cond::Next(x, v) => rows[*x].n + 1 == *v,
            Cond::Lower(x, v) => rows[*x].s.to_lowercase() == *v,
            Cond::Tag(x, v) => std::mem::discriminant(&rows[*x].st) == std::mem::discriminant(v),
            Cond::Arm(x, live, v, and) => {
                live.value(rows[*x]) == Some(*v)
                    && match and {
                        Some(c) => c.holds(rows)?,
                        None => true,
                    }
            }
            Cond::Own(x, v) => rows[*x].ctor == Ctor::A && rows[*x].k == *v,
            Cond::Join(x, f) => f.of(rows[*x]) == f.of(rows[0]),
            Cond::Div(x, v) => 6i64.checked_div(rows[*x].m)? > *v,
        })
    }

    fn fixes(&self, var: usize) -> Option<Field> {
        match self {
            Cond::Cmp(x, f, Op::Eq, _) if *x == var => Some(*f),
            _ => None,
        }
    }
}

/// Returns whether every condition of `conds` holds of `rows`, asked in order until one does not,
/// `None` when one asked faults.
fn all(conds: &[Cond], rows: &[&Row]) -> Option<bool> {
    for c in conds {
        if !c.holds(rows)? {
            return Some(false);
        }
    }
    Some(true)
}

/// A generator after the others whose source is a match on a row: its arm of `live` yields one
/// element where `conds` hold, or what `inner` does.
#[derive(Clone, Debug)]
struct Tail {
    var: usize,
    live: Live,
    conds: Vec<Cond>,
    inner: Option<Box<Tail>>,
}

impl Tail {
    fn draw(rng: &mut Rng, var: usize, ctors: &[Ctor], rows: &[Row], depth: usize) -> Tail {
        let mut conds: Vec<Cond> = (0..rng.below(2))
            .map(|_| Cond::draw(rng, var, ctors, rows))
            .collect();
        if rng.below(3) == 0 {
            conds.push(Cond::Div(var, small(rng)));
        }
        if rng.below(2) == 0 {
            conds.push(Cond::cmp(rng, var, rows));
        }
        Tail {
            var,
            live: *rng.pick(&[Live::Sent, Live::Paid, Live::Some]),
            conds,
            inner: (depth > 0 && rng.below(3) == 0)
                .then(|| Box::new(Tail::draw(rng, var, ctors, rows, depth - 1))),
        }
    }

    fn text(&self) -> String {
        let inner = self.inner.as_ref().map_or("[1]".to_owned(), |t| t.text());
        let body = self.conds.iter().rev().fold(inner, |body, c| {
            format!("(if {} then {body} else [])", c.text())
        });
        arms(self.var, self.live, &body, "[]")
    }

    fn yields(&self, rows: &[&Row]) -> Option<bool> {
        if self.live.value(rows[self.var]).is_none() {
            return Some(false);
        }
        Some(
            all(&self.conds, rows)?
                && match &self.inner {
                    Some(t) => t.yields(rows)?,
                    None => true,
                },
        )
    }

    /// Returns the fields an equality fixes past a condition that may fault, `past` when one
    /// stands before the match.
    fn fixed_past(&self, mut past: bool, out: &mut Vec<Field>) {
        for c in &self.conds {
            past |= matches!(c, Cond::Div(..));
            out.extend(c.fixes(self.var).filter(|_| past));
        }
        if let Some(t) = &self.inner {
            t.fixed_past(past, out);
        }
    }
}

/// A query over one or two generators of `ts`, or of constructors of it, each with the conditions
/// asked before the next, selecting the keys bound.
#[derive(Clone, Debug)]
struct Drawn {
    gens: Vec<(&'static [Ctor], Vec<Cond>)>,
    tail: Option<Tail>,
}

impl Drawn {
    /// Returns a query over `rows`, one time in three fixing the field an index of `indexes` leads
    /// with to its value in a row the index has no entry for, and at times fixing such a field in a
    /// match after a condition that may fault.
    fn draw(rng: &mut Rng, indexes: &[Index], rows: &[Row]) -> Drawn {
        let mut gens = Vec::new();
        let pairs = |f: Field| rows.iter().map(move |r| (f, r));
        let left: Vec<(Field, &Row)> = (FIELDS.into_iter().flat_map(pairs))
            .filter(|(f, r)| indexes.iter().any(|i| i.leaves_out(*f, r)))
            .collect();
        let aimed = match rng.below(3) {
            0 => rng.pick_some(&left),
            _ => None,
        };
        for var in 0..=rng.below(2) as usize {
            let aimed = aimed.filter(|_| var == 0);
            let ctors = match rng.below(6) {
                _ if aimed.is_some() => EVERY,
                0 => &[Ctor::A] as &[Ctor],
                1 => &[Ctor::A, Ctor::B],
                _ => EVERY,
            };
            let mut conds: Vec<Cond> = (aimed.iter())
                .map(|(f, r)| Cond::Cmp(var, *f, Op::Eq, f.of(r)))
                .collect();
            if var > 0 {
                conds.push(Cond::Join(var, *rng.pick(&FIELDS)));
            }
            if rng.below(6) == 0 {
                conds.push(Cond::Div(var, small(rng)));
            }
            for _ in 0..rng.below(3) {
                conds.push(Cond::draw(rng, var, ctors, rows));
            }
            gens.push((ctors, conds));
        }
        let var = rng.below(gens.len() as u64) as usize;
        let mut tail = (rng.below(3) == 0).then(|| Tail::draw(rng, var, gens[var].0, rows, 1));
        let leading: Vec<Field> = (FIELDS.into_iter())
            .filter(|f| indexes.iter().any(|i| i.leads(*f)))
            .collect();
        if aimed.is_none()
            && rng.below(6) == 0
            && let Some(f) = rng.pick_some(&leading)
        {
            gens = vec![(EVERY, vec![Cond::Div(0, small(rng))])];
            tail = Some(Tail {
                var: 0,
                live: *rng.pick(&[Live::Sent, Live::Paid, Live::Some]),
                conds: vec![Cond::Cmp(0, *f, Op::Eq, f.draw(rng, rows))],
                inner: None,
            });
        }
        Drawn { gens, tail }
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for (x, (ctors, conds)) in self.gens.iter().enumerate() {
            let source = match ctors {
                [Ctor::A] => "ts.A",
                [_, _] => "ts.(A | B)",
                _ => "ts",
            };
            out.push_str(&format!("from {} in {source} ", VARS[x]));
            for c in conds {
                out.push_str(&format!("where {} ", c.text()));
            }
        }
        if let Some(t) = &self.tail {
            out.push_str(&format!("from y in {} ", t.text()));
        }
        let ids: Vec<String> = VARS[..self.gens.len()]
            .iter()
            .map(|x| format!("value({x}.id)"))
            .collect();
        format!("{out}select {}", ids.join(" * 1000 + "))
    }

    /// Returns the answer over `rows`.
    fn answer(&self, rows: &[Row]) -> Got {
        let mut bound: Vec<Vec<&Row>> = vec![Vec::new()];
        let mut faulted = false;
        for (ctors, conds) in &self.gens {
            let mut next = Vec::new();
            for b in &bound {
                for r in rows.iter().filter(|r| ctors.contains(&r.ctor)) {
                    let b: Vec<&Row> = b.iter().copied().chain([r]).collect();
                    match all(conds, &b) {
                        Some(true) => next.push(b),
                        Some(false) => {}
                        None => faulted = true,
                    }
                }
            }
            bound = next;
        }
        let mut out = BTreeSet::new();
        for b in &bound {
            match self.tail.as_ref().map_or(Some(true), |t| t.yields(b)) {
                Some(true) => {
                    out.insert(b.iter().fold(0, |n, r| n * 1000 + r.id));
                }
                Some(false) => {}
                None => faulted = true,
            }
        }
        match faulted {
            true => Got::Faulted,
            false => ints(out),
        }
    }

    /// Returns whether a condition of the first generator fixes a field that an index of `indexes`
    /// leads with, and that index has no entry for a row of `rows` the generator keeps.
    fn wants_left_out(&self, indexes: &[Index], rows: &[Row]) -> bool {
        let (ctors, conds) = &self.gens[0];
        let kept = |r: &&Row| ctors.contains(&r.ctor) && all(conds, &[r]) == Some(true);
        rows.iter().filter(kept).any(|r| {
            let mut fixed = conds.iter().filter_map(|c| c.fixes(0));
            fixed.any(|f| indexes.iter().any(|i| i.leaves_out(f, r)))
        })
    }

    /// Returns whether the match after its conditions fixes, past one that may fault, a field that
    /// an index of `indexes` leads with.
    fn fixes_past_a_fault(&self, indexes: &[Index]) -> bool {
        let Some(t) = &self.tail else { return false };
        let conds = &self.gens[t.var].1;
        let mut out = Vec::new();
        t.fixed_past(conds.iter().any(|c| matches!(c, Cond::Div(..))), &mut out);
        out.iter().any(|f| indexes.iter().any(|i| i.leads(*f)))
    }
}

fn ints(rows: impl IntoIterator<Item = i64>) -> Got {
    let mut rows: Vec<Value> = rows.into_iter().map(Value::Int).collect();
    rows.sort();
    Got::Rows(rows)
}

/// Returns the migration declaring the schema with `indexes` and then `more`.
fn migration(indexes: &[Index], more: &str) -> String {
    let mut out = String::from("module app\nadd module app\n");
    for line in DECLS.lines() {
        let verb = match line {
            l if l.starts_with("type ") || l.starts_with("relation ") => "add ",
            _ => "",
        };
        out.push_str(&format!("{verb}{line}\n"));
    }
    for i in indexes {
        out.push_str(&format!("  {}\n", i.text()));
    }
    out + more
}

fn insert_us() -> String {
    let us: Vec<String> = (1..=US)
        .map(|k| format!("U {{ id: us.key({k}), k: {k} }}"))
        .collect();
    format!("insert us from [{}]", us.join(", "))
}

/// Returns how the write `text` ends on `db`: no rows, or its fault or rejection.
fn written(db: &Database<SimRuntime>, text: &str) -> Got {
    match db.query_text(text, &[], &CallOptions::default()) {
        Ok(_) => ints([]),
        Err(e) => engine_failed(e),
    }
}

fn violated(constraint: &str) -> Got {
    Got::Rejected(Reason::Violated {
        constraint: constraint.to_owned(),
    })
}

/// A write and what it leaves of the rows when it is not refused.
struct Write {
    text: String,
    /// How the statement ends when no constraint refuses it.
    ends: Got,
    after: Vec<Row>,
}

/// Returns a write of `rows` by a condition: an update of `n` in one constructor or a delete.
fn by_condition(rng: &mut Rng, rows: &[Row]) -> Write {
    let update = rng.below(3) != 0;
    let ctors = if update { &[Ctor::A] } else { EVERY };
    let mut conds = vec![Cond::draw(rng, 0, ctors, rows)];
    if rng.below(5) == 0 {
        conds.insert(rng.below(2) as usize, Cond::Div(0, small(rng)));
    }
    let wheres: Vec<String> = conds.iter().map(Cond::text).collect();
    let wheres = wheres.join(" and ");
    let n = 3 + small(rng);
    let (mut after, mut faulted) = (Vec::new(), false);
    for r in rows {
        if update && r.ctor != Ctor::A {
            after.push(r.clone());
            continue;
        }
        match all(&conds, &[r]) {
            Some(true) if update => after.push(Row { n, ..r.clone() }),
            Some(true) => {}
            Some(false) => after.push(r.clone()),
            None => faulted = true,
        }
    }
    let text = match update {
        true => format!("update a in ts.A where {wheres} set A {{ a with n: {n} }}"),
        false => format!("delete a in ts where {wheres}"),
    };
    match faulted {
        true => Write {
            text,
            ends: Got::Faulted,
            after: rows.to_vec(),
        },
        false => Write {
            text,
            ends: ints([]),
            after,
        },
    }
}

const CONTENTS: &str = "from a in ts select value(a.id) * 1000 + a.n";

fn contents(rows: &[Row]) -> Got {
    ints(rows.iter().map(|r| r.id * 1000 + r.n))
}

/// How often a sweep reached each case it is for.
#[derive(Clone, Copy, Debug, Default)]
struct Reached {
    /// Queries fixing the field an index leads with, wanting a row the index has no entry for.
    left_out: usize,
    /// Queries that fault though a match past the fault fixes a field an index leads with.
    faults: usize,
    /// Each write by a condition that changes a row or faults.
    writes: usize,
    /// Each delete of a target named only by rows no index leading with the reference holds.
    referred: usize,
    /// Constraints admitted, constraints refused for an index, and writes one refuses.
    admitted: usize,
    unadmitted: usize,
    violations: usize,
}

/// Fail unless `got` is `want`.
fn expect(what: &str, text: &str, want: &Got, got: &Got) {
    assert!(
        got.agrees(want, 0.0),
        "{what}:\n{text}\nthe engine gives {got:?}, the rows {want:?}"
    );
}

/// The databases of a default run of each search, [`profile::deep`] sized.
const DATABASES: u64 = 8;
const ROWS: i64 = 14;
const READS: usize = 40;
const WRITES: usize = 6;

/// Run the queries and then the writes of `seed` over a schema with drawn indexes and one with
/// none.
fn reads(seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let indexes = indexes(&mut rng);
    let mut rows: Vec<Row> = (1..=ROWS).map(|id| Row::draw(&mut rng, id)).collect();
    if rng.below(3) != 0 {
        let at = rng.below(rows.len() as u64) as usize;
        rows[at].m = 0;
    }
    let last = rows.last_mut().expect("rows are drawn");
    (last.u, last.o, last.st) = (US, None, Status::Draft);
    let queries: Vec<Drawn> = (0..READS)
        .map(|_| Drawn::draw(&mut rng, &indexes, &rows))
        .collect();
    for q in &queries {
        reached.left_out += usize::from(q.wants_left_out(&indexes, &rows));
        let faults = q.answer(&rows) == Got::Faulted && q.fixes_past_a_fault(&indexes);
        reached.faults += usize::from(faults);
    }
    let mut after = rows.clone();
    let writes: Vec<Write> = (0..WRITES)
        .map(|_| {
            let w = by_condition(&mut rng, &after);
            let changes = contents(&after) != contents(&w.after) || w.ends == Got::Faulted;
            reached.writes += usize::from(changes);
            after.clone_from(&w.after);
            w
        })
        .collect();
    for u in 1..=US {
        let names: Vec<&Row> = after.iter().filter(|r| r.u == u).collect();
        let mut leading = indexes.iter().filter(|i| i.leads(Field::U)).peekable();
        let hidden = leading.peek().is_some()
            && leading.all(|i| names.iter().all(|r| i.leaves_out(Field::U, r)));
        reached.referred += usize::from(!names.is_empty() && hidden);
    }
    for indexes in [indexes.as_slice(), &[]] {
        let log = migration(indexes, "");
        process(&mut Sim::new(seed, Config::default()), |rt| {
            let db = open(rt, std::slice::from_ref(&log));
            let load: Vec<String> = rows.iter().map(Row::text).collect();
            write(
                &db,
                &[insert_us(), format!("insert ts from [{}]", load.join(", "))],
            );
            let at = format!("seed {seed}\n{log}{}", load.join("\n"));
            for q in &queries {
                let text = q.text();
                expect(&at, &text, &q.answer(&rows), &engine_eval(&db, &text));
            }
            for w in &writes {
                expect(&at, &w.text, &w.ends, &written(&db, &w.text));
                expect(
                    &at,
                    &w.text,
                    &contents(&w.after),
                    &engine_eval(&db, CONTENTS),
                );
            }
            for u in 1..=US {
                let text = format!("delete x in us where x.k == {u}");
                let want = match after.iter().any(|r| r.u == u) {
                    true => violated("app::ts.u"),
                    false => ints([]),
                };
                expect(&at, &text, &want, &written(&db, &text));
            }
            close(db);
        });
    }
}

#[test]
fn reads_writes_and_references_answer_alike_whatever_index_exists() {
    let mut reached = Reached::default();
    for seed in seeds_of(DATABASES) {
        reads(seed, &mut reached);
    }
    let floors = [
        ("a row an index leaves out, wanted", reached.left_out, 30),
        ("a fault before a match that fixes", reached.faults, 12),
        ("a write by a condition", reached.writes, 10),
        ("a target named by rows left out", reached.referred, 2),
    ];
    for (what, count, floor) in floors {
        profile::assert_reached(what, count, floor);
    }
}

/// The schemas of a default run of the constraint search, [`profile::deep`] sized, and the writes
/// over each.
const CONSTRAINTS: u64 = 32;
const CHANGES: i64 = 16;

/// Returns the refusals of the constraint of `conds` for want of an index on the fields its
/// equalities fix in the row bound at one variable, one for each set of constructors whose changes it
/// checks and each it reads: the equality of a match's arm fixes `k` in the rows of that arm alone.
fn unindexed(conds: &[Cond]) -> Vec<String> {
    let fixed = |var: usize, own: bool| {
        let mut fields: Vec<&str> = Vec::new();
        for c in conds {
            let fixed = match c {
                Cond::Join(_, f) => Some(f.name()),
                Cond::Own(x, _) if *x == var => own.then_some("k"),
                c => c.fixes(var).map(Field::name),
            };
            if let Some(f) = fixed
                && !fields.contains(&f)
            {
                fields.push(f);
            }
        }
        fields.join(", ")
    };
    let scopes = ["", ".A", ".B", ".C", ".(A | B)", ".(A | C)", ".(B | C)"];
    let mut out = Vec::new();
    for index in [
        fixed(0, false),
        fixed(1, false),
        fixed(0, true),
        fixed(1, true),
    ] {
        for changed in scopes {
            for read in scopes {
                out.push(format!(
                    "constraint app::no is not admitted: changes to app::ts{changed}: index ({index}) \
                     in app::ts{read} is missing"
                ));
            }
        }
    }
    out
}

/// Judge the writes of `seed` under a constraint over pairs of rows that agree on a field, in a
/// schema with drawn indexes.
fn constrained(seed: u64, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let indexes = indexes(&mut rng);
    let mut conds = vec![Cond::Join(1, *rng.pick(&FIELDS))];
    for var in 0..2 {
        for _ in 0..rng.below(2) {
            conds.push(Cond::draw(&mut rng, var, EVERY, &[]));
        }
    }
    let wheres: Vec<String> = conds.iter().map(Cond::text).collect();
    let constraint = format!(
        "add constraint no = from a in ts from b in ts where {} and a.id != b.id select a\n",
        wheres.join(" and ")
    );
    let holds = |rows: &[Row]| {
        let pairs = rows.iter().flat_map(|a| rows.iter().map(move |b| [a, b]));
        !pairs
            .filter(|[a, b]| a.id != b.id)
            .any(|p| all(&conds, &p) == Some(true))
    };
    let log = migration(&indexes, &constraint);
    process(&mut Sim::new(seed, Config::default()), |rt| {
        let db = match try_open(rt, std::slice::from_ref(&log)) {
            Ok(db) => db,
            Err(OpenError::MigrationRefused {
                version: 1,
                reason:
                    Error::Rejected {
                        reason: RejectReason::SchemaRefused { operator, detail },
                    },
            }) => {
                let stated = unindexed(&conds);
                let other: Vec<&str> = (detail.lines())
                    .filter(|l| !stated.iter().any(|s| s == l))
                    .collect();
                assert_eq!(
                    (String::new(), Vec::<&str>::new()),
                    (operator, other),
                    "seed {seed}\n{log}"
                );
                reached.unadmitted += 1;
                return;
            }
            Err(e) => panic!("seed {seed}: {e:?}\n{log}"),
        };
        reached.admitted += 1;
        write(&db, &[insert_us()]);
        let mut rows: Vec<Row> = Vec::new();
        let mut done = String::new();
        for id in 1..=CHANGES {
            let w = match rng.below(4) {
                0 if !rows.is_empty() => by_condition(&mut rng, &rows),
                _ => {
                    let row = Row::draw(&mut rng, id);
                    Write {
                        text: format!("insert ts from [{}]", row.text()),
                        ends: ints([]),
                        after: rows.iter().cloned().chain([row]).collect(),
                    }
                }
            };
            let want = match holds(&w.after) {
                true => w.ends.clone(),
                false => violated("app::no"),
            };
            done.push_str(&format!("{}\n", w.text));
            let at = format!("seed {seed}\n{log}{done}");
            expect(&at, &w.text, &want, &written(&db, &w.text));
            if want == violated("app::no") {
                reached.violations += 1;
            } else {
                rows = w.after;
            }
        }
        expect(
            &format!("seed {seed}\n{log}{done}"),
            CONTENTS,
            &contents(&rows),
            &engine_eval(&db, CONTENTS),
        );
        close(db);
    });
}

#[test]
fn a_constraint_refuses_the_same_writes_whatever_index_admits_it() {
    let mut reached = Reached::default();
    for seed in seeds_of(CONSTRAINTS) {
        constrained(seed, &mut reached);
    }
    let floors = [
        ("a constraint admitted", reached.admitted, 6),
        ("a constraint refused for an index", reached.unadmitted, 8),
        ("a write a constraint refuses", reached.violations, 20),
    ];
    for (what, count, floor) in floors {
        profile::assert_reached(what, count, floor);
    }
}

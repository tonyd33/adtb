//! Texts that call functions more than once with one argument: a schema whose function bodies are
//! drawn, a constraint over them, and queries and writes over that schema, each a function of its
//! seed alone.

use crate::Rng;

/// A schema and statements over it.
#[derive(Clone, Debug)]
pub struct Case {
    /// The declarations of module `app`.
    pub decls: String,
    /// The writes that load a database of it, each of which it accepts.
    pub load: Vec<String>,
    pub queries: Vec<Text>,
    /// The writes after the load, in order, any of which the constraint may refuse, [`BREAKING`] first.
    pub writes: Vec<Text>,
    /// The constraint's shape, an index below [`CONSTRAINTS`].
    pub constraint: usize,
}

/// A statement and what it holds.
#[derive(Clone, Debug)]
pub struct Text {
    pub text: String,
    /// Whether a call stands under a generator over the same call.
    pub nested: bool,
    /// Whether it may fault.
    pub faults: bool,
}

/// The shapes of the constraint of a case.
pub const CONSTRAINTS: usize = 5;

/// The inserts that follow the load, of which each constraint refuses one or more.
const BREAKING: [&str; 3] = [
    "insert us { id: 7, v: 2, w: 4 }",
    "insert us { id: 8, v: 3, w: 4 }",
    "insert us { id: 9, v: 9, w: 4 }",
];

/// The functions of a case: those returning a set of rows of `us` and those returning integers,
/// each without a parameter and with one.
const ROWS: [&str; 4] = ["r0", "r1", "r2", "r3"];
const INTS: [&str; 6] = ["i0", "i1", "i2", "i3", "i4", "i5"];

const TYPES: &str = "type U = { id: I64, v: I64, w: I64 }
relation us : U key id
  index (v)
  index (w)
type S { id: I64, k: I64 } = Aa { n: I64 } | Bb { m: I64 }
relation ss : S key id
type O { id: Key os, v: I64 } = Cc { n: I64 } | Dd | Ee
relation os : O key id generate sequence
type P = { a: I64, b: I64 }
relation ps : P key (a, b)
fn all () -> Set U = from i in us select i
fn at (n: I64) -> Set U = from i in us where i.v == n select i
fn twice (f: I64 -> Set I64, n: I64) -> Set I64 = from x in f(n), y in f(n) where x < y select x * 10 + y
fn chosen (s: S) -> (I64 -> I64) -> I64 = match s | Aa x -> (fn k -> k(x.n)) | Bb y -> (fn k -> k(0 - y.m))
fn held (s: S) -> Option I64 = match s | Aa x -> Some { value: x.n } | Bb _ -> None
fn within (g: (I64 -> I64) -> I64) -> I64 = g(fn a -> g(fn b -> a * 10 + b))
";

/// The type of a variable in scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum T {
    Int,
    /// A row of `us`.
    U,
    /// A row of `ss`.
    S,
}

struct Gen<'r> {
    rng: &'r mut Rng,
    scope: Vec<(String, T)>,
    next: usize,
    /// The functions of [`ROWS`] and of [`INTS`] in scope: those declared before the text.
    rows: usize,
    ints: usize,
    /// The calls the generators around this point range over, with the type of their elements.
    over: Vec<(String, T)>,
    nested: bool,
}

/// Returns the case of `seed`, holding `queries` queries and `writes` writes.
pub fn case(seed: u64, queries: usize, writes: usize) -> Case {
    let mut rng = Rng::new(seed);
    let mut g = Gen {
        rng: &mut rng,
        scope: Vec::new(),
        next: 0,
        rows: 0,
        ints: 0,
        over: Vec::new(),
        nested: false,
    };
    let mut decls = TYPES.to_owned();
    for (k, f) in ROWS.iter().enumerate() {
        let params = if k % 2 == 0 { "" } else { "n: I64" };
        let body = g.body(k % 2 == 1, |g| g.rows_of(1));
        decls.push_str(&format!("fn {f} ({params}) -> Set U = {body}\n"));
        g.rows = k + 1;
    }
    for (k, f) in INTS.iter().enumerate() {
        let params = if k % 2 == 0 { "" } else { "n: I64" };
        let body = g.body(k % 2 == 1, |g| g.source(k));
        decls.push_str(&format!("fn {f} ({params}) -> Set I64 = {body}\n"));
    }
    g.ints = INTS.len();
    let constraint = (seed % CONSTRAINTS as u64) as usize;
    decls.push_str(&format!(
        "constraint apart = {}\n",
        constraint_text(constraint)
    ));
    let load = vec![
        "insert us from [U { id: 1, v: 1, w: 4 }, U { id: 2, v: 2, w: 5 }, U { id: 3, v: 3, w: 3 }]"
            .into(),
        "insert ss from [Aa { id: 1, k: 1, n: 2 }, Bb { id: 2, k: 1, m: 3 }, Aa { id: 3, k: 2, n: 4 }]"
            .into(),
        "insert os from [Cc { id: os.key(1), v: 5, n: 1 }, Dd { id: os.key(2), v: 6 }, Ee { id: os.key(3), v: 7 }]"
            .into(),
    ];
    let queries = (0..queries).map(|_| g.text(Gen::query)).collect();
    let broken = BREAKING.map(|text| Text {
        text: text.into(),
        nested: false,
        faults: true,
    });
    let drawn = (0..writes).map(|_| g.text(Gen::write));
    let mut writes: Vec<Text> = broken.into_iter().chain(drawn).collect();
    writes.extend([
        g.text(Gen::extreme),
        Text {
            faults: false,
            ..g.text(Gen::retag)
        },
    ]);
    Case {
        decls,
        load,
        queries,
        writes,
        constraint,
    }
}

/// Returns a query of `us` that returns nothing while no two rows hold one `v`, or, in the last
/// shape, while no row with 9 in `v` lacks one with it in `w`.
fn constraint_text(shape: usize) -> &'static str {
    match shape {
        0 => "from a in all(), b in all() where a.v == b.v and a.id != b.id select a.id",
        1 => "from a in us where exists x in at(a.v), y in at(a.v) where x.id != y.id select a.id",
        2 => "from a in us where count(1 for x in at(a.v), y in at(a.v)) > 1 select a.id",
        3 => "from a in all() where exists b in all() where b.v == a.v and b.id != a.id select a",
        _ => {
            "from a in all() where a.v == 9 and not exists b in all() where b.w == a.v select a.id"
        }
    }
}

impl Gen<'_> {
    fn text(&mut self, draw: impl FnOnce(&mut Self) -> String) -> Text {
        self.nested = false;
        let text = draw(self);
        Text {
            text,
            nested: self.nested,
            faults: true,
        }
    }

    fn fresh(&mut self) -> String {
        self.next += 1;
        format!("x{}", self.next)
    }

    fn body(&mut self, param: bool, draw: impl FnOnce(&mut Self) -> String) -> String {
        if param {
            self.scope.push(("n".into(), T::Int));
        }
        let body = draw(self);
        self.scope.clear();
        body
    }

    /// Returns an integer that reads a variable in scope when there is one, or a small literal.
    fn leaf(&mut self) -> String {
        match self.rng.pick_some(&self.scope).cloned() {
            Some((v, t)) if self.rng.below(5) != 0 => match t {
                T::Int => v,
                T::U => format!("{v}.{}", self.rng.pick(&["id", "v", "w"])),
                T::S => match self.rng.below(3) {
                    0 => format!("{v}.k"),
                    1 => format!("(match {v} | Aa a -> a.n | Bb b -> b.m + 5)"),
                    _ => format!("within(chosen({v}))"),
                },
            },
            _ => (1 + self.rng.below(5)).to_string(),
        }
    }

    fn int(&mut self, d: u32) -> String {
        match self.rng.below(6) {
            0 if d > 0 => {
                let what = self.leaf();
                self.under(1, |g, gens| {
                    let e = if g.rng.below(2) == 0 { g.leaf() } else { what };
                    let rows = g.scope.last().is_some_and(|(_, t)| *t != T::Int);
                    let agg = if rows && g.rng.below(2) == 0 {
                        "sum"
                    } else {
                        "count"
                    };
                    let filter = g.filter(d - 1);
                    format!("{agg}({e} for {gens}{filter})")
                })
            }
            1 | 2 => format!("({} * 7 + {})", self.leaf(), self.leaf()),
            _ => self.leaf(),
        }
    }

    fn boolean(&mut self, d: u32) -> String {
        if d > 0 && self.rng.below(2) == 0 {
            let not = *self.rng.pick(&["", "", "not "]);
            return self.under(u64::from(d), |g, gens| {
                let cond = g.boolean(d - 1);
                format!("({not}exists {gens} where {cond})")
            });
        }
        let op = *self.rng.pick(&["==", "!=", "<", "<=", ">"]);
        format!("{} {op} {}", self.int(d), self.int(0))
    }

    fn filter(&mut self, d: u32) -> String {
        match self.rng.below(3) {
            0 => String::new(),
            _ => format!(" where {}", self.boolean(d)),
        }
    }

    /// Returns a call that a generator ranges over, with the type of its elements: often one a
    /// generator around it ranges over already.
    fn called(&mut self) -> (String, T) {
        if self.rng.below(3) != 0
            && let Some(again) = self.rng.pick_some(&self.over).cloned()
        {
            self.nested = true;
            return again;
        }
        let ints = self.ints > 0 && self.rng.below(5) < 3;
        let (names, t) = if ints {
            (&INTS[..self.ints], T::Int)
        } else {
            (&ROWS[..self.rows], T::U)
        };
        if names.is_empty() {
            return ("us".into(), T::U);
        }
        let k = self.rng.below(names.len() as u64) as usize;
        let name = names[k];
        if k.is_multiple_of(2) {
            return (format!("{name}()"), t);
        }
        // An argument that is a variable is one term at both calls.
        let ints: Vec<&String> = self
            .scope
            .iter()
            .filter(|(_, t)| *t == T::Int)
            .map(|(v, _)| v)
            .collect();
        let arg = match self.rng.pick_some(&ints) {
            Some(v) => (*v).clone(),
            None => self.leaf(),
        };
        match t {
            T::Int if k == 1 && self.rng.below(2) == 0 => {
                (format!("twice(fn z -> {name}(z), {arg})"), t)
            }
            _ => (format!("{name}({arg})"), t),
        }
    }

    /// Returns what `draw` makes of one to `most` generators, their variables in scope.
    fn under(&mut self, most: u64, draw: impl FnOnce(&mut Self, &str) -> String) -> String {
        let (scope, over) = (self.scope.len(), self.over.len());
        let mut gens = Vec::new();
        for _ in 0..=self.rng.below(most) {
            let (source, t) = match self.rng.below(8) {
                0 => ("us".into(), T::U),
                1 => ("ss".into(), T::S),
                _ => {
                    let call = self.called();
                    self.over.push(call.clone());
                    call
                }
            };
            let v = self.fresh();
            gens.push(format!("{v} in {source}"));
            self.scope.push((v, t));
        }
        let out = draw(self, &gens.join(", "));
        self.scope.truncate(scope);
        self.over.truncate(over);
        out
    }

    /// Returns a set of rows of `us`.
    fn rows_of(&mut self, d: u32) -> String {
        if self.rows > 0 && self.rng.below(4) == 0 {
            let (call, v) = (self.row_call(), self.fresh());
            self.scope.push((v.clone(), T::U));
            let filter = self.filter(0);
            self.scope.pop();
            return format!("({call} union (from {v} in us{filter} select {v}))");
        }
        let (from, d) = if self.rows > 0 && self.rng.below(2) == 0 {
            (self.row_call(), 0)
        } else {
            ("us".into(), d)
        };
        let v = self.fresh();
        self.scope.push((v.clone(), T::U));
        let filter = self.filter(d);
        self.scope.pop();
        format!("(from {v} in {from}{filter} select {v})")
    }

    fn row_call(&mut self) -> String {
        let k = self.rng.below(self.rows as u64) as usize;
        if k.is_multiple_of(2) {
            format!("{}()", ROWS[k])
        } else {
            format!("{}({})", ROWS[k], self.leaf())
        }
    }

    /// Returns a set of integers of the form `form`, which the normaliser keeps whole or takes
    /// apart where a generator ranges over it.
    fn source(&mut self, form: usize) -> String {
        match form {
            0 => self.comprehension(1),
            1 => {
                let (some, none) = (self.comprehension(0), self.comprehension(0));
                format!("(match max(i.v for i in us) | Some m -> {some} | None -> {none})")
            }
            2 => {
                let base = self.comprehension(0);
                format!(
                    "(fix r = {base} union (from x in r where x > 0 and x < 4 select x + 1) in r)"
                )
            }
            3 => {
                let (cond, a, b) = (
                    self.boolean(0),
                    self.comprehension(0),
                    self.comprehension(0),
                );
                format!("(if {cond} then {a} else {b})")
            }
            4 => {
                let rows = self.row_call();
                format!(
                    "(from g in (from i in {rows} group i.w by i.v into g \
                     select {{ k: g.key, n: count(x for x in g) }}) select g.k + g.n)"
                )
            }
            _ => {
                let rows = self.row_call();
                format!(
                    "(from i in (top 2 by (i.w, i.id) (from i in {rows} select i)) select i.v * n)"
                )
            }
        }
    }

    fn comprehension(&mut self, d: u32) -> String {
        self.under(1 + u64::from(d), |g, gens| {
            let filter = g.filter(d);
            let select = g.int(d);
            format!("(from {gens}{filter} select {select})")
        })
    }

    fn query(&mut self) -> String {
        self.under(2, |g, gens| {
            let filter = g.filter(1);
            let (a, b) = (g.int(1), g.int(1));
            let c = g.comprehension(0);
            format!("from {gens}{filter} select {{ a: {a}, b: {b}, c: {c} }}")
        })
    }

    fn write(&mut self) -> String {
        match self.rng.below(5) {
            0 => {
                let rows = self.under(2, |g, gens| {
                    let filter = g.filter(1);
                    let (a, b) = (g.int(1), g.int(0));
                    format!("from {gens}{filter} select {{ a: {a}, b: {b} }}")
                });
                format!("transact\n  delete p in ps\n  insert ps from ({rows})")
            }
            1 => self.over_row(|g, x| {
                let cond = g.boolean(2);
                format!("delete {x} in us where {cond}")
            }),
            2 | 3 => self.over_row(|g, x| {
                let (cond, v) = (g.boolean(2), g.int(1));
                format!("update {x} in us where {cond} set U {{ {x} with v: {v} }}")
            }),
            _ => {
                let (id, v, w) = (
                    4 + self.rng.below(3),
                    1 + self.rng.below(9),
                    self.rng.below(12),
                );
                format!("insert us {{ id: {id}, v: {v}, w: {w} }}")
            }
        }
    }

    /// Returns an insert of the least or greatest value of a function by constructor over groups of
    /// the rows of `ss`, or of one of its constructors.
    fn extreme(&mut self) -> String {
        let ctor = self.rng.pick(&["", ".Aa", ".Bb"]);
        let agg = self.rng.pick(&["min", "max"]);
        format!(
            "transact\n  delete p in ps\n  insert ps from (from s in ss{ctor} group s by s.k into g \
             select {{ a: g.key, b: match {agg}(held(x) for x in g) | None -> 0 | Some s -> s.value }})"
        )
    }

    /// Returns an update that gives each row of `os` a drawn constructor and field, or a delete of
    /// them, and writes what a path through the own key of a row it returns reads.
    fn retag(&mut self) -> String {
        let to = [0; 3].map(|_| self.rng.below(3) as usize);
        let ctors = ["Cc", "Dd", "Ee"];
        let arm = |k: usize| match to[k] {
            0 => format!("{} _ -> Cc {{ v: o.v + 10, n: o.v }}", ctors[k]),
            c => format!("{} _ -> {} {{ v: o.v + 10 }}", ctors[k], ctors[c]),
        };
        let gone = self.rng.below(4) == 0;
        let write = if gone {
            "delete o in os".to_owned()
        } else {
            format!(
                "update o in os set match o | {} | {} | {}",
                arm(0),
                arm(1),
                arm(2)
            )
        };
        let bound: Vec<String> = (0..3)
            .filter(|c| gone || to.contains(c))
            .map(|c| format!("{} {{ id: i }}", ctors[c]))
            .collect();
        let read = match self.rng.below(4) {
            0 => "x.id.v".to_owned(),
            1 => "(match x.id | Cc c -> c.n | Dd d -> 20 + d.v | Ee e -> 30 + e.v)".to_owned(),
            2 => format!("(match x | {} -> i.v)", bound.join(" | ")),
            _ => format!("(match x | {} -> i.v)", bound.join(" -> i.v + 1 | ")),
        };
        format!(
            "transact\n  delete p in ps\n  let w = {write}\n  \
             insert ps from (from x in w select {{ a: x.v, b: {read} }})"
        )
    }

    fn over_row(&mut self, draw: impl FnOnce(&mut Self, &str) -> String) -> String {
        let x = self.fresh();
        self.scope.push((x.clone(), T::U));
        let out = draw(self, &x);
        self.scope.pop();
        out
    }
}

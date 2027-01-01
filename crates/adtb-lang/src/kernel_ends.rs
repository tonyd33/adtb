use std::collections::{BTreeMap, BTreeSet};

use super::{Agg, Kind, Prim, Search, Terms, Tm, Var};
use crate::kernel::CaseArm;
use crate::types::{FnId, RelId};

/// A write a term makes itself, by what it charges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// The rows of `rows` inserted, an insert's or an upsert's proposed rows.
    Insert {
        rel: RelId,
        rows: Tm,
    },
    Delete {
        rel: RelId,
        rows: Tm,
    },
    /// Each row of `rows` replaced by the value of the function `by` on it.
    Replace {
        rel: RelId,
        rows: Tm,
        by: Tm,
    },
    /// A row inserted into `into` for each record its insert rejects.
    Rejects {
        into: RelId,
    },
}

impl Write {
    /// Returns the relation this write writes.
    pub fn rel(self) -> RelId {
        match self {
            Write::Insert { rel, .. } | Write::Delete { rel, .. } | Write::Replace { rel, .. } => {
                rel
            }
            Write::Rejects { into } => into,
        }
    }
}

/// What a term reaches, or is of another set, beside the values of its operands.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Role {
    /// The rows of a relation.
    Relation(RelId),
    /// The rows of a relation a statement changes.
    Transition(RelId),
    Caller,
    Deref,
    /// A value drawn from a generator.
    Fresh,
    File,
    Function(FnId),
    /// The user aggregate at this position of the schema.
    Aggregate(u32),
    Write(Write),
    Fail,
    /// A part of this set or its value: the source of a restriction, a `top` or a presentation,
    /// the body of an `at` or a fixpoint.
    Part(Tm),
    /// A form normalising removes, as a message names it.
    Reduced(&'static str),
    /// Nothing but what its operands do.
    Plain,
}

impl Kind {
    /// Returns what this term itself reaches or is.
    pub(crate) fn role(&self) -> Role {
        match self {
            Kind::Rel(r, _) => Role::Relation(*r),
            Kind::Transition(_, r, _) => Role::Transition(*r),
            Kind::Caller => Role::Caller,
            Kind::Deref { .. } => Role::Deref,
            Kind::Fresh(..) => Role::Fresh,
            Kind::Prim(Prim::ReadFile { .. }, _) => Role::File,
            Kind::Call { func, .. } => Role::Function(*func),
            Kind::Agg {
                op: Agg::User(i), ..
            } => Role::Aggregate(*i),
            Kind::Insert(rel, rows) | Kind::Upsert { rel, rows, .. } => {
                Role::Write(Write::Insert {
                    rel: *rel,
                    rows: *rows,
                })
            }
            Kind::Delete(rel, rows) => Role::Write(Write::Delete {
                rel: *rel,
                rows: *rows,
            }),
            Kind::Replace(rel, rows, by) => Role::Write(Write::Replace {
                rel: *rel,
                rows: *rows,
                by: *by,
            }),
            Kind::Rejects { into, .. } => Role::Write(Write::Rejects { into: *into }),
            Kind::Fail(_) => Role::Fail,
            Kind::Restrict(x, _)
            | Kind::Top { source: x, .. }
            | Kind::Present { source: x, .. }
            | Kind::At { body: x, .. }
            | Kind::Fix(_, x) => Role::Part(*x),
            Kind::Lam(..) => Role::Reduced("a `Lam`"),
            Kind::App(..) => Role::Reduced("an `App`"),
            Kind::Only(_) => Role::Reduced("an `Only`"),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Placeholder { .. }
            | Kind::AtApart { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Par(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => Role::Plain,
        }
    }

    /// Returns the write this term makes itself; `None` for a term that makes none or only joins
    /// the writes of its subterms.
    pub fn write(&self) -> Option<Write> {
        let Role::Write(write) = self.role() else {
            return None;
        };
        Some(write)
    }
}

type EndTest<'a> = dyn Fn(&Terms, Tm, &mut BTreeSet<Var>) -> End + 'a;

/// What an end test finds at a place a term can finish.
enum End {
    Holds(bool),
    /// Holds when the test holds at every place one of these terms can finish.
    Any(Vec<Tm>),
}

/// What [`Terms::every_end`] does once the term it visits is answered.
enum Then<'e> {
    /// Add these to the rows when the term held.
    Bind(Vec<Var>),
    /// Answer each of these by the test, last first, until one answers the flag.
    Each(Vec<Tm>, &'e EndTest<'e>, bool),
}

/// The constructors of a relation's type a restriction keeps; `None` keeps every one.
pub type Kept = Option<BTreeSet<u32>>;

impl Terms {
    /// Returns the write `t` makes itself; `None` for a term that makes none or only joins the
    /// writes of its subterms.
    pub fn write(&self, t: Tm) -> Option<Write> {
        self.kind(t).write()
    }

    /// Returns the variable and body of the function term `t`; `None` for any other term.
    pub fn lambda(&self, t: Tm) -> Option<(Var, Tm)> {
        match self.kind(t) {
            Kind::Lam(x, body) => Some((*x, *body)),
            _ => None,
        }
    }

    /// Returns, for each variable that a `let`, a `for`, a `fix` or an upsert's `new` under
    /// `root` binds, the terms it is bound to a value or to an element of.
    pub fn values_bound(&self, root: Tm) -> BTreeMap<Var, Vec<Tm>> {
        let mut out: BTreeMap<Var, Vec<Tm>> = BTreeMap::new();
        self.search(root, |t| {
            let kind = self.kind(t);
            let binds = match kind {
                Kind::Let(x, v, _) | Kind::For(x, v, _) => vec![(*x, *v)],
                Kind::Upsert { new, rows, .. } => vec![(*new, *rows)],
                Kind::Fix(binds, _) => binds.clone(),
                _ => Vec::new(),
            };
            for (x, v) in binds {
                out.entry(x).or_default().push(v);
            }
            Search::Into(kind.children())
        });
        out
    }

    /// Returns each term the rows of `t` can end in, past sets, branches, sequencing, the
    /// bindings of `bound` and restrictions, with the constructors the restrictions over it
    /// keep. A failure, an unreachable position and an empty set end in none.
    pub fn row_ends(&self, t: Tm, bound: &BTreeMap<Var, Vec<Tm>>) -> Vec<(Tm, Kept)> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut stack: Vec<(Tm, Kept)> = vec![(t, None)];
        while let Some((t, kept)) = stack.pop() {
            if !seen.insert((t, kept.clone())) {
                continue;
            }
            match self.kind(t) {
                Kind::Singleton(x)
                | Kind::Only(x)
                | Kind::For(_, _, x)
                | Kind::Let(_, _, x)
                | Kind::LetBang(_, _, x)
                | Kind::Block(_, x)
                | Kind::Fix(_, x)
                | Kind::Top { source: x, .. }
                | Kind::Present { source: x, .. }
                | Kind::At { body: x, .. }
                | Kind::Transact(x, _) => stack.push((*x, kept)),
                Kind::Union(a, b) | Kind::If(_, a, b) => {
                    stack.extend([(*a, kept.clone()), (*b, kept)]);
                }
                Kind::Case { arms, .. } => {
                    stack.extend(arms.iter().map(|a| (a.body, kept.clone())));
                }
                Kind::Restrict(x, cs) => {
                    let cs = cs.iter().copied();
                    let cs = cs.filter(|c| kept.as_ref().is_none_or(|k| k.contains(c)));
                    stack.push((*x, Some(cs.collect())));
                }
                Kind::Var(v) if bound.contains_key(v) => {
                    stack.extend(bound[v].iter().map(|&b| (b, kept.clone())));
                }
                Kind::EmptySet | Kind::Unreachable | Kind::Fail(_) | Kind::Reject(_) => {}
                _ => out.push((t, kept)),
            }
        }
        out
    }

    /// Returns each term the replacement `body` of an old row of constructor `from` can end in,
    /// past branches, matches of the old row, which take only the arm of `from`, and the row ends
    /// of the terms `bound` binds a variable to, each with the constructors the restrictions over
    /// it keep, leaving out ends that are the old row and failures. Add to `old`, the variables
    /// bound to the old row, each binding of a value that is one of them.
    pub fn replacement_ends(
        &self,
        body: Tm,
        from: u32,
        bound: &BTreeMap<Var, Vec<Tm>>,
        old: &mut BTreeSet<Var>,
    ) -> Vec<(Tm, Kept)> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut stack = vec![body];
        while let Some(t) = stack.pop() {
            if !seen.insert(t) {
                continue;
            }
            match self.kind(t) {
                Kind::Var(v) if old.contains(v) => {}
                Kind::Var(v) if bound.contains_key(v) => {
                    let ends = bound[v].iter().flat_map(|&b| self.row_ends(b, bound));
                    let of_old = |e: Tm| matches!(self.kind(e), Kind::Var(x) if old.contains(x));
                    let ends: Vec<_> = ends.filter(|&(e, _)| !of_old(e)).collect();
                    out.extend(ends);
                }
                Kind::If(_, a, b) => stack.extend([*a, *b]),
                Kind::Let(x, v, b) => {
                    if self.is_row_of(*v, old) {
                        old.insert(*x);
                    }
                    stack.push(*b);
                }
                Kind::Case { scrutinee, arms } => {
                    let of_old = self.is_row_of(*scrutinee, old);
                    for &CaseArm {
                        var: x, body: b, ..
                    } in arms
                        .iter()
                        .filter(|&&CaseArm { ctor: c, .. }| !of_old || c == from)
                    {
                        if of_old {
                            old.insert(x);
                        }
                        stack.push(b);
                    }
                }
                Kind::Unreachable | Kind::Fail(_) | Kind::Reject(_) => {}
                _ => out.push((t, None)),
            }
        }
        out
    }

    /// Returns whether `rows` names only `row`.
    fn targets(&self, rows: Tm, row: Var) -> bool {
        matches!(self.kind(rows), Kind::Singleton(x) if matches!(self.kind(*x), Kind::Var(v) if *v == row))
    }

    /// Returns whether every completion of the write `t` replaces `row`, a value matched from
    /// `row` standing for it.
    #[must_use]
    pub fn replaces(&self, t: Tm, row: Var) -> bool {
        self.replaces_any(t, &mut BTreeSet::from([row]))
    }

    fn replaces_any(&self, t: Tm, rows: &mut BTreeSet<Var>) -> bool {
        self.every_end(t, rows, &|terms, end, rows| match terms.kind(end) {
            Kind::Replace(_, target, _) => {
                End::Holds(rows.iter().any(|&r| terms.targets(*target, r)))
            }
            Kind::Fail(_) => End::Holds(true),
            Kind::Par(ws) => End::Any(ws.iter().rev().copied().collect()),
            _ => End::Holds(false),
        })
    }

    /// Returns whether every place `t` can finish is one of `rows`; add to `rows` each binding of
    /// a value that is one of them.
    pub fn is_row_of(&self, t: Tm, rows: &mut BTreeSet<Var>) -> bool {
        self.every_end(t, rows, &Self::row_end)
    }

    fn row_end(&self, t: Tm, rows: &mut BTreeSet<Var>) -> End {
        End::Holds(matches!(self.kind(t), Kind::Var(v) if rows.contains(v)))
    }

    /// Returns whether every place `t` can finish reads field `field` of one of `rows`; add to
    /// `rows` each binding of a value that is one of them.
    pub fn copies_field(&self, t: Tm, field: &str, rows: &mut BTreeSet<Var>) -> bool {
        self.every_end(t, rows, &|terms, end, rows| {
            End::Holds(
                matches!(terms.kind(end), Kind::Field(row, f) if f == field && terms.is_row_of(*row, rows)),
            )
        })
    }

    /// Returns whether `end` holds at every place `t` can finish, past its lets and branches,
    /// with the terms of each `End::Any` it finds answered the same way. Add to `rows` each
    /// binding of a value that is one of `rows`. Walks on a stack of its own.
    fn every_end(&self, t: Tm, rows: &mut BTreeSet<Var>, end: &EndTest<'_>) -> bool {
        let mut then: Vec<Then<'_>> = Vec::new();
        let mut next: (Tm, &EndTest<'_>) = (t, end);
        loop {
            let (t, test) = next;
            let mut held = match self.kind(t) {
                Kind::Unreachable => true,
                Kind::Let(x, v, w) => {
                    then.extend([Then::Each(vec![*w], test, false), Then::Bind(vec![*x])]);
                    next = (*v, &Self::row_end);
                    continue;
                }
                Kind::If(_, a, b) => {
                    then.push(Then::Each(vec![*b, *a], test, false));
                    true
                }
                Kind::Case { scrutinee, arms } => {
                    let bodies = arms.iter().rev().map(|a| a.body).collect();
                    let xs = arms.iter().map(|a| a.var).collect();
                    then.extend([Then::Each(bodies, test, false), Then::Bind(xs)]);
                    next = (*scrutinee, &Self::row_end);
                    continue;
                }
                _ => match test(self, t, rows) {
                    End::Holds(held) => held,
                    End::Any(ws) => {
                        then.push(Then::Each(ws, test, true));
                        false
                    }
                },
            };
            loop {
                match then.pop() {
                    None => return held,
                    Some(Then::Bind(xs)) => {
                        if held {
                            rows.extend(xs);
                        }
                        held = true;
                    }
                    Some(Then::Each(mut ts, test, until)) => {
                        if held != until
                            && let Some(t) = ts.pop()
                        {
                            then.push(Then::Each(ts, test, until));
                            next = (t, test);
                            break;
                        }
                    }
                }
            }
        }
    }
}

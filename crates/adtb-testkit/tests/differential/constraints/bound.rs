//! Whether a constraint is within the bound of constraints.md 5, by the indexes its relations
//! declare and the rows a statement may change, sharing no code with the engine.

use std::collections::BTreeSet;

use super::model::{Agg, Cond, Constraint, Nested, Num, Op, Rel, When};

/// A field of a row: a field of its relation, or `None` for its key.
type Column = Option<usize>;

/// Column `.1` of variable `.0` equals a value read from the row of variable `.2`, or a constant.
#[derive(Clone, Copy)]
struct Fixed(usize, Column, Option<usize>);

/// What encloses a read inside a condition: the variables whose rows the statement left alone
/// where the row read is the first it changed, and what the conditions fix.
#[derive(Clone, Default)]
struct Around {
    path: Vec<usize>,
    fixed: Vec<Fixed>,
}

struct Judge<'a> {
    rels: &'a [Rel],
    /// The relation of each variable met.
    vars: Vec<usize>,
    /// The variables of the top level.
    top: Vec<usize>,
    /// Whether the constraint is judged only over the rows a statement changes.
    transition: bool,
}

/// Returns whether each read of `c` has an order of its generators in which index probes reach
/// every row the read of a changed one needs. Equalities inside a `match` or an `or` count for
/// nothing, so a constraint this leaves out may be within the bound.
pub(super) fn within(rels: &[Rel], c: &Constraint) -> bool {
    c.sides.iter().all(|(of, _)| {
        let mut judge = Judge {
            rels,
            vars: Vec::new(),
            top: Vec::new(),
            transition: false,
        };
        judge.side(of)
    })
}

/// Returns whether `c` may fault, as a read through a reference and a sum may: a condition after
/// it connects nothing.
fn faults(c: &Cond) -> bool {
    let through = |n: &Num| matches!(n, Num::Through(..));
    let inside = |of: &Nested| of.conds.iter().any(faults);
    match c {
        Cond::Is(_) | Cond::Names(..) | Cond::SameKey(..) => false,
        Cond::Cmp(a, _, b) => through(a) || through(b),
        Cond::Followed(..) => true,
        Cond::Or(a, b) => faults(a) || faults(b),
        Cond::Match(_, arms) => arms.iter().any(|(_, arm)| faults(arm)),
        Cond::Exists(of, _) => inside(of),
        Cond::Aggregate(agg, of, num, ..) => *agg == Agg::Sum || inside(of) || through(num),
    }
}

impl Judge<'_> {
    fn side(&mut self, of: &Nested) -> bool {
        let mut env = Vec::new();
        let fixed = self.bind(of, &mut env);
        self.top = env.clone();
        let changed = |w: When| matches!(w, When::Inserted | When::Deleted);
        let given: Vec<usize> = (env.iter().zip(&of.gens))
            .filter(|(_, s)| changed(s.when))
            .map(|(v, _)| *v)
            .collect();
        self.transition = !given.is_empty();
        let starts = match self.transition {
            true => vec![given],
            false => env.iter().map(|v| vec![*v]).collect(),
        };
        let reached = |from: &Vec<usize>| self.reaches(from, &env, &fixed, &env);
        starts.iter().all(reached) && {
            let around = Around {
                path: Vec::new(),
                fixed,
            };
            of.conds.iter().all(|c| self.reads(c, &mut env, &around))
        }
    }

    /// Bind the generators of `of` in `env`. Returns what its conditions fix.
    fn bind(&mut self, of: &Nested, env: &mut Vec<usize>) -> Vec<Fixed> {
        let mut fixed = Vec::new();
        for s in &of.gens {
            let v = self.vars.len();
            self.vars.push(s.rel);
            if let Some((x, f)) = s.back {
                fixed.extend([
                    Fixed(v, Some(f), Some(env[x])),
                    Fixed(env[x], None, Some(v)),
                ]);
            }
            env.push(v);
        }
        for c in of.conds.iter().take_while(|c| !faults(c)) {
            match c {
                Cond::Names(x, f, y, _) => fixed.extend([
                    Fixed(env[*x], Some(*f), Some(env[*y])),
                    Fixed(env[*y], None, Some(env[*x])),
                ]),
                Cond::SameKey(x, y, true) => fixed.extend([
                    Fixed(env[*x], None, Some(env[*y])),
                    Fixed(env[*y], None, Some(env[*x])),
                ]),
                Cond::Cmp(a, Op::Eq, b) => {
                    for (this, other) in [(a, b), (b, a)] {
                        let (v, column) = match *this {
                            Num::Id(x) => (env[x], None),
                            Num::Field(x, f) => (env[x], Some(f)),
                            Num::Lit(_) | Num::Through(..) => continue,
                        };
                        let from = match *other {
                            Num::Lit(_) => None,
                            Num::Id(x) | Num::Field(x, _) | Num::Through(x, ..) => Some(env[x]),
                        };
                        fixed.push(Fixed(v, column, from));
                    }
                }
                _ => {}
            }
        }
        fixed
    }

    /// Returns whether index probes reach each of `to` from the rows of `from`, one after another
    /// through those of `among`.
    fn reaches(&self, from: &[usize], among: &[usize], fixed: &[Fixed], to: &[usize]) -> bool {
        let mut bound: BTreeSet<usize> = from.iter().copied().collect();
        loop {
            let next = among.iter().find(|v| {
                let given = |f: &&Fixed| f.0 == **v && f.2.is_none_or(|by| bound.contains(&by));
                let columns: Vec<Column> = fixed.iter().filter(given).map(|f| f.1).collect();
                !bound.contains(v) && self.probed(self.vars[**v], &columns)
            });
            let Some(v) = next else {
                return to.iter().all(|v| bound.contains(v));
            };
            bound.insert(*v);
        }
    }

    /// Returns whether an index of relation `rel` leads with one of `columns`.
    fn probed(&self, rel: usize, columns: &[Column]) -> bool {
        let rel = &self.rels[rel];
        columns.iter().any(|c| match c {
            None => true,
            Some(0) => rel.pair,
            Some(1) => rel.by_n,
            Some(f) => rel.fields[*f].refs.is_some(),
        })
    }

    /// Returns whether a change of what `c` reads reaches the top level, and each read of it is
    /// reached from the rows of `env`.
    fn reads(&mut self, c: &Cond, env: &mut Vec<usize>, around: &Around) -> bool {
        match c {
            Cond::Is(_) | Cond::Names(..) | Cond::SameKey(..) => true,
            Cond::Cmp(a, _, b) => [a, b].into_iter().all(|n| self.follows(*n, env, around)),
            Cond::Followed(x, f, g, ..) => self.follows(Num::Through(*x, *f, *g), env, around),
            Cond::Or(a, b) => self.reads(a, env, around) && self.reads(b, env, around),
            Cond::Match(x, arms) => {
                env.push(env[*x]);
                let all = arms.iter().all(|(_, arm)| self.reads(arm, env, around));
                env.pop();
                all
            }
            Cond::Exists(of, _) => self.nested(of, None, env, around),
            Cond::Aggregate(agg, of, num, ..) => {
                (matches!(agg, Agg::Count | Agg::Sum) || self.ordered(of, env))
                    && self.nested(of, Some(*num), env, around)
            }
        }
    }

    /// Returns whether an index gives the rows of `of` in order of `n`: one relation's of one `g`.
    fn ordered(&mut self, of: &Nested, env: &[usize]) -> bool {
        let mut fixed = self.bind(of, &mut env.to_vec());
        fixed.retain(|f| f.0 == self.vars.len() - 1);
        let by_g = !fixed.is_empty() && fixed.iter().all(|f| f.1 == Some(0));
        of.gens.len() == 1 && by_g && self.rels[of.gens[0].rel].pair
    }

    /// Returns whether a change of the row `n` reads through a reference reaches the top level.
    fn follows(&mut self, n: Num, env: &[usize], around: &Around) -> bool {
        let Num::Through(x, ..) = n else { return true };
        // The implied index of the reference gives the rows that name the changed one.
        self.transition
            || self.reaches(
                &[env[x]],
                &self.among(&around.path),
                &around.fixed,
                &self.top,
            )
    }

    fn among(&self, path: &[usize]) -> Vec<usize> {
        [path, &self.top].concat()
    }

    fn nested(
        &mut self,
        of: &Nested,
        num: Option<Num>,
        env: &mut Vec<usize>,
        around: &Around,
    ) -> bool {
        let outside = env.len();
        let own = self.bind(of, env);
        let gens = env[outside..].to_vec();
        let mut inside = around.clone();
        inside.fixed.extend(&own);
        let mut good = self.reaches(&env[..outside], &gens, &own, &gens);
        // A row of the state before is never the first changed, so each may stand before it.
        let (mut left, prior): (Vec<_>, Vec<_>) =
            (gens.iter().zip(&of.gens)).partition(|(_, s)| s.when == When::After);
        inside.path.extend(prior.iter().map(|(v, _)| **v));
        while good && !self.transition && !left.is_empty() {
            let among = self.among(&inside.path);
            let next = (left.iter())
                .position(|(v, _)| self.reaches(&[**v], &among, &inside.fixed, &self.top));
            match next {
                Some(at) => inside.path.push(*left.remove(at).0),
                None => good = false,
            }
        }
        good = good
            && of.conds.iter().all(|c| self.reads(c, env, &inside))
            && num.is_none_or(|n| self.follows(n, env, &inside));
        env.truncate(outside);
        good
    }
}

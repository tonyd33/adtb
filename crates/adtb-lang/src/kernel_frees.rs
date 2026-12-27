use std::collections::BTreeMap;
use std::convert::Infallible;
use std::rc::Rc;

use super::{Kind, Terms, Tm, TmMap, Var};

/// The variables free in a term, in order, each with its occurrences.
#[derive(Clone, Debug, Default)]
pub struct Vars(Rc<[(Var, usize)]>);

impl Vars {
    pub fn iter(&self) -> impl Iterator<Item = &Var> {
        self.0.iter().map(|(v, _)| v)
    }

    pub fn contains(&self, v: &Var) -> bool {
        self.occurrences(*v) > 0
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn occurrences(&self, v: Var) -> usize {
        let at = self.0.binary_search_by_key(&v, |(w, _)| *w);
        at.map_or(0, |at| self.0[at].1)
    }
}

/// A binding or a write of a block: the variable it binds, what it runs and the term after it.
struct Link {
    var: Option<Var>,
    runs: Tm,
    rest: Tm,
}

fn link(terms: &Terms, t: Tm) -> Option<Link> {
    let (var, runs, rest) = match *terms.kind(t) {
        Kind::Let(v, runs, rest) | Kind::LetBang(v, runs, rest) => (Some(v), runs, rest),
        Kind::Block(runs, rest) => (None, runs, rest),
        _ => return None,
    };
    Some(Link { var, runs, rest })
}

/// Returns each binding and write the block at `t` runs, in order, and the term after the last;
/// none when it runs fewer than two.
fn links(terms: &Terms, t: Tm) -> Option<(Vec<Link>, Tm)> {
    let first = link(terms, t)?;
    let mut next = link(terms, first.rest)?;
    let mut links = vec![first];
    loop {
        let rest = next.rest;
        links.push(next);
        match link(terms, rest) {
            Some(link) => next = link,
            None => return Some((links, rest)),
        }
    }
}

/// The free variables of terms of one arena, kept across calls.
///
/// Those of a term inside a block are kept only once asked for: a block of n bindings holds one
/// set, of at most n variables, not n of them.
#[derive(Debug, Default)]
pub struct Frees {
    of: TmMap<Vars>,
    /// The variable each link of a block binds, with its occurrences in the term after the link.
    uses: TmMap<(Var, usize)>,
    none: Vars,
    scratch: Vec<(Var, usize)>,
}

impl Frees {
    /// Returns the variables free in `t`.
    ///
    /// Preconditions:
    /// - Every term passed to this is of `terms`, and no node of `terms` is rewritten in place.
    pub fn of(&mut self, terms: &Terms, t: Tm) -> Vars {
        let free = |_| Ok::<(), Infallible>(());
        let Ok(vars) = self.charging(terms, t, free);
        vars
    }

    /// Returns the variables free in `t` as [`Frees::of`] does, calling `charge` with the variables
    /// each term it finds them for visits. Fail as `charge` does.
    pub(crate) fn charging<E>(
        &mut self,
        terms: &Terms,
        t: Tm,
        mut charge: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Vars, E> {
        if let Some(vars) = self.known(terms, t) {
            return Ok(vars.clone());
        }
        let mut stack = vec![t];
        while let Some(&s) = stack.last() {
            if self.of.contains_key(&s) {
                stack.pop();
                continue;
            }
            let block = links(terms, s);
            let before = stack.len();
            let mut open = |c| {
                if self.known(terms, c).is_none() {
                    stack.push(c);
                }
            };
            match &block {
                Some((links, last)) => links.iter().map(|l| l.runs).chain([*last]).for_each(open),
                None => terms.kind(s).each_child(&mut |c, _| open(c)),
            }
            if stack.len() == before {
                stack.pop();
                let vars = match &block {
                    Some((links, last)) => self.of_block(terms, links, *last, &mut charge)?,
                    None => {
                        if let Some(Link { runs, rest, .. }) = link(terms, s) {
                            for t in [rest, runs] {
                                charge(1 + self.known(terms, t).map_or(0, Vars::len))?;
                            }
                        }
                        self.of_node(terms, s)
                    }
                };
                charge(vars.len())?;
                self.of.insert(s, vars);
            }
        }
        Ok(self.of[&t].clone())
    }

    /// Returns the occurrences of `var` in `t`, the term after the binding of `var`.
    pub(crate) fn uses<E>(
        &mut self,
        terms: &Terms,
        t: Tm,
        var: Var,
        charge: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<usize, E> {
        match self.uses.get(&t) {
            Some((v, uses)) if *v == var => Ok(*uses),
            _ => Ok(self.charging(terms, t, charge)?.occurrences(var)),
        }
    }

    /// Returns the variables free in `t` when they are kept or it is a term that reads none.
    fn known(&self, terms: &Terms, t: Tm) -> Option<&Vars> {
        match terms.kind(t) {
            Kind::Const(_) | Kind::Rel(..) | Kind::EmptySet | Kind::Fresh(..) => Some(&self.none),
            _ => self.of.get(&t),
        }
    }

    fn of_node(&mut self, terms: &Terms, t: Tm) -> Vars {
        let mut scratch = std::mem::take(&mut self.scratch);
        // A term with one child that reads a variable shares its set.
        let mut only: Option<&Vars> = None;
        if let Kind::Var(v) = terms.kind(t) {
            scratch.push((*v, 1));
        }
        terms.kind(t).each_child(&mut |c, bound| {
            let of = self.known(terms, c).expect("a child's are found first");
            if of.0.is_empty() {
                return;
            }
            let binds = !bound.is_empty() && bound.iter().any(|v| of.contains(v));
            if !binds && only.is_none() && scratch.is_empty() {
                only = Some(of);
                return;
            }
            scratch.extend(only.take().into_iter().flat_map(|o| o.0.iter()));
            scratch.extend(of.0.iter().filter(|(v, _)| !binds || !bound.contains(v)));
        });
        let vars = match only {
            Some(only) => only.clone(),
            None if scratch.is_empty() => self.none.clone(),
            None => {
                scratch.sort_unstable_by_key(|(v, _)| *v);
                scratch.dedup_by(|(v, k), (w, held)| {
                    let same = v == w;
                    if same {
                        *held = held.saturating_add(*k);
                    }
                    same
                });
                Vars(Rc::from(&scratch[..]))
            }
        };
        scratch.clear();
        self.scratch = scratch;
        vars
    }

    /// Returns the variables free in the block of `links` before `last`, and keeps the occurrences
    /// of each variable it binds. One count serves every binding, so a block costs what its terms
    /// hold.
    fn of_block<E>(
        &mut self,
        terms: &Terms,
        links: &[Link],
        last: Tm,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Vars, E> {
        let mut at: BTreeMap<Var, usize> = BTreeMap::new();
        let mut held = |at: &mut BTreeMap<Var, usize>, of: &Vars| {
            charge(1 + of.len())?;
            for &(v, k) in of.0.iter() {
                let uses = at.entry(v).or_default();
                *uses = uses.saturating_add(k);
            }
            Ok(())
        };
        let found = "a block's terms are found first";
        held(&mut at, self.known(terms, last).expect(found))?;
        for Link { var, runs, rest } in links.iter().rev() {
            if let Some(v) = var {
                let uses = at.remove(v).unwrap_or(0);
                self.uses.insert(*rest, (*v, uses));
            }
            held(&mut at, self.known(terms, *runs).expect(found))?;
        }
        Ok(Vars(at.into_iter().collect()))
    }
}

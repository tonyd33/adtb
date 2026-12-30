//! The reads of a constraint's query, each where it occurs.

use adtb_lang::kernel::{CaseArm, Form, Kind, Tm};
use adtb_lang::types::Ty;

use super::{At, Choices, Compiler, ForTm, Link, Occurrence, Origin, Row, Source, Within};

impl Within {
    /// Returns what encloses an expression of the query's top level reached through `choices`.
    fn in_top(choices: &Choices) -> Within {
        Within {
            choices: choices.clone(),
            ..Within::default()
        }
    }
}

impl Compiler<'_> {
    /// Collect the reads of the query's top level `t`, reached through `choices`, recording each
    /// variable it binds.
    pub(super) fn top(&mut self, t: Tm, choices: &mut Choices, out: &mut Vec<Occurrence>) {
        match self.kind(t).form() {
            Form::For(x, src, body) => {
                match self.source(src) {
                    Some(Source {
                        rel,
                        ctors,
                        origin,
                        elem,
                    }) => out.push(Occurrence {
                        rel,
                        ctors,
                        origin,
                        node: src,
                        elem,
                        at: At::Top(
                            ForTm {
                                node: t,
                                var: x,
                                body,
                            },
                            choices.clone(),
                        ),
                    }),
                    None => self.nested(src, &mut Within::in_top(choices), out),
                }
                self.binders.insert(x, self.binders.len());
                self.top(body, choices, out);
            }
            Form::If(c, a, b) => {
                self.nested(c, &mut Within::in_top(choices), out);
                self.top_choice(t, 1, a, choices, out);
                self.top_choice(t, 2, b, choices, out);
            }
            Form::Let(x, e, b) => {
                self.nested(e, &mut Within::in_top(choices), out);
                self.binders.insert(x, self.binders.len());
                self.top(b, choices, out);
            }
            Form::Union(a, b) => {
                self.top_choice(t, 0, a, choices, out);
                self.top_choice(t, 1, b, choices, out);
            }
            Form::Case(scrutinee, arms) => {
                self.nested(scrutinee, &mut Within::in_top(choices), out);
                for (i, CaseArm { body: a, .. }) in arms.iter().enumerate() {
                    self.top_choice(t, i + 1, *a, choices, out);
                }
            }
            Form::Empty | Form::One(_) | Form::LetBang(..) | Form::Block(..) | Form::Whole => {
                self.nested(t, &mut Within::in_top(choices), out);
            }
        }
    }

    /// Collect the reads of `a`, child `at` of the alternative `t` of the query's top level.
    fn top_choice(
        &mut self,
        t: Tm,
        at: usize,
        a: Tm,
        choices: &mut Choices,
        out: &mut Vec<Occurrence>,
    ) {
        choices.push((t, at));
        self.top(a, choices, out);
        choices.pop();
    }

    /// Collect the reads inside expression `t`, under what of the expression encloses it.
    fn nested(&mut self, t: Tm, within: &mut Within, out: &mut Vec<Occurrence>) {
        let kind = self.kind(t);
        match kind.form() {
            Form::For(..) => {
                let (links, tail) = self.chain(t);
                self.nested_chain(links, tail, within, out);
            }
            Form::If(c, a, b) => {
                self.nested(c, within, out);
                if self.terms.kind(b).is_empty_set() || self.is_false(b) {
                    let n = within.guards.len();
                    self.conjuncts(c, &mut within.guards);
                    self.nested(a, within, out);
                    within.guards.truncate(n);
                } else {
                    self.nested(a, within, out);
                    self.nested(b, within, out);
                }
            }
            Form::Case(scrutinee, arms) => {
                self.nested(scrutinee, within, out);
                for (i, CaseArm { body: a, .. }) in arms.iter().enumerate() {
                    within.arms.push((t, i));
                    self.nested(*a, within, out);
                    within.arms.pop();
                }
            }
            Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => {
                self.nested_whole(t, &kind, within, out);
            }
        }
    }

    /// Collect the reads of the comprehension of `links` over `tail`, each generator enclosing
    /// those after it. The check of a change to one reaches the rows outside through it and those
    /// before it alone, since the same statement may have changed those after it: put first, among
    /// those before what may fault, one whose check is bounded so. Where none is, take the first,
    /// or each side of a union `tail` apart.
    fn nested_chain(
        &mut self,
        mut links: Vec<Link>,
        tail: Tm,
        within: &Within,
        out: &mut Vec<Occurrence>,
    ) {
        let within = &mut within.clone();
        let mut turned = 0;
        while let Some(&first) = links.first() {
            let mut own = within.guards.clone();
            let (mut gens, mut end) = (0, 0);
            for link in &links {
                match *link {
                    Link::Cond(c) if self.total.total(self.terms, c) => own.push(c),
                    Link::Gen(_, s) if self.source(s).is_some() => gens += 1,
                    Link::Gen(..) | Link::Cond(_) => break,
                }
                end += 1;
            }
            let (y, src) = match first {
                Link::Gen(y, src) => (y, src),
                Link::Cond(c) => {
                    let before = std::mem::replace(&mut within.guards, own);
                    self.nested(c, within, out);
                    within.guards = before;
                    within.guards.push(c);
                    links.remove(0);
                    continue;
                }
            };
            let read = self.read_of(src, Row::Gen(y), within, own);
            let sides = if let Kind::Union(a, b) = *self.terms.kind(tail) {
                Some([a, b])
            } else {
                None
            };
            if let Some(read) = &read
                && gens + usize::from(sides.is_some()) > 1
                && let (t, _) = self.nested_delta(read)
                && !self.bounded(t)
            {
                turned += 1;
                if turned < gens {
                    links[..end].sort_by_key(|l| matches!(l, Link::Cond(_)));
                    links[..gens].rotate_left(1);
                    continue;
                }
                if let Some(sides) = sides {
                    for side in sides {
                        let (own, rest) = self.chain(side);
                        self.nested_chain([links.clone(), own].concat(), rest, within, out);
                    }
                    return;
                }
            }
            turned = 0;
            links.remove(0);
            within.path.push((y, read.is_some().then_some(src)));
            match read {
                Some(read) => out.push(read),
                None => self.nested(src, within, out),
            }
        }
        self.nested(tail, within, out);
    }

    /// Returns the read of `node`, a constructor set, that binds `row` under `guards`.
    fn read_of(&self, node: Tm, row: Row, within: &Within, guards: Vec<Tm>) -> Option<Occurrence> {
        let Source {
            rel,
            ctors,
            origin,
            elem,
        } = self.source(node)?;
        Some(Occurrence {
            rel,
            ctors,
            origin,
            node,
            elem,
            at: nested_at(row, within, guards),
        })
    }

    /// Collect the reads of `t`, of kind `kind` and of none of the forms [`Self::nested`]
    /// follows: a dereference's row, a source's rows, or else those inside its children.
    fn nested_whole(&mut self, t: Tm, kind: &Kind, within: &mut Within, out: &mut Vec<Occurrence>) {
        if let Some(key) = kind.deref_key() {
            if let Ty::Key { rel, ctors } = self.ty(key) {
                let rel = self.schema.declared(rel);
                let ctors = ctors.committed().cloned();
                out.push(Occurrence {
                    rel,
                    ctors: super::ctors_or_all(self.schema, rel, &ctors),
                    origin: Origin::State,
                    node: t,
                    elem: self.ty(t),
                    at: nested_at(Row::Deref(key), within, within.guards.clone()),
                });
            }
            self.nested(key, within, out);
        } else if let Some(read) = self.read_of(t, Row::Bare, within, within.guards.clone()) {
            out.push(read);
        } else {
            for c in self.terms.children(t) {
                self.nested(c, within, out);
            }
        }
    }
}

fn nested_at(row: Row, within: &Within, guards: Vec<Tm>) -> At {
    At::Nested {
        row,
        within: Within {
            guards,
            ..within.clone()
        },
    }
}

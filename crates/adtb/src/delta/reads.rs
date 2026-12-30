//! The reads of a constraint's query, each where it occurs.

use std::collections::HashMap;

use adtb_lang::kernel::{CaseArm, Form, Kind, Tm, Var};
use adtb_lang::types::Ty;

use super::{
    At, Binder, BinderTm, Choices, Compiler, ForTm, Occurrence, Origin, Row, Source, Within,
};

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
    pub(super) fn top(
        &mut self,
        t: Tm,
        binders: &mut HashMap<Var, Binder>,
        choices: &mut Choices,
        out: &mut Vec<Occurrence>,
    ) {
        let bind = |binders: &mut HashMap<Var, Binder>, x: Var, node: BinderTm| {
            let order = binders.len();
            binders.insert(x, Binder { node, order });
        };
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
                bind(binders, x, BinderTm::For { node: t, src, body });
                self.top(body, binders, choices, out);
            }
            Form::If(c, a, b) => {
                self.nested(c, &mut Within::in_top(choices), out);
                self.top_choice(t, 1, a, binders, choices, out);
                self.top_choice(t, 2, b, binders, choices, out);
            }
            Form::Let(x, e, b) => {
                self.nested(e, &mut Within::in_top(choices), out);
                bind(
                    binders,
                    x,
                    BinderTm::Let {
                        node: t,
                        value: e,
                        body: b,
                    },
                );
                self.top(b, binders, choices, out);
            }
            Form::Union(a, b) => {
                self.top_choice(t, 0, a, binders, choices, out);
                self.top_choice(t, 1, b, binders, choices, out);
            }
            Form::Case(scrutinee, arms) => {
                self.nested(scrutinee, &mut Within::in_top(choices), out);
                for (i, CaseArm { body: a, .. }) in arms.iter().enumerate() {
                    self.top_choice(t, i + 1, *a, binders, choices, out);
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
        binders: &mut HashMap<Var, Binder>,
        choices: &mut Choices,
        out: &mut Vec<Occurrence>,
    ) {
        choices.push((t, at));
        self.top(a, binders, choices, out);
        choices.pop();
    }

    /// Collect the reads inside expression `t`, under what of the expression encloses it.
    fn nested(&mut self, t: Tm, within: &mut Within, out: &mut Vec<Occurrence>) {
        let kind = self.kind(t);
        match kind.form() {
            Form::For(y, src, body) => {
                let closed = match self.source(src) {
                    Some(Source {
                        rel,
                        ctors,
                        origin,
                        elem,
                    }) => {
                        let mut own = within.guards.clone();
                        self.needed(body, &mut own);
                        out.push(Occurrence {
                            rel,
                            ctors,
                            origin,
                            node: src,
                            elem,
                            at: nested_at(Row::Gen(y), within, own),
                        });
                        Some(src)
                    }
                    None => {
                        self.nested(src, within, out);
                        None
                    }
                };
                within.path.push((y, closed));
                self.nested(body, within, out);
                within.path.pop();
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

    /// Add to `out` each condition every result of `t` needs: those guarding `t`, then those of the
    /// body of a generator over a constructor set. Stop at what may fault, since one written after
    /// it does not keep a changed row from causing the fault.
    fn needed(&mut self, t: Tm, out: &mut Vec<Tm>) {
        let (conds, rest) = self.peel(t);
        for c in conds {
            if !self.total.total(self.terms, c) {
                return;
            }
            out.push(c);
        }
        if let Kind::For(_, src, body) = *self.terms.kind(rest)
            && self.source(src).is_some()
        {
            self.needed(body, out);
        }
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
        } else if let Some(Source {
            rel,
            ctors,
            origin,
            elem,
        }) = self.source(t)
        {
            out.push(Occurrence {
                rel,
                ctors,
                origin,
                node: t,
                elem,
                at: nested_at(Row::Bare, within, within.guards.clone()),
            });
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

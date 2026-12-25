use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use adtb_lang::kernel::{Build, Frees, Kind, Terms, Tm, Var};
use adtb_lang::schema::Schema;

/// A binding sunk into a term: variable `var` bound to `bound` in `body`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Sinking {
    var: Var,
    bound: Tm,
    body: Tm,
}

/// Facts about terms of one arena, remembered per term.
#[derive(Debug, Default)]
pub struct Facts {
    free: Frees,
    scalar: HashMap<Tm, bool>,
    binders: HashMap<Tm, Rc<BTreeSet<Var>>>,
    sunk: HashMap<Sinking, Tm>,
}

impl Facts {
    pub fn free(&mut self, terms: &Terms, t: Tm) -> Rc<BTreeSet<Var>> {
        self.free.of(terms, t)
    }

    /// Returns every variable a binder inside `t` binds.
    pub fn binders(&mut self, terms: &Terms, t: Tm) -> Rc<BTreeSet<Var>> {
        if let Some(s) = self.binders.get(&t) {
            return s.clone();
        }
        let kind = terms.kind(t);
        let cs = terms.children(t);
        let mut out: BTreeSet<Var> = kind.bound().into_iter().flatten().collect();
        for c in cs {
            out.extend(self.binders(terms, c).iter());
        }
        let out = Rc::new(out);
        self.binders.insert(t, out.clone());
        out
    }

    pub fn mentions(&mut self, terms: &Terms, t: Tm, vs: &[Var]) -> bool {
        let f = self.free(terms, t);
        vs.iter().any(|v| f.contains(v))
    }

    /// Returns `let x = e in c`, the `let` moved onto the operands of every operator at the root
    /// of `c` and dropped where `x` is not free.
    ///
    /// Preconditions:
    /// - `e` is copyable.
    pub fn sink_let(&mut self, schema: &Schema, terms: &mut Terms, x: Var, e: Tm, c: Tm) -> Tm {
        if !self.mentions(terms, c, &[x]) {
            return c;
        }
        let sinking = Sinking {
            var: x,
            bound: e,
            body: c,
        };
        if let Some(&s) = self.sunk.get(&sinking) {
            return s;
        }
        let ty = terms.ty(c).clone();
        let s = match terms
            .kind(c)
            .as_prim()
            .map(|(p, args)| (p.clone(), args.to_vec()))
        {
            Some((p, args)) => {
                let args = args
                    .into_iter()
                    .map(|a| self.sink_let(schema, terms, x, e, a))
                    .collect();
                Build::new(schema, terms).prim(p, args, ty)
            }
            None => Build::new(schema, terms).let_(x, e, c, ty),
        };
        self.sunk.insert(sinking, s);
        s
    }

    /// Returns whether `t` is a scalar expression: it reads nothing and holds no comprehension.
    pub fn scalar(&mut self, terms: &Terms, t: Tm) -> bool {
        if let Some(&s) = self.scalar.get(&t) {
            return s;
        }
        let here = match terms.kind(t) {
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Singleton(_)
            | Kind::EmptySet
            | Kind::Union(..)
            | Kind::Restrict(..)
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Call { .. }
            | Kind::Placeholder { .. } => true,
            Kind::Lam(..)
            | Kind::App(..)
            | Kind::Deref { .. }
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => false,
        };
        let s = here && terms.children(t).into_iter().all(|c| self.scalar(terms, c));
        self.scalar.insert(t, s);
        s
    }
}

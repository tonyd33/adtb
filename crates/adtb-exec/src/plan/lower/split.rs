use adtb_lang::kernel::{Build, CaseArm, Kind, PathStep, Prim, Tm, Var};
use adtb_lang::schema::{CtorRef, join};
use adtb_lang::types::{CtorSet, Ty};

use super::{Fixed, Fixes, Moved, Planner, Rows};
use crate::plan::Broken;

/// What keys the index probes a plan reads a generator by, the weakest over its constructors.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Keyed {
    /// Some rows no probe finds.
    Nothing,
    Constant,
    /// A value of a row bound before, or no index is needed: the rows are those of a change.
    Row,
}

impl Planner<'_> {
    /// Returns `for y in src do body` with the first condition of its total prefix that reads `y`
    /// only under a constructor taken apart, when there is one:
    /// - a case over a value that does not read `y` becomes a case around the loop;
    /// - an equality of such a value with a constructor value that reads `y` becomes a case over
    ///   that value first;
    /// - a case over `y` itself with one arm that is not false narrows `src` to that arm's
    ///   constructor, and the arm's variable binds the rows.
    pub(super) fn split_join(&mut self, y: Var, src: Tm, body: Tm) -> Result<Option<Tm>, Broken> {
        let ty = self.ty(body);
        let (conds, rest) = self.pulled(body);
        let prefix = self.total_prefix(&conds);
        for (slot, moved) in prefix.iter() {
            let c = match self.ctor_equality(&moved, y) {
                Some(c) => c,
                None => moved,
            };
            let Kind::Case { scrutinee, arms } = self.moved_kind(&c) else {
                continue;
            };
            if self.kind(scrutinee).as_var() == Some(y) {
                let live: Vec<&CaseArm<Tm>> = arms
                    .iter()
                    .filter(|a| self.literal(a.body) != Some(false))
                    .collect();
                let [
                    CaseArm {
                        ctor: k,
                        var: v,
                        body: arm,
                    },
                ] = live[..]
                else {
                    continue;
                };
                let (k, v, arm) = (*k, *v, *arm);
                let cs = prefix.with(slot, arm)?;
                let inner = self.guarded(&cs, rest, &ty);
                let schema = self.schema;
                let inner = self.t.substitute(schema, inner, |terms, s, _| {
                    (terms.kind(s).as_var() == Some(y)).then(|| Build::new(schema, terms).var(v))
                });
                let narrowed = self.b().restrict(src, CtorSet::from([k]));
                return Ok(Some(self.b().for_(v, narrowed, inner, ty)));
            }
            let Some(scrutinee) = self.part(&c, scrutinee) else {
                continue;
            };
            if self.reads(&scrutinee, &[y]) || !self.reads(&c, &[y]) {
                continue;
            }
            let mut out = Vec::new();
            for CaseArm {
                ctor: k,
                var: v,
                body: arm,
            } in arms
            {
                if self.literal(arm) == Some(false) {
                    out.push(CaseArm {
                        ctor: k,
                        var: v,
                        body: self.empty(ty.clone()),
                    });
                    continue;
                }
                let cs = prefix.with(slot, arm)?;
                let inner = self.guarded(&cs, rest, &ty);
                out.push(CaseArm {
                    ctor: k,
                    var: v,
                    body: self.b().for_(y, src, inner, ty.clone()),
                });
            }
            return Ok(Some(self.b().case(scrutinee.place(), out, ty)));
        }
        Ok(None)
    }

    /// Returns `for y in src do body` of a bounded plan with the generator to read first moved to
    /// the front, among those up to what may fault: the first whose probe a value of a row bound
    /// outside keys, else the first a constant alone does. Where no probe reads one, return each
    /// side of a union they range over under them all. `None` when `y` is the one to read first, or
    /// none is and they range over no union. A generator probed stays so as more rows are bound, so
    /// taking the first each time misses no order that has an index probe for each. Kept out of its
    /// caller, whose frame bounds the depth planned.
    #[inline(never)]
    pub(super) fn reordered(&mut self, y: Var, src: Tm, body: Tm) -> Result<Option<Tm>, Broken> {
        let ty = self.ty(body);
        let (mut gens, mut conds, mut rest) = (vec![(y, src)], Vec::new(), body);
        loop {
            let (mut own, inner) = self.peel(rest);
            let total = own.iter().take_while(|c| self.total(**c)).count();
            let after = own.split_off(total);
            conds.extend(own);
            rest = self.guarded(&after, inner, &ty);
            let Kind::For(z, of, inner) = self.kind(rest) else {
                break;
            };
            if !self.total(of) || gens.iter().any(|g| self.mentions(of, &[g.0])) {
                break;
            }
            gens.push((z, of));
            rest = inner;
        }
        if conds.iter().any(|c| self.literal(*c) == Some(false)) {
            return Ok(Some(self.empty(ty)));
        }
        let mut first = None;
        for (at, &(z, of)) in gens.iter().enumerate() {
            let mut own = conds.clone();
            own.retain(|c| self.mentions(*c, &[z]));
            own.retain(|c| gens.iter().all(|g| g.0 == z || !self.mentions(*c, &[g.0])));
            let last = if gens.len() == 1 {
                rest
            } else {
                let row = self.var_tm(z);
                let set = Ty::Set(Box::new(self.ty(row)));
                self.b().singleton(row, set)
            };
            let keyed = self.keyed(z, of, &own, last)?;
            if keyed > first.map_or(Keyed::Nothing, |(k, _)| k) {
                first = Some((keyed, at));
            }
            if keyed == Keyed::Row {
                break;
            }
        }
        let sides = if let Some((_, at)) = first {
            if at == 0 {
                return Ok(None);
            }
            gens[..=at].rotate_right(1);
            vec![rest]
        } else if let Kind::Union(a, b) = self.kind(rest) {
            vec![a, b]
        } else {
            return Ok(None);
        };
        let sides = sides.into_iter().map(|side| {
            let (mut out, mut conds) = (side, conds.clone());
            for &(z, of) in gens.iter().rev() {
                let (own, left) = conds
                    .into_iter()
                    .partition::<Vec<_>, _>(|c| self.mentions(*c, &[z]));
                out = self.guarded(&own, out, &ty);
                out = self.b().for_(z, of, out, ty.clone());
                conds = left;
            }
            self.guarded(&conds, out, &ty)
        });
        let sides = Vec::from_iter(sides);
        Ok(sides
            .into_iter()
            .reduce(|a, b| self.b().union(a, b, ty.clone())))
    }

    /// Returns what keys the index probes that read every row of `for z in of do rest` under the
    /// total conditions `conds`.
    fn keyed(&mut self, z: Var, of: Tm, conds: &[Tm], rest: Tm) -> Result<Keyed, Broken> {
        let Some((rel, ctors)) = self.rel_source(of) else {
            return Ok(Keyed::Row);
        };
        let mut conds = conds.to_vec();
        conds.sort_by_key(|c| !self.scalar(*c));
        let prefix = self.total_prefix(&conds);
        let mut keyed = Keyed::Row;
        for c in ctors {
            let ctors = &CtorSet::from([c]);
            let probe = self.index_for(Rows { rel, ctors, var: z }, &prefix, rest);
            keyed = keyed.min(match probe {
                None => Keyed::Nothing,
                Some(p)
                    if p.key
                        .iter()
                        .any(|k| self.free_of(k).iter().next().is_some()) =>
                {
                    Keyed::Row
                }
                Some(_) => Keyed::Constant,
            });
        }
        if keyed == Keyed::Row || conds.is_empty() {
            return Ok(keyed);
        }
        let ty = self.ty(rest);
        let body = self.guarded(&conds, rest, &ty);
        let Some(split) = self.split_join(z, of, body)? else {
            return Ok(keyed);
        };
        let arms = if let Kind::Case { arms, .. } = self.kind(split) {
            arms.into_iter().map(|a| a.body).collect()
        } else {
            vec![split]
        };
        let mut keyed = Keyed::Row;
        for arm in arms {
            if let Kind::For(z, of, body) = self.kind(arm) {
                let (conds, rest) = self.peel(body);
                keyed = keyed.min(self.keyed(z, of, &conds, rest)?);
            }
        }
        Ok(keyed)
    }

    /// Returns equality `c` of a value that does not read `y` with a constructor value that does,
    /// as a case over the value whose arm for that constructor compares each field.
    fn ctor_equality(&mut self, c: &Moved, y: Var) -> Option<Moved> {
        let Kind::Prim(Prim::Eq, args) = self.moved_kind(c) else {
            return None;
        };
        let [a, b] = args[..] else { return None };
        let (built, other) = [(a, b), (b, a)].into_iter().find(|(this, other)| {
            self.t.kind(*this).as_ctor().is_some() && !self.facts.mentions(&self.t, *other, &[y])
        })?;
        if !self.mentions(built, &[y]) {
            return None;
        }
        let Kind::Ctor { ctor, fields } = self.kind(built) else {
            return None;
        };
        let Ty::Data { def, args, ctors } = self.ty(other) else {
            return None;
        };
        let all: CtorSet = self.schema.selected(def, &None);
        let bool_ty = self.bool_ty();
        let no = self.falsity();
        let mut arms = Vec::new();
        for k in ctors.unwrap_or(all) {
            let narrowed = Ty::Data {
                def,
                args: args.clone(),
                ctors: Some(CtorSet::from([k])),
            };
            let v = self.fresh("%arm", narrowed.clone());
            let body = if k == ctor {
                let row = self.b().var(v);
                let mut out: Option<Tm> = None;
                for (f, value) in fields.iter().rev() {
                    let got = self.b().field(row, f.clone());
                    let eq = self.b().prim(Prim::Eq, vec![got, *value], bool_ty.clone());
                    out = Some(match out {
                        None => eq,
                        Some(rest) => self.b().if_(eq, rest, no, bool_ty.clone()),
                    });
                }
                out.unwrap_or_else(|| self.truth())
            } else {
                no
            };
            arms.push(CaseArm {
                ctor: k,
                var: v,
                body,
            });
        }
        let case = self.b().case(other, arms, bool_ty);
        self.part(c, case)
    }

    /// Add to `out`, after `from`, the constructor value the path `path` holds when the
    /// equalities from `from` on fix every field of constructor `ctor` at that path, with
    /// `scrutinee` the term reading the path. Its type is the scrutinee's
    /// with each type argument widened to hold the values.
    pub(super) fn whole_ctor(
        &mut self,
        of: &Moved,
        scrutinee: Tm,
        path: &[PathStep],
        ctor: u32,
        from: usize,
        out: &mut Fixes,
    ) {
        let Ty::Data {
            def,
            mut args,
            ctors,
        } = self.ty(scrutinee)
        else {
            return;
        };
        let d = self.schema.ty(def);
        let declared = d.header().iter().chain(&d.ctors()[ctor as usize].fields);
        let mut fields = Vec::new();
        for f in declared {
            let name = f.name.clone();
            let found = out[from..].iter().find(|(f, _)| {
                f.path.as_deref().is_some_and(|p| {
                    p.len() == path.len() + 2
                        && p[..path.len()] == *path
                        && p[path.len()] == PathStep::Ctor(ctor)
                        && p[path.len() + 1] == PathStep::Field(name.clone())
                })
            });
            match found {
                Some((_, v)) => {
                    let v = v.clone().place();
                    let of = self.ty(v);
                    if let Ty::Param(i) = f.ty
                        && let Some(arg) = args.get_mut(i as usize)
                        && let Some(wide) = join(self.schema, arg, &of)
                    {
                        *arg = wide;
                    }
                    fields.push((name, v));
                }
                None => return,
            }
        }
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        let ty = Ty::Data { def, args, ctors };
        let value = self.b().ctor(ctor, fields, ty);
        let Some(value) = self.part(of, value) else {
            return;
        };
        out.push((
            Fixed {
                path: Some(path.to_vec()),
                term: scrutinee,
            },
            value,
        ));
    }

    /// Returns the constructor of the one arm of `arms` that `dead` does not hold of.
    pub(super) fn arm_ctor(
        &self,
        arms: &[CaseArm<Tm>],
        dead: impl Fn(&Self, Tm) -> bool,
    ) -> Option<u32> {
        let live: Vec<u32> = arms
            .iter()
            .filter(|a| !dead(self, a.body))
            .map(|a| a.ctor)
            .collect();
        match live[..] {
            [c] => Some(c),
            _ => None,
        }
    }

    pub(super) fn falsity(&mut self) -> Tm {
        self.boolean(self.schema.engine_ctors().bool_false())
    }

    fn truth(&mut self) -> Tm {
        self.boolean(self.schema.engine_ctors().bool_true())
    }

    fn boolean(&mut self, value: CtorRef) -> Tm {
        let ty = self.bool_ty();
        let ctor = value.index();
        self.b().ctor(ctor, Vec::new(), ty)
    }
}

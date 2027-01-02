use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use crate::capability::RootKind;
use crate::evolve::Failed;
use crate::kernel::{Build, Terms, Tm, Var};
use crate::norm::Totality;
use crate::schema::{DefaultValue, Schema, ctor, fits, wide};
use crate::textual::{key_field_ty, key_names};
use crate::translate::walk::{CaseArm, Spliced};
use crate::types::*;

use super::super::{Fill, Given, Map, R, Untranslatable, map, refused};
use super::{Lacked, Site, Walk};

impl Walk<'_, '_> {
    pub(super) fn ctor(
        &mut self,
        out: &mut Terms,
        src_ty: &Ty,
        ctor: u32,
        fields: &[(String, Tm)],
        site: Option<Site>,
    ) -> R<Tm> {
        let mut ty = self.ty(src_ty)?;
        if let Ty::Tag(t) = src_ty
            && let Ty::Data { def, .. } = t.as_ref()
        {
            let k = self.built(*def, ctor)?;
            return Ok(self.b(out).ctor(k, Vec::new(), ty));
        }
        let Ty::Data { def, .. } = src_ty else {
            let mut given = Vec::with_capacity(fields.len());
            for (n, f) in fields {
                given.push((n.clone(), self.tm(out, *f, site)?));
            }
            return Ok(self.b(out).ctor(ctor, given, ty));
        };
        let Ty::Data {
            def: to,
            args: to_args,
            ..
        } = &mut ty
        else {
            unreachable!("a declared type maps to a declared type");
        };
        let k = self.built(*def, ctor)?;
        let mut given = Fields::default();
        for (n, f) in fields {
            if let Some(image) = self.map.field(*def, Some(ctor), n) {
                let value = self.tm(out, *f, site)?;
                given.give(image, value);
            }
        }
        let params: Vec<Ty> = (0..).map(Ty::Param).take(to_args.len()).collect();
        for (n, declared) in Map::fields(self.map.to, *to, &params, k) {
            if let (Ty::Param(i), Some(&v)) = (declared, given.fields.get(&n)) {
                let arg = &mut to_args[i as usize];
                *arg = wide(self.map.to, arg, out.ty(v)).unwrap_or_else(|| arg.clone());
            }
        }
        self.value(out, site, given, k, ty)
    }

    /// Returns the value of constructor `k` with the fields `given` and those it lacks, at type `ty`,
    /// inside the bindings of its fields. Where it is a row an insert at `site` stores, each field it
    /// lacks is instead that of the row of `k` the snapshot holds at its key, if any: the one it
    /// replaces, or one the insert fails on. Refuse a value that lacks a field its constructor has
    /// at the earlier version, which the write may state.
    pub(super) fn value(
        &mut self,
        out: &mut Terms,
        site: Option<Site>,
        mut given: Fields,
        k: u32,
        ty: Ty,
    ) -> R<Tm> {
        let Ty::Data { def, args, .. } = &ty else {
            unreachable!("a declared type maps to a declared type");
        };
        let mut missing = Vec::new();
        for (n, ty) in Map::fields(self.map.to, *def, args, k) {
            if let Some(&value) = given.fields.get(&n) {
                let (held, schema) = (out.ty(value), self.map.to);
                if !fits(schema, held, &ty) {
                    let (held, takes) = (schema.show_ty(held), schema.show_ty(&ty));
                    let why = format!("it gives `{n}`, a `{takes}`, a value of `{held}`");
                    return Err(refused(None, why));
                }
                continue;
            }
            missing.push((self.p.filler(*def, k, &n)?, n, ty));
        }
        // A fill may read a field an operator before its own gave.
        missing.sort_by_key(|m| m.0);
        let mut lacks = Vec::new();
        for (filler, n, ty) in missing {
            let lacked = Lacked {
                def: *def,
                k,
                name: &n,
                ty: &ty,
                filler,
            };
            let value = self.missing(out, site, &lacked, &mut given)?;
            given.give(n.clone(), value);
            lacks.push(n);
        }
        let held = self.held_row(out, site, &mut given, &lacks, k, &ty);
        let held = held.map(|held| {
            let arms = [ctor::OK, ctor::ERR].map(|c| {
                let arm_ty = super::restricted(self.map.to, out.ty(held), c);
                (c, out.var("held", arm_ty))
            });
            (held, arms)
        });
        let mut b = self.b(out);
        let mut value = b.ctor(k, given.fields.clone().into_iter().collect(), ty.clone());
        if let Some((held, arms)) = held {
            let y = b.var(arms[0].1);
            let row = b.field(y, "value");
            self.held.push(row);
            for n in &lacks {
                given.give(n.clone(), b.field(row, n.clone()));
            }
            let kept = b.ctor(k, given.fields.into_iter().collect(), ty.clone());
            let arms = arms.into_iter().zip([kept, value]);
            let arms = arms.map(|((ctor, var), body)| CaseArm { ctor, var, body });
            value = b.case(held, arms.collect(), ty.clone());
        }
        for (x, e) in given.bound.into_iter().rev() {
            value = b.let_(x, e, value, ty.clone());
        }
        Ok(value)
    }

    /// Returns the read, faulting where there is none, of the row of constructor `k` the snapshot
    /// holds at the key `given` gives a value of `ty` an insert at `site` stores, the key's fields
    /// bound. Returns `None` for a value that lacks no field or replaces no row of `k`.
    fn held_row(
        &self,
        out: &mut Terms,
        site: Option<Site>,
        given: &mut Fields,
        lacks: &[String],
        k: u32,
        ty: &Ty,
    ) -> Option<Tm> {
        let schema = self.map.to;
        let rel = site.filter(|s| self.deletes && s.old.is_none())?.rel;
        let row = matches!(ty, Ty::Data { def, .. } if *def == schema.relation(rel).elem_def);
        let names = key_names(schema, rel);
        if lacks.is_empty() || !row {
            return None;
        }
        // A key drawn for the row is held by none.
        let mut todo: Vec<Tm> = names.iter().map(|n| given.fields[n]).collect();
        let mut seen = HashSet::new();
        while let Some(t) = todo.pop() {
            if out.kind(t).as_fresh().is_some() {
                return None;
            }
            if seen.insert(t) {
                let bound = given
                    .bound
                    .iter()
                    .filter(|b| out.kind(t).as_var() == Some(b.0));
                todo.extend(bound.map(|b| b.1).chain(out.kind(t).children()));
            }
        }
        given.bind(out, schema, |n| names.iter().any(|m| m == n));
        let of = |n: &String| (n.clone(), given.fields[n]);
        let mut b = self.b(out);
        let key = match names.as_slice() {
            [n] if schema.self_key(rel, n) => given.fields[n],
            [n] => b.key_of(rel, given.fields[n]),
            _ => {
                let fields = names.iter().map(of).collect();
                let tys = (names.iter()).map(|n| (n.clone(), key_field_ty(schema, rel, n)));
                let value = b.record(fields, Ty::Record(tys.collect()));
                b.key_of(rel, value)
            }
        };
        let other =
            matches!(out.ty(key), Ty::Key { ctors: KeyCtors::Only(cs), .. } if !cs.contains(&k));
        if other {
            return None;
        }
        let mut b = self.b(out);
        let held = b.deref_within(key, false, Some(vec![k]));
        Some(b.try_(held))
    }

    /// Returns the later position of constructor `ctor` of `def`, a constructor a term builds.
    fn built(&self, def: TypeId, ctor: u32) -> R<u32> {
        self.map.ctor(def, ctor).ok_or_else(|| {
            refused(
                self.p.blame_ctor(def, ctor),
                format!(
                    "it builds `{}`, which the current version lacks",
                    self.p.ctor_name(def, ctor)
                ),
            )
        })
    }

    /// Returns the value of field `lacked` that a write at `site` of a value with the fields
    /// `given` lacks: the replaced row's when it has the field's constructor, else the
    /// relation's default, else the fill of the operator that gave the constructor the field. At no
    /// site, the fill.
    pub(super) fn missing(
        &mut self,
        out: &mut Terms,
        site: Option<Site>,
        lacked: &Lacked<'_>,
        given: &mut Fields,
    ) -> R<Tm> {
        let (def, k, name, fty) = (lacked.def, lacked.k, lacked.name, lacked.ty);
        let fallback = self.fallback(out, site.map(|s| s.rel), lacked, given)?;
        let old = site.and_then(|s| s.old);
        let old_ty = old.map_or(Ty::Unit, |x| out.var_info(x).ty.clone());
        let mut set = Map::ctor_set(self.map.to, &old_ty).unwrap_or_default();
        set.retain(|_| matches!(old_ty, Ty::Data { def: d, .. } if d == def));
        if set != [k]
            && let Some(s) = site
        {
            let mut value = fallback;
            for &(x, e) in given.bound.iter().rev() {
                value = self.b(out).let_(x, e, value, fty.clone());
            }
            self.stores(out, s, value, true)?;
        }
        let Some(old) = old.filter(|_| set.contains(&k)) else {
            return Ok(fallback);
        };
        let row = self.b(out).var(old);
        if set == [k] {
            return Ok(self.b(out).field(row, name));
        }
        let mut arms = Vec::with_capacity(set.len());
        for c in set {
            let arm_ty = super::restricted(self.map.to, &old_ty, c);
            let y = out.var(&format!("{}_{c}", out.var_info(old).name), arm_ty);
            let body = if c == k {
                let mut b = self.b(out);
                let y_tm = b.var(y);
                b.field(y_tm, name)
            } else {
                fallback
            };
            arms.push(CaseArm {
                ctor: c,
                var: y,
                body,
            });
        }
        Ok(self.b(out).case(row, arms, fty.clone()))
    }

    /// Returns the value of field `lacked` that a write into `rel` of a value with the fields
    /// `given` lacks when no replaced row gives it: the relation's default, else the fill of the
    /// operator that gave the constructor the field. With no `rel`, the fill, refused when two
    /// values of one row may differ or it may fault, or where it would decide an order the pin
    /// knows.
    fn fallback(
        &mut self,
        out: &mut Terms,
        rel: Option<RelId>,
        lacked: &Lacked<'_>,
        given: &mut Fields,
    ) -> R<Tm> {
        let (def, k, name) = (lacked.def, lacked.k, lacked.name);
        let td = self.map.to.ty(def);
        let filled = td.field(td.ctor_at(k), name);
        let default = rel.and_then(|rel| {
            let of = &self.map.to.relation(rel).defaults;
            Some((rel, of.iter().position(|d| Some(d.field) == filled)?))
        });
        if let Some((rel, i)) = default {
            return match &self.map.to.relation(rel).defaults[i].value {
                DefaultValue::Generate(g) => Ok(self.b(out).fresh(*g, rel)),
                DefaultValue::Expr(_) => {
                    let normal = self.p.normal()?;
                    let Some(&t) = normal.defaults().get(&(rel, i)) else {
                        return Err(refused(
                            None,
                            format!("the default of `{name}` has no term"),
                        ));
                    };
                    let same = self.p.over(self.map.to, None, BTreeMap::new());
                    self.spliced.union(self.p.default_reads(rel, i, name)?);
                    let mut w = Walk::new(&same, normal.valid().shared(), None);
                    let x = w.tm(out, t, None)?;
                    self.spliced.union(w.spliced);
                    Ok(x)
                }
            };
        }
        let id = map::field_id(self.map.to, def, k, name);
        let Some(Fill {
            fun,
            text: op,
            written,
            ahead,
        }) = lacked.filler.map(|o| self.p.fill(o)).transpose()?.flatten()
        else {
            return Err(refused(
                self.p.blame_field(id, true),
                format!("it writes no `{name}`, which has no default and no fill"),
            ));
        };
        if rel.is_none()
            && !Totality::new(&fun.schema, RootKind::Fill)
                .copyable(fun.query.terms(), fun.query.body())
        {
            return Err(refused(
                Some(op),
                format!(
                    "it compares, groups, counts or builds a value without `{name}`, whose fill may fault or vary"
                ),
            ));
        }
        let blamed = |f: Failed<Untranslatable>| {
            f.map_refused(|u| Untranslatable {
                operator: u.operator.or_else(|| Some(op.clone())),
                ..u
            })
        };
        let at = self.p.over(&fun.schema, Some(&written), ahead);
        let mut w = Walk::new(&at, fun.query.valid().shared(), None);
        let [row] = fun.query.params() else {
            return Err(refused(Some(op.clone()), "a fill is a function of one row"));
        };
        given.bind(out, self.map.to, |_| true);
        w.rows.insert(
            *row,
            Rc::new(Given {
                ctor: k,
                fields: given.fields.clone(),
            }),
        );
        let x = w.tm(out, fun.query.body(), None).map_err(blamed)?;
        let Spliced {
            needs: spliced,
            fresh,
            projected,
        } = w.spliced();
        self.spliced.union(spliced);
        self.spliced.union(
            at.read_set(fun.reads(), &fresh, &projected, false)
                .map_err(blamed)?,
        );
        self.merging |= rel.is_none();
        let decides = || {
            let fields = Map::fields(self.map.to, def, &[], k);
            let mut after = fields.iter().skip_while(|(n, _)| n != name).skip(1);
            after.any(|(n, _)| given.fields.contains_key(n))
        };
        if self.ordering && self.frees.of(out, x).iter().next().is_some() && decides() {
            return Err(refused(
                Some(op.clone()),
                format!(
                    "it orders values without `{name}`, which stands before a field it knows and whose fill reads the value"
                ),
            ));
        }
        Ok(x)
    }
}

/// The fields a write gives a constructor value, and the bindings of those a fill reads.
#[derive(Default)]
pub(super) struct Fields {
    fields: BTreeMap<String, Tm>,
    bound: Vec<(Var, Tm)>,
    names: BTreeSet<String>,
}

impl Fields {
    pub(super) fn give(&mut self, name: String, value: Tm) {
        self.fields.insert(name, value);
    }

    /// Bind each field `named` names and not yet bound to a variable and give the field that variable.
    ///
    /// Postconditions: a fill reading a field reads the value the row holds, a fresh value
    /// drawn once.
    fn bind(&mut self, out: &mut Terms, schema: &Schema, named: impl Fn(&str) -> bool) {
        for (n, value) in &mut self.fields {
            if !named(n) || !self.names.insert(n.clone()) {
                continue;
            }
            let x = out.var(n, out.ty(*value).clone());
            self.bound.push((x, *value));
            *value = Build::new(schema, out).var(x);
        }
    }
}

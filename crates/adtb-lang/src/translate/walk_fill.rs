use std::collections::BTreeMap;
use std::rc::Rc;

use crate::evolve::Failed;
use crate::kernel::{Terms, Tm};
use crate::schema::DefaultValue;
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
        let ty = self.ty(src_ty)?;
        if let Ty::Tag(t) = src_ty
            && let Ty::Data { def, .. } = t.as_ref()
        {
            let k = self.built(*def, ctor)?;
            return Ok(self.b(out).ctor(k, Vec::new(), ty));
        }
        let Ty::Data { def, .. } = src_ty else {
            let mut given = Vec::with_capacity(fields.len());
            for (n, f) in fields {
                given.push((n.clone(), self.tm(out, *f, None)?));
            }
            return Ok(self.b(out).ctor(ctor, given, ty));
        };
        let Ty::Data {
            def: to,
            args: to_args,
            ..
        } = &ty
        else {
            unreachable!("a declared type maps to a declared type");
        };
        let k = self.built(*def, ctor)?;
        let mut given = BTreeMap::new();
        for (n, f) in fields {
            if let Some(image) = self.map.field(*def, Some(ctor), n) {
                given.insert(image, self.tm(out, *f, None)?);
            }
        }
        for (n, fty) in Map::fields(self.map.to, *to, to_args, k) {
            if given.contains_key(&n) {
                continue;
            }
            let value = match site.filter(|s| self.map.to.relation(s.rel).elem_def == *to) {
                Some(s) => {
                    let lacked = Lacked {
                        def: *to,
                        k,
                        name: &n,
                        ty: &fty,
                    };
                    self.missing(out, s, &lacked, &given)?
                }
                None => {
                    let id = map::field_id(self.map.to, *to, k, &n);
                    return Err(refused(
                        self.p.blame_field(id, true),
                        format!(
                            "it builds `{}` without field `{n}`, outside a write",
                            self.p.ctor_name(*def, ctor)
                        ),
                    ));
                }
            };
            given.insert(n, value);
        }
        let fields = given.into_iter().collect();
        Ok(self.b(out).ctor(k, fields, ty))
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
    /// relation's default, else the fill of the operator that added the field.
    pub(super) fn missing(
        &mut self,
        out: &mut Terms,
        site: Site,
        lacked: &Lacked<'_>,
        given: &BTreeMap<String, Tm>,
    ) -> R<Tm> {
        let fallback = self.fallback(out, site.rel, lacked, given)?;
        let Some(old) = site.old else {
            return Ok(fallback);
        };
        let (def, k, name, fty) = (lacked.def, lacked.k, lacked.name, lacked.ty);
        let old_ty = out.var_info(old).ty.clone();
        let set = Map::ctor_set(self.map.to, &old_ty).unwrap_or_default();
        if !set.contains(&k) {
            return Ok(fallback);
        }
        let row = self.b(out).var(old);
        if set == [k] {
            return Ok(self.b(out).field(row, name));
        }
        let Ty::Data { args, .. } = &old_ty else {
            return Ok(fallback);
        };
        let mut arms = Vec::with_capacity(set.len());
        for c in set {
            let arm_ty = Ty::Data {
                def,
                args: args.clone(),
                ctors: self.map.to.normalize_ctors(def, vec![c]),
            };
            let y = out.var(&format!("{}_{c}", out.var_info(old).name), arm_ty.clone());
            let body = if c == k {
                let mut b = self.b(out);
                let y_tm = b.var(y);
                b.field(y_tm, name)
            } else {
                fallback
            };
            arms.push((c, y, body));
        }
        Ok(self.b(out).case(row, arms, fty.clone()))
    }

    /// Returns the value of field `lacked` that a write into `rel` of a value with the fields
    /// `given` lacks when no replaced row gives it: the relation's default, else the fill of the
    /// operator that added the field.
    fn fallback(
        &mut self,
        out: &mut Terms,
        rel: RelId,
        lacked: &Lacked<'_>,
        given: &BTreeMap<String, Tm>,
    ) -> R<Tm> {
        let (def, k, name) = (lacked.def, lacked.k, lacked.name);
        let r = self.map.to.relation(rel);
        let td = self.map.to.ty(r.elem_def);
        let filled = td.field(td.ctor_at(k), name);
        let default = r.defaults.iter().position(|d| Some(d.field) == filled);
        if let Some(i) = default {
            return match &r.defaults[i].value {
                DefaultValue::Generate(g) => Ok(self.b(out).fresh(*g, rel)),
                DefaultValue::Expr(_) => {
                    let normal = self.p.normal()?;
                    let Some(&t) = normal.defaults().get(&(rel, i)) else {
                        return Err(refused(
                            None,
                            format!("the default of `{name}` has no term"),
                        ));
                    };
                    let same = self.p.over(self.map.to, None, Vec::new());
                    self.spliced.union(self.p.default_reads(rel, i, name)?);
                    let mut w = Walk::new(&same, normal.terms());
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
        }) = self.p.fill(def, k, name)?
        else {
            return Err(refused(
                self.p.blame_field(id, true),
                format!("it writes no `{name}`, which has no default and no fill"),
            ));
        };
        let blamed = |f: Failed<Untranslatable>| {
            f.map_refused(|u| Untranslatable {
                operator: u.operator.or_else(|| Some(op.clone())),
                ..u
            })
        };
        let at = self.p.over(&fun.schema, Some(&written), ahead);
        let mut w = Walk::new(&at, fun.query.terms());
        let [row] = fun.query.params() else {
            return Err(refused(Some(op.clone()), "a fill is a function of one row"));
        };
        w.rows.insert(
            *row,
            Rc::new(Given {
                ctor: k,
                fields: given.clone(),
            }),
        );
        let x = w.tm(out, fun.query.body(), None).map_err(blamed)?;
        let (spliced, fresh, projected) = w.spliced();
        self.spliced.union(spliced);
        self.spliced.union(
            at.read_set(fun.reads(), &fresh, &projected)
                .map_err(blamed)?,
        );
        Ok(x)
    }
}

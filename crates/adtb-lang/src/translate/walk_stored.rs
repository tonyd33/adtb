use std::collections::{BTreeSet, HashSet};

use crate::kernel::{Kind, Terms, Tm, Var};
use crate::schema::{Schema, Stage};
use crate::types::*;

use super::super::{Map, R, carries};
use super::{Site, Walk};

impl Walk<'_, '_> {
    /// Refuse a write into `rel`, a relation of the pin, of `row`, a row or a set of rows, that can
    /// store below the row a value of a constructor enabled at the pin and not at the later version:
    /// one the write builds, or one it takes from anywhere but the same place of the row `old` it
    /// replaces.
    pub(super) fn stores(&self, rel: RelId, row: Tm, old: Option<Var>) -> R<()> {
        let (from, map) = (self.map.from, self.map);
        let own = from.relation(rel).elem_def;
        self.holds(self.src, from, row, Some(old), |def, c| {
            let (to, k) = map.def(def).zip(map.ctor(def, c))?;
            let open = def != own && from.value_stage(def, c) == Stage::Enabled;
            open.then(|| map.to.value_stage(to, k))
        })
    }

    /// Refuse `x`, the default or fill of a field a write at `site` lacks, when it builds a value of a
    /// constructor that is not enabled at the later version.
    pub(super) fn fills(&self, out: &Terms, x: Tm, site: Option<Site>) -> R<()> {
        let to = self.map.to;
        let stage = |def, c| site.map(|_| to.value_stage(def, c));
        self.holds(out, to, x, None, stage)
    }

    /// Refuse the value `row` of `terms`, over `schema`, when it builds a value of a constructor whose
    /// `stage` is not enabled, or, with `old`, takes one from anywhere but the same place of the row
    /// `old` names.
    fn holds(
        &self,
        terms: &Terms,
        schema: &Schema,
        row: Tm,
        old: Option<Option<Var>>,
        stage: impl Fn(TypeId, u32) -> Option<Stage>,
    ) -> R<()> {
        let mut rows: HashSet<Var> = old.flatten().into_iter().collect();
        let (mut seen, mut todo) = (HashSet::new(), vec![(row, Vec::new())]);
        while let Some((t, path)) = todo.pop() {
            if self.map.to.all_enabled() || !seen.insert((t, path.clone())) {
                continue;
            }
            let (kind, ty) = (terms.kind(t), terms.ty(t));
            let carried = carries(kind);
            let (mut defs, mut of) = (BTreeSet::new(), Map::ctor_set(schema, ty));
            if let Some((c, fields)) = kind.as_ctor() {
                todo.extend(fields.iter().map(|(n, f)| (*f, [&path[..], &[n]].concat())));
                of = Some(vec![c]);
            } else if carried.contains(&true) {
                if let Kind::Case { scrutinee, arms } = kind
                    && place(terms, *scrutinee, &[], &rows)
                {
                    rows.extend(arms.iter().map(|a| a.var));
                }
                let children = kind.children().into_iter().zip(carried);
                let kept = children.filter(|&(_, keeps)| keeps);
                todo.extend(kept.map(|(c, _)| (c, path.clone())));
                continue;
            } else if old.is_none()
                || matches!(ty, Ty::Key { .. } | Ty::Tag(_))
                || place(terms, t, &path, &rows)
            {
                continue;
            } else {
                schema.reached(ty, &mut defs, &mut BTreeSet::new());
            }
            let own = if let Ty::Data { def, .. } = ty {
                Some(*def)
            } else {
                None
            };
            defs.extend(own);
            for def in defs {
                let every = || (0..schema.ty(def).ctors().len() as u32).collect();
                let held = of.take_if(|_| own == Some(def)).unwrap_or_else(every);
                for c in held {
                    if let Some(now) = stage(def, c).filter(|s| *s != Stage::Enabled) {
                        return Err(self.p.stopped(schema, def, c, now));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Returns whether `t` reads the field at `path` of one of `rows`, each a row's variable.
fn place(terms: &Terms, t: Tm, path: &[&String], rows: &HashSet<Var>) -> bool {
    let kind = terms.kind(t);
    match (kind.as_field(), path) {
        (Some((x, name)), [outer @ .., last]) => *last == name && place(terms, x, outer, rows),
        (None, []) => kind.as_var().is_some_and(|v| rows.contains(&v)),
        _ => false,
    }
}

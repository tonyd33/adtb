use super::*;

impl Checker<'_> {
    /// `r.S` as a set of rows.
    pub(super) fn rel_out(&mut self, rel: RelId, ctors: Option<CtorSet>) -> Out {
        let r = self.schema.relation(rel);
        let elem = match &r.elem {
            Ty::Data { def, args, .. } => Ty::Data {
                def: *def,
                args: args.clone(),
                ctors: ctors.clone(),
            },
            t => t.clone(),
        };
        let tm = self.b().rel(rel, ctors);
        Out {
            tm,
            ty: Ty::Set(Box::new(elem)),
            rows: Some(rel),
            provenance: Provenance::Snapshot,
        }
    }

    pub(super) fn elem_ty(&self, ty: &Ty) -> Option<Ty> {
        if ty.is_unknown() {
            return Some(ty.clone());
        }
        elem(ty).cloned()
    }

    pub(super) fn fields_of(&self, ty: &Ty) -> Vec<(String, Ty)> {
        (self.open_fields(ty)).unwrap_or_else(|| schema::fields(self.schema, ty))
    }

    /// The relation whose single key field is a `Key` of itself declared in `def`.
    pub(super) fn self_key(&self, def: TypeId) -> Option<RelId> {
        self.schema.relations.iter().enumerate().find_map(|(i, r)| {
            let rel = RelId(i as u32);
            match r.key.as_slice() {
                [k] if r.elem_def == def && self.schema.self_key(rel, k) => Some(rel),
                _ => None,
            }
        })
    }

    /// The constructor set of a row or key type, `None` for every constructor.
    pub(super) fn ctors_of(ty: &Ty) -> Option<CtorSet> {
        match ty {
            Ty::Data { ctors, .. } => ctors.clone(),
            Ty::Key { ctors, .. } => ctors.listed(),
            _ => None,
        }
    }

    /// Returns `None` when ordering by `keys`, each over `x`, gives distinct values to distinct
    /// elements, else what a refusal of the order says of a deprecated unique they cover.
    pub(super) fn indeterminate(
        &self,
        x: Var,
        elem: &Ty,
        rows: Option<RelId>,
        keys: &[Tm],
    ) -> Option<String> {
        if self.sums.inferring() {
            return None;
        }
        let is_x = |t: Tm| self.terms.kind(t).as_var() == Some(x);
        if matches!(elem, Ty::Key { .. }) {
            return (!keys.iter().any(|&k| is_x(k))).then(String::new);
        }
        let Some(rel) = rows else {
            return Some(String::new());
        };
        if keys
            .iter()
            .any(|&k| self.terms.kind(k).as_key().is_some_and(is_x))
        {
            return None;
        }
        let fields: Vec<&str> = keys
            .iter()
            .filter_map(|&k| {
                let (inner, f) = self.terms.kind(k).as_field()?;
                is_x(inner).then_some(f)
            })
            .collect();
        let r = self.schema.relation(rel);
        if r.key.iter().all(|k| fields.contains(&k.as_str())) {
            return None;
        }
        let ctors = Self::ctors_of(elem);
        let covered = |ix: &schema::IndexDef| {
            let over = match (&ix.scope, &ctors) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(s), Some(c)) => c.iter().all(|i| s.contains(i)),
            };
            over && ix.fields.iter().all(|e| match &e.kind {
                ast::ExprKind::Name(q) => fields.contains(&q.name.text.as_str()),
                _ => false,
            })
        };
        let mut deprecated = String::new();
        for (i, ix) in r.indexes.iter().enumerate().filter(|(_, ix)| covered(ix)) {
            match ix.unique {
                Uniqueness::Promised => return None,
                Uniqueness::Deprecated => {
                    let name = self.schema.field_unique_name(rel, i);
                    let name = name.expect("its elements are fields");
                    deprecated = format!("; `{name}` is deprecated, so it covers none");
                }
                Uniqueness::Plain => {}
            }
        }
        Some(deprecated)
    }
}

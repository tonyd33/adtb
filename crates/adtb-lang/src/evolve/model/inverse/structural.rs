use super::of_op::Inverting;
use super::*;
use crate::elab::FileRef;
use crate::evolve::carry::Structural;
use crate::evolve::cx::NamedRelation;
use crate::evolve::model::structural::{Fixed, Image};
use crate::evolve::model::{CtorM, cat_ctor, cat_type, fault};
use crate::evolve::text::CtorExtent;
use crate::ids::Space;
use crate::schema::{CtorRef, KeyKind, Owner};

/// How a structural operator's inverse applies its operator.
#[derive(Clone, Debug)]
pub(in crate::evolve) enum Undo {
    /// As the operator written.
    Written,
    /// A merge whose arms' fixed values tell its constructors apart.
    Derived,
    /// A move to the header of the field of every constructor of the ids.
    UpFrom(Vec<u64>),
    /// An unnest, then a rename of each constructor of the type of the id that it brings up from
    /// the product of an id to the name beside it.
    Unnest(u64, Vec<(u64, String)>),
}

/// Returns type `t` of module `m` qualified by its module, held by its id in `src`.
fn type_spelled(src: &Source, m: &str, t: &str) -> Term {
    let mut out = Term::from(format!("{m}::"));
    let key = ObjectKey::named(KeyKind::Type, Owner::Module(m.to_string()), t);
    out.push_name(t, Space::Shared, src.ids.get(&key).copied());
    out
}

/// Returns constructor `c` of type `t` of module `m`, held by its id in `src`.
fn ctor_spelled(src: &Source, m: &str, t: &str, c: &str) -> Term {
    let mut out = Term::default();
    out.push_name(c, Space::Shared, src.ctor_key_id(m, t, c));
    out
}

/// The model before an operator or the one after it.
#[derive(Clone, Copy)]
enum Side {
    Before,
    After,
}

use Side::{After, Before};

impl Side {
    fn of<'a>(self, at: &Inverting<'a>) -> &'a Model {
        match self {
            Before => at.before_m(),
            After => at.after_m(),
        }
    }

    /// Returns the fault of the model on this side lacking the `what` of id `id`.
    fn lacks(self, what: &str, id: u64) -> Failed<Vec<Diag>> {
        let side = match self {
            Before => "before",
            After => "after",
        };
        Failed::Broken(fault(format!(
            "the model {side} the operator holds no {what} {id}"
        )))
    }
}

/// Returns the first of `ids`, the `what` of the image of `op`.
fn first(ids: &[u64], op: Structural, what: &str) -> R<u64> {
    let none = || Failed::Broken(fault(format!("the image of {} holds no {what}", op.the())));
    ids.first().copied().ok_or_else(none)
}

impl Inverting<'_> {
    /// Returns each unique and index the operator created over a relation of type `t` of module
    /// `m`, and the steps that add back each it removed.
    fn clauses_back(&self, m: &str, t: &str) -> R<(Vec<u64>, Vec<Inverse>)> {
        let bs = self
            .before()
            .schema()
            .map_err(|_| vec![Diag::new(self.op().span, "the log does not replay")])?;
        let def = bs
            .module_named(m)
            .and_then(|mid| bs.module(mid).types.get(t).copied())
            .ok_or_else(|| vec![Diag::new(self.op().span, "the log does not hold the type")])?;
        let mut drops = Vec::new();
        let mut adds = Vec::new();
        for NamedRelation { rel, .. } in Cx::relations_of(&bs, def) {
            let Some(r) = bs.ids().relation_id(rel).map(CatRelId::raw) else {
                continue;
            };
            let (was, now) = (
                self.before_m().relations.get(&r),
                self.after_m().relations.get(&r),
            );
            let (Some(was), Some(now)) = (was, now) else {
                continue;
            };
            for (_, h) in now.indexes() {
                if let Some(id) = h.id().filter(|&id| !was.holds_index(id)) {
                    drops.push(id);
                }
            }
            for (_, h) in was.indexes() {
                if let Some(id) = h.id().filter(|&id| !now.holds_index(id)) {
                    adds.push(self.index_back(r, id)?);
                }
            }
        }
        Ok((drops, adds))
    }

    /// Returns the `arm` clauses that put back, for each declaration an `arm` of `clauses`
    /// names, its arms over a constructor of type `t` of `ctors` as `before` declares them, each
    /// by the function or constraint it gives arms to.
    fn restored_arms(
        &self,
        clauses: &[ast::ArmClause],
        t: u64,
        ctors: &[u64],
    ) -> R<Vec<(Obj, Term)>> {
        let before = self.before();
        let mut out = Vec::new();
        if clauses.is_empty() {
            return Ok(out);
        }
        let schema = before
            .schema()
            .map_err(|_| vec![Diag::new(self.op().span, "the log does not replay")])?;
        let def = schema
            .ids()
            .type_of(cat_type(t))
            .ok_or_else(|| vec![Diag::new(self.op().span, "the log does not hold the type")])?;
        let cs: Vec<u32> = ctors
            .iter()
            .filter_map(|&c| schema.ids().ctor_of(cat_ctor(c)).map(CtorRef::index))
            .collect();
        let refs = check::schema_refs(&schema);
        let mut seen = BTreeSet::new();
        for a in clauses {
            let m = self.module_of(&a.target);
            for kind in ["fn", "constraint"] {
                let Some(i) = before.find(kind, &m, &a.target.name.text) else {
                    continue;
                };
                let item = self.before_m().decls[i].item;
                let held = || Failed::Broken(fault(format!("an arm clause names {item:?}")));
                let owner = self.before_m().named_obj(item).ok_or_else(held)?;
                if !seen.insert(owner) {
                    continue;
                }
                let Some(d) = before.parsed(i) else { continue };
                let h = header(&m).len();
                let mut ranges = Vec::new();
                for e in text::decl_exprs(&d) {
                    crate::visit::each_expr(e, &mut |x| {
                        if let ast::ExprKind::Match(_, arms) = &x.kind {
                            for arm in arms {
                                if arm_ctor(&refs, i, def, arm).is_some_and(|c| cs.contains(&c)) {
                                    let start = arm.patterns[0].span.start as usize - h;
                                    ranges.push(start..arm.body.span.end as usize - h);
                                }
                            }
                        }
                    });
                }
                for r in ranges {
                    let mut arm = Term::from("\n  arm ");
                    arm.append(self.qualified(&a.target, a.target.name.span.end as usize)?);
                    arm.push(": ");
                    arm.append(self.decl_range(i, r)?);
                    out.push((owner, arm));
                }
            }
        }
        Ok(out)
    }

    /// Returns constructor `c` as the model on `side` of the operator holds it.
    fn ctor(&self, side: Side, c: u64) -> R<&CtorM> {
        let m = side.of(self);
        m.ctors.get(&c).ok_or_else(|| side.lacks("constructor", c))
    }

    /// Returns the name the model on `side` of the operator gives constructor `c`.
    fn ctor_name(&self, side: Side, c: u64) -> R<&str> {
        Ok(&self.ctor(side, c)?.name)
    }

    /// Returns the name the model on `side` of the operator gives field `f`.
    fn field_name(&self, side: Side, f: u64) -> R<&str> {
        let m = side.of(self);
        Ok(&m.fields.get(&f).ok_or_else(|| side.lacks("field", f))?.name)
    }

    /// Returns the text of constructor `c` as the source before the operator declares it, with
    /// its fields.
    fn before_ctor(&self, c: u64) -> R<(Term, Vec<u64>)> {
        let (before, m) = (self.before(), self.before_m());
        let ctor = self.ctor(Before, c)?;
        let unparsed = || Before.lacks("declaration of constructor", c);
        let i = m.decl_at(Item::Type(ctor.ty)).ok_or_else(unparsed)?;
        let Some(Decl::Type(t)) = before.parsed(i) else {
            return Err(unparsed());
        };
        let ctors = text::ctor_extents(
            &before.decls[i].text,
            header(&before.decls[i].module).len(),
            &t,
        );
        let k = m.ctors_of(ctor.ty).iter().position(|&x| x == c);
        let CtorExtent { at: name, end, .. } = k.and_then(|k| ctors.get(k)).ok_or_else(unparsed)?;
        let text = self.decl_range(i, name.start..*end)?;
        Ok((text, ctor.fields.clone().unwrap_or_default()))
    }

    /// Returns the step applying `op`, the inverse operator, with the arm clauses of `arms`, as
    /// `how` says, after dropping the clauses the operator created over the relations of type
    /// `ty`, then the steps adding back those it removed.
    fn restructure(
        &self,
        ty: &QName,
        op: Term,
        arms: Vec<(Obj, Term)>,
        how: Undo,
        checks: Vec<(u64, Term)>,
    ) -> R<Vec<Inverse>> {
        let (drops, adds) = self.clauses_back(&self.module_of(ty), &ty.name.text)?;
        let mut out = vec![Inverse::Restructure {
            drops,
            op,
            arms,
            adds: Term::default(),
            how,
            checks,
            of: self.of(),
        }];
        out.extend(adds);
        Ok(out)
    }
}

impl Cx<'_> {
    /// Returns the inverse of the structural operator `at` inverts, of kind `op`, from the image
    /// it left, with the arms of `clauses` put back. Fails as broken when `at` holds no image of
    /// an operator of kind `op`.
    pub(super) fn restructure_inverse(
        &self,
        at: &Inverting,
        op: Structural,
        clauses: &[ast::ArmClause],
    ) -> R<Vec<Inverse>> {
        let Some(image) = at.image().filter(|i| i.op() == op) else {
            return Err(Failed::Broken(fault(format!("{} left no image", op.the()))));
        };
        let ty = at.type_qname(image.ty())?;
        let mut typed = Term::from(format!("{}::", at.module_of(&ty)));
        typed.push_name(&ty.name.text, Space::Shared, Some(image.ty()));
        let named = image.named();
        let mut arms = at.restored_arms(clauses, image.ty(), named)?;
        let (text, how) = match op {
            Structural::Split => (self.split_back(at, image, typed)?, Undo::Derived),
            Structural::Merge => (self.merge_back(at, image, typed)?, Undo::Written),
            Structural::Nest => {
                let (text, products) = nest_back(at, image, typed, &mut arms)?;
                (text, Undo::Unnest(image.ty(), products))
            }
            Structural::Unnest => (unnest_back(at, image, typed)?, Undo::Written),
        };
        let checks = if op == Structural::Split {
            Vec::new()
        } else {
            self.carried_checks_back(at, image.ty(), named)?
        };
        let mut out = at.restructure(&ty, text, arms, how, checks)?;
        if matches!(op, Structural::Merge | Structural::Nest) {
            out.push(self.placed_back(at, image.ty(), named)?);
            out.push(at.states_back(|s| match s {
                StateKey::Relation(_, c) | StateKey::Value(c) => named.contains(&c),
            }));
        }
        Ok(out)
    }

    /// Returns the derived merge undoing the split of `image`, without its restored arms.
    fn split_back(&self, at: &Inverting, image: &Image, typed: Term) -> R<Term> {
        let source = first(image.sources(), image.op(), "source")?;
        let a = at.ctor_name(Before, source)?;
        let lossy = || {
            vec![Diag::new(
                self.span,
                format!(
                    "the split of `{a}` routes rows by a routing that is not invertible, so it has no inverse"
                ),
            )]
        };
        let routes = image.routes();
        let products = image.products();
        let unrouted = |p: &&u64| !routes.iter().any(|r| r.written() == Some(**p));
        if let Some(p) = products.iter().find(unrouted) {
            return self.err(format!(
                "the split of `{a}` routes no row to `{}`, so it is lossy and has no inverse",
                at.ctor_name(After, *p)?
            ));
        }
        let (text, fields) = at.before_ctor(source)?;
        let mut arms = Term::default();
        for r in routes {
            let p = r.alone().ok_or_else(lossy)?;
            arms.push(format!("\n    | {} r -> {a} {{ ", at.ctor_name(After, p)?));
            for (k, f) in fields.iter().enumerate() {
                let name = at.field_name(Before, *f)?;
                if k > 0 {
                    arms.push(", ");
                }
                if let Some(v) = r.fixed(*f) {
                    arms.push(format!("{name}: "));
                    arms.append(fixed_text(at, v)?);
                    continue;
                }
                let g = r.carries(*f).ok_or_else(lossy)?;
                arms.push(format!("{name}: r.{}", at.field_name(After, g)?));
            }
            arms.push(" }");
        }
        let names: Vec<&str> = (products.iter())
            .map(|&p| at.ctor_name(After, p))
            .collect::<R<_>>()?;
        let mut op = Term::from("merge constructor ");
        op.append(typed);
        op.push(format!(".({}) into ", names.join(" | ")));
        op.append(text);
        op.push("\n  by match");
        op.append(arms);
        Ok(op)
    }

    /// Returns the split undoing the merge of `image`, without its restored arms.
    fn merge_back(&self, at: &Inverting, image: &Image, typed: Term) -> R<Term> {
        let c = first(image.products(), image.op(), "product")?;
        let m = at.ctor_name(After, c)?;
        let lossy = || {
            vec![Diag::new(
                self.span,
                format!("the merge into `{m}` computes or drops fields, so it has no inverse"),
            )]
        };
        let (disc, _) = image.tag().ok_or_else(lossy)?;
        let others: Vec<&str> = (at.ctor(After, c)?.fields.iter().flatten())
            .filter(|&&g| g != disc)
            .map(|&g| at.field_name(After, g))
            .collect::<R<_>>()?;
        let mut arms = Term::default();
        let mut products = Term::default();
        for (k, &s) in image.named().iter().enumerate() {
            let (text, fields) = at.before_ctor(s)?;
            if k > 0 {
                products.push(" | ");
            }
            products.append(text);
            let mut given = Vec::new();
            for f in &fields {
                let mut from = image.routes().iter().filter(|r| r.source() == s);
                let g = from
                    .find_map(|r| r.alone().and(r.carries(*f)))
                    .ok_or_else(lossy)?;
                given.push(format!(
                    "{}: {}",
                    at.field_name(Before, *f)?,
                    at.field_name(After, g)?
                ));
            }
            arms.push(format!("\n    | {m} {{ {}: ", at.field_name(After, disc)?));
            arms.append(image.tag_of(s).ok_or_else(lossy)?.clone());
            for f in &others {
                arms.push(format!(", {f}"));
            }
            arms.push(format!(
                " }} -> {} {{ {} }}",
                at.ctor_name(Before, s)?,
                given.join(", ")
            ));
        }
        let mut op = Term::from("split constructor ");
        op.append(typed);
        op.push(format!(".{m} into "));
        op.append(products);
        op.push("\n  by match");
        op.append(arms);
        Ok(op)
    }

    /// Returns the step that puts constructors `ctors` of type `t` back each at its place in the
    /// source before the operator.
    fn placed_back(&self, at: &Inverting, t: u64, ctors: &[u64]) -> R<Inverse> {
        let schema = at
            .before()
            .schema()
            .map_err(|_| vec![Diag::new(self.span, "the log does not replay")])?;
        let ids = schema.ids();
        let missing = || vec![Diag::new(self.span, "the log does not hold the type")];
        let def = ids.type_of(cat_type(t)).ok_or_else(missing)?;
        Ok(Inverse::PlaceCtors {
            ty: t,
            order: (schema.ty(def).ctor_refs())
                .filter_map(|c| ids.ctor_id(c))
                .map(CatCtorId::raw)
                .collect(),
            placed: (ctors.iter())
                .filter(|&&c| ids.ctor_of(cat_ctor(c)).is_some())
                .copied()
                .collect(),
            of: at.of(),
        })
    }

    /// Returns each check over some of constructors `sources` of type `t`, by id, with its text
    /// in the source before the operator.
    fn carried_checks_back(&self, at: &Inverting, t: u64, sources: &[u64]) -> R<Vec<(u64, Term)>> {
        let schema = at
            .before()
            .schema()
            .map_err(|_| vec![Diag::new(self.span, "the log does not replay")])?;
        let ids = schema.ids();
        let Some(def) = ids.type_of(cat_type(t)) else {
            return self.err("the log does not hold the type");
        };
        let src_ix: Vec<u32> = (sources.iter())
            .filter_map(|&c| ids.ctor_of(cat_ctor(c)).map(CtorRef::index))
            .collect();
        let rels: Vec<RelId> = Self::relations_of(&schema, def)
            .into_iter()
            .map(|NamedRelation { rel: r, .. }| r)
            .collect();
        let mut out = Vec::new();
        for (k, chk) in schema.check_defs() {
            let over = rels.contains(&chk.relation)
                && chk
                    .scope
                    .named()
                    .is_some_and(|cs| cs.iter().any(|c| src_ix.contains(c)));
            if !over {
                continue;
            }
            let Some(id) = ids.check_id(k) else {
                return self.err("the log does not hold the check the operator rewrites");
            };
            out.push((id.raw(), at.decl(chk.file.get() as usize)?));
        }
        Ok(out)
    }

    /// Returns the inverse of `move field path to to`, moving a field of constructor `path.ctor`
    /// up, or with `sel` the header field down to the constructors of `sel`.
    pub(super) fn move_inverse(
        &self,
        at: &Inverting,
        moved: u64,
        path: &ast::FieldPath,
        sel: Option<&CtorSel>,
    ) -> R<Vec<Inverse>> {
        let (before, after) = (at.before(), at.after());
        let m = at.module_of(&path.ty);
        let t = &path.ty.name.text;
        let f = &path.field.text;
        let ty = type_spelled(before, &m, t);
        let mut op = Term::from("move field ");
        op.append(ty.clone());
        op.push(".");
        match (&path.ctor, sel) {
            (Some(c), None) => {
                let mut field = Term::default();
                field.push_name(f, Space::Field, after.field_key_id(&m, t, None, f));
                op.append(field);
                op.push(" to ");
                op.append(ty);
                op.push(".");
                op.append(ctor_spelled(before, &m, t, &c.text));
                let mut out =
                    at.restructure(&path.ty, op, Vec::new(), Undo::Written, Vec::new())?;
                out.push(at.reorder(moved));
                Ok(out)
            }
            (None, Some(sel)) => {
                let names: Vec<String> = sel.idents().iter().map(|x| x.text.clone()).collect();
                let first = &names[0];
                let header = before.field_key_id(&m, t, None, f);
                let holder = names
                    .iter()
                    .find(|c| after.field_key_id(&m, t, Some(c), f) == header)
                    .unwrap_or(first);
                let mut field = Term::default();
                field.push_name(f, Space::Field, header);
                op.append(ctor_spelled(after, &m, t, holder));
                op.push(".");
                op.append(field);
                op.push(" to ");
                op.append(ty);
                let schema = before
                    .schema()
                    .map_err(|_| vec![Diag::new(self.span, "the log does not replay")])?;
                let def = self.type_id(&schema, &path.ty)?;
                if schema.ty(def).ctors().len() > names.len() {
                    let key = self.named_now(after, &m, t, Some(first), f);
                    let id = after.field_key_id(&m, t, Some(first), f);
                    let fill = self.fill_for(at.fills(), after, id, at.of(), || {
                        self.move_down_unfilled(before, after, &m, t, &names, path, &key)
                    });
                    let fill = match fill {
                        Ok(fill) => fill,
                        Err(unfilled) => return Ok(unfilled),
                    };
                    op.push(" fill ");
                    op.push(fill);
                }
                let from = names
                    .iter()
                    .map(|c| after.ctor_key_id(&m, t, c))
                    .collect::<Option<Vec<u64>>>()
                    .ok_or_else(|| {
                        vec![Diag::new(
                            self.span,
                            "the log does not hold the constructor",
                        )]
                    })?;
                let mut out =
                    at.restructure(&path.ty, op, Vec::new(), Undo::UpFrom(from), Vec::new())?;
                out.push(at.reorder(moved));
                Ok(out)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Returns the objects whose drop by a later migration refuses the revert of moving header
    /// field `path` of type `t` of module `m` down to constructors `names`, given no fill: the
    /// type and each of its constructors, with the refusal naming the fill `key` it needs.
    fn move_down_unfilled(
        &self,
        before: &Source,
        after: &Source,
        m: &str,
        t: &str,
        names: &[String],
        path: &ast::FieldPath,
        key: &str,
    ) -> (Vec<u64>, String) {
        let moved: Vec<Option<u64>> = names.iter().map(|c| after.ctor_key_id(m, t, c)).collect();
        let ty = before.field_owner(m, t, None);
        let mut others: Vec<(u64, &str)> = self
            .src
            .ids
            .iter()
            .filter(|(k, id)| {
                k.kind() == KeyKind::Ctor
                    && Some(k.owner()) == ty.as_ref()
                    && !moved.contains(&Some(**id))
            })
            .filter_map(|(k, id)| Some((*id, k.name()?)))
            .collect();
        others.sort_unstable();
        let arms: Vec<String> = others
            .iter()
            .map(|(_, name)| {
                let bound = name.to_lowercase().chars().next().unwrap_or('x');
                format!("{name} {bound} -> e")
            })
            .collect();
        let why = format!(
            "the inverse of moving `{}` down needs a fill: `fill {key} = match | {}`",
            field::path_text(path),
            arms.join(" | ")
        );
        let ty = match ty {
            Some(Owner::Object(_, id)) => Some(id),
            _ => None,
        };
        let owner = (ty.into_iter())
            .chain(moved.into_iter().flatten())
            .chain(others.iter().map(|(id, _)| *id))
            .collect();
        (owner, why)
    }

    /// Returns the inverse of adding a constructor to type `ty`: removing it, and setting the type
    /// back to a record of its fields when it was one.
    pub(super) fn added_ctor_inverse(&self, at: &Inverting, ty: u64) -> R<Vec<Inverse>> {
        let (before, after) = (at.before_m(), at.after_m());
        let was = before.ctors_of(ty);
        let Some(ctor) = after.ctors_of(ty).into_iter().find(|c| !was.contains(c)) else {
            return self.err("the log does not hold the object the operator adds");
        };
        let record = matches!(
            before.types.get(&ty).map(|t| &t.body),
            Some(TypeBody::Record { .. })
        )
        .then(|| before.fields_of(ty));
        Ok(vec![Inverse::Unadd {
            ctor,
            record,
            of: at.of(),
        }])
    }

    /// Returns the inverse of removing constructor `ctor` of type `ty`: adding it back after the
    /// constructors before it, with its sets, arms, clauses, the checks it narrowed, defaults and
    /// write states.
    pub(super) fn removed_ctor_inverse(
        &self,
        at: &Inverting,
        ty: u64,
        ctor: u64,
    ) -> R<Vec<Inverse>> {
        let before = at.before();
        let q = at.type_qname(ty)?;
        let (m, t) = (at.module_of(&q), q.name.text.clone());
        let missing = || {
            vec![Diag::new(
                self.span,
                "the log does not hold the removed constructor",
            )]
        };
        let name = at
            .before_m()
            .ctors
            .get(&ctor)
            .ok_or_else(missing)?
            .name
            .clone();
        let i = before.find("type", &m, &t).ok_or_else(missing)?;
        let Some(Decl::Type(td)) = before.parsed(i) else {
            return Err(missing().into());
        };
        let ctors = text::ctor_extents(&before.decls[i].text, header(&m).len(), &td);
        let k = ctors
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(missing)?;
        let text = at.decl_range(i, ctors[k].at.start..ctors[k].end)?;
        let schema = before
            .schema()
            .map_err(|_| vec![Diag::new(self.span, "the log does not replay")])?;
        let def = self.type_id(&schema, &q)?;
        let after: Vec<u64> = ctors[..k]
            .iter()
            .rev()
            .filter_map(|CtorExtent { name: n, .. }| {
                let c = schema.ty(def).ctor_named(n)?;
                schema.ids().ctor_id(c).map(CatCtorId::raw)
            })
            .collect();
        let c = schema.ty(def).ctor_index(&name).ok_or_else(missing)?;
        let mut joins = Vec::new();
        for NamedRelation { rel, .. } in Self::relations_of(&schema, def) {
            for s in &schema.relation(rel).sets {
                if s.ctors.contains(&c) {
                    joins.extend(schema.ids().set_id(rel, &s.name).map(CatSetId::raw));
                }
            }
        }
        let arms = self.removed_arms(at, &schema, def, c)?;
        let mut out = vec![Inverse::Readd {
            ty,
            ctor,
            name,
            text,
            after,
            joins,
            arms,
            of: at.of(),
        }];
        let (drops, restores) = at.clauses_back(&m, &t)?;
        let fields = at.before_m().ctors[&ctor]
            .fields
            .clone()
            .unwrap_or_default();
        let adds = at.defaults_back(None, &fields)?;
        let checks = self.carried_checks_back(at, ty, &[ctor])?;
        if !drops.is_empty() || !adds.is_empty() || !checks.is_empty() {
            out.push(Inverse::Restructure {
                drops,
                op: Term::default(),
                arms: Vec::new(),
                adds,
                how: Undo::Written,
                checks,
                of: at.of(),
            });
        }
        out.extend(restores);
        out.push(at.states_back(|s| match s {
            StateKey::Relation(_, c) | StateKey::Value(c) => c == ctor,
        }));
        Ok(out)
    }

    /// Returns, for each match over type `def` of each constraint of the source before the
    /// operator that holds arms over constructor `c` of `def`, the constraint's id, the position
    /// of the match among those over `def` in it, the constructor of the arm before the first
    /// over `c`, and its arms over `c`.
    fn removed_arms(
        &self,
        at: &Inverting,
        schema: &Schema,
        def: TypeId,
        c: u32,
    ) -> R<Vec<PlacedArms>> {
        let before = at.before();
        let refs = check::schema_refs(schema);
        let id_of = |k: u32| {
            let r = schema.ty(def).ctor_refs().nth(k as usize)?;
            schema.ids().ctor_id(r).map(CatCtorId::raw)
        };
        let mut out = Vec::new();
        for (k, chk) in schema.constraint_defs() {
            let j = chk.file.get() as usize;
            let Some(d @ Decl::Constraint(_)) = before.parsed(j) else {
                continue;
            };
            let jh = header(&before.decls[j].module).len();
            let matches = refs.iter().filter(|FileRef { file: f, to: r, .. }| {
                f.get() as usize == j && matches!(r, Ref::Match(x) if over(schema, x, def))
            });
            for (n, FileRef { span, .. }) in matches.enumerate() {
                let mut texts = Vec::new();
                let mut prev = None;
                let mut beside = None;
                for a in text::match_arms(&d, *span).unwrap_or_default() {
                    let named = arm_ctor(&refs, j, def, &a);
                    if named == Some(c) {
                        if texts.is_empty() {
                            beside = prev.and_then(id_of);
                        }
                        let start = a.patterns[0].span.start as usize - jh;
                        let end = a.body.span.end as usize - jh;
                        texts.push(at.decl_range(j, start..end)?);
                    } else if named.is_some() {
                        prev = named;
                    }
                }
                if texts.is_empty() {
                    continue;
                }
                let Some(id) = schema.ids().constraint_id(k) else {
                    return self.err("the log does not hold the constraint the operator rewrites");
                };
                out.push(PlacedArms {
                    constraint: id.raw(),
                    nth: n,
                    beside,
                    arms: texts,
                });
            }
        }
        Ok(out)
    }
}

/// Returns the position among the constructors of type `def` of the constructor the pattern of
/// arm `a` of declaration `j` names, as `refs` resolve it.
fn arm_ctor(refs: &[FileRef], j: usize, def: TypeId, a: &ast::Arm) -> Option<u32> {
    let ast::PatternKind::Ctor { path, ctor, .. } = &a.patterns.first()?.kind else {
        return None;
    };
    let name = ctor.as_ref().unwrap_or(&path.name).span;
    refs.iter().find_map(
        |FileRef {
             file: g,
             span: s,
             to: x,
         }| match x {
            Ref::Ctor(d, c) if g.get() as usize == j && *s == name && *d == def => Some(*c),
            _ => None,
        },
    )
}

/// Returns whether a match over a value of type `ty` is over type `def`.
fn over(schema: &Schema, ty: &Ty, def: TypeId) -> bool {
    match ty {
        Ty::Data { def: d, .. } => *d == def,
        Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } => schema.relation(*rel).elem_def == def,
        _ => false,
    }
}

/// Returns the unnest undoing the nest of `image`, without its restored arms, and each value
/// constructor it brings up with the name of the source it was, naming in each arm of `arms`
/// that value constructor in place of the source.
fn nest_back(
    at: &Inverting,
    image: &Image,
    typed: Term,
    arms: &mut [(Obj, Term)],
) -> R<(Term, Vec<(u64, String)>)> {
    let mut products = Vec::new();
    for &s in image.named() {
        let Some(v) = image.held(s) else {
            return Err(Failed::Broken(fault(format!(
                "the image of a nest holds no value constructor of source {s}"
            ))));
        };
        for (_, a) in arms.iter_mut() {
            *a = std::mem::take(a).aliased(Space::Shared, s, v);
        }
        products.push((v, at.ctor_name(Before, s)?.to_string()));
    }
    let mut op = Term::from("unnest constructor ");
    op.append(typed);
    op.push(format!(
        ".{}",
        at.ctor_name(After, first(image.products(), image.op(), "product")?)?
    ));
    Ok((op, products))
}

/// Returns the nest undoing the unnest of `image`, without its restored arms.
fn unnest_back(at: &Inverting, image: &Image, typed: Term) -> R<Term> {
    let (text, _) = at.before_ctor(first(image.sources(), image.op(), "source")?)?;
    let names: Vec<&str> = (image.products().iter())
        .map(|&p| at.ctor_name(After, p))
        .collect::<R<_>>()?;
    let mut op = Term::from("nest constructor ");
    op.append(typed);
    op.push(format!(".({}) into ", names.join(" | ")));
    op.append(text);
    Ok(op)
}

/// Returns the text of value `v`, which a routing pattern fixes a field to.
fn fixed_text(at: &Inverting, v: &Fixed) -> R<Term> {
    let mut out = at.op_text(v.at().range())?;
    if let Some(fs) = v.fields() {
        out.push(" {");
        for (k, f) in fs.iter().enumerate() {
            let sep = if k > 0 { "," } else { "" };
            out.push(format!("{sep} "));
            out.append(at.op_text(f.span.range())?);
            out.push(": ");
            out.append(fixed_text(at, &f.value)?);
        }
        out.push(" }");
    }
    Ok(out)
}

/// Arms of a constructor an inverse puts back in a match of a constraint.
#[derive(Clone, Debug)]
pub(in crate::evolve) struct PlacedArms {
    pub(in crate::evolve) constraint: u64,
    /// The match's position among those over the type in the constraint.
    pub(in crate::evolve) nth: usize,
    /// The constructor of the arm they follow, `None` for first.
    pub(in crate::evolve) beside: Option<u64>,
    pub(in crate::evolve) arms: Vec<Term>,
}

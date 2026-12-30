use super::field::{Applied, Filling};
use super::op::{Fail, Res, Resolving, broken, refuse, refuse_at};
use super::revert::{How, Undone};
use super::run::Run;
use super::*;
use crate::ast::{self, Fill};
use crate::check::{self, Ref};
use crate::elab::FileRef;
use crate::evolve::ids::QualifiedName;
use crate::evolve::model::inverse::{DeclOf, Late as Gone, PlacedArms, Term, UNHELD, Undo};
use crate::evolve::{Resolved, ResolvedField};
use crate::parse::{Options, parse_schema};
use crate::schema::KeyKind;
use crate::span::FileId;

/// The parts of a structural inverse.
pub(super) struct Restructuring {
    /// The uniques and indexes it drops first.
    pub(super) drops: Vec<u64>,
    pub(super) op: Term,
    /// The operators that add their replacements.
    pub(super) adds: Term,
    /// How it applies its operator.
    pub(super) how: Undo,
    /// The text each check takes.
    pub(super) checks: Vec<(u64, Term)>,
}

/// A constructor put back into type `ty`.
pub(super) struct Readded {
    pub(super) ty: u64,
    /// The id it held.
    pub(super) ctor: u64,
    pub(super) name: String,
    pub(super) text: String,
    /// The constructors it goes after the first held one of, else first.
    pub(super) after: Vec<u64>,
    /// The sets it is a member of.
    pub(super) joins: Vec<u64>,
    /// Its arms in each constraint.
    pub(super) arms: Vec<PlacedArms>,
}

/// Arms put back into a match of declaration `item`: at byte `at` of its printed text, ahead of the
/// match's other arms when `first`.
struct ArmPlace {
    item: Item,
    at: usize,
    first: bool,
    texts: Vec<Term>,
}

impl Model {
    /// Apply a structural inverse: drop its uniques and indexes, apply its operator as `how`
    /// says, setting its checks within that step, then rename an unnest's constructors back and
    /// apply the operators that add the replacements.
    pub(super) fn restructure(
        &mut self,
        run: &mut Run,
        parts: Restructuring,
        of: &str,
        gone: &Gone,
        undone: &mut Undone,
    ) -> Res<()> {
        let Restructuring { drops, how, .. } = parts;
        let text = self.spell_copies(&parts.op, of, gone)?;
        let adds = self.spell_copies(&parts.adds, of, gone)?;
        let mut set = Vec::new();
        for (c, t) in parts.checks {
            let Some(item) = self.decl_of(DeclOf::Object(KeyKind::Constraint, c)) else {
                return broken(UNHELD);
            };
            set.push((item, self.spell(&t, of, gone)?));
        }
        let mut from = Vec::new();
        let mut renames = None;
        match &how {
            Undo::UpFrom(ctors) => {
                for &c in ctors {
                    if !self.ctors.contains_key(&c) {
                        return broken(UNHELD);
                    }
                    from.push(c);
                }
            }
            Undo::Unnest(ty, products) => {
                let Some(QualifiedName { module, name: t }) =
                    self.spelled_obj(Space::Shared.obj(*ty))
                else {
                    return broken(UNHELD);
                };
                let mut moved = Vec::new();
                for (c, was) in products {
                    let Some(n) = self.ctors.get(c).map(|x| x.name.clone()) else {
                        return broken(UNHELD);
                    };
                    if n != *was {
                        moved.push((n, was.clone()));
                    }
                }
                let now: BTreeSet<String> = self
                    .named_keys()
                    .keys()
                    .filter_map(|k| k.name().map(str::to_string))
                    .collect();
                let taken: BTreeSet<&str> = now
                    .iter()
                    .map(String::as_str)
                    .chain(moved.iter().map(|(_, w)| w.as_str()))
                    .collect();
                let mut through: Vec<String> = Vec::new();
                for (n, _) in &moved {
                    let fresh = (1..)
                        .map(|k| format!("{n}{k}"))
                        .find(|x| !taken.contains(x.as_str()) && !through.contains(x))
                        .expect("an unused name");
                    through.push(fresh);
                }
                let mut text = String::new();
                for ((n, _), x) in moved.iter().zip(&through) {
                    text.push_str(&format!("rename constructor {t}.{n} to {x}\n"));
                }
                for ((_, was), x) in moved.iter().zip(&through) {
                    text.push_str(&format!("rename constructor {t}.{x} to {was}\n"));
                }
                renames = (!text.is_empty()).then_some((module, text));
            }
            Undo::Written | Undo::Derived => {}
        }
        if !drops.is_empty() {
            for id in drops {
                // One added over the rows of a kept unique is that one.
                if !self.drop_index_id(id) && self.kept.is_empty() {
                    return broken(UNHELD);
                }
            }
            self.settle_ids(run);
            undone.unmapped(self);
        }
        let how = match how {
            Undo::Written | Undo::Unnest(..) => How::Written,
            Undo::Derived => How::Derived,
            Undo::UpFrom(_) => How::UpFrom(&from),
        };
        if !text.text.is_empty() {
            self.undo_ops(run, run.module(), text, how, &set, undone)?;
        } else if !set.is_empty() {
            for (item, check) in &set {
                self.redeclare(*item, check)?;
            }
            self.settle_ids(run);
            undone.unmapped(self);
        }
        if let Some((module, text)) = renames {
            self.undo_ops(run, &module, text.into(), How::Written, &[], undone)?;
        }
        if !adds.text.is_empty() {
            self.undo_ops(run, run.module(), adds, How::Written, &[], undone)?;
        }
        Ok(())
    }

    /// Drop the unique or index of id `id`. Returns false when no relation variable holds it.
    pub(super) fn drop_index_id(&mut self, id: u64) -> bool {
        let holds = |_, r: &RelM| r.holds_index(id);
        (self.relations.where_mut(holds)).any(|(_, r)| r.remove_index_id(id))
    }

    /// Remove constructor `ctor` with its arms as the inverse of adding it, then, with `record`,
    /// set its type, when a sum of one constructor named after it, to a record of its fields,
    /// those of `record` first in that order.
    pub(super) fn unadd(&mut self, run: &mut Run, ctor: u64, record: Option<Vec<u64>>) -> Res<()> {
        let Some(t) = self.ctors.get(&ctor).map(|c| c.ty) else {
            return broken(UNHELD);
        };
        self.remove_ctor(run, t, ctor, true)?;
        let Some(order) = record else {
            return Ok(());
        };
        let tname = self.types[&t].name.clone();
        let one = match &self.types[&t].body {
            TypeBody::Ctors(cs) if cs.len() == 1 && self.ctors[&cs[0]].name == tname => cs[0],
            _ => return Ok(()),
        };
        let header = self
            .types
            .get_mut(&t)
            .expect("the type")
            .header
            .take()
            .unwrap_or_default();
        for f in &header {
            self.fields.get_mut(f).expect("a header field").owner = one;
        }
        let own = self.ctors[&one].fields.clone().unwrap_or_default();
        let mut all: Vec<u64> = header.into_iter().chain(own).collect();
        all.sort_by_key(|f| order.iter().position(|x| x == f).unwrap_or(usize::MAX));
        self.ctors.get_mut(&one).expect("the constructor").fields = Some(all);
        self.types.get_mut(&t).expect("the type").body = TypeBody::Record { ctor: one };
        if !self.unlifted.contains(&Item::Type(t)) {
            self.unlifted.push(Item::Type(t));
        }
        self.settle_ids(run);
        Ok(())
    }

    pub(super) fn readd(
        &mut self,
        run: &mut Run,
        readded: Readded,
        of: &str,
        gone: &Gone,
    ) -> Res<()> {
        let Readded {
            ty,
            ctor,
            name,
            text,
            after,
            joins,
            arms,
        } = readded;
        if !self.types.contains_key(&ty) {
            return broken(UNHELD);
        }
        let after = after
            .into_iter()
            .find(|c| self.ctors.get(c).is_some_and(|m| m.ty == ty));
        let mut sets = Vec::new();
        for s in joins {
            if !self.sets.contains_key(&s) {
                return broken(UNHELD);
            }
            sets.push(s);
        }
        let placed = self.arm_places(run, ty, arms, of)?;
        let c = self.fresh(Space::Shared);
        let (cname, fields) = ctor_parts(&text).ok_or(Fail::Broken(
            "a constructor put back whose text does not parse".into(),
        ))?;
        let mut held = None;
        if let Some(fs) = fields {
            let mut ids = Vec::new();
            for FieldText {
                name: fname,
                ty: fty,
                action,
            } in fs
            {
                let id = self.fresh(Space::Field);
                self.fields.insert(
                    id,
                    FieldM {
                        owner: c,
                        name: fname,
                        ty: Term::text(&fty),
                        action: action.map(|a| Term::text(&a)),
                    },
                );
                ids.push(id);
            }
            held = Some(ids);
        }
        self.ctors.insert(
            c,
            CtorM {
                ty,
                name: cname,
                fields: held,
            },
        );
        let body = &mut self.types.get_mut(&ty).expect("the type").body;
        match body {
            TypeBody::Ctors(cs) => {
                let at = after
                    .and_then(|a| cs.iter().position(|x| *x == a))
                    .map_or(0, |k| k + 1);
                cs.insert(at, c);
            }
            TypeBody::Record { ctor: one } => {
                let one = *one;
                *body = if after.is_some() {
                    TypeBody::Ctors(vec![one, c])
                } else {
                    TypeBody::Ctors(vec![c, one])
                };
            }
            TypeBody::New { .. } => return broken("a constructor put back into a newtype"),
        }
        if !self.unlifted.contains(&Item::Type(ty)) {
            self.unlifted.push(Item::Type(ty));
        }
        for s in sets {
            self.sets
                .get_mut(&s)
                .expect("a held set")
                .members
                .push(Term::name(Space::Shared.obj(c), &name));
        }
        let again: inverse::Recreated = BTreeMap::from([(Space::Shared.obj(ctor), c)]);
        self.splice_arms(placed, &again, of, gone)
    }

    /// Returns where each of `arms` goes in the declaration it is of: beside the arm of the
    /// constructor it names, else at the start of its match.
    fn arm_places(
        &mut self,
        run: &mut Run,
        ty: u64,
        arms: Vec<PlacedArms>,
        of: &str,
    ) -> Res<Vec<ArmPlace>> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let def = schema.ids().type_of(cat_type(ty)).expect("a held type");
        let refs = check::schema_refs(schema);
        let mut placed = Vec::new();
        for PlacedArms {
            constraint: c,
            nth: n,
            beside,
            arms: texts,
        } in arms
        {
            let Some(item) = self.decl_of(DeclOf::Object(KeyKind::Constraint, c)) else {
                return broken(UNHELD);
            };
            let beside = match beside {
                Some(b) => match schema.ids().ctor_of(cat_ctor(b)) {
                    Some(r) if r.def() == def => Some(r.index()),
                    Some(_) => {
                        return refuse(format!(
                            "the inverse of `{of}` names a constructor that now belongs to another type"
                        ));
                    }
                    None => return broken(UNHELD),
                },
                None => None,
            };
            let k = self.decl_at(item).expect("a held constraint");
            let file = FileId::at(k);
            let at = refs
                .iter()
                .filter(|FileRef { file: f, to: r, .. }| {
                    *f == file && matches!(r, Ref::Match(x) if over(schema, x, def))
                })
                .nth(n);
            let (Some(FileRef { span: at, .. }), Some(d)) = (at, built.decl(file)) else {
                continue;
            };
            let arms = crate::evolve::text::match_arms(d, *at).unwrap_or_default();
            let place = match beside {
                Some(b) => arms
                    .iter()
                    .find(|a| arm_ctor(&refs, file, def, a) == Some(b))
                    .or(arms.last())
                    .map(|a| (a.body.span.end as usize, false)),
                None => arms
                    .first()
                    .map(|a| (a.patterns[0].span.start as usize, true)),
            };
            if let Some((end, first)) = place {
                let header = format!("module {}\n", self.decls[k].module).len();
                placed.push(ArmPlace {
                    item,
                    at: end - header,
                    first,
                    texts,
                });
            }
        }
        Ok(placed)
    }

    /// Put the arms of `placed` back, each name of `again` naming the object recreated for it. Goes
    /// from the last place of a declaration to its first, so an insertion moves no place ahead.
    fn splice_arms(
        &mut self,
        mut placed: Vec<ArmPlace>,
        again: &inverse::Recreated,
        of: &str,
        gone: &Gone,
    ) -> Res<()> {
        placed.sort_by_key(|p| std::cmp::Reverse(p.at));
        for ArmPlace {
            item,
            at,
            first,
            texts,
        } in placed
        {
            let mut joined = String::new();
            for t in texts {
                let t = self.spell(&t.mapped(again), of, gone)?;
                if first {
                    joined.push_str(&t);
                    joined.push_str("\n  | ");
                } else {
                    joined.push_str("\n  | ");
                    joined.push_str(&t);
                }
            }
            let i = self.decl_at(item).expect("a held constraint");
            let printed = self.print(i);
            let model = self.clone();
            let Some(rest) = self.body_term(item) else {
                return broken("arms put back into a declaration with no body");
            };
            let prefix = printed.len() - rest.print(&model).len();
            rest.splice(&model, at - prefix, &joined)
                .map_err(Fail::Broken)?;
            if !self.unlifted.contains(&item) {
                self.unlifted.push(item);
            }
        }
        Ok(())
    }

    /// Returns the term after the name of the function, aggregate, constraint or check `item`.
    fn body_term(&mut self, item: Item) -> Option<&mut Term> {
        match item {
            Item::Fn(f) | Item::Aggregate(f) => self.functions.get_mut(&f).map(|b| &mut b.rest),
            Item::Constraint(c) | Item::Check(c) => self.denials.get_mut(&c).map(|b| &mut b.rest),
            _ => None,
        }
    }

    /// Set relation variable `r`'s key clause to `text`, its generator included.
    pub(super) fn key_clause(&mut self, r: u64, text: &str) -> Res<()> {
        let src = format!("module m\nrelation k : K\n  {text}");
        let Some(ast::Decl::Relation(rd)) = parse_schema(&src, Options { elisions: true })
            .ok()
            .ok()
            .and_then(|f| f.decls.into_iter().next())
        else {
            return broken("a key clause set back that does not parse");
        };
        let Some(ast::RelationClause::Key(fields, generate)) = rd.clauses.first() else {
            return broken("a key clause set back that is no key");
        };
        let rel = self
            .relations
            .get_mut(&r)
            .expect("a held relation variable");
        let listed = src[..fields[0].span.start as usize]
            .trim_end()
            .ends_with('(');
        if !rel.restore_key(
            fields.iter().map(|f| Term::text(&f.text)).collect(),
            listed,
            generate.as_ref().map(|x| x.text.clone()),
        ) {
            return Ok(());
        }
        if !self.unlifted.contains(&Item::Relation(r)) {
            self.unlifted.push(Item::Relation(r));
        }
        Ok(())
    }

    /// Move field `path` names of each constructor of `from` to the header, the other
    /// constructors taking `fill`, the header field keeping the id of the field of `path`'s
    /// constructor.
    pub(super) fn move_up_from(
        &mut self,
        run: &mut Run,
        path: &ast::FieldPath,
        from: &[u64],
        fill: Option<&Fill>,
    ) -> Res<Applied> {
        let t = Resolving::new(self, run.module()).ty(&path.ty)?;
        let tname = self.types[&t].name.clone();
        if !matches!(self.types[&t].body, TypeBody::Ctors(_)) {
            return refuse_at(
                path.ty.span(),
                format!("record `{tname}` has no header to move a field to or from"),
            );
        }
        let name = path.field.text.clone();
        let mut moved = Vec::new();
        for &c in from {
            let Some(f) = self.field_of(t, Some(c), &name) else {
                return refuse(format!(
                    "`{tname}.{}` has no field `{name}`",
                    self.ctors[&c].name
                ));
            };
            moved.push((c, f));
        }
        let others: Vec<u64> = self
            .ctors_of(t)
            .into_iter()
            .filter(|o| !from.contains(o))
            .collect();
        if let Some(&o) = others
            .iter()
            .find(|&&o| self.field_of(t, Some(o), &name).is_some())
        {
            return refuse(format!(
                "`{tname}.{}` already has a field `{name}`; the header cannot take it",
                self.ctors[&o].name
            ));
        }
        let holder = path
            .ctor
            .as_ref()
            .and_then(|c| self.ctor_named(t, &c.text))
            .and_then(|c| moved.iter().find(|(x, _)| *x == c))
            .or(moved.first())
            .map(|(_, f)| *f)
            .ok_or(Fail::Broken("a move up from no constructor".into()))?;
        let before = self.clone();
        let mut merged = BTreeMap::new();
        for &(c, f) in &moved {
            self.unplace_field(f);
            if self.ctors[&c].fields.as_ref().is_some_and(Vec::is_empty) {
                self.ctors.get_mut(&c).expect("the constructor").fields = None;
            }
            if f != holder {
                self.forget_defaults(&[f]);
                self.fields.remove(&f);
                merged.insert(Space::Field.obj(f), Space::Field.obj(holder));
            }
        }
        self.terms_where(
            &|x| x.objects().any(|o| merged.contains_key(&o)),
            &mut |x| x.remap(&merged),
        );
        self.place_field(t, None, holder);
        let fill_text = if others.is_empty() {
            None
        } else {
            let Some(fill) = fill else {
                return refuse(
                    "a move to the header takes `fill match` with an arm for each constructor that lacks the field",
                );
            };
            if matches!(fill, Fill::Expr(_)) {
                return refuse(
                    "the fill of a move to the header is a `match` whose arms are the constructors that lack the field",
                );
            }
            let built = self.built_for(run)?;
            let (ks, fty) = self.header_target(built.schema(), t, &others, &name)?;
            let filling = Filling {
                t,
                ctors: Some(ks),
                ty: &fty,
                fill,
            };
            Some(self.fill(run, &filling)?.text)
        };
        self.built_for(run)?;
        let maps = before.up_maps(run, t, &moved, holder, &others, fill);
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Move {
                field: holder,
                header: true,
                fill: fill_text,
            }),
            clauses: Vec::new(),
            maps,
        })
    }
}

/// Returns whether type `ty` of `schema` is type `def` or a constructor set of it.
fn over(schema: &crate::schema::Schema, ty: &crate::types::Ty, def: crate::types::TypeId) -> bool {
    (0..schema.ty(def).ctors().len() as u32).any(|c| crate::evolve::text::holds(schema, ty, def, c))
}

/// Returns the constructor of type `def` the first pattern of arm `a` of file `file` names.
fn arm_ctor(
    refs: &[FileRef],
    file: FileId,
    def: crate::types::TypeId,
    a: &ast::Arm,
) -> Option<u32> {
    let ast::PatternKind::Ctor { path, ctor, .. } = &a.patterns.first()?.kind else {
        return None;
    };
    let name = ctor.as_ref().unwrap_or(&path.name).span;
    refs.iter().find_map(
        |FileRef {
             file: f,
             span: s,
             to: r,
         }| match r {
            Ref::Ctor(d, c) if *f == file && *s == name && *d == def => Some(*c),
            _ => None,
        },
    )
}

/// A field of a constructor's text, as written.
struct FieldText {
    name: String,
    ty: String,
    /// Its delete action.
    action: Option<String>,
}

/// Returns the name of constructor text `text`, `C` or `C { f: T, ... }`, and its fields.
fn ctor_parts(text: &str) -> Option<(String, Option<Vec<FieldText>>)> {
    let src = format!("module m\ntype X = {text} | Y");
    let file = parse_schema(&src, Options { elisions: true }).ok().ok()?;
    let ast::Decl::Type(t) = file.decls.first()? else {
        return None;
    };
    let ast::TypeBody::Ctors(cs) = &t.body else {
        return None;
    };
    let c = cs.first()?;
    let fields = c.record.as_ref().map(|fs| {
        fs.iter()
            .map(|f| FieldText {
                name: f.name.text.clone(),
                ty: src[f.ty.span.range()].to_string(),
                action: f
                    .on_delete
                    .as_ref()
                    .map(|a| src[a.span.range()].to_string()),
            })
            .collect()
    });
    Some((c.name.text.clone(), fields))
}

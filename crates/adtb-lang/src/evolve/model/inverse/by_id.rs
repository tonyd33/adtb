use super::*;
use crate::evolve::ids::QualifiedName;
use crate::evolve::model::ClauseM;
use crate::evolve::model::op::{Res, refuse};
use crate::ids::Space;
use crate::schema::KeyKind;

/// A declaration, by the id of the object it declares, a stored view's by its own id.
#[derive(Clone, Copy, Debug)]
pub(in crate::evolve) enum DeclOf {
    Object(KeyKind, u64),
    Store(u64),
}

/// The id each object an inverse created again takes, by the space and id it had.
pub(in crate::evolve) type Recreated = BTreeMap<Obj, u64>;

pub(super) fn again_id(again: &Recreated, space: Space, id: u64) -> u64 {
    again.get(&Obj { space, id }).copied().unwrap_or(id)
}

/// Returns the space and id of each object of `ids`.
pub(in crate::evolve) fn holding(ids: &BTreeMap<ObjectKey, u64>) -> BTreeSet<Obj> {
    ids.iter()
        .map(|(k, &id)| k.kind().space().obj(id))
        .collect()
}

/// Returns each object `before` holds and `after` does not, by its key in `before`, with its id.
pub(super) fn removed(before: &Source, after: &Source) -> Vec<(ObjectKey, u64)> {
    let kept = holding(&after.ids);
    before
        .ids
        .iter()
        .filter(|(k, id)| !kept.contains(&k.kind().space().obj(**id)))
        .map(|(k, &id)| (k.clone(), id))
        .collect()
}

/// Record in `again`, for each object of `removed` that `now` holds again under an id `held`
/// lacks and `again` gives no other object, the id it takes: the id `now` gives its key with every
/// id of the key that `again` maps replaced.
pub(in crate::evolve) fn recreate(
    again: &mut Recreated,
    removed: &[(ObjectKey, u64)],
    held: &BTreeSet<Obj>,
    now: &BTreeMap<ObjectKey, u64>,
) {
    loop {
        let mut more = false;
        for (key, old) in removed {
            let space = key.kind().space();
            if again.contains_key(&Obj { space, id: *old }) {
                continue;
            }
            let k = key.mapped(|s, id| again_id(again, s, id));
            if let Some(&id) = now.get(&k)
                && !held.contains(&Obj { space, id })
                && !again
                    .iter()
                    .any(|(&Obj { space: s, .. }, &x)| s == space && x == id)
            {
                again.insert(Obj { space, id: *old }, id);
                more = true;
            }
        }
        if !more {
            return;
        }
    }
}

impl Source {
    /// Returns the module and name of the type relation `r` of module `m` is declared over, a
    /// type written unqualified being of module `m`.
    pub(in crate::evolve) fn relation_type(&self, m: &str, r: &str) -> Option<QualifiedName> {
        let Some(Decl::Relation(rd)) = self.parsed(self.find("relation", m, r)?) else {
            return None;
        };
        let ast::TypeKind::Named { name, .. } = rd.ty.kind else {
            return None;
        };
        let module = name.module.map_or_else(|| m.to_string(), |x| x.text);
        Some(QualifiedName {
            module,
            name: name.name.text,
        })
    }
}

impl Inverse {
    /// Take each id an earlier step of the revert created again to the id `again` maps it to.
    pub(in crate::evolve) fn remap(&mut self, again: &Recreated) {
        if let Inverse::Replay {
            texts, again: own, ..
        } = self
        {
            let mut every = again.clone();
            for (&k, &v) in own.iter() {
                every.insert(k, again_id(again, k.space, v));
            }
            for t in texts {
                *t = std::mem::take(t).mapped(&every);
            }
            *own = every;
        }
        for part in self.parts() {
            match part {
                Part::Id { space, id, .. } => *id = again_id(again, space, *id),
                Part::Text(t) => *t = std::mem::take(t).mapped(again),
                Part::Privilege(p) => {
                    *p = p
                        .mapped(&mut |kind, x| Some(again_id(again, kind.key_kind().space(), x)))
                        .expect("a map of ids drops no id");
                }
            }
        }
    }

    /// Returns each object the step names by id that it needs the model to hold, in the order the
    /// gate asks for them.
    pub(super) fn named(&mut self) -> Vec<Obj> {
        let mut out = Vec::new();
        for part in self.parts() {
            match part {
                Part::Id {
                    space,
                    id,
                    asked: true,
                } => out.push(space.obj(*id)),
                Part::Privilege(p) => {
                    out.extend((p.named().into_iter()).map(|(k, x)| k.key_kind().space().obj(x)));
                }
                Part::Id { .. } | Part::Text(_) => {}
            }
        }
        out
    }

    /// Returns each id the step holds, with its space and whether the gate asks for it, and each
    /// text and privilege, whose names hold ids; nothing of an [`Inverse::Replay`].
    fn parts(&mut self) -> Vec<Part<'_>> {
        let (shared, field) = (Space::Shared, Space::Field);
        let mut out = Vec::new();
        match self {
            Inverse::Rename { object, .. } => out.push(asked(object.space, &mut object.id)),
            Inverse::Mark { rule, .. } => out.push(asked(rule.space, &mut rule.id)),
            Inverse::DropSet { set } => out.push(asked(Space::Set, set)),
            Inverse::AddSet {
                relation, members, ..
            } => {
                out.push(asked(shared, relation));
                out.extend(members.iter_mut().map(|x| asked(shared, x)));
            }
            Inverse::States { states } => {
                for (s, _) in states {
                    out.extend(s.relation.iter_mut().map(|x| asked(shared, x)));
                    out.push(asked(shared, &mut s.ctor));
                }
            }
            Inverse::Grants { back } => {
                out.extend(
                    back.iter_mut()
                        .map(|h| Part::Privilege(&mut h.grant.privilege)),
                );
            }
            Inverse::Restructure {
                drops,
                op,
                arms,
                adds,
                how,
                checks,
            } => {
                for (c, t) in checks {
                    out.extend([asked(Space::Constraint, c), Part::Text(t)]);
                }
                match how {
                    Undo::UpFrom(cs) => out.extend(cs.iter_mut().map(|x| asked(shared, x))),
                    Undo::Unnest(ty, products) => {
                        out.push(asked(shared, ty));
                        out.extend(products.iter_mut().map(|(c, _)| asked(shared, c)));
                    }
                    Undo::Written | Undo::Derived => {}
                }
                out.extend(drops.iter_mut().map(|x| asked(Space::Index, x)));
                for (o, t) in arms {
                    out.extend([free(o.space, &mut o.id), Part::Text(t)]);
                }
                out.extend([Part::Text(op), Part::Text(adds)]);
            }
            Inverse::Unfilled { owner, .. } => {
                out.extend(owner.iter_mut().map(|x| asked(shared, x)));
            }
            Inverse::Unadd { ctor, record } => {
                out.push(asked(shared, ctor));
                out.extend(record.iter_mut().flatten().map(|x| free(field, x)));
            }
            Inverse::Readd {
                ty,
                ctor,
                text,
                after,
                joins,
                arms,
                ..
            } => {
                out.extend([asked(shared, ty), free(shared, ctor), Part::Text(text)]);
                out.extend(after.iter_mut().map(|x| free(shared, x)));
                out.extend(joins.iter_mut().map(|x| asked(Space::Set, x)));
                for a in arms {
                    out.push(asked(Space::Constraint, &mut a.constraint));
                    out.extend(a.beside.iter_mut().map(|x| asked(shared, x)));
                    out.extend(a.arms.iter_mut().map(Part::Text));
                }
            }
            Inverse::RestoreIndex { index, text, .. } => {
                out.extend([asked(Space::Index, index), Part::Text(text)]);
            }
            Inverse::Apply { text }
            | Inverse::Restore { text, .. }
            | Inverse::RestoreRelation { text, .. } => {
                out.push(Part::Text(text));
            }
            Inverse::Redeclare { decl, text } => {
                out.push(match decl {
                    DeclOf::Object(kind, id) => asked(kind.space(), id),
                    DeclOf::Store(v) => asked(shared, v),
                });
                out.extend(text.iter_mut().map(Part::Text));
            }
            Inverse::Module { decls, .. } => {
                out.extend(decls.iter_mut().map(|d| Part::Text(&mut d.text)));
            }
            Inverse::KeyClause { relation, text } => {
                out.extend([asked(shared, relation), Part::Text(text)]);
            }
            Inverse::Reorder { ty, ctor, order } => {
                out.extend(ctor.iter_mut().map(|x| asked(shared, x)));
                out.extend(order.iter_mut().map(|x| asked(field, x)));
                out.push(asked(shared, ty));
            }
            Inverse::PlaceCtors { ty, order, placed } => {
                out.push(asked(shared, ty));
                out.extend(order.iter_mut().chain(placed).map(|x| free(shared, x)));
            }
            Inverse::Replay { .. } => {}
        }
        out
    }
}

/// What a step of an inverse holds ids in.
enum Part<'a> {
    Id {
        space: Space,
        id: &'a mut u64,
        asked: bool,
    },
    Text(&'a mut Term),
    Privilege(&'a mut Granted),
}

/// Returns an id of `space` the step needs the model to hold.
fn asked(space: Space, id: &mut u64) -> Part<'_> {
    Part::Id {
        space,
        id,
        asked: true,
    }
}

/// Returns an id of `space` of an object that may be gone.
fn free(space: Space, id: &mut u64) -> Part<'_> {
    Part::Id {
        space,
        id,
        asked: false,
    }
}

impl Inverse {
    /// Remove each check, arm and set membership of an object of `gone` that the step restores
    /// beside its own objects.
    pub(super) fn shed(&mut self, gone: &BTreeSet<Obj>) {
        let kept = |id| !gone.contains(&Space::Constraint.obj(id));
        match self {
            Inverse::Restructure { checks, arms, .. } => {
                checks.retain(|c| kept(c.0));
                arms.retain(|(o, _)| !gone.contains(o));
            }
            Inverse::Readd { joins, arms, .. } => {
                joins.retain(|&s| !gone.contains(&Space::Set.obj(s)));
                arms.retain(|a| kept(a.constraint));
            }
            _ => {}
        }
    }
}

impl Model {
    /// Refuse step `inv` of a revert, which undoes operator text `of`, when it names by id an
    /// object the model lacks and `late`, the source after the reverted migration, holds.
    pub(in crate::evolve::model) fn gate(
        &self,
        inv: &mut Inverse,
        of: &str,
        late: &Late,
    ) -> Res<()> {
        match (inv.named().into_iter())
            .filter(|&o| !self.holds(o))
            .find_map(|o| late.get(&o))
        {
            Some(&kind) => refuse(dropped(of, word(kind))),
            None => Ok(()),
        }
    }

    pub(in crate::evolve::model) fn holds(&self, obj: Obj) -> bool {
        let Obj { space, id } = obj;
        let clauses = || self.relations.values().flat_map(|r| &r.clauses);
        match space {
            Space::Shared => {
                self.types.contains_key(&id)
                    || self.ctors.contains_key(&id)
                    || self.relations.contains_key(&id)
                    || self.stores.contains_key(&id)
            }
            Space::Set => self.sets.contains_key(&id),
            Space::Field => self.fields.contains_key(&id),
            Space::Function => self.functions.contains_key(&id),
            Space::Constraint => self.denials.contains_key(&id),
            Space::Index => self.relations.values().any(|r| {
                r.implied.values().any(|&x| x == id)
                    || r.holds_index(id)
                    || r.clauses
                        .iter()
                        .any(|c| matches!(c, ClauseM::Key { id: x, .. } if *x == Some(id)))
            }),
            Space::Computed => {
                clauses().any(|c| matches!(c, ClauseM::Computed { id: Some(x), .. } if *x == id))
            }
            Space::Default => self.default_holder(id).is_some(),
        }
    }
}

/// The fault of a step of a revert naming by id an object the model lacks that the source after
/// the reverted migration lacks too.
pub(in crate::evolve::model) const UNHELD: &str =
    "an inverse names an object the model does not hold";

/// Returns the refusal of the inverse of operator text `of` whose object of kind `word` is gone.
pub(in crate::evolve) fn dropped(of: &str, word: &str) -> String {
    format!("the inverse of `{of}` names a {word} a later migration dropped")
}

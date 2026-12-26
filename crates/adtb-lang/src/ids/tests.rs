use super::*;
use crate::schema::{Schema, build};

/// Returns the object of `slot`'s kind that the reverse lookup of `id` finds, `None` for a slot
/// with no reverse lookup.
fn found(ids: &CatalogIds, slot: &Slot, id: u64) -> Option<Option<Slot>> {
    Some(match slot {
        Slot::Type(_) => ids.type_of(CatTypeId(id)).map(Slot::Type),
        Slot::Ctor(..) => ids.ctor_of(CatCtorId(id)).map(Slot::Ctor),
        Slot::Relation(_) => ids.relation_of(CatRelId(id)).map(Slot::Relation),
        Slot::Field(..) => ids.field_of(CatFieldId(id)).map(Slot::Field),
        Slot::Set(..) => ids
            .set_of(CatSetId(id))
            .map(|(r, n)| Slot::Set(r, n.to_string())),
        Slot::Index(..) => ids.index_of(CatIndexId(id)).map(|(r, i)| Slot::Index(r, i)),
        Slot::Function(_) => ids.function_of(CatFunctionId(id)).map(Slot::Function),
        Slot::Aggregate(_) => ids.aggregate_of(CatFunctionId(id)).map(Slot::Aggregate),
        Slot::Constraint(_) | Slot::Check(_) => {
            ids.denial_of(CatConstraintId(id)).map(|d| match d {
                DenialIdx::Constraint(c) => Slot::Constraint(c.index()),
                DenialIdx::Check(c) => Slot::Check(c.index()),
            })
        }
        _ => return None,
    })
}

/// Returns field `n` of the first type of `s` with three fields.
fn field(s: &Schema, n: u32) -> FieldRef {
    let def = s
        .types
        .iter()
        .find(|t| t.field_refs().count() >= 3)
        .expect("a type with three fields");
    def.field_refs().nth(n as usize).expect("three fields").0
}

const REVERSED: [fn(&Schema, u32) -> Slot; 9] = [
    |_, n| Slot::Type(TypeId(n)),
    |s, n| Slot::Ctor(s.ty(s.prelude().rounding()).ctor_at(n).unwrap()),
    |_, n| Slot::Relation(RelId(n)),
    |s, n| Slot::Field(field(s, n)),
    |_, n| Slot::Set(RelId(n), format!("s{n}")),
    |_, n| Slot::Index(RelId(n), n as usize),
    |_, n| Slot::Function(FnId(n)),
    |_, n| Slot::Aggregate(n as usize),
    |_, n| Slot::Constraint(n as usize),
];

#[test]
fn a_reverse_lookup_finds_the_object_holding_an_id() {
    let s = build(&[]).expect("the engine's schema builds");
    for (k, slot) in REVERSED.iter().enumerate() {
        let (a, b) = (slot(&s, 1), slot(&s, 2));
        let mut ids = CatalogIds::default();
        ids.set(&a, 1024);
        ids.set(&b, 1025);
        assert_eq!(
            Some(Some(a.clone())),
            found(&ids, &a, 1024),
            "slot kind {k}"
        );
        assert_eq!(
            Some(Some(b.clone())),
            found(&ids, &b, 1025),
            "slot kind {k}"
        );
        ids.set(&b, 1026);
        assert_eq!(Some(None), found(&ids, &b, 1025), "slot kind {k}");
        assert_eq!(
            Some(Some(b.clone())),
            found(&ids, &b, 1026),
            "slot kind {k}"
        );
        ids.forget(&b);
        assert_eq!(Some(None), found(&ids, &b, 1026), "slot kind {k}");
        ids.set(&a, 1026);
        assert_eq!(
            Some(Some(a.clone())),
            found(&ids, &a, 1026),
            "slot kind {k}"
        );
    }
}

#[test]
fn a_second_object_of_a_space_given_an_id_another_holds_panics() {
    let s = build(&[]).expect("the engine's schema builds");
    for (k, slot) in REVERSED.iter().enumerate() {
        let (a, b) = (slot(&s, 1), slot(&s, 2));
        let mut ids = CatalogIds::default();
        ids.set(&a, 1024);
        let shared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ids.set(&b, 1024)));
        let why = shared.expect_err("a shared id panics");
        assert_eq!(
            Some(&format!(
                "no two objects of a schema share a catalog id: {a:?} and {b:?} hold 1024"
            )),
            why.downcast_ref::<String>(),
            "slot kind {k}"
        );
    }
}

#[test]
fn objects_of_different_spaces_hold_one_id_each() {
    let s = build(&[]).expect("the engine's schema builds");
    let mut ids = CatalogIds::default();
    let slots: Vec<Slot> = REVERSED
        .iter()
        .map(|slot| slot(&s, 1))
        .filter(|x| !matches!(x, Slot::Ctor(_) | Slot::Relation(_) | Slot::Aggregate(_)))
        .collect();
    for x in &slots {
        ids.set(x, 1024);
    }
    for x in &slots {
        assert_eq!(Some(Some(x.clone())), found(&ids, x, 1024), "{x:?}");
    }
}

#[test]
fn each_engine_relation_constant_is_the_engine_relation_of_its_name() {
    let s = build(&[]).expect("the engine's schema builds");
    for &(module, name, id) in engine_rel::NAMED {
        let r = s
            .ids()
            .relation_of(id.id())
            .unwrap_or_else(|| panic!("{id:?} names a relation"));
        let rel = s.relation(r);
        assert_eq!(
            (module, name),
            (s.module(rel.module).name.as_str(), rel.name.as_str()),
            "{id:?}"
        );
    }
}

#[test]
fn each_engine_type_constant_is_the_engine_type_of_its_name() {
    let s = build(&[]).expect("the engine's schema builds");
    for &(module, name, id) in engine_type::NAMED {
        let def = s
            .ids()
            .type_of(id)
            .unwrap_or_else(|| panic!("{id:?} names a type"));
        let td = s.ty(def);
        assert_eq!(
            (module, name),
            (s.module(td.module).name.as_str(), td.name.as_str()),
            "{id:?}"
        );
    }
}

#[test]
fn each_engine_constructor_constant_is_the_engine_constructor_of_its_name() {
    let s = build(&[]).expect("the engine's schema builds");
    for &(module, ty, ctor, id) in engine_ctor::NAMED {
        let c = s
            .ids()
            .ctor_of(id)
            .unwrap_or_else(|| panic!("{id:?} names a constructor"));
        let def = s.ty(c.def());
        assert_eq!(
            (module, ty, ctor),
            (
                s.module(def.module).name.as_str(),
                def.name.as_str(),
                def.ctor_def(c).name.as_str()
            ),
            "{id:?}"
        );
    }
}

#[test]
fn each_engine_field_constant_is_the_one_field_of_its_name_in_its_type() {
    let s = build(&[]).expect("the engine's schema builds");
    for &(module, ty, field, id) in engine_field::NAMED {
        let td = s
            .types
            .iter()
            .find(|t| t.name == ty && s.module(t.module).name == module)
            .unwrap_or_else(|| panic!("{module}::{ty} is an engine type"));
        let named: Vec<CatFieldId> = s
            .ids()
            .type_field_ids(td.id())
            .filter(|(f, _)| td.field_def(*f).name == field)
            .map(|(_, id)| id)
            .collect();
        assert_eq!(vec![id], named, "{module}::{ty}.{field}");
    }
}

impl CatalogIds {
    pub(crate) fn view_field_ids(&self) -> impl Iterator<Item = (FnId, &str, CatFieldId)> + '_ {
        self.each(|l| &l.view_fields)
            .map(|((f, n), &id)| (*f, n.as_str(), id))
    }
}

/// Whether an object holds an id, and what a placing lists for it: nothing, no id or a new one.
const PLACINGS: [(bool, Option<bool>); 6] = [
    (false, None),
    (false, Some(false)),
    (false, Some(true)),
    (true, None),
    (true, Some(false)),
    (true, Some(true)),
];

#[test]
fn placed_ids_are_those_listed_and_the_ones_held_by_objects_not_listed() {
    for a in PLACINGS {
        for b in PLACINGS {
            let mut ids = CatalogIds::default();
            let mut placed = Vec::new();
            let mut expected = Vec::new();
            for (n, (holds, listed)) in [(1, a), (2, b)] {
                let slot = Slot::Type(TypeId(n));
                let held = holds.then_some(1024 + u64::from(n));
                if let Some(id) = held {
                    ids.set(&slot, id);
                }
                let given = listed.map(|new| new.then_some(2024 + u64::from(n)));
                placed.extend(given.map(|id| (slot.clone(), id)));
                expected.push((slot, given.unwrap_or(held)));
            }
            let got = ids.placed(&placed);
            for (slot, id) in &expected {
                assert_eq!(*id, got.slot_id(slot), "{a:?} and {b:?}: {slot:?}");
            }
            for id in [1025, 1026, 2025, 2026] {
                let holder = expected.iter().find(|(_, i)| *i == Some(id));
                assert_eq!(
                    holder.map(|(slot, _)| slot.clone()),
                    got.type_of(CatTypeId(id)).map(Slot::Type),
                    "{a:?} and {b:?}: the holder of {id}"
                );
            }
        }
    }
}

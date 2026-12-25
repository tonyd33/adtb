use super::*;
use crate::ids::Space;
use crate::schema::{KeyKind, ObjectKey, Owner};

/// A name with the module it is declared in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QualifiedName {
    pub(super) module: String,
    pub(super) name: String,
}

impl Source {
    /// Returns the module and name of the relation variable of id `id`.
    pub(super) fn relation_named(&self, id: CatRelId) -> Option<QualifiedName> {
        self.ids
            .iter()
            .find_map(|(k, &v)| match (k.kind(), k.owner(), k.name()) {
                (KeyKind::Relation, Owner::Module(m), Some(n)) if v == id.raw() => {
                    Some(QualifiedName {
                        module: m.clone(),
                        name: n.to_string(),
                    })
                }
                _ => None,
            })
    }

    /// Returns what holds a field of type `t` of module `m`: constructor `ctor`, else the header.
    pub(super) fn field_owner(&self, m: &str, t: &str, ctor: Option<&str>) -> Option<Owner> {
        field_owner(&self.ids, m, t, ctor)
    }

    /// Returns the id of field `f` of type `t` of module `m`, of constructor `ctor` or the header.
    pub(super) fn field_key_id(
        &self,
        m: &str,
        t: &str,
        ctor: Option<&str>,
        f: &str,
    ) -> Option<u64> {
        field_key_id(&self.ids, m, t, ctor, f)
    }

    /// Returns the id of constructor `c` of type `t` of module `m`.
    pub(super) fn ctor_key_id(&self, m: &str, t: &str, c: &str) -> Option<u64> {
        ctor_key_id(&self.ids, m, t, c)
    }
}

/// Returns what holds a field of type `t` of module `m` among `ids`: constructor `ctor`, else
/// the header.
pub(super) fn field_owner(
    ids: &BTreeMap<ObjectKey, u64>,
    m: &str,
    t: &str,
    ctor: Option<&str>,
) -> Option<Owner> {
    let ty = ids.get(&ObjectKey::named(
        KeyKind::Type,
        Owner::Module(m.to_string()),
        t,
    ))?;
    let ty = Owner::Object(Space::Shared, *ty);
    match ctor {
        Some(c) => ids
            .get(&ObjectKey::named(KeyKind::Ctor, ty, c))
            .map(|&id| Owner::Object(Space::Shared, id)),
        None => Some(ty),
    }
}

/// Returns the id among `ids` of field `f` of type `t` of module `m`, of constructor `ctor` or
/// the header.
pub(super) fn field_key_id(
    ids: &BTreeMap<ObjectKey, u64>,
    m: &str,
    t: &str,
    ctor: Option<&str>,
    f: &str,
) -> Option<u64> {
    let owner = field_owner(ids, m, t, ctor)?;
    ids.get(&ObjectKey::named(KeyKind::Field, owner, f))
        .copied()
}

/// Returns the id among `ids` of constructor `c` of type `t` of module `m`.
pub(super) fn ctor_key_id(
    ids: &BTreeMap<ObjectKey, u64>,
    m: &str,
    t: &str,
    c: &str,
) -> Option<u64> {
    let ty = field_owner(ids, m, t, None)?;
    ids.get(&ObjectKey::named(KeyKind::Ctor, ty, c)).copied()
}

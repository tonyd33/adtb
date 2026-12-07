use std::collections::{BTreeMap, BTreeSet};

use super::key::{KeyKind, KeyName, ObjectKey, Part};
use crate::ids::Slot;
use crate::ids::Space;
use crate::schema::same::Atom;

/// The fields and constructors a schema held before and holds after, by which the keys of
/// index elements before are matched with those after.
pub(super) struct Correspondence {
    before: BTreeSet<KeyName>,
    after: BTreeSet<KeyName>,
}

impl Correspondence {
    /// Returns the correspondence of a schema whose objects took `ids`, after the schema whose
    /// keys `known` holds.
    pub(super) fn new(known: &BTreeMap<ObjectKey, u64>, ids: &BTreeMap<Slot, u64>) -> Self {
        let before = known
            .iter()
            .filter_map(|(k, &id)| match k.kind() {
                KeyKind::Ctor => Some(KeyName::Id(Space::Shared, id)),
                KeyKind::Field => Some(KeyName::Id(Space::Field, id)),
                _ => None,
            })
            .collect();
        let after = ids
            .iter()
            .filter_map(|(s, &id)| match s {
                Slot::Ctor(_) | Slot::ViewCtor(_) => Some(KeyName::Id(Space::Shared, id)),
                Slot::Field(_) | Slot::ViewField(..) => Some(KeyName::Id(Space::Field, id)),
                _ => None,
            })
            .collect();
        Correspondence { before, after }
    }

    /// Returns whether keys `old`, before, and `new`, after, name one object: the same but for
    /// the names of their index elements, which correspond.
    pub(super) fn same(&self, old: &ObjectKey, new: &ObjectKey) -> bool {
        old.kind() == new.kind()
            && old.owner() == new.owner()
            && old.ordinal() == new.ordinal()
            && old.parts().len() == new.parts().len()
            && old
                .parts()
                .iter()
                .zip(new.parts())
                .all(|(a, b)| match (a, b) {
                    (Part::Element(Some(a)), Part::Element(Some(b))) => {
                        a.len() == b.len()
                            && a.iter().zip(b).all(|p| match p {
                                (Atom::Name(x), Atom::Name(y)) => self.corresponds(x, y),
                                (x, y) => x == y,
                            })
                    }
                    _ => a == b,
                })
    }

    /// Returns whether the objects `old` and `new` of one name correspond: leaving out each
    /// field and constructor of `old` gone after and each of `new` that was not there before,
    /// some remain and they are the same.
    fn corresponds(&self, old: &BTreeSet<KeyName>, new: &BTreeSet<KeyName>) -> bool {
        let row = |n: &KeyName| self.before.contains(n) || self.after.contains(n);
        let kept: BTreeSet<&KeyName> = old
            .iter()
            .filter(|n| !row(n) || (self.before.contains(n) && self.after.contains(n)))
            .collect();
        let counted: BTreeSet<&KeyName> = new
            .iter()
            .filter(|n| !row(n) || self.before.contains(n))
            .collect();
        !kept.is_empty() && kept == counted
    }
}

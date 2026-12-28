use std::collections::BTreeMap;
use std::collections::btree_map;
use std::sync::Arc;

/// Objects by catalog id, each shared by every version of the map that holds it as it is.
#[derive(Debug)]
pub(super) struct Shared<T>(Arc<BTreeMap<u64, Arc<T>>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Shared<T> {
        Shared(self.0.clone())
    }
}

impl<T> Default for Shared<T> {
    fn default() -> Shared<T> {
        Shared(Arc::default())
    }
}

impl<T: Clone> Shared<T> {
    pub(super) fn get(&self, id: &u64) -> Option<&T> {
        self.0.get(id).map(|x| &**x)
    }

    pub(super) fn get_mut(&mut self, id: &u64) -> Option<&mut T> {
        self.0.contains_key(id).then_some(())?;
        Arc::make_mut(&mut self.0).get_mut(id).map(Arc::make_mut)
    }

    pub(super) fn contains_key(&self, id: &u64) -> bool {
        self.0.contains_key(id)
    }

    pub(super) fn insert(&mut self, id: u64, x: T) {
        Arc::make_mut(&mut self.0).insert(id, Arc::new(x));
    }

    pub(super) fn remove(&mut self, id: &u64) {
        if self.0.contains_key(id) {
            Arc::make_mut(&mut self.0).remove(id);
        }
    }

    pub(super) fn iter(&self) -> Iter<'_, T> {
        Iter(self.0.iter())
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &u64> {
        self.0.keys()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &T> {
        self.0.values().map(|x| &**x)
    }

    /// Returns, to change, each object `wanted` is true of.
    pub(super) fn where_mut<'a>(
        &'a mut self,
        wanted: impl Fn(u64, &T) -> bool + 'a,
    ) -> impl Iterator<Item = (u64, &'a mut T)> + 'a {
        let any = self.iter().any(|(&id, x)| wanted(id, x));
        let entries = any.then(|| Arc::make_mut(&mut self.0).iter_mut());
        (entries.into_iter().flatten())
            .filter(move |(id, x)| wanted(**id, x))
            .map(|(&id, x)| (id, Arc::make_mut(x)))
    }

    /// Returns whether `other` holds object `id` as this map does.
    pub(super) fn same(&self, other: &Shared<T>, id: u64) -> bool {
        let (a, b) = (self.0.get(&id), other.0.get(&id));
        a.zip(b).is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }

    /// Returns the id of each object this map holds and `before` does not hold as it is, then of
    /// each `before` holds and this map does not.
    pub(super) fn changed(&self, before: &Shared<T>) -> Vec<u64> {
        if Arc::ptr_eq(&self.0, &before.0) {
            return Vec::new();
        }
        let mut was = before.0.iter().peekable();
        let (mut out, mut gone) = (Vec::new(), Vec::new());
        for (id, x) in self.0.iter() {
            while let Some((lost, _)) = was.next_if(|(w, _)| *w < id) {
                gone.push(*lost);
            }
            let held = was.next_if(|(w, _)| *w == id);
            if !held.is_some_and(|(_, w)| Arc::ptr_eq(w, x)) {
                out.push(*id);
            }
        }
        gone.extend(was.map(|(id, _)| *id));
        out.append(&mut gone);
        out
    }
}

/// The entries of a [`Shared`], by id.
pub(super) struct Iter<'a, T>(btree_map::Iter<'a, u64, Arc<T>>);

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = (&'a u64, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(id, x)| (id, &**x))
    }
}

impl<'a, T: Clone> IntoIterator for &'a Shared<T> {
    type Item = (&'a u64, &'a T);
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<T: Clone> std::ops::Index<&u64> for Shared<T> {
    type Output = T;

    fn index(&self, id: &u64) -> &T {
        self.get(id).expect("the map holds the object")
    }
}

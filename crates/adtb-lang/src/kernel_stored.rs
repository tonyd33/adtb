use std::collections::{BTreeSet, HashMap, HashSet};

use super::{Kind, Terms, Tm, Var};
use crate::schema::{CtorRef, Schema, elem};
use crate::types::{CtorSet, Ty, TypeId};

impl Kind {
    /// Returns which of the term's children stay the value of a write's row or a part of it: a
    /// branch, a body, an element, a field.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub fn carries(&self) -> Vec<bool> {
        let n = self.children().len();
        let mut out = vec![false; n];
        match self {
            Kind::If(..) => {
                out[1] = true;
                out[2] = true;
            }
            Kind::Let(..) | Kind::LetBang(..) | Kind::For(..) | Kind::Block(..) => out[1] = true,
            Kind::Case { .. } => out.iter_mut().skip(1).for_each(|b| *b = true),
            Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::Record(..)
            | Kind::Ctor { .. }
            | Kind::Restrict(..)
            | Kind::Fix(..) => out.iter_mut().for_each(|b| *b = true),
            Kind::Var(..)
            | Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Field(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::Transact(..) => {}
        }
        out
    }
}

/// How a term comes by a constructor it stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// It builds the value or the tag.
    Built,
    /// It takes the tag of what may be a row.
    Tagged,
    /// A value it reads, or takes the tag of, may hold it.
    Held,
}

/// Returns the declared sum `ty` is or tags, and its constructor set.
fn sum(ty: &Ty) -> Option<(TypeId, &Option<CtorSet>)> {
    match ty {
        Ty::Data { def, ctors, .. } => Some((*def, ctors)),
        Ty::Tag(t) => sum(t),
        _ => None,
    }
}

impl Terms {
    /// Returns a constructor, of those `shut` is true of, of a value or a tag that `row`, a row of
    /// type `own` or a set of them, or a field of one, can store below the row: one it builds, one it
    /// takes the tag of, or one it takes from anywhere but the same place of a row it replaces, a
    /// term `old` is true of. A variable of `named` stands for its term, or for an element of it.
    ///
    /// A value is walked once for each place it is stored at, and a schema bounds the places of a
    /// row.
    pub fn stores(
        &self,
        schema: &Schema,
        own: TypeId,
        row: Tm,
        mut named: HashMap<Var, Tm>,
        old: &dyn Fn(Tm) -> bool,
        shut: &dyn Fn(CtorRef, Taken) -> bool,
    ) -> Option<CtorRef> {
        let mut seen = HashSet::new();
        let mut todo = vec![(row, Vec::new())];
        while let Some((t, path)) = todo.pop() {
            if self.kept(t, &path, old, &named) || !seen.insert((t, path.clone())) {
                continue;
            }
            let (kind, ty) = (self.kind(t), self.ty(t));
            let inner = self.inner(t, &mut named);
            if let Kind::Record(fields) | Kind::Ctor { fields, .. } = kind {
                if let (Some((c, _)), Some((def, _))) = (kind.as_ctor(), sum(ty))
                    && (def != own || matches!(ty, Ty::Tag(_)))
                    && let Some(c) = schema.ty(def).ctor_at(c)
                    && shut(c, Taken::Built)
                {
                    return Some(c);
                }
                for (n, x) in fields {
                    todo.push((*x, [&path[..], &[n.as_str()]].concat()));
                }
            } else if let Kind::Var(v) = kind
                && let Some(&x) = named.get(v)
            {
                todo.push((x, path));
            } else if !inner.is_empty() {
                todo.extend(inner.into_iter().map(|c| (c, path.clone())));
            } else if matches!(ty, Ty::Tag(_)) {
                if let Some(c) = self.tagged(schema, t, &mut named, shut) {
                    return Some(c);
                }
            } else if !matches!(ty, Ty::Key { .. })
                && !matches!(kind, Kind::EmptySet | Kind::Reject(..) | Kind::Unreachable)
            {
                let (mut defs, mut rels) = (BTreeSet::new(), BTreeSet::new());
                let mut reach = |t| schema.reached(t, &mut defs, &mut rels);
                match elem(ty).unwrap_or(ty) {
                    Ty::Data { def, args, .. } if *def == own => {
                        let row = schema.ty(own);
                        let fields = row.ctors().iter().flat_map(|c| &c.fields);
                        fields.chain(row.header()).for_each(|f| reach(&f.ty));
                        args.iter().for_each(reach);
                    }
                    _ => reach(ty),
                }
                let mut ctors = defs.into_iter().flat_map(|d| schema.ty(d).ctor_refs());
                if let Some(c) = ctors.find(|&c| shut(c, Taken::Held)) {
                    return Some(c);
                }
            }
        }
        None
    }

    /// Returns each child of `t` that stays its value or a part of it, adding to `named` the term
    /// of each variable `t` binds to one.
    fn inner(&self, t: Tm, named: &mut HashMap<Var, Tm>) -> Vec<Tm> {
        let kind = self.kind(t);
        if let Kind::Let(x, value, _) = kind {
            named.insert(*x, *value);
        }
        if let Kind::Case { scrutinee, arms } = kind {
            named.extend(arms.iter().map(|a| (a.var, *scrutinee)));
        }
        let each = kind.children().into_iter().zip(kind.carries());
        each.filter(|(_, keeps)| *keeps).map(|(c, _)| c).collect()
    }

    /// Returns a constructor, of those `shut` is true of, that `of`, a value or a tag, can be or
    /// name, a variable of `named` standing for its term.
    fn tagged(
        &self,
        schema: &Schema,
        of: Tm,
        named: &mut HashMap<Var, Tm>,
        shut: &dyn Fn(CtorRef, Taken) -> bool,
    ) -> Option<CtorRef> {
        let (def, _) = sum(self.ty(of))?;
        let value = matches!(self.ty(of), Ty::Tag(_));
        let rows = !value && schema.relations.iter().any(|r| r.elem_def == def);
        // Each term holds the value at the path of fields, outermost last.
        let (mut todo, mut seen) = (Vec::new(), HashSet::new());
        todo.push((of, Vec::new(), schema.selected(def, &None)));
        while let Some((t, mut path, mut set)) = todo.pop() {
            let (kind, ty) = (self.kind(t), self.ty(t));
            if let (true, Some((_, only))) = (path.is_empty(), sum(ty)) {
                let only = schema.selected(def, only);
                set.retain(|c| only.contains(c));
            }
            if !seen.insert((t, path.clone(), set.clone())) {
                continue;
            }
            let inner = self.inner(t, named);
            let taken = match kind {
                Kind::EmptySet | Kind::Reject(..) | Kind::Unreachable => continue,
                Kind::Var(v) if named.contains_key(v) => {
                    todo.push((named[v], path, set));
                    continue;
                }
                Kind::Tag(x) => match self.tagged(schema, *x, named, shut) {
                    None => continue,
                    found => return found,
                },
                Kind::Field(x, name) => {
                    path.push(name.as_str());
                    todo.push((*x, path, set));
                    continue;
                }
                Kind::Record(fields) | Kind::Ctor { fields, .. }
                    if let Some(name) = path.last()
                        && let Some((_, x)) = fields.iter().find(|(n, _)| n == name) =>
                {
                    path.pop();
                    todo.push((*x, path, set));
                    continue;
                }
                Kind::Ctor { ctor, .. } if path.is_empty() => {
                    set.retain(|c| c == ctor);
                    Taken::Built
                }
                _ if !inner.is_empty() => {
                    todo.extend(inner.into_iter().map(|c| (c, path.clone(), set.clone())));
                    continue;
                }
                // A field of a declared type holds a value, and no row.
                _ if !rows || !path.is_empty() && matches!(ty, Ty::Data { .. }) => Taken::Held,
                _ => Taken::Tagged,
            };
            let mut ctors = set.iter().filter_map(|&c| schema.ty(def).ctor_at(c));
            if let Some(c) = ctors.find(|&c| shut(c, taken)) {
                return Some(c);
            }
        }
        None
    }

    /// Returns whether `t` reads the value at `path` of a row `old` is true of, a variable of
    /// `named` standing for its term.
    fn kept(
        &self,
        mut t: Tm,
        mut path: &[&str],
        old: &dyn Fn(Tm) -> bool,
        named: &HashMap<Var, Tm>,
    ) -> bool {
        while !(path.is_empty() && old(t)) {
            t = match (self.kind(t), path) {
                (Kind::Field(x, name), [outer @ .., last]) if name == last => {
                    path = outer;
                    *x
                }
                (Kind::Var(v), _) if named.contains_key(v) => named[v],
                _ => return false,
            };
        }
        true
    }
}

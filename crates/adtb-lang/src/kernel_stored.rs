use std::collections::{BTreeSet, HashMap, HashSet};

use super::{Kind, Terms, Tm, Var};
use crate::schema::{CtorRef, Schema};
use crate::types::Ty;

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

impl Terms {
    /// Returns a constructor, of those `shut` is true of, of a value that `row`, a row or a set of
    /// rows, can store: one it builds, for which `shut` is given `true`, or one it takes from
    /// anywhere but the same place of a row it replaces, a term `old` is true of.
    ///
    /// A value is walked once for each place it is stored at, and a schema bounds the places of a
    /// row.
    pub fn stores(
        &self,
        schema: &Schema,
        row: Tm,
        old: &dyn Fn(Tm) -> bool,
        shut: &dyn Fn(CtorRef, bool) -> bool,
    ) -> Option<CtorRef> {
        let (mut named, mut seen) = (HashMap::new(), HashSet::new());
        let mut todo = vec![(row, Vec::new())];
        while let Some((t, path)) = todo.pop() {
            if self.kept(t, &path, old, &named) || !seen.insert((t, path.clone())) {
                continue;
            }
            let (kind, ty) = (self.kind(t), self.ty(t));
            match kind {
                Kind::Let(x, value, _) => {
                    named.insert(*x, *value);
                }
                Kind::Case { scrutinee, arms } => {
                    named.extend(arms.iter().map(|a| (a.var, *scrutinee)));
                }
                _ => {}
            }
            if let Kind::Record(fields) | Kind::Ctor { fields, .. } = kind {
                if let (Some((c, _)), Ty::Data { def, .. }) = (kind.as_ctor(), ty)
                    && let Some(c) = schema.ty(*def).ctor_at(c)
                    && shut(c, true)
                {
                    return Some(c);
                }
                let at = |n| [&path[..], &[n]].concat();
                todo.extend(fields.iter().map(|(n, x)| (*x, at(n.as_str()))));
            } else if let Kind::Var(v) = kind
                && let Some(&x) = named.get(v)
            {
                todo.push((x, path));
            } else if kind.carries().contains(&true) {
                let children = kind.children().into_iter().zip(kind.carries());
                let kept = children.filter(|&(_, keeps)| keeps);
                todo.extend(kept.map(|(c, _)| (c, path.clone())));
            } else if !matches!(ty, Ty::Key { .. } | Ty::Tag(_))
                && !matches!(kind, Kind::EmptySet | Kind::Reject(..) | Kind::Unreachable)
            {
                let mut defs = BTreeSet::new();
                schema.reached(ty, &mut defs, &mut BTreeSet::new());
                let mut ctors = defs.into_iter().flat_map(|d| schema.ty(d).ctor_refs());
                let found = ctors.find(|&c| shut(c, false));
                if found.is_some() {
                    return found;
                }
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

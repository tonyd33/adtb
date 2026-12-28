use std::ops::Range;

use std::collections::{BTreeMap, BTreeSet};

use super::{Model, Obj};
use crate::ast::Expr;
use crate::canon::{Names, TiedName};
use crate::evolve::Written;
use crate::evolve::model::inverse::{Late, Recreated, dropped, word};
use crate::ids::{FIRST_LOG_ID, Space};
use crate::schema::{Adder, ObjectKey, Tree, tree};
use crate::span::Span;

/// What a name of a term resolves to: the objects it holds, or the keys of dropped ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Bound {
    Objects(BTreeSet<Obj>),
    Keys(BTreeSet<ObjectKey>),
}

/// A range of a printed declaration and the range of the migration's text it copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Origin {
    pub(super) printed: Range<usize>,
    pub(super) copied: Range<usize>,
}

/// A range of a printed declaration a piece of a term prints and the range of the migration's
/// text the piece copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Fine {
    pub(super) printed: Range<usize>,
    pub(super) copied: Range<usize>,
    /// `None` for text copied byte for byte, else whether the name it copies is a pun.
    pub(super) pun: Option<bool>,
}

/// Returns the range of the migration's text that range `r` of a printed declaration copies by
/// `fine`: the whole name a name piece starting at `r` copies, unless `text`, or the bytes text
/// copied byte for byte holding `r` copies.
pub(super) fn fine_at(fine: &[Fine], r: &Range<usize>, text: bool) -> Option<Range<usize>> {
    fine.iter().find_map(
        |Fine {
             printed: p,
             copied: o,
             pun: kind,
         }| match kind {
            Some(_) => (!text && p.start == r.start && r.end <= p.end).then(|| o.clone()),
            None => (p.start <= r.start && r.end <= p.end)
                .then(|| o.start + r.start - p.start..o.start + r.end - p.start),
        },
    )
}

/// Give each name of `new` copying no range of the migration's text the range the name of `old`
/// holding its objects copies, else the range the first name of `old` whose objects no name of
/// `new` holds copies.
fn carry(old: &[Piece], new: &mut [Piece]) {
    let named = |p: &Piece| match p {
        Piece::Name { ids, from, .. } => Some((ids.clone(), from.clone())),
        _ => None,
    };
    let old: Vec<_> = old.iter().filter_map(named).collect();
    let now: Vec<_> = new.iter().filter_map(named).map(|(ids, _)| ids).collect();
    let first = old.iter().find(|(ids, _)| !now.contains(ids));
    for p in new {
        if let Piece::Name {
            ids,
            from: from @ None,
            ..
        } = p
        {
            let by = old.iter().find(|(o, _)| o == ids).or(first);
            *from = by.and_then(|(_, f)| f.clone());
        }
    }
}

/// Text written in the language, each name in it held as the objects it resolves to, and each
/// piece with the range of the text of the migration being applied it copies, when it copies one.
#[derive(Clone, Debug, Default)]
pub(in crate::evolve) struct Term(Vec<Piece>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    /// Text, a byte for byte copy of the migration's text from the offset it holds when it is
    /// one.
    Text(String, Option<usize>),
    /// Text copied from the text of the migration being applied, at `from`.
    Copy { text: String, from: Range<usize> },
    /// Text of the arm `key` an operator wrote, held apart until the declarations build.
    Arm { key: u64, text: String },
    /// A name resolving to `ids`, as `written`; `pun` when it also stands for a variable of
    /// that name. `from` is the name of the migration's text it copies, when it copies one.
    Name {
        ids: Vec<Obj>,
        written: String,
        pun: bool,
        from: Option<Range<usize>>,
    },
    /// The name of the relation variable of the model's [`super::AheadM`] that `by` adds, before
    /// `by` adds it.
    Added {
        by: Adder,
        written: String,
        from: Option<Range<usize>>,
    },
    /// A name whose objects an operator dropped, by their keys, until an operator adds an
    /// object of one of those keys.
    Dropped {
        keys: Vec<ObjectKey>,
        written: String,
        pun: bool,
        from: Option<Range<usize>>,
    },
}

impl Piece {
    /// Returns the text the piece holds as written.
    fn written(&self) -> &str {
        match self {
            Piece::Text(s, _)
            | Piece::Copy { text: s, .. }
            | Piece::Arm { text: s, .. }
            | Piece::Added { written: s, .. }
            | Piece::Dropped { written: s, .. }
            | Piece::Name { written: s, .. } => s,
        }
    }

    fn print(&self, model: &Model) -> String {
        match self {
            Piece::Text(s, _)
            | Piece::Copy { text: s, .. }
            | Piece::Arm { text: s, .. }
            | Piece::Dropped { written: s, .. } => s.clone(),
            Piece::Added { by, written, .. } => model
                .ahead
                .iter()
                .find(|a| a.by == *by)
                .map_or(written.as_str(), |a| &a.name)
                .to_string(),
            Piece::Name {
                ids, written, pun, ..
            } => {
                let now = match ids.iter().find_map(|&o| model.name(o)) {
                    Some(now) => now,
                    None => written,
                };
                match (*pun, now != written) {
                    (true, true) => format!("{now}: {written}"),
                    (true, false) => written.clone(),
                    (false, _) => now.to_string(),
                }
            }
        }
    }
}

impl Term {
    /// Returns the text at `range` of `text`, each name `names` resolves there held by its ids,
    /// and each name `ahead` holds by what adds its relation variable, each piece copying the
    /// range of the migration's text `fine` gives it.
    pub(super) fn lift(
        text: &str,
        range: Range<usize>,
        names: &Names,
        ahead: &[(Range<usize>, Adder)],
        fine: &[Fine],
    ) -> Term {
        let mut found: Vec<(Range<usize>, Piece)> = names
            .ids_within(range.clone())
            .map(|TiedName { range: r, ids, pun }| {
                let piece = Piece::Name {
                    ids: ids.iter().copied().collect(),
                    written: text[r.clone()].to_string(),
                    pun,
                    from: fine_at(fine, &r, false),
                };
                (r, piece)
            })
            .chain(
                ahead
                    .iter()
                    .filter(|(r, _)| range.start <= r.start && r.end <= range.end)
                    .map(|(r, by)| {
                        let piece = Piece::Added {
                            by: *by,
                            written: text[r.clone()].to_string(),
                            from: fine_at(fine, r, false),
                        };
                        (r.clone(), piece)
                    }),
            )
            .collect();
        found.sort_by_key(|(r, _)| (r.start, r.end));
        let mut pieces = Vec::new();
        let mut at = range.start;
        let plain = |r: Range<usize>| {
            let from = fine_at(fine, &r, true).map(|f| f.start);
            Piece::Text(text[r].to_string(), from)
        };
        for (r, piece) in found {
            if r.start < at {
                continue;
            }
            if r.start > at {
                pieces.push(plain(at..r.start));
            }
            pieces.push(piece);
            at = r.end;
        }
        if at < range.end {
            pieces.push(plain(at..range.end));
        }
        Term(pieces)
    }

    fn of(pieces: Vec<Piece>) -> Term {
        Term(pieces)
    }

    /// Returns plain text holding no name.
    pub(super) fn text(s: &str) -> Term {
        Term::of(vec![Piece::Text(s.to_string(), None)])
    }

    /// Returns text `s`, a byte for byte copy of the migration's text from `at` when it is
    /// `Some`.
    pub(super) fn verbatim(s: &str, at: Option<usize>) -> Term {
        Term::of(vec![Piece::Text(s.to_string(), at)])
    }

    /// Returns each range of the term as `model` prints it from `start` that a piece copying
    /// the migration's text takes, with the range it copies.
    pub(super) fn fine(&self, model: &Model, start: usize) -> Vec<Fine> {
        let mut out = Vec::new();
        let mut at = start;
        for p in &self.0 {
            let n = p.print(model).len();
            let copied = match p {
                Piece::Text(_, Some(o)) => Some((*o..o + n, None)),
                Piece::Name {
                    from: Some(f), pun, ..
                }
                | Piece::Dropped {
                    from: Some(f), pun, ..
                } => Some((f.clone(), Some(*pun))),
                Piece::Added { from: Some(f), .. } => Some((f.clone(), Some(false))),
                _ => None,
            };
            out.extend(copied.map(|(o, kind)| Fine {
                printed: at..at + n,
                copied: o,
                pun: kind,
            }));
            at += n;
        }
        out
    }

    /// Returns the range of the migration's text the term copies byte for byte, when it is one
    /// piece of text that does.
    pub(super) fn origin(&self) -> Option<Range<usize>> {
        match self.0.as_slice() {
            [Piece::Text(s, Some(o))] => Some(*o..o + s.len()),
            _ => None,
        }
    }

    /// Returns the text `s` of arm `key`.
    pub(super) fn arm(key: u64, s: &str) -> Term {
        Term::of(vec![Piece::Arm {
            key,
            text: s.to_string(),
        }])
    }

    /// Returns each arm of the term with the range it takes in the term as `model` prints it,
    /// from its first piece through its last.
    pub(super) fn arm_ranges(&self, model: &Model) -> Vec<(u64, Range<usize>)> {
        let mut at = 0;
        let mut out: Vec<(u64, Range<usize>)> = Vec::new();
        for p in &self.0 {
            let n = p.print(model).len();
            if let Piece::Arm { key, .. } = p {
                match out.iter_mut().find(|(k, _)| k == key) {
                    Some((_, r)) => r.end = at + n,
                    None => out.push((*key, at..at + n)),
                }
            }
            at += n;
        }
        out
    }

    /// Returns a name resolving to `ids`, written `written`.
    pub(super) fn names(ids: Vec<Obj>, written: &str) -> Term {
        Term::of(vec![Piece::Name {
            ids,
            written: written.to_string(),
            pun: false,
            from: None,
        }])
    }

    /// Returns a name resolving to `obj`, written `written`.
    pub(super) fn name(obj: Obj, written: &str) -> Term {
        Term::of(vec![Piece::Name {
            ids: vec![obj],
            written: written.to_string(),
            pun: false,
            from: None,
        }])
    }

    /// Returns a name resolving to `obj`, written `written`, that also stands for a variable of
    /// that name.
    pub(super) fn pun(obj: Obj, written: &str) -> Term {
        Term::of(vec![Piece::Name {
            ids: vec![obj],
            written: written.to_string(),
            pun: true,
            from: None,
        }])
    }

    /// Returns the term as `model` spells it: each name as its object is named now, a pun of a
    /// renamed field as `new: written`, and a name of dropped objects as written.
    pub(super) fn print(&self, model: &Model) -> String {
        self.0.iter().map(|p| p.print(model)).collect()
    }

    /// Insert `s` at byte `at` of the term as `model` prints it.
    ///
    /// Fail when `at` falls inside a name.
    pub(super) fn splice(&mut self, model: &Model, at: usize, s: &str) -> Result<(), String> {
        self.replace(model, at..at, Term::text(s))
    }

    /// Replace bytes `range` of the term as `model` prints it by `with`.
    ///
    /// Fail when an end of `range` falls inside a name.
    pub(super) fn replace(
        &mut self,
        model: &Model,
        range: Range<usize>,
        with: Term,
    ) -> Result<(), String> {
        let (mut out, mut gone) = (Vec::new(), Vec::new());
        let mut put = 0..0;
        let mut with = Some(with.0);
        let mut start = 0;
        for p in std::mem::take(&mut self.0) {
            let text = p.print(model);
            let end = start + text.len();
            if end <= range.start {
                out.push(p);
            } else if start >= range.end {
                out.extend(with.take().into_iter().flatten());
                out.push(p);
            } else {
                let head = range.start > start;
                let tail = range.end < end;
                let at = match &p {
                    Piece::Text(_, at) => *at,
                    _ if head || tail => return Err("a replacement inside a name".into()),
                    _ => None,
                };
                if head {
                    out.push(Piece::Text(text[..range.start - start].to_string(), at));
                }
                if let Some(w) = with.take() {
                    put = out.len()..out.len() + w.len();
                    out.extend(w);
                }
                gone.push(p);
                if tail {
                    let k = range.end - start;
                    out.push(Piece::Text(text[k..].to_string(), at.map(|a| a + k)));
                }
            }
            start = end;
        }
        if let Some(rest) = with {
            if start < range.start {
                return Err("a replacement past the end of a term".into());
            }
            out.extend(rest);
        }
        carry(&gone, &mut out[put]);
        self.0 = out;
        Ok(())
    }

    /// Returns a term of the pieces of each of `terms` in order.
    pub(super) fn concat(terms: impl IntoIterator<Item = Term>) -> Term {
        Term(terms.into_iter().flat_map(|t| t.0).collect())
    }

    /// Returns each name of the term as `model` names its objects now, with the objects it holds.
    pub(super) fn named(&self, model: &Model) -> Vec<(String, Vec<Obj>)> {
        self.0
            .iter()
            .filter_map(|p| match p {
                Piece::Name { ids, written, .. } => {
                    let now = ids.iter().find_map(|&o| model.name(o)).unwrap_or(written);
                    Some((now.to_string(), ids.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// Returns the tree of `e`, the expression this term was lifted from at `start` of its text,
    /// each name a piece of the term holds as the place of that piece. Returns `None` for an
    /// expression no index admits.
    ///
    /// Preconditions:
    /// - No piece was added, removed or rewritten since the term was lifted.
    pub(super) fn tree(&self, start: usize, e: &Expr) -> Option<Tree<usize>> {
        let mut names: Vec<(Range<usize>, usize)> = Vec::new();
        let mut at = start;
        for (k, p) in self.0.iter().enumerate() {
            let text = p.written();
            if matches!(p, Piece::Name { .. }) {
                names.push((at..at + text.len(), k));
            }
            at += text.len();
        }
        let piece = |s: Span| names.iter().find(|(r, _)| *r == s.range()).map(|&(_, k)| k);
        tree(e, &mut |q| piece(q.name.span))
    }

    /// Returns whether `other` holds the pieces of this term, each of its kind and as written,
    /// whatever its names resolve to.
    pub(super) fn written_alike(&self, other: &Term) -> bool {
        self.0.len() == other.0.len()
            && self.0.iter().zip(&other.0).all(|(a, b)| {
                std::mem::discriminant(a) == std::mem::discriminant(b) && a.written() == b.written()
            })
    }

    /// Returns whether `other` holds as many pieces, each of the kind of the piece at its
    /// position here.
    pub(super) fn same_pieces(&self, other: &Term) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(a, b)| std::mem::discriminant(a) == std::mem::discriminant(b))
    }

    /// Returns the term with each name copying range `from` of the migration's text.
    pub(super) fn copying(mut self, from: Option<Range<usize>>) -> Term {
        for p in &mut self.0 {
            if let Piece::Name { from: f, .. } = p {
                f.clone_from(&from);
            }
        }
        self
    }

    /// Returns what the name at piece `at` resolves to, `None` when that piece is no name.
    pub(super) fn bound_at(&self, at: usize) -> Option<Bound> {
        match self.0.get(at)? {
            Piece::Name { ids, .. } => Some(Bound::Objects(ids.iter().copied().collect())),
            Piece::Dropped { keys, .. } => Some(Bound::Keys(keys.iter().cloned().collect())),
            _ => None,
        }
    }

    /// Returns each name of dropped objects the term holds: the keys of those objects and the
    /// name as written.
    pub(super) fn dropped_names(&self) -> impl Iterator<Item = (&[ObjectKey], &str)> + '_ {
        self.0.iter().filter_map(|p| match p {
            Piece::Dropped { keys, written, .. } => Some((keys.as_slice(), written.as_str())),
            _ => None,
        })
    }

    /// Returns what each name of dropped objects the term holds resolved to before the drop.
    pub(super) fn dropped_keys(&self) -> impl Iterator<Item = Bound> + '_ {
        self.0.iter().filter_map(|p| match p {
            Piece::Dropped { keys, .. } => Some(Bound::Keys(keys.iter().cloned().collect())),
            _ => None,
        })
    }

    /// Returns whether the term holds a name of dropped objects.
    pub(super) fn dropped(&self) -> bool {
        self.0.iter().any(|p| matches!(p, Piece::Dropped { .. }))
    }

    /// Returns the objects the term names.
    pub(super) fn objects(&self) -> impl Iterator<Item = Obj> + '_ {
        self.0
            .iter()
            .flat_map(|p| match p {
                Piece::Name { ids, .. } => ids.as_slice(),
                Piece::Text(..)
                | Piece::Copy { .. }
                | Piece::Arm { .. }
                | Piece::Added { .. }
                | Piece::Dropped { .. } => &[],
            })
            .copied()
    }

    /// Returns the objects each name of the term holds, a name at a time.
    pub(super) fn held_names(&self) -> Vec<&[Obj]> {
        self.0
            .iter()
            .filter_map(|p| match p {
                Piece::Name { ids, .. } => Some(ids.as_slice()),
                _ => None,
            })
            .collect()
    }

    /// Returns whether the term starts with a name holding `obj`.
    pub(super) fn starts_with(&self, obj: Obj) -> bool {
        matches!(self.0.first(), Some(Piece::Name { ids, .. }) if ids.contains(&obj))
    }

    /// Returns whether the term is one name holding `obj`.
    pub(super) fn is_name_of(&self, obj: Obj) -> bool {
        matches!(self.0.as_slice(), [Piece::Name { ids, .. }] if ids.contains(&obj))
    }

    /// Returns the objects each name of the path the term starts with holds: names joined by
    /// `.`, each followed by the term's end or by text starting with `.`.
    pub(super) fn path(&self) -> Vec<&[Obj]> {
        let mut out = Vec::new();
        for pair in self.0.chunks(2) {
            let Piece::Name { ids, .. } = &pair[0] else {
                break;
            };
            match pair.get(1) {
                None => out.push(ids.as_slice()),
                Some(Piece::Text(s, _)) if s.trim_start().starts_with('.') => {
                    out.push(ids.as_slice());
                    if s.trim() != "." {
                        break;
                    }
                }
                Some(_) => break,
            }
        }
        out
    }

    /// Returns the pieces after the first `k` names of the path the term starts with.
    pub(super) fn after(&self, k: usize) -> Term {
        Term(
            self.0
                .get((2 * k).saturating_sub(1)..)
                .unwrap_or_default()
                .to_vec(),
        )
    }

    /// Hold each name of an object `map` maps by the object it maps it to.
    pub(super) fn remap(&mut self, map: &BTreeMap<Obj, Obj>) {
        for p in &mut self.0 {
            if let Piece::Name { ids, .. } = p {
                for o in ids.iter_mut() {
                    if let Some(&to) = map.get(o) {
                        *o = to;
                    }
                }
                ids.dedup();
            }
        }
    }

    /// Returns whether the term holds a name of the relation variable `by` adds.
    pub(super) fn waits_for(&self, by: Adder) -> bool {
        let waits = |p: &Piece| matches!(p, Piece::Added { by: k, .. } if *k == by);
        self.0.iter().any(waits)
    }

    /// Hold each name of the relation variable `by` adds by `relation`, its id.
    pub(super) fn added(&mut self, by: Adder, relation: u64) {
        for p in &mut self.0 {
            if let Piece::Added {
                by: k,
                written,
                from,
            } = p
                && *k == by
            {
                *p = Piece::Name {
                    ids: vec![Space::Shared.obj(relation)],
                    written: std::mem::take(written),
                    pun: false,
                    from: from.take(),
                };
            }
        }
    }

    /// Hold each name whose objects are no longer `live` by the keys `was` gives them, and each
    /// name of dropped objects one of whose keys `now` holds by the objects of those keys.
    pub(super) fn rebind(
        &mut self,
        was: &BTreeMap<Obj, ObjectKey>,
        now: &BTreeMap<ObjectKey, Obj>,
        live: &dyn Fn(Obj) -> bool,
    ) {
        for p in &mut self.0 {
            match p {
                Piece::Name {
                    ids,
                    written,
                    pun,
                    from,
                } => {
                    if ids.iter().any(|&o| live(o) || o.id < FIRST_LOG_ID) {
                        ids.retain(|&o| live(o) || o.id < FIRST_LOG_ID);
                        continue;
                    }
                    *p = Piece::Dropped {
                        keys: ids.iter().filter_map(|o| was.get(o).cloned()).collect(),
                        written: std::mem::take(written),
                        pun: *pun,
                        from: from.take(),
                    };
                }
                Piece::Dropped {
                    keys,
                    written,
                    pun,
                    from,
                } => {
                    let ids: Vec<Obj> = keys.iter().filter_map(|k| now.get(k).copied()).collect();
                    if !ids.is_empty() {
                        *p = Piece::Name {
                            ids,
                            written: std::mem::take(written),
                            pun: *pun,
                            from: from.take(),
                        };
                    }
                }
                Piece::Text(..) | Piece::Copy { .. } | Piece::Arm { .. } | Piece::Added { .. } => {}
            }
        }
    }

    /// Append text `s`.
    pub(in crate::evolve) fn push(&mut self, s: impl Into<Written>) {
        let w: Written = s.into();
        let mut at = 0;
        for (o, from) in &w.copies {
            if *o > at {
                self.0.push(Piece::Text(w.text[at..*o].to_string(), None));
            }
            let end = o + from.len();
            self.0.push(Piece::Copy {
                text: w.text[*o..end].to_string(),
                from: from.clone(),
            });
            at = end;
        }
        if at < w.text.len() {
            self.0.push(Piece::Text(w.text[at..].to_string(), None));
        }
    }

    /// Append name `written`, held by the id `id` of `space` when it is `Some`.
    pub(in crate::evolve) fn push_name(&mut self, written: &str, space: Space, id: Option<u64>) {
        self.0.push(Piece::Name {
            ids: id.map(|id| Obj { space, id }).into_iter().collect(),
            written: written.to_string(),
            pun: false,
            from: None,
        });
    }

    pub(in crate::evolve) fn append(&mut self, other: Term) {
        self.0.extend(other.0);
    }

    pub(in crate::evolve) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Append `text[range]`, each name in it that `names` resolves held by its ids, where
    /// `names` gives the names of `text` at offsets `at` past those of `text`.
    pub(in crate::evolve) fn copy(
        &mut self,
        text: &str,
        range: Range<usize>,
        names: &Names,
        at: usize,
    ) {
        let mut from = range.start;
        for TiedName { range: r, ids, pun } in names.ids_within(range.start + at..range.end + at) {
            let r = r.start - at..r.end - at;
            if r.start < from {
                continue;
            }
            if r.start > from {
                self.0
                    .push(Piece::Text(text[from..r.start].to_string(), None));
            }
            self.0.push(Piece::Name {
                ids: ids.iter().copied().collect(),
                written: text[r.clone()].to_string(),
                pun,
                from: None,
            });
            from = r.end;
        }
        if from < range.end {
            self.0
                .push(Piece::Text(text[from..range.end].to_string(), None));
        }
    }

    /// Returns the term with each name held by id `id` of `space` also held by id `also` of it.
    pub(in crate::evolve) fn aliased(mut self, space: Space, id: u64, also: u64) -> Term {
        for p in &mut self.0 {
            if let Piece::Name { ids, .. } = p
                && ids.contains(&Obj { space, id })
                && !ids.contains(&Obj { space, id: also })
            {
                ids.push(Obj { space, id: also });
                ids.sort_unstable();
            }
        }
        self
    }

    /// Returns the term with each id a step of a revert created again replaced by the id `again`
    /// maps it to.
    pub(in crate::evolve) fn mapped(mut self, again: &Recreated) -> Term {
        for p in &mut self.0 {
            if let Piece::Name { ids, .. } = p {
                for Obj { space: s, id } in ids.iter_mut() {
                    if let Some(&to) = again.get(&Obj { space: *s, id: *id }) {
                        *id = to;
                    }
                }
                ids.sort_unstable();
                ids.dedup();
            }
        }
        self
    }

    /// Returns the term with each name spelled as `now` names its objects, a name none of whose
    /// objects `now` or `late` holds kept as written, and a pun whose name changes written as
    /// `name: variable`.
    ///
    /// Fail with the refusal of the inverse of operator text `of` when a name stands for an object
    /// `late` holds and `now` lacks, which a later migration dropped, or when the objects of one
    /// name now have different names.
    pub(in crate::evolve) fn spelled(
        &self,
        now: &BTreeMap<Obj, &str>,
        late: &Late,
        of: &str,
    ) -> Result<Written, String> {
        let mut out = Written::default();
        for p in &self.0 {
            match p {
                Piece::Copy { text, from } => out.append(Written {
                    text: text.clone(),
                    copies: vec![(0, from.clone())],
                }),
                Piece::Text(s, _)
                | Piece::Arm { text: s, .. }
                | Piece::Added { written: s, .. }
                | Piece::Dropped { written: s, .. } => out.push(s),
                Piece::Name {
                    ids, written, pun, ..
                } => {
                    if let Some(kind) = ids
                        .iter()
                        .filter(|i| !now.contains_key(i))
                        .find_map(|i| late.get(i))
                    {
                        return Err(dropped(of, word(*kind)));
                    }
                    let named: BTreeSet<&str> =
                        ids.iter().filter_map(|i| now.get(i)).copied().collect();
                    let mut named = named.into_iter();
                    match (named.next(), named.next()) {
                        (Some(n), None) if *pun && n != written => {
                            out.push(&format!("{n}: {written}"));
                        }
                        (Some(n), None) => out.push(n),
                        (Some(_), Some(_)) => {
                            return Err(format!(
                                "in the inverse of `{of}`, the name `{written}` stood for objects a later migration renamed apart"
                            ));
                        }
                        (None, _) => out.push(written),
                    }
                }
            }
        }
        Ok(out)
    }
}

impl<T: Into<Written>> From<T> for Term {
    fn from(text: T) -> Term {
        let mut t = Term::default();
        t.push(text);
        t
    }
}

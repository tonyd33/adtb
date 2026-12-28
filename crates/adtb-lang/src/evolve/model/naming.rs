use std::ops::Range;

use super::print::Printed;
use super::run::{Built, Run};
use super::*;
use crate::canon::{Names, TiedName};
use crate::span::{Diag, FileId, Span};

/// A copy of the migration's text not named yet.
#[derive(Clone, Debug)]
pub(super) struct PendingCopy {
    /// The range it copies.
    pub(super) from: Range<usize>,
    /// The names the last build that held it resolved in it, `None` when no build did.
    pub(super) names: Option<Names>,
    /// The declaration that last printed it, `None` when none its operator left did.
    pub(super) holder: Option<Item>,
    /// Whether that build left no name in its declaration but one of an expected relation variable.
    resolves: bool,
    /// Whether a build may name it otherwise than the last that named it did.
    stale: bool,
}

/// The names of the migration's text that the operators applied so far copy into the
/// declarations.
#[derive(Clone, Debug, Default)]
pub(super) struct Naming {
    names: Names,
    /// The copies not named yet: each range of the migration's text, the names the last build
    /// that held it resolved in it, `None` when no build did, and whether the declarations its
    /// operator left printed it.
    pending: Vec<PendingCopy>,
    /// The ranges of the migration's text each declaration, constructor and field copies.
    holders: BTreeMap<Holder, Vec<Range<usize>>>,
    /// The range of the migration's text each arm an operator wrote copies, by the arm's key.
    arms: BTreeMap<u64, Range<usize>>,
    /// The names a copy declares, or names outside its terms, as the build lifting it resolved
    /// them, by their ranges of the migration's text.
    declared: Names,
    /// Each copy the operators made.
    made: Vec<Range<usize>>,
    /// Each name of a copy a build held as the relation variable an operator adds, by that
    /// operator.
    ahead: Vec<(Range<usize>, Adder)>,
    /// A refusal at each copy whose names do not resolve, saying why.
    missing: Vec<Diag>,
}

/// A copy of the migration's text: the range it copies and the file holding it.
type Placed = (Range<usize>, FileId);

/// What holds a copy of the migration's text outside a term.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Holder {
    /// A declaration, one held as text by its [`Item::Held`] until it lifts.
    Decl(Item),
    /// A constructor, from its name through its record.
    Ctor(u64),
    /// A field, from its name through its delete action.
    Field(u64),
}

impl Naming {
    /// Returns the names of the copies, failing with each copy whose names do not resolve.
    pub(super) fn into_names(mut self) -> Result<Names, Vec<Diag>> {
        if !self.missing.is_empty() {
            return Err(self.missing);
        }
        for f in &self.made {
            self.names.copy(&self.declared, f.clone(), f.start);
        }
        Ok(self.names)
    }

    /// Note that operator `by` added relation variable `relation`, which each name held as what
    /// `by` adds names.
    pub(super) fn added(&mut self, by: Adder, relation: u64) {
        for (r, _) in self.ahead.iter().filter(|(_, b)| *b == by) {
            (self.names).tie(Span::new(r.start, r.end), Space::Shared, relation);
        }
    }

    /// Note that range `r` of the migration's text names what the name of `names` at `at` names.
    pub(super) fn declare(&mut self, r: Range<usize>, names: &Names, at: Range<usize>) {
        self.declared.rename(names, at, r, false);
    }

    /// Note that range `r` of the migration's text declares an object of module `module`.
    pub(super) fn declare_in(&mut self, r: Range<usize>, module: &str) {
        self.declared.declare(Span::new(r.start, r.end), module);
    }

    /// Returns the ranges of the migration's text `holder` copies.
    pub(super) fn origins(&self, holder: Holder) -> &[Range<usize>] {
        self.holders.get(&holder).map_or(&[], Vec::as_slice)
    }

    /// Note that `holder` copies each of `from`, ranges of the migration's text.
    pub(super) fn hold(&mut self, holder: Holder, from: impl IntoIterator<Item = Range<usize>>) {
        self.holders.entry(holder).or_default().extend(from);
    }

    /// Note that held declaration `held` lifted as declaration `item`.
    pub(super) fn lifted(&mut self, held: Item, item: Item) {
        let from = self.holders.remove(&Holder::Decl(held));
        self.hold(Holder::Decl(item), from.into_iter().flatten());
    }

    /// Note that the arm of key `key` copies `from` of the migration's text.
    pub(super) fn arm(&mut self, key: u64, from: Range<usize>) {
        self.arms.insert(key, from);
    }
}

/// Copy into `out` the names `names`, of a build of a declaration whose pieces copying the
/// migration's text `fine` lists, holds at each piece copying a range of `from`, onto that range.
fn harvest(out: &mut Names, names: &Names, fine: &[Fine], from: &Range<usize>) {
    for Fine {
        printed: p,
        copied: o,
        pun: kind,
    } in fine
    {
        if o.start < from.start || from.end < o.end {
            continue;
        }
        match kind {
            None => out.copy(names, p.clone(), o.start),
            Some(pun) => out.rename(names, p.clone(), o.clone(), *pun),
        }
    }
}

/// Returns whether `names`, of a build of a file holding declaration `p` after a header of `h`
/// bytes, resolve to an object a name of a term the copy `from` of the migration's text wrote
/// that no piece copying the migration's text prints. The copy wrote each term holding a piece
/// copying part of `from`, and each term holding no piece whose innermost holder copies `from`.
/// A name of an arm an operator wrote is that arm's.
fn unnamed(names: &Names, p: &Printed, h: usize, from: &Range<usize>) -> bool {
    let within = |r: &Range<usize>, n: &Range<usize>| r.start <= n.start && n.end <= r.end;
    names
        .ids_within(h..usize::MAX)
        .any(|TiedName { range: n, .. }| {
            let n = n.start - h..n.end - h;
            let fine = p.fine().iter().map(
                |Fine {
                     printed: r,
                     copied: o,
                     ..
                 }| (r, o),
            );
            let Some(t) = p
                .terms()
                .iter()
                .filter(|t| within(t, &n))
                .min_by_key(|t| t.len())
            else {
                return false;
            };
            if fine.clone().any(|(r, _)| within(r, &n))
                || p.arms().iter().any(|(_, r)| within(r, &n))
            {
                return false;
            }
            let mut copied = fine.filter(|(r, _)| within(t, r)).peekable();
            let holders = p
                .origins()
                .iter()
                .filter(|Origin { printed: r, .. }| within(r, &n));
            let inner = holders.clone().map(|o| o.printed.len()).min();
            match copied.peek() {
                Some(_) => copied.any(|(_, o)| within(from, o)),
                None => holders
                    .filter(|o| Some(o.printed.len()) == inner)
                    .any(|Origin { copied: o, .. }| o == from),
            }
        })
}

impl Model {
    /// Returns the range of the text of file `i` of a build of the declarations each piece of a
    /// term copying the migration's text takes there, with the range it copies.
    pub(super) fn origins_at(&self, i: usize) -> Vec<Fine> {
        let h = format!("module {}\n", self.decls[i].module).len();
        let fine = |Fine {
                        printed: p,
                        copied: from,
                        pun: kind,
                    }: &Fine| Fine {
            printed: h + p.start..h + p.end,
            copied: from.clone(),
            pun: *kind,
        };
        self.print_mapped(i).fine().iter().map(fine).collect()
    }

    /// Returns each of the copies `froms` of the migration's text the declarations at `among` hold,
    /// with the first file holding it: whole, or a piece of a term copying part of it. Returns too
    /// each of these declarations as printed.
    fn copies<'a>(
        &self,
        among: impl IntoIterator<Item = usize>,
        froms: impl Iterator<Item = &'a Range<usize>>,
    ) -> (Vec<Placed>, BTreeMap<FileId, Printed>) {
        let printed: BTreeMap<_, _> = (among.into_iter())
            .map(|i| (FileId::at(i), self.print_mapped(i)))
            .collect();
        let holds = |p: &Printed, from: &Range<usize>| {
            p.origins().iter().any(|Origin { copied: f, .. }| f == from)
                || (p.fine().iter())
                    .any(|f| from.start <= f.copied.start && f.copied.end <= from.end)
        };
        let at = |from: &Range<usize>| printed.iter().find(|(_, p)| holds(p, from));
        let placed = |from: &Range<usize>| Some((from.clone(), *at(from)?.0));
        let placed = froms.filter_map(placed).collect();
        (placed, printed)
    }

    /// Name the copies of the migration's text the operator just applied to `before` made in the
    /// declarations it leaves, and those of earlier operators still unnamed once those
    /// declarations resolve every name the copy's declaration writes.
    pub(super) fn name_copies(&mut self, before: &Model, run: &mut Run) {
        let mut made = run.copies().to_vec();
        made.dedup();
        let pending = self
            .naming
            .pending
            .iter()
            .map(|PendingCopy { from: f, .. }| f);
        let touched = self.touched(before).map(|mut touched| {
            touched.extend((self.decls.len().min(before.decls.len()))..self.decls.len());
            touched
        });
        let stale = self.stale(before, touched.as_ref());
        let among = touched.map(|mut among| {
            let held = self.naming.pending.iter().zip(&stale);
            let held = held.filter_map(|(p, stale)| p.holder.filter(|_| *stale));
            among.extend(held.filter_map(|item| self.decl_at(item)));
            among
        });
        let among = among.unwrap_or_else(|| (0..self.decls.len()).collect());
        let (placed, printed) = self.copies(among, made.iter().chain(pending));
        let mut naming = Arc::unwrap_or_clone(std::mem::take(&mut self.naming));
        for (p, stale) in naming.pending.iter_mut().zip(stale) {
            p.stale = stale;
        }
        let at = |from: &Range<usize>| {
            let (_, file) = placed.iter().find(|(f, _)| f == from)?;
            Some(self.decls[file.get() as usize].item)
        };
        (naming.pending).extend(made.iter().map(|from| PendingCopy {
            from: from.clone(),
            names: None,
            holder: at(from),
            resolves: false,
            stale: true,
        }));
        naming.made.extend(made.iter().cloned());
        if let Ok((built, _)) = self.built(&[], &run.ahead(self)) {
            let new_text = run.is_new_text();
            self.name_pending(
                &mut naming,
                &built,
                &placed,
                &printed,
                &made,
                false,
                new_text,
            );
        } else {
            naming.pending.iter_mut().for_each(|p| p.stale = true);
        }
        self.naming = Arc::new(naming);
    }

    /// Returns whether a build may name each pending copy otherwise than the last that named it
    /// did, `touched` the declarations that `before` does not hold as they are: its declaration is
    /// one, or what a name of it waits for may be declared by one.
    fn stale(&self, before: &Model, touched: Option<&BTreeSet<usize>>) -> Vec<bool> {
        let pending = &self.naming.pending;
        let Some(touched) = touched else {
            return vec![true; pending.len()];
        };
        let takes = |d: &Decl| {
            let mut waits = self.ahead.iter().filter(|e| e.added == Added::Not);
            waits.any(|e| *e.module == *d.module && *e.name == *self.decl_name(d.item))
        };
        let selects =
            |&i: &usize| i < before.decls.len() || matches!(self.decls[i].item, Item::Set(_));
        let taken = touched.iter().any(|&i| takes(&self.decls[i]));
        let selects = touched.iter().any(selects);
        let items: BTreeSet<Item> = touched.iter().map(|&i| self.decls[i].item).collect();
        let stale = |p: &PendingCopy| {
            p.stale
                || taken
                || selects && !p.resolves
                || p.holder.is_none_or(|h| items.contains(&h))
        };
        pending.iter().map(stale).collect()
    }

    /// Name the copies still unnamed in the declarations the migration leaves.
    pub(super) fn name_late(&mut self, new_text: bool) {
        if self.naming.pending.is_empty() {
            return;
        }
        let (placed, printed) = self.copies(
            0..self.decls.len(),
            self.naming
                .pending
                .iter()
                .map(|PendingCopy { from: f, .. }| f),
        );
        let mut naming = Arc::unwrap_or_clone(std::mem::take(&mut self.naming));
        match self.built(&[], &[]) {
            Ok((built, _)) => {
                self.name_pending(&mut naming, &built, &placed, &printed, &[], true, new_text);
            }
            Err(_) => naming
                .missing
                .extend(naming.pending.drain(..).map(|PendingCopy { from, .. }| {
                Diag::new(
                    Span::new(from.start, from.end),
                    "the migration's result does not build, so this operand's names do not resolve",
                )
            })),
        }
        self.naming = Arc::new(naming);
    }

    /// Name each pending copy of `naming` whose declaration `built` resolves every name of, or
    /// every one when `last`, and hold for the others the names `built` resolves in them, naming
    /// a copy of `made` by them too. Name each `placed` lacks by the names held for it, noting it
    /// as missing when none are. When `new_text`, note as missing each copy `built` resolves a
    /// name of that no piece copying the migration's text prints, the declarations printed as
    /// `printed`. But for `last`, leave each copy that is not stale as it is held.
    fn name_pending(
        &self,
        naming: &mut Naming,
        built: &Built,
        placed: &[Placed],
        printed: &BTreeMap<FileId, Printed>,
        made: &[Range<usize>],
        last: bool,
        new_text: bool,
    ) {
        let mut kept = Vec::new();
        for p in std::mem::take(&mut naming.pending) {
            if !last && !p.stale {
                compared!(NAMED, {
                    let at = p.holder.and_then(|h| self.decl_at(h));
                    let at = at.expect("a copy that is not stale lies in a declaration");
                    let mut now = Names::default();
                    let names = built.names(FileId::at(at));
                    harvest(&mut now, &names, &self.origins_at(at), &p.from);
                    assert_eq!(Some(&now), p.names.as_ref(), "{:?} named again", p.from);
                });
                kept.push(p);
                continue;
            }
            let PendingCopy {
                from,
                names: named,
                holder,
                ..
            } = p;
            let Some(&(_, file)) = placed.iter().find(|(f, _)| *f == from) else {
                let why = match named {
                    Some(names) => {
                        naming.names.extend(names);
                        continue;
                    }
                    None if holder.is_some() => {
                        "a later operator of the migration rewrites the declaration this operand was written into before any build named it, so its names do not resolve"
                    }
                    None => {
                        "no declaration the operator writing this operand leaves holds it, so its names do not resolve"
                    }
                };
                naming
                    .missing
                    .push(Diag::new(Span::new(from.start, from.end), why));
                continue;
            };
            let (names, fine) = (built.names(file), self.origins_at(file.get() as usize));
            let mut held = Names::default();
            harvest(&mut held, &names, &fine, &from);
            let h = format!("module {}\n", self.decls[file.get() as usize].module).len();
            if new_text && unnamed(&names, &printed[&file], h, &from) {
                let why = "an operator rewrote a name of this operand's text in the declarations without the text it copies, so its names do not resolve";
                naming
                    .missing
                    .push(Diag::new(Span::new(from.start, from.end), why));
                continue;
            }
            let ahead = built.ahead_ranges(file);
            let resolves = names.all_resolve_but(|s| ahead.iter().any(|(r, _)| *r == s));
            let waits = !resolves || !ahead.is_empty();
            for (r, by) in ahead {
                let at = term::fine_at(&fine, &r, false);
                let at = at.filter(|o| from.start <= o.start && o.end <= from.end);
                naming.ahead.extend(at.map(|o| (o, by)));
            }
            if !last && waits {
                if made.contains(&from) {
                    naming.names.extend(held.clone());
                }
                kept.push(PendingCopy {
                    from,
                    names: Some(held),
                    holder: Some(self.decls[file.get() as usize].item),
                    resolves,
                    stale: false,
                });
                continue;
            }
            naming.names.extend(held);
        }
        naming.pending = kept;
    }

    /// Name arm `key`, which `built` holds at `range` of file `file`, when an operator of the
    /// migration wrote it.
    pub(super) fn name_arm(&mut self, built: &Built, key: u64, file: FileId, range: Range<usize>) {
        let naming = Arc::make_mut(&mut self.naming);
        if let Some(from) = naming.arms.remove(&key) {
            naming.names.copy(&built.names(file), range, from.start);
        }
    }
}

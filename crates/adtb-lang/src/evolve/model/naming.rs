use std::ops::Range;

use super::run::{Built, Run};
use super::*;
use crate::canon::Names;
use crate::span::{Diag, FileId, Span};

/// The names of the migration's text that the operators applied so far copy into the
/// declarations.
#[derive(Clone, Debug, Default)]
pub(super) struct Naming {
    names: Names,
    /// The copies not named yet: each range of the migration's text, the names the last build
    /// that held it resolved in it, `None` when no build did, and whether the declarations its
    /// operator left printed it.
    pending: Vec<(Range<usize>, Option<Names>, bool)>,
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
            (self.names).tie(Span::new(r.start, r.end), (Space::Shared, relation));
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
    for (p, o, kind) in fine {
        if o.start < from.start || from.end < o.end {
            continue;
        }
        match kind {
            None => out.copy(names, p.clone(), o.start),
            Some(pun) => out.rename(names, p.clone(), o.clone(), *pun),
        }
    }
}

/// Returns whether file `file` of `built`, whose names are `names`, writes a name `built` does not
/// resolve to an object: one it does not declare, or a relation variable a later operator adds.
fn waits(built: &Built, file: FileId, names: &Names) -> bool {
    !names.all_resolve() || !built.ahead_ranges(file).is_empty()
}

impl Model {
    /// Returns the range of the text of file `i` of a build of the declarations each copy of the
    /// migration's text takes there, and each piece of a term copying it, with the range it
    /// copies.
    pub(super) fn origins_at(&self, i: usize) -> (Vec<Origin>, Vec<Fine>) {
        let h = format!("module {}\n", self.decls[i].module).len();
        let printed = self.print_mapped(i);
        let at = |(p, from): &Origin| (h + p.start..h + p.end, from.clone());
        let fine = |(p, from, kind): &Fine| (h + p.start..h + p.end, from.clone(), *kind);
        (
            printed.origins().iter().map(at).collect(),
            printed.fine().iter().map(fine).collect(),
        )
    }

    /// Returns each of the copies `froms` of the migration's text the declarations hold, with
    /// the first file holding it: whole, or a piece of a term copying part of it.
    fn copies<'a>(&self, froms: impl Iterator<Item = &'a Range<usize>>) -> Vec<Placed> {
        let printed: Vec<_> = (0..self.decls.len()).map(|i| self.origins_at(i)).collect();
        let holds = |(whole, fine): &(Vec<Origin>, Vec<Fine>), from: &Range<usize>| {
            whole.iter().any(|(_, f)| f == from)
                || (fine.iter()).any(|(_, o, _)| from.start <= o.start && o.end <= from.end)
        };
        let at = |from: &Range<usize>| printed.iter().position(|p| holds(p, from));
        let placed = |from: &Range<usize>| Some((from.clone(), FileId(at(from)? as u32)));
        froms.filter_map(placed).collect()
    }

    /// Name the copies of the migration's text the operator just applied made in the
    /// declarations it leaves, and those of earlier operators still unnamed once those
    /// declarations resolve every name the copy's declaration writes.
    pub(super) fn name_copies(&mut self, run: &mut Run) {
        let mut made = run.copies().to_vec();
        made.dedup();
        let pending = self.naming.pending.iter().map(|(f, ..)| f);
        let placed = self.copies(made.iter().chain(pending));
        let mut naming = std::mem::take(&mut self.naming);
        let at = |from: &Range<usize>| placed.iter().any(|(f, _)| f == from);
        (naming.pending).extend(made.iter().map(|from| (from.clone(), None, at(from))));
        naming.made.extend(made.iter().cloned());
        if let Ok((built, _)) = self.built(&[], &run.ahead(self)) {
            self.name_pending(&mut naming, &built, (&placed, &made), false);
        }
        self.naming = naming;
    }

    /// Name the copies still unnamed in the declarations the migration leaves.
    pub(super) fn name_late(&mut self) {
        if self.naming.pending.is_empty() {
            return;
        }
        let placed = self.copies(self.naming.pending.iter().map(|(f, ..)| f));
        let mut naming = std::mem::take(&mut self.naming);
        match self.built(&[], &[]) {
            Ok((built, _)) => self.name_pending(&mut naming, &built, (&placed, &[]), true),
            Err(_) => naming
                .missing
                .extend(naming.pending.drain(..).map(|(from, ..)| {
                Diag::new(
                    Span::new(from.start, from.end),
                    "the migration's result does not build, so this operand's names do not resolve",
                )
            })),
        }
        self.naming = naming;
    }

    /// Name each pending copy of `naming` whose declaration `built` resolves every name of, or
    /// every one when `last`, and hold for the others the names `built` resolves in them, naming
    /// a copy of `made` by them too. Name each `placed` lacks by the names held for it, noting it
    /// as missing when none are.
    fn name_pending(
        &self,
        naming: &mut Naming,
        built: &Built,
        (placed, made): (&[Placed], &[Range<usize>]),
        last: bool,
    ) {
        let mut kept = Vec::new();
        for (from, named, was_placed) in std::mem::take(&mut naming.pending) {
            let Some(&(_, file)) = placed.iter().find(|(f, _)| *f == from) else {
                let why = match named {
                    Some(names) => {
                        naming.names.extend(names);
                        continue;
                    }
                    None if was_placed => {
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
            let (names, (_, fine)) = (built.names(file), self.origins_at(file.0 as usize));
            let mut held = Names::default();
            harvest(&mut held, &names, &fine, &from);
            for (r, by) in built.ahead_ranges(file) {
                let at = term::fine_at(&fine, &r, false);
                let at = at.filter(|o| from.start <= o.start && o.end <= from.end);
                naming.ahead.extend(at.map(|o| (o, by)));
            }
            if !last && waits(built, file, &names) {
                if made.contains(&from) {
                    naming.names.extend(held.clone());
                }
                kept.push((from, Some(held), was_placed));
                continue;
            }
            naming.names.extend(held);
        }
        naming.pending = kept;
    }

    /// Name arm `key`, which `built` holds at `range` of file `file`, when an operator of the
    /// migration wrote it.
    pub(super) fn name_arm(&mut self, built: &Built, key: u64, file: FileId, range: Range<usize>) {
        if let Some(from) = self.naming.arms.remove(&key) {
            (self.naming.names).copy(&built.names(file), range, from.start);
        }
    }
}

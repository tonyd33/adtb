use std::ops::Range;

use super::run::{Built, Run};
use super::*;
use crate::ast::{self, Operator, OperatorKind, RelationClause};
use crate::canon::Names;
use crate::evolve::{Resolved, ResolvedOp};
use crate::lex::{Tok, lex};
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
    /// A refusal at each copy whose names do not resolve, saying why.
    missing: Vec<Diag>,
    /// The migration's text.
    text: Arc<str>,
    /// Each constructor a split or merge of the migration replaced, by name, with the ids of its
    /// products.
    split: Vec<(String, Vec<u64>)>,
    /// The `default` clauses of each relation declaration an operator copies, by the start of
    /// the copy.
    defaults: BTreeMap<usize, Vec<WrittenDefault>>,
}

/// A `default` clause of a relation declaration: the range of the clause, the range of its value
/// and the ids of the fields it fills.
#[derive(Clone, Debug)]
struct WrittenDefault {
    clause: Range<usize>,
    value: Range<usize>,
    fields: Vec<u64>,
}

/// Returns the `default` clauses of relation declaration `r`, each range as `r`'s spans give it,
/// with the fields `fields` gives each, in clause order.
fn written_defaults(r: &ast::RelationDecl, fields: &[Vec<u64>]) -> Vec<WrittenDefault> {
    r.clauses
        .iter()
        .zip(r.clauses.spans())
        .filter_map(|(c, span)| match c {
            RelationClause::Default { value, .. } => Some((span.range(), value)),
            _ => None,
        })
        .zip(fields)
        .map(|((clause, value), fields)| WrittenDefault {
            clause,
            value: match value {
                ast::DefaultValue::Generate(g) => g.span.range(),
                ast::DefaultValue::Expr(e) => e.span.range(),
            },
            fields: fields.clone(),
        })
        .collect()
}

/// Copy as [`copy_tokens`] does, the `default` clauses of a relation declaration aside when
/// `ours` lists those of the copy: the declaration `decl` prints its defaults in an order and
/// grouping of its own, each clause filling the fields `printed` lists, so each clause of `ours`
/// takes the names of the value of each clause of `decl` filling one of its fields.
fn copy_decl(
    (out, missing): (&mut Names, &mut Vec<Diag>),
    names: &Names,
    (text, range, decl, printed): (&str, Range<usize>, Option<&ast::Decl>, &[Vec<u64>]),
    (migration, from, ours): (&str, Range<usize>, Option<&[WrittenDefault]>),
    split: &[(String, Vec<u64>)],
) {
    let (Some(ours), Some(ast::Decl::Relation(rd))) = (ours, decl) else {
        let theirs = (text, range);
        copy_tokens(
            (out, missing),
            names,
            theirs,
            (migration, from),
            split,
            [&[], &[]],
        );
        return;
    };
    let theirs = written_defaults(rd, printed);
    let cut: [Vec<Range<usize>>; 2] = [
        theirs.iter().map(|w| w.clause.clone()).collect(),
        ours.iter().map(|w| w.clause.clone()).collect(),
    ];
    let whole = ((text, range), (migration, from));
    copy_tokens(
        (out, missing),
        names,
        whole.0,
        whole.1,
        split,
        [&cut[0], &cut[1]],
    );
    for w in ours {
        let found: Vec<&WrittenDefault> = theirs
            .iter()
            .filter(|t| t.fields.iter().any(|f| w.fields.contains(f)))
            .collect();
        if found.is_empty() {
            missing.push(Diag::new(
                Span::new(w.clause.start, w.clause.end),
                "the declarations do not hold this operand as written, so its names do not resolve",
            ));
        }
        for t in found {
            copy_tokens(
                (out, missing),
                names,
                (text, t.value.clone()),
                (migration, w.value.clone()),
                split,
                [&[], &[]],
            );
        }
    }
}

/// A copy of the migration's text: the range it copies, the file holding it and the range of
/// that file's text it takes.
type Placed = (Range<usize>, FileId, Range<usize>);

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
    /// Returns the naming of the copies of migration text `text`, none named yet.
    pub(super) fn of(text: &str) -> Naming {
        Naming {
            text: text.into(),
            ..Naming::default()
        }
    }

    /// Returns the names of the copies, failing with each copy whose names do not resolve.
    pub(super) fn into_names(self) -> Result<Names, Vec<Diag>> {
        if self.missing.is_empty() {
            Ok(self.names)
        } else {
            Err(self.missing)
        }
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

/// Copy into `out` the names `names` holds at each token of `range` of `text`, onto the token of
/// `range` of `migration` at the same place. Push onto `missing` a refusal at `from` when the
/// ranges do not hold the same tokens.
/// The tokens inside a range of `cut`, of `text` first and of `migration` second, take no part.
///
/// A name of `migration` of a constructor `split` replaced may stand where `text` holds names
/// `names` resolves to its products, one or several between `|`, parenthesized or not; it names
/// them all. Within one parenthesized selection, a later `| C` of such a constructor with the
/// same products names nothing.
fn copy_tokens(
    (out, missing): (&mut Names, &mut Vec<Diag>),
    names: &Names,
    (text, range): (&str, Range<usize>),
    (migration, from): (&str, Range<usize>),
    split: &[(String, Vec<u64>)],
    cut: [&[Range<usize>]; 2],
) {
    let toks = |s: &str, r: &Range<usize>, cut: &[Range<usize>]| -> Vec<(String, Range<usize>)> {
        lex(&s[r.clone()])
            .0
            .into_iter()
            .filter(|t| t.tok != Tok::Eof)
            .map(|t| {
                let x = t.span.range();
                (
                    s[r.start + x.start..r.start + x.end].to_string(),
                    r.start + x.start..r.start + x.end,
                )
            })
            .filter(|(_, x)| !cut.iter().any(|c| c.start <= x.start && x.end <= c.end))
            .collect()
    };
    let (theirs, ours) = (toks(text, &range, cut[0]), toks(migration, &from, cut[1]));
    let mut pairs = Vec::new();
    let mut retyped = Vec::new();
    let mut i = 0;
    let (mut k, mut named) = (0, Vec::new());
    while let Some((word, a)) = ours.get(k) {
        k += 1;
        if matches!(word.as_str(), "(" | ")") {
            named.clear();
        }
        let next = ours.get(k).map(|(n, _)| n);
        let skip = |(c, p): &(String, Vec<u64>)| Some(c) == next && named.contains(&p);
        if word == "|" && split.iter().any(skip) {
            k += 1;
            continue;
        }
        if theirs.get(i).is_some_and(|(t, _)| t == word) {
            pairs.push((theirs[i].1.clone(), a.clone()));
            i += 1;
            continue;
        }
        let Some(((spans, took), products)) = (split.iter().filter(|(c, _)| c == word))
            .find_map(|(_, p)| Some((products_at(&theirs[i.min(theirs.len())..], p, names)?, p)))
        else {
            i = usize::MAX;
            break;
        };
        retyped.push((spans, a.clone()));
        named.push(products);
        i += took;
    }
    if i != theirs.len() {
        missing.push(Diag::new(
            Span::new(from.start, from.end),
            "the declarations do not hold this operand as written, so its names do not resolve",
        ));
        return;
    }
    for (b, a) in pairs {
        out.copy(names, b, a.start);
    }
    for (spans, a) in retyped {
        out.gather(names, &spans, a);
    }
}

/// Returns the range of each product name `toks` starts with, as `P`, `P | Q` or `(P | Q)` with
/// every name one `names` resolves to one of `products`, and the number of tokens they take.
/// Unparenthesized, the products end before a `|` followed by a name not among them.
fn products_at(
    toks: &[(String, Range<usize>)],
    products: &[u64],
    names: &Names,
) -> Option<(Vec<Range<usize>>, usize)> {
    let product = |(_, r): &(String, Range<usize>)| {
        let ids = names.ids_within(r.clone()).find(|(x, _, _)| x == r);
        ids.is_some_and(|(_, ids, _)| products.iter().any(|&p| ids.contains(&(Space::Shared, p))))
    };
    let open = toks.first().is_some_and(|(t, _)| t == "(");
    let mut at = usize::from(open);
    let mut spans = Vec::new();
    loop {
        let tok = toks.get(at)?;
        if !product(tok) {
            return None;
        }
        spans.push(tok.1.clone());
        at += 1;
        if toks.get(at).is_none_or(|(t, _)| t != "|") {
            break;
        }
        if !open && toks.get(at + 1).is_none_or(|next| !product(next)) {
            break;
        }
        at += 1;
    }
    if open {
        if toks.get(at)?.0 != ")" {
            return None;
        }
        at += 1;
    }
    Some((spans, at))
}

/// Returns whether file `file` of `built`, whose names are `names`, writes a name `built` does not
/// resolve to an object: one it does not declare, or a relation variable a later operator adds.
fn waits(built: &Built, file: FileId, names: &Names) -> bool {
    !names.all_resolve() || !built.ahead_ranges(file).is_empty()
}

impl Model {
    /// Returns the range of the text of file `i` of a build of the declarations each copy of the
    /// migration's text takes there, with the range it copies.
    pub(super) fn origins_at(&self, i: usize) -> Vec<Origin> {
        let h = format!("module {}\n", self.decls[i].module).len();
        let at = |(p, from): &Origin| (h + p.start..h + p.end, from.clone());
        self.print_mapped(i).origins().iter().map(at).collect()
    }

    /// Returns each copy of the migration's text the declarations hold: the range it copies, and
    /// the first file holding it with the range of that file's text its printed ranges span.
    fn copies(&self) -> Vec<Placed> {
        let mut out: Vec<Placed> = Vec::new();
        for i in 0..self.decls.len() {
            for (p, from) in self.origins_at(i) {
                match out.iter_mut().find(|(f, ..)| *f == from) {
                    Some((_, file, r)) if file.0 as usize == i => {
                        *r = r.start.min(p.start)..r.end.max(p.end);
                    }
                    Some(_) => {}
                    None => out.push((from, FileId(i as u32), p)),
                }
            }
        }
        out
    }

    /// Name the copies of the migration's text operator `op`, resolved as `resolved`, made in
    /// the declarations it leaves, and those of earlier operators still unnamed once those
    /// declarations resolve every name the copy's declaration writes.
    pub(super) fn name_copies(&mut self, run: &mut Run, op: &Operator, resolved: &ResolvedOp) {
        let mut made = run.copies().to_vec();
        made.dedup();
        let sources = match &op.kind {
            OperatorKind::SplitConstructor { path, .. } => std::slice::from_ref(&path.ctor),
            OperatorKind::MergeConstructor { sel, .. } => sel.idents(),
            _ => &[],
        };
        let products: Vec<u64> = (self.naming.holders.iter())
            .filter_map(|(h, from)| match h {
                Holder::Ctor(c) if from.iter().any(|f| made.contains(f)) => Some(*c),
                _ => None,
            })
            .collect();
        (self.naming.split).extend(sources.iter().map(|s| (s.text.clone(), products.clone())));
        if let (OperatorKind::AddRelation(r), Resolved::AddRelation { relation, .. }) =
            (&op.kind, &resolved.op)
        {
            let fields = self.written_default_fields(*relation, r);
            let start = r.span.start as usize;
            self.naming
                .defaults
                .insert(start, written_defaults(r, &fields));
        }
        let placed = self.copies();
        let mut naming = std::mem::take(&mut self.naming);
        let at = |from: &Range<usize>| placed.iter().any(|(f, ..)| f == from);
        (naming.pending).extend(made.iter().map(|from| (from.clone(), None, at(from))));
        if let Ok((built, _)) = self.built(&[], &run.ahead(self)) {
            self.name_pending(&mut naming, &built, (&placed, &made), run.text(), false);
        }
        self.naming = naming;
    }

    /// Name the copies still unnamed in the declarations the migration leaves.
    pub(super) fn name_late(&mut self, run: &mut Run) {
        if self.naming.pending.is_empty() {
            return;
        }
        let placed = self.copies();
        let mut naming = std::mem::take(&mut self.naming);
        match self.built(&[], &[]) {
            Ok((built, _)) => {
                self.name_pending(&mut naming, &built, (&placed, &[]), run.text(), true);
            }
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
        migration: &str,
        last: bool,
    ) {
        let mut kept = Vec::new();
        for (from, named, was_placed) in std::mem::take(&mut naming.pending) {
            let Some((_, file, span)) = placed.iter().find(|(f, ..)| *f == from) else {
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
            let (file, fresh) = (*file, made.contains(&from));
            let names = built.names(file);
            let printed = self.printed_defaults(file, span);
            if !last && waits(built, file, &names) {
                let (mut held, mut unpaired) = (Names::default(), Vec::new());
                copy_decl(
                    (&mut held, &mut unpaired),
                    &names,
                    (built.text(file), span.clone(), built.decl(file), &printed),
                    (
                        migration,
                        from.clone(),
                        naming.defaults.get(&from.start).map(|w| &w[..]),
                    ),
                    &naming.split,
                );
                if fresh {
                    naming.names.extend(held.clone());
                    naming.missing.extend(unpaired.clone());
                }
                let named = named.or(fresh.then(Names::default));
                kept.push((
                    from,
                    unpaired.is_empty().then_some(held).or(named),
                    was_placed,
                ));
                continue;
            }
            let ours = naming.defaults.get(&from.start).cloned();
            copy_decl(
                (&mut naming.names, &mut naming.missing),
                &names,
                (built.text(file), span.clone(), built.decl(file), &printed),
                (migration, from, ours.as_deref()),
                &naming.split,
            );
        }
        naming.pending = kept;
    }

    /// Returns the fields each `default` clause of the declaration of file `file` fills, as
    /// printed, when `span` is the whole declaration of a relation variable; none otherwise.
    fn printed_defaults(&self, file: FileId, span: &Range<usize>) -> Vec<Vec<u64>> {
        let i = file.0 as usize;
        let whole = span.start == format!("module {}\n", self.decls[i].module).len();
        match self.decls[i].item {
            Item::Relation(r) if whole => self.default_clause_fields(r),
            _ => Vec::new(),
        }
    }

    /// Name arm `key`, which `built` holds at `range` of file `file`, when an operator of the
    /// migration wrote it.
    pub(super) fn name_arm(&mut self, built: &Built, key: u64, file: FileId, range: Range<usize>) {
        let Some(from) = self.naming.arms.remove(&key) else {
            return;
        };
        let names = built.names(file);
        let text = self.naming.text.clone();
        let naming = &mut self.naming;
        copy_tokens(
            (&mut naming.names, &mut naming.missing),
            &names,
            (built.text(file), range),
            (&text, from),
            &naming.split,
            [&[], &[]],
        );
    }
}

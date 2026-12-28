use std::collections::{BTreeMap, HashMap};

use adtb_lang::kernel::{Build, Form, Kind, Terms, Tm, Var, Write};
use adtb_lang::schema::{Generator, Schema};
use adtb_lang::types::{RelId, Ty};

use crate::exec::Val;

use super::Broken;

/// What each placeholder stands for, by its number.
pub(super) type Occurrences = BTreeMap<u32, Occurrence>;

#[derive(Clone, Copy, Debug)]
pub(super) struct Occurrence {
    pub(super) generator: Generator,
    pub(super) rel: RelId,
    /// Whether it draws one value for each row holding it of the set it is in, and not one for
    /// each value of its scope.
    by_row: bool,
}

/// Returns `t` with each path to a `Fresh` given its own placeholder, numbered, over the
/// variables bound around it but a fixpoint's own, so that its value is one per evaluation and
/// one across a fixpoint's rounds. Adds the placeholders' numbers to `out`. `outer` holds the
/// variables bound around `t`.
///
/// A set of rows with omitted fields is the set of the records given: its placeholders in one
/// field of its rows are one placeholder, over the variables bound around the set, so two rows
/// given alike are one element until [`fill`] draws a value for each. The rows of a
/// `rejects into`, and every row when `by_record`, are filled for each record of their source.
pub(super) fn rewrite(
    schema: &Schema,
    terms: &mut Terms,
    t: Tm,
    outer: &[Var],
    by_record: bool,
    out: &mut Occurrences,
) -> Tm {
    let mut walk = Walk {
        schema,
        terms,
        scope: outer.to_vec(),
        memo: HashMap::new(),
        numbers: HashMap::new(),
        sets: 0,
        out,
    };
    let within = if by_record {
        Within::Records
    } else {
        Within::Term
    };
    walk.term(t, within)
}

fn holds_fresh(terms: &Terms, t: Tm, memo: &mut HashMap<Tm, bool>) -> bool {
    if let Some(&h) = memo.get(&t) {
        return h;
    }
    if let Kind::Block(..) = terms.kind(t) {
        let mut statements = Vec::new();
        let mut at = t;
        while let Kind::Block(w, k) = *terms.kind(at) {
            statements.push((at, w));
            at = k;
        }
        let mut h = holds_fresh(terms, at, memo);
        for (block, w) in statements.into_iter().rev() {
            h = holds_fresh(terms, w, memo) || h;
            memo.insert(block, h);
        }
        return h;
    }
    let h = terms.kind(t).is_fresh()
        || terms
            .children(t)
            .into_iter()
            .any(|c| holds_fresh(terms, c, memo));
    memo.insert(t, h);
    h
}

/// Where a walk is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Within {
    /// Outside a set of rows.
    Term,
    /// In the elements of the set of rows numbered `set`, `outer` variables bound around it.
    Rows { set: u32, outer: usize },
    /// In a write that fills its rows for each record of their source.
    Records,
}

struct Walk<'a> {
    schema: &'a Schema,
    terms: &'a mut Terms,
    scope: Vec<Var>,
    memo: HashMap<Tm, bool>,
    /// The placeholder of each field of the rows of each set.
    numbers: HashMap<(u32, Generator, RelId, String), u32>,
    sets: u32,
    out: &'a mut Occurrences,
}

impl Walk<'_> {
    fn placeholder(
        &mut self,
        generator: Generator,
        rel: RelId,
        row: Option<(u32, usize, &str)>,
    ) -> Tm {
        let next = u32::try_from(self.terms.len()).expect("an arena of fewer than 2^32 nodes");
        let (occurrence, bound) = match row {
            Some((set, outer, field)) => {
                let field = (set, generator, rel, field.to_owned());
                (*self.numbers.entry(field).or_insert(next), outer)
            }
            None => (next, self.scope.len()),
        };
        self.out.insert(
            occurrence,
            Occurrence {
                generator,
                rel,
                by_row: row.is_some(),
            },
        );
        let mut b = Build::new(self.schema, self.terms);
        let scope = self.scope[..bound].iter().map(|v| b.var(*v)).collect();
        b.placeholder(occurrence, generator, rel, scope)
    }

    fn term(&mut self, t: Tm, mut within: Within) -> Tm {
        if !holds_fresh(self.terms, t, &mut self.memo) {
            return t;
        }
        if let Some((g, r)) = self.terms.kind(t).as_fresh() {
            return self.placeholder(g, r, None);
        }
        if let Kind::Block(..) = self.terms.kind(t) {
            let mut statements = Vec::new();
            let mut at = t;
            while let Kind::Block(w, k) = *self.terms.kind(at) {
                let ty = self.terms.ty(at).clone();
                statements.push((self.term(w, within), ty));
                at = k;
            }
            let rest = self.term(at, within);
            let mut b = Build::new(self.schema, self.terms);
            return statements
                .into_iter()
                .rev()
                .fold(rest, |k, (w, ty)| b.block(w, k, ty));
        }
        if within == Within::Term && matches!(self.terms.ty(t), Ty::Set(_)) {
            self.sets += 1;
            within = Within::Rows {
                set: self.sets,
                outer: self.scope.len(),
            };
        }
        let kind = self.terms.kind(t).clone();
        let apart = match within {
            Within::Records => Within::Records,
            _ if matches!(kind.write(), Some(Write::Rejects { .. })) => Within::Records,
            Within::Term | Within::Rows { .. } => Within::Term,
        };
        let names = kind.as_ctor().map(|(_, fields)| fields);
        let cs = self.terms.children(t);
        let mut new = Vec::with_capacity(cs.len());
        for (i, (c, b)) in cs.iter().zip(kind.bound()).enumerate() {
            let filled = match (within, names, self.terms.kind(*c).as_fresh()) {
                (Within::Rows { set, outer }, Some(fields), Some((g, r))) => {
                    Some(self.placeholder(g, r, Some((set, outer, &fields[i].0))))
                }
                _ => None,
            };
            if let Some(p) = filled {
                new.push(p);
                continue;
            }
            let element = match kind.form() {
                Form::For(..) | Form::Let(..) | Form::If(..) | Form::Case(..) => i > 0,
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::LetBang(..)
                | Form::Block(..)
                | Form::Whole => !kind.is_write(),
            };
            let n = self.scope.len();
            if !kind.is_fix() {
                self.scope.extend(b);
            }
            new.push(self.term(*c, if element { within } else { apart }));
            self.scope.truncate(n);
        }
        Build::new(self.schema, self.terms).rebuild_kept(t, &new)
    }
}

/// Returns `v` with every placeholder replaced by the value `draw` gives it.
pub(super) fn fill<E>(v: Val, draw: &mut Draw<'_, E>) -> Result<Val, E> {
    fill_in(v, None, draw)
}

fn fill_in<E>(v: Val, row: Option<&Val>, draw: &mut Draw<'_, E>) -> Result<Val, E> {
    let mut all = |vs: &mut dyn Iterator<Item = &Val>| -> Result<Vec<Val>, E> {
        vs.map(|x| fill_in(x.clone(), row, draw)).collect()
    };
    Ok(match v {
        p @ Val::Placeholder { occurrence, .. } => draw(occurrence, &p, row)?,
        Val::Set(s) => Val::set(
            (s.iter())
                .map(|x| fill_in(x.clone(), Some(x), draw))
                .collect::<Result<_, _>>()?,
        ),
        Val::Record(fs) => Val::record(all(&mut fs.iter())?),
        Val::Ctor(c, fs) => Val::ctor(c, all(&mut fs.iter())?),
        Val::List(xs) => Val::List(all(&mut xs.iter())?.into()),
        v => v,
    })
}

impl Occurrence {
    /// Returns what tells the value `p` stands for in `row` from any other: `p`, over its scope,
    /// where it draws by row, the row, and the position of the `record` it is filled for, where
    /// each record of a source is filled on its own.
    ///
    /// Fail with `Broken::DrawnOutsideRow` when it draws by row and `row` is `None`.
    pub(super) fn drawn_by(
        &self,
        p: &Val,
        row: Option<&Val>,
        record: Option<i64>,
    ) -> Result<Val, Broken> {
        let Val::Placeholder { occurrence, scope } = p else {
            return Ok(p.clone());
        };
        let row = match row {
            Some(row) if self.by_row => Some(row),
            None if self.by_row => return Err(Broken::DrawnOutsideRow(*occurrence)),
            _ => None,
        };
        let scope = scope.iter().chain(row).cloned();
        Ok(Val::Placeholder {
            occurrence: *occurrence,
            scope: scope.chain(record.map(Val::Int)).collect(),
        })
    }
}

/// A source of placeholder values, taking a placeholder's occurrence number, the placeholder and
/// the element of a set it is in.
pub(super) type Draw<'d, E> = dyn FnMut(u32, &Val, Option<&Val>) -> Result<Val, E> + 'd;

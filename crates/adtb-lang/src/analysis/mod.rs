//! Admit kernel terms: stratification, boundedness, totality, aggregates and volatile reads.

use std::collections::HashSet;

use crate::capability::{self, RootKind};
use crate::elab::{Adhoc, AsSchema, Compiled, EngineIndexes, Judge};
use crate::kernel::{Terms, Tm};
use crate::norm::{self, Root, RootBody};
use crate::schema::{DefaultValue, Schema};
use crate::span::{Diag, DiagKind, FileDiag, FileId, Span};

mod aggregate;
mod system;
mod volatile;

#[cfg(test)]
pub(crate) mod tests;

pub use crate::norm::{Totality, bounded, literal_count, stratified};
pub use aggregate::ranges_over_bindings;
pub use system::writable_relation;

/// Apply every acceptance rule stated over the normal form to the terms reachable from `roots`.
///
/// Preconditions:
/// - `roots` are normal forms in `terms`.
pub fn accept(terms: &Terms, roots: &[Tm]) -> Result<(), String> {
    let mut seen = HashSet::new();
    let mut stack: Vec<Tm> = roots.to_vec();
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        let kind = terms.kind(t);
        if kind.is_fix() {
            stratified(terms, t)?;
        } else if kind.is_agg() {
            ranges_over_bindings(terms, t)?;
        }
        stack.extend(terms.children(t));
    }
    Ok(())
}

fn root_site(schema: &Schema, root: Root) -> (FileId, Span) {
    match root {
        Root::Function(f) => {
            let d = schema.function(f);
            (d.file, d.span)
        }
        Root::Constraint(i) => {
            let c = schema.constraint(i);
            (c.file, c.query.span)
        }
        Root::Check(i) => {
            let c = schema.check(i);
            (c.file, c.predicate.span)
        }
        Root::Domain(t) => {
            let d = schema.ty(t);
            (d.file, d.span)
        }
        Root::Retag(r) => {
            let d = schema.relation(r);
            (d.file, d.span)
        }
        Root::Default(r, i) => {
            let d = schema.relation(r);
            match &d.defaults[i].value {
                DefaultValue::Expr(e) => (d.file, e.span),
                _ => (d.file, d.span),
            }
        }
        Root::Computed(r, i) => {
            let d = schema.relation(r);
            (d.file, d.computed[i].expr.span)
        }
        Root::IndexField(r, i, j) => {
            let d = schema.relation(r);
            (d.file, d.indexes[i].fields[j].span)
        }
        Root::ViewIndexField(f, i, j) => {
            let d = schema.function(f);
            let (file, _) = d.stored.as_ref().expect("a view with indexes is stored");
            (*file, d.indexes()[i].fields[j].span)
        }
        Root::Aggregate(i) => {
            let d = &schema.aggregates[i];
            (d.file, d.decl.span)
        }
        Root::Item(_) | Root::Command(_) | Root::Query => {
            unreachable!("a schema has no ad hoc items or queries")
        }
    }
}

/// Normalise a checked schema's bodies and apply the acceptance rules over their normal forms.
///
/// Precondition: the bodies of `c` were walked as `engine` says.
pub(crate) fn schema_diags(c: &Compiled<impl AsSchema>, engine: EngineIndexes) -> Vec<FileDiag> {
    let (schema, p) = (c.schema(), c.program());
    let site = |root: Root, message: String| {
        let (file, span) = root_site(schema, root);
        FileDiag {
            file,
            diag: Diag::new(span, message),
        }
    };
    let judge = Judge::new(c);
    let refused: Vec<FileDiag> = p
        .bodies()
        .into_iter()
        .filter_map(|RootBody { root, body: t, .. }| {
            let r = judge.judge(capability::kind_of(schema, root), p.terms(), t);
            r.err().map(|r| site(root, r.to_string()))
        })
        .collect();
    if !refused.is_empty() {
        return refused;
    }
    let normal = match engine {
        EngineIndexes::Checked => norm::new_program(c),
        EngineIndexes::Charged => norm::program_charging(c),
    };
    let n = match normal {
        Ok(n) => n,
        Err(e) => {
            let (file, span) = root_site(schema, e.root);
            return vec![FileDiag {
                file,
                diag: diag(schema, span, e),
            }];
        }
    };
    n.bodies()
        .into_iter()
        .filter_map(|RootBody { root, body: t, .. }| {
            accept(n.terms(), &[t]).err().map(|m| site(root, m))
        })
        .collect()
}

const VOLATILE_WRITE: &str = "a write must not depend on a volatile relation: not in its target, its predicate, its values, or a value or condition it depends on";

/// Returns checked ad hoc text normalised, refused by the acceptance rules over the normal forms
/// of its items and its commands' terms, `spans` giving each item's span. Panics when a term of
/// admitted text is no valid kernel term.
pub(crate) fn adhoc_normal(
    c: &Compiled<impl AsSchema>,
    a: &Adhoc,
    spans: &[Span],
) -> Result<norm::NormalAdhoc, Vec<Diag>> {
    let schema = c.schema();
    let items = a.items().iter().zip(spans).map(|(t, span)| (*t, *span));
    let commands = a
        .commands()
        .iter()
        .flat_map(|c| c.command.terms().into_iter().map(|t| (t, c.span)));
    let sites: Vec<(Tm, Span)> = items.chain(commands).collect();
    let judge = Judge::new(c);
    let denied: Vec<_> = sites
        .iter()
        .filter_map(|&(t, span)| system::program(c, &judge, a.terms(), t, span).err())
        .collect();
    if !denied.is_empty() {
        return Err(denied);
    }
    let refused: Vec<Diag> = sites
        .iter()
        .filter_map(|&(t, span)| {
            let r = judged(schema, &judge, a.kind(), a.terms(), t);
            r.err().map(|m| Diag::new(span, m))
        })
        .collect();
    if !refused.is_empty() {
        return Err(refused);
    }
    let n = match norm::adhoc_over(c, a) {
        Ok(n) => n,
        Err(e) => {
            let span = match e.root {
                Root::Item(i) => spans[i],
                Root::Command(i) => a.commands()[i].span,
                _ => unreachable!("ad hoc errors are at items or commands"),
            };
            return Err(vec![diag(schema, span, e)]);
        }
    };
    let accepted = |t: Tm| accept(n.terms(), &[t]);
    let items = n.items().iter().zip(spans).map(|(t, span)| (*t, *span));
    let commands = n
        .commands()
        .iter()
        .flat_map(|c| c.command.terms().into_iter().map(|t| (t, c.span)));
    let unaccepted: Vec<Diag> = items
        .chain(commands)
        .filter_map(|(t, span)| accepted(t).err().map(|m| Diag::new(span, m)))
        .collect();
    if !unaccepted.is_empty() {
        return Err(unaccepted);
    }
    crate::kernel::assert_valid(schema, a.terms(), &a.roots());
    Ok(n)
}

/// Returns the diagnostic at `span` of normalisation over `schema` failing with `e`.
fn diag(schema: &Schema, span: Span, e: norm::Error) -> Diag {
    match e.cause {
        norm::Cause::Invalid(..) => Diag::internal(span, e.to_string()),
        norm::Cause::Stuck(_) => Diag::new(span, e.to_string()),
        norm::Cause::TooLarge(Some(s)) => s.at(span),
        norm::Cause::TooLarge(None) => Diag {
            span,
            message: e.to_string(),
            kind: DiagKind::PastLimits {
                object: e.root.object(schema),
            },
        },
    }
}

/// Refuse `t`, a checked body of kind `root`, when it reaches what the entry of `root` forbids or a
/// write in it depends on a volatile read, dead terms included.
fn judged(
    schema: &Schema,
    judge: &Judge,
    root: RootKind,
    terms: &Terms,
    t: Tm,
) -> Result<(), String> {
    judge.judge(root, terms, t).map_err(|r| r.to_string())?;
    if volatile::write_depends_on_volatile(schema, judge, terms, t) {
        return Err(VOLATILE_WRITE.to_string());
    }
    Ok(())
}

/// Normalise checked registered query or transaction `term` and apply the acceptance rules over
/// its normal form. Panics when an admitted `term` is no valid kernel term.
pub(crate) fn query_diag(
    c: &Compiled<impl AsSchema>,
    terms: &Terms,
    term: Tm,
    span: Span,
) -> Result<(), Diag> {
    let schema = c.schema();
    let judge = Judge::new(c);
    system::program(c, &judge, terms, term, span)?;
    judged(schema, &judge, RootKind::Query, terms, term).map_err(|m| Diag::new(span, m))?;
    let n = norm::registered(c, terms, term, RootKind::Query).map_err(|e| diag(schema, span, e))?;
    accept(n.terms(), &[n.body()]).map_err(|m| Diag::new(span, m))?;
    crate::kernel::assert_valid(schema, terms, &[(term, Vec::new())]);
    Ok(())
}

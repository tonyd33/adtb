use crate::capability::Root;
use crate::elab::{AsSchema, Compiled, Judge};
use crate::kernel::{Terms, Tm};
use crate::schema::Schema;
use crate::types::RelId;

use crate::span::{Diag, Span};

/// Refuse a program write to an engine-defined relation.
pub fn writable_relation(schema: &Schema, target: RelId) -> Result<(), Diag> {
    let rel = schema.relation(target);
    let module = schema.module(rel.module);
    if module.engine {
        Err(Diag::denied(
            Span::default(),
            format!(
                "programs cannot write system relation `{}::{}`",
                module.name, rel.name
            ),
        ))
    } else {
        Ok(())
    }
}

/// Refuse `t` of `terms` when it or a function it calls, directly or through what it calls,
/// writes an engine-defined relation, dead terms included, the refusal at `span`.
pub(super) fn program(
    c: &Compiled<impl AsSchema>,
    judge: &Judge,
    terms: &Terms,
    t: Tm,
    span: Span,
) -> Result<(), Diag> {
    let (schema, program) = (c.schema(), c.program());
    let mut bodies = vec![(terms, t)];
    for r in judge.closure(terms, &[t]).1 {
        if let Root::Function(f) = r
            && let Some(body) = program.functions()[f.0 as usize]
        {
            bodies.push((program.terms(), body));
        }
    }
    for (arena, body) in bodies {
        let mut refused = Ok(());
        arena.any(body, |k| {
            refused = k.written().map_or(Ok(()), |r| writable_relation(schema, r));
            refused.is_err()
        });
        refused.map_err(|diag| Diag { span, ..diag })?;
    }
    Ok(())
}

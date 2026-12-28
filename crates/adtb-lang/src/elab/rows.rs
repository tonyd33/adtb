use super::*;
use crate::ast::{BinOp, Clause, Comprehension, Expr, ExprKind, Pattern, PatternKind, Payload};
use crate::limit::{self, Pass};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowOrigin {
    Empty,
    Relation(RelId, Provenance),
    Unknown(Provenance),
}

impl RowOrigin {
    pub(super) const BUILT: Self = Self::Unknown(Provenance::Built);

    pub(super) fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Empty, x) | (x, Self::Empty) => x,
            (Self::Relation(a, p), Self::Relation(b, q)) if a == b => Self::Relation(a, p.join(q)),
            (x, y) => Self::Unknown(x.provenance().join(y.provenance())),
        }
    }

    /// Returns whether every row of this origin is a row of `other`.
    pub(super) fn within(self, other: Self) -> bool {
        self.join(other) == other
    }

    pub(super) fn relation(self) -> Option<RelId> {
        match self {
            Self::Relation(r, _) => Some(r),
            Self::Empty | Self::Unknown(_) => None,
        }
    }

    pub(super) fn provenance(self) -> Provenance {
        match self {
            Self::Relation(_, p) | Self::Unknown(p) => p,
            Self::Empty => Provenance::Built,
        }
    }
}

impl Checker<'_> {
    /// Returns field `name`, declared of type `ty`, of `row`, which came from `provenance`. The own
    /// key of a row a write proposes keeps `ty`: the snapshot may hold the row under another
    /// constructor.
    pub(super) fn field_term(
        &mut self,
        row: Tm,
        name: &str,
        ty: &Ty,
        provenance: Provenance,
    ) -> Tm {
        if provenance == Provenance::Proposed {
            self.b().kept(Kind::Field(row, name.into()), ty)
        } else {
            self.b().field(row, name)
        }
    }

    pub(super) fn row_origin(&self, out: &Out) -> RowOrigin {
        match out.rows {
            Some(r) => RowOrigin::Relation(r, out.provenance),
            None if self.empty_row_term(out.tm) => RowOrigin::Empty,
            None => RowOrigin::Unknown(out.provenance),
        }
    }

    pub(super) fn empty_row_term(&self, tm: Tm) -> bool {
        self.empty_row_terms.contains(&tm) || self.terms.kind(tm).is_empty_set()
    }

    pub(super) fn with_row_origin(&mut self, mut out: Out, origin: RowOrigin) -> Out {
        out.rows = origin.relation();
        out.provenance = origin.provenance();
        if origin == RowOrigin::Empty {
            self.empty_row_terms.insert(out.tm);
        }
        out
    }

    pub(super) fn bind_origin(&mut self, name: &str, ty: Ty, origin: RowOrigin) -> Var {
        let v = self.bind(name, ty, origin.relation(), origin.provenance());
        if origin == RowOrigin::Empty {
            self.empty_row_vars.insert(v);
        }
        v
    }

    pub(super) fn fix_origins(
        &mut self,
        binds: &[(ast::Ident, Expr)],
        outer: &BTreeMap<String, RowOrigin>,
    ) -> R<Vec<RowOrigin>> {
        let mut origins = vec![RowOrigin::Empty; binds.len()];
        loop {
            let at = binds.first().map_or(Span::default(), |(n, _)| n.span);
            limit::charge(Pass::Check, binds.len()).map_err(|s| s.at(at))?;
            let mut env = copied(outer, at)?;
            for ((name, _), origin) in binds.iter().zip(&origins) {
                env.insert(name.text.clone(), *origin);
            }
            let next = binds
                .iter()
                .zip(&origins)
                .map(|((_, e), old)| self.result_origin(e, &env).map(|new| old.join(new)))
                .collect::<R<Vec<_>>>()?;
            if next == origins {
                return Ok(origins);
            }
            origins = next;
        }
    }

    fn result_origin(&mut self, e: &Expr, env: &BTreeMap<String, RowOrigin>) -> R<RowOrigin> {
        limit::charge(Pass::Check, 1).map_err(|s| s.at(e.span))?;
        match &e.kind {
            ExprKind::Name(q) => {
                if q.module.is_none()
                    && let Some(origin) = env.get(&q.name.text)
                {
                    return Ok(*origin);
                }
                self.synth(e).map(|o| self.row_origin(&o))
            }
            ExprKind::Set(es) if es.is_empty() => Ok(RowOrigin::Empty),
            ExprKind::Set(es) => {
                let mut provenance = None;
                for e in es {
                    let p = self.result_origin(e, env)?.provenance();
                    provenance = Some(provenance.map_or(p, |q: Provenance| q.join(p)));
                }
                Ok(RowOrigin::Unknown(provenance.unwrap_or(Provenance::Built)))
            }
            ExprKind::Binary(BinOp::Union, a, b) | ExprKind::If(_, a, b) => {
                let a = self.result_origin(a, env)?;
                let b = self.result_origin(b, env)?;
                Ok(a.join(b))
            }
            ExprKind::Select(source, _) => self.result_origin(source, env),
            ExprKind::Comprehension(c) | ExprKind::Top { body: c, .. } => {
                self.projection_origin(c, env)
            }
            ExprKind::Fix(binds, body) => {
                let origins = self.fix_origins(binds, env)?;
                let mut env = copied(env, e.span)?;
                for ((name, _), origin) in binds.iter().zip(origins) {
                    env.insert(name.text.clone(), origin);
                }
                self.result_origin(body, &env)
            }
            ExprKind::Match(_, _) if !depends(e, env)? => {
                self.synth(e).map(|o| self.row_origin(&o))
            }
            ExprKind::Match(source, arms) => {
                let source = match source {
                    Some(source) => self.result_origin(source, env)?,
                    None => RowOrigin::BUILT,
                };
                let mut result = RowOrigin::Empty;
                for arm in arms {
                    let mut env = copied(env, arm.body.span)?;
                    for p in &arm.patterns {
                        pattern_origins(p, source, &mut env);
                    }
                    result = result.join(self.result_origin(&arm.body, &env)?);
                }
                Ok(result)
            }
            ExprKind::Call { callee, .. } if depends(e, env)? => {
                if callee.module.is_none()
                    && (env.contains_key(&callee.name.text)
                        || self.scope.lookup(&callee.name.text).is_some())
                {
                    return Ok(RowOrigin::BUILT);
                }
                Ok(match self.lookup_value(callee) {
                    Ok(ValueDef::Function(f)) => self.fn_rows[f.0 as usize]
                        .map_or(RowOrigin::BUILT, |r| {
                            RowOrigin::Relation(r, Provenance::Snapshot)
                        }),
                    _ => RowOrigin::BUILT,
                })
            }
            ExprKind::Call { .. }
            | ExprKind::Field(..)
            | ExprKind::Backlink(..)
            | ExprKind::At { .. } => {
                if depends(e, env)? {
                    Ok(RowOrigin::BUILT)
                } else {
                    self.synth(e).map(|o| self.row_origin(&o))
                }
            }
            ExprKind::Lit(_)
            | ExprKind::TypeCall { .. }
            | ExprKind::Ctor { .. }
            | ExprKind::Record(_)
            | ExprKind::Unit
            | ExprKind::Unary(..)
            | ExprKind::Binary(..)
            | ExprKind::KeyCall(..)
            | ExprKind::Lambda(..)
            | ExprKind::Exists(..)
            | ExprKind::Reject(_)
            | ExprKind::Write(_)
            | ExprKind::Elided => Ok(RowOrigin::BUILT),
        }
    }

    fn projection_origin(
        &mut self,
        c: &Comprehension,
        outer: &BTreeMap<String, RowOrigin>,
    ) -> R<RowOrigin> {
        let mut env = copied(outer, c.select.span)?;
        let mut binders = BTreeSet::new();
        let (group, after) = match &c.group {
            Some((group, after)) => (Some(group), after.as_slice()),
            None => (None, &[][..]),
        };
        let mut empty = self.generator_origins(&c.clauses, &mut env, &mut binders)?;
        if let Some(g) = group {
            let value = self.result_origin(&g.value, &env)?.provenance();
            env.insert(g.into.text.clone(), RowOrigin::Unknown(value));
            empty = self.generator_origins(after, &mut env, &mut binders)?;
        }
        if empty {
            return Ok(RowOrigin::Empty);
        }
        match &c.select.kind {
            ExprKind::Name(q) if q.module.is_none() && binders.contains(&q.name.text) => {
                Ok(env[&q.name.text])
            }
            _ => {
                let select = self.result_origin(&c.select, &env)?;
                Ok(RowOrigin::Unknown(select.provenance()))
            }
        }
    }

    /// Add to `env` and `binders` each name `clauses` bind, with its origin in `env`. Returns
    /// whether one of them ranges over nothing.
    fn generator_origins(
        &mut self,
        clauses: &[Clause],
        env: &mut BTreeMap<String, RowOrigin>,
        binders: &mut BTreeSet<String>,
    ) -> R<bool> {
        let mut empty = false;
        for clause in clauses {
            if let Clause::From(gens) = clause {
                for g in gens {
                    let origin = self.result_origin(&g.source, env)?;
                    empty |= origin == RowOrigin::Empty;
                    env.insert(g.binder.text.clone(), origin);
                    binders.insert(g.binder.text.clone());
                }
            }
        }
        Ok(empty)
    }
}

/// Returns a copy of `env`, charged to the text at `at`.
fn copied(env: &BTreeMap<String, RowOrigin>, at: Span) -> R<BTreeMap<String, RowOrigin>> {
    limit::charge(Pass::Check, env.len()).map_err(|s| s.at(at))?;
    Ok(env.clone())
}

fn depends(e: &Expr, env: &BTreeMap<String, RowOrigin>) -> R<bool> {
    let (mut found, mut nodes) = (false, 0);
    crate::visit::each_expr(e, &mut |x| {
        nodes += 1;
        if let ExprKind::Name(q) = &x.kind
            && q.module.is_none()
            && env.contains_key(&q.name.text)
        {
            found = true;
        }
    });
    limit::charge(Pass::Check, nodes).map_err(|s| s.at(e.span))?;
    Ok(found)
}

/// Returns the names `p` binds.
pub(super) fn bound_names(p: &Pattern) -> Vec<String> {
    let mut names = BTreeMap::new();
    pattern_origins(p, RowOrigin::BUILT, &mut names);
    names.into_keys().collect()
}

fn pattern_origins(p: &Pattern, origin: RowOrigin, env: &mut BTreeMap<String, RowOrigin>) {
    match &p.kind {
        PatternKind::Bind(name) => {
            env.insert(name.text.clone(), origin);
        }
        PatternKind::Ctor { payload, .. } => match payload {
            Some(Payload::Bind(name)) => {
                env.insert(name.text.clone(), origin);
            }
            Some(Payload::Record(fields)) => {
                for field in fields {
                    if let Some(p) = &field.pattern {
                        pattern_origins(p, RowOrigin::BUILT, env);
                    } else {
                        env.insert(field.field.text.clone(), RowOrigin::BUILT);
                    }
                }
            }
            Some(Payload::Wildcard) | None => {}
        },
        PatternKind::Wildcard | PatternKind::Lit { .. } => {}
    }
}

use super::*;
use crate::ast::{
    BinOp, CallArgs, ConflictTarget, CtorScope, Expr, ExprKind, Pattern, RecordExpr, UnOp, Write,
    WriteArm, WriteKind,
};
use crate::capability::{self, Reach};
use crate::kernel::{Conflict, Const, Prim, is_pattern};
use crate::limit;
use crate::schema::OnDelete;

/// Where a constructor value becomes a row of `rel`: omitted fields are filled from the relation, and from `old` for an update.
pub(super) struct Site {
    pub(super) rel: RelId,
    pub(super) old: Option<Tm>,
}

/// A row a nested `key (insert ...)` inserts, bound to `var` around its enclosing write.
pub(super) struct Nested {
    var: Var,
    rel: RelId,
    row: Tm,
}

/// One way a write can end: by `fail`, or with the new values its updates can write per relation.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Fail,
    Done(Vec<(RelId, Ty)>),
}

#[derive(Clone, Debug)]
struct Effect {
    outcomes: Vec<Outcome>,
    deletes: Vec<RelId>,
}

impl Effect {
    fn done() -> Effect {
        Effect {
            outcomes: vec![Outcome::Done(Vec::new())],
            deletes: Vec::new(),
        }
    }

    fn fail() -> Effect {
        Effect {
            outcomes: vec![Outcome::Fail],
            deletes: Vec::new(),
        }
    }

    fn wrote(rel: RelId, ty: Ty) -> Effect {
        Effect {
            outcomes: vec![Outcome::Done(vec![(rel, ty)])],
            deletes: Vec::new(),
        }
    }

    fn deleted(rel: RelId) -> Effect {
        Effect {
            outcomes: vec![Outcome::Done(Vec::new())],
            deletes: vec![rel],
        }
    }

    fn either(mut self, other: Effect) -> Effect {
        for o in other.outcomes {
            if !self.outcomes.contains(&o) {
                self.outcomes.push(o);
            }
        }
        self.deletes.extend(other.deletes);
        self
    }

    fn and(self, other: Effect) -> Effect {
        let mut outcomes: Vec<Outcome> = Vec::new();
        for a in &self.outcomes {
            for b in &other.outcomes {
                let o = match (a, b) {
                    (Outcome::Done(x), Outcome::Done(y)) => {
                        Outcome::Done(x.iter().chain(y).cloned().collect())
                    }
                    _ => Outcome::Fail,
                };
                if !outcomes.contains(&o) {
                    outcomes.push(o);
                }
            }
        }
        let mut deletes = self.deletes;
        deletes.extend(other.deletes);
        Effect { outcomes, deletes }
    }
}

/// The rows an insert proposes into `rel`, at the target's row type.
struct Proposed {
    rel: RelId,
    row_ty: Ty,
    /// The single row, or the set of rows of the `from` form.
    value: Tm,
    single: bool,
}

/// How a `let` over a write binds its name.
pub(super) enum LetKind {
    /// `Let` the rows, then insert them.
    Insert {
        rel: RelId,
        value: Tm,
        single: bool,
    },
    /// `Let` the rows, then delete them.
    Delete {
        rel: RelId,
        rows: Tm,
    },
    Bang(Tm),
}

impl LetKind {
    /// Returns where the rows the name binds came from: a delete binds rows as they were before the
    /// statement, any other write the rows as it leaves them.
    pub(super) fn provenance(&self) -> Provenance {
        match self {
            LetKind::Delete { .. } => Provenance::Deleted,
            LetKind::Insert { .. } | LetKind::Bang(_) => Provenance::Proposed,
        }
    }
}

const ONCE: &str = "`key (insert ...)` is allowed only where it is evaluated once per statement: not under a comprehension, a lambda, a match arm, an `if` branch or the right operand of `and` or `or`, nor in an `update ... in`, a `delete ... in` or an upsert's else branch";

/// Refuse a nested `key (insert ...)` anywhere in `e`.
fn forbid_nested(e: &Expr) -> R<()> {
    let mut found = None;
    crate::visit::each_expr(e, &mut |x| {
        if found.is_none()
            && let ExprKind::Unary(UnOp::Key, w) = &x.kind
            && matches!(w.kind, ExprKind::Write(_))
        {
            found = Some(w.span);
        }
    });
    match found {
        Some(span) => Err(diag(span, ONCE)),
        None => Ok(()),
    }
}

/// Refuse a nested `key (insert ...)` in `e` that would not be evaluated exactly once when `e` is, or at all unless `ok`.
fn once(e: &Expr, ok: bool) -> R<()> {
    if !ok {
        return forbid_nested(e);
    }
    match &e.kind {
        ExprKind::Unary(UnOp::Key, x) if matches!(x.kind, ExprKind::Write(_)) => Ok(()),
        ExprKind::Lit(_)
        | ExprKind::Name(_)
        | ExprKind::Unit
        | ExprKind::Elided
        | ExprKind::Write(_) => Ok(()),
        ExprKind::Call { args, .. } | ExprKind::TypeCall { args, .. } => match args {
            CallArgs::List(es) => es.iter().try_for_each(|x| once(x, true)),
            CallArgs::Aggregate { .. } => forbid_nested(e),
        },
        ExprKind::Ctor { record, .. } => match record {
            Some(r) => once_record(r),
            None => Ok(()),
        },
        ExprKind::Record(r) => once_record(r),
        ExprKind::Set(es) => es.iter().try_for_each(|x| once(x, true)),
        ExprKind::Unary(_, x)
        | ExprKind::Reject(x)
        | ExprKind::Field(x, _)
        | ExprKind::Select(x, _)
        | ExprKind::Backlink(x, ..) => once(x, true),
        ExprKind::Binary(BinOp::And | BinOp::Or, a, b) => {
            once(a, true)?;
            forbid_nested(b)
        }
        ExprKind::Binary(_, a, b) => {
            once(a, true)?;
            once(b, true)
        }
        ExprKind::KeyCall(x, args) => {
            once(x, true)?;
            match args {
                ast::KeyArgs::Value(v) => once(v, true),
                ast::KeyArgs::Named(ns) => ns.iter().try_for_each(|(_, v)| once(v, true)),
            }
        }
        ExprKind::Match(s, _) => {
            if let Some(s) = s {
                once(s, true)?;
            }
            forbid_nested(e)
        }
        ExprKind::If(c, a, b) => {
            once(c, true)?;
            forbid_nested(a)?;
            forbid_nested(b)
        }
        ExprKind::At { point, body, .. } => {
            once(point, true)?;
            once(body, true)
        }
        ExprKind::Comprehension(_)
        | ExprKind::Fix(..)
        | ExprKind::Lambda(..)
        | ExprKind::Exists(..)
        | ExprKind::Top { .. } => forbid_nested(e),
    }
}

fn once_record(r: &RecordExpr) -> R<()> {
    match r {
        RecordExpr::Fields(fs, _) => fs.iter().try_for_each(|(_, x)| once(x, true)),
        RecordExpr::With(b, fs, _) => {
            once(b, true)?;
            fs.iter().try_for_each(|(_, x)| once(x, true))
        }
        RecordExpr::Elided(_) => Ok(()),
    }
}

/// `(w)` is `w`.
pub(super) fn ungroup(w: &Write) -> &Write {
    match &w.kind {
        WriteKind::Seq(ws) if ws.len() == 1 => ungroup(&ws[0]),
        _ => w,
    }
}

/// Returns whether two expressions are written alike, ignoring where.
fn same_expr(a: &Expr, b: &Expr) -> bool {
    let same_name = |x: &ast::QName, y: &ast::QName| {
        x.name.text == y.name.text
            && x.module.as_ref().map(|m| &m.text) == y.module.as_ref().map(|m| &m.text)
    };
    match (&a.kind, &b.kind) {
        (ExprKind::Lit(x), ExprKind::Lit(y)) => x == y,
        (ExprKind::Name(x), ExprKind::Name(y)) => same_name(x, y),
        (ExprKind::Field(x, f), ExprKind::Field(y, g)) => f.text == g.text && same_expr(x, y),
        (ExprKind::Select(x, ast::CtorSel::One(c)), ExprKind::Select(y, ast::CtorSel::One(d))) => {
            c.text == d.text && same_expr(x, y)
        }
        (ExprKind::Unary(o, x), ExprKind::Unary(p, y)) => o == p && same_expr(x, y),
        (ExprKind::Binary(o, x1, x2), ExprKind::Binary(p, y1, y2)) => {
            o == p && same_expr(x1, y1) && same_expr(x2, y2)
        }
        (
            ExprKind::Call {
                callee: f,
                args: CallArgs::List(xs),
                pins: None,
            },
            ExprKind::Call {
                callee: g,
                args: CallArgs::List(ys),
                pins: None,
            },
        ) => {
            same_name(f, g)
                && xs.len() == ys.len()
                && xs.iter().zip(ys).all(|(x, y)| same_expr(x, y))
        }
        _ => false,
    }
}

/// `elem` restricted to `ctors`.
fn row_ty(elem: &Ty, ctors: Option<CtorSet>) -> Ty {
    match elem {
        Ty::Data { def, args, .. } => Ty::Data {
            def: *def,
            args: args.clone(),
            ctors,
        },
        t => t.clone(),
    }
}

/// A literal of a retag payload: a scalar literal, negated or not, or a nullary constructor by its written path.
#[derive(Clone, Debug, PartialEq)]
enum PayloadLit {
    Lit(bool, ast::Lit),
    Ctor(Option<String>, String, Option<String>),
}

/// A retag payload's fields, each with its literal, sorted by name.
type Payload = Vec<(String, PayloadLit)>;

fn payload_lits(rec: Option<&RecordExpr>) -> Option<Payload> {
    let fs = match rec {
        None => return Some(Vec::new()),
        Some(RecordExpr::Fields(fs, _)) => fs,
        Some(_) => return None,
    };
    let mut out = Vec::new();
    for (n, e) in fs {
        let lit = match &e.kind {
            ExprKind::Lit(l) => PayloadLit::Lit(false, l.clone()),
            ExprKind::Unary(UnOp::Neg, x) => match &x.kind {
                ExprKind::Lit(l) => PayloadLit::Lit(true, l.clone()),
                _ => return None,
            },
            ExprKind::Ctor {
                path,
                ctor,
                record: None,
            } => PayloadLit::Ctor(
                path.module.as_ref().map(|m| m.text.clone()),
                path.name.text.clone(),
                ctor.as_ref().map(|c| c.text.clone()),
            ),
            _ => return None,
        };
        out.push((n.text.clone(), lit));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Some(out)
}

/// The relation an insert writes, the type of the rows it takes and how many constructors they
/// may have.
struct Target {
    rel: RelId,
    row_ty: Ty,
    ctors: usize,
}

/// An upsert checked.
struct Upserted {
    tm: Tm,
    /// Its binding's type, or why `let` cannot bind it.
    binding: R<Ty>,
    effect: Effect,
    rel: RelId,
}

/// The rows an `update .. in` or `delete .. in` ranges over.
struct Ranged {
    rel: RelId,
    rows: Out,
    /// A row's type.
    elem: Ty,
}

/// An update checked.
struct Updated {
    rel: RelId,
    /// The old rows.
    rows: Tm,
    /// The function giving a row its new value.
    new: Tm,
    /// The new values' type.
    ty: Ty,
}

/// A write bound by `let`: how it binds, the bound type and the relation written.
pub(super) struct LetParts {
    pub(super) kind: LetKind,
    pub(super) ty: Ty,
    pub(super) rel: RelId,
}

impl Checker<'_> {
    pub(super) fn singleton(&mut self, x: Tm, elem: &Ty) -> Tm {
        self.singleton_checked(x, Ty::Set(Box::new(elem.clone())))
    }

    /// Check `e` with nested inserts in it allowed when `ok` and nothing forbids them here.
    pub(super) fn write_expr(&mut self, e: &Expr, expected: Option<&Ty>, ok: bool) -> R<Out> {
        once(e, ok && self.once)?;
        match expected {
            Some(t) => self.check(e, t),
            None => self.synth(e),
        }
    }

    /// Wrap `w` so the rows of `nested` are inserted beside it.
    fn par_nested(&mut self, nested: Vec<Nested>, mut w: Tm) -> Tm {
        for n in nested.into_iter().rev() {
            let row_ty = self.terms.var_info(n.var).ty.clone();
            let v = self.var_tm(n.var);
            let rows = self.singleton(v, &row_ty);
            let ins = self.insert_checked(n.rel, rows);
            let both = self.b().par(vec![ins, w]);
            w = self.b().let_(n.var, n.row, both, Ty::Change);
        }
        w
    }

    /// Wrap `k`, of type `ty`, so the rows of `nested` are inserted before it.
    pub(super) fn block_nested(&mut self, nested: Vec<Nested>, mut k: Tm, ty: &Ty) -> Tm {
        for n in nested.into_iter().rev() {
            let row_ty = self.terms.var_info(n.var).ty.clone();
            let v = self.var_tm(n.var);
            let rows = self.singleton(v, &row_ty);
            let ins = self.insert_checked(n.rel, rows);
            let blk = self.b().block(ins, k, ty.clone());
            k = self.b().let_(n.var, n.row, blk, ty.clone());
        }
        k
    }

    /// Check a write and elaborate it to a term of type `Change`.
    pub(super) fn write(&mut self, w: &Write) -> R<Tm> {
        Ok(self.write_effect(w)?.0)
    }

    fn write_effect(&mut self, w: &Write) -> R<(Tm, Effect)> {
        self.hoist.push(Vec::new());
        let r = self.write_form(w);
        let nested = self.hoist.pop().expect("pushed");
        let (tm, eff) = r?;
        Ok((self.par_nested(nested, tm), eff))
    }

    fn write_form(&mut self, w: &Write) -> R<(Tm, Effect)> {
        match &w.kind {
            WriteKind::Insert {
                target,
                from,
                source,
                upsert: None,
                rejects,
            } => {
                let p = self.proposed(target, *from, source, w.span)?;
                let rows = self.rows_of(&p);
                let ins = self.insert_checked(p.rel, rows);
                let tm = match rejects {
                    Some(j) => self.rejects(j, ins, source, *from, w.span)?,
                    None => ins,
                };
                Ok((tm, Effect::done()))
            }
            WriteKind::Insert {
                target,
                from,
                source,
                upsert: Some(u),
                rejects,
            } => {
                let Upserted {
                    tm, effect: eff, ..
                } = self.upsert(target, *from, source, u, w.span)?;
                let tm = match rejects {
                    Some(j) => self.rejects(j, tm, source, *from, w.span)?,
                    None => tm,
                };
                Ok((tm, eff))
            }
            WriteKind::Update {
                binder,
                source,
                filter,
                value,
            } => {
                let Updated {
                    rel,
                    rows,
                    new: f,
                    ty: new_ty,
                } = self.update(binder, source.as_ref(), filter.as_ref(), value)?;
                let tm = self.b().replace(rel, rows, f);
                Ok((tm, Effect::wrote(rel, new_ty)))
            }
            WriteKind::Delete {
                binder,
                source,
                filter,
            } => {
                let (rel, rows) = self.delete(binder, source.as_ref(), filter.as_ref())?;
                let tm = self.b().delete(rel, rows);
                Ok((tm, Effect::deleted(rel)))
            }
            WriteKind::Fail(e) => {
                let o = self.write_expr(e, Some(&Ty::Base(Base::Text)), true)?;
                Ok((self.b().fail(o.tm), Effect::fail()))
            }
            WriteKind::Skip => Ok((self.b().skip(), Effect::done())),
            WriteKind::Seq(ws) if ws.len() == 1 => self.write_form(&ws[0]),
            WriteKind::Seq(ws) => {
                let mut tms = Vec::new();
                let mut eff = Effect::done();
                for x in ws {
                    let (t, e) = self.write_effect(x)?;
                    tms.push(t);
                    eff = eff.and(e);
                }
                Ok((self.b().par(tms), eff))
            }
            WriteKind::If(c, a, b) => {
                let bt = self.bool_ty();
                let c = self.write_expr(c, Some(&bt), true)?;
                let saved = std::mem::replace(&mut self.once, false);
                let r = self
                    .write_effect(a)
                    .and_then(|a| Ok((a, self.write_effect(b)?)));
                self.once = saved;
                let ((a, ea), (b, eb)) = r?;
                Ok((self.b().if_(c.tm, a, b, Ty::Change), ea.either(eb)))
            }
            WriteKind::Match(s, arms) => self.write_match(s, arms, w.span),
        }
    }

    fn rows_of(&mut self, p: &Proposed) -> Tm {
        if p.single {
            self.singleton(p.value, &p.row_ty)
        } else {
            p.value
        }
    }

    /// Resolve an insert's target to its relation and row type.
    fn target(&mut self, target: &ast::RelationRef) -> R<Target> {
        let rel = match self.lookup_value(&target.relation) {
            Ok(ValueDef::Relation(r)) => r,
            Ok(_) => {
                return Err(diag(
                    target.span,
                    format!("`{}` is not a relation", target.relation.name.text),
                ));
            }
            Err(e) => return Err(e.at(target.span)),
        };
        let r = self.schema.relation(rel);
        let def = r.elem_def;
        let ctors = match &target.sel {
            Some(sel) => {
                let set = self
                    .relation_sel(rel, sel)
                    .map_err(|e| diag(target.span, e))?;
                self.schema.normalize_ctors(def, set)
            }
            None => None,
        };
        let n = match &ctors {
            Some(cs) => cs.len(),
            None => self.schema.ty(def).ctors().len(),
        };
        let row_ty = row_ty(&r.elem, ctors);
        Ok(Target {
            rel,
            row_ty,
            ctors: n,
        })
    }

    /// Check an insert's rows, filling what the relation supplies.
    fn proposed(
        &mut self,
        target: &ast::RelationRef,
        from: bool,
        source: &Expr,
        span: Span,
    ) -> R<Proposed> {
        let Target {
            rel,
            row_ty,
            ctors: n,
        } = self.target(target)?;
        let site = Site { rel, old: None };
        if !from {
            if n > 1 {
                return Err(diag(
                    span,
                    format!(
                        "a single row is inserted into one constructor of {}: name it, or insert constructor values with `from (...)`",
                        self.show(&row_ty)
                    ),
                ));
            }
            once(source, self.once)?;
            let row = self.new_value(source, &row_ty, &site)?;
            return Ok(Proposed {
                rel,
                row_ty,
                value: row.tm,
                single: true,
            });
        }
        once(source, self.once)?;
        let reject = std::mem::replace(&mut self.reject_ok, true);
        let r = (|| -> R<Tm> {
            let set_ty = Ty::Set(Box::new(row_ty.clone()));
            match &source.kind {
                ExprKind::Comprehension(c) => {
                    if c.order.is_some() {
                        return Err(diag(
                            source.span,
                            "an insert's rows are a set; `order by` orders only a result",
                        ));
                    }
                    let body = self.comprehension_body_with(c, &mut |this, e| {
                        this.new_value(e, &row_ty, &site)
                    })?;
                    Ok(self.finish(body, Some(&row_ty)).tm)
                }
                _ => Ok(self.check(source, &set_ty)?.tm),
            }
        })();
        self.reject_ok = reject;
        Ok(Proposed {
            rel,
            row_ty: row_ty.clone(),
            value: r?,
            single: false,
        })
    }

    /// Check `e` as the new value of a row at `site`, where a constructor may omit the fields the row or the relation supplies.
    pub(super) fn new_value(&mut self, e: &Expr, expected: &Ty, site: &Site) -> R<Out> {
        match &e.kind {
            ExprKind::Ctor { path, ctor, record } => {
                let o = self.ctor(
                    path,
                    ctor.as_ref(),
                    record.as_ref(),
                    Some(expected),
                    e.span,
                    Some(site),
                )?;
                self.subsume(o, expected, e.span)
            }
            ExprKind::Record(r) => {
                let o = self.record(r, Some(expected), e.span, Some(site))?;
                self.subsume(o, expected, e.span)
            }
            ExprKind::Match(Some(s), arms) => {
                let heads: Vec<(&[Pattern], bool)> = arms
                    .iter()
                    .map(|a| (a.patterns.as_slice(), a.guard.is_some()))
                    .collect();
                let mut m = self.match_patterns(s, &heads, e.span)?;
                let mut joined: Option<Ty> = None;
                for (arm, ir) in arms.iter().zip(m.arms.iter_mut()) {
                    let guard = self.arm_guard(ir, arm.guard.as_ref(), |c, g| {
                        let bt = c.bool_ty();
                        Ok(c.check(g, &bt)?.tm)
                    })?;
                    self.scope.push();
                    for (name, local) in &ir.locals {
                        self.scope.bind(name, local.clone());
                    }
                    let body = self.new_value(&arm.body, expected, site);
                    self.scope.pop();
                    let body = body?;
                    // An arm that gives no row is refused, so it joins the others at no type of its own.
                    let row = matches!(body.ty, Ty::Data { .. });
                    let ty = if row { &body.ty } else { expected };
                    joined = Some(match joined {
                        None => ty.clone(),
                        Some(j) => self
                            .join(&j, ty, arm.body.span)?
                            .unwrap_or_else(|| expected.clone()),
                    });
                    ir.guard = guard;
                    ir.body = Some(body);
                }
                let ty = joined.expect("a match has an arm");
                Ok(self.match_compile(m, ty))
            }
            _ => self.check(e, expected),
        }
    }

    /// Refuse a key field given in the new value of an existing row.
    pub(super) fn site_given(&self, site: &Site, fs: &[(ast::Ident, Expr)]) -> R<()> {
        if site.old.is_none() {
            return Ok(());
        }
        let r = self.schema.relation(site.rel);
        match fs.iter().find(|(n, _)| r.key.contains(&n.text)) {
            Some((n, _)) => Err(diag(
                n.span,
                format!(
                    "the new value keeps the row's key: `{}` is a key field of `{}` and is not given",
                    n.text, r.name
                ),
            )),
            None => Ok(()),
        }
    }

    /// The value of field `f` of constructor `c` that a constructor at `site`, written at `span`,
    /// omits, if the row or the relation supplies one.
    pub(super) fn fill(
        &mut self,
        site: &Site,
        span: Span,
        c: u32,
        f: &str,
        header: bool,
        fty: Ty,
    ) -> R<Option<Tm>> {
        let r = self.schema.relation(site.rel);
        let is_key = r.key.iter().any(|k| k == f);
        if let Some(old) = site.old
            && (header || is_key)
        {
            return Ok(Some(self.b().transport_field(old, f)));
        }
        let td = self.schema.ty(r.elem_def);
        let filled = td.field(td.ctor_at(c), f);
        let default = r
            .defaults
            .iter()
            .find(|d| Some(d.field) == filled)
            .map(|d| d.value.clone());
        let generated = r.generate.filter(|_| is_key && r.key.len() == 1);
        match (default, generated) {
            (Some(DefaultValue::Generate(g)), _) | (None, Some(g)) => {
                Ok(Some(self.b().fresh(g, site.rel)))
            }
            (Some(DefaultValue::Expr(e)), _) => {
                Ok(Some(self.default_expr(site.rel, span, &e, &fty)?))
            }
            (None, None) => Ok(None),
        }
    }

    /// Check a relation's default expression where it was declared.
    fn default_expr(&mut self, rel: RelId, span: Span, e: &Expr, fty: &Ty) -> R<Tm> {
        self.in_relation(rel, span, |c| {
            let scope = std::mem::take(&mut c.scope);
            let ctx = std::mem::replace(&mut c.ctx, Context::Schema);
            let tparams = std::mem::take(&mut c.tparams);
            let reject = std::mem::replace(&mut c.reject_ok, false);
            let r = c.check(e, fty);
            c.scope = scope;
            c.ctx = ctx;
            c.tparams = tparams;
            c.reject_ok = reject;
            Ok(r?.tm)
        })
    }

    /// `key (insert ...)`: the key of the row a nested single-row insert inserts beside its enclosing write.
    pub(super) fn nested_insert(&mut self, w: &Write) -> R<Out> {
        if self.at_bodies > 0 {
            let writes = BTreeSet::from([Reach::Write]);
            capability::admit(RootKind::AtBody, &writes)
                .map_err(|r| diag(w.span, r.to_string()))?;
        }
        if self.hoist.is_empty() {
            return Err(diag(
                w.span,
                "a write appears only where a change set is expected: in a transact block, a script or ad hoc text",
            ));
        }
        let inner = ungroup(w);
        let WriteKind::Insert {
            target,
            from: false,
            source,
            upsert: None,
            rejects: None,
        } = &inner.kind
        else {
            return Err(diag(
                w.span,
                "`key (...)` of a write takes a single-row insert: `key (insert r { ... })`",
            ));
        };
        let p = self.proposed(target, false, source, inner.span)?;
        let var = self.terms.var("ξ", p.row_ty.clone());
        self.hoist.last_mut().expect("a frame").push(Nested {
            var,
            rel: p.rel,
            row: p.value,
        });
        let tm = self.var_tm(var);
        self.key_of(
            Out {
                tm,
                ty: p.row_ty,
                rows: Some(p.rel),
                provenance: Provenance::Proposed,
            },
            w.span,
        )
    }

    /// Wrap an insert or upsert of rows from a single-generator comprehension so its failing records go to `j`.
    fn rejects(
        &mut self,
        j: &ast::QName,
        insert: Tm,
        source: &Expr,
        from: bool,
        span: Span,
    ) -> R<Tm> {
        if self.sums.inferring() {
            return Ok(insert);
        }
        let one_generator = match &source.kind {
            ExprKind::Comprehension(c) if from && c.group.is_none() => {
                let gens: usize = c
                    .clauses
                    .iter()
                    .map(|cl| match cl {
                        ast::Clause::From(gs) => gs.len(),
                        ast::Clause::Where(_) => 0,
                    })
                    .sum();
                gens == 1 && matches!(c.clauses.first(), Some(ast::Clause::From(_)))
            }
            _ => false,
        };
        let rows = match self.terms.kind(insert) {
            Kind::Insert(_, rows) | Kind::Upsert { rows, .. } => *rows,
            _ => unreachable!("rejects wraps an insert"),
        };
        let (over_source, several) = match self.terms.kind(rows) {
            Kind::For(_, src, _) => match self.terms.kind(*src) {
                Kind::Rel(..) => (true, false),
                Kind::Prim(Prim::ReadFile { .. }, args) => {
                    let path = self.terms.kind(args[0]);
                    (
                        true,
                        matches!(path, Kind::Const(Const::Text(p)) if is_pattern(p)),
                    )
                }
                _ => (false, false),
            },
            _ => (false, false),
        };
        if !one_generator || !over_source {
            return Err(diag(
                span,
                "`rejects into` needs rows from a comprehension with a single generator over a source relation or a file scan, so each row has one source record",
            ));
        }
        let into = match self.lookup_value(j) {
            Ok(ValueDef::Relation(r)) => r,
            Ok(_) => {
                return Err(diag(
                    j.span(),
                    format!("`{}` is not a relation", j.name.text),
                ));
            }
            Err(e) => return Err(e.at(j.span())),
        };
        if self.schema.relation(into).elem_def != self.schema.prelude().rejected_row() {
            return Err(diag(
                j.span(),
                format!(
                    "`rejects into` names a relation of `RejectedRow`; `{}` holds {}",
                    j.name.text,
                    self.show(&self.schema.relation(into).elem)
                ),
            ));
        }
        // A stored text keeps the meaning it was admitted with.
        if several
            && limit::charging()
            && !self.schema.relation(into).key.iter().any(|f| f == "source")
        {
            return Err(diag(
                j.span(),
                format!(
                    "`rejects into` a relation keyed without `source` takes no load of files a pattern names, since each file numbers its records from 1; declare `{}` with `key (load, source, line)`",
                    j.name.text
                ),
            ));
        }
        Ok(self.b().rejects(into, insert))
    }

    fn upsert(
        &mut self,
        target: &ast::RelationRef,
        from: bool,
        source: &Expr,
        u: &ast::Upsert,
        span: Span,
    ) -> R<Upserted> {
        let p = self.proposed(target, from, source, span)?;
        let r = self.schema.relation(p.rel);
        let def = r.elem_def;
        let (on, scope) = match &u.on {
            ConflictTarget::Key => (Conflict::Key, None),
            ConflictTarget::Fields(es, sc) => {
                let want = match sc {
                    None => None,
                    Some(s) => {
                        let sel = match s {
                            CtorScope::One(c) => ast::CtorSel::One(c.clone()),
                            CtorScope::Many(cs) => ast::CtorSel::Many(cs.clone()),
                        };
                        let set = self.relation_sel(p.rel, &sel).map_err(|e| diag(span, e))?;
                        self.schema.normalize_ctors(def, set)
                    }
                };
                let found = r.indexes.iter().position(|ix| {
                    ix.unique
                        && ix
                            .scope
                            .clone()
                            .and_then(|s| self.schema.normalize_ctors(def, s))
                            == want
                        && ix.fields.len() == es.len()
                        && ix.fields.iter().zip(es).all(|(a, b)| same_expr(a, b))
                });
                match found {
                    Some(i) => (Conflict::Unique(i as u32), want),
                    None => {
                        return Err(diag(
                            span,
                            format!(
                                "`unless conflict on` names no key or unique declared on `{}`",
                                r.name
                            ),
                        ));
                    }
                }
            }
        };
        let target_set = Self::ctors_of(&p.row_ty);
        if let Some(scope) = &scope {
            let within = match &target_set {
                Some(t) => t.iter().all(|c| scope.contains(c)),
                None => false,
            };
            if !within {
                return Err(diag(
                    span,
                    format!(
                        "the insert's constructors of {} lie outside the constructors the unique ranges over",
                        self.show(&p.row_ty)
                    ),
                ));
            }
        }
        let old_ty = row_ty(&r.elem, scope);
        let rows = self.rows_of(&p);
        self.scope.push();
        let old = self.bind("old", old_ty.clone(), Some(p.rel), Provenance::Snapshot);
        let new = self.bind("new", p.row_ty.clone(), Some(p.rel), Provenance::Proposed);
        let saved = std::mem::replace(&mut self.once, false);
        let r = self.write_effect(&u.otherwise);
        self.once = saved;
        self.scope.pop();
        let (otherwise, eff) = r?;
        let kept = (!self.terms.replaces(otherwise, old)).then_some(&old_ty);
        let binding = self.upsert_binding(&eff, p.rel, &p.row_ty, kept, span);
        let binding = binding.map(|t| if p.single { t } else { Ty::Set(Box::new(t)) });
        let tm = self
            .b()
            .upsert(p.rel, rows, on, old, new, otherwise, p.single);
        Ok(Upserted {
            tm,
            binding,
            effect: Effect::done().either(eff),
            rel: p.rel,
        })
    }

    /// The type of the row an upsert binds: the target's row type joined with the new values its
    /// else branch writes into the relation, and with `kept`, the type of a stored row the branch
    /// can leave in place.
    fn upsert_binding(
        &mut self,
        eff: &Effect,
        rel: RelId,
        row_ty: &Ty,
        kept: Option<&Ty>,
        span: Span,
    ) -> R<Ty> {
        if self.cascade_closure(&eff.deletes).contains(&rel) {
            return Err(diag(
                span,
                "a `let` on an upsert binds exactly one row, and this else branch can delete it",
            ));
        }
        let written = eff.outcomes.iter().flat_map(|o| match o {
            Outcome::Fail => &[][..],
            Outcome::Done(ws) => ws,
        });
        let wrote = written.filter(|(r, _)| *r == rel).map(|(_, t)| t);
        wrote.chain(kept).try_fold(row_ty.clone(), |joined, t| {
            self.join(&joined, t, span)?.ok_or_else(|| {
                diag(
                    span,
                    format!(
                        "the upsert's rows have no common type: {} and {}",
                        self.show(&joined),
                        self.show(t)
                    ),
                )
            })
        })
    }

    /// The relations deleting from `rels` can delete rows of, through `cascade` actions included.
    fn cascade_closure(&self, rels: &[RelId]) -> BTreeSet<RelId> {
        let mut out: BTreeSet<RelId> = rels.iter().copied().collect();
        loop {
            let before = out.len();
            for (i, r) in self.schema.relations.iter().enumerate() {
                let t = self.schema.ty(r.elem_def);
                let cascades = t
                    .header()
                    .iter()
                    .chain(t.ctors().iter().flat_map(|c| c.fields.iter()))
                    .any(|f| {
                        f.on_delete == OnDelete::Cascade
                            && matches!(f.ty, Ty::Key { rel: RelRef::Declared(rel), .. } if out.contains(&rel))
                    });
                if cascades {
                    out.insert(RelId(i as u32));
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }

    /// Returns whether `o` is a row of a relation read from the statement's snapshot.
    pub(super) fn snapshot_value(&self, o: &Out) -> bool {
        o.rows.is_some() && matches!(o.ty, Ty::Data { .. }) && o.provenance == Provenance::Snapshot
    }

    /// The rows of `R` an `update ... in` or `delete ... in` ranges over.
    fn ranged(&mut self, source: &Expr, what: &str) -> R<Ranged> {
        once(source, self.once)?;
        let o = self.synth(source)?;
        if matches!(o.provenance, Provenance::Proposed | Provenance::Deleted) {
            return Err(diag(
                source.span,
                format!(
                    "`{what} x in R` ranges over rows of the snapshot, and these are rows a write proposes"
                ),
            ));
        }
        let elem = self.elem_ty(&o.ty);
        match (o.rows, elem) {
            (Some(rel), Some(elem @ Ty::Data { .. })) => Ok(Ranged { rel, rows: o, elem }),
            _ => Err(diag(
                source.span,
                format!(
                    "`{what} x in R` ranges over rows of one relation variable, and {} holds none",
                    self.show(&o.ty)
                ),
            )),
        }
    }

    /// The snapshot row `binder` names, for `update x` and `delete x`.
    fn snapshot_row(&mut self, binder: &ast::Ident, what: &str) -> R<(RelId, Local)> {
        let local = self.scope.lookup(&binder.text).cloned();
        if local.is_none() && !self.params.contains_key(&binder.text) {
            return Err(diag(
                binder.span,
                format!("`{}` is not in scope", binder.text),
            ));
        }
        match local {
            Some(
                local @ Local {
                    rows: Some(rel), ..
                },
            ) if local.provenance == Provenance::Snapshot
                && matches!(local.ty, Ty::Data { .. }) =>
            {
                Ok((rel, local))
            }
            _ => Err(diag(
                binder.span,
                format!(
                    "`{what} {}` needs `{}` bound to a row of the snapshot, by a generator, an upsert's `old` or a match over one; `{}` is not a row of the snapshot",
                    binder.text, binder.text, binder.text
                ),
            )),
        }
    }

    fn update(
        &mut self,
        binder: &ast::Ident,
        source: Option<&Expr>,
        filter: Option<&Expr>,
        value: &Expr,
    ) -> R<Updated> {
        let (rel, rows, elem, x) = match source {
            Some(src) => {
                let Ranged { rel, rows: o, elem } = self.ranged(src, "update")?;
                self.scope.push();
                let x = self.bind(&binder.text, elem.clone(), Some(rel), Provenance::Snapshot);
                let rows = match filter {
                    Some(p) => {
                        let r = self.row_filter(x, o.tm, &elem, p);
                        if r.is_err() {
                            self.scope.pop();
                        }
                        r?
                    }
                    None => o.tm,
                };
                (rel, rows, elem, x)
            }
            None => {
                let (rel, local) = self.snapshot_row(binder, "update")?;
                let xt = self.var_tm(local.var);
                let mut rows = self.singleton(xt, &local.ty);
                if let Some(p) = filter {
                    let bt = self.bool_ty();
                    let p = self.write_expr(p, Some(&bt), true)?;
                    let set_ty = self.terms.ty(rows).clone();
                    let none = self.b().empty_set(set_ty.clone());
                    rows = self.b().if_(p.tm, rows, none, set_ty);
                }
                self.scope.push();
                let x = self.bind(
                    &binder.text,
                    local.ty.clone(),
                    Some(rel),
                    Provenance::Snapshot,
                );
                (rel, rows, local.ty, x)
            }
        };
        let whole = self.schema.relation(rel).elem.clone();
        let old = self.var_tm(x);
        let site = Site {
            rel,
            old: Some(old),
        };
        let r = (|| -> R<Out> {
            once(value, source.is_none() && self.once)?;
            self.new_value(value, &whole, &site)
        })();
        self.scope.pop();
        let new = r?;
        let f = self
            .b()
            .lam(x, new.tm, Ty::Fn(Box::new(elem), Box::new(whole)));
        Ok(Updated {
            rel,
            rows,
            new: f,
            ty: new.ty,
        })
    }

    /// `for x' in rows do if p then {x'} else {}`, `p` checked with `x` in scope.
    fn row_filter(&mut self, x: Var, rows: Tm, elem: &Ty, p: &Expr) -> R<Tm> {
        forbid_nested(p)?;
        let bt = self.bool_ty();
        let p = self.check(p, &bt)?;
        let set_ty = Ty::Set(Box::new(elem.clone()));
        let xt = self.var_tm(x);
        let one = self.singleton(xt, elem);
        let none = self.b().empty_set(set_ty.clone());
        let body = self.b().if_(p.tm, one, none, set_ty.clone());
        Ok(self.for_afresh(x, rows, body, set_ty))
    }

    /// Check a delete. Returns its relation and the rows it names.
    fn delete(
        &mut self,
        binder: &ast::Ident,
        source: Option<&Expr>,
        filter: Option<&Expr>,
    ) -> R<(RelId, Tm)> {
        match source {
            Some(src) => {
                let Ranged { rel, rows: o, elem } = self.ranged(src, "delete")?;
                let rows = match filter {
                    Some(p) => {
                        self.scope.push();
                        let x =
                            self.bind(&binder.text, elem.clone(), Some(rel), Provenance::Snapshot);
                        let r = self.row_filter(x, o.tm, &elem, p);
                        self.scope.pop();
                        r?
                    }
                    None => o.tm,
                };
                Ok((rel, rows))
            }
            None => {
                let (rel, local) = self.snapshot_row(binder, "delete")?;
                let xt = self.var_tm(local.var);
                let mut rows = self.singleton(xt, &local.ty);
                if let Some(p) = filter {
                    let bt = self.bool_ty();
                    let p = self.write_expr(p, Some(&bt), true)?;
                    let set_ty = self.terms.ty(rows).clone();
                    let none = self.b().empty_set(set_ty.clone());
                    rows = self.b().if_(p.tm, rows, none, set_ty);
                }
                Ok((rel, rows))
            }
        }
    }

    fn write_match(&mut self, s: &Expr, arms: &[WriteArm], span: Span) -> R<(Tm, Effect)> {
        once(s, self.once)?;
        let heads: Vec<(&[Pattern], bool)> = arms
            .iter()
            .map(|a| (a.patterns.as_slice(), a.guard.is_some()))
            .collect();
        let mut m = self.match_patterns(s, &heads, span)?;
        let mut eff: Option<Effect> = None;
        for (arm, ir) in arms.iter().zip(m.arms.iter_mut()) {
            let saved = std::mem::replace(&mut self.once, false);
            let guard = self.arm_guard(ir, arm.guard.as_ref(), |c, g| {
                let bt = c.bool_ty();
                Ok(c.write_expr(g, Some(&bt), false)?.tm)
            });
            let r = guard.and_then(|guard| {
                self.scope.push();
                for (name, local) in &ir.locals {
                    self.scope.bind(name, local.clone());
                }
                let r = self.write_effect(&arm.body);
                self.scope.pop();
                r.map(|(tm, e)| (guard, tm, e))
            });
            self.once = saved;
            let (guard, tm, e) = r?;
            eff = Some(match eff {
                None => e,
                Some(x) => x.either(e),
            });
            ir.guard = guard;
            ir.body = Some(Out {
                tm,
                ty: Ty::Change,
                rows: None,
                provenance: Provenance::Built,
            });
        }
        let out = self.match_compile(m, Ty::Change);
        Ok((out.tm, eff.expect("a match has an arm")))
    }

    /// Check `let name = w` in a block, then the items after it.
    /// Check a write bound by `let`.
    pub(super) fn let_parts(&mut self, w: &Write) -> R<LetParts> {
        match &w.kind {
            WriteKind::Insert {
                target,
                from,
                source,
                upsert: None,
                rejects: None,
            } => {
                let p = self.proposed(target, *from, source, w.span)?;
                let ty = if p.single {
                    p.row_ty.clone()
                } else {
                    Ty::Set(Box::new(p.row_ty.clone()))
                };
                Ok(LetParts {
                    kind: LetKind::Insert {
                        rel: p.rel,
                        value: p.value,
                        single: p.single,
                    },
                    ty,
                    rel: p.rel,
                })
            }
            WriteKind::Insert {
                target,
                from,
                source,
                upsert: None,
                rejects: Some(j),
            } => {
                let p = self.proposed(target, *from, source, w.span)?;
                let rows = self.rows_of(&p);
                let ins = self.insert_checked(p.rel, rows);
                let tm = self.rejects(j, ins, source, *from, w.span)?;
                Ok(LetParts {
                    kind: LetKind::Bang(tm),
                    ty: Ty::Set(Box::new(p.row_ty)),
                    rel: p.rel,
                })
            }
            WriteKind::Insert {
                target,
                from,
                source,
                upsert: Some(u),
                rejects,
            } => {
                let u = self.upsert(target, *from, source, u, w.span)?;
                let ty = u.binding?;
                let tm = match rejects {
                    Some(j) => self.rejects(j, u.tm, source, *from, w.span)?,
                    None => u.tm,
                };
                Ok(LetParts {
                    kind: LetKind::Bang(tm),
                    ty,
                    rel: u.rel,
                })
            }
            WriteKind::Update {
                binder,
                source,
                filter,
                value,
            } => {
                let u = self.update(binder, source.as_ref(), filter.as_ref(), value)?;
                let tm = self.b().replace(u.rel, u.rows, u.new);
                Ok(LetParts {
                    kind: LetKind::Bang(tm),
                    ty: Ty::Set(Box::new(u.ty)),
                    rel: u.rel,
                })
            }
            WriteKind::Delete {
                binder,
                source,
                filter,
            } => {
                let (rel, rows) = self.delete(binder, source.as_ref(), filter.as_ref())?;
                let elem = self
                    .elem_ty(self.terms.ty(rows))
                    .expect("deleted rows are a set");
                Ok(LetParts {
                    kind: LetKind::Delete { rel, rows },
                    ty: Ty::Set(Box::new(elem)),
                    rel,
                })
            }
            _ => Err(diag(
                w.span,
                "`let` binds the rows of an insert, an upsert, an update or a delete; `skip`, `fail`, a write sequence, `if` or `match` binds none",
            )),
        }
    }

    /// Each relation's `on delete retag` new value for a referrer, a `Lam` over the referrer's row.
    pub(super) fn retag_action(
        &mut self,
        rel: RelId,
        c: u32,
        rec: Option<&RecordExpr>,
        span: Span,
    ) -> R<Tm> {
        let elem = self.schema.relation(rel).elem.clone();
        let Ty::Data { def, args, .. } = &elem else {
            unreachable!("a relation holds a declared sum")
        };
        self.scope.push();
        let x = self.bind("self", elem.clone(), Some(rel), Provenance::Snapshot);
        let old = self.var_tm(x);
        let site = Site {
            rel,
            old: Some(old),
        };
        let empty = RecordExpr::Fields(Vec::new(), span);
        let r = self.build_ctor(
            record::Target::Decl(*def, Some(args.clone())),
            c,
            Some(rec.unwrap_or(&empty)),
            span,
            Some(&site),
        );
        self.scope.pop();
        let new = r?;
        Ok(self
            .b()
            .lam(x, new.tm, Ty::Fn(Box::new(elem.clone()), Box::new(elem))))
    }
}

/// Check the `on delete` actions of every declared type and elaborate each relation's `retag` action.
pub(super) fn delete_actions(b: &mut bodies::Bodies) -> BTreeMap<RelId, Tm> {
    let schema = b.schema();
    let mut out = BTreeMap::new();
    for (i, t) in schema.types.iter().enumerate() {
        let TypeDefKind::Sum { header, ctors, .. } = &t.kind else {
            continue;
        };
        if !b.takes(t.file) {
            continue;
        }
        let mut err = |span: Span, msg: String| {
            b.refuse(FileDiag {
                file: t.file,
                diag: diag(span, msg),
            });
        };
        let mut first: Option<(u32, Payload)> = None;
        let mut payloads: Vec<Option<RecordExpr>> = Vec::new();
        let fields = header.iter().map(|f| (None, f)).chain(
            ctors
                .iter()
                .enumerate()
                .flat_map(|(c, k)| k.fields.iter().map(move |f| (Some(c as u32), f))),
        );
        let mut ok = true;
        for (owner, f) in fields {
            let OnDelete::Retag(c, rec) = &f.on_delete else {
                continue;
            };
            let target = &ctors[*c as usize].name;
            if owner.is_none() {
                err(
                    f.span,
                    format!(
                        "`on delete retag` is not allowed on header field `{}`, which every constructor has",
                        f.name
                    ),
                );
                ok = false;
                continue;
            }
            if t.field_named(*c, &f.name).is_some() {
                err(
                    f.span,
                    format!(
                        "`on delete retag {target}` needs a constructor without the field `{}`",
                        f.name
                    ),
                );
                ok = false;
                continue;
            }
            let Some(lits) = payload_lits(rec.as_ref()) else {
                err(
                    f.span,
                    "the payload of `on delete retag` is a record of literals".to_string(),
                );
                ok = false;
                continue;
            };
            payloads.push(rec.clone());
            match &first {
                None => first = Some((*c, lits)),
                Some((c0, l0)) if *c0 == *c && *l0 == lits => {}
                Some(_) => {
                    err(
                        f.span,
                        format!(
                            "the `on delete retag` actions of `{}` differ; every retag action of one type is the same action",
                            t.name
                        ),
                    );
                    ok = false;
                }
            }
        }
        let Some((c, _)) = first.filter(|_| ok) else {
            continue;
        };
        let def = TypeId(i as u32);
        if !schema.relations.iter().any(|r| r.elem_def == def) {
            for rec in payloads.iter().flatten() {
                let span = record_span(rec);
                b.run(t.module, Context::Schema, t.file, &mut |ch| {
                    ch.given_ctor_fields(def, c, rec, span)
                });
            }
        }
        for (ri, r) in schema.relations.iter().enumerate() {
            if r.elem_def != def {
                continue;
            }
            let rel = RelId(ri as u32);
            for rec in &payloads {
                let span = rec.as_ref().map_or(t.span, record_span);
                if let Some(tm) = b.run(r.module, Context::Schema, t.file, &mut |ch| {
                    ch.retag_action(rel, c, rec.as_ref(), span)
                }) {
                    out.entry(rel).or_insert(tm);
                }
            }
        }
    }
    out
}

fn record_span(r: &RecordExpr) -> Span {
    match r {
        RecordExpr::Fields(_, s) | RecordExpr::With(_, _, s) | RecordExpr::Elided(s) => *s,
    }
}

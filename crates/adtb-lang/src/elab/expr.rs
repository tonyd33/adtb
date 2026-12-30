use super::sums::Slot;
use super::*;
use crate::ast::{BinOp, Expr, ExprKind, Lit, UnOp};
use crate::kernel::{Const, Prim};
use crate::limit::{self, Pass};
use crate::schema::{FN_FIELD, FN_SET_ELEMENT};
use crate::types::decimal_in_range;

pub(super) fn is_literal(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Lit(Lit::Int(_) | Lit::Decimal(_) | Lit::Float(_)) => true,
        ExprKind::Unary(UnOp::Neg, x) => is_literal(x),
        _ => false,
    }
}

/// Forms that take their type from what is expected of them.
pub(super) fn wants_expected(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Lit(Lit::Int(_) | Lit::Decimal(_) | Lit::Float(_))
        | ExprKind::Ctor { .. }
        | ExprKind::Record(_)
        | ExprKind::Set(_)
        | ExprKind::Lambda(..) => true,
        ExprKind::Unary(UnOp::Neg, x) => is_literal(x),
        _ => false,
    }
}

/// Returns whether `e`, which takes its type from what is expected of it, holds values that a join
/// may give a sum.
fn takes_a_sum(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Ctor { .. } | ExprKind::Record(_) | ExprKind::Set(_)
    )
}

pub(super) fn every_ctor(ty: &Ty) -> Ty {
    match ty {
        Ty::Data { def, args, .. } => Ty::Data {
            def: *def,
            args: args.clone(),
            ctors: None,
        },
        Ty::Sum { ctors, .. } => Ty::Sum {
            ctors: ctors.clone(),
            sel: None,
        },
        t => t.clone(),
    }
}

/// The fractional digits of a numeric literal, absent for a float literal.
fn literal_scale(e: &Expr) -> Option<u8> {
    match &e.kind {
        ExprKind::Lit(Lit::Int(_)) => Some(0),
        ExprKind::Lit(Lit::Decimal(t)) => t
            .split_once('.')
            .and_then(|(_, f)| u8::try_from(f.len()).ok()),
        ExprKind::Unary(UnOp::Neg, x) => literal_scale(x),
        _ => None,
    }
}

fn literal_rank(e: &Expr) -> u8 {
    match &e.kind {
        ExprKind::Lit(Lit::Decimal(_)) => 1,
        ExprKind::Lit(Lit::Float(_)) => 2,
        ExprKind::Unary(UnOp::Neg, x) => literal_rank(x),
        _ => 0,
    }
}

const SCALES: [i128; 39] = {
    let mut t = [1i128; 39];
    let mut i = 1;
    while i < 39 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

/// Returns the value of the decimal digits `digits`, leading zeros included, or `None` past
/// `i128`.
fn digits_value(digits: &str) -> Option<i128> {
    digits
        .trim_start_matches('0')
        .parse()
        .ok()
        .or_else(|| digits.chars().all(|c| c == '0').then_some(0))
}

fn is_int(ty: &Ty) -> bool {
    matches!(ty, Ty::Base(b) if b.int_range().is_some())
}

/// Returns why no value has type `ty`: a function type inside a set element, a field or a type
/// argument, at the top or on either side of an arrow.
fn fn_inside_value(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Fn(a, b) => fn_inside_value(a).or_else(|| fn_inside_value(b)),
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Group(_, t) if t.mentions_fn() => Some(FN_SET_ELEMENT),
        Ty::Group(k, _) if k.mentions_fn() => Some(FN_FIELD),
        Ty::Record(_) | Ty::Sum { .. } if ty.mentions_fn() => Some(FN_FIELD),
        Ty::Data { args, .. } if args.iter().any(Ty::mentions_fn) => Some(FN_TYPE_ARGUMENT),
        Ty::Tag(t) => fn_inside_value(t),
        _ => None,
    }
}

/// Returns whether `a <: b` admits a key of `a` as a key of `b` whose selection resolves at the
/// migration's end, without checking its constructors.
fn admits_late_key(schema: &Schema, a: &Ty, b: &Ty) -> bool {
    if a == b {
        return false;
    }
    let admits = |x: &Ty, y: &Ty| admits_late_key(schema, x, y);
    match (a, b) {
        (Ty::Data { def, args: a1, .. }, Ty::Data { args: a2, .. }) => a1
            .iter()
            .zip(a2)
            .enumerate()
            .any(|(i, (x, y))| occurs_in_field(schema, *def, i as u32) && admits(x, y)),
        (
            Ty::Key { .. },
            Ty::Key {
                ctors: KeyCtors::Late(_),
                ..
            },
        ) => true,
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => admits(x, y),
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => admits(p2, p1) || admits(r1, r2),
        (Ty::Record(x), Ty::Record(y)) => x
            .iter()
            .any(|(n, t)| y.iter().any(|(m, u)| n == m && admits(t, u))),
        (Ty::Sum { ctors: x, .. }, Ty::Sum { ctors: y, .. }) => x.iter().any(|(c, fs)| {
            y.iter().any(|(d, gs)| {
                c == d
                    && fs
                        .iter()
                        .any(|(n, t)| gs.iter().any(|(m, u)| n == m && admits(t, u)))
            })
        }),
        _ => false,
    }
}

/// The two operands of an operator.
pub(super) struct Operands {
    pub(super) left: Out,
    pub(super) right: Out,
}

impl Checker<'_> {
    fn sized(&self, out: Out, span: Span) -> R<Out> {
        limit::charge(Pass::Check, out.ty.nodes()).map_err(|s| s.at(span))?;
        if out.ty.height() > MAX_TYPE_HEIGHT {
            return Err(too_large(span));
        }
        if let Some(why) = fn_inside_value(&out.ty) {
            return Err(diag(span, why));
        }
        Ok(out)
    }

    /// Check `e` against `expected`.
    pub fn check(&mut self, e: &Expr, expected: &Ty) -> R<Out> {
        let scopes = self.scope.depth();
        let out = self.checked(e, expected);
        self.or_untyped(out, scopes, || expected.clone())
    }

    fn checked(&mut self, e: &Expr, expected: &Ty) -> R<Out> {
        #[cfg(test)]
        tests::step();
        if let Some(o) = self.solved_parts.remove(&std::ptr::from_ref(e))
            && (!wants_expected(e) || self.subtype(&o.ty, expected))
        {
            return self.subsume(o, expected, e.span);
        }
        let out = match &e.kind {
            ExprKind::Lit(Lit::Int(_) | Lit::Decimal(_) | Lit::Float(_)) => {
                self.literal(e, Some(expected))?
            }
            ExprKind::Unary(UnOp::Neg, x) if is_literal(x) => self.literal(e, Some(expected))?,
            ExprKind::Record(r) => self.record(r, Some(expected), e.span, None)?,
            ExprKind::Ctor { path, ctor, record } => self.ctor(
                path,
                ctor.as_ref(),
                record.as_ref(),
                Some(expected),
                e.span,
                None,
            )?,
            ExprKind::Match(Some(s), arms) => self.match_expr(s, arms, Some(expected), e.span)?,
            ExprKind::If(c, a, b) => self.if_expr(c, a, b, Some(expected))?,
            ExprKind::Lambda(ps, body) => self.lambda(ps, body, Some(expected), e.span)?,
            ExprKind::Comprehension(c) => {
                let elem = self.elem_ty(expected);
                self.comprehension(c, elem.as_ref(), e.span)?
            }
            ExprKind::Binary(BinOp::Union, a, b) if self.elem_ty(expected).is_some() => {
                let x = self.check(a, expected)?;
                let y = self.check(b, expected)?;
                let rows = self.row_origin(&x).join(self.row_origin(&y));
                let x = self.place(x, expected, a.span)?;
                let y = self.place(y, expected, b.span)?;
                let tm = self.b().union(x, y, expected.clone());
                let o = self.out(tm);
                self.with_row_origin(o, rows)
            }
            ExprKind::Set(es) => self.set_literal(es, Some(expected), e.span)?,
            ExprKind::Call { callee, args, pins } => {
                self.call(callee, args, pins.as_ref(), Some(expected), e.span)?
            }
            ExprKind::Fix(binds, body) => self.fix(binds, body, Some(expected))?,
            ExprKind::Top { count, keys, body } => {
                self.top(count, keys, body, self.elem_ty(expected).as_ref(), e.span)?
            }
            ExprKind::Reject(x) if self.reject_ok => {
                let o = self.check(x, &Ty::Base(Base::Text))?;
                let tm = self.b().reject(o.tm, expected.clone());
                self.out(tm)
            }
            _ => self.synth(e)?,
        };
        let out = self.sized(out, e.span)?;
        self.subsume(out, expected, e.span)
    }

    pub(super) fn subsume(&mut self, out: Out, expected: &Ty, span: Span) -> R<Out> {
        if self.sums.inferring() {
            if mentions_open(&out.ty) && mentions_open(expected) {
                self.unite(&out.ty, expected, false, span)?;
            }
            return Ok(out);
        }
        if !self.subtype(&out.ty, expected) {
            return Err(diag(
                span,
                format!(
                    "expected {}, found {}",
                    self.show(expected),
                    self.show(&out.ty)
                ),
            ));
        }
        if let Some(writer) = self.late_writer
            && admits_late_key(self.schema, &out.ty, expected)
        {
            return Err(diag(
                span,
                format!(
                    "a {writer} may not give {} as {}: it has a selection this migration resolves at its end",
                    self.show(&out.ty),
                    self.show(expected)
                ),
            ));
        }
        Ok(out)
    }

    /// Synthesize the type of `e`.
    pub fn synth(&mut self, e: &Expr) -> R<Out> {
        #[cfg(test)]
        tests::step();
        let scopes = self.scope.depth();
        let out = self.synthesized(e).and_then(|o| self.sized(o, e.span));
        self.or_untyped(out, scopes, Ty::unknown)
    }

    fn synthesized(&mut self, e: &Expr) -> R<Out> {
        match &e.kind {
            ExprKind::Lit(_) => self.literal(e, None),
            ExprKind::Name(q) => self.name(q),
            ExprKind::Call { callee, args, pins } => {
                self.call(callee, args, pins.as_ref(), None, e.span)
            }
            ExprKind::TypeCall { ty, func, args } => self.type_call(ty, func, args, e.span),
            ExprKind::Ctor { path, ctor, record } => {
                self.ctor(path, ctor.as_ref(), record.as_ref(), None, e.span, None)
            }
            ExprKind::Record(r) => self.record(r, None, e.span, None),
            ExprKind::Set(es) => self.set_literal(es, None, e.span),
            ExprKind::Unit => {
                let tm = self.b().unit();
                Ok(self.out(tm))
            }
            ExprKind::Unary(op, x) => self.unary(*op, x, e),
            ExprKind::Binary(op, a, b) => self.binary(*op, a, b, None, e.span),
            ExprKind::Field(x, f) => self.field(x, f),
            ExprKind::Select(x, sel) => self.select(x, sel, e.span),
            ExprKind::Backlink(x, rel, f) => self.backlink(x, rel, f),
            ExprKind::KeyCall(x, args) => self.key_call(x, args, e.span),
            ExprKind::Comprehension(c) => self.comprehension(c, None, e.span),
            ExprKind::Match(Some(s), arms) => self.match_expr(s, arms, None, e.span),
            ExprKind::Match(None, _) => Err(diag(
                e.span,
                "a match without a scrutinee appears only in a schema operator's `by match`",
            )),
            ExprKind::Fix(binds, body) => self.fix(binds, body, None),
            ExprKind::Lambda(ps, body) => self.lambda(ps, body, None, e.span),
            ExprKind::Exists(gens, filter) => self.exists(gens, filter.as_deref()),
            ExprKind::Top { count, keys, body } => self.top(count, keys, body, None, e.span),
            ExprKind::If(c, a, b) => self.if_expr(c, a, b, None),
            ExprKind::At {
                instant,
                point,
                pins,
                body,
            } => self.at(*instant, point, pins.as_ref(), body),
            ExprKind::Reject(_) if self.reject_ok => Err(diag(
                e.span,
                "`reject` takes the type expected of it, and none is known here",
            )),
            ExprKind::Reject(_) => Err(diag(
                e.span,
                "`reject` is allowed only in the source query of an insert",
            )),
            ExprKind::Write(w) => Err(diag(
                w.span,
                "a write appears only where a change set is expected: in a transact block, a script or ad hoc text",
            )),
            ExprKind::Elided => Err(diag(e.span, "an elided expression cannot be checked")),
        }
    }

    pub(super) fn literal(&mut self, e: &Expr, expected: Option<&Ty>) -> R<Out> {
        let (neg, lit) = match &e.kind {
            ExprKind::Lit(l) => (false, l),
            ExprKind::Unary(UnOp::Neg, x) => match &x.kind {
                ExprKind::Lit(l) => (true, l),
                _ => {
                    let inner = self.literal(x, expected)?;
                    return self.prim(Prim::Neg, vec![inner.tm], None, e.span);
                }
            },
            _ => unreachable!("literal() is called on literals"),
        };
        let expected = expected.filter(|t| {
            self.is_num(t) || !matches!(lit, Lit::Int(_) | Lit::Decimal(_) | Lit::Float(_))
        });
        match lit {
            Lit::Int(digits) => {
                let ty = expected.cloned().unwrap_or(Ty::Base(Base::I64));
                let value = digits_value(digits)
                    .ok_or_else(|| diag(e.span, "integer literal out of range"))?;
                let value = if neg { -value } else { value };
                self.number(value, 0, &ty, e.span)
            }
            Lit::Decimal(text) => {
                let (whole, frac) = text.split_once('.').expect("a decimal has a point");
                let scale = frac.len();
                if scale > 38 {
                    return Err(diag(e.span, "a decimal has at most 38 fractional digits"));
                }
                let ty = expected
                    .cloned()
                    .unwrap_or(Ty::Base(Base::Decimal(scale as u8)));
                if is_int(&ty) {
                    return Err(diag(
                        e.span,
                        format!(
                            "a fractional literal does not check against {}",
                            self.show(&ty)
                        ),
                    ));
                }
                let digits = format!("{whole}{frac}");
                let value = digits_value(&digits)
                    .ok_or_else(|| diag(e.span, "decimal literal out of range"))?;
                let value = if neg { -value } else { value };
                self.number(value, scale as u8, &ty, e.span)
            }
            Lit::Float(text) => {
                let ty = expected.cloned().unwrap_or(Ty::Base(Base::F64));
                let v: f64 = text
                    .parse()
                    .map_err(|_| diag(e.span, "malformed float literal"))?;
                let v = if neg { -v } else { v };
                match ty {
                    Ty::Base(Base::F64) if v.is_finite() => Ok(self.constant(Const::Float(v), ty)),
                    Ty::Base(Base::F32) if (v as f32).is_finite() => {
                        Ok(self.constant(Const::Float(f64::from(v as f32)), ty))
                    }
                    Ty::Base(Base::F32 | Base::F64) => Err(diag(
                        e.span,
                        format!("literal out of range of {}", self.show(&ty)),
                    )),
                    _ => Err(diag(
                        e.span,
                        format!("a float literal does not check against {}", self.show(&ty)),
                    )),
                }
            }
            Lit::Text(t) => Ok(self.constant(Const::Text(t.clone()), Ty::Base(Base::Text))),
            Lit::Duration { amount, unit } => {
                let Some(per) = ast::duration_unit(unit) else {
                    return Err(diag(e.span, format!("`{unit}` is not a duration unit")));
                };
                let micros = i64::try_from(*amount)
                    .ok()
                    .and_then(|a| a.checked_mul(per))
                    .ok_or_else(|| diag(e.span, "duration out of range"))?;
                let micros = if neg { -micros } else { micros };
                Ok(self.constant(Const::Duration(micros), Ty::Base(Base::Duration)))
            }
            Lit::Bool(b) => {
                let tm = self.bool_tm(*b);
                Ok(Out {
                    tm,
                    ty: self.bool_ty(),
                    rows: None,
                    provenance: Provenance::Built,
                })
            }
        }
    }

    /// A numeric literal `value * 10^-scale` at `ty`.
    fn number(&mut self, value: i128, scale: u8, ty: &Ty, span: Span) -> R<Out> {
        let range_err = || diag(span, format!("literal out of range of {}", self.show(ty)));
        match ty {
            Ty::Base(b) if b.int_range().is_some() => {
                if scale != 0 {
                    return Err(diag(
                        span,
                        format!(
                            "a fractional literal does not check against {}",
                            self.show(ty)
                        ),
                    ));
                }
                if b.fit_int(value).is_none() {
                    return Err(range_err());
                }
                Ok(self.constant(Const::Int(value), ty.clone()))
            }
            Ty::Base(Base::Decimal(s)) => {
                if scale > *s {
                    return Err(diag(
                        span,
                        format!(
                            "a literal with {scale} fractional digits does not check against {}",
                            self.show(ty)
                        ),
                    ));
                }
                let unscaled = value
                    .checked_mul(SCALES[(*s - scale) as usize])
                    .filter(|v| decimal_in_range(*v))
                    .ok_or_else(range_err)?;
                Ok(self.constant(Const::Decimal(unscaled), ty.clone()))
            }
            Ty::Base(Base::F32 | Base::F64) => {
                let v = value as f64 / SCALES[scale as usize] as f64;
                Ok(self.constant(Const::Float(v), ty.clone()))
            }
            Ty::Param(_) if scale == 0 => Ok(self.constant(Const::Int(value), ty.clone())),
            _ => Err(diag(
                span,
                format!("a numeric literal does not check against {}", self.show(ty)),
            )),
        }
    }

    fn name(&mut self, q: &ast::QName) -> R<Out> {
        if q.module.is_none() {
            let text = q.name.text.as_str();
            if let Some(local) = self.scope.lookup(text).cloned() {
                if let Some(why) = self.unpassed.get(&local.var) {
                    return Err(diag(q.span(), why.clone()));
                }
                if let Some(g) = &local.group {
                    return Ok(self.group_as_set(local.var, g));
                }
                if let Some(RowField {
                    def,
                    ctors,
                    name: field,
                }) = self.row_fields.get(&local.var).cloned()
                {
                    self.field_named(q.name.span, def, ctors.as_deref(), &field, false);
                }
                let tm = self.var_tm(local.var);
                return Ok(Out {
                    tm,
                    ty: local.ty,
                    rows: local.rows,
                    provenance: local.provenance,
                });
            }
            if text == "caller" {
                let tm = self.b().caller();
                return Ok(self.out(tm));
            }
        }
        match self.lookup_value(q) {
            Ok(ValueDef::Relation(r)) => Ok(self.rel_out(r, None)),
            Ok(ValueDef::Function(f)) => self.fn_value(f, q.span()),
            Ok(_) => Err(diag(
                q.span(),
                format!(
                    "`{}` is not a value; it names a constraint, check or aggregate",
                    q.name.text
                ),
            )),
            Err(e) => {
                if self.adhoc() && q.module.is_none() {
                    if let Some((v, ty)) = self.params.get(&q.name.text).cloned() {
                        let tm = self.b().var(v);
                        return Ok(Out::of(tm, ty));
                    }
                    if self.ambiguous(&q.name.text) {
                        return Err(e.at(q.span()));
                    }
                    return Err(diag(
                        q.span(),
                        format!(
                            "`{}` is a parameter of this text, but the call supplies no value for it",
                            q.name.text
                        ),
                    ));
                }
                Err(e.at(q.span()))
            }
        }
    }

    /// A function named without a call: a lambda over its parameters.
    fn fn_value(&mut self, f: FnId, span: Span) -> R<Out> {
        let def = self.schema.function(f);
        if !def.type_params.is_empty() {
            return Err(diag(
                span,
                format!(
                    "generic function `{}` is passed only by a lambda that calls it",
                    def.name
                ),
            ));
        }
        let mut vars = Vec::new();
        let mut args = Vec::new();
        for (name, ty) in &def.params {
            let v = self.terms.var(name, ty.clone());
            vars.push(v);
            let a = self.var_tm(v);
            args.push(self.placed_as_is(a));
        }
        let call = self.b().call(f, Vec::new(), args, span);
        let result = def.result.written_at(span.start);
        let tm = self.lams(vars, call, result);
        let ty = self.terms.ty(tm).clone();
        Ok(Out::of(tm, ty))
    }

    /// `tm`, over the variables of `binders`, for one record of their values, each bound afresh.
    pub(super) fn over_record(&mut self, binders: &[(String, Var)], row: Tm, tm: Tm) -> Tm {
        let ty = self.terms.ty(tm).clone();
        let fresh: BTreeMap<Var, Var> = binders
            .iter()
            .map(|(_, v)| (*v, self.terms.var_like(*v)))
            .collect();
        let mut out = self.terms.renamed(tm, &fresh, &mut self.frees);
        for (label, v) in binders.iter().rev() {
            let f = self.b().transport_field(row, label.clone());
            out = self.b().let_(fresh[v], f, out, ty.clone());
        }
        out
    }

    /// What a read of group `g`, bound to `zeta`, ranges over.
    pub(super) fn group_rows(&mut self, zeta: Var, g: &GroupInfo) -> Tm {
        if g.shared {
            return self.var_tm(g.value);
        }
        let z = self.var_tm(zeta);
        self.b().transport_field(z, "rows")
    }

    /// The grouped value for one element of [`Checker::group_rows`].
    pub(super) fn group_value(&mut self, g: &GroupInfo, row: Tm) -> Tm {
        if g.shared {
            return self.b().transport_field(row, "value");
        }
        let f = self.var_tm(g.value);
        let Ty::Fn(param, _) = self.terms.ty(f).clone() else {
            unreachable!("a grouped value is a function of its row")
        };
        let row = self.placed_checked(row, &param);
        self.b().app(f, row)
    }

    /// A group binder used as a set: the values of its grouped expression.
    fn group_as_set(&mut self, zeta: Var, g: &GroupInfo) -> Out {
        let rows_tm = self.group_rows(zeta, g);
        let row_elem = self.elem_ty(&g.rows_ty).expect("rows is a set");
        let xi = self.fresh(row_elem);
        let xt = self.var_tm(xi);
        let value = self.group_value(g, xt);
        let set_ty = Ty::Set(Box::new(g.value_ty.clone()));
        let one = self.singleton_checked(value, set_ty.clone());
        let tm = self.b().for_(xi, rows_tm, one, set_ty.clone());
        Out {
            tm,
            ty: set_ty,
            rows: g.value_rows,
            provenance: g.value_provenance,
        }
    }

    fn unary(&mut self, op: UnOp, x: &Expr, e: &Expr) -> R<Out> {
        match op {
            UnOp::Neg if is_literal(x) => self.literal(e, None),
            UnOp::Neg => {
                let o = self.synth(x)?;
                let ok = match &o.ty {
                    Ty::Base(b) => b.is_num() || matches!(b, Base::Duration | Base::Period),
                    t => self.is_num(t),
                };
                if !ok {
                    return Err(diag(
                        e.span,
                        format!("`-` does not apply to {}", self.show(&o.ty)),
                    ));
                }
                self.prim(Prim::Neg, vec![o.tm], None, e.span)
            }
            UnOp::Not => {
                let b = self.bool_ty();
                let o = self.check(x, &b)?;
                let f = self.bool_tm(false);
                let t = self.bool_tm(true);
                let tm = self.b().if_(o.tm, f, t, b);
                Ok(self.out(tm))
            }
            UnOp::Key => {
                if let ExprKind::Write(w) = &x.kind {
                    return self.nested_insert(w);
                }
                let o = self.synth(x)?;
                self.key_of(o, x.span)
            }
            UnOp::Try => {
                let o = self.synth(x)?;
                let ty = Ty::Data {
                    def: self.schema.prelude().result(),
                    args: vec![
                        o.ty,
                        Ty::Data {
                            def: self.schema.prelude().fault(),
                            args: Vec::new(),
                            ctors: None,
                        },
                    ],
                    ctors: None,
                };
                Ok(Out::of(self.b().try_(o.tm), ty))
            }
        }
    }

    pub(super) fn key_of(&mut self, o: Out, span: Span) -> R<Out> {
        let ctors = KeyCtors::of_row(Self::ctors_of(&o.ty));
        if let Some(rel) = o.rows
            && matches!(o.ty, Ty::Data { .. })
        {
            let tm = self.b().key(o.tm, rel);
            let rel = RelRef::Declared(rel);
            return Ok(Out::of(tm, Ty::Key { rel, ctors }));
        }
        if let Ty::Data { def, .. } = &o.ty
            && let Some((rel, field)) = self.self_key(*def)
        {
            let rel = RelRef::Declared(rel);
            return Ok(Out::of(self.b().field(o.tm, field), Ty::Key { rel, ctors }));
        }
        Err(diag(
            span,
            format!(
                "`key` needs a row whose relation is known here, found a value of {}",
                self.show(&o.ty)
            ),
        ))
    }

    /// Check two operands that must meet at one type, a literal or constructor taking the other's type with every constructor of its sum.
    pub(super) fn operands(&mut self, a: &Expr, b: &Expr, expected: Option<&Ty>) -> R<Operands> {
        match (wants_expected(a), wants_expected(b)) {
            (true, false) => {
                let y = self.synth(b)?;
                let x = self.against(a, &y.ty)?;
                Ok(Operands { left: x, right: y })
            }
            (false, true) => {
                let x = self.synth(a)?;
                let y = self.against(b, &x.ty)?;
                Ok(Operands { left: x, right: y })
            }
            (true, true) => match expected {
                Some(t) => Ok(Operands {
                    left: self.check(a, t)?,
                    right: self.check(b, t)?,
                }),
                None => {
                    let x = self.synth(a)?;
                    let y = self.against(b, &x.ty)?;
                    Ok(Operands { left: x, right: y })
                }
            },
            (false, false) => Ok(Operands {
                left: self.synth(a)?,
                right: self.synth(b)?,
            }),
        }
    }

    /// Check `e` against the whole sum of `other`, and where it refuses that, with each type
    /// argument that is a key the key of any row of its relation; in ad hoc text, synthesize it
    /// beside an anonymous sum, which the two operands join.
    fn against(&mut self, e: &Expr, other: &Ty) -> R<Out> {
        match other {
            Ty::Sum { .. } if self.adhoc() => self.synth(e),
            t => {
                let mut whole = every_ctor(t);
                let scopes = self.scope.depth();
                let out = self.beside(e, &whole);
                let Ty::Data { args, .. } = &mut whole else {
                    return out;
                };
                if out.is_ok() {
                    return out;
                }
                let mut narrow = false;
                for arg in args {
                    if let Ty::Key { ctors, .. } = arg {
                        narrow |= !matches!(ctors, KeyCtors::All);
                        *ctors = KeyCtors::All;
                    }
                }
                if !narrow {
                    return out;
                }
                self.scope.close_to(scopes);
                self.beside(e, &whole)
            }
        }
    }

    /// Check `e` against `ty`, the type of a value it is joined with, at the constructors the join
    /// gives each anonymous sum.
    pub(super) fn beside(&mut self, e: &Expr, ty: &Ty) -> R<Out> {
        let at = Slot::Beside(e.span.start);
        let out = if self.sums.inferring() && takes_a_sum(e) {
            self.synth(e)?
        } else {
            let ty = self.slot(at, ty, e.span)?;
            self.check(e, &ty)?
        };
        if self.sums.inferring() {
            let joined = self.unite(ty, &out.ty, false, e.span)?;
            self.slot(at, &joined, e.span)?;
        }
        Ok(out)
    }

    fn union_pair(&mut self, a: &Expr, b: &Expr) -> R<Operands> {
        if empty_union(a) {
            let y = self.synth(b)?;
            let want = self.elem_ty(&y.ty).map(|t| Ty::Set(Box::new(t)));
            Ok(Operands {
                left: self.arm_against(a, want.as_ref())?,
                right: y,
            })
        } else {
            let x = self.synth(a)?;
            let y = if empty_union(b) {
                let want = self.elem_ty(&x.ty).map(|t| Ty::Set(Box::new(t)));
                self.arm_against(b, want.as_ref())?
            } else {
                self.synth(b)?
            };
            Ok(Operands { left: x, right: y })
        }
    }

    fn binary(
        &mut self,
        op: BinOp,
        a: &Expr,
        b: &Expr,
        expected: Option<&Ty>,
        span: Span,
    ) -> R<Out> {
        match op {
            BinOp::And | BinOp::Or => {
                let bt = self.bool_ty();
                let x = self.check(a, &bt)?;
                let y = self.check(b, &bt)?;
                let (then, otherwise) = if op == BinOp::And {
                    (y.tm, self.bool_tm(false))
                } else {
                    (self.bool_tm(true), y.tm)
                };
                let tm = self.b().if_(x.tm, then, otherwise, bt);
                Ok(self.out(tm))
            }
            BinOp::Union => {
                let Operands { left: x, right: y } = self.union_pair(a, b)?;
                let j = match (&x.ty, &y.ty) {
                    (Ty::Set(_) | Ty::NonEmpty(_), Ty::Set(_) | Ty::NonEmpty(_)) => {
                        self.join(&x.ty, &y.ty, span)?
                    }
                    _ if self.sums.inferring() => self.join(&x.ty, &y.ty, span)?,
                    _ => {
                        return Err(diag(span, "`union` combines two sets"));
                    }
                }
                .ok_or_else(|| {
                    diag(
                        span,
                        format!(
                            "the operands of `union` have no common type: {} and {}",
                            self.show(&x.ty),
                            self.show(&y.ty)
                        ),
                    )
                })?;
                let rows = self.row_origin(&x).join(self.row_origin(&y));
                let x = self.place(x, &j, a.span)?;
                let y = self.place(y, &j, b.span)?;
                let tm = self.b().union(x, y, j);
                let o = self.out(tm);
                Ok(self.with_row_origin(o, rows))
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let Operands { left: x, right: y } = self.operator_operands(op, a, b, None)?;
                let decimals = matches!(
                    (&x.ty, &y.ty),
                    (Ty::Base(Base::Decimal(_)), Ty::Base(Base::Decimal(_)))
                );
                let j = if decimals {
                    Some(x.ty.clone())
                } else {
                    self.join(&x.ty, &y.ty, span)?
                }
                .ok_or_else(|| {
                    diag(
                        span,
                        format!(
                            "{} and {} cannot be compared",
                            self.show(&x.ty),
                            self.show(&y.ty)
                        ),
                    )
                })?;
                if j.mentions_fn() {
                    return Err(diag(span, "`==` never applies to a function"));
                }
                let ordering = !matches!(op, BinOp::Eq | BinOp::Ne);
                if ordering && !self.ordered(&j, span)? {
                    return Err(diag(span, format!("{} has no order", self.show(&j))));
                }
                let prim = match op {
                    BinOp::Eq => Prim::Eq,
                    BinOp::Ne => Prim::Ne,
                    BinOp::Lt => Prim::Lt,
                    BinOp::Le => Prim::Le,
                    BinOp::Gt => Prim::Gt,
                    _ => Prim::Ge,
                };
                self.prim(prim, vec![x.tm, y.tm], None, span)
            }
            BinOp::Concat => {
                let Operands { left: x, right: y } = self.operands(a, b, expected)?;
                match (&x.ty, &y.ty) {
                    (Ty::Base(Base::Text), Ty::Base(Base::Text))
                    | (Ty::Base(Base::Bytes), Ty::Base(Base::Bytes)) => {
                        self.prim(Prim::Concat, vec![x.tm, y.tm], None, span)
                    }
                    _ => Err(diag(
                        span,
                        format!(
                            "`++` concatenates two texts or two byte strings, found {} and {}",
                            self.show(&x.ty),
                            self.show(&y.ty)
                        ),
                    )),
                }
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                let Operands { left: x, right: y } = self.operator_operands(op, a, b, expected)?;
                let prim = match op {
                    BinOp::Add => Prim::Add,
                    BinOp::Sub => Prim::Sub,
                    BinOp::Mul => Prim::Mul,
                    BinOp::Div => Prim::Div,
                    _ => Prim::Rem,
                };
                let (xt, yt) = (x.ty.clone(), y.ty.clone());
                self.prim(prim, vec![x.tm, y.tm], None, span)
                    .map_err(|_| self.arith_refusal(op, &xt, &yt, span))
            }
        }
    }

    /// Operands of `op`: a literal checks against the other operand, except that against a decimal it keeps its own scale and against a time length it is an `I64` count.
    pub(super) fn operator_operands(
        &mut self,
        op: BinOp,
        a: &Expr,
        b: &Expr,
        expected: Option<&Ty>,
    ) -> R<Operands> {
        match (is_literal(a), is_literal(b)) {
            (true, false) => {
                let y = self.synth(b)?;
                let x = self.literal_operand(op, a, &y.ty)?;
                Ok(Operands { left: x, right: y })
            }
            (false, true) => {
                let x = self.synth(a)?;
                let y = self.literal_operand(op, b, &x.ty)?;
                Ok(Operands { left: x, right: y })
            }
            (true, true) => {
                if let Some(t) = expected.filter(|t| self.is_num(t)) {
                    return Ok(Operands {
                        left: self.literal(a, Some(t))?,
                        right: self.literal(b, Some(t))?,
                    });
                }
                if literal_rank(b) > literal_rank(a) {
                    let y = self.literal(b, None)?;
                    let x = self.literal_operand(op, a, &y.ty)?;
                    Ok(Operands { left: x, right: y })
                } else {
                    let x = self.literal(a, None)?;
                    let y = self.literal_operand(op, b, &x.ty)?;
                    Ok(Operands { left: x, right: y })
                }
            }
            (false, false) => self.operands(a, b, expected),
        }
    }

    fn literal_operand(&mut self, op: BinOp, lit: &Expr, other: &Ty) -> R<Out> {
        let t = match other {
            Ty::Base(Base::Decimal(_)) => literal_scale(lit).map(|k| Ty::Base(Base::Decimal(k))),
            Ty::Base(Base::Duration | Base::Period) if matches!(op, BinOp::Mul | BinOp::Div) => {
                Some(Ty::Base(Base::I64))
            }
            t => Some(t.clone()),
        };
        self.literal(lit, t.as_ref().or(Some(other)))
    }

    /// An operand that must be a decimal, a literal taking its own scale.
    pub(super) fn decimal_operand(&mut self, e: &Expr) -> R<Out> {
        match literal_scale(e) {
            Some(k) if is_literal(e) => self.literal(e, Some(&Ty::Base(Base::Decimal(k)))),
            _ => self.synth(e),
        }
    }

    /// Returns the refusal of `op` over `a` and `b`, which its signature does not admit.
    fn arith_refusal(&self, op: BinOp, a: &Ty, b: &Ty, span: Span) -> Diag {
        match (a, b) {
            (Ty::Base(Base::Decimal(s)), Ty::Base(Base::Decimal(t))) if op == BinOp::Mul => diag(
                span,
                format!(
                    "`*` of `Decimal {s}` and `Decimal {t}` has scale {} above 38; rescale an operand first",
                    u32::from(*s) + u32::from(*t)
                ),
            ),
            (Ty::Base(Base::Decimal(_)), Ty::Base(Base::Decimal(_)))
                if matches!(op, BinOp::Div | BinOp::Rem) =>
            {
                diag(
                    span,
                    "decimals have no `/` and no `%`; use `div` with a scale and a rounding",
                )
            }
            (Ty::Param(i), Ty::Param(j)) if i == j && self.param_has(*i, Bound::Num) => diag(
                span,
                "a generic body applies only `+` and `-` to a `Num` type; `*` and division are defined per concrete type",
            ),
            _ => diag(
                span,
                format!(
                    "`{}` does not apply to {} and {}",
                    match op {
                        BinOp::Add => "+",
                        BinOp::Sub => "-",
                        BinOp::Mul => "*",
                        BinOp::Div => "/",
                        _ => "%",
                    },
                    self.show(a),
                    self.show(b)
                ),
            ),
        }
    }

    fn field(&mut self, x: &Expr, f: &ast::Ident) -> R<Out> {
        if let ExprKind::Name(q) = &x.kind
            && q.module.is_none()
            && let Some(local) = self.scope.lookup(&q.name.text).cloned()
            && local.group.is_some()
        {
            if f.text != "key" {
                return Err(diag(
                    f.span,
                    format!(
                        "a group binder has only `key`; `{}` is used as a set of its rows",
                        q.name.text
                    ),
                ));
            }
            let z = self.var_tm(local.var);
            let kty = self
                .fields_of(&self.terms.var_info(local.var).ty.clone())
                .into_iter()
                .find(|(n, _)| n == "key")
                .map(|(_, t)| t)
                .expect("a group row has a key");
            return Ok(Out::of(self.b().field(z, "key"), kty));
        }
        let o = self.synth(x)?;
        self.field_of(o, f)
    }

    /// `o.f`, following a reference.
    pub(super) fn field_of(&mut self, o: Out, f: &ast::Ident) -> R<Out> {
        let o = match &o.ty {
            Ty::Key { rel, ctors } => {
                let rel = self.schema.relation_of(*rel).map_err(|e| diag(f.span, e))?;
                let ctors = ctors.listed();
                self.deref(o.clone(), rel, ctors)
            }
            _ => o,
        };
        if let Some((_, fty)) = self
            .fields_of(&o.ty)
            .into_iter()
            .find(|(n, _)| *n == f.text)
        {
            if let Ty::Data { def, ctors, .. } = &o.ty {
                self.field_named(f.span, *def, ctors.as_deref(), &f.text, false);
            }
            let provenance = if matches!(fty, Ty::Key { .. }) && self.snapshot_value(&o) {
                Provenance::Reference
            } else {
                Provenance::Built
            };
            return Ok(Out {
                tm: self.field_term(o.tm, &f.text, &fty, o.provenance),
                ty: fty,
                rows: None,
                provenance,
            });
        }
        if let Some(rel) = o.rows
            && let Some(c) = self
                .schema
                .relation(rel)
                .computed
                .iter()
                .find(|c| c.name == f.text)
                .cloned()
        {
            let elem = self.schema.relation(rel).elem.clone();
            let (v, body) = self.in_relation(rel, f.span, |x| {
                x.scope.push();
                let v = x.bind("self", elem, Some(rel), o.provenance);
                let body = x.check(&c.expr, &c.ty);
                x.scope.pop();
                Ok((v, body?))
            })?;
            let tm = self.b().let_(v, o.tm, body.tm, c.ty);
            return Ok(self.out(tm));
        }
        let hint = match &o.ty {
            Ty::Data { def, .. } if *def == self.schema.prelude().option() => {
                "; a path stops at an `Option`: match it".to_string()
            }
            Ty::Data { def, ctors, .. }
                if self.schema.ty(*def).ctors().len() > 1
                    && self.schema.selected(*def, ctors) == self.schema.selected(*def, &None) =>
            {
                "; only header fields are reached on the whole sum: match on the constructor"
                    .to_string()
            }
            _ => String::new(),
        };
        Err(diag(
            f.span,
            format!("{} has no field `{}`{hint}", self.show(&o.ty), f.text),
        ))
    }

    pub(super) fn deref(&mut self, key: Out, rel: RelId, ctors: Option<CtorSet>) -> Out {
        let r = self.schema.relation(rel);
        let ty = match &r.elem {
            Ty::Data { def, args, .. } => Ty::Data {
                def: *def,
                args: args.clone(),
                ctors,
            },
            t => t.clone(),
        };
        let tm = self
            .b()
            .deref(key.tm, key.provenance == Provenance::Reference);
        Out {
            tm,
            ty,
            rows: Some(rel),
            provenance: Provenance::Snapshot,
        }
    }

    fn relation_name(&self, x: &Expr) -> Option<RelId> {
        let ExprKind::Name(q) = &x.kind else {
            return None;
        };
        if q.module.is_none() && self.scope.lookup(&q.name.text).is_some() {
            return None;
        }
        match self.lookup_value(q) {
            Ok(ValueDef::Relation(r)) => Some(r),
            _ => None,
        }
    }

    fn select(&mut self, x: &Expr, sel: &ast::CtorSel, span: Span) -> R<Out> {
        if let Some(rel) = self.relation_name(x) {
            let set = self.relation_sel(rel, sel).map_err(|e| diag(span, e))?;
            return Ok(self.rel_out(rel, Some(set)));
        }
        let o = self.synth(x)?;
        let Some(elem) = self.elem_ty(&o.ty) else {
            return Err(diag(
                span,
                "`.C` selects constructors of a set; a single value is examined by `match`",
            ));
        };
        let whole = elem;
        let elem = self.opened(&whole).into_owned();
        let set = match &elem {
            Ty::Data { def, ctors, .. } => {
                let s = self
                    .type_sel(*def, o.rows, sel)
                    .map_err(|e| diag(span, e))?;
                if let Some(have) = ctors
                    && let Some(c) = s.iter().find(|c| !have.contains(c))
                {
                    return Err(diag(
                        span,
                        format!(
                            "`{}` is not among the constructors of {}",
                            self.schema.ty(*def).ctors()[*c as usize].name,
                            self.show(&elem)
                        ),
                    ));
                }
                s
            }
            Ty::Sum { ctors, sel: have } => {
                let mut out = Vec::new();
                for n in sel.idents() {
                    self.reads_ctor(&whole, &n.text, n.span);
                    let i = ctors
                        .iter()
                        .position(|(c, _)| *c == n.text)
                        .filter(|i| have.as_ref().is_none_or(|h| h.contains(&(*i as u32))))
                        .ok_or_else(|| {
                            diag(
                                n.span,
                                format!(
                                    "`{}` is not among the constructors of {}",
                                    n.text,
                                    self.show(&elem)
                                ),
                            )
                        })?;
                    self.anonymous_ctor(n.span);
                    out.push(i as u32);
                }
                out.sort_unstable();
                out.dedup();
                out
            }
            _ => {
                return Err(diag(
                    span,
                    format!("{} has no constructors to select", self.show(&elem)),
                ));
            }
        };
        let narrowed = self.row_of(&whole, &elem, set.clone());
        let out = Out::of(self.b().restrict(o.tm, set), Ty::Set(Box::new(narrowed)));
        Ok(self.with_row_origin(out, self.row_origin(&o)))
    }

    fn backlink(&mut self, x: &Expr, rref: &ast::RelationRef, f: &ast::Ident) -> R<Out> {
        let rel = match self.lookup_value(&rref.relation) {
            Ok(ValueDef::Relation(r)) => r,
            Ok(_) => {
                return Err(diag(
                    rref.span,
                    format!("`{}` is not a relation", rref.relation.name.text),
                ));
            }
            Err(e) => return Err(e.at(rref.span)),
        };
        let r = self.schema.relation(rel);
        let def = self.schema.ty(r.elem_def);
        let set: CtorSet = match &rref.sel {
            Some(sel) => self
                .relation_sel(rel, sel)
                .map_err(|e| diag(rref.span, e))?,
            None => self.schema.selected(r.elem_def, &None),
        };
        let with_field: CtorSet = set
            .iter()
            .copied()
            .filter(|&c| def.field_named(c, &f.text).is_some())
            .collect();
        let Some(&first) = with_field.first() else {
            return Err(diag(
                f.span,
                format!("no row of `{}` has a field `{}`", r.name, f.text),
            ));
        };
        self.field_named(f.span, r.elem_def, Some(&with_field), &f.text, false);
        let fty = def
            .field_named(first, &f.text)
            .expect("filtered")
            .ty
            .subst(r.elem_args());
        if !with_field.iter().all(|&c| {
            let field = def.field_named(c, &f.text).expect("filtered");
            (field.ty.subst(r.elem_args())).alike_in(self.schema, &fty)
        }) {
            return Err(diag(
                f.span,
                format!(
                    "field `{}` has different types across the constructors of `{}`",
                    f.text, r.name
                ),
            ));
        }
        let (target, optional) = match &fty {
            Ty::Key { rel: t, .. } => (*t, false),
            Ty::Data { def: o, args, .. } if *o == self.schema.prelude().option() => {
                match args.as_slice() {
                    [Ty::Key { rel: t, .. }] => (*t, true),
                    _ => {
                        return Err(diag(
                            f.span,
                            format!("`{}` is not a reference field", f.text),
                        ));
                    }
                }
            }
            _ => {
                return Err(diag(
                    f.span,
                    format!("`{}` is not a reference field", f.text),
                ));
            }
        };
        let target = self
            .schema
            .relation_of(target)
            .map_err(|e| diag(f.span, e))?;
        let xo = self.synth(x)?;
        let kappa = match &xo.ty {
            Ty::Key { rel: k, .. } if *k == RelRef::Declared(target) => xo,
            Ty::Key { rel: k, .. } => {
                return Err(diag(
                    x.span,
                    format!(
                        "a key of `{}` never matches `{}`, a reference into `{}`",
                        self.schema
                            .relation(self.schema.relation_of(*k).map_err(|e| diag(x.span, e))?)
                            .name,
                        f.text,
                        self.schema.relation(target).name
                    ),
                ));
            }
            _ => {
                let k = self.key_of(xo, x.span)?;
                match &k.ty {
                    Ty::Key { rel: kr, .. } if *kr == RelRef::Declared(target) => k,
                    _ => {
                        return Err(diag(
                            x.span,
                            format!(
                                "`{}` references rows of `{}`",
                                f.text,
                                self.schema.relation(target).name
                            ),
                        ));
                    }
                }
            }
        };
        let named = rref.sel.is_some() || with_field.len() < def.ctors().len();
        let source = self.rel_out(rel, named.then_some(with_field));
        let elem = self.elem_ty(&source.ty).expect("a relation is a set");
        let xi = self.fresh(elem.clone());
        let xt = self.var_tm(xi);
        let field = self.b().field(xt, f.text.clone());
        let rhs = if optional {
            let some = Ty::Data {
                def: self.schema.prelude().option(),
                args: vec![kappa.ty.clone()],
                ctors: None,
            };
            let some = if self.subtype(&some, &fty) { fty } else { some };
            let Ty::Data { args, .. } = &some else {
                unreachable!("an optional field is an `Option`")
            };
            let value = self.placed_checked(kappa.tm, &args[0]);
            self.b()
                .ctor(ctor::SOME, vec![("value".into(), value)], some)
        } else {
            kappa.tm
        };
        let test = self.b().prim_typed(Prim::Eq, vec![field, rhs], None);
        let set_ty = Ty::Set(Box::new(elem));
        let xt = self.var_tm(xi);
        let one = self.singleton_checked(xt, set_ty.clone());
        let none = self.b().empty_set(set_ty.clone());
        let body = self.b().if_(test, one, none, set_ty.clone());
        let tm = self.b().for_(xi, source.tm, body, set_ty);
        let mut out = self.out(tm);
        out.rows = Some(rel);
        Ok(out)
    }

    fn key_call(&mut self, x: &Expr, args: &ast::KeyArgs, span: Span) -> R<Out> {
        let Some(rel) = self.relation_name(x) else {
            return Err(diag(x.span, "`.key(...)` follows a relation name"));
        };
        let vty = schema::key_value_ty(self.schema, rel).map_err(|e| diag(span, e))?;
        let value = match (args, &vty) {
            (ast::KeyArgs::Value(_), Ty::Record(_)) => {
                return Err(diag(
                    span,
                    format!(
                        "`{}` has a composite key; name its fields: `{}.key({})`",
                        self.schema.relation(rel).name,
                        self.schema.relation(rel).name,
                        self.schema
                            .relation(rel)
                            .key
                            .iter()
                            .map(|k| format!("{k}: ..."))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
            (ast::KeyArgs::Value(v), t) => self.check(v, t)?,
            (ast::KeyArgs::Named(ns), Ty::Record(fs)) => {
                let mut out = Vec::new();
                for (name, fty) in fs {
                    let (_, e) = ns
                        .iter()
                        .find(|(n, _)| n.text == *name)
                        .ok_or_else(|| diag(span, format!("key field `{name}` is missing")))?;
                    out.push((name.clone(), self.check_placed(e, fty)?));
                }
                if let Some((n, _)) = ns
                    .iter()
                    .find(|(n, _)| !fs.iter().any(|(f, _)| *f == n.text))
                {
                    return Err(diag(n.span, format!("`{}` is not a key field", n.text)));
                }
                let tm = self.b().record(out, vty.clone());
                self.out(tm)
            }
            (ast::KeyArgs::Named(ns), t) => match ns.as_slice() {
                [(n, e)] if self.schema.relation(rel).key == [n.text.clone()] => {
                    self.check(e, t)?
                }
                _ => {
                    return Err(diag(
                        span,
                        "this key has one field; give its value: `r.key(v)`",
                    ));
                }
            },
        };
        let ty = Ty::Key {
            rel: RelRef::Declared(rel),
            ctors: KeyCtors::All,
        };
        Ok(Out::of(self.b().key_of(rel, value.tm), ty))
    }

    fn set_literal(&mut self, es: &[Expr], expected: Option<&Ty>, span: Span) -> R<Out> {
        let elem = expected.and_then(|t| self.elem_ty(t));
        let mut outs = Vec::new();
        for e in es {
            outs.push(match &elem {
                Some(t) => self.check(e, t)?,
                None => self.synth(e)?,
            });
        }
        let elem = match elem {
            Some(t) => t,
            None => {
                let mut it = outs.iter();
                let Some(first) = it.next() else {
                    return Err(diag(span, "the type of `[]` is not known here"));
                };
                let mut j = first.ty.clone();
                for o in it {
                    j = self
                        .join(&j, &o.ty, span)?
                        .ok_or_else(|| diag(span, "the elements of a set have no common type"))?;
                }
                j
            }
        };
        let set_ty = Ty::Set(Box::new(elem));
        limit::charge(
            Pass::Check,
            outs.len().saturating_mul(set_ty.copied_nodes()),
        )
        .map_err(|s| s.at(span))?;
        let provenance = outs
            .iter()
            .map(|o| o.provenance)
            .reduce(Provenance::join)
            .unwrap_or(Provenance::Built);
        let ones: Vec<Tm> = outs
            .into_iter()
            .map(|o| self.singleton_checked(o.tm, set_ty.clone()))
            .collect();
        let tm = self.balanced_union(&ones, &set_ty);
        Ok(Out {
            tm,
            ty: set_ty,
            rows: None,
            provenance,
        })
    }

    /// Returns the union of `sets` in order, nested to a depth logarithmic in their number.
    fn balanced_union(&mut self, sets: &[Tm], ty: &Ty) -> Tm {
        match sets {
            [] => self.b().empty_set(ty.clone()),
            [one] => *one,
            _ => {
                let (left, right) = sets.split_at(sets.len() / 2);
                let a = self.balanced_union(left, ty);
                let b = self.balanced_union(right, ty);
                let a = self.placed_checked(a, ty);
                let b = self.placed_checked(b, ty);
                self.b().union(a, b, ty.clone())
            }
        }
    }

    pub(super) fn if_expr(
        &mut self,
        c: &Expr,
        a: &Expr,
        b: &Expr,
        expected: Option<&Ty>,
    ) -> R<Out> {
        let bt = self.bool_ty();
        let cond = self.check(c, &bt)?;
        let (x, y, ty) = match expected {
            Some(t) => (self.check(a, t)?, self.check(b, t)?, t.clone()),
            None => {
                let (x, y) = if self.deferred(a) && !self.deferred(b) {
                    let y = self.arm_against(b, None)?;
                    (self.arm_against(a, Some(&y.ty))?, y)
                } else {
                    let x = self.arm_against(a, None)?;
                    let y = self.arm_against(b, Some(&x.ty))?;
                    (x, y)
                };
                let j = self.join(&x.ty, &y.ty, b.span)?.ok_or_else(|| {
                    diag(
                        b.span,
                        format!(
                            "the branches of `if` have no common type: {} and {}",
                            self.show(&x.ty),
                            self.show(&y.ty)
                        ),
                    )
                })?;
                (x, y, j)
            }
        };
        let rows = self.row_origin(&x).join(self.row_origin(&y));
        let tm = self.b().if_(cond.tm, x.tm, y.tm, ty);
        let o = self.out(tm);
        Ok(self.with_row_origin(o, rows))
    }
}

pub(super) fn empty_union(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Set(es) => es.is_empty(),
        ExprKind::Binary(BinOp::Union, a, b) => empty_union(a) && empty_union(b),
        _ => false,
    }
}

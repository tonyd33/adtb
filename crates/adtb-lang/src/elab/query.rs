use super::expr::{empty_union, wants_expected};
use super::*;
use crate::ast::{BinOp, Expr, ExprKind};
use crate::kernel::{Agg, Kind, StatedVersion, Tm};
use crate::limit::{self, Pass};

/// A clause of a comprehension, elaborated: a generator, a binding or a filter.
enum Frame {
    For(Var, Tm),
    Let(Var, Tm),
    /// A `Let` evaluated only where its variable is read.
    Shared(Var, Tm),
    Where(Tm),
}

/// A comprehension elaborated up to its `select`, with the scope of the `select` still open.
pub(super) struct Body {
    frames: Vec<Frame>,
    pub(super) select: Out,
    /// Variables bound by the comprehension's generators, which no ordering key may read except through the selected value.
    binders: Vec<Var>,
}

/// The most `fix` expressions nested in one another, a bound on the height of what is checked.
const MAX_FIX_NESTING: u32 = 8;

/// Type checks `at π pins { body }`, an `at` block of a text that reads the modules of `vis`,
/// against `c`, as a query of its point `π` and of each variable of `enclosing` in order, each
/// named and typed at `c`, or with why the block cannot read it.
pub(crate) fn past_in(
    c: &Compiled<impl AsSchema>,
    vis: Visible,
    instant: bool,
    pins: &ast::Version,
    body: &Expr,
    enclosing: &[(String, Result<Ty, String>)],
) -> R<Query> {
    let mut c = Checker::registered(c, vis);
    c.pasts = &NotYet::PAST;
    let p = c.terms.var("π", c.point_ty(instant));
    let mut params = vec![p];
    for (name, ty) in enclosing {
        let v = c.bind(
            name,
            ty.clone().unwrap_or(Ty::Unit),
            None,
            Provenance::Snapshot,
        );
        if let Err(why) = ty {
            c.unpassed.insert(v, why.clone());
        }
        params.push(v);
    }
    let point = c.var_tm(p);
    let out = c.at_body(instant, point, Some(pins), body)?;
    let term = c.lams(params, out.tm, out.ty);
    Ok(Query {
        terms: c.terms,
        term,
    })
}

/// The record of the binders a group or aggregate ranges over.
struct BinderRecord {
    /// Each binder by its field name.
    labels: Vec<(String, Var)>,
    term: Tm,
    ty: Ty,
}

impl Checker<'_> {
    pub(super) fn at(
        &mut self,
        instant: bool,
        point: &Expr,
        pins: Option<&ast::Version>,
        body: &Expr,
    ) -> R<Out> {
        let pty = self.point_ty(instant);
        let p = self.check(point, &pty)?;
        let Some(v) = pins else {
            return self.at_body(instant, p.tm, pins, body);
        };
        let locals: Vec<(String, Local)> = (self.scope.visible().into_iter())
            .map(|(n, l)| (n.to_owned(), l.clone()))
            .collect();
        let known = locals
            .iter()
            .map(|(n, l)| Some((n.clone(), self.so_far(&l.ty)?)));
        let Some(enclosing) = known.collect::<Option<Vec<(String, Ty)>>>() else {
            return Ok(self.untyped(Ty::unknown()));
        };
        let block = AtBlock {
            instant,
            pins: v,
            body,
            enclosing: &enclosing,
        };
        let Some(BodyApart {
            body: apart,
            ty,
            read,
        }) = self.pasts.apart(&block)?
        else {
            return self.at_body(instant, p.tm, pins, body);
        };
        let args = (read.into_iter())
            .map(|i| self.var_tm(locals[i].1.var))
            .collect();
        let kind = Kind::AtApart {
            instant,
            point: p.tm,
            pins: Some(StatedVersion::of(v)),
            body: apart,
            args,
        };
        let tm = self.b().rebuilt(kind, &ty);
        Ok(self.out(tm))
    }

    fn point_ty(&self, instant: bool) -> Ty {
        if instant {
            return Ty::Base(Base::Instant);
        }
        Ty::Data {
            def: self.schema.prelude().position(),
            args: Vec::new(),
            ctors: None,
        }
    }

    fn at_body(
        &mut self,
        instant: bool,
        p: Tm,
        pins: Option<&ast::Version>,
        body: &Expr,
    ) -> R<Out> {
        self.at_bodies += 1;
        let b = self.synth(body);
        self.at_bodies -= 1;
        let b = b?;
        if self.elem_ty(&b.ty).is_none() {
            return Err(diag(
                body.span,
                format!("an `at` block reads a set, found {}", self.show(&b.ty)),
            ));
        }
        let ty = b.ty.clone();
        let tm = self
            .b()
            .at(instant, p, pins.map(StatedVersion::of), b.tm, ty);
        Ok(self.out(tm))
    }

    /// A generator's source, as a set and the type of its elements.
    fn generator_source(&mut self, e: &Expr) -> R<(Out, Ty)> {
        let o = self.synth(e)?;
        match self.elem_ty(&o.ty) {
            Some(t) => Ok((o, t)),
            None => Err(diag(
                e.span,
                format!("a generator ranges over a set, found {}", self.show(&o.ty)),
            )),
        }
    }

    fn clauses(
        &mut self,
        clauses: &[ast::Clause],
        frames: &mut Vec<Frame>,
        binders: &mut Vec<Var>,
    ) -> R<()> {
        for cl in clauses {
            match cl {
                ast::Clause::From(gens) => {
                    for g in gens {
                        let (src, elem) = self.generator_source(&g.source)?;
                        let v = self.bind_origin(&g.binder.text, elem, self.row_origin(&src));
                        frames.push(Frame::For(v, src.tm));
                        binders.push(v);
                    }
                }
                ast::Clause::Where(p) => {
                    let bt = self.bool_ty();
                    let o = self.check(p, &bt)?;
                    frames.push(Frame::Where(o.tm));
                }
            }
        }
        Ok(())
    }

    /// Wrap `inner`, a set, in the comprehension's generators and filters.
    fn assemble(&mut self, frames: Vec<Frame>, mut inner: Tm, set_ty: &Ty) -> Tm {
        for f in frames.into_iter().rev() {
            inner = match f {
                Frame::For(v, src) => self.b().for_(v, src, inner, set_ty.clone()),
                Frame::Let(v, bound) => self.b().let_(v, bound, inner, set_ty.clone()),
                Frame::Shared(v, bound) => self.shared(v, bound, inner),
                Frame::Where(p) => {
                    let none = self.b().empty_set(set_ty.clone());
                    self.b().if_(p, inner, none, set_ty.clone())
                }
            };
        }
        inner
    }

    /// Returns `t` with its reads of `v` reading one evaluation of `bound`, bound as far in as
    /// every read of it stays below and no loop comes between.
    fn shared(&mut self, v: Var, bound: Tm, t: Tm) -> Tm {
        let kind = self.terms.kind(t).clone();
        if kind.as_var() == Some(v) {
            return bound;
        }
        let mut children = self.terms.children(t);
        let reads: Vec<bool> = (children.iter())
            .map(|&c| self.frees.of(&self.terms, c).contains(&v))
            .collect();
        let count = reads.iter().filter(|r| **r).count();
        let branches = kind.chooses() && !reads[0];
        let once = kind.chooses() || kind.as_let().is_some();
        let looped = (kind.bound().iter().zip(&reads)).any(|(b, read)| *read && !b.is_empty());
        if count == 0 {
            return t;
        }
        if (count > 1 && !branches) || (looped && !once) {
            let x = self.terms.var_like(v);
            let renamed = BTreeMap::from([(v, x)]);
            let body = self.terms.renamed(t, &renamed, &mut self.frees);
            let ty = self.terms.ty(t).clone();
            return self.b().let_(x, bound, body, ty);
        }
        for (c, _) in children.iter_mut().zip(reads).filter(|(_, read)| *read) {
            *c = self.shared(v, bound, *c);
        }
        self.b().rebuild_kept(t, &children)
    }

    /// `for x' in source do body`, `x'` a new variable that `body` reads in place of `x`.
    pub(super) fn for_afresh(&mut self, x: Var, source: Tm, body: Tm, ty: Ty) -> Tm {
        let x2 = self.terms.var_like(x);
        let body = self
            .terms
            .renamed(body, &BTreeMap::from([(x, x2)]), &mut self.frees);
        self.b().for_(x2, source, body, ty)
    }

    /// The record of `binders` a group or aggregate ranges over, labelled by name.
    fn binder_record(&mut self, binders: &[Var]) -> BinderRecord {
        let mut labels: Vec<(String, Var)> = Vec::new();
        for &v in binders {
            let mut name = self.terms.var_info(v).name.clone();
            while labels.iter().any(|(l, _)| *l == name) {
                name.push('\'');
            }
            labels.push((name, v));
        }
        let mut fields = Vec::new();
        let mut tys: Vec<(String, Ty)> = Vec::new();
        for (l, v) in &labels {
            let t = self.var_tm(*v);
            fields.push((l.clone(), self.placed_as_is(t)));
            tys.push((l.clone(), self.terms.var_info(*v).ty.clone()));
        }
        let ty = Ty::Record(Fields::new(tys));
        let tm = self.b().record(fields, ty.clone());
        BinderRecord {
            labels,
            term: tm,
            ty,
        }
    }

    /// Elaborate a comprehension's clauses and `select`, leaving the scope of the `select` open.
    pub(super) fn comprehension_body(
        &mut self,
        c: &ast::Comprehension,
        elem: Option<&Ty>,
    ) -> R<Body> {
        self.comprehension_body_with(c, &mut |this, e| match elem {
            Some(t) => this.check(e, t),
            None => this.synth(e),
        })
    }

    /// Elaborate a comprehension's clauses, then its `select` by `select`, leaving the scope of the `select` open.
    pub(super) fn comprehension_body_with(
        &mut self,
        c: &ast::Comprehension,
        select: &mut dyn FnMut(&mut Self, &Expr) -> R<Out>,
    ) -> R<Body> {
        self.scope.push();
        let mut frames = Vec::new();
        let mut binders = Vec::new();
        self.clauses(&c.clauses, &mut frames, &mut binders)?;
        if let Some((g, after)) = &c.group {
            let value = self.synth(&g.value)?;
            let key = self.synth(&g.by)?;
            let BinderRecord {
                labels,
                term: rec,
                ty: rec_ty,
            } = self.binder_record(&binders);
            let b_ty = Ty::Set(Box::new(rec_ty.clone()));
            let one = self.singleton_checked(rec, b_ty.clone());
            let b_tm = self.assemble(std::mem::take(&mut frames), one, &b_ty);
            let xi = self.fresh(rec_ty.clone());
            let xt = self.var_tm(xi);
            let by = self.over_record(&labels, xt, key.tm);
            let row = self.fresh(rec_ty.clone());
            let row_tm = self.var_tm(row);
            let of_row = self.over_record(&labels, row_tm, value.tm);
            let rows_ty = Ty::NonEmpty(Box::new(rec_ty.clone()));
            let zeta_ty = Ty::Record(Fields::new([
                ("key".into(), key.ty),
                ("rows".into(), rows_ty.clone()),
            ]));
            let group_tm = self.b().group(xi, b_tm, by);
            self.scope.pop();
            self.scope.push();
            let zeta = self.terms.var(&g.into.text, zeta_ty.clone());
            let shared = self
                .volatile
                .called(self.schema, &self.terms, value.tm, Pass::Check);
            let (read_ty, bound) = if shared {
                let pair = [("row", row_tm, &rec_ty), ("value", of_row, &value.ty)];
                let pair_ty =
                    Ty::Record(Fields::new(pair.map(|(n, _, ty)| (n.into(), ty.clone()))));
                let fields = pair.map(|(n, t, ty)| (n.into(), self.placed_checked(t, ty)));
                let pair = self.b().record(fields.into(), pair_ty.clone());
                let read_ty = Ty::NonEmpty(Box::new(pair_ty));
                let one = self.singleton_checked(pair, read_ty.clone());
                let z = self.var_tm(zeta);
                let rows = self.b().transport_field(z, "rows");
                (read_ty.clone(), self.b().for_(row, rows, one, read_ty))
            } else {
                let fn_ty = Ty::Fn(Box::new(rec_ty), Box::new(value.ty.clone()));
                (rows_ty, self.b().lam(row, of_row, fn_ty))
            };
            let bound_ty = self.terms.ty(bound).clone();
            let read = self.fresh(bound_ty);
            self.scope.bind(
                &g.into.text,
                Local {
                    var: zeta,
                    ty: zeta_ty,
                    rows: None,
                    provenance: Provenance::Built,
                    at: self.at_bodies,
                    group: Some(Rc::new(GroupInfo {
                        value: read,
                        shared,
                        value_ty: value.ty,
                        value_rows: value.rows,
                        value_provenance: value.provenance,
                        rows_ty: read_ty,
                    })),
                },
            );
            if shared {
                frames.extend([Frame::For(zeta, group_tm), Frame::Shared(read, bound)]);
            } else {
                frames.extend([Frame::Let(read, bound), Frame::For(zeta, group_tm)]);
            }
            binders = vec![zeta, read];
            self.clauses(after, &mut frames, &mut binders)?;
        }
        let select = select(self, &c.select)?;
        Ok(Body {
            frames,
            select,
            binders,
        })
    }

    /// Close a comprehension body as a set of its selected values.
    pub(super) fn finish(&mut self, body: Body, elem: Option<&Ty>) -> Out {
        let ty = elem.cloned().unwrap_or_else(|| body.select.ty.clone());
        let set_ty = Ty::Set(Box::new(ty));
        let one = self.singleton_checked(body.select.tm, set_ty.clone());
        let key_preserving =
            (self.terms.kind(body.select.tm).as_var()).is_some_and(|v| body.binders.contains(&v));
        let empty = body
            .frames
            .iter()
            .any(|frame| matches!(frame, Frame::For(_, source) if self.empty_row_term(*source)));
        let rows = if empty {
            RowOrigin::Empty
        } else if key_preserving {
            self.row_origin(&body.select)
        } else {
            RowOrigin::Unknown(self.row_origin(&body.select).provenance())
        };
        let tm = self.assemble(body.frames, one, &set_ty);
        self.scope.pop();
        self.with_row_origin(
            Out {
                tm,
                ty: set_ty,
                rows: None,
                provenance: Provenance::Built,
            },
            rows,
        )
    }

    pub(super) fn comprehension(
        &mut self,
        c: &ast::Comprehension,
        elem: Option<&Ty>,
        span: Span,
    ) -> R<Out> {
        if c.order.is_some() {
            return Err(diag(
                span,
                "`order by` is allowed only on the outermost comprehension of a registered query or an ad hoc statement",
            ));
        }
        let body = self.comprehension_body(c, elem)?;
        Ok(self.finish(body, elem))
    }

    pub(super) fn exists(&mut self, gens: &[ast::Generator], filter: Option<&Expr>) -> R<Out> {
        self.scope.push();
        let mut frames = Vec::new();
        let mut binders = Vec::new();
        let r = (|| -> R<()> {
            self.clauses(
                &[ast::Clause::From(gens.to_vec())],
                &mut frames,
                &mut binders,
            )?;
            if let Some(p) = filter {
                self.clauses(&[ast::Clause::Where(p.clone())], &mut frames, &mut binders)?;
            }
            Ok(())
        })();
        self.scope.pop();
        r?;
        let set_ty = Ty::Set(Box::new(Ty::Unit));
        let unit = self.b().unit();
        let one = self.singleton_checked(unit, set_ty.clone());
        let tm = self.assemble(frames, one, &set_ty);
        let tm = self.b().exists(tm);
        Ok(self.out(tm))
    }

    /// Rewrite ordering keys written in the scope of a comprehension's `select` as functions of the selected value `x`.
    fn keys_over(&mut self, body: &Body, keys: &[ast::OrderKey]) -> R<(Var, Vec<(Tm, bool)>)> {
        let mut out = Vec::new();
        for k in keys {
            let o = self.synth(&k.expr)?;
            if !self.ordered(&o.ty, k.expr.span)? {
                return Err(diag(
                    k.expr.span,
                    format!(
                        "an ordering key has an ordered type, found {}",
                        self.show(&o.ty)
                    ),
                ));
            }
            out.push((o.tm, k.desc, k.expr.span));
        }
        if self.sums.inferring() {
            let x = self.fresh(body.select.ty.clone());
            return Ok((x, out.into_iter().map(|(k, desc, _)| (k, desc)).collect()));
        }
        let selected = self.terms.kind(body.select.tm).as_var();
        let x = match selected {
            Some(v) => self.terms.var_like(v),
            None => self.fresh(body.select.ty.clone()),
        };
        let mut keys_out = Vec::new();
        for (tm, desc, span) in out {
            let tm = match selected {
                Some(v) => self
                    .terms
                    .renamed(tm, &BTreeMap::from([(v, x)]), &mut self.frees),
                None => self.over_selected(tm, body.select.tm, x),
            };
            if self.mentions_any(tm, &body.binders, x) {
                return Err(diag(
                    span,
                    "an ordering key reads only the selected value, or fields the selected value holds unchanged",
                ));
            }
            keys_out.push((tm, desc));
        }
        Ok((x, keys_out))
    }

    /// Replace each subterm of `t` equal to the selected value, or to a field of it, by `x` or its field.
    fn over_selected(&mut self, t: Tm, select: Tm, x: Var) -> Tm {
        if self.same_term(t, select) {
            return self.var_tm(x);
        }
        let fields = self
            .terms
            .kind(select)
            .built_fields()
            .unwrap_or_default()
            .to_vec();
        for (label, ft) in &fields {
            if self.same_term(t, *ft) {
                let xt = self.var_tm(x);
                return self.b().field(xt, label.clone());
            }
        }
        let node = self.terms.node(t).clone();
        let kind = match node.kind {
            Kind::Field(inner, f) => Kind::Field(self.over_selected(inner, select, x), f),
            Kind::Key(inner) => Kind::Key(self.over_selected(inner, select, x)),
            Kind::Prim(p, args) => Kind::Prim(
                p,
                args.into_iter()
                    .map(|a| self.over_selected(a, select, x))
                    .collect(),
            ),
            Kind::Deref { key, reference, .. } => {
                let key = self.over_selected(key, select, x);
                return self.b().deref(key, reference);
            }
            Kind::Tag(inner) => Kind::Tag(self.over_selected(inner, select, x)),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Record(_)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::KeyOf(..)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => return t,
        };
        self.b().rebuilt(kind, &node.ty)
    }

    fn same_term(&self, a: Tm, b: Tm) -> bool {
        if a == b {
            return true;
        }
        let (na, nb) = (self.terms.node(a), self.terms.node(b));
        if !na.ty.alike_in(self.schema, &nb.ty) {
            return false;
        }
        let b = &nb.kind;
        let same = |y: Option<Tm>, x: Tm| y.is_some_and(|y| self.same_term(x, y));
        match &na.kind {
            Kind::Var(x) => b.as_var() == Some(*x),
            Kind::Field(x, f) => b
                .as_field()
                .is_some_and(|(y, g)| g == f && self.same_term(*x, y)),
            Kind::Key(x) => same(b.as_key(), *x),
            Kind::Tag(x) => same(b.as_tag(), *x),
            Kind::Deref { key, .. } => same(b.deref_key(), *key),
            Kind::Const(x) => b.as_const() == Some(x),
            Kind::Prim(p, xs) => b.as_prim().is_some_and(|(q, ys)| {
                p == q
                    && xs.len() == ys.len()
                    && xs.iter().zip(ys).all(|(x, y)| self.same_term(*x, *y))
            }),
            Kind::Record(_)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::KeyOf(..)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => false,
        }
    }

    /// Returns whether `t` reads any of `vars` other than `except`.
    fn mentions_any(&self, t: Tm, vars: &[Var], except: Var) -> bool {
        if let Kind::Var(v) = self.terms.kind(t) {
            return *v != except && vars.contains(v);
        }
        self.terms
            .children(t)
            .into_iter()
            .any(|c| self.mentions_any(c, vars, except))
    }

    /// The outermost query of a registered query or ad hoc statement, where `order by` is allowed.
    pub(super) fn top_query(&mut self, e: &Expr, expected: Option<&Ty>) -> R<Out> {
        let ExprKind::Comprehension(c) = &e.kind else {
            return match expected {
                Some(t) => self.check(e, t),
                None => self.synth(e),
            };
        };
        let Some(order) = &c.order else {
            return match expected {
                Some(t) => self.check(e, t),
                None => self.synth(e),
            };
        };
        let elem = expected.and_then(|t| self.elem_ty(t));
        let body = self.comprehension_body(c, elem.as_ref())?;
        let (x, keys) = match self.keys_over(&body, &order.keys) {
            Ok(r) => r,
            Err(d) => {
                self.scope.pop();
                return Err(d);
            }
        };
        let elem_ty = body.select.ty.clone();
        let rows = body.select.rows;
        let source = self.finish(body, elem.as_ref());
        let key_tms: Vec<Tm> = keys.iter().map(|(k, _)| *k).collect();
        if (order.take.is_some() || order.after.is_some())
            && let Some(why) = self.indeterminate(x, &elem_ty, rows, &key_tms)
        {
            return Err(diag(
                e.span,
                format!(
                    "`take` and `after` need a determinate order: include the row's key, or a field a key or unique covers{why}"
                ),
            ));
        }
        let take = match &order.take {
            Some(t) => Some(self.check(t, &Ty::Base(Base::I64))?.tm),
            None => None,
        };
        let after = match &order.after {
            Some(a) => {
                let kty = if keys.len() == 1 {
                    self.terms.ty(keys[0].0).clone()
                } else {
                    let o = self.synth(a)?;
                    let o = match self.after_want(&o.ty, &keys) {
                        Some(want) if wants_expected(a) => self.check(a, &want)?,
                        _ => o,
                    };
                    return self.after_record(o, &keys, a.span, x, source, take);
                };
                let want = self.option_ty(kty);
                Some(self.check(a, &want)?.tm)
            }
            None => None,
        };
        let ty = source.ty.clone();
        let tm = self.b().present(x, source.tm, keys, take, after, ty);
        let o = self.out(tm);
        Ok(self.with_row_origin(o, self.row_origin(&source)))
    }

    /// Returns the type `after` expects of a cursor synthesized at `ty`: an `Option` of a record
    /// with its field names, each typed as the ordering key it stands for.
    fn after_want(&self, ty: &Ty, keys: &[(Tm, bool)]) -> Option<Ty> {
        let Ty::Data { def, args, .. } = ty else {
            return None;
        };
        let [Ty::Record(fs)] = args.as_slice() else {
            return None;
        };
        if *def != self.schema.prelude().option() || fs.len() != keys.len() {
            return None;
        }
        let fields = fs
            .iter()
            .zip(keys)
            .map(|((name, _), (k, _))| (name.clone(), self.terms.ty(*k).clone()))
            .collect();
        Some(self.option_ty(Ty::Record(fields)))
    }

    /// `after c` for a compound ordering: `c` is an `Option` of a record whose fields, in order, have the keys' types.
    fn after_record(
        &mut self,
        o: Out,
        keys: &[(Tm, bool)],
        span: Span,
        x: Var,
        source: Out,
        take: Option<Tm>,
    ) -> R<Out> {
        let fields = match &o.ty {
            Ty::Data { def, args, .. } if *def == self.schema.prelude().option() => {
                match args.as_slice() {
                    [Ty::Record(fs)] => fs.clone(),
                    _ => Fields::default(),
                }
            }
            _ => Fields::default(),
        };
        if fields.len() != keys.len() {
            return Err(diag(
                span,
                format!(
                    "`after` takes an `Option` of a record with {} fields, one per ordering key",
                    keys.len()
                ),
            ));
        }
        for ((name, fty), (k, _)) in fields.iter().zip(keys) {
            let kty = self.terms.ty(*k).clone();
            if !subtype(self.schema, fty, &kty) {
                return Err(diag(
                    span,
                    format!(
                        "field `{name}` of the `after` record is compared with an ordering key of {}, found {}",
                        self.show(&kty),
                        self.show(fty)
                    ),
                ));
            }
        }
        let ty = source.ty.clone();
        let tm = self
            .b()
            .present(x, source.tm, keys.to_vec(), take, Some(o.tm), ty);
        let out = self.out(tm);
        Ok(self.with_row_origin(out, self.row_origin(&source)))
    }

    pub(super) fn top(
        &mut self,
        count: &Expr,
        keys: &[ast::OrderKey],
        c: &ast::Comprehension,
        elem: Option<&Ty>,
        span: Span,
    ) -> R<Out> {
        let n = self.check(count, &Ty::Base(Base::I64))?;
        if c.order.is_some() {
            return Err(diag(span, "`order by` is not allowed inside `top`"));
        }
        let b = self.comprehension_body(c, elem)?;
        let (x, ks) = match self.keys_over(&b, keys) {
            Ok(r) => r,
            Err(d) => {
                self.scope.pop();
                return Err(d);
            }
        };
        let elem_ty = b.select.ty.clone();
        let rows = b.select.rows;
        let source = self.finish(b, elem);
        let key_tms: Vec<Tm> = ks.iter().map(|(k, _)| *k).collect();
        if let Some(why) = self.indeterminate(x, &elem_ty, rows, &key_tms) {
            return Err(diag(
                span,
                format!(
                    "`top` needs a determinate order: include the row's key, or a field a key or unique covers{why}"
                ),
            ));
        }
        let ty = source.ty.clone();
        let tm = self.b().top(n.tm, ks, x, source.tm, ty);
        let o = self.out(tm);
        Ok(self.with_row_origin(o, self.row_origin(&source)))
    }

    pub(super) fn fix(
        &mut self,
        binds: &[(ast::Ident, Expr)],
        body: &Expr,
        expected: Option<&Ty>,
    ) -> R<Out> {
        if self.fixes == MAX_FIX_NESTING {
            return Err(diag(
                body.span,
                "this text nests too many `fix` expressions",
            ));
        }
        self.fixes += 1;
        let out = self.fix_nested(binds, body, expected);
        self.fixes -= 1;
        out
    }

    fn fix_nested(
        &mut self,
        binds: &[(ast::Ident, Expr)],
        body: &Expr,
        expected: Option<&Ty>,
    ) -> R<Out> {
        let origins = self.fix_origins(binds, &BTreeMap::new())?;
        let names: Vec<String> = binds.iter().map(|(n, _)| n.text.clone()).collect();
        let mut tys: Vec<Option<Ty>> = vec![None; binds.len()];
        let mut widened = vec![0; binds.len()];
        let mut operands: Vec<Vec<Operand<'_>>> = (binds.iter())
            .map(|(_, e)| Operand::all(e, &names))
            .collect();
        let mut from_select = false;
        loop {
            let mut changed = false;
            for (i, operands) in operands.iter_mut().enumerate() {
                for Operand { op, reads, read } in operands {
                    let op = *op;
                    let now: Vec<usize> = reads.iter().map(|&j| widened[j]).collect();
                    if read.as_ref() == Some(&now) {
                        continue;
                    }
                    let scope = names.len() + reads.len();
                    limit::charge(Pass::Check, scope).map_err(|s| s.at(op.span))?;
                    let unknown: Vec<&str> = names
                        .iter()
                        .zip(&tys)
                        .filter(|(_, t)| t.is_none())
                        .map(|(n, _)| n.as_str())
                        .collect();
                    let reads_unknown = mentions_names(op, &unknown);
                    if reads_unknown && !from_select {
                        continue;
                    }
                    *read = Some(now);
                    self.scope.push();
                    for &j in &*reads {
                        if let Some(t) = &tys[j] {
                            let t = Ty::Set(Box::new(t.clone()));
                            self.bind_origin(&names[j], t, origins[j]);
                        }
                    }
                    let el = if reads_unknown {
                        self.select_bound(op, &unknown)
                    } else {
                        self.synth(op).and_then(|o| {
                            self.elem_ty(&o.ty).map(Some).ok_or_else(|| {
                                diag(
                                    op.span,
                                    format!("a `fix` binder is a set, found {}", self.show(&o.ty)),
                                )
                            })
                        })
                    };
                    self.scope.pop();
                    let Some(el) = el? else {
                        continue;
                    };
                    let next = match &tys[i] {
                        None => el,
                        Some(t) => self.join(&t.clone(), &el, op.span)?.ok_or_else(|| {
                            diag(
                                op.span,
                                format!(
                                    "the operands of `union` have no common type: {} and {}",
                                    self.show(t),
                                    self.show(&el)
                                ),
                            )
                        })?,
                    };
                    if tys[i].as_ref().is_none_or(|t| self.widens(t, &next)) {
                        widened[i] += 1;
                        if widened[i] > 1 + self.widenings(&next) {
                            return Err(Diag::internal(
                                op.span,
                                format!("{} was widened once too often", self.show(&next)),
                            ));
                        }
                        tys[i] = Some(next);
                        changed = true;
                    }
                }
            }
            if !changed {
                if from_select || tys.iter().all(Option::is_some) {
                    break;
                }
                from_select = true;
            }
        }
        if let Some((n, _)) = binds
            .iter()
            .zip(&tys)
            .find(|(_, t)| t.is_none())
            .map(|(b, _)| b)
        {
            return Err(diag(
                n.span,
                format!(
                    "the type of `{}` is not known: give it a `union` operand whose `select` does not read the `fix` binders",
                    n.text
                ),
            ));
        }
        self.scope.push();
        let mut vars = Vec::new();
        for ((n, t), origin) in names.iter().zip(&tys).zip(&origins) {
            vars.push(self.bind_origin(n, Ty::Set(Box::new(t.clone().expect("solved"))), *origin));
        }
        let mut bound = Vec::new();
        let r = (|| -> R<Out> {
            for (i, (n, e)) in binds.iter().enumerate() {
                if self.sums.inferring() {
                    // The loop above read every operand at the types solved.
                    break;
                }
                let want = Ty::Set(Box::new(tys[i].clone().expect("solved")));
                let o = self.check(e, &want)?;
                if !self.row_origin(&o).within(origins[i]) {
                    return Err(Diag::internal(
                        n.span,
                        format!(
                            "the rows of `{}` come from more than the row origin its binder was given",
                            n.text
                        ),
                    ));
                }
                bound.push((vars[i], o.tm));
            }
            match expected {
                Some(t) => self.check(body, t),
                None => self.synth(body),
            }
        })();
        self.scope.pop();
        let b = r?;
        let ty = b.ty.clone();
        let tm = self.b().fix(bound, b.tm, ty);
        let o = self.out(tm);
        Ok(self.with_row_origin(o, self.row_origin(&b)))
    }

    /// Returns the most times a join can widen a type into `ty`: once for each constructor of each
    /// sum and each selection it holds, and once for each other type in it.
    fn widenings(&self, ty: &Ty) -> usize {
        let here = match ty {
            Ty::Data { def, .. } => self.schema.ty(*def).ctors().len(),
            Ty::Key {
                rel: RelRef::Declared(rel),
                ..
            } => (self.schema.ty(self.schema.relation(*rel).elem_def).ctors()).len(),
            Ty::Sum { ctors, .. } => ctors.len(),
            // One more for a value read where one type alone is taken.
            Ty::Open(open) => 1 + open.names.len(),
            _ => 0,
        };
        let within = ty.children().into_iter().map(|t| self.widenings(t));
        within.fold(1 + here, usize::saturating_add)
    }

    /// Returns the type of the `select` of comprehension `op` when it reads none of `unknown`, its
    /// generators over sources that read none of them bound and its other clauses left out.
    fn select_bound(&mut self, op: &Expr, unknown: &[&str]) -> R<Option<Ty>> {
        let ExprKind::Comprehension(c) = &op.kind else {
            return Ok(None);
        };
        if c.group.is_some() {
            return Ok(None);
        }
        let mut unknown = unknown.to_vec();
        let mut kept = Vec::new();
        for clause in &c.clauses {
            let ast::Clause::From(gens) = clause else {
                continue;
            };
            for g in gens {
                if mentions_names(&g.source, &unknown) {
                    unknown.push(&g.binder.text);
                } else {
                    kept.push(g.clone());
                }
            }
        }
        if mentions_names(&c.select, &unknown) {
            return Ok(None);
        }
        if kept.is_empty() {
            return self.synth(&c.select).map(|o| Some(o.ty));
        }
        let reduced = ast::Comprehension {
            clauses: vec![ast::Clause::From(kept)],
            group: None,
            select: c.select.clone(),
            order: None,
        };
        let o = self.comprehension(&reduced, None, op.span)?;
        Ok(self.elem_ty(&o.ty))
    }

    pub(super) fn aggregate(
        &mut self,
        f: PreludeFn,
        value: &Expr,
        gens: &[ast::Generator],
        filter: Option<&Expr>,
        span: Span,
    ) -> R<Out> {
        let name = f.name();
        let PreludeFn::Aggregate(a) = f else {
            return Err(diag(span, format!("`{name}` is not an aggregate")));
        };
        let op = match a {
            AggregateFn::Count => Agg::Count,
            AggregateFn::Sum => Agg::Sum,
            AggregateFn::Min => Agg::Min,
            AggregateFn::Max => Agg::Max,
            AggregateFn::Avg => Agg::Avg,
        };
        self.scope.push();
        let r = self.aggregate_in(op, name, value, gens, filter);
        self.scope.pop();
        r
    }

    fn group_local(&self, e: &Expr) -> Option<Local> {
        let ExprKind::Name(q) = &e.kind else {
            return None;
        };
        if q.module.is_some() {
            return None;
        }
        self.scope
            .lookup(&q.name.text)
            .filter(|l| l.group.is_some())
            .cloned()
    }

    /// `agg α (x in Q . e)` for one generator over a set; otherwise `agg α (ξ in B . e)` with `B` the records of the generators' bindings, a generator over a group ranging over its rows.
    pub(super) fn aggregate_in(
        &mut self,
        op: Agg,
        name: &str,
        value: &Expr,
        gens: &[ast::Generator],
        filter: Option<&Expr>,
    ) -> R<Out> {
        let single = gens.len() == 1 && self.group_local(&gens[0].source).is_none();
        let (var, source, nonempty, record_binders) = if single {
            let g = &gens[0];
            let (src, elem) = self.generator_source(&g.source)?;
            let v = self.bind(&g.binder.text, elem.clone(), src.rows, src.provenance);
            let source = match filter {
                None => src.tm,
                Some(p) => {
                    let bt = self.bool_ty();
                    let pt = self.check(p, &bt)?;
                    let set_ty = Ty::Set(Box::new(elem));
                    let xt = self.var_tm(v);
                    let one = self.singleton_checked(xt, set_ty.clone());
                    let none = self.b().empty_set(set_ty.clone());
                    let body = self.b().if_(pt.tm, one, none, set_ty.clone());
                    self.for_afresh(v, src.tm, body, set_ty)
                }
            };
            (v, source, false, Vec::new())
        } else {
            let nonempty = gens.len() == 1 && filter.is_none();
            let set_of = |t: Ty| {
                if nonempty {
                    Ty::NonEmpty(Box::new(t))
                } else {
                    Ty::Set(Box::new(t))
                }
            };
            let mut frames = Vec::new();
            let mut binders = Vec::new();
            for g in gens {
                if let Some(local) = self.group_local(&g.source) {
                    let info = local.group.clone().expect("a group");
                    let row_ty = self.elem_ty(&info.rows_ty).expect("rows is a set");
                    let rows_tm = self.group_rows(local.var, &info);
                    let xi = self.fresh(row_ty);
                    frames.push(Frame::For(xi, rows_tm));
                    binders.push(xi);
                    let xt = self.var_tm(xi);
                    let gv = self.group_value(&info, xt);
                    let one = self.singleton_checked(gv, set_of(info.value_ty.clone()));
                    let y = self.bind(
                        &g.binder.text,
                        info.value_ty.clone(),
                        info.value_rows,
                        info.value_provenance,
                    );
                    frames.push(Frame::For(y, one));
                    binders.push(y);
                } else {
                    let (src, elem) = self.generator_source(&g.source)?;
                    let v = self.bind(&g.binder.text, elem, src.rows, src.provenance);
                    frames.push(Frame::For(v, src.tm));
                    binders.push(v);
                }
            }
            if let Some(p) = filter {
                let bt = self.bool_ty();
                let pt = self.check(p, &bt)?;
                frames.push(Frame::Where(pt.tm));
            }
            let BinderRecord {
                labels,
                term: rec,
                ty: rec_ty,
            } = self.binder_record(&binders);
            let set_ty = set_of(rec_ty.clone());
            let one = self.singleton_checked(rec, set_ty.clone());
            let source = self.assemble(frames, one, &set_ty);
            let xi = self.fresh(rec_ty);
            (xi, source, nonempty, labels)
        };
        let v = match op {
            Agg::User(a) => {
                let def = &self.schema.aggregates[a as usize];
                let [(_, input)] = def.params.as_slice() else {
                    return Err(diag(
                        value.span,
                        format!("`{name}` is refused: an aggregate takes exactly one parameter"),
                    ));
                };
                let input = input.clone();
                self.check(value, &input)?
            }
            _ => self.synth(value)?,
        };
        let ty = match op {
            Agg::Count => Ty::Base(Base::I64),
            Agg::Sum => {
                if !self.is_num(&v.ty) {
                    return Err(diag(
                        value.span,
                        format!("`sum` adds numbers, found {}", self.show(&v.ty)),
                    ));
                }
                v.ty.clone()
            }
            Agg::Min | Agg::Max => {
                if !self.ordered(&v.ty, value.span)? {
                    return Err(diag(
                        value.span,
                        format!("`{name}` needs an ordered type, found {}", self.show(&v.ty)),
                    ));
                }
                if nonempty {
                    v.ty.clone()
                } else {
                    self.option_ty(v.ty.clone())
                }
            }
            Agg::Avg => {
                if !matches!(v.ty, Ty::Base(Base::F32 | Base::F64)) {
                    return Err(diag(
                        value.span,
                        format!(
                            "`avg` averages `F32` or `F64`, found {}; convert first",
                            self.show(&v.ty)
                        ),
                    ));
                }
                if nonempty {
                    v.ty.clone()
                } else {
                    self.option_ty(v.ty.clone())
                }
            }
            Agg::User(a) => {
                let result = &self.schema.aggregates[a as usize].result;
                let result = result.written_at(value.span.start);
                if nonempty {
                    result
                } else {
                    self.option_ty(result)
                }
            }
        };
        let body = if single {
            v.tm
        } else {
            let xt = self.var_tm(var);
            self.over_record(&record_binders, xt, v.tm)
        };
        Ok(Out::of(self.b().agg(op, nonempty, var, source, body), ty))
    }
}

/// An operand of the `union` of a `fix` binder.
struct Operand<'e> {
    op: &'e Expr,
    /// The binders of the `fix` it names.
    reads: Vec<usize>,
    /// How often each of them was widened when its type was last inferred.
    read: Option<Vec<usize>>,
}

impl<'e> Operand<'e> {
    /// Returns the operands of `e` but the empty sets, among binders `names`.
    fn all(e: &'e Expr, names: &[String]) -> Vec<Operand<'e>> {
        let mut operands = Vec::new();
        union_operands(e, &mut operands);
        operands.retain(|op| !empty_union(op));
        let of = |op| Operand {
            op,
            reads: named_in(op, names),
            read: None,
        };
        operands.into_iter().map(of).collect()
    }
}

/// Returns the position of each of `names` that `e` names unqualified, as a value or a call's
/// callee.
fn named_in(e: &Expr, names: &[String]) -> Vec<usize> {
    let mut found = vec![false; names.len()];
    crate::visit::each_expr(e, &mut |x| {
        if let ExprKind::Name(q) | ExprKind::Call { callee: q, .. } = &x.kind
            && q.module.is_none()
        {
            for (found, n) in found.iter_mut().zip(names) {
                *found |= *n == q.name.text;
            }
        }
    });
    (0..names.len()).filter(|&j| found[j]).collect()
}

/// Flatten `a union b union ...` into its operands.
fn union_operands<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &e.kind {
        ExprKind::Binary(BinOp::Union, a, b) => {
            union_operands(a, out);
            union_operands(b, out);
        }
        _ => out.push(e),
    }
}

/// Returns whether `e` names any of `names` as an unqualified value.
fn mentions_names(e: &Expr, names: &[&str]) -> bool {
    let mut found = false;
    crate::visit::each_expr(e, &mut |x| {
        if let ExprKind::Name(q) = &x.kind
            && q.module.is_none()
            && names.contains(&q.name.text.as_str())
        {
            found = true;
        }
    });
    found
}

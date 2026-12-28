use std::borrow::Cow;

use super::*;
use crate::ast::{Arm, CtorSel, Expr, ExprKind, Lit, Pattern, PatternKind, Payload, UnOp};
use crate::kernel::Prim;
use crate::limit::{self, Pass};
use crate::schema::CtorField;

/// A pattern elaborated against the type of the value it matches.
#[derive(Clone, Debug)]
enum Pat {
    /// `_`, a binder, or a field a record pattern leaves out.
    Wild {
        binder: Option<String>,
        span: Span,
    },
    Lit {
        tm: Tm,
        span: Span,
    },
    /// A constructor, or every member of a named set.
    Ctor {
        set: CtorSet,
        binder: Option<String>,
        fields: Vec<(String, Pat)>,
        span: Span,
    },
    Or(Vec<Pat>),
}

impl Pat {
    fn wild(span: Span) -> Pat {
        Pat::Wild { binder: None, span }
    }

    fn span(&self) -> Span {
        match self {
            Pat::Wild { span, .. } | Pat::Lit { span, .. } | Pat::Ctor { span, .. } => *span,
            Pat::Or(alts) => alts[0].span(),
        }
    }

    /// The alternatives of an or-pattern, flattened; the pattern itself otherwise.
    fn alts(&self) -> Vec<&Pat> {
        match self {
            Pat::Or(alts) => alts.iter().flat_map(Pat::alts).collect(),
            p => vec![p],
        }
    }
}

/// A value no arm covers, printed as a pattern.
#[derive(Clone)]
enum Witness {
    Any,
    Ctor {
        name: String,
        fields: Vec<(String, Witness)>,
    },
}

impl Witness {
    fn show(&self) -> String {
        match self {
            Witness::Any => "_".to_string(),
            Witness::Ctor { name, fields } if fields.is_empty() => name.clone(),
            Witness::Ctor { name, fields } => {
                let shown: Vec<String> = fields
                    .iter()
                    .filter(|(_, w)| !matches!(w, Witness::Any))
                    .map(|(f, w)| format!("{f}: {}", w.show()))
                    .collect();
                if shown.is_empty() {
                    format!("{name} _")
                } else {
                    format!("{name} {{ {} }}", shown.join(", "))
                }
            }
        }
    }
}

enum Head {
    Ctor(u32),
    Lit(Tm),
}

/// What a pattern's binders do.
#[derive(Clone, Copy)]
enum Binding<'b> {
    None,
    /// Bind each name of the map with a `Let`; a name it leaves out binds nothing.
    Lets(&'b BTreeMap<String, Var>),
    /// Continue with the value of the name in place of the continuation.
    Value(&'b str),
}

struct Cx<'b> {
    binds: Binding<'b>,
    res: &'b Ty,
}

/// An arm's guard and body, each under a `Let` per name of the arm that selects the name's value from the scrutinee.
#[derive(Clone, Copy)]
struct Selected {
    guard: Option<Tm>,
    body: Tm,
}

/// A term under match, its type and where the value it is of came from.
#[derive(Clone, Copy)]
struct Scrutinee<'t> {
    tm: Tm,
    ty: &'t Ty,
    provenance: Provenance,
}

/// Where matching continues: `k` on a match, `f` otherwise.
#[derive(Clone, Copy)]
struct Cont {
    k: Tm,
    f: Tm,
}

/// A subproblem of the usefulness search: whether `q` matches a value no row of `rows` matches.
struct Task<'r> {
    rows: Cow<'r, [Vec<Pat>]>,
    /// The columns of `q`, last first.
    q: Vec<Pat>,
    /// The types of the columns, last first.
    tys: Vec<Ty>,
    /// The last step of the trail from the search's root to this task.
    at: Option<usize>,
}

/// How a subproblem's witness becomes its parent's.
enum Step {
    /// Prepend this value.
    Front(Witness),
    /// Take the leading values as the fields `cols` of constructor `name`.
    Ctor { name: String, cols: Vec<String> },
}

/// Returns the witness of the search's root, given that the task at `at` has the empty witness.
fn witness(trail: &[(Step, Option<usize>)], mut at: Option<usize>) -> Vec<Witness> {
    let mut w = Vec::new();
    while let Some(i) = at {
        let (step, up) = &trail[i];
        match step {
            Step::Front(x) => w.insert(0, x.clone()),
            Step::Ctor { name, cols } => {
                let rest = w.split_off(cols.len());
                let fields = cols.iter().cloned().zip(w).collect();
                w = vec![Witness::Ctor {
                    name: name.clone(),
                    fields,
                }];
                w.extend(rest);
            }
        }
        at = *up;
    }
    w
}

pub(super) struct ArmIr {
    pat: Pat,
    binds: BTreeMap<String, Var>,
    pub(super) locals: Vec<(String, Local)>,
    /// The binders as the guard sees them, each a variable of its own.
    guard_binds: BTreeMap<String, Var>,
    pub(super) guard_locals: Vec<(String, Local)>,
    pub(super) guard: Option<Tm>,
    pub(super) body: Option<Out>,
}

/// A `match` whose patterns and coverage are checked and whose arm bodies are not yet.
pub(super) struct Matched {
    pub(super) scrutinee: Out,
    sty: Ty,
    pub(super) arms: Vec<ArmIr>,
}

/// A binder a pattern introduces, before the alternatives of its arm are joined.
struct Bound {
    name: String,
    ty: Ty,
    origin: RowOrigin,
    span: Span,
}

impl Checker<'_> {
    /// The constructors of a sum position, by index; `None` for a scalar.
    fn signature(&self, ty: &Ty) -> Option<Vec<(u32, String)>> {
        match ty {
            Ty::Data { def, .. }
                if !matches!(self.schema.ty(*def).kind, TypeDefKind::Sum { .. }) =>
            {
                None
            }
            Ty::Data { .. } | Ty::Sum { .. } | Ty::Tag(_) => ctor_names(self.schema, ty),
            _ => None,
        }
    }

    /// The fields of constructor `c` of a sum position, header first.
    fn ctor_cols(&self, ty: &Ty, c: u32) -> Vec<(String, Ty)> {
        fields_of_ctor(self.schema, ty, c)
            .into_iter()
            .map(|CtorField { name: n, ty: t, .. }| (n, t))
            .collect()
    }

    fn lit_eq(&self, a: Tm, b: Tm) -> bool {
        match (self.terms.kind(a).as_const(), self.terms.kind(b).as_const()) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        }
    }

    /// Elaborate a `match`: check its patterns, coverage and arms, and compile it to a `case` tree.
    pub(super) fn match_expr(
        &mut self,
        scrutinee: &Expr,
        arms: &[Arm],
        expected: Option<&Ty>,
        span: Span,
    ) -> R<Out> {
        let heads: Vec<(&[Pattern], bool)> = arms
            .iter()
            .map(|a| (a.patterns.as_slice(), a.guard.is_some()))
            .collect();
        let mut m = self.match_patterns(scrutinee, &heads, span)?;
        let ty = self.arm_bodies(arms, &mut m.arms, expected)?;
        Ok(self.match_compile(m, ty))
    }

    /// Check a match's scrutinee, the patterns of each arm given with whether it has a guard, and coverage.
    pub(super) fn match_patterns(
        &mut self,
        scrutinee: &Expr,
        arms: &[(&[Pattern], bool)],
        span: Span,
    ) -> R<Matched> {
        let s = self.synth(scrutinee)?;
        let matched = s.ty.clone();
        let (s, by_key) = match &s.ty {
            Ty::Key { rel, ctors } => {
                match (ctors, self.late_writer) {
                    (KeyCtors::Late(_), Some(writer)) => {
                        return Err(diag(
                            scrutinee.span,
                            format!(
                                "a {writer} may not match by constructor through {}: it has a selection this migration resolves at its end",
                                self.show(&s.ty)
                            ),
                        ));
                    }
                    (KeyCtors::All | KeyCtors::Only(_) | KeyCtors::Late(_), _) => {}
                }
                let rel = self
                    .schema
                    .relation_of(*rel)
                    .map_err(|e| diag(scrutinee.span, e))?;
                let ctors = match ctors {
                    KeyCtors::All | KeyCtors::Late(_) => None,
                    KeyCtors::Only(cs) => Some(cs.clone()),
                };
                (self.deref(s, rel, ctors), true)
            }
            Ty::Set(_) | Ty::NonEmpty(_) | Ty::Group(..) => {
                return Err(diag(
                    scrutinee.span,
                    format!(
                        "a match examines one value, found {}; a set is ranged over",
                        self.show(&s.ty)
                    ),
                ));
            }
            Ty::Fn(..) | Ty::Change | Ty::Unit => {
                return Err(diag(
                    scrutinee.span,
                    format!("a match does not examine {}", self.show(&s.ty)),
                ));
            }
            _ => (s, false),
        };
        self.matching(span, matched);
        let sty = s.ty.clone();
        let is_sum = self.signature(&sty).is_some();
        let mut irs = Vec::new();
        for (patterns, guarded) in arms {
            let origin = self.row_origin(&s);
            let mut ir = self.arm_patterns(patterns, &sty, origin, is_sum, by_key)?;
            if *guarded {
                for (name, local) in &ir.locals {
                    let var = self.terms.var(name, local.ty.clone());
                    ir.guard_binds.insert(name.clone(), var);
                    let local = Local {
                        var,
                        ..local.clone()
                    };
                    ir.guard_locals.push((name.clone(), local));
                }
            }
            irs.push(ir);
        }
        if self.sums.inferring() {
            return Ok(Matched {
                scrutinee: s,
                sty,
                arms: irs,
            });
        }
        if is_sum && !self.adhoc() {
            let rows: Vec<Vec<Pat>> = irs.iter().map(|a| vec![a.pat.clone()]).collect();
            self.wild_rule(rows, vec![sty.clone()])?;
        }
        let mut covered: Vec<Vec<Pat>> = Vec::new();
        for ((_, guarded), ir) in arms.iter().zip(&irs) {
            let alts = ir.pat.alts();
            let before = covered.len();
            for alt in &alts {
                let q = vec![(*alt).clone()];
                let useful = self.useful(&covered, &q, std::slice::from_ref(&sty));
                if useful.map_err(|s| s.at(span))?.is_none() {
                    return Err(diag(
                        alt.span(),
                        if alts.len() == 1 {
                            "this arm is unreachable: the arms before it cover every value it matches"
                        } else {
                            "this alternative is unreachable: the arms and alternatives before it cover every value it matches"
                        },
                    ));
                }
                covered.push(q);
            }
            covered.truncate(before);
            if !guarded {
                covered.push(vec![ir.pat.clone()]);
            }
        }
        let wild = vec![Pat::wild(span)];
        let useful = || self.useful(&covered, &wild, std::slice::from_ref(&sty));
        if self.coverage
            && let Some(w) = useful().map_err(|s| s.at(span))?
        {
            return Err(match (&w[0], is_sum) {
                (Witness::Any, false) => diag(
                    span,
                    format!(
                        "a match on {} does not cover every value: literal patterns never cover a scalar, so end it with `_` or a binder",
                        self.show(&sty)
                    ),
                ),
                (w, _) => diag(span, format!("match does not cover `{}`", w.show())),
            });
        }
        Ok(Matched {
            scrutinee: s,
            sty,
            arms: irs,
        })
    }

    /// Compile a match whose arm bodies are checked, at type `ty`, to a `case` tree.
    pub(super) fn match_compile(&mut self, m: Matched, ty: Ty) -> Out {
        let Matched {
            scrutinee: s,
            sty,
            arms: irs,
        } = m;
        let rows = {
            irs.iter().fold(RowOrigin::Empty, |origin, arm| {
                origin.join(self.row_origin(arm.body.as_ref().expect("checked")))
            })
        };
        if self.sums.inferring() {
            let o = self.ends_of(s.tm, &irs, ty);
            return self.with_row_origin(o, rows);
        }
        let xi = self.fresh(sty.clone());
        let whole = Scrutinee {
            tm: self.var_tm(xi),
            ty: &sty,
            provenance: s.provenance,
        };
        let selected: Vec<Option<Selected>> = irs
            .iter()
            .map(|arm| self.selected(whole, arm, &ty))
            .collect();
        let body = match self.signature(&sty) {
            Some(sig) => {
                let mut case_arms = Vec::new();
                for (c, _) in sig {
                    let row = restrict(self.schema, &sty, vec![c]);
                    let x = self.fresh(row.clone());
                    let tm = self.var_tm(x);
                    let y = Scrutinee {
                        tm,
                        ty: &row,
                        ..whole
                    };
                    let m = self.chain(Some(c), y, &irs, &selected, &ty);
                    case_arms.push(CaseArm {
                        ctor: c,
                        var: x,
                        body: m,
                    });
                }
                self.b().case(whole.tm, case_arms, ty.clone())
            }
            None => self.chain(None, whole, &irs, &selected, &ty),
        };
        let tm = self.b().let_(xi, s.tm, body, ty);
        let o = self.out(tm);
        self.with_row_origin(o, rows)
    }

    /// Returns a term of type `ty` that ends where the `arms` of a match on `s` do, each name an arm
    /// gives the whole value bound to `s`, for the walk that infers sums.
    fn ends_of(&mut self, s: Tm, arms: &[ArmIr], ty: Ty) -> Out {
        let mut tm = self.untyped(ty.clone()).tm;
        for arm in arms.iter().rev() {
            let mut body = arm.body.as_ref().expect("checked").tm;
            for p in arm.pat.alts() {
                if let Pat::Ctor { binder, .. } | Pat::Wild { binder, .. } = p
                    && let Some(&x) = binder.as_ref().and_then(|name| arm.binds.get(name))
                {
                    body = self.b().let_(x, s, body, ty.clone());
                }
            }
            tm = self.b().if_(s, body, tm, ty.clone());
        }
        self.out(tm)
    }

    /// Elaborate an arm's alternatives and join the types of the names they bind.
    fn arm_patterns(
        &mut self,
        patterns: &[Pattern],
        sty: &Ty,
        origin: RowOrigin,
        is_sum: bool,
        by_key: bool,
    ) -> R<ArmIr> {
        let mut alts = Vec::new();
        let mut bound: Vec<Vec<Bound>> = Vec::new();
        for p in patterns {
            let mut bs = Vec::new();
            let pat = match self.pattern(p, sty, origin, &mut bs) {
                Err(_) if self.sums.inferring() => {
                    bs = rows::bound_names(p)
                        .into_iter()
                        .map(|name| Bound {
                            name,
                            ty: Ty::unknown(),
                            origin: RowOrigin::BUILT,
                            span: p.span,
                        })
                        .collect();
                    Pat::wild(p.span)
                }
                pat => pat?,
            };
            alts.push(pat);
            bound.push(bs);
            let named = matches!(p.kind, PatternKind::Ctor { .. });
            if by_key && !named {
                return Err(diag(
                    p.span,
                    "a match on a key matches the referenced row by its constructor; `_` and a binder are not patterns for a key",
                ));
            }
            if is_sum && !named && !self.adhoc() {
                return Err(diag(
                    p.span,
                    format!(
                        "`_` and a binder do not match a value of a sum; name the constructors of {}",
                        self.show(sty)
                    ),
                ));
            }
        }
        let first: Vec<&str> = bound[0].iter().map(|b| b.name.as_str()).collect();
        for (bs, p) in bound.iter().zip(patterns).skip(1) {
            let mut names: Vec<&str> = bs.iter().map(|b| b.name.as_str()).collect();
            let mut want = first.clone();
            names.sort_unstable();
            want.sort_unstable();
            if names != want {
                return Err(diag(
                    p.span,
                    "every alternative of an or-pattern binds the same names",
                ));
            }
        }
        let mut binds = BTreeMap::new();
        let mut locals = Vec::new();
        for b in &bound[0] {
            let mut ty = b.ty.clone();
            let mut origin = b.origin;
            for other in bound
                .iter()
                .skip(1)
                .flat_map(|bs| bs.iter().filter(|o| o.name == b.name))
            {
                ty = self.join(&ty, &other.ty, other.span)?.ok_or_else(|| {
                    diag(
                        other.span,
                        format!(
                            "`{}` has no common type across the alternatives: {} and {}",
                            b.name,
                            self.show(&ty),
                            self.show(&other.ty)
                        ),
                    )
                })?;
                origin = origin.join(other.origin);
            }
            let var = self.terms.var(&b.name, ty.clone());
            binds.insert(b.name.clone(), var);
            locals.push((
                b.name.clone(),
                Local {
                    var,
                    ty,
                    rows: origin.relation(),
                    provenance: origin.provenance(),
                    group: None,
                },
            ));
        }
        let pat = if alts.len() == 1 {
            alts.pop().expect("one alternative")
        } else {
            Pat::Or(alts)
        };
        Ok(ArmIr {
            pat,
            binds,
            locals,
            guard_binds: BTreeMap::new(),
            guard_locals: Vec::new(),
            guard: None,
            body: None,
        })
    }

    /// Elaborate `p` against a value of `ty`; `origin` is where that value came from when `p` is at the top.
    fn pattern(&mut self, p: &Pattern, ty: &Ty, origin: RowOrigin, out: &mut Vec<Bound>) -> R<Pat> {
        let bind = |name: &ast::Ident, ty: Ty, origin: RowOrigin, out: &mut Vec<Bound>| -> R<()> {
            if out.iter().any(|b| b.name == name.text) {
                return Err(diag(
                    name.span,
                    format!("`{}` is bound twice in one pattern", name.text),
                ));
            }
            out.push(Bound {
                name: name.text.clone(),
                ty,
                origin,
                span: name.span,
            });
            Ok(())
        };
        match &p.kind {
            PatternKind::Wildcard => Ok(Pat::wild(p.span)),
            PatternKind::Bind(x) => {
                bind(x, ty.clone(), origin, out)?;
                Ok(Pat::Wild {
                    binder: Some(x.text.clone()),
                    span: p.span,
                })
            }
            PatternKind::Lit { neg, lit } => {
                if self.signature(ty).is_some() {
                    return Err(diag(
                        p.span,
                        format!(
                            "a literal pattern matches a scalar; {} is matched by its constructors",
                            self.show(ty)
                        ),
                    ));
                }
                let e = Expr {
                    kind: ExprKind::Lit(lit.clone()),
                    span: p.span,
                };
                let e = if *neg {
                    Expr {
                        kind: ExprKind::Unary(UnOp::Neg, Box::new(e)),
                        span: p.span,
                    }
                } else {
                    e
                };
                if matches!(lit, Lit::Bool(_)) {
                    return Err(diag(p.span, "`true` and `false` are constructor patterns"));
                }
                let o = self.check(&e, ty)?;
                Ok(Pat::Lit {
                    tm: o.tm,
                    span: p.span,
                })
            }
            PatternKind::Ctor {
                path,
                ctor,
                payload,
            } => {
                if matches!(ty, Ty::Key { .. }) {
                    return Err(diag(
                        p.span,
                        "a nested pattern does not follow a reference; bind the key and match it in the arm",
                    ));
                }
                let name = ctor.as_ref().unwrap_or(&path.name);
                self.reads_ctor(ty, &name.text, name.span);
                let (matched, opened) = (ty, self.opened(ty));
                let ty = opened.as_ref();
                let set = self.pattern_ctor(ty, path, ctor.as_ref(), p.span)?;
                let def = match ty {
                    Ty::Data { def, .. } => Some(*def),
                    _ => None,
                };
                if let Some(d) = def {
                    self.record_sel(d, origin.relation(), &CtorSel::One(name.clone()));
                } else {
                    self.anonymous_ctor(name.span);
                }
                let row = self.row_of(matched, ty, set.clone());
                let cols: Vec<(String, Ty)> = if set.len() == 1 {
                    self.ctor_cols(ty, set[0])
                } else {
                    self.fields_of(&row)
                };
                let mut binder = None;
                let mut fields = Vec::new();
                match payload {
                    None => {
                        if set.iter().any(|&c| !self.ctor_cols(ty, c).is_empty()) {
                            return Err(diag(
                                p.span,
                                format!(
                                    "`{}` has fields; match any of its values with `{} _`",
                                    name.text, name.text
                                ),
                            ));
                        }
                    }
                    Some(Payload::Wildcard) => {}
                    Some(Payload::Bind(x)) => {
                        bind(x, row, origin, out)?;
                        binder = Some(x.text.clone());
                    }
                    Some(Payload::Record(fs)) => {
                        for f in fs {
                            let Some((_, fty)) = cols.iter().find(|(n, _)| *n == f.field.text)
                            else {
                                return Err(diag(
                                    f.field.span,
                                    format!("{} has no field `{}`", self.show(&row), f.field.text),
                                ));
                            };
                            if fields.iter().any(|(n, _)| *n == f.field.text) {
                                return Err(diag(
                                    f.field.span,
                                    format!("field `{}` is matched twice", f.field.text),
                                ));
                            }
                            if let Some(d) = def {
                                let pun = f.pattern.is_none();
                                self.field_named(f.field.span, d, Some(&set), &f.field.text, pun);
                            }
                            let sub = match &f.pattern {
                                None => {
                                    bind(&f.field, fty.clone(), RowOrigin::BUILT, out)?;
                                    Pat::Wild {
                                        binder: Some(f.field.text.clone()),
                                        span: f.field.span,
                                    }
                                }
                                Some(fp) => self.pattern(fp, fty, RowOrigin::BUILT, out)?,
                            };
                            fields.push((f.field.text.clone(), sub));
                        }
                    }
                }
                Ok(Pat::Ctor {
                    set,
                    binder,
                    fields,
                    span: p.span,
                })
            }
        }
    }

    /// Resolve a constructor or named set written in a pattern against the type of the value it matches.
    fn pattern_ctor(
        &self,
        ty: &Ty,
        path: &ast::QName,
        ctor: Option<&ast::Ident>,
        span: Span,
    ) -> R<CtorSet> {
        let name = ctor.unwrap_or(&path.name);
        let Some(sig) = self.signature(ty) else {
            return Err(diag(
                span,
                format!(
                    "`{}` is a constructor pattern, but {} has no constructors; match it with literals, `_` or a binder",
                    name.text,
                    self.show(ty)
                ),
            ));
        };
        let not_ctor = || {
            diag(
                span,
                format!("`{}` is not a constructor of {}", name.text, self.show(ty)),
            )
        };
        let def = match ty {
            Ty::Data { def, .. } => Some(*def),
            Ty::Tag(inner) => match inner.as_ref() {
                Ty::Data { def, .. } => Some(*def),
                _ => None,
            },
            _ => None,
        };
        if ctor.is_some() {
            match (self.lookup_type(path), def) {
                (Ok(TypeName::Decl(d)), Some(own)) if d == own => {}
                _ => return Err(not_ctor()),
            }
        }
        let set: CtorSet = match ty {
            Ty::Data { def, .. } => self
                .schema
                .type_sel(*def, &CtorSel::One(name.clone()))
                .map_err(|_| not_ctor())?,
            Ty::Tag(_) => {
                let t = self.schema.ty(def.expect("a tag of a declared sum"));
                vec![t.ctor_index(&name.text).ok_or_else(not_ctor)?]
            }
            Ty::Sum { ctors, .. } => vec![
                ctors
                    .iter()
                    .position(|(c, _)| *c == name.text)
                    .ok_or_else(not_ctor)? as u32,
            ],
            _ => return Err(not_ctor()),
        };
        if let Some(&c) = set.iter().find(|c| !sig.iter().any(|(i, _)| i == *c)) {
            let cname = match ty {
                Ty::Sum { ctors, .. } => ctors[c as usize].0.clone(),
                _ => self.schema.ty(def.expect("declared")).ctors()[c as usize]
                    .name
                    .clone(),
            };
            return Err(diag(
                span,
                format!(
                    "`{cname}` is not among the constructors of {}",
                    self.show(ty)
                ),
            ));
        }
        Ok(set)
    }

    /// Refuse `_` or a binder at a sum position where another arm names a constructor.
    fn wild_rule(&self, rows: Vec<Vec<Pat>>, tys: Vec<Ty>) -> R<()> {
        let mut stack = vec![(rows, tys)];
        while let Some((rows, tys)) = stack.pop() {
            let Some((ty, rest_tys)) = tys.split_first() else {
                continue;
            };
            if rows.is_empty() {
                continue;
            }
            let heads: Vec<&Pat> = rows.iter().flat_map(|r| r[0].alts()).collect();
            limit::charge(Pass::Check, heads.len()).map_err(|s| s.at(heads[0].span()))?;
            let sig = self.signature(ty);
            let names = heads.iter().any(|p| matches!(p, Pat::Ctor { .. }));
            match sig {
                Some(sig) if names => {
                    if let Some(w) = heads.iter().find(|p| matches!(p, Pat::Wild { .. })) {
                        return Err(diag(
                            w.span(),
                            format!(
                                "`_` and a binder do not stand for constructors of {}; another arm names a constructor here, so every arm does",
                                self.show(ty)
                            ),
                        ));
                    }
                    for (c, _) in sig.into_iter().rev() {
                        let cols = self.ctor_cols(ty, c);
                        let spec = self.specialize(&rows, &Head::Ctor(c), &cols);
                        let mut tys: Vec<Ty> = cols.into_iter().map(|(_, t)| t).collect();
                        tys.extend(rest_tys.iter().cloned());
                        stack.push((spec, tys));
                    }
                }
                _ => {
                    let next: Vec<Vec<Pat>> = rows.iter().map(|r| r[1..].to_vec()).collect();
                    stack.push((next, rest_tys.to_vec()));
                }
            }
        }
        Ok(())
    }

    /// Rows of `rows` whose head matches `head`, the head replaced by its fields.
    fn specialize(&self, rows: &[Vec<Pat>], head: &Head, cols: &[(String, Ty)]) -> Vec<Vec<Pat>> {
        let mut out = Vec::new();
        for row in rows {
            for p in row[0].alts() {
                let fields: Option<Vec<Pat>> = match (p, head) {
                    (Pat::Wild { span, .. }, _) => {
                        Some(cols.iter().map(|_| Pat::wild(*span)).collect())
                    }
                    (
                        Pat::Ctor {
                            set, fields, span, ..
                        },
                        Head::Ctor(c),
                    ) if set.contains(c) => Some(
                        cols.iter()
                            .map(|(n, _)| {
                                fields
                                    .iter()
                                    .find(|(f, _)| f == n)
                                    .map(|(_, p)| p.clone())
                                    .unwrap_or(Pat::wild(*span))
                            })
                            .collect(),
                    ),
                    (Pat::Lit { tm, .. }, Head::Lit(t)) if self.lit_eq(*tm, *t) => Some(Vec::new()),
                    _ => None,
                };
                if let Some(mut fs) = fields {
                    fs.extend(row[1..].iter().cloned());
                    out.push(fs);
                }
            }
        }
        out
    }

    /// Returns a value `q` matches that no row of `rows` matches, if one exists.
    fn useful(
        &self,
        rows: &[Vec<Pat>],
        q: &[Pat],
        tys: &[Ty],
    ) -> Result<Option<Vec<Witness>>, limit::Spent> {
        let mut trail: Vec<(Step, Option<usize>)> = Vec::new();
        let mut stack = vec![Task {
            rows: Cow::Borrowed(rows),
            q: q.iter().rev().cloned().collect(),
            tys: tys.iter().rev().cloned().collect(),
            at: None,
        }];
        while let Some(task) = stack.pop() {
            limit::charge(Pass::Check, task.rows.len() + 1)?;
            if task.q.is_empty() {
                if task.rows.is_empty() {
                    return Ok(Some(witness(&trail, task.at)));
                }
                continue;
            }
            let children = self.useful_children(task, &mut trail);
            stack.extend(children.into_iter().rev());
        }
        Ok(None)
    }

    /// Returns the subproblems `task` is useful exactly when one of them is, in the order they are
    /// tried, recording in `trail` how each one's witness becomes the task's.
    fn useful_children<'r>(
        &self,
        task: Task<'r>,
        trail: &mut Vec<(Step, Option<usize>)>,
    ) -> Vec<Task<'r>> {
        let Task {
            rows,
            mut q,
            mut tys,
            at,
        } = task;
        let head = q.pop().expect("a task with a column");
        let head_ty = tys.pop().expect("a type per column");
        let ty = &head_ty;
        let mut step = |s: Step| {
            trail.push((s, at));
            Some(trail.len() - 1)
        };
        let ctor = |c: u32, cols: &[(String, Ty)]| Step::Ctor {
            name: self
                .signature(ty)
                .and_then(|s| s.into_iter().find(|(i, _)| *i == c))
                .map(|(_, n)| n)
                .unwrap_or_default(),
            cols: cols.iter().map(|(n, _)| n.clone()).collect(),
        };
        let open = |c: u32, cols: &[(String, Ty)], fields: Vec<Pat>, at: Option<usize>| {
            let mut q = q.clone();
            q.extend(fields.into_iter().rev());
            Task {
                rows: Cow::Owned(self.specialize(&rows, &Head::Ctor(c), cols)),
                q,
                tys: tys
                    .iter()
                    .cloned()
                    .chain(cols.iter().rev().map(|(_, t)| t.clone()))
                    .collect(),
                at,
            }
        };
        match &head {
            Pat::Or(alts) => alts
                .iter()
                .map(|a| {
                    let mut q = q.clone();
                    q.push(a.clone());
                    let mut tys = tys.clone();
                    tys.push(ty.clone());
                    Task {
                        rows: rows.clone(),
                        q,
                        tys,
                        at,
                    }
                })
                .collect(),
            Pat::Ctor {
                set, fields, span, ..
            } => set
                .iter()
                .map(|&c| {
                    let cols = self.ctor_cols(ty, c);
                    let q2 = cols
                        .iter()
                        .map(|(n, _)| {
                            fields
                                .iter()
                                .find(|(f, _)| f == n)
                                .map(|(_, p)| p.clone())
                                .unwrap_or(Pat::wild(*span))
                        })
                        .collect();
                    let at = step(ctor(c, &cols));
                    open(c, &cols, q2, at)
                })
                .collect(),
            Pat::Lit { tm, .. } => {
                let spec = self.specialize(&rows, &Head::Lit(*tm), &[]);
                let at = step(Step::Front(Witness::Any));
                vec![Task {
                    rows: Cow::Owned(spec),
                    q,
                    tys,
                    at,
                }]
            }
            Pat::Wild { span, .. } => {
                let mut named: Vec<u32> = Vec::new();
                for r in rows.iter() {
                    for p in r[0].alts() {
                        if let Pat::Ctor { set, .. } = p {
                            named.extend(set.iter().copied());
                        }
                    }
                }
                match self.signature(ty) {
                    Some(sig) if !sig.is_empty() && sig.iter().all(|(c, _)| named.contains(c)) => {
                        sig.iter()
                            .map(|&(c, _)| {
                                let cols = self.ctor_cols(ty, c);
                                let q2 = cols.iter().map(|_| Pat::wild(*span)).collect();
                                let at = step(ctor(c, &cols));
                                open(c, &cols, q2, at)
                            })
                            .collect()
                    }
                    sig => {
                        let default: Vec<Vec<Pat>> = rows
                            .iter()
                            .flat_map(|r| {
                                r[0].alts()
                                    .into_iter()
                                    .filter(|p| matches!(p, Pat::Wild { .. }))
                                    .map(|_| r[1..].to_vec())
                                    .collect::<Vec<_>>()
                            })
                            .collect();
                        let missing = match sig {
                            Some(sig) if !named.is_empty() => sig
                                .iter()
                                .find(|(c, _)| !named.contains(c))
                                .map(|&(c, ref name)| {
                                    let fields = self
                                        .ctor_cols(ty, c)
                                        .into_iter()
                                        .map(|(n, _)| (n, Witness::Any))
                                        .collect();
                                    Witness::Ctor {
                                        name: name.clone(),
                                        fields,
                                    }
                                }),
                            _ => None,
                        };
                        let at = step(Step::Front(missing.unwrap_or(Witness::Any)));
                        vec![Task {
                            rows: Cow::Owned(default),
                            q,
                            tys,
                            at,
                        }]
                    }
                }
            }
        }
    }

    /// Returns whether an arm with no expected type takes its type from the other arms: a numeric literal, a set literal, a lambda, or a constructor whose fields do not fix its type arguments.
    pub(super) fn deferred(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Set(_) | ExprKind::Lambda(..) => true,
            ExprKind::Binary(ast::BinOp::Union, _, _) => expr::empty_union(e),
            ExprKind::Ctor { .. } => !self.ctor_synthesizes(e),
            _ => expr::is_literal(e),
        }
    }

    pub(super) fn ctor_synthesizes(&self, e: &Expr) -> bool {
        let ExprKind::Ctor { record, .. } = &e.kind else {
            return false;
        };
        let Some((def, c)) = self.ctor_named(e) else {
            return true;
        };
        let given: Vec<&str> = match record {
            None => Vec::new(),
            Some(ast::RecordExpr::Fields(fs, _)) => {
                fs.iter().map(|(n, _)| n.text.as_str()).collect()
            }
            Some(_) => return true,
        };
        let n = self.schema.ty(def).params.len() as u32;
        let params: Vec<Ty> = (0..n).map(Ty::Param).collect();
        let fields = ctor_fields(self.schema, def, &params, c);
        (0..n).all(|i| {
            fields.iter().any(
                |CtorField {
                     name: f, ty: fty, ..
                 }| given.contains(&f.as_str()) && call::mentions(fty, i),
            )
        })
    }

    /// Returns the declared type and index of the constructor literal `e` names, where it names
    /// one.
    pub(super) fn ctor_named(&self, e: &Expr) -> Option<(TypeId, u32)> {
        let ExprKind::Ctor { path, ctor, .. } = &e.kind else {
            return None;
        };
        let name = &ctor.as_ref().unwrap_or(&path.name).text;
        let def = if ctor.is_some() {
            match self.lookup_type(path) {
                Ok(TypeName::Decl(d)) => d,
                _ => return None,
            }
        } else {
            match self.ctors_named(name).as_slice() {
                [(d, _)] => *d,
                _ => return None,
            }
        };
        Some((def, self.schema.ty(def).ctor_index(name)?))
    }

    /// Elaborate an arm with no expected type: synthesized, or checked against `joined` when it takes its type from the other arms.
    pub(super) fn arm_against(&mut self, e: &Expr, joined: Option<&Ty>) -> R<Out> {
        match joined {
            Some(t) if self.deferred(e) => match (&e.kind, t) {
                (ExprKind::Ctor { .. }, Ty::Data { def, args, .. }) => {
                    let whole = Ty::Data {
                        def: *def,
                        args: args.clone(),
                        ctors: None,
                    };
                    self.beside(e, &whole)
                }
                _ => self.beside(e, t),
            },
            _ => self.synth(e),
        }
    }

    /// Check each arm's guard and body, against `expected` when given, else at their join. Returns the match's type.
    fn arm_bodies(&mut self, arms: &[Arm], irs: &mut [ArmIr], expected: Option<&Ty>) -> R<Ty> {
        let mut joined: Option<Ty> = expected.cloned();
        let first_pass: Vec<bool> = arms
            .iter()
            .map(|a| expected.is_some() || !self.deferred(&a.body))
            .collect();
        for pass in [true, false] {
            for (i, arm) in arms.iter().enumerate() {
                if first_pass[i] != pass {
                    continue;
                }
                let guard = self.arm_guard(&irs[i], arm.guard.as_ref(), |c, g| {
                    let bt = c.bool_ty();
                    Ok(c.check(g, &bt)?.tm)
                })?;
                self.scope.push();
                for (name, local) in &irs[i].locals {
                    self.scope.bind(name, local.clone());
                }
                let body = match &joined {
                    Some(t) if expected.is_some() => {
                        let t = t.clone();
                        self.check(&arm.body, &t)
                    }
                    j => {
                        let j = j.clone();
                        self.arm_against(&arm.body, j.as_ref())
                    }
                };
                self.scope.pop();
                let body = body?;
                if expected.is_none() {
                    joined = Some(match &joined {
                        None => body.ty.clone(),
                        Some(j) => {
                            let j = j.clone();
                            self.join(&j, &body.ty, arm.body.span)?
                                .ok_or_else(|| self.no_join(&j, &body.ty, arm.body.span))?
                        }
                    });
                }
                irs[i].guard = guard;
                irs[i].body = Some(body);
            }
        }
        Ok(joined.expect("a match has an arm"))
    }

    /// Check guard `g` with `check` under the arm's guard binders.
    pub(super) fn arm_guard(
        &mut self,
        ir: &ArmIr,
        g: Option<&Expr>,
        check: impl FnOnce(&mut Self, &Expr) -> R<Tm>,
    ) -> R<Option<Tm>> {
        let Some(g) = g else { return Ok(None) };
        self.scope.push();
        for (name, local) in &ir.guard_locals {
            self.scope.bind(name, local.clone());
        }
        let r = check(self, g);
        self.scope.pop();
        r.map(Some)
    }

    /// The error for arms of types `a` and `b` that have no join, naming the fields missing from either.
    fn no_join(&self, a: &Ty, b: &Ty, span: Span) -> Diag {
        if let (Ty::Record(x), Ty::Record(y)) = (a, b) {
            let missing: Vec<String> = x
                .iter()
                .filter(|(n, _)| !y.iter().any(|(m, _)| m == n))
                .chain(y.iter().filter(|(n, _)| !x.iter().any(|(m, _)| m == n)))
                .map(|(n, _)| format!("field {n} missing"))
                .collect();
            if !missing.is_empty() {
                return diag(
                    span,
                    format!("the arms have no common type: {}", missing.join(", ")),
                );
            }
        }
        diag(
            span,
            format!(
                "the arms have no common type: {} and {}",
                self.show(a),
                self.show(b)
            ),
        )
    }

    /// Compile the arms that can match constructor `c` of the scrutinee, every arm when `c` is `None`, to tests tried in order and ending in `Unreachable`.
    /// Each arm is `If(test, body, rest)`: `test` holds its pattern's tests and then its guard, and `body` matches the pattern again to bind its names.
    /// An arm with a `selected` entry takes its guard and body from it and binds nothing in `test`.
    fn chain(
        &mut self,
        c: Option<u32>,
        y: Scrutinee<'_>,
        arms: &[ArmIr],
        selected: &[Option<Selected>],
        res: &Ty,
    ) -> Tm {
        let unreachable = self.b().unreachable(res.clone());
        let yes = self.bool_tm(true);
        let no = self.bool_tm(false);
        let bt = self.bool_ty();
        let mut f = unreachable;
        for (arm, selected) in arms.iter().zip(selected).rev() {
            let alts: Vec<&Pat> = arm
                .pat
                .alts()
                .into_iter()
                .filter(|p| match (p, c) {
                    (Pat::Ctor { set, .. }, Some(c)) => set.contains(&c),
                    _ => true,
                })
                .collect();
            if alts.is_empty() {
                continue;
            }
            let (test, body) = match selected {
                Some(sel) => {
                    let tests = Cx {
                        binds: Binding::None,
                        res: &bt,
                    };
                    let k = sel.guard.unwrap_or(yes);
                    let test = self.alts(c, y, &alts, &tests, Cont { k, f: no });
                    (test, sel.body)
                }
                None => {
                    let tests = Cx {
                        binds: match arm.guard {
                            Some(_) => Binding::Lets(&arm.guard_binds),
                            None => Binding::None,
                        },
                        res: &bt,
                    };
                    let k = arm.guard.unwrap_or(yes);
                    let test = self.alts(c, y, &alts, &tests, Cont { k, f: no });
                    let binds = Cx {
                        binds: Binding::Lets(&arm.binds),
                        res,
                    };
                    let k = arm.body.as_ref().expect("checked").tm;
                    let body = self.alts(c, y, &alts, &binds, Cont { k, f: unreachable });
                    (test, body)
                }
            };
            // Coverage proves an unguarded arm before `Unreachable` matches.
            let total = test == yes || (f == unreachable && arm.guard.is_none());
            f = if total {
                body
            } else {
                self.b().if_(test, body, f, res.clone())
            };
        }
        f
    }

    /// Match `y` against the alternatives `alts` in order, continuing with `cont.k` under the binders of the first that matches.
    fn alts(&mut self, c: Option<u32>, y: Scrutinee<'_>, alts: &[&Pat], cx: &Cx, cont: Cont) -> Tm {
        let mut f = cont.f;
        for p in alts.iter().rev() {
            let cont = Cont { k: cont.k, f };
            f = match (p, c) {
                (Pat::Ctor { .. }, Some(c)) => self.compile_fields(y, c, p, cx, cont),
                _ => self.compile(y, p, cx, cont),
            };
        }
        f
    }

    /// Returns the guard and body of `arm` under its binders, each bound once from the scrutinee
    /// `s`, when matching the pattern along each of its paths would bind a name more
    /// than once.
    fn selected(&mut self, s: Scrutinee<'_>, arm: &ArmIr, res: &Ty) -> Option<Selected> {
        if arm.binds.is_empty() || !self.forks(s.ty, &arm.pat) {
            return None;
        }
        let bt = self.bool_ty();
        let guard = arm
            .guard
            .map(|g| self.select_binds(s, &arm.pat, &arm.guard_binds, g, &bt));
        let body = arm.body.as_ref().expect("checked").tm;
        let body = self.select_binds(s, &arm.pat, &arm.binds, body, res);
        Some(Selected { guard, body })
    }

    /// Returns whether a pattern on a value of `sty` has more than one path that binds its names.
    fn forks(&self, sty: &Ty, p: &Pat) -> bool {
        let alts = p.alts();
        if alts.len() > 1 {
            return true;
        }
        let top = match (self.signature(sty), alts[0]) {
            (Some(sig), Pat::Ctor { set, .. }) => {
                sig.iter().filter(|(c, _)| set.contains(c)).count()
            }
            (Some(sig), _) => sig.len(),
            (None, _) => 1,
        };
        top > 1 || nested_fork(alts[0])
    }

    /// Wrap `k` in a `Let` for each of `binds` whose value is selected from `s` by the alternatives of `p`.
    fn select_binds(
        &mut self,
        s: Scrutinee<'_>,
        p: &Pat,
        binds: &BTreeMap<String, Var>,
        k: Tm,
        res: &Ty,
    ) -> Tm {
        let alts = p.alts();
        let mut out = k;
        for (name, v) in binds.iter().rev() {
            let vty = self.terms.var_info(*v).ty.clone();
            let sel = self.selector(s, &alts, name, &vty);
            out = self.b().let_(*v, sel, out, res.clone());
        }
        out
    }

    /// Returns the value `name` takes in the first of `alts` that matches `s`: a `Case` on `s`
    /// for a sum, `Unreachable` where no alternative matches.
    fn selector(&mut self, s: Scrutinee<'_>, alts: &[&Pat], name: &str, ty: &Ty) -> Tm {
        let Some(sig) = self.signature(s.ty) else {
            return self.select_chain(None, s, alts, name, ty);
        };
        let mut arms = Vec::new();
        for (c, _) in sig {
            let row = restrict(self.schema, s.ty, vec![c]);
            let x = self.fresh(row.clone());
            let tm = self.var_tm(x);
            let here: Vec<&Pat> = alts
                .iter()
                .copied()
                .filter(|p| match p {
                    Pat::Ctor { set, .. } => set.contains(&c),
                    _ => true,
                })
                .collect();
            let y = Scrutinee { tm, ty: &row, ..s };
            let body = self.select_chain(Some(c), y, &here, name, ty);
            arms.push(CaseArm {
                ctor: c,
                var: x,
                body,
            });
        }
        self.b().case(s.tm, arms, ty.clone())
    }

    /// Returns the value `name` takes in the first of `alts` that matches `y`, binding no variable;
    /// the last is taken untested, and an alternative that selects the same value as those after
    /// it is not tested.
    fn select_chain(
        &mut self,
        c: Option<u32>,
        y: Scrutinee<'_>,
        alts: &[&Pat],
        name: &str,
        ty: &Ty,
    ) -> Tm {
        let unreachable = self.b().unreachable(ty.clone());
        let yes = self.bool_tm(true);
        let no = self.bool_tm(false);
        let bt = self.bool_ty();
        let mut out = unreachable;
        let cx = Cx {
            binds: Binding::Value(name),
            res: ty,
        };
        let settled = Cont {
            k: unreachable,
            f: unreachable,
        };
        for p in alts.iter().rev() {
            let bound = self.alts(c, y, &[*p], &cx, settled);
            if out == unreachable {
                out = bound;
                continue;
            }
            if crate::kernel::alpha_equal(&self.terms, bound, &self.terms, out) {
                continue;
            }
            let tests = Cx {
                binds: Binding::None,
                res: &bt,
            };
            let test = self.alts(c, y, &[*p], &tests, Cont { k: yes, f: no });
            out = if test == yes {
                bound
            } else {
                self.b().if_(test, bound, out, ty.clone())
            };
        }
        out
    }

    fn is_bool(&self, t: Tm, value: bool) -> bool {
        self.terms.kind(t).as_ctor() == Some((ctor::bool(value), &[]))
            && self.terms.ty(t) == &self.bool_ty()
    }

    /// Bind `n` to `y` around `k` when `cx` binds `n`, or return `y` when `cx` selects `n`.
    fn let_binder(&mut self, cx: &Cx, n: &str, y: Tm, k: Tm) -> Tm {
        match cx.binds {
            Binding::Lets(binds) => match binds.get(n) {
                Some(v) => self.b().let_(*v, y, k, cx.res.clone()),
                None => k,
            },
            Binding::Value(s) if s == n => y,
            Binding::Value(_) | Binding::None => k,
        }
    }

    /// Match `y` against `p`, continuing with `k`, under the binders of `p`, on a match and with `f` otherwise.
    fn compile(&mut self, s: Scrutinee<'_>, p: &Pat, cx: &Cx, cont: Cont) -> Tm {
        let Scrutinee {
            tm: y, ty: y_ty, ..
        } = s;
        let Cont { k, f } = cont;
        let settled = self.terms.kind(f).is_unreachable();
        match p {
            Pat::Wild { binder: None, .. } => k,
            Pat::Wild {
                binder: Some(n), ..
            } => self.let_binder(cx, n, y, k),
            Pat::Lit { .. } if settled || k == f => k,
            Pat::Lit { tm, .. } => {
                let test = self.b().prim_typed(Prim::Eq, vec![y, *tm], None);
                if self.is_bool(k, true) && self.is_bool(f, false) {
                    return test;
                }
                self.b().if_(test, k, f, cx.res.clone())
            }
            Pat::Or(alts) => {
                let mut out = f;
                for a in alts.iter().rev() {
                    out = self.compile(s, a, cx, Cont { k, f: out });
                }
                out
            }
            Pat::Ctor { set, .. } => {
                let sig = self
                    .signature(y_ty)
                    .expect("a constructor pattern is on a sum");
                let mut arms = Vec::new();
                for (d, _) in sig {
                    let row = restrict(self.schema, y_ty, vec![d]);
                    let x = self.fresh(row.clone());
                    let body = if set.contains(&d) {
                        let tm = self.var_tm(x);
                        let x = Scrutinee { tm, ty: &row, ..s };
                        self.compile_fields(x, d, p, cx, cont)
                    } else {
                        f
                    };
                    arms.push(CaseArm {
                        ctor: d,
                        var: x,
                        body,
                    });
                }
                // A settled pattern of every constructor of a field keeps its case.
                let covers_field =
                    self.terms.kind(y).as_field().is_some() && arms.iter().all(|a| a.body == k);
                if settled && !covers_field && arms.iter().all(|a| a.body == k || a.body == f) {
                    return k;
                }
                self.b().case(y, arms, cx.res.clone())
            }
        }
    }

    /// Match the binder and field patterns of `p` against `y`, a value known to have constructor `c`.
    fn compile_fields(&mut self, s: Scrutinee<'_>, c: u32, p: &Pat, cx: &Cx, cont: Cont) -> Tm {
        let Scrutinee {
            tm: y, ty: y_ty, ..
        } = s;
        let Pat::Ctor { binder, fields, .. } = p else {
            unreachable!("compile_fields takes a constructor pattern")
        };
        let cols = self.ctor_cols(y_ty, c);
        let selects = matches!((cx.binds, binder), (Binding::Value(s), Some(n)) if s == n);
        let mut out = if selects { y } else { cont.k };
        for (name, sub) in fields.iter().rev() {
            let fty = cols
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, t)| t.clone())
                .expect("a field of the constructor");
            let fy = Scrutinee {
                tm: self.field_term(y, name, &fty, s.provenance),
                ty: &fty,
                ..s
            };
            out = self.compile(fy, sub, cx, Cont { k: out, f: cont.f });
        }
        match binder {
            Some(n) if !selects => self.let_binder(cx, n, y, out),
            _ => out,
        }
    }
}

/// Returns whether a constructor pattern of several constructors under `p` binds a name.
fn nested_fork(p: &Pat) -> bool {
    let Pat::Ctor { fields, .. } = p else {
        return false;
    };
    fields.iter().any(|(_, f)| match f {
        Pat::Ctor { set, .. } if set.len() > 1 && binds_any(f) => true,
        f => nested_fork(f),
    })
}

/// Returns whether `p` binds a name.
fn binds_any(p: &Pat) -> bool {
    match p {
        Pat::Wild { binder, .. } => binder.is_some(),
        Pat::Lit { .. } => false,
        Pat::Ctor { binder, fields, .. } => {
            binder.is_some() || fields.iter().any(|(_, f)| binds_any(f))
        }
        Pat::Or(alts) => alts.iter().any(binds_any),
    }
}

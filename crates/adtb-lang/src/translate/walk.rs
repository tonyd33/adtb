use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::ids::CatRelId;
use std::sync::Arc;

use crate::kernel::{
    Agg, Apart, Build, CaseArm, Conflict, Frees, Kind, Prim, StatedVersion, Terms, Tm, Var, Write,
};
use crate::schema::{Committed, CtorRef, Schema, Stage, fits, key_field_ty, restrict};
use crate::types::*;

use super::map::Loss;
use super::{Fresh, Given, Map, Pinned, Projected, ProjectedField, R, forms, refused};
use crate::evolve::{Does, Reached};
use crate::ids::Space;
use crate::permission::ReadNeeds;

#[path = "walk_fill.rs"]
mod fill;
use fill::Fields;
#[path = "walk_keys.rs"]
mod keys;
#[path = "walk_known.rs"]
mod known;

/// Where a term is the value a write stores: the relation written, at the later version, and
/// the row it replaces, when it replaces one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Site {
    rel: RelId,
    old: Option<Var>,
    /// The innermost selection of the pin the stored value is under, whose constructors are the
    /// only ones stored.
    only: Option<Tm>,
}

/// A child of a term whose values the term compares, by their order when `ordered`.
pub(super) struct Compared {
    t: Tm,
    ordered: bool,
}

/// A field a write's value lacks: field `name` of type `ty` of constructor `k` of `def`, at the
/// later version.
pub(super) struct Lacked<'s> {
    def: TypeId,
    k: u32,
    name: &'s str,
    ty: &'s Ty,
}

/// One pass over an arena of terms at one version, building terms at the later version.
pub(super) struct Walk<'p, 'a> {
    p: &'p Pinned<'a>,
    map: &'p Map<'a>,
    src: &'p Arc<Terms>,
    vars: HashMap<Var, Var>,
    memo: HashMap<(Tm, Option<Site>), Tm>,
    /// The terms walked that bind a variable.
    binding: HashSet<Tm>,
    /// The free variables of the terms built.
    frees: Frees,
    /// The rows a fill reads, each a constructor value under construction.
    rows: HashMap<Var, Rc<Given>>,
    /// The `let`- or `fix`-bound variables an insert stores as a row, with the relation of the
    /// insert their value is built for.
    stored: HashMap<Var, RelId>,
    /// Whether a write of the arena deletes rows, so that a row an insert is of may replace one.
    deletes: bool,
    /// The variables bound to a row a conflict probe returned, whose constructor is any the probe
    /// can reach, and what those rows bind.
    probed: HashSet<Var>,
    /// The reads of the rows the inserts translated replace.
    held: Vec<Tm>,
    /// What the defaults and fills the translation splices read.
    spliced: ReadNeeds,
    fresh: Fresh,
    projected: Projected,
    /// Whether the value [`Walk::known`] gives is one the term walked orders by.
    ordering: bool,
    /// Whether the term compares, counts or unites values that may be one at the pin alone.
    merging: bool,
    /// Why a value an insert stores as read may be one with another at the pin alone.
    copied: Option<Loss>,
    /// The schema the walked terms are typed at, for the reads of the past whose bodies are kept.
    typed: Option<&'p Arc<Committed>>,
}

/// What the defaults and fills a walk splices reach.
pub(super) struct Spliced {
    /// What they read.
    pub(super) needs: ReadNeeds,
    /// The new constructors reached.
    pub(super) fresh: Fresh,
    /// The header fields projected of rows that may hold a new constructor.
    pub(super) projected: Projected,
}

impl<'p, 'a> Walk<'p, 'a> {
    /// Refuse a walk that inserts a value as read and compares, counts or unites such values: it
    /// may write one value of the pin twice.
    pub(super) fn written_once(&self) -> R<()> {
        match &self.copied {
            Some(l) if self.merging => Err(self.p.lost(l, "inserts and compares")),
            _ => Ok(()),
        }
    }

    /// Returns what the defaults and fills spliced reach.
    pub(super) fn spliced(self) -> Spliced {
        Spliced {
            needs: self.spliced,
            fresh: self.fresh,
            projected: self.projected,
        }
    }

    /// Returns a pass over `src`, keeping each read of the past's body typed at `typed`; with no
    /// `typed`, translating it as any other term.
    pub(super) fn new(
        p: &'p Pinned<'a>,
        src: &'p Arc<Terms>,
        typed: Option<&'p Arc<Committed>>,
    ) -> Self {
        Walk {
            p,
            map: p.map(),
            src,
            vars: HashMap::new(),
            memo: HashMap::new(),
            binding: HashSet::new(),
            frees: Frees::default(),
            rows: HashMap::new(),
            stored: HashMap::new(),
            deletes: false,
            probed: HashSet::new(),
            held: Vec::new(),
            spliced: ReadNeeds::none(),
            fresh: Fresh::new(),
            projected: Projected::new(),
            ordering: false,
            merging: false,
            copied: None,
            typed,
        }
    }

    /// Returns relation variable `rel` in the version translated to, and the rows `rows` written to
    /// it there.
    fn rows_into(&mut self, out: &mut Terms, rel: RelId, rows: Tm) -> R<(RelId, Tm)> {
        self.written(rel, self.src.ty(rows), None)?;
        let to = self.relation(rel)?;
        let site = Site {
            rel: to,
            old: None,
            only: None,
        };
        let rows = self.tm(out, rows, Some(site))?;
        self.stores(out, site, rows, false)?;
        Ok((to, rows))
    }

    /// Refuse a write at `site` of `row`, a row or a set of rows of the later version, that can
    /// store below the row a value of a constructor not enabled there. Let one not enabled at the
    /// pin either pass, the write failing there too, and refuse only such a one where `row` is
    /// `spliced`, the value of a field the pin lacks.
    pub(super) fn stores(&self, out: &Terms, site: Site, row: Tm, spliced: bool) -> R<()> {
        let (from, to) = (self.map.from, self.map.to);
        if to.all_enabled() {
            return Ok(());
        }
        let own = to.relation(site.rel).elem_def;
        let stage = |s: &Schema, c: CtorRef| s.value_stage(c.def(), c.index());
        let shut = |c: CtorRef, built| {
            let was = (to.ids().ctor_id(c)).and_then(|id| from.ids().ctor_of(id));
            let open = was.map_or(built, |c| stage(from, c) == Stage::Enabled);
            let now = stage(to, c);
            // No row holds a value of a constructor that is declared.
            let held = built || open || now == Stage::Deprecated;
            held && open != spliced && now != Stage::Enabled && c.def() != own
        };
        let x = site.old.filter(|_| !spliced);
        let old = |t| self.held.contains(&t) || out.kind(t).as_var().is_some_and(|v| Some(v) == x);
        out.stores(to, row, &old, &shut).map_or(Ok(()), |c| {
            Err(self.p.stopped(to, c.def(), c.index(), stage(to, c)))
        })
    }

    /// Note each `let`- or `fix`-bound variable whose value an insert or upsert of the arena
    /// stores as a row, and whether a write of it deletes rows.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub(super) fn mark(&mut self) -> R<()> {
        self.deletes =
            (self.src.iter()).any(|n| matches!(n.kind.write(), Some(Write::Delete { .. })));
        let bound: HashSet<Var> = self
            .src
            .iter()
            .flat_map(|n| match &n.kind {
                Kind::Let(v, ..) => vec![*v],
                Kind::Fix(binds, _) => binds.iter().map(|&(v, _)| v).collect(),
                Kind::Var(..)
                | Kind::Const(..)
                | Kind::Prim(..)
                | Kind::Record(..)
                | Kind::Field(..)
                | Kind::Ctor { .. }
                | Kind::Case { .. }
                | Kind::If(..)
                | Kind::Lam(..)
                | Kind::App(..)
                | Kind::Call { .. }
                | Kind::Caller
                | Kind::Key(..)
                | Kind::KeyOf(..)
                | Kind::Deref { .. }
                | Kind::Tag(..)
                | Kind::Try(..)
                | Kind::Rel(..)
                | Kind::Transition(..)
                | Kind::Restrict(..)
                | Kind::EmptySet
                | Kind::Singleton(..)
                | Kind::Union(..)
                | Kind::For(..)
                | Kind::IsEmpty(..)
                | Kind::Exists(..)
                | Kind::Agg { .. }
                | Kind::Group { .. }
                | Kind::Top { .. }
                | Kind::Fresh(..)
                | Kind::Placeholder { .. }
                | Kind::Only(..)
                | Kind::At { .. }
                | Kind::AtApart { .. }
                | Kind::Present { .. }
                | Kind::Reject(..)
                | Kind::Unreachable
                | Kind::Skip
                | Kind::Insert(..)
                | Kind::Delete(..)
                | Kind::Replace(..)
                | Kind::Upsert { .. }
                | Kind::Rejects { .. }
                | Kind::Par(..)
                | Kind::Fail(..)
                | Kind::LetBang(..)
                | Kind::Block(..)
                | Kind::Transact(..) => Vec::new(),
            })
            .collect();
        for n in self.src.iter() {
            let (rel, rows) = match &n.kind {
                Kind::Insert(rel, rows) | Kind::Upsert { rel, rows, .. } => (*rel, *rows),
                Kind::Var(..)
                | Kind::Const(..)
                | Kind::Prim(..)
                | Kind::Record(..)
                | Kind::Field(..)
                | Kind::Ctor { .. }
                | Kind::Case { .. }
                | Kind::If(..)
                | Kind::Let(..)
                | Kind::Lam(..)
                | Kind::App(..)
                | Kind::Call { .. }
                | Kind::Caller
                | Kind::Key(..)
                | Kind::KeyOf(..)
                | Kind::Deref { .. }
                | Kind::Tag(..)
                | Kind::Try(..)
                | Kind::Rel(..)
                | Kind::Transition(..)
                | Kind::Restrict(..)
                | Kind::EmptySet
                | Kind::Singleton(..)
                | Kind::Union(..)
                | Kind::For(..)
                | Kind::IsEmpty(..)
                | Kind::Exists(..)
                | Kind::Agg { .. }
                | Kind::Group { .. }
                | Kind::Top { .. }
                | Kind::Fix(..)
                | Kind::Fresh(..)
                | Kind::Placeholder { .. }
                | Kind::Only(..)
                | Kind::At { .. }
                | Kind::AtApart { .. }
                | Kind::Present { .. }
                | Kind::Reject(..)
                | Kind::Unreachable
                | Kind::Skip
                | Kind::Delete(..)
                | Kind::Replace(..)
                | Kind::Rejects { .. }
                | Kind::Par(..)
                | Kind::Fail(..)
                | Kind::LetBang(..)
                | Kind::Block(..)
                | Kind::Transact(..) => continue,
            };
            let to = self.relation(rel)?;
            let mut todo = vec![rows];
            while let Some(t) = todo.pop() {
                let kind = self.src.kind(t);
                if let Kind::Var(v) = kind
                    && bound.contains(v)
                {
                    self.stored.insert(*v, to);
                }
                for (c, keeps) in kind.children().into_iter().zip(kind.carries()) {
                    if keeps {
                        todo.push(c);
                    }
                }
            }
        }
        Ok(())
    }

    fn b<'o>(&self, out: &'o mut Terms) -> Build<'o>
    where
        'a: 'o,
    {
        Build::new(self.map.to, out)
    }

    /// Returns `ty` at the later version, unnarrowed when `t` reads a row a conflict probe
    /// returned.
    fn ty_of(&self, t: Tm, ty: &Ty) -> R<Ty> {
        if forms::reads_probed(self.src, &self.probed, t) {
            self.ty_probed(ty)
        } else {
            self.ty(ty)
        }
    }

    fn ty(&self, ty: &Ty) -> R<Ty> {
        self.map
            .ty(ty)
            .map_err(|l| self.p.lost(&l, "reaches a value of"))
    }

    /// Returns the variable `v` is at the later version.
    pub(super) fn var(&mut self, out: &mut Terms, v: Var) -> R<Var> {
        if let Some(&x) = self.vars.get(&v) {
            return Ok(x);
        }
        let info = self.src.var_info(v);
        let ty = if self.probed.contains(&v) {
            self.ty_probed(&info.ty)?
        } else {
            self.ty(&info.ty)?
        };
        let x = out.var(&info.name.clone(), ty);
        self.vars.insert(v, x);
        Ok(x)
    }

    /// Bind variable `v`, before its body is walked, at a type that holds `ty`, that of the
    /// translated value or element it names: the row a key names may be of a constructor the pin
    /// lacks, and a key of one the set of its type gained.
    fn bind_at(&mut self, out: &mut Terms, v: Var, ty: Ty) -> R<()> {
        let x = self.var(out, v)?;
        if !fits(self.map.to, &ty, &out.var_info(x).ty) {
            let name = out.var_info(x).name.clone();
            let x = out.var(&name, ty);
            self.vars.insert(v, x);
        }
        Ok(())
    }

    /// Bind the variable `kind` ranges with over a source at the type of the source's elements.
    fn bind_elements(&mut self, out: &mut Terms, kind: &Kind) -> R<()> {
        if let Kind::For(v, source, _)
        | Kind::Agg { var: v, source, .. }
        | Kind::Top { var: v, source, .. }
        | Kind::Present { var: v, source, .. }
        | Kind::Group { var: v, source, .. } = kind
        {
            let source = self.tm(out, *source, None)?;
            self.bind_at(out, *v, elem(out.ty(source)).clone())?;
        }
        if let Kind::Fix(binds, _) = kind {
            for (v, _) in binds {
                let grown = self.map.ty_grown(&self.src.var_info(*v).ty);
                let grown = grown.map_err(|l| self.p.lost(&l, "reaches a value of"))?;
                self.bind_at(out, *v, grown)?;
            }
        }
        Ok(())
    }

    fn ty_probed(&self, ty: &Ty) -> R<Ty> {
        self.map
            .ty_unnarrowed(ty)
            .map_err(|l| self.p.lost(&l, "reaches a value of"))
    }

    /// Bind `old` of an upsert into `to` to the constructors its conflict branch may receive.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn bind_probed(&mut self, out: &mut Terms, old: Var, to: RelId, on: &Conflict) -> R<Var> {
        self.probed.insert(old);
        let info = self.src.var_info(old);
        let visible = match &info.ty {
            Ty::Data { def, ctors, .. } if self.p.hide_new => self.map.set(*def, ctors, true),
            Ty::Data { .. }
            | Ty::Base(_)
            | Ty::Param(_)
            | Ty::Unit
            | Ty::Change
            | Ty::Key { .. }
            | Ty::Set(_)
            | Ty::NonEmpty(_)
            | Ty::Group(..)
            | Ty::Tag(_)
            | Ty::Record(_)
            | Ty::Sum { .. }
            | Ty::Fn(..) => None,
            Ty::Open(_) => {
                return Err(self.p.lost(&Loss::Inferred, "reaches a value of"));
            }
        };
        let ty = match self.ty_probed(&info.ty)? {
            Ty::Data { def, args, .. } => Ty::Data {
                def,
                args,
                ctors: {
                    let scope = match on {
                        Conflict::Key => None,
                        Conflict::Unique(i) => {
                            self.map.to.relation(to).indexes[*i as usize].scope.clone()
                        }
                    };
                    match (scope, visible) {
                        (Some(mut scope), Some(visible)) => {
                            scope.retain(|c| visible.contains(c));
                            Some(scope)
                        }
                        (scope, None) => scope,
                        (None, visible) => visible,
                    }
                },
            },
            t @ (Ty::Base(_)
            | Ty::Param(_)
            | Ty::Unit
            | Ty::Change
            | Ty::Key { .. }
            | Ty::Set(_)
            | Ty::NonEmpty(_)
            | Ty::Group(..)
            | Ty::Tag(_)
            | Ty::Record(_)
            | Ty::Sum { .. }
            | Ty::Fn(..)) => t,
            Ty::Open(open) => open.escaped(),
        };
        let x = out.var(&info.name.clone(), ty);
        self.vars.insert(old, x);
        Ok(x)
    }

    /// Returns `t` at the later version, `site` the write it is the stored value of.
    pub(super) fn tm(&mut self, out: &mut Terms, t: Tm, site: Option<Site>) -> R<Tm> {
        if let Some(&x) = self.memo.get(&(t, site)) {
            return Ok(x);
        }
        let x = match site {
            Some(s) if self.stored_whole(t, s) => {
                let x = self.tm(out, t, None)?;
                self.rebuilt(out, t, x, s)?
            }
            _ => {
                let x = self.kind(out, t, site)?;
                self.own_binders(out, t, x)
            }
        };
        self.memo.insert((t, site), x);
        Ok(x)
    }

    /// Returns `x`, just built for `t`, when it is the first term built for `t`, and else a copy
    /// of it that binds variables of its own: `t` stands at more than one site, and no two terms
    /// bind one variable.
    fn own_binders(&mut self, out: &mut Terms, t: Tm, x: Tm) -> Tm {
        let binders = self.src.binders(t);
        if binders.is_empty() || self.binding.insert(t) {
            return x;
        }
        let own = (binders.iter().filter_map(|v| self.vars.get(v)))
            .map(|&v| (v, out.var_like(v)))
            .collect();
        out.renamed(x, &own, &mut self.frees)
    }

    /// Returns whether `t`, at write site `site`, stores a value it does not build: no
    /// constructor, no branch carrying the site on, no `let`- or `fix`-bound variable whose value
    /// is built for `site`, and no selection of one of these.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn stored_whole(&self, t: Tm, site: Site) -> bool {
        let kind = self.src.kind(t);
        match kind {
            Kind::Ctor { .. } | Kind::Case { .. } | Kind::Unreachable | Kind::EmptySet => false,
            Kind::Var(v) => {
                !self.rows.contains_key(v)
                    && self
                        .stored
                        .get(v)
                        .is_none_or(|&rel| (rel, None) != (site.rel, site.old))
            }
            Kind::Restrict(x, _) => self.stored_whole(*x, site),
            Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => !kind.carries().contains(&true),
        }
    }

    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn kind(&mut self, out: &mut Terms, t: Tm, site: Option<Site>) -> R<Tm> {
        let kind = self.src.kind(t).clone();
        let src_ty = self.src.ty(t).clone();
        let known = self.compared(&kind, &src_ty)?;
        let kind = match kind {
            Kind::Var(v) if self.rows.contains_key(&v) => {
                return Err(refused(
                    None,
                    "the fill of a field it writes uses the whole row",
                ));
            }
            Kind::Field(x, name) => return self.field(out, &src_ty, x, &name),
            Kind::KeyOf(rel, x) => return self.key_of(out, rel, x),
            Kind::Prim(Prim::KeyValue, xs) => return self.key_value(out, &src_ty, xs[0]),
            Kind::Ctor { ctor, fields } => {
                return self.ctor(out, &src_ty, ctor, &fields, site);
            }
            Kind::Case { scrutinee, arms } => {
                return self.case(out, t, scrutinee, &arms, site);
            }
            Kind::At {
                instant,
                point,
                pins,
                body,
            } if let Some(typed) = self.typed => {
                return self.apart(out, t, instant, point, pins, typed, body);
            }
            Kind::Prim(Prim::ReadFile { .. }, _) => {
                self.map
                    .shown(elem(&src_ty))
                    .map_err(|l| self.p.lost(&l, "reads a file of"))?;
                self.generic(out, &kind, site, &known)?
            }
            Kind::Insert(rel, rows) => {
                let (to, rows) = self.rows_into(out, rel, rows)?;
                Kind::Insert(to, rows)
            }
            Kind::Replace(rel, rows, f) => return self.replace(out, rel, rows, f),
            Kind::Restrict(..) => {
                let only = site.map(|s| Site { only: Some(t), ..s });
                self.generic(out, &kind, only, &known)?
            }
            Kind::Upsert {
                rel,
                rows,
                on,
                old,
                new,
                otherwise,
                single,
            } => {
                let (to, rows) = self.rows_into(out, rel, rows)?;
                let on = match on {
                    Conflict::Key => {
                        self.same_key(rel)?;
                        Conflict::Key
                    }
                    Conflict::Unique(i) => Conflict::Unique(self.unique(rel, i)?),
                };
                Kind::Upsert {
                    rel: to,
                    rows,
                    on,
                    old: self.bind_probed(out, old, to, &on)?,
                    new: self.var(out, new)?,
                    otherwise: self.tm(out, otherwise, None)?,
                    single,
                }
            }
            Kind::Var(v) if self.probed.contains(&v) => {
                let x = self.var(out, v)?;
                return Ok(self.b(out).var(x));
            }
            other @ (Kind::Var(..)
            | Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Delete(..)
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..)) => {
                if let Kind::Let(v, value, _) = &other
                    && forms::reads_probed(self.src, &self.probed, *value)
                {
                    self.probed.insert(*v);
                }
                self.generic(out, &other, site, &known)?
            }
        };
        if let Kind::Deref { key, reference, .. } = kind {
            let admits = self.admits(t)?;
            return Ok(self.b(out).deref_within(key, reference, admits));
        }
        let ty = self.built_ty(out, t, &kind, &src_ty)?;
        Ok(self.b(out).retyped(kind, &ty))
    }

    /// Returns the read of the past `t` with its body kept at the pin, typed at the version of the
    /// terms walked: its point at the later version, and each variable free in its body passed as
    /// an arg.
    ///
    /// Fail when its result or a variable free in its body is of a type whose values do not carry
    /// whole and alike to the later version.
    fn apart(
        &mut self,
        out: &mut Terms,
        t: Tm,
        instant: bool,
        point: Tm,
        pins: Option<StatedVersion>,
        typed: &Arc<Committed>,
        body: Tm,
    ) -> R<Tm> {
        let src_ty = self.src.ty(t);
        (self.map.whole(src_ty, true, true)).map_err(|l| self.p.lost(&l, "reads the past as"))?;
        let ty = self.ty(src_ty)?;
        let point = self.tm(out, point, None)?;
        let version = self.p.from_source.version();
        let body = Apart::of(version, Arc::clone(typed), Arc::clone(self.src), body);
        let mut args = Vec::with_capacity(body.frees().len());
        for &v in body.frees() {
            let free = &self.src.var_info(v).ty;
            (self.map.whole(free, true, true))
                .map_err(|l| self.p.lost(&l, "passes into a read of the past"))?;
            let x = self.var(out, v)?;
            args.push(self.b(out).var(x));
        }
        let kind = Kind::AtApart {
            instant,
            point,
            pins,
            body,
            args,
        };
        Ok(self.b(out).rebuilt(kind, &ty))
    }

    /// Returns the type at the later version of `kind`, built for `t` of type `src_ty` at the pin:
    /// a parse's at the constructors of the pin, the type its children give for a kind whose value
    /// is one of its children's or a set of one, else `src_ty` mapped.
    fn built_ty(&self, out: &Terms, t: Tm, kind: &Kind, src_ty: &Ty) -> R<Ty> {
        if let Kind::Prim(Prim::Parse, _) = kind {
            return self
                .map
                .ty_parsed(src_ty)
                .map_err(|l| self.p.lost(&l, "parses"));
        }
        let mapped = self.ty_of(t, src_ty)?;
        Ok(Build::flowing(self.map.to, out, kind, &mapped))
    }

    /// Returns the constructors at the later version that dereference `t` of the pin admits, those
    /// the pin knows when the bundle hides new constructors.
    fn admits(&mut self, t: Tm) -> R<Option<CtorSet>> {
        let Kind::Deref { key, admits, .. } = self.src.kind(t) else {
            unreachable!("`admits` reads a dereference");
        };
        let Ty::Key { rel, .. } = self.src.ty(*key) else {
            return Ok(admits.clone());
        };
        let rel = self.map.read_through(*rel);
        let (_, set) = self
            .p
            .image(rel, admits, self.p.hide_new, &mut self.fresh)?;
        Ok(set)
    }

    /// Returns `kind` with its children, variables and named objects at the later version, each
    /// child of `known` as the pin knows its value.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn generic(
        &mut self,
        out: &mut Terms,
        kind: &Kind,
        site: Option<Site>,
        known: &[Compared],
    ) -> R<Kind> {
        let carried = kind.carries();
        let bound = if let Kind::Let(v, ..) = kind {
            self.stored.get(v).map(|&rel| Site {
                rel,
                old: None,
                only: None,
            })
        } else {
            None
        };
        self.bind_elements(out, kind)?;
        let mut children = Vec::new();
        for (i, (c, keeps)) in kind.children().into_iter().zip(carried).enumerate() {
            let at = (bound.filter(|_| i == 0)).or_else(|| site.filter(|_| keeps));
            let x = self.tm(out, c, at)?;
            children.push(match known.iter().find(|k| k.t == c) {
                Some(compared) => self.compared_as(out, compared, x)?,
                None => x,
            });
            if let (Kind::Let(v, ..), [value]) = (kind, &children[..]) {
                self.bind_at(out, *v, out.ty(*value).clone())?;
            }
        }
        let mut bound = Vec::new();
        kind.with_vars(&mut |v| {
            bound.push(v);
            v
        });
        for v in bound {
            self.var(out, v)?;
        }
        let kind = kind
            .with_children(&children)
            .with_vars(&mut |v| self.vars[&v]);
        Ok(match kind {
            Kind::Rel(r, set) => {
                let def = self.map.from.relation(r).elem_def;
                Kind::Rel(self.relation(r)?, self.map.set(def, &set, true))
            }
            Kind::Transition(tr, r, set) => {
                let (at, set) = self.p.image(r, &set, false, &mut self.fresh)?;
                Kind::Transition(tr, at, set)
            }
            Kind::Restrict(x, set) => {
                let Ty::Data { def, .. } = elem(out.ty(x)).clone() else {
                    return Ok(Kind::Restrict(x, set));
                };
                let from = self.earlier_def(def);
                let set = self
                    .map
                    .set(from, &Some(set), false)
                    .unwrap_or_else(|| (0..self.map.to.ty(def).ctors().len() as u32).collect());
                Kind::Restrict(x, set)
            }
            Kind::KeyOf(r, x) => Kind::KeyOf(self.relation(r)?, x),
            Kind::Fresh(g, r) => Kind::Fresh(g, self.relation(r)?),
            mut p @ Kind::Placeholder { .. } => {
                if let Kind::Placeholder { rel, .. } = &mut p {
                    *rel = self.relation(*rel)?;
                }
                p
            }
            Kind::Delete(r, x) => Kind::Delete(self.relation(r)?, x),
            Kind::Rejects { into, insert } => Kind::Rejects {
                into: self.relation(into)?,
                insert,
            },
            Kind::Call {
                func,
                type_args,
                args,
                site,
            } => Kind::Call {
                func: self.p.function(func).ok_or_else(|| {
                    refused(
                        self.p.blame_code(self.map.from.ids().function_id(func)),
                        format!(
                            "it calls `{}`, whose code changed since the pin",
                            self.map.from.function(func).name
                        ),
                    )
                })?,
                type_args: type_args
                    .iter()
                    .map(|t| self.ty(t))
                    .collect::<R<Vec<_>>>()?,
                args,
                site,
            },
            Kind::Agg {
                op: Agg::User(a),
                nonempty,
                var,
                source,
                body,
            } => Kind::Agg {
                op: Agg::User(self.p.aggregate(a).ok_or_else(|| {
                    refused(
                        self.p
                            .blame_code(self.map.from.ids().aggregate_id(a as usize)),
                        "it folds by an aggregate whose code changed since the pin",
                    )
                })?),
                nonempty,
                var,
                source,
                body,
            },
            same @ (Kind::Var(..)
            | Kind::Const(..)
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..)) => same,
        })
    }

    /// Returns the type of the pin that `def`, a type of the later version, is.
    fn earlier_def(&self, def: TypeId) -> TypeId {
        (0..self.map.from.types.len() as u32)
            .map(TypeId)
            .find(|&d| self.map.def(d) == Some(def))
            .unwrap_or(def)
    }

    fn relation(&self, r: RelId) -> R<RelId> {
        self.map.relation(r).ok_or_else(|| self.p.gone_relation(r))
    }

    /// Refuse a write that relies on the key of `rel` when the later version keys its image by
    /// other fields, by their catalog ids, or by a field that has none.
    fn same_key(&self, rel: RelId) -> R<()> {
        let to = self.relation(rel)?;
        let fields = |schema: &Schema, r: RelId| {
            let r = schema.relation(r);
            r.key
                .iter()
                .map(|f| super::map::field_id(schema, r.elem_def, 0, f))
                .collect::<Option<BTreeSet<_>>>()
        };
        if let (Some(a), Some(b)) = (fields(self.map.from, rel), fields(self.map.to, to))
            && a == b
        {
            return Ok(());
        }
        let id = self.map.from.ids().relation_id(rel).map(CatRelId::raw);
        Err(refused(
            self.p.blame(id.map(|id| super::shared(Does::Rekeys, id))),
            format!(
                "it writes by the key of `{}`, which the current version replaces",
                self.map.from.relation(rel).name
            ),
        ))
    }

    /// Returns the position at the later version of the unique at position `i` of `rel`.
    fn unique(&self, rel: RelId, i: u32) -> R<u32> {
        let to = self.relation(rel)?;
        let from = self.map.from.ids().index_id(rel, i as usize);
        from.and_then(|id| self.map.to.ids().index_of(id).filter(|&(r, _)| r == to))
            .map(|(_, j)| j as u32)
            .ok_or_else(|| {
                refused(
                    self.p.blame(
                        from.map(|id| (Does::Drops, Reached::Object(Space::Index, id.raw()))),
                    ),
                    "its conflict target is dropped",
                )
            })
    }

    /// Returns the children of `kind` that it compares, groups, orders, counts or folds and whose
    /// values the later version may tell apart where the pin does not.
    ///
    /// Fail when the later version lacks a field of one of these, when an argument of a call does
    /// not carry whole and exactly, and when `kind` prints, or parses as `ty`, values whose text
    /// differs at the later version.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn compared(&mut self, kind: &Kind, ty: &Ty) -> R<Vec<Compared>> {
        let mut known = Vec::new();
        let mut unites = false;
        let mut check = |t: Tm, ordered: bool| {
            if self.merges(self.src.ty(t), ordered, "compares")? {
                known.push(Compared { t, ordered });
            }
            Ok(())
        };
        let shown = |ty: &Ty, what| self.map.shown(ty).map_err(|l| self.p.lost(&l, what));
        match kind {
            Kind::Prim(Prim::Eq | Prim::Ne, xs) => xs.iter().try_for_each(|&x| check(x, false)),
            Kind::Prim(Prim::Lt | Prim::Le | Prim::Gt | Prim::Ge, xs) => {
                xs.iter().try_for_each(|&x| check(x, true))
            }
            Kind::Prim(Prim::Print, xs) => shown(self.src.ty(xs[0]), "prints"),
            Kind::Prim(Prim::Parse, _) => shown(ty, "parses"),
            Kind::Union(..) => {
                unites = self.map.whole(ty, true, false).is_err();
                Ok(())
            }
            Kind::Group { by, .. } => check(*by, false),
            Kind::Top { keys, source, .. } => {
                keys.iter().try_for_each(|&(k, _)| check(k, true))?;
                self.distinct(*source, &mut known)
            }
            Kind::Present {
                keys, source, take, ..
            } => {
                keys.iter().try_for_each(|&(k, _)| check(k, true))?;
                if take.is_some() {
                    self.distinct(*source, &mut known)?;
                }
                Ok(())
            }
            Kind::Agg {
                op, body, source, ..
            } => {
                match op {
                    Agg::Min | Agg::Max => check(*body, true)?,
                    Agg::Count | Agg::Sum | Agg::Avg | Agg::User(_) => {}
                }
                self.distinct(*source, &mut known)
            }
            Kind::Only(x) => self.distinct(*x, &mut known),
            Kind::Call { args, .. } => args.iter().try_for_each(|&x| {
                (self.map.whole(self.src.ty(x), true, false)).map_err(|l| self.p.lost(&l, "passes"))
            }),
            Kind::Prim(
                Prim::Add
                | Prim::Sub
                | Prim::Mul
                | Prim::Div
                | Prim::Rem
                | Prim::Neg
                | Prim::Concat
                | Prim::CheckedAdd
                | Prim::CheckedSub
                | Prim::CheckedMul
                | Prim::CheckedDiv
                | Prim::CheckedRem
                | Prim::CheckedNeg
                | Prim::DecimalDiv
                | Prim::Round
                | Prim::Rescale
                | Prim::Abs
                | Prim::Convert { .. }
                | Prim::Wrap
                | Prim::Unwrap
                | Prim::KeyValue
                | Prim::ParseUuid
                | Prim::ToText
                | Prim::BytesLen
                | Prim::ScalarLen
                | Prim::GraphemeLen
                | Prim::StartsWith
                | Prim::EndsWith
                | Prim::Contains
                | Prim::Matches
                | Prim::Lower
                | Prim::Upper
                | Prim::Fold
                | Prim::Collate
                | Prim::Utf8
                | Prim::Bytes
                | Prim::Micros
                | Prim::Millis
                | Prim::Seconds
                | Prim::Minutes
                | Prim::Hours
                | Prim::Days
                | Prim::Weeks
                | Prim::Months
                | Prim::Years
                | Prim::AddPeriod
                | Prim::Zoned
                | Prim::InZone
                | Prim::ToInstant
                | Prim::Span
                | Prim::Start
                | Prim::End
                | Prim::Overlaps
                | Prim::Covers
                | Prim::ReadFile { .. },
                _,
            )
            | Kind::Var(..)
            | Kind::Const(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => Ok(()),
        }?;
        self.merging |= unites || !known.is_empty();
        Ok(known)
    }

    /// Returns whether two values of `ty` the later version tells apart may be one at the pin.
    ///
    /// Fail, saying that it `what` them, when the later version lacks a field of one or, when
    /// `ordered`, orders them otherwise.
    fn merges(&self, ty: &Ty, ordered: bool, what: &str) -> R<bool> {
        (self.map.whole(ty, false, ordered)).map_err(|l| self.p.lost(&l, what))?;
        Ok(self.map.whole(ty, true, false).is_err())
    }

    /// Add `set` to `known` when two of its elements may be one value at the pin: its elements
    /// may and, for rows read from one relation, their keys may.
    fn distinct(&self, set: Tm, known: &mut Vec<Compared>) -> R<()> {
        if let Some(rel) = forms::rows_of(self.src, set)
            && (self.map.from.relation(rel).key.iter()).all(|f| {
                let ty = key_field_ty(self.map.from, rel, f);
                self.map.whole(&ty, true, false).is_ok()
            })
        {
            return Ok(());
        }
        if self.merges(elem(self.src.ty(set)), false, "counts the values of")? {
            known.push(Compared {
                t: set,
                ordered: false,
            });
        }
        Ok(())
    }

    /// Refuse a write into `rel` of a constructor of `rows`, a set of rows, that is enabled at
    /// the pin and not later; `kept`, the constructors of the rows a replace replaces, are not
    /// written into.
    fn written(&self, rel: RelId, rows: &Ty, kept: Option<&[u32]>) -> R<()> {
        let elem = match rows {
            Ty::Set(t) | Ty::NonEmpty(t) => t.as_ref(),
            t => t,
        };
        let Some(set) = Map::ctor_set(self.map.from, elem) else {
            return Ok(());
        };
        for c in set {
            if kept.is_some_and(|k| k.contains(&c)) {
                continue;
            }
            self.p.writable(rel, c)?;
        }
        Ok(())
    }

    /// Note header field `name` read of each constructor of `held`, those a row of `xt` at the
    /// later version may hold, that `def` lacked at the pin.
    fn project_new(&mut self, xt: &Ty, def: TypeId, held: &[u32], name: &str) {
        let Ty::Data { def: to, .. } = xt else {
            return;
        };
        let Some(f) = self.map.to.ty(*to).field(None, name) else {
            return;
        };
        for &k in held {
            if self.map.ctor_back(def, k).is_none() {
                self.projected.insert(ProjectedField {
                    def: *to,
                    ctor: k,
                    field: f,
                });
            }
        }
    }

    fn field(&mut self, out: &mut Terms, src_ty: &Ty, x: Tm, name: &str) -> R<Tm> {
        let xt = self.src.ty(x).clone();
        let Ty::Data { def, .. } = &xt else {
            let x2 = self.tm(out, x, None)?;
            return Ok(self.b(out).field(x2, name));
        };
        let set = Map::ctor_set(self.map.from, &xt).unwrap_or_default();
        let kept = |&c: &u32| self.map.ctor(*def, c).is_some();
        if !set.iter().any(kept) {
            let x2 = self.tm(out, x, None)?;
            let fty = self.ty(src_ty)?;
            return Ok(self.b(out).case(x2, Vec::new(), fty));
        }
        let given = (self.src.kind(x).as_var()).and_then(|v| self.rows.get(&v).cloned());
        let mut images = BTreeMap::new();
        for c in set {
            let Some(k) = self.map.ctor(*def, c) else {
                continue;
            };
            if given.as_ref().is_some_and(|g| g.ctor != k) {
                continue;
            }
            let Some(image) = self.map.field(*def, Some(c), name) else {
                let id = super::map::field_id(self.map.from, *def, c, name);
                return Err(refused(
                    self.p.blame_field(id, false),
                    format!(
                        "it reads field `{name}` of `{}`, which the current version lacks",
                        self.map.from.ty(*def).name
                    ),
                ));
            };
            images.insert(k, image);
        }
        let image = images
            .values()
            .next()
            .expect("a field has a surviving owner");
        if let Some(g) = given {
            return g.fields.get(image).copied().ok_or_else(|| {
                refused(
                    None,
                    format!(
                        "the fill of a field it writes reads `{image}`, which it does not give"
                    ),
                )
            });
        }
        let x2 = self.tm(out, x, None)?;
        let xt = out.ty(x2).clone();
        let held = Map::ctor_set(self.map.to, &xt).unwrap_or_default();
        self.project_new(&xt, *def, &held, image);
        if images.values().all(|n| n == image) && held.iter().all(|k| images.contains_key(k)) {
            if let Ty::Key { rel, .. } = src_ty
                && let RelRef::Declared(r) = *rel
                && self.map.from.relation(r).elem_def == *def
                && self.map.from.self_key(r, name)
            {
                let fty = self.ty_of(x, src_ty)?;
                return Ok(self.b(out).kept(Kind::Field(x2, image.clone()), &fty));
            }
            return Ok(self.b(out).field(x2, image.clone()));
        }
        let fty = self.ty_of(x, src_ty)?;
        let mut arms = Vec::new();
        for k in held {
            let y = out.var("field", restricted(self.map.to, &xt, k));
            let mut b = self.b(out);
            let body = match images.get(&k) {
                Some(image) => {
                    let row = b.var(y);
                    b.field(row, image.clone())
                }
                None => b.unreachable(fty.clone()),
            };
            arms.push(CaseArm {
                ctor: k,
                var: y,
                body,
            });
        }
        Ok(self.b(out).case(x2, arms, fty))
    }

    /// Returns `x`, the value at the later version of `t`, a value or set of values of `ty`
    /// stored whole at `site`, rebuilt field by field so that a field its constructor gained
    /// since the pin takes its value as a field the write lacks.
    fn rebuilt(&mut self, out: &mut Terms, t: Tm, x: Tm, site: Site) -> R<Tm> {
        let ty = self.src.ty(t).clone();
        if let Ty::Set(e) | Ty::NonEmpty(e) = &ty {
            if !self.gains(e, site) {
                self.copies(&ty, site);
                return Ok(x);
            }
            return self.each(out, x, |w, out, row| w.whole_row(out, e, row, Some(site)));
        }
        if !self.gains(&ty, site) {
            self.copies(&ty, site);
            return Ok(x);
        }
        self.whole_row(out, &ty, x, Some(site))
    }

    /// Note a value of `ty` at the pin that an insert at `site` stores as read, when the later
    /// version may tell it apart from one that is the same at the pin.
    fn copies(&mut self, ty: &Ty, site: Site) {
        if site.old.is_none() {
            self.copied = (self.copied.take()).or(self.map.whole(ty, true, false).err());
        }
    }

    /// Returns whether `ty` is the element type of the relation `site` writes and its values hold
    /// other fields or constructors at the later version.
    fn gains(&self, ty: &Ty, site: Site) -> bool {
        let to = self.map.to.relation(site.rel).elem_def;
        matches!(ty, Ty::Data { def, .. } if self.map.def(*def) == Some(to))
            && self.map.whole(ty, true, false).is_err()
    }

    /// Returns `x`, a value of `ty` at the later version, as a match on its constructor whose
    /// every arm rebuilds the value from its fields of the pin, each as the pin knows it when `x`
    /// is stored at no `site`, and the fields it lacks.
    fn whole_row(&mut self, out: &mut Terms, ty: &Ty, x: Tm, site: Option<Site>) -> R<Tm> {
        let Ty::Data { def, args, .. } = ty else {
            unreachable!("a stored row is of a declared type");
        };
        let to_ty = out.ty(x).clone();
        let mut arms = Vec::new();
        for k in Map::ctor_set(self.map.to, &to_ty).unwrap_or_default() {
            let arm_ty = restricted(self.map.to, &to_ty, k);
            let y = out.var("stored", arm_ty.clone());
            let Some(c) = self.map.ctor_back(*def, k) else {
                arms.push(CaseArm {
                    ctor: k,
                    var: y,
                    body: self.b(out).var(y),
                });
                continue;
            };
            if let Some(Kind::Restrict(_, kept)) =
                site.and_then(|s| s.only).map(|r| self.src.kind(r))
                && !kept.contains(&c)
            {
                arms.push(CaseArm {
                    ctor: k,
                    var: y,
                    body: x,
                });
                continue;
            }
            let y_tm = self.b(out).var(y);
            let mut given = Fields::default();
            for (f, fty) in Map::fields(self.map.from, *def, args, c) {
                let Some(image) = self.map.field(*def, Some(c), &f) else {
                    continue;
                };
                let mut value = self.b(out).field(y_tm, image.clone());
                match site {
                    Some(site) => self.copies(&fty, site),
                    None => value = self.known(out, &fty, value)?,
                }
                given.give(image, value);
            }
            arms.push(CaseArm {
                ctor: k,
                var: y,
                body: self.value(out, site, given, k, to_ty.clone())?,
            });
        }
        Ok(self.b(out).case(x, arms, to_ty))
    }

    fn case(
        &mut self,
        out: &mut Terms,
        t: Tm,
        scrutinee: Tm,
        arms: &[CaseArm<Tm>],
        site: Option<Site>,
    ) -> R<Tm> {
        let sty = self.src.ty(scrutinee).clone();
        let def = match &sty {
            Ty::Data { def, .. } => Some(*def),
            Ty::Tag(t) => match t.as_ref() {
                Ty::Data { def, .. } => Some(*def),
                _ => None,
            },
            _ => None,
        };
        if let Kind::Var(v) = self.src.kind(scrutinee)
            && let Some(g) = self.rows.get(v).cloned()
            && let Some(def) = def
        {
            let arm = arms
                .iter()
                .find(|a| self.map.ctor(def, a.ctor) == Some(g.ctor));
            let Some(&CaseArm { var: y, body, .. }) = arm else {
                return Err(refused(
                    None,
                    "the fill of a field it writes has no arm for its constructor",
                ));
            };
            self.rows.insert(y, g);
            return self.tm(out, body, site);
        }
        let s = self.tm(out, scrutinee, None)?;
        let src_ty = self.src.ty(t).clone();
        let Some(def) = def else {
            let kind = self.generic(
                out,
                &Kind::Case {
                    scrutinee,
                    arms: arms.to_vec(),
                },
                site,
                &[],
            )?;
            let ty = self.built_ty(out, t, &kind, &src_ty)?;
            return Ok(self.b(out).retyped(kind, &ty));
        };
        let s_ty = out.ty(s).clone();
        let mut by_ctor = BTreeMap::new();
        for &CaseArm {
            ctor: c,
            var: y,
            body,
        } in arms
        {
            let Some(k) = self.map.ctor(def, c) else {
                continue;
            };
            if forms::reads_probed(self.src, &self.probed, scrutinee) {
                self.probed.insert(y);
            }
            let y = self.arm_var(out, y, &s_ty, k);
            by_ctor.insert(k, (y, self.tm(out, body, site)?));
        }
        let ty = self.ty_of(t, &src_ty)?;
        let set = Map::ctor_set(self.map.to, &s_ty).unwrap_or_default();
        let mut arms = Vec::with_capacity(set.len());
        for k in set {
            let (var, body) = match by_ctor.remove(&k) {
                Some(arm) => arm,
                None => {
                    let y = out.var("unreachable", restricted(self.map.to, &s_ty, k));
                    (y, self.b(out).unreachable(ty.clone()))
                }
            };
            arms.push(CaseArm { ctor: k, var, body });
        }
        let kind = Kind::Case { scrutinee: s, arms };
        let ty = Build::flowing(self.map.to, out, &kind, &ty);
        Ok(self.b(out).retyped(kind, &ty))
    }

    /// Returns the variable `y`, bound by the arm of constructor `k` of a match on a value of
    /// `s_ty` at the later version, typed at `s_ty` restricted to `k`.
    fn arm_var(&mut self, out: &mut Terms, y: Var, s_ty: &Ty, k: u32) -> Var {
        if let Some(&x) = self.vars.get(&y) {
            return x;
        }
        let name = self.src.var_info(y).name.clone();
        let x = out.var(&name, restricted(self.map.to, s_ty, k));
        self.vars.insert(y, x);
        x
    }

    fn replace(&mut self, out: &mut Terms, rel: RelId, rows: Tm, f: Tm) -> R<Tm> {
        let kept = Map::ctor_set(self.map.from, elem(self.src.ty(rows)));
        self.same_key(rel)?;
        let to = self.relation(rel)?;
        let rows2 = self.tm(out, rows, None)?;
        let f2 = match self.src.lambda(f) {
            Some((x, body)) => {
                self.written(rel, self.src.ty(body), kept.as_deref())?;
                if let Some(row) = forms::probed_rows(self.src, &self.probed, rows) {
                    let ty = out.var_info(self.vars[&row]).ty.clone();
                    self.probed.insert(x);
                    let x2 = out.var(&self.src.var_info(x).name.clone(), ty);
                    self.vars.insert(x, x2);
                }
                let x2 = self.var(out, x)?;
                let site = Site {
                    rel: to,
                    old: Some(x2),
                    only: None,
                };
                let body2 = self.tm(out, body, Some(site))?;
                self.stores(out, site, body2, false)?;
                let fty = Ty::Fn(
                    Box::new(out.var_info(x2).ty.clone()),
                    Box::new(out.ty(body2).clone()),
                );
                self.b(out).lam(x2, body2, fty)
            }
            None => self.tm(out, f, None)?,
        };
        Ok(self.b(out).replace(to, rows2, f2))
    }
}

fn elem(ty: &Ty) -> &Ty {
    match ty {
        Ty::Set(t) | Ty::NonEmpty(t) => t,
        t => t,
    }
}

/// Returns `ty`, a declared sum or its tags, restricted to constructor `k`.
fn restricted(schema: &Schema, ty: &Ty, k: u32) -> Ty {
    match ty {
        Ty::Data { .. } => restrict(schema, ty, vec![k]),
        Ty::Tag(t) => Ty::Tag(Box::new(restricted(schema, t, k))),
        t => t.clone(),
    }
}

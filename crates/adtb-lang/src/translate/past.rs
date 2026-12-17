//! The body of an `at` block pinned at a version before the one its text is checked at, typed at
//! the version it pins and kept apart in a term of the version checked at.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ast::{self, Import};
use crate::capability::RootKind;
use crate::check::{AsSchema, Compiled, Pasts, check_past_in};
use crate::evolve::Source;
use crate::kernel::{Apart, Kind};
use crate::norm;
use crate::permission::ReadNeeds;
use crate::reads;
use crate::resolve::Visible;
use crate::schema::{Committed, Schema, Scope};
use crate::signature;
use crate::span::Diag;
use crate::types::Ty;

use super::{Map, Pinned, Refused};

/// Why an `at` block pinned at an earlier version keeps no body apart.
#[derive(Debug)]
pub enum Unkept {
    /// The text is refused at the diagnostic's span.
    Refused(Diag),
    /// The normaliser fails on the body.
    NotNormal(norm::Error),
    /// The translation of the body to the version checked at fails.
    Untranslated(Refused),
}

/// A body kept apart, its type at the version checked at, the position among the variables in
/// scope of each it reads, in the order of its args, and what it reads at the version checked
/// at.
pub type Kept = (Apart, Ty, Vec<usize>, ReadNeeds);

/// Returns `body`, the body of `at π pins { body }` in a text of `kind` checked at `now`, typed at
/// `pin`, the version `pins` names of the same log, and kept apart: its names find what `imports`
/// imports, else what `scope`, a scope over `now`, holds at `pin`, else every module; and each
/// variable of `enclosing`, named and typed at `now`.
///
/// Refuse a variable of `enclosing` the body reads whose type does not denote the same type at
/// `pin`, and a body that does not check at `pin` or whose value does not carry whole to `now`.
pub fn kept_apart(
    now: (&Compiled<impl AsSchema>, &Source),
    (pin, pin_source): (&Compiled, &Source),
    (imports, scope, kind): (Option<&[Import]>, Option<&Scope>, RootKind),
    (instant, pins, body, enclosing): (bool, &ast::Version, &ast::Expr, &[(String, Ty)]),
) -> Result<Kept, Unkept> {
    let failed = |why: String| Unkept::Refused(Diag::new(body.span, why));
    let schema: &Arc<Committed> = pin.shared_schema();
    let vis = match imports {
        Some(imports) => signature::visible(schema, imports).map_err(failed)?,
        None => Visible::all(schema).scoped(scope.map(|s| scope_at(s, now.0.schema(), schema))),
    };
    let back = Map::new(now.0.schema(), schema);
    let passed: Vec<(String, Result<Ty, String>)> = (enclosing.iter())
        .map(|(name, ty)| {
            let at = back.whole(ty, true, true).and_then(|()| back.ty(ty));
            let why = || {
                format!(
                    "`{name}` is of type {}, which does not denote the same type at version {}",
                    now.0.schema().show_ty(ty),
                    pins.number
                )
            };
            (name.clone(), at.map_err(|_| why()))
        })
        .collect();
    let q = check_past_in(pin, vis, (instant, pins), body, &passed).map_err(Unkept::Refused)?;
    let (reads, present) = match (reads::of(pin, q.source()), reads::present(pin, q.source())) {
        (Ok(reads), Ok(present)) => (reads, present),
        (Err(s), _) | (_, Err(s)) => return Err(failed(s.to_string())),
    };
    let normal = norm::query_as(pin, &q, kind).map_err(Unkept::NotNormal)?;
    let (q, needs) = Pinned::new(schema, pin_source, now.0, now.1, false)
        .and_then(|p| p.query_split(&normal, (&present, &reads), Some(schema)))
        .map_err(Unkept::Untranslated)?;
    let (apart, ty, args) = (q.terms().iter())
        .find_map(|n| {
            let Kind::AtApart { body, args, .. } = &n.kind else {
                return None;
            };
            Some((body.clone(), n.ty.clone(), args.clone()))
        })
        .expect("a translated read of the past keeps its body apart");
    let params = &q.params()[1..];
    let read = (args.iter())
        .map(|&a| {
            let Kind::Var(v) = q.terms().kind(a) else {
                panic!("an arg of a body kept apart is a variable it is passed");
            };
            (params.iter().position(|p| p == v))
                .expect("an arg of a body kept apart is a variable it is passed")
        })
        .collect();
    Ok((apart, ty, read, needs))
}

/// Returns `scope`, a scope over `now`, as a scope over `pin`, another version of the same log:
/// each declaration of `pin` with the catalog id of one `scope` holds, every user module of `pin`
/// restricted.
fn scope_at(scope: &Scope, now: &Schema, pin: &Schema) -> Scope {
    let (types, relations, functions) = scope.held();
    let (now, at) = (now.ids(), pin.ids());
    Scope::of_user_modules(
        pin,
        (types.iter())
            .filter_map(|&t| at.type_of(now.type_id(t)?))
            .collect(),
        (relations.iter())
            .filter_map(|&r| at.relation_of(now.relation_id(r)?))
            .collect(),
        (functions.iter())
            .filter_map(|&f| at.function_of(now.function_id(f)?))
            .collect(),
    )
}

/// The pasts of a bundle checked over a replayed log, with no database under it: each `at` block
/// pinned before the version checked at is typed at the version it pins.
#[derive(Debug)]
pub struct LogPasts<'a> {
    now: &'a Compiled<Schema>,
    source: &'a Source,
    imports: &'a [Import],
    kind: RootKind,
    pins: RefCell<BTreeMap<u64, Arc<(Source, Compiled)>>>,
}

impl<'a> LogPasts<'a> {
    /// Returns the pasts of a bundle importing `imports` checked at `now`, the schema of `source`,
    /// its callables roots of `kind`.
    pub fn new(
        now: &'a Compiled<Schema>,
        source: &'a Source,
        (imports, kind): (&'a [Import], RootKind),
    ) -> Self {
        LogPasts {
            now,
            source,
            imports,
            kind,
            pins: RefCell::default(),
        }
    }

    /// Returns version `v` of the log, checked once.
    fn pin(&self, v: u64, at: &ast::Expr) -> Result<Arc<(Source, Compiled)>, Diag> {
        if let Some(pin) = self.pins.borrow().get(&v) {
            return Ok(pin.clone());
        }
        let failed = |why: String| Diag::new(at.span, why);
        let source = (self.source.at_version(v))
            .ok_or_else(|| failed(format!("the log holds no version {v}")))?;
        let compiled = source
            .check()
            .map_err(|ds| failed(ds.iter().map(|d| d.diag.message.as_str()).collect()))?
            .commit()
            .ok_or_else(|| failed(format!("version {v} does not settle")))?;
        let pin = Arc::new((source, compiled));
        self.pins.borrow_mut().insert(v, pin.clone());
        Ok(pin)
    }
}

impl Pasts for LogPasts<'_> {
    fn apart(
        &self,
        instant: bool,
        pins: &ast::Version,
        body: &ast::Expr,
        enclosing: &[(String, Ty)],
    ) -> Result<Option<(Apart, Ty, Vec<usize>)>, Diag> {
        if pins.number >= self.source.version() {
            return Ok(None);
        }
        let pin = self.pin(pins.number, body)?;
        let kept = kept_apart(
            (self.now, self.source),
            (&pin.1, &pin.0),
            (Some(self.imports), None, self.kind),
            (instant, pins, body, enclosing),
        );
        let failed = |why: String| Diag::new(body.span, why);
        match kept {
            Ok((apart, ty, read, _)) => Ok(Some((apart, ty, read))),
            Err(Unkept::Refused(d)) => Err(d),
            Err(Unkept::NotNormal(e)) => Err(failed(e.to_string())),
            Err(Unkept::Untranslated(r)) => Err(failed(match r {
                Refused::Untranslatable(u) => format!(
                    "an `at` block pinned at version {} has no type at version {}: {u}",
                    pins.number,
                    self.source.version()
                ),
                Refused::Broken(e) => e.to_string(),
                Refused::Model(m) => m,
                Refused::Spent(s) => s.to_string(),
            })),
        }
    }
}

/// The pasts of the bundles checked over a replayed log.
#[derive(Debug)]
pub struct OfLog<'s>(&'s Source);

impl<'s> OfLog<'s> {
    /// Returns the pasts of the bundles checked over `source`.
    pub fn new(source: &'s Source) -> Self {
        OfLog(source)
    }
}

impl signature::BundlePasts for OfLog<'_> {
    fn of<'c>(
        &'c self,
        now: &'c Compiled<Schema>,
        imports: &'c [Import],
        kind: RootKind,
    ) -> Box<dyn Pasts + 'c> {
        Box::new(LogPasts::new(now, self.0, (imports, kind)))
    }
}

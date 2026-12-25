//! The body of an `at` block pinned at a version before the one its text is checked at, typed at
//! the version it pins and kept apart in a term of the version checked at.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ast::{self, Import};
use crate::capability::RootKind;
use crate::check::{AsSchema, AtBlock, BodyApart, Compiled, Pasts, check_past_in};
use crate::evolve::Source;
use crate::kernel::Kind;
use crate::norm;
use crate::permission::ReadNeeds;
use crate::reads;
use crate::resolve::Visible;
use crate::schema::{Committed, HeldInScope, Schema, Scope};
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

/// A body kept apart, and what it reads at the version checked at.
#[derive(Debug)]
pub struct Kept {
    pub apart: BodyApart,
    pub needs: ReadNeeds,
}

/// A version of a log: its schema with its program, and its source.
#[derive(Debug)]
pub struct LogVersion<'a, S> {
    pub compiled: &'a Compiled<S>,
    pub source: &'a Source,
}

/// Returns the body of `block`, an `at` block of a text of `kind` checked at `now`, typed at
/// `pin`, the version of the same log it pins, and kept apart: its names find what `imports`
/// imports, else what `scope`, a scope over `now`, holds at `pin`, else every module; and each
/// variable enclosing it.
///
/// Refuse an enclosing variable the body reads whose type does not denote the same type at
/// `pin`, and a body that does not check at `pin` or whose value does not carry whole to `now`.
pub fn kept_apart(
    now: &LogVersion<'_, impl AsSchema>,
    pin: &LogVersion<'_, Committed>,
    imports: Option<&[Import]>,
    scope: Option<&Scope>,
    kind: RootKind,
    block: &AtBlock<'_>,
) -> Result<Kept, Unkept> {
    let AtBlock {
        instant,
        pins,
        body,
        enclosing,
    } = *block;
    let failed = |why: String| Unkept::Refused(Diag::new(body.span, why));
    let schema: &Arc<Committed> = pin.compiled.shared_schema();
    let vis = match imports {
        Some(imports) => signature::visible(schema, imports).map_err(failed)?,
        None => {
            Visible::all(schema).scoped(scope.map(|s| scope_at(s, now.compiled.schema(), schema)))
        }
    };
    let back = Map::new(now.compiled.schema(), schema);
    let passed: Vec<(String, Result<Ty, String>)> = (enclosing.iter())
        .map(|(name, ty)| {
            let at = back.whole(ty, true, true).and_then(|()| back.ty(ty));
            let why = || {
                format!(
                    "`{name}` is of type {}, which does not denote the same type at version {}",
                    now.compiled.schema().show_ty(ty),
                    pins.number
                )
            };
            (name.clone(), at.map_err(|_| why()))
        })
        .collect();
    let q =
        check_past_in(pin.compiled, vis, instant, pins, body, &passed).map_err(Unkept::Refused)?;
    let (reads, present) = match (
        reads::of(pin.compiled, q.source()),
        reads::present(pin.compiled, q.source()),
    ) {
        (Ok(reads), Ok(present)) => (reads, present),
        (Err(s), _) | (_, Err(s)) => return Err(failed(s.to_string())),
    };
    let normal = norm::query_as(pin.compiled, &q, kind).map_err(Unkept::NotNormal)?;
    let (q, needs) = Pinned::new(schema, pin.source, now.compiled, now.source, false)
        .and_then(|p| p.query_split(&normal, &present, &reads, Some(schema)))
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
    Ok(Kept {
        apart: BodyApart {
            body: apart,
            ty,
            read,
        },
        needs,
    })
}

/// Returns `scope`, a scope over `now`, as a scope over `pin`, another version of the same log:
/// each declaration of `pin` with the catalog id of one `scope` holds, every user module of `pin`
/// restricted.
fn scope_at(scope: &Scope, now: &Schema, pin: &Schema) -> Scope {
    let HeldInScope {
        types,
        relations,
        functions,
    } = scope.held();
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
        imports: &'a [Import],
        kind: RootKind,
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
    fn apart(&self, block: &AtBlock<'_>) -> Result<Option<BodyApart>, Diag> {
        let AtBlock { pins, body, .. } = *block;
        if pins.number >= self.source.version() {
            return Ok(None);
        }
        let pin = self.pin(pins.number, body)?;
        let kept = kept_apart(
            &LogVersion {
                compiled: self.now,
                source: self.source,
            },
            &LogVersion {
                compiled: &pin.1,
                source: &pin.0,
            },
            Some(self.imports),
            None,
            self.kind,
            block,
        );
        let failed = |why: String| Diag::new(body.span, why);
        match kept {
            Ok(kept) => Ok(Some(kept.apart)),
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
        Box::new(LogPasts::new(now, self.0, imports, kind))
    }
}

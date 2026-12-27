//! The callables of a bundle file with their ordinals and types, over the schema a replayed log
//! builds: what a code generator emits typed calls from.

use crate::ast::{self, BundleItem, FnDecl, Import, Operator, OperatorKind, QName};
use crate::capability::RootKind;
use crate::check::{AsSchema, Compiled, Pasts, Query, Txn, check_query_in, check_txn_in};
use crate::evolve::{Failed, Ids, Source, Uncommitted};
use crate::limit;
use crate::parse::{Options, parse_adhoc, parse_bundle, parse_migration};
use crate::resolve::{Visible, lookup_value};
use crate::schema::{
    Committed, FnTypes, PRELUDE, Schema, TypeMode, TypeScope, ValueDef, resolve_type,
};
use crate::span::{Diag, FileId, Span};
use crate::types::{FnId, Ty};

/// A migration of a log that does not apply, numbered from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayError {
    Refused {
        migration: u64,
        message: String,
    },
    /// The migration model fails on the migration: an internal error.
    Broken {
        migration: u64,
        message: String,
    },
}

/// Returns the source every database that applies `log`, in order, holds.
pub fn replay<'a>(log: impl IntoIterator<Item = &'a str>) -> Result<Source, ReplayError> {
    let mut source = Source::default();
    for (i, text) in log.into_iter().enumerate() {
        source = replay_one(&source, i as u64 + 1, text)?;
    }
    Ok(source)
}

/// Returns `source` after migration `text`, the `migration`th of its log, as [`replay`] applies it.
pub fn replay_one(source: &Source, migration: u64, text: &str) -> Result<Source, ReplayError> {
    let failed = |message: String| ReplayError::Refused { migration, message };
    let file = parse_migration(text, Options::default())
        .ok()
        .map_err(|ds| failed(joined(ds.iter().map(|d| d.message.as_str()))))?;
    source.migrate(&file, text).map_err(|f| match f {
        Failed::Refused(r) => {
            let ops = r.operators.iter().map(|d| d.message.as_str());
            let recheck = r.recheck.iter().map(|d| d.diag.message.as_str());
            failed(joined(ops.chain(recheck)))
        }
        Failed::Broken(d) => ReplayError::Broken {
            migration,
            message: d.message,
        },
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallKind {
    Query,
    Txn,
    /// A schema function the bundle imports.
    Fn,
}

/// One callable of a bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// From 1: each `import fn` in import order, then each query and transaction in item order.
    pub ordinal: u32,
    pub name: String,
    pub kind: CallKind,
    pub params: Vec<(String, Ty)>,
    pub result: Ty,
}

/// Returns the target of a family call grant: `FAMILY::query at at (params) -> result`, with the
/// types of `schema`, the schema of log version `at`, as `module::name`.
pub fn family_target(
    schema: &Schema,
    family: &str,
    query: &str,
    at: u64,
    params: &[(String, Ty)],
    result: &Ty,
) -> String {
    let params: Vec<String> = params
        .iter()
        .map(|(n, t)| format!("{n}: {}", schema.show_ty_qualified(t)))
        .collect();
    format!(
        "{family}::{query} at {at} ({}) -> {}",
        params.join(", "),
        schema.show_ty_qualified(result)
    )
}

/// Returns the signature the family call target `target` writes, `None` for any other text.
pub fn family_signature(target: &str) -> Option<ast::CallSignature> {
    let items = parse_adhoc(&format!("revoke call {target} from r"), Options::default())
        .ok()
        .ok()?;
    let [ast::AdhocItem::Revoke(revoke)] = items.as_slice() else {
        return None;
    };
    match revoke.privileges.as_slice() {
        [ast::Privilege::CallAt(s)] => Some(s.clone()),
        _ => None,
    }
}

/// Returns the identity of `signature` read against `schema`, the schema of its log version.
///
/// Fail when a type does not resolve in `schema`; a schema type is written `module::name`.
pub fn signature_ids(schema: &Committed, signature: &ast::CallSignature) -> Result<Ids, String> {
    let scope = TypeScope::new(PRELUDE, &[], TypeMode::Signature);
    let read = |t: &ast::Type| {
        resolve_type(
            schema,
            &scope,
            t,
            FnTypes::Allowed,
            &mut Vec::new(),
            FileId::FIRST,
        )
        .map_err(|d| d.message)
    };
    let params = signature
        .params
        .iter()
        .map(|p| read(&p.ty))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Ids::of(schema, &params, &read(&signature.result)?))
}

/// What a callable of a bundle calls.
#[derive(Debug)]
pub enum Item<'a> {
    /// A schema function the bundle imports, named as the bundle writes it.
    Fn(&'a QName, FnId),
    Query(&'a ast::QueryDecl, Query),
    Txn(&'a ast::TxnDecl, Txn),
}

/// One callable of a bundle and what it calls.
#[derive(Debug)]
pub struct Call<'a> {
    pub signature: Signature,
    pub item: Item<'a>,
}

/// A bundle file checked over the source of the version it pins.
#[derive(Debug)]
pub struct Bundle {
    pub header: ast::BundleHeader,
    /// The pinned version's schema, with the bundle's functions in its first imported module.
    pub schema: Committed,
    pub calls: Vec<Signature>,
}

/// The pasts each bundle checked over one log types its `at` blocks with.
pub trait BundlePasts {
    /// Returns the pasts of a bundle checked at `now`, importing `imports`, its callables roots
    /// of `kind`.
    fn of<'c>(
        &'c self,
        now: &'c Compiled<Schema>,
        imports: &'c [Import],
        kind: RootKind,
    ) -> Box<dyn Pasts + 'c>;
}

/// Returns the bundle file `text` checked over `source`, which the caller replays to the version
/// the header pins, each `at` block typed by the pasts `pasts` gives.
///
/// Fail with the message of the first error: a file that does not parse, a module import of no
/// user module, a function that does not check, each refusal of [`calls`], and a source a
/// migration is being applied to. Fail with [`Failed::Broken`] when the migration model fails
/// on a function.
pub fn bundle(
    source: &Source,
    text: &str,
    pasts: &dyn BundlePasts,
) -> Result<Bundle, Failed<String>> {
    let file = parse_bundle(text, Options::default())
        .ok()
        .map_err(|ds| joined(ds.iter().map(|d| d.message.as_str())))?;
    let base = source.check().map_err(file_diags)?;
    let vis = visible(base.schema(), &file.imports)?;
    let fns: Vec<&FnDecl> = file
        .items
        .iter()
        .filter_map(|i| match i {
            BundleItem::Fn(f) => Some(f),
            _ => None,
        })
        .collect();
    let compiled = with_functions(source, base.schema(), &vis, &fns, text)?.unwrap_or(base);
    let hides =
        (file.header.clauses.iter()).any(|c| matches!(c, ast::HeaderClause::HideNewConstructors));
    let kind = if hides {
        RootKind::HidingQuery
    } else {
        RootKind::Query
    };
    let pasts = pasts.of(&compiled, &file.imports, kind);
    let calls = calls(&compiled, &vis, &*pasts, &file.imports, &file.items)
        .map_err(|diag| diag.message)?
        .into_iter()
        .map(|c| c.signature)
        .collect();
    Ok(Bundle {
        header: file.header,
        schema: Committed::new(compiled.schema().clone())
            .ok_or_else(|| Uncommitted::Unsettled.to_string())?,
        calls,
    })
}

/// Returns the callables of a bundle of `imports` and `items` checked over `schema` and
/// `program` seeing `vis`, `pasts` typing the `at` blocks it keeps apart: each `import fn` in
/// import order, then each query and transaction in item order, with ordinals from 1.
///
/// Fail with the first diagnostic: a callable that does not check, declares a limit or is
/// declared twice, a generic imported function, and a feed or aggregate.
pub fn calls<'a>(
    c: &Compiled<impl AsSchema>,
    vis: &Visible,
    pasts: &dyn Pasts,
    imports: &'a [Import],
    items: &'a [BundleItem],
) -> Result<Vec<Call<'a>>, Diag> {
    let schema = c.schema();
    let mut calls = Vec::new();
    for i in imports {
        if let Import::Fn(f) = i {
            calls.push(imported(schema, vis, f).map_err(|message| Diag::new(f.span(), message))?);
        }
    }
    let no_limit = "a declared limit does not run in this engine yet";
    for item in items {
        match item {
            BundleItem::Query(q) => {
                let failed = |m: &str| format!("query `{}`: {m}", q.name.text);
                if q.limit.is_some() {
                    return Err(Diag::new(q.span, failed(no_limit)));
                }
                let checked = check_query_in(c, vis.clone(), pasts, q).map_err(|mut diag| {
                    diag.message = failed(&diag.message);
                    diag
                })?;
                let names = q.params.iter().map(|p| p.name.text.clone()).collect();
                let ty = checked.terms().ty(checked.term());
                calls.push(Call {
                    signature: declared(&q.name.text, CallKind::Query, names, ty),
                    item: Item::Query(q, checked),
                });
            }
            BundleItem::Txn(t) => {
                let failed = |m: &str| format!("txn `{}`: {m}", t.name.text);
                if t.limit.is_some() {
                    return Err(Diag::new(t.span, failed(no_limit)));
                }
                let checked = check_txn_in(c, vis.clone(), pasts, t).map_err(|mut diag| {
                    diag.message = failed(&diag.message);
                    diag
                })?;
                let names = t.params.iter().map(|p| p.name.text.clone()).collect();
                let ty = checked.terms().ty(checked.term());
                calls.push(Call {
                    signature: declared(&t.name.text, CallKind::Txn, names, ty),
                    item: Item::Txn(t, checked),
                });
            }
            BundleItem::Fn(_) => {}
            BundleItem::Feed(_) | BundleItem::Aggregate(_) => {
                return Err(Diag::new(
                    Span::default(),
                    "only queries, transactions and functions register in this engine",
                ));
            }
        }
    }
    for (i, c) in calls.iter().enumerate() {
        let name = &c.signature.name;
        if calls[..i].iter().any(|d| d.signature.name == *name) {
            return Err(Diag::new(
                Span::default(),
                format!("`{name}` is declared twice in the bundle"),
            ));
        }
    }
    for (i, c) in calls.iter_mut().enumerate() {
        c.signature.ordinal =
            u32::try_from(i + 1).expect("a bundle holds fewer than 2^32 callables");
    }
    Ok(calls)
}

/// Returns the user modules `imports` names, in import order.
pub fn visible(schema: &Schema, imports: &[Import]) -> Result<Visible, String> {
    let mut vis = Visible::of(Vec::new());
    for i in imports {
        if let Import::Module(m) = i {
            let id = schema
                .module_named(&m.text)
                .filter(|&id| !schema.module(id).engine)
                .ok_or_else(|| format!("no module `{}` to import", m.text))?;
            vis.modules.push(id);
        }
    }
    Ok(vis)
}

/// Returns the schema and program of `source`, whose schema is `schema`, with the bundle
/// functions `fns` of `text` added to the first module of `vis`; `None` when there are none.
///
/// Refuse a function whose name is that of a schema function `vis` sees, and one that fails to
/// check. Fail with [`Failed::Broken`] when the migration model fails on a function.
pub fn with_functions(
    source: &Source,
    schema: &Schema,
    vis: &Visible,
    fns: &[&FnDecl],
    text: &str,
) -> Result<Option<Compiled<Schema>>, Failed<String>> {
    if fns.is_empty() {
        return Ok(None);
    }
    let Some(&home) = vis.modules.first() else {
        return Err(Failed::Refused(
            "a registration with functions imports a module".into(),
        ));
    };
    let module = &schema.module(home).name;
    let held = source;
    let mut source = source.clone();
    for f in fns {
        let failed = |m: String| format!("fn `{}`: {m}", f.name.text);
        let name = QName {
            module: None,
            name: f.name.clone(),
        };
        if let Ok(ValueDef::Function(_)) = lookup_value(schema, vis, &name) {
            return Err(Failed::Refused(failed(
                "a bundle function has the name of a schema function".into(),
            )));
        }
        let op = Operator {
            kind: OperatorKind::DefineFn((*f).clone()),
            span: f.span,
        };
        source = source
            .declaring(module, std::slice::from_ref(&op), text)
            .map_err(|f| {
                f.map_refused(|ds| failed(joined(ds.iter().map(|d| d.message.as_str()))))
            })?;
    }
    if limit::charging() {
        limit::credit(limit::charged_by(|| drop(held.check_new())));
    }
    source
        .check_new()
        .map(Some)
        .map_err(|ds| Failed::Refused(file_diags(ds)))
}

/// Returns the call of the schema function `f` a bundle seeing `vis` imports.
fn imported<'a>(schema: &Schema, vis: &Visible, f: &'a QName) -> Result<Call<'a>, String> {
    let failed = |m: &str| format!("fn `{}`: {m}", f.name.text);
    let Ok(ValueDef::Function(id)) = lookup_value(schema, vis, f) else {
        return Err(failed("no schema function of this name to import"));
    };
    let def = schema.function(id);
    if !def.type_params.is_empty() {
        return Err(failed("a generic function is not called by ordinal"));
    }
    let signature = Signature {
        ordinal: 0,
        name: f.name.text.clone(),
        kind: CallKind::Fn,
        params: def.params.clone(),
        result: def.result.clone(),
    };
    Ok(Call {
        signature,
        item: Item::Fn(f, id),
    })
}

/// Returns the signature of a declared query or transaction of type `ty`, a function of its
/// parameters `names`, or of unit when it has none.
fn declared(name: &str, kind: CallKind, names: Vec<String>, ty: &Ty) -> Signature {
    let mut params = Vec::new();
    let mut ty = ty;
    for n in names {
        let Ty::Fn(p, r) = ty else {
            panic!("a checked callable is a function of each of its parameters")
        };
        params.push((n, (**p).clone()));
        ty = r;
    }
    if params.is_empty()
        && let Ty::Fn(_, r) = ty
    {
        ty = r;
    }
    Signature {
        ordinal: 0,
        name: name.to_owned(),
        kind,
        params,
        result: ty.clone(),
    }
}

fn file_diags(ds: Vec<crate::span::FileDiag>) -> String {
    joined(ds.iter().map(|d| d.diag.message.as_str()))
}

fn joined<'a>(ms: impl Iterator<Item = &'a str>) -> String {
    ms.collect::<Vec<_>>().join("\n")
}

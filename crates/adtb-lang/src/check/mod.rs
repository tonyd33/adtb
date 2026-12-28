//! Type check programs, ad hoc commands and transactions, then admit them and give their normal forms.

use std::collections::BTreeMap;

use crate::ast;
use crate::norm::{NormalAdhoc, RootBody};
use crate::resolve::Visible;
use crate::schema::Schema;
use crate::span::*;
use crate::types::*;

pub use crate::elab::{
    Adhoc, AdhocCommand, AggregateTerms, AsCommitted, AsSchema, AtBlock, BodyApart, Bundles,
    Checker, Command, Compiled, Explained, InScope, Pasts, Program, ProgramBody, Query, Ref,
    RestorePoint, RowBody, Source, Txn, check_feed, check_row, element_refs, row_query,
    schema_refs, scope_refs,
};
use crate::elab::{EngineIndexes, adhoc_in, bodies, past_in, query_in, script, txn_in};
pub(crate) use crate::elab::{Judge, Judged, refs_in, view_element_refs};

mod order;
pub use order::{declaration_order, schema_migration};

/// Type checks every body of `schema` and elaborates it to the kernel, returning the two together.
///
/// Fail with no diagnostic of a body that names a relation variable a refused operator left
/// poisoned.
pub fn check_schema<S: AsSchema>(schema: S) -> Result<Compiled<S>, Vec<FileDiag>> {
    checked_as(schema, Judged::Here)
}

/// Check `schema` as [`checked_as`] does and return only why it does not check, with the same
/// charge. The uniques and indexes of the engine's own relation variables are charged and not
/// checked while the schema checks within its allowance; one that does not is checked whole, so
/// that its refusal names what met it.
pub(crate) fn judge_schema(schema: &Schema, judged: Judged) -> Result<(), Vec<FileDiag>> {
    let checks = || checked_over(schema, judged, EngineIndexes::Charged, None).is_ok();
    if crate::limit::charged_if(checks) {
        return Ok(());
    }
    checked_as(schema, judged).map(drop)
}

/// Check `schema` as [`check_schema`] does, `judged` saying where two uniques or two indexes of a
/// relation variable that are one are judged.
pub(crate) fn checked_as<S: AsSchema>(
    schema: S,
    judged: Judged,
) -> Result<Compiled<S>, Vec<FileDiag>> {
    checked_over(schema, judged, EngineIndexes::Checked, None)
}

/// Returns why the bodies file `file` of `schema` declares do not check, as [`judge_schema`] gives
/// it: a body the rules over normal forms refuse is refused only where every body of the schema
/// types. Charge the text what checking those bodies and what they name does, and the whole schema
/// where one is refused.
pub(crate) fn judge_file(schema: &Schema, file: FileId) -> Vec<Diag> {
    let judged = Judged::Here;
    let alone = || checked_over(schema, judged, EngineIndexes::Checked, Some(file)).is_ok();
    let whole = || {
        let of = judge_schema(schema, judged).err().unwrap_or_default();
        let of = of.into_iter().filter(|d| d.file == file);
        of.map(|d| d.diag).collect::<Vec<_>>()
    };
    if !crate::limit::charged_if(alone) {
        return whole();
    }
    #[cfg(any(test, feature = "testing"))]
    if crate::sampled::ALONE.due() {
        let refused = crate::limit::uncharged(whole);
        assert!(
            refused.is_empty(),
            "file {file:?} checks alone and not in its schema: {refused:?}"
        );
    }
    Vec::new()
}

fn checked_over<S: AsSchema>(
    schema: S,
    judged: Judged,
    engine: EngineIndexes,
    only: Option<FileId>,
) -> Result<Compiled<S>, Vec<FileDiag>> {
    let (program, mut diags) = bodies(schema.as_schema(), None, judged, engine, only);
    let poisoned = diags.iter().any(|d| d.diag.kind == DiagKind::Poisoned);
    diags.retain(|d| d.diag.kind != DiagKind::Poisoned);
    if !diags.is_empty() || poisoned {
        return Err(diags);
    }
    let c = Compiled::new(schema, program);
    let diags = crate::analysis::schema_diags(&c, engine);
    if !diags.is_empty() {
        return Err(diags);
    }
    let (schema, program) = (c.schema(), c.program());
    for RootBody {
        root,
        body: t,
        free,
    } in program.bodies()
    {
        crate::kernel::assert_valid_bounded(
            schema,
            program.terms(),
            &[(t, free)],
            root.bounds(schema),
        );
    }
    Ok(c)
}

/// Type checks ad hoc text, its free names typed by `params`, against `program`, the checked `schema`,
/// knowing no bundle.
pub fn check_adhoc(
    c: &Compiled<impl AsCommitted>,
    items: &[ast::AdhocItem],
    params: &BTreeMap<String, Ty>,
) -> Result<Adhoc, Vec<Diag>> {
    check_adhoc_recording(c, items, params, &Bundles::default(), None)
}

/// Type checks ad hoc text as [`check_adhoc`] does, its `explain` of a registered call against
/// `bundles`. With `record`, appends the schema objects the text names, as [`schema_refs`] reports
/// them, those of items before a refused one included.
pub fn check_adhoc_recording(
    c: &Compiled<impl AsCommitted>,
    items: &[ast::AdhocItem],
    params: &BTreeMap<String, Ty>,
    bundles: &Bundles,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<Adhoc, Vec<Diag>> {
    check_adhoc_in(c, None, &InScope, items, params, bundles, record).map(|(adhoc, _)| adhoc)
}

/// Type checks ad hoc text as [`check_adhoc_recording`] does, its names finding only what `scope`
/// holds when given, `pasts` typing its `at` blocks pinned at an earlier version. Returns it with
/// its normal forms, as [`crate::norm::adhoc`] gives them.
pub fn check_adhoc_in(
    c: &Compiled<impl AsCommitted>,
    scope: Option<&crate::schema::Scope>,
    pasts: &dyn Pasts,
    items: &[ast::AdhocItem],
    params: &BTreeMap<String, Ty>,
    bundles: &Bundles,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<(Adhoc, NormalAdhoc), Vec<Diag>> {
    let adhoc = adhoc_in(c, scope, pasts, items, params, bundles, record)?;
    let spans: Vec<Span> = items
        .iter()
        .filter_map(|i| match i {
            ast::AdhocItem::Expr(e) => Some(e.span),
            ast::AdhocItem::Write(w) => Some(w.span),
            ast::AdhocItem::Transact(b) => Some(b.span),
            _ => None,
        })
        .collect();
    let normal = crate::analysis::adhoc_normal(&c.of_adhoc(&adhoc), &adhoc, &spans)?;
    Ok((adhoc, normal))
}

/// Type checks the write of a migration's `script` against `c`, the schema the operators before
/// it produce, as [`check_adhoc_recording`] does.
pub(crate) fn check_script(
    c: &Compiled<impl AsSchema>,
    write: &ast::Write,
    record: Option<&mut Vec<(Span, Ref)>>,
) -> Result<(), Vec<Diag>> {
    let adhoc = script(c, write, record)?;
    crate::analysis::adhoc_normal(c, &adhoc, &[write.span]).map(drop)
}

/// Type checks a registered query of a bundle that reads `module`, against `program`, the checked `schema`.
pub fn check_query(
    c: &Compiled<impl AsSchema>,
    module: ModuleId,
    q: &ast::QueryDecl,
) -> Result<Query, Diag> {
    check_query_in(c, Visible::module(module), &InScope, q)
}

/// Type checks a registered query of a bundle that reads the modules of `vis`, its `at` blocks
/// that `pasts` keeps apart typed there, as [`check_query`] does.
pub fn check_query_in(
    c: &Compiled<impl AsSchema>,
    vis: Visible,
    pasts: &dyn Pasts,
    q: &ast::QueryDecl,
) -> Result<Query, Diag> {
    let query = query_in(c, vis, pasts, q)?;
    crate::analysis::query_diag(c, query.terms(), query.term(), q.span)?;
    Ok(query)
}

/// Type checks `at π pins { body }`, an `at` block of a text that reads the modules of `vis`, as
/// a query of its point `π` and of each variable of `enclosing` in order, each named and typed at
/// `c` or with why the block cannot read it, as [`check_query`] does.
pub fn check_past_in(
    c: &Compiled<impl AsSchema>,
    vis: Visible,
    instant: bool,
    pins: &ast::Version,
    body: &ast::Expr,
    enclosing: &[(String, Result<Ty, String>)],
) -> Result<Query, Diag> {
    let query = past_in(c, vis, instant, pins, body, enclosing)?;
    crate::analysis::query_diag(c, query.terms(), query.term(), body.span)?;
    Ok(query)
}

/// Type checks a registered transaction of a bundle that reads `module`, against `program`, the checked `schema`.
pub fn check_txn(
    c: &Compiled<impl AsSchema>,
    module: ModuleId,
    t: &ast::TxnDecl,
) -> Result<Txn, Diag> {
    check_txn_in(c, Visible::module(module), &InScope, t)
}

/// Type checks a registered transaction of a bundle that reads the modules of `vis`, its `at`
/// blocks that `pasts` keeps apart typed there, as [`check_txn`] does.
pub fn check_txn_in(
    c: &Compiled<impl AsSchema>,
    vis: Visible,
    pasts: &dyn Pasts,
    t: &ast::TxnDecl,
) -> Result<Txn, Diag> {
    let txn = txn_in(c, vis, pasts, t)?;
    crate::analysis::query_diag(c, txn.terms(), txn.term(), t.span)?;
    Ok(txn)
}

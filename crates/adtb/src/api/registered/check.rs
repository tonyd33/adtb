use std::collections::BTreeMap;
use std::sync::Arc;

use adtb_lang::ast::{self, BundleItem, FnDecl, QName};
use adtb_lang::check::{Bundles, Compiled, InScope, check_adhoc_in};
use adtb_lang::evolve::Source;
use adtb_lang::ids::CatFunctionId;
use adtb_lang::kernel::{self, Terms, Tm, Var};
use adtb_lang::norm::{self, AdhocParts, NormalProgram, NormalQuery, QueryParts};
use adtb_lang::parse::{Options, parse_adhoc};
use adtb_lang::reads::{self, ReadSet};
use adtb_lang::schema::Schema;
use adtb_lang::signature::{self, Item};
use adtb_lang::types::{FnId, Ty};

use crate::catalog;

use super::super::TxnId;
use super::super::bundle::CallRow;
use super::super::cause::Broken;
use super::super::error::{Error, FatalReason};
use super::super::reads::Reads;
use super::super::text::{Paid, Payer, deep_result, messages};
use super::past::Past;
use super::{Callable, Checked, Entry, EntryText, Over, Registration};

/// Check and normalise registration `r` over `over`.
pub(super) fn checked(over: &Over<'_>, r: &Paid<'_, Registration>) -> Result<Checked, Error> {
    let (imports, items) = Registration::body(r)?;
    let vis = signature::visible(over.compiled.schema(), &imports).map_err(Error::invalid)?;
    let fns: Vec<&FnDecl> = items
        .iter()
        .filter_map(|i| match i {
            BundleItem::Fn(f) => Some(f),
            _ => None,
        })
        .collect();
    let extended =
        signature::with_functions(over.source, over.compiled.schema(), &vis, &fns, &r.text)
            .map_err(|f| match catalog::refused_by(f) {
                Ok(why) => Error::invalid(why),
                Err(b) => Error::internal(Broken::Catalog(*b)),
            })?
            .map(|c| super::settled(c).map_err(Error::rejected))
            .transpose()?;
    let compiled = extended.as_ref().unwrap_or(over.compiled);
    let (schema, program) = (compiled.committed(), compiled.program());
    let functions: String = fns
        .iter()
        .map(|f| format!("\n{}", spanned(&r.text, f.span)))
        .collect();
    let decl = |span, name: &ast::Ident, result: &ast::Type| {
        let signature = r
            .text
            .get(name.span.end as usize..result.span.end as usize)
            .unwrap_or_default()
            .trim()
            .to_owned();
        (signature, format!("{}{functions}", spanned(&r.text, span)))
    };
    let kind = super::root_kind(r.header());
    let past = Past::new(over, Some(&imports), kind);
    let calls = signature::calls(compiled, &vis, &past, &imports, &items)
        .map_err(|d| past.fault().unwrap_or_else(|| Error::diagnostics(vec![d])))?;
    let mut entries = Vec::new();
    let mut source_reads = Reads::default();
    for c in calls {
        let mut e = match c.item {
            Item::Fn(f, id) => {
                if let Some(body) = program.function_source(id) {
                    source_reads
                        .add_source(compiled, body)
                        .map_err(Error::invalid)?;
                }
                imported(compiled, f, id)?
            }
            Item::Query(q, checked) => {
                let reads = reads::of(compiled, checked.source()).map_err(Error::invalid)?;
                let present = reads::present(compiled, checked.source()).map_err(Error::invalid)?;
                source_reads.add(reads.clone());
                registered_valid(schema, checked.terms(), checked.term())?;
                let normal = norm::query_as(compiled, &checked, kind).map_err(not_normal)?;
                let (signature, text) = decl(q.span, &q.name, &q.result);
                let mut e = declared(&q.name.text, Callable::Query, &c.signature, normal)?;
                e.past = past.needs(&e.terms)?;
                e.reads = reads;
                e.present = present;
                e.row.signature = signature;
                e.row.text = text;
                e
            }
            Item::Txn(t, checked) => {
                let reads = reads::of(compiled, checked.source()).map_err(Error::invalid)?;
                let present = reads::present(compiled, checked.source()).map_err(Error::invalid)?;
                source_reads.add(reads.clone());
                registered_valid(schema, checked.terms(), checked.term())?;
                let normal = norm::txn_as(compiled, &checked, kind).map_err(not_normal)?;
                let (signature, text) = decl(t.span, &t.name, &t.result);
                let mut e = declared(&t.name.text, Callable::Txn, &c.signature, normal)?;
                e.past = past.needs(&e.terms)?;
                e.reads = reads;
                e.present = present;
                e.row.signature = signature;
                e.row.text = text;
                e
            }
        };
        e.row.ordinal = i64::from(c.signature.ordinal);
        entries.push(e);
    }
    let mut depths = catalog::Depths::default();
    if let Some(why) = (entries.iter()).find_map(|e| deep_result(schema, &e.result, &mut depths)) {
        return Err(Error::invalid(why));
    }
    Ok(Checked {
        name: r.name.clone(),
        compiled: compiled.clone(),
        text: r.text.clone(),
        entries,
        source_reads,
        header: r.header().cloned(),
        version: over.source.version(),
        payer: Payer::again(&r.text),
        refused: None,
        held: crate::write::HeldSlots::default(),
        pasts: past.programs(),
    })
}

/// Returns the text `span` covers in `text`.
fn spanned(text: &str, span: adtb_lang::span::Span) -> &str {
    text.get(span.start as usize..span.end as usize)
        .unwrap_or_default()
        .trim_end()
}

/// What a call of an entry declares and binds.
struct Binding {
    params: Vec<Option<Var>>,
    types: Vec<Ty>,
    names: Vec<String>,
    result: Ty,
    unit: Option<Var>,
}

/// Returns the entry `name` of body `body` in `terms`, its row for the caller to complete.
fn entry(
    name: &str,
    kind: Callable,
    terms: Terms,
    source: EntryText,
    body: Tm,
    binding: Binding,
) -> Result<Entry, Error> {
    let (writes, retry) = shape(&terms, body);
    Ok(Entry {
        name: name.to_owned(),
        kind,
        row: CallRow {
            kind,
            name: name.to_owned(),
            ordinal: 0,
            signature: String::new(),
            text: String::new(),
        },
        terms: Arc::new(terms),
        source,
        body,
        params: binding.params,
        types: binding.types,
        names: binding.names,
        result: binding.result,
        unit: binding.unit,
        function: None,
        function_name: None,
        writes,
        retry,
        served: None,
        reads: ReadSet::default(),
        present: ReadSet::default(),
        past: Vec::new(),
    })
}

/// Returns the entry of a checked query or transaction `name` of signature `declared`.
fn declared(
    name: &str,
    kind: Callable,
    declared: &signature::Signature,
    n: NormalQuery,
) -> Result<Entry, Error> {
    let (params, unit) = if declared.params.is_empty() {
        (Vec::new(), n.params().first().copied())
    } else {
        (
            n.params().iter().copied().map(Some).collect::<Vec<_>>(),
            None,
        )
    };
    let types = params
        .iter()
        .flatten()
        .map(|&v| n.terms().var_info(v).ty.clone())
        .collect();
    let binding = Binding {
        params,
        types,
        names: declared.params.iter().map(|(n, _)| n.clone()).collect(),
        result: declared.result.clone(),
        unit,
    };
    let QueryParts { terms, body, .. } = n.into_parts();
    entry(name, kind, terms, EntryText::File, body, binding)
}

/// Returns whether `t` writes and the `retry n` of the `transact` block it is.
fn shape(terms: &Terms, t: Tm) -> (bool, Option<u64>) {
    let retry = terms.kind(t).as_transact().and_then(|(_, o)| o.retry);
    (terms.writes(t), retry)
}

/// Returns the entry that calls the schema function `id`, imported by the name `f`.
fn imported(compiled: &Compiled, f: &QName, id: FnId) -> Result<Entry, Error> {
    let schema = compiled.committed();
    let failed = |m: String| Error::invalid(format!("fn `{}`: {m}", f.name.text));
    let def = schema.function(id);
    let names: Vec<String> = (0..def.params.len()).map(|i| format!("arg{i}")).collect();
    let qualified = format!("{}::{}", schema.module(def.module).name, def.name);
    let text = format!("{qualified}({})", names.join(", "));
    let items = parse_adhoc(&text, Options::default())
        .ok()
        .map_err(|ds| failed(messages(&ds)))?;
    let types: BTreeMap<String, Ty> = names
        .iter()
        .cloned()
        .zip(def.params.iter().map(|(_, t)| t.clone()))
        .collect();

    let (_, normal) = check_adhoc_in(
        compiled,
        None,
        &InScope,
        &items,
        &types,
        &Bundles::default(),
        None,
    )
    .map_err(|mut ds| {
        if let Some(first) = ds.first_mut() {
            first.message = format!("fn `{}`: {}", f.name.text, first.message);
        }
        Error::diagnostics(ds)
    })?;
    let [body] = normal.items() else {
        return Err(Error::internal(Broken::CallNotOneItem));
    };
    let body = *body;
    let shown: Vec<String> = def
        .params
        .iter()
        .map(|(n, t)| format!("{n}: {}", schema.show_ty(t)))
        .collect();
    let written = match &f.module {
        Some(m) => format!("{}::{}", m.text, f.name.text),
        None => f.name.text.clone(),
    };
    let binding = Binding {
        types: def.params.iter().map(|(_, t)| t.clone()).collect(),
        names: def.params.iter().map(|(n, _)| n.clone()).collect(),
        result: def.result.clone(),
        params: names
            .iter()
            .map(|n| normal.params().get(n).copied())
            .collect(),
        unit: None,
    };
    let AdhocParts { terms, .. } = normal.into_parts();
    let source = EntryText::Import(f.span());
    let mut e = entry(&f.name.text, Callable::Fn, terms, source, body, binding)?;
    e.row.signature = format!("({}) -> {}", shown.join(", "), schema.show_ty(&def.result));
    e.row.text = format!("import fn {written}");
    e.function = schema.ids().function_id(id).map(CatFunctionId::raw);
    e.function_name = Some(qualified);
    Ok(e)
}

/// Refuse a registered query or transaction whose checked term `term` of `terms` breaks the
/// kernel's invariants, as a broken checker guarantee.
fn registered_valid(schema: &Schema, terms: &Terms, term: Tm) -> Result<(), Error> {
    kernel::validate(schema, terms, &[(term, Vec::new())])
        .map(drop)
        .map_err(|e| Error::internal(Broken::CallIllTyped(e)))
}

/// Returns what a normaliser's refusal of a registered body answers.
pub(super) fn not_normal(e: norm::Error) -> Error {
    Error::not_normal(e, Broken::CallNotNormal)
}

/// Returns the normal program of the version `c` was checked at, `version`, when a callable of
/// `c` reads the past.
pub(super) fn pasts(
    c: &Checked,
    version: u64,
) -> Result<Vec<(u64, Arc<NormalProgram>)>, super::Unserved> {
    if !c.entries.iter().any(|e| e.terms.reads_the_past(e.body)) {
        return Ok(Vec::new());
    }
    let normal =
        norm::program(&c.compiled).map_err(|e| Err(Box::new(Broken::TranslationNotNormal(e))))?;
    Ok(vec![(version, Arc::new(normal))])
}

/// Returns why bundle `c` does not fit the version `now` is at, as [`catalog::unfit`] does.
pub(super) fn unfit(
    source: &Source,
    now: &Compiled,
    c: &Checked,
) -> Result<Vec<catalog::Unfit>, catalog::Error> {
    let Some(reader) = c.reader() else {
        return Ok(Vec::new());
    };
    let pin = catalog::pinned(source, c.compiled.clone(), &reader)?;
    catalog::unfit(&pin, source, now)
}

/// Returns the failure of a registration over a database of `schema` whose catalog read or
/// change fails with `e`: a refusal of the catalog as `Invalid`, a conflict as internal, and any
/// other as a call meeting it would fail.
pub(in crate::api) fn catalog_error(schema: &Schema, e: catalog::Error) -> Error {
    use catalog::Error as C;
    match e {
        C::Refused(why) | C::Unaccepted(_, why) => Error::invalid(why.join("\n")),
        C::Quarantined(_, what) => Error::Fatal {
            reason: FatalReason::Quarantined { what },
        },
        C::Conflict(c) => Error::internal(Broken::RegistrationConflict(c)),
        e @ (C::Page(_)
        | C::Heap(_)
        | C::Index(_)
        | C::Txn(_)
        | C::Missing(_)
        | C::PastLimits(_)
        | C::RefusedBy { .. }
        | C::Corrupt(_)
        | C::Internal(_)
        | C::MissingFunction(_)
        | C::OtherVersion(_)
        | C::FormatTooOld(_)
        | C::Spill(_)
        | C::Exec(_)) => Error::of_unmapped(
            schema,
            TxnId::NONE,
            e.into(),
            |_: &BTreeMap<_, _>| String::new(),
            |_| None,
        ),
    }
}

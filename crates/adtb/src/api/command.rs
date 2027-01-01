//! The commands of ad hoc text run in process, from their checked terms.

use adtb_lang::capability::RootKind;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ast::{self, BundleName, ExprKind, KeyArgs, RecordExpr};
use adtb_lang::check::{Command, Compiled, Explained};
use adtb_lang::ids::engine_rel;
use adtb_lang::kernel::{Build, IndexFieldAt, Terms, Tm, alpha_equal};
use adtb_lang::resolve::Visible;
use adtb_lang::schema::{Committed, Schema};
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Base, CtorSet, Ctors, DenialIdx, Fields, KeyCtors, RelId, RelRef, Ty};

use crate::api::settings::{Sampling, StatsWindows};
use crate::catalog::{Codec, Rot, SettingRow, engine_relation, saturated};
use crate::exec::{self, Val};
use crate::plan::Node;
use crate::runtime::Runtime;
use crate::write::{
    self, Bounds, Charge, HoldWait, Items, Local, OnWait, Outcome, Rejection, Text, Txn,
    VacuumHold, Vacuumed,
};

use super::registered::ShownPlan;
use super::settings::{Effect, Settings};
use super::text::{DynRows, Issuer, Prepared, rows};
use super::vacuuming::Asking;
use super::{Capability, Engine, Entered, Error, unsupported};

/// The rows [`Engine::swap_rows`] replaces.
pub(super) enum Old {
    /// Every row of the constructor.
    Ctor(u32),
    /// These rows.
    Rows(BTreeSet<Val>),
}

/// Refuse a command the engine does not run in process.
pub(super) fn runs(c: &Command) -> Result<(), Error> {
    match c {
        Command::Explain {
            target: Explained::Statement(_) | Explained::Registered { .. },
            ..
        }
        | Command::Vacuum(_)
        | Command::Verify(_)
        | Command::Reindex { .. }
        | Command::SetSetting { .. }
        | Command::RetireBundle(_)
        | Command::SupersedeBundle(..)
        | Command::RegisterBundle(_)
        | Command::ApplyMigrations(_)
        | Command::CancelCall(_)
        | Command::TerminateSession(_)
        | Command::PrintSchema
        | Command::Export { .. }
        | Command::Restore { .. }
        | Command::Dump { .. }
        | Command::Backup { .. }
        | Command::Compact(_)
        | Command::ArchiveAudit { .. }
        | Command::LedgerDigest
        | Command::FinalizeUpgrade => Ok(()),
        Command::Explain {
            target: Explained::Pinned { bundle, query },
            ..
        } => Err(unsupported(&pinned_explain(bundle, query))),
        other => Err(unsupported(&format!("`{}`", word(other)))),
    }
}

/// Returns what `explain` of a call of `query` of `bundle`, pinned at an earlier version than the
/// database's, names as not running yet.
fn pinned_explain(bundle: &BundleName, query: &str) -> String {
    format!(
        "`explain` of `{}-{}::{query}`, a call of a bundle pinned at an earlier version,",
        bundle.family, bundle.version
    )
}

/// Returns the result of `cancel call` or `terminate session` that stopped the calls `stopped`.
fn stopped_calls(schema: &Schema, stopped: Vec<i64>) -> DynRows {
    let ty = Ty::Record(Fields::new([(
        "call".into(),
        Ty::Key {
            rel: RelRef::Declared(engine_relation(schema, engine_rel::CALLS)),
            ctors: KeyCtors::All,
        },
    )]));
    let rows_of = stopped
        .into_iter()
        .map(|id| Val::record(vec![Val::Int(id)]))
        .collect();
    rows(schema, ty, rows_of)
}

/// Returns the one row of an explain's result, of `document` and `text`, and for an analyzed
/// write `change`, the set of its change set's sizes, and `constraints`, the outcome of checking
/// them on it.
fn explained(schema: &Schema, document: &str, text: &str, change: Option<Val>) -> DynRows {
    let text_ty = || Ty::Base(Base::Text);
    let (mut fields, mut values) = (Vec::new(), Vec::new());
    // Members go in name order, the order of a record's values.
    if let Some(change) = change {
        let size = Fields::new([
            ("deleted".into(), Ty::Base(Base::I64)),
            ("inserted".into(), Ty::Base(Base::I64)),
            ("relation".into(), text_ty()),
        ]);
        let checked = Ctors::new([("Checked".to_owned(), Fields::new([]))]);
        fields.push(("change".to_owned(), Ty::Set(Box::new(Ty::Record(size)))));
        fields.push((
            "constraints".to_owned(),
            Ty::Sum {
                ctors: checked,
                sel: None,
            },
        ));
        values.extend([change, Val::tag(0)]);
    }
    fields.extend([
        ("document".to_owned(), text_ty()),
        ("text".to_owned(), text_ty()),
    ]);
    values.extend([Val::text(document), Val::text(text)]);
    rows(
        schema,
        Ty::Record(Fields::new(fields)),
        vec![Val::record(values)],
    )
}

/// What a role but the schema owner must hold to issue a parsed command.
pub(super) enum Need<'c> {
    /// The capabilities the command needs, then the one the files it opens through a server need.
    Capabilities(&'static [Capability], Option<Capability>),
    BundleOwner(&'c BundleName),
    /// More than capabilities decide: reads the role must hold, the calls it owns, or a value that
    /// may read a relation. No role issues it.
    SchemaOwner,
}

/// Returns what a role must hold to issue `c`, a free name in `params` standing for a value.
pub(super) fn need<'c>(c: &'c ast::Command, params: &[String]) -> Need<'c> {
    use Capability::{Cancel, Configure, Maintain, ReadFiles, Schema, WriteFiles};
    use Need::Capabilities as Holds;
    use ast::Command as C;
    match c {
        C::PinPlan(k) | C::UnpinPlan(k) if key_value(k, params) => Holds(&[Maintain], None),
        C::Reindex { index, .. }
            if index.as_ref().is_none_or(|(fields, _)| {
                fields.iter().all(|f| field_path(f) || value(f, params))
            }) =>
        {
            Holds(&[Maintain], None)
        }
        // Compact is refused through a server before it opens a file.
        C::Vacuum(_) | C::Verify(_) | C::FinalizeUpgrade | C::Compact(_) | C::LedgerDigest => {
            Holds(&[Maintain], None)
        }
        C::Backup { .. } | C::Dump { .. } => Holds(&[Maintain], Some(WriteFiles)),
        C::TerminateSession(k) if key_value(k, params) => Holds(&[Cancel], None),
        C::SetSetting(_, v) if value(v, params) => Holds(&[Configure], None),
        C::RotateKek(_) | C::RotateDek | C::DestroyDek(_) => Holds(&[Configure], None),
        // Refused through a server before it opens a file.
        C::ApplyMigrations(_) => Holds(&[Schema], None),
        C::ArchiveAudit { through, .. } if value(through, params) => {
            Holds(&[Maintain], Some(WriteFiles))
        }
        C::RetireBundle(b) | C::SupersedeBundle(b, _) => Need::BundleOwner(b),
        // Registration checks the grants and owners it needs when it runs.
        C::RegisterBundle(_) => Holds(&[], Some(ReadFiles)),
        C::Explain {
            target: ast::ExplainTarget::Registered { .. },
            ..
        } => Need::SchemaOwner,
        C::Explain { .. } | C::PrintSchema => Holds(&[], None),
        C::CancelCall(k) if key_value(k, params) => Holds(&[], None),
        C::Export { .. } => Holds(&[], Some(WriteFiles)),
        C::PinPlan(_)
        | C::UnpinPlan(_)
        | C::Reindex { .. }
        | C::TerminateSession(_)
        | C::SetSetting(..)
        | C::ArchiveAudit { .. }
        | C::CancelCall(_)
        | C::Restore { .. } => Need::SchemaOwner,
    }
}

/// Returns those of `params` that neither `caller` nor a name the schema declares shadows.
pub(super) fn free_params(schema: &Schema, params: &[String]) -> Vec<String> {
    let visible = Visible::all(schema);
    let declared = |name: &str| {
        name == "caller"
            || visible
                .modules
                .iter()
                .any(|&m| schema.module(m).values.contains_key(name))
    };
    params.iter().filter(|n| !declared(n)).cloned().collect()
}

/// Returns whether `c` changes data when it runs, outside the call's transaction.
pub(super) fn changes_data(c: &Command) -> bool {
    !matches!(
        c,
        Command::Explain { .. }
            | Command::Verify(_)
            | Command::Vacuum(_)
            | Command::Reindex { .. }
            | Command::CancelCall(_)
            | Command::TerminateSession(_)
            | Command::PrintSchema
            | Command::Export { .. }
            | Command::Backup { .. }
            | Command::Dump { .. }
            | Command::Restore { .. }
            | Command::Compact(_)
    )
}

/// Returns whether `e` computes from literals and `params` alone, reading no relation. A field
/// selection counts as reading.
fn value(e: &ast::Expr, params: &[String]) -> bool {
    let of = |e: &ast::Expr| value(e, params);
    let record = |r: &RecordExpr| matches!(r, RecordExpr::Fields(fields, _) if fields.iter().all(|(_, v)| of(v)));
    match &e.kind {
        ExprKind::Lit(_) | ExprKind::Unit => true,
        ExprKind::Name(q) => q.module.is_none() && params.contains(&q.name.text),
        ExprKind::Unary(_, inner) => of(inner),
        ExprKind::Binary(_, a, b) => of(a) && of(b),
        ExprKind::Record(r) => record(r),
        ExprKind::Ctor { record: r, .. } => r.as_ref().is_none_or(record),
        _ => false,
    }
}

/// Returns the CSV of `rows` of type `elem`, a header of column names then a line per row.
fn export_csv<'v>(
    schema: &Schema,
    elem: &Ty,
    rows: impl Iterator<Item = &'v Val>,
    sums_text: bool,
) -> Result<Vec<u8>, write::Error> {
    let columns = columns(schema, elem).ok_or_else(|| {
        write::Error::Exec(exec::Error::Unsupported(
            "`export` of rows that are not flat records".into(),
        ))
    })?;
    for (name, ty) in &columns {
        let plain = match ty {
            Ty::Base(_) | Ty::Key { .. } => true,
            Ty::Data { .. } => sums_text,
            _ => false,
        };
        if !plain {
            return Err(write::Error::Exec(exec::Error::Unsupported(format!(
                "`export` of column `{name}` to CSV"
            ))));
        }
    }
    let line = |cells: Vec<String>| {
        let quoted: Vec<String> = cells.iter().map(|c| csv_cell(c)).collect();
        format!("{}\n", quoted.join(","))
    };
    let mut out = line(columns.iter().map(|(n, _)| n.clone()).collect());
    for row in rows {
        let fields = match row {
            Val::Ctor(_, fields) => fields.as_ref(),
            other => other.fields()?,
        };
        let mut cells = Vec::with_capacity(columns.len());
        for ((_, ty), value) in columns.iter().zip(fields) {
            cells.push(match value {
                Val::Text(t) => t.to_string(),
                other => print(other, &Form::of(schema, ty)).map_err(write::Broken::Unprintable)?,
            });
        }
        out.push_str(&line(cells));
    }
    Ok(out.into_bytes())
}

/// Returns the columns of a row of type `ty`: a record's fields, or those of a sum of one
/// constructor.
fn columns(schema: &Schema, ty: &Ty) -> Option<Vec<(String, Ty)>> {
    match ty {
        Ty::Record(fields) => Some(fields.to_vec()),
        Ty::Data { def, args, .. } => match schema.ty(*def).ctors() {
            [only] => Some(
                schema
                    .ty(*def)
                    .header()
                    .iter()
                    .chain(&only.fields)
                    .map(|f| (f.name.clone(), f.ty.subst(args)))
                    .collect(),
            ),
            _ => None,
        },
        _ => None,
    }
}

fn csv_cell(cell: &str) -> String {
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_owned()
    }
}

/// Returns whether `e` is a [`value`] or a relation's `key` of values.
fn key_value(e: &ast::Expr, params: &[String]) -> bool {
    match &e.kind {
        ExprKind::KeyCall(relation, args) => {
            matches!(relation.kind, ExprKind::Name(_))
                && match args {
                    KeyArgs::Value(v) => value(v, params),
                    KeyArgs::Named(fields) => fields.iter().all(|(_, v)| value(v, params)),
                }
        }
        _ => value(e, params),
    }
}

/// Returns whether `e` is a name followed by field selections.
fn field_path(e: &ast::Expr) -> bool {
    match &e.kind {
        ExprKind::Name(_) => true,
        ExprKind::Field(inner, _) => field_path(inner),
        _ => false,
    }
}

/// A prepared text `p` running in transaction `tx`.
#[derive(Clone, Copy)]
pub(super) struct Running<'a> {
    pub(super) tx: &'a Txn,
    pub(super) p: &'a Prepared,
    /// A transaction whose snapshot is safe, which a `verify` that suspends reads at.
    pub(super) safe: Option<&'a Txn>,
    /// The call's grant, which every statement a command runs takes its memory from.
    pub(super) grant: &'a Arc<exec::Grant>,
    /// The vacuum a `vacuum` that suspends waits for.
    pub(super) asking: &'a Asking,
}

/// Where a command would run inside a transaction.
#[derive(Clone, Copy, Debug)]
pub(super) enum Within {
    /// An interactive transaction.
    Transaction,
    /// Ad hoc text whose other statements write, which runs as one transaction.
    WritingText,
}

/// Refuse a command that belongs to no transaction, for running inside an interactive one.
pub(super) fn outside_transaction(c: &Command) -> Result<(), Error> {
    refused_within(c, Within::Transaction)
}

/// Refuse a command that belongs to no transaction, for running `within` one. A dump reads the
/// snapshot of the transaction it runs in.
pub(super) fn refused_within(c: &Command, within: Within) -> Result<(), Error> {
    let refused = match c {
        Command::CancelCall(_)
        | Command::TerminateSession(_)
        | Command::Vacuum(_)
        | Command::Verify(_)
        | Command::Reindex { .. }
        | Command::Compact(_)
        | Command::FinalizeUpgrade
        | Command::Export { .. }
        | Command::PrintSchema
        | Command::Restore { .. }
        | Command::Backup { .. } => true,
        Command::Explain { .. }
        | Command::PinPlan(_)
        | Command::UnpinPlan(_)
        | Command::RetireBundle(_)
        | Command::SupersedeBundle(..)
        | Command::SetSetting { .. }
        | Command::RegisterBundle(_)
        | Command::ApplyMigrations(_)
        | Command::ArchiveAudit { .. }
        | Command::LedgerDigest
        | Command::RotateKek(_)
        | Command::RotateDek
        | Command::DestroyDek(_) => matches!(within, Within::Transaction),
        Command::Dump { .. } => false,
    };
    if refused {
        return Err(Error::invalid(format!(
            "`{}` does not run inside a transaction",
            word(c)
        )));
    }
    Ok(())
}

/// Returns the words a command starts with.
pub(super) fn word(c: &Command) -> &'static str {
    match c {
        Command::Explain { .. } => "explain",
        Command::PinPlan(_) => "pin plan",
        Command::UnpinPlan(_) => "unpin plan",
        Command::CancelCall(_) => "cancel call",
        Command::TerminateSession(_) => "terminate session",
        Command::Vacuum(_) => "vacuum",
        Command::Verify(_) => "verify",
        Command::Reindex { .. } => "reindex",
        Command::Compact(_) => "compact",
        Command::FinalizeUpgrade => "finalize upgrade",
        Command::RetireBundle(_) => "retire bundle",
        Command::SupersedeBundle(..) => "supersede bundle",
        Command::SetSetting { .. } => "set setting",
        Command::Export { .. } => "export",
        Command::RegisterBundle(_) => "register bundle",
        Command::ApplyMigrations(_) => "apply migrations",
        Command::PrintSchema => "print schema",
        Command::ArchiveAudit { .. } => "archive audit",
        Command::LedgerDigest => "ledger digest",
        Command::RotateKek(_) | Command::RotateDek => "rotate key",
        Command::DestroyDek(_) => "destroy key",
        Command::Dump { .. } => "dump",
        Command::Restore { .. } => "restore",
        Command::Backup { .. } => "backup",
    }
}

/// Returns the positions among `rel`'s indexes of those `reindex` rebuilds: every one when
/// `index` is `None`, else every one declared with the same fields over the same constructor
/// set as the one at `index`.
pub(super) fn reindexed(compiled: &Compiled, rel: RelId, index: Option<usize>) -> Vec<usize> {
    let (schema, program) = (compiled.committed(), compiled.program());
    let r = schema.relation(rel);
    let Some(i) = index else {
        return (0..r.indexes.len()).collect();
    };
    let scope = |s: &Option<CtorSet>| schema.selected(r.elem_def, s);
    let named = &r.indexes[i];
    let fields = |j: usize| {
        (0..named.fields.len())
            .map(|k| {
                program.index_fields().get(&IndexFieldAt {
                    of: rel,
                    index: j,
                    field: k,
                })
            })
            .collect::<Option<Vec<_>>>()
    };
    let Some(want) = fields(i) else {
        return vec![i];
    };
    (0..r.indexes.len())
        .filter(|&j| {
            let ix = &r.indexes[j];
            j == i
                || ix.fields.len() == named.fields.len()
                    && scope(&ix.scope) == scope(&named.scope)
                    && fields(j).is_some_and(|got| {
                        got.iter().zip(&want).all(|(a, b)| {
                            a.path == b.path
                                && alpha_equal(program.terms(), a.value, program.terms(), b.value)
                        })
                    })
        })
        .collect()
}

/// The least `StreamIdleLimit` a command sets, in microseconds.
const LEAST_STREAM_IDLE: i64 = 1_000_000;

impl<R: Runtime> Engine<R> {
    /// Returns the one row of `print schema` run by `p`: the folded schema, its version and hash,
    /// then each module's declarations.
    pub(super) fn printed_schema(&self, p: &Prepared) -> Result<DynRows, Error> {
        let ty = Ty::Record(Fields::new([("text".into(), Ty::Base(Base::Text))]));
        let row = Val::record(vec![Val::text(&self.folded_schema()?)]);
        Ok(rows(p.schema(), ty, vec![row]))
    }

    fn folded_schema(&self) -> Result<String, Error> {
        let hash = self.hash.get()?;
        let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let mut out = format!("-- version {} hash {hash}\n", self.source.version());
        let mut module = None;
        for d in self.source.decls() {
            if module != Some(&d.module) {
                out.push_str(&format!("module {}\n", d.module));
                module = Some(&d.module);
            }
            out.push_str(&d.text);
            out.push('\n');
        }
        Ok(out)
    }

    /// Returns the value of `t`, a term of the text of `run` reading no relation.
    pub(super) fn value_of(
        &self,
        Running { tx, p, .. }: Running<'_>,
        t: Tm,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<Val, write::Error> {
        let given = self.text_of(p, std::slice::from_ref(&t));
        let mut got = self
            .db
            .statements(write::Leave::system(), tx, given, local, bounds)
            .map_err(|f| f.error)?;
        got.pop()
            .map(|o| o.result)
            .ok_or_else(|| write::Broken::NoValueOutcome.into())
    }

    /// Returns the call of `query` of bundle `bundle` with the values of `args`, as a call of it
    /// runs, and its one root.
    fn call_of(
        &self,
        run: Running<'_>,
        bundle: &BundleName,
        query: &str,
        args: &[Tm],
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<(Prepared, Tm), write::Error> {
        let p = run.p;
        let values = (args.iter())
            .map(|a| self.value_of(run, *a, local, bounds.clone()))
            .collect::<Result<Vec<Val>, _>>()?;
        let name = format!("{}-{}", bundle.family, bundle.version);
        let served = self.registered.lock(&self.rt);
        let checked = served.iter().find(|c| c.name() == name).cloned();
        drop(served);
        let unserved = || write::Broken::Unserved(format!("{name}::{query}"));
        let checked = checked.ok_or_else(unserved)?;
        let at = checked.declared_at(query).ok_or_else(unserved)?;
        let runs = self.runs_of(&checked, at, None)?;
        let call = checked.call_of(at, &values, p.caller().clone(), runs);
        Ok(call.ok_or_else(unserved)?)
    }

    /// Stop the call of key `key`. A role without `cancel` stops only calls of its own session, and
    /// its refusal does not say whether the call exists. Returns the row of the call stopped.
    fn cancel_call(
        &self,
        run: Running<'_>,
        key: Tm,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<DynRows, write::Error> {
        let p = run.p;
        let schema = p.schema();
        let Val::Int(id) = self.value_of(run, key, local, bounds)? else {
            return Err(write::Broken::KeyNotInt {
                relation: "sys::calls",
            }
            .into());
        };
        let calls = self.activity.calls();
        let session = calls.session(id);
        if let Some(issuer) = &p.issuer
            && !issuer.holds.as_ref().is_some_and(|h| h.cancel)
            && session != Some(issuer.session)
        {
            drop(calls);
            let detail = format!("role `{}` lacks `cancel` for this call", issuer.role);
            return Err(write::Error::Denied(detail));
        }
        calls.cancel(id);
        drop(calls);
        Ok(stopped_calls(
            schema,
            session.map(|_| id).into_iter().collect(),
        ))
    }

    /// Write the rows of `source` to `path` by its extension.
    /// Returns the path and the number of rows.
    fn export(
        &self,
        run: Running<'_>,
        source: Tm,
        path: &str,
        sums_text: bool,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<DynRows, write::Error> {
        let p = run.p;
        let schema = p.schema();
        let confined = bounds.confined;
        if !path.ends_with(".csv") {
            return Err(write::Error::Exec(exec::Error::Unsupported(format!(
                "`export` to `{path}`; only CSV is written"
            ))));
        }
        let Ty::Set(elem) = p.terms().ty(source) else {
            return Err(write::Broken::ExportNotSetTyped.into());
        };
        let Val::Set(found) = self.value_of(run, source, local, bounds)? else {
            return Err(write::Broken::ExportNotSet.into());
        };
        let bytes = export_csv(schema, elem, found.iter(), sums_text)?;
        let outside = format!("path `{path}` is outside export_roots");
        self.db
            .files()
            .write(path, &bytes, confined)
            .map_err(|refused| match refused {
                adtb_file::Refused::Outside(_) => write::Error::Denied(outside.clone()),
                adtb_file::Refused::Unreadable(detail) => {
                    write::Error::Exec(exec::Error::Rejected {
                        source: path.to_owned(),
                        line: 0,
                        detail,
                    })
                }
            })?;
        let ty = Ty::Record(Fields::new([
            ("path".into(), Ty::Base(Base::Text)),
            ("rows".into(), Ty::Base(Base::I64)),
        ]));
        let count = saturated(found.len());
        let row = Val::record(vec![Val::text(path), Val::Int(count)]);
        Ok(rows(schema, ty, vec![row]))
    }

    /// Returns every item of `p` as the statements of one call.
    pub(super) fn text<'a>(&self, p: &'a Prepared) -> Text<'a> {
        p.text(self.clock())
    }

    pub(super) fn text_of<'a>(&self, p: &'a Prepared, items: &'a [Tm]) -> Text<'a> {
        Text {
            items: p.roots().over(items),
            ..self.text(p)
        }
    }

    /// Run statement `t` of `text` and undo it. Returns its operators with what each did, and
    /// when it is a write a row `{ deleted, inserted, relation }` for each constructor relation
    /// its change set changes.
    fn analyzed(
        &self,
        tx: &Txn,
        text: Text<'_>,
        t: Tm,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<(Node, Option<Val>), write::Error> {
        let (o, node): (Outcome, Node) = (self.db)
            .analyze(tx, text, local, bounds)
            .map_err(|f| f.error)?;
        let mut sizes: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let name = |r: RelId, c: u32| {
            let rel = text.schema.relation(r);
            let ctor = &text.schema.ty(rel.elem_def).ctors()[c as usize].name;
            format!("{}.{ctor}", rel.name)
        };
        for ((r, c), n) in &o.deleted {
            sizes.entry(name(*r, *c)).or_default().0 += n;
        }
        for ((r, c), n) in &o.inserted {
            sizes.entry(name(*r, *c)).or_default().1 += n;
        }
        let n = |n| Val::Int(saturated(n));
        let rows = sizes.into_iter().map(|(name, (deleted, inserted))| {
            Val::record(vec![n(deleted), n(inserted), Val::text(&name)])
        });
        let writes = *text.terms.ty(t) == Ty::Change || text.terms.writes(t);
        Ok((node, writes.then(|| Val::set(rows.collect()))))
    }

    /// Refuse the rows `found` of `verify` for `issuer` when a `Violation` among them holds a
    /// witness, which reveals field values.
    fn refuse_witnesses(
        &self,
        schema: &Schema,
        issuer: &Issuer,
        found: &DynRows,
    ) -> Result<(), write::Error> {
        let codec = self.verifier.codec();
        let readable = OnceCell::new();
        let readable_set = || {
            readable.get_or_init(|| {
                let mut set = BTreeSet::new();
                if let Some(h) = issuer.holds.as_ref() {
                    let constraints = schema
                        .constraint_defs()
                        .map(|(c, _)| DenialIdx::Constraint(c));
                    let checks = schema.check_defs().map(|(c, _)| DenialIdx::Check(c));
                    for d in constraints.chain(checks) {
                        if h.reads_denial(self, d)? {
                            set.insert(d);
                        }
                    }
                }
                Ok::<_, write::Broken>(set)
            })
        };
        let unreadable = |row: &Val| {
            let violated = match codec.decode_val(schema, row) {
                Ok(read) => read.violated(),
                Err(rot) => panic!("a row of `verify` the engine writes reads back: {rot}"),
            };
            let Some(violated) = violated else {
                return false;
            };
            if let Some(rule) = schema.ids().rule_of(violated) {
                return !issuer
                    .holds
                    .as_ref()
                    .is_some_and(|h| h.reads_rule(self, rule));
            }
            let at = schema.ids().denial_of(violated);
            match readable_set() {
                Ok(set) => !at.is_some_and(|c| set.contains(&c)),
                Err(_) => true,
            }
        };
        let refused = found.any_left(unreadable);
        if let Some(Err(b)) = readable.get() {
            return Err(b.clone().into());
        }
        if !refused {
            return Ok(());
        }
        Err(write::Error::Denied(format!(
            "role `{}` lacks `read` on the rows of the `Violation` witnesses of `verify`",
            issuer.role
        )))
    }

    /// Run the `vacuum` of `rel` in the text of `run`: on the calling thread, or on the engine's for
    /// a call that suspends. Returns its rows.
    fn vacuumed(
        &self,
        Running {
            p, grant, asking, ..
        }: Running<'_>,
        rel: RelId,
        bounds: &Bounds,
    ) -> Result<DynRows, write::Error> {
        let rows = |done: &Vacuumed| self.vacuumed_rows(p.schema(), done);
        let waiting = HoldWait::of(bounds);
        match waiting.stop(self.rt.now()).wait {
            OnWait::Suspend(rerun) => self.vacuum_asked(rel, asking, rerun, rows),
            OnWait::Park(_) => {
                let done = self.vacuum(rel, waiting, Charge::Call(grant))?;
                Ok(rows(&done))
            }
        }
    }

    /// Returns the rows of a vacuum that did `done`, one per constructor relation.
    fn vacuumed_rows(&self, schema: &Schema, done: &Vacuumed) -> DynRows {
        let ctors = engine_relation(schema, engine_rel::CONSTRUCTORS);
        let ty = Ty::Record(Fields::new([
            (
                "ctor".into(),
                Ty::Key {
                    rel: RelRef::Declared(ctors),
                    ctors: KeyCtors::All,
                },
            ),
            ("freed".into(), Ty::Base(Base::Text)),
            ("removed".into(), Ty::Base(Base::I64)),
        ]));
        let chunks = done.report.chunks;
        let out = (done.ctors.iter())
            .map(|(id, heap)| {
                Val::record(vec![
                    Val::Int(i64::from(id.get())),
                    Val::text(&format!(
                        "{} pages, {chunks} out-of-line chunks of the relation",
                        heap.removed
                    )),
                    Val::Int(saturated(heap.freed)),
                ])
            })
            .collect();
        rows(schema, ty, out)
    }

    /// Replace the row of constructor `setting` of `catalog::settings` by one holding the
    /// fields of `value`, a term of the text of `run`, in a transaction of its own. Returns the
    /// new row.
    ///
    /// A lease setting first latches every bundle expired under the old values. A setting no part
    /// of the engine reads yet is refused.
    fn set_setting(
        &self,
        Running { tx, p, grant, .. }: Running<'_>,
        setting: u32,
        value: Tm,
        local: &mut Local,
        bounds: Bounds,
        held: &VacuumHold<'_, R>,
    ) -> Result<DynRows, write::Error> {
        let schema = p.schema();
        let codec = Codec::<SettingRow>::new(schema);
        let settings = codec.relation();
        let def = schema.relation(settings).elem_def;
        let given = self.text_of(p, std::slice::from_ref(&value));
        let mut got = self
            .db
            .statements(write::Leave::system(), tx, given, local, bounds.clone())
            .map_err(|f| f.error)?;
        // The value may call a host function, which may write a bundle.
        let writer = self.bundle_writer(&HoldWait::of(&bounds).stop(self.rt.now()), grant)?;
        let record = got
            .pop()
            .map(|o| o.result)
            .ok_or(write::Broken::NoSettingOutcome)?;
        let Ty::Record(names) = p.terms().ty(value) else {
            return Err(write::Broken::SettingNotRecord.into());
        };
        let given: BTreeMap<&str, &Val> = names
            .iter()
            .map(|(n, _)| n.as_str())
            .zip(record.fields()?)
            .collect();
        let fields = codec.setting(setting, Val::Int, |name| {
            given
                .get(name)
                .map(|v| (*v).clone())
                .ok_or_else(|| write::Broken::SettingField(name.to_owned()))
        })?;
        let row = Val::ctor(setting, fields);
        let decoded = match codec.decode_val(schema, &row) {
            Err(Rot::OutOfRange { field, .. }) => {
                let ctor = &schema.ty(def).ctors()[setting as usize].name;
                let ty = names
                    .iter()
                    .find_map(|(n, ty)| (n == field).then_some(ty))
                    .ok_or_else(|| write::Broken::SettingField(field.to_owned()))?;
                let value = print(given[field], &Form::of(schema, ty))
                    .map_err(write::Broken::Unprintable)?;
                return Err(write::Error::Rejected(Rejection::Invalid {
                    detail: format!(
                        "the `{field}` of setting {ctor} is {value}, outside its range"
                    ),
                }));
            }
            decoded => decoded.map_err(write::Rot::Catalog)?,
        };
        if let SettingRow::StreamIdleLimit(l) = decoded
            && l.micros() < LEAST_STREAM_IDLE
        {
            let n = l.micros();
            let detail =
                format!("the `limit` of setting StreamIdleLimit is {n}us, outside its range");
            return Err(write::Error::Rejected(Rejection::Invalid { detail }));
        }
        if Settings::default().set(&decoded) == Effect::NotYet {
            let ctor = &schema.ty(def).ctors()[setting as usize].name;
            return Err(write::Error::Rejected(Rejection::Invalid {
                detail: format!("setting {ctor} does not take effect in this engine yet"),
            }));
        }
        if matches!(
            decoded,
            SettingRow::DefaultLease(_) | SettingRow::LeaseGrace(_)
        ) {
            writer.latch_expired()?;
        }
        let new = [row.clone()].into();
        self.swap_rows(schema, settings, Old::Ctor(setting), new, grant)?;
        let (
            window,
            StatsWindows {
                length: every,
                keep,
            },
        ) = {
            let settings = {
                let mut settings = self.settings.lock(&self.rt);
                settings.set(&decoded);
                *settings
            };
            self.background.configure(&settings);
            settings.keep_rows(&self.db);
            let Sampling { every, keep } = settings.sampling();
            self.activity.waits().configure(every, keep);
            (settings.window, settings.stats())
        };
        self.windows.configure(every, keep);
        held.set_retention(window)?;
        let elem = Ty::Data {
            def,
            args: Vec::new(),
            ctors: None,
        };
        Ok(rows(schema, elem, vec![row]))
    }

    /// Replace the rows `old` names of `rel` by `rows`, in a transaction of its own of the
    /// engine's deployment state, its memory taken from `grant`.
    pub(super) fn swap_rows(
        &self,
        schema: &Committed,
        rel: RelId,
        old: Old,
        rows: BTreeSet<Val>,
        grant: &Arc<exec::Grant>,
    ) -> Result<(), write::Error> {
        let tx = self.db.begin()?;
        match self.swap_rows_in(&tx, grant, schema, rel, old, rows) {
            Ok(()) => {
                let waited = write::Waited::here();
                let mut insert = self.commit_insert(super::TxnId::NONE, None, Some(grant), waited);
                (self.db.commit(tx, write::Recorded::By(&mut insert))).map(drop)
            }
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    /// Replace the rows `old` names of `rel` by `rows` in `tx`, its memory taken from `grant`.
    pub(super) fn swap_rows_in(
        &self,
        tx: &Txn,
        grant: &Arc<exec::Grant>,
        schema: &Committed,
        rel: RelId,
        old: Old,
        rows: BTreeSet<Val>,
    ) -> Result<(), write::Error> {
        let set = Ty::Set(Box::new(Ty::Data {
            def: schema.relation(rel).elem_def,
            args: Vec::new(),
            ctors: None,
        }));
        let mut terms = Terms::default();
        let x = terms.var("row·", set.clone());
        let mut params = vec![(x, Val::set(rows))];
        let gone = match old {
            Old::Ctor(c) => Build::new(schema, &mut terms).rel(rel, Some(CtorSet::from([c]))),
            Old::Rows(vs) => {
                let y = terms.var("old·", set);
                params.push((y, Val::set(vs)));
                Build::new(schema, &mut terms).var(y)
            }
        };
        let mut b = Build::new(schema, &mut terms);
        let del = b.delete(rel, gone);
        let new = b.var(x);
        let ins = b.insert(rel, new);
        let both = b.par(vec![del, ins]);
        let text = Text {
            schema,
            terms: &Arc::new(terms),
            items: Items::new(std::slice::from_ref(&both), RootKind::Adhoc),
            params: &params,
            clock: self.clock(),
            caller: None,
        };
        let ran = self.db.statements(
            write::Leave::system(),
            tx,
            text,
            &mut Local::default(),
            Bounds::here(grant.clone()),
        );
        ran.map(drop).map_err(|f| f.error)
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns the row of `sys::format`, which `finalize upgrade` leaves as it is in a build of
    /// one file format.
    fn finalize_upgrade(&self, schema: &Committed) -> Result<DynRows, write::Error> {
        let row = super::settings::format_row(schema, &self.pager, &self.file)?;
        let def = schema
            .relation(engine_relation(schema, engine_rel::FORMAT))
            .elem_def;
        let elem = Ty::Data {
            def,
            args: Vec::new(),
            ctors: None,
        };
        Ok(rows(schema, elem, vec![row]))
    }

    /// Run command `c` of the text of `run`, over `local`, what its transaction holds outside the
    /// file. Returns its rows.
    pub(super) fn command(
        &self,
        run: Running<'_>,
        c: &Command,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<DynRows, write::Error> {
        let Running { tx, p, safe, .. } = run;
        let schema = p.schema();
        let _running = self.db.running(word(c));
        match c {
            Command::Explain { analyze, target } => {
                let explain = |one: Text<'_>, t: Tm, local: &mut Local| {
                    if *analyze {
                        self.analyzed(tx, one, t, local, bounds.clone())
                    } else {
                        Ok((self.db.explain(tx, one, t, &bounds)?, None))
                    }
                };
                let (mut node, change) = match target {
                    Explained::Statement(t) => {
                        explain(self.text_of(p, std::slice::from_ref(t)), *t, local)?
                    }
                    Explained::Registered {
                        bundle,
                        query,
                        args,
                        ..
                    } => {
                        let name = format!("{}-{}", bundle.family, bundle.version);
                        let shows_all = (p.issuer.as_ref().and_then(|i| i.holds.as_ref()))
                            .is_none_or(|h| h.monitor && h.schema);
                        if !*analyze
                            && shows_all
                            && let Some(s) = self.stored_plan(tx, &name, query)?
                        {
                            let ShownPlan { document, text } = s.shown();
                            return Ok(explained(schema, document, text, None));
                        }
                        let (call, t) =
                            self.call_of(run, bundle, query, args, local, bounds.clone())?;
                        explain(self.text_of(&call, &[t]), t, local)?
                    }
                    Explained::Pinned { bundle, query } => {
                        let what = exec::Error::Unsupported(pinned_explain(bundle, query));
                        return Err(write::Error::Exec(what));
                    }
                };
                if let Some(holds) = p.issuer.as_ref().and_then(|i| i.holds.as_ref()) {
                    node.hide(holds.monitor, holds.schema);
                }
                let (document, text) = (node.document(&[]), node.text());
                Ok(explained(schema, &document, &text, change))
            }
            Command::Vacuum(rel) => self.vacuumed(run, *rel, &bounds),
            Command::Verify(rel) => {
                let found = self.verified(schema, *rel, HoldWait::of(&bounds), safe)?;
                if let Some(issuer) = &p.issuer {
                    self.refuse_witnesses(schema, issuer, &found)?;
                }
                Ok(found)
            }
            Command::Reindex {
                relation,
                index,
                online,
            } => {
                let at = index.map(|_| reindexed(&p.compiled, *relation, *index));
                self.reindex_job(schema, *relation, at.as_deref(), *online)
            }
            Command::SetSetting { setting, value } => {
                let held = self.db.hold_vacuum(HoldWait::of(&bounds))?;
                self.set_setting(run, *setting, *value, local, bounds, &held)
            }
            Command::CancelCall(key) => self.cancel_call(run, *key, local, bounds),
            Command::TerminateSession(key) => {
                let Val::Int(id) = self.value_of(run, *key, local, bounds)? else {
                    return Err(write::Broken::KeyNotInt {
                        relation: "sys::sessions",
                    }
                    .into());
                };
                let stopped = self.activity.terminate(id)?;
                Ok(stopped_calls(schema, stopped))
            }
            Command::Export {
                source,
                path,
                sums_text,
            } => self.export(run, *source, path, *sums_text, local, bounds),
            Command::FinalizeUpgrade => self.finalize_upgrade(schema),
            Command::PrintSchema => Err(write::Broken::Undispatched(word(c)).into()),
            other => Err(write::Error::Exec(exec::Error::Unsupported(format!(
                "`{}`",
                word(other)
            )))),
        }
    }
}

#[cfg(test)]
mod tests {
    use adtb_testkit::fixture::Fixture;

    use super::reindexed;

    const SCHEMA: &str = r"
type User = { id: Key users, name: Text }
relation users : User key id generate sequence
type Identity { id: Key identities, user: Key users }
  = Google { gid: Text }
  | Apple  { sub: Text }
relation identities : Identity key id generate sequence
  unique (user) in Google
  index (user) in Google
  index (user)
  unique (gid) in Google
";

    #[test]
    fn a_clause_two_declared_indexes_match_rebuilds_both() {
        let f = Fixture::new(SCHEMA);
        let r = f.rel("identities");
        assert_eq!(vec![0, 1], reindexed(f.compiled(), r, Some(0)));
        assert_eq!(vec![0, 1], reindexed(f.compiled(), r, Some(1)));
    }

    #[test]
    fn a_clause_over_another_constructor_set_or_other_fields_rebuilds_its_index_alone() {
        let f = Fixture::new(SCHEMA);
        let r = f.rel("identities");
        assert_eq!(vec![2], reindexed(f.compiled(), r, Some(2)));
        assert_eq!(vec![3], reindexed(f.compiled(), r, Some(3)));
    }

    #[test]
    fn reindex_of_a_relation_rebuilds_every_index() {
        let f = Fixture::new(SCHEMA);
        let r = f.rel("identities");
        assert_eq!(vec![0, 1, 2, 3], reindexed(f.compiled(), r, None));
    }
}

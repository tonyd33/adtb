use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ast::{AdhocItem, Command as AstCommand, Ident, QName};
use adtb_lang::capability::RootKind;
use adtb_lang::check::{AdhocCommand, Bundles, Command, Compiled, Explained, Ref, check_adhoc_in};
use adtb_lang::kernel::{Const, Kind, Node, Terms, Tm, Var, VarInfo};
use adtb_lang::limit::{self, Account, Purse, Spent};
use adtb_lang::norm::{AdhocParts, NormalProgram};
use adtb_lang::parse::{self, Options, parse_adhoc};
use adtb_lang::permission::{self, ReadNeeds, Requirements};
use adtb_lang::reads;
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::schema::{Schema, Scope};
use adtb_lang::span::{Diag, Span};
use adtb_lang::textual::Form;
use adtb_lang::types::{FnId, KeyCtors, RelId, RelRef, Ty};

use crate::catalog::{Depths, too_deep};
use crate::exec::Val;
use crate::write::{self, Items, Outcome, Text};

use super::TEXT_BYTES;
use super::arrow::ArrowField;
use super::bundle::{Header, HeldText};
use super::cause::Broken;
use super::command::{self, Within};
use super::error::Error;
use super::error_value::unwired;
use super::registered::{Over, Past};
use super::server::{CallOrigin, Holds, not_run};
use super::stated::{self, Placing};
use super::wire::{Unencoded, Unwired};

/// The rows one item of ad hoc text returned, with their type.
#[derive(Debug)]
pub struct DynRows {
    ty: Ty,
    form: Form,
    wire: Option<adtb_wire::wire::Type>,
    ordered: bool,
    rows: std::vec::IntoIter<Val>,
}

impl DynRows {
    /// Returns the rows left to read.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn left(&self) -> &[Val] {
        self.rows.as_slice()
    }

    /// Returns whether a row left to read satisfies `p`.
    pub(super) fn any_left(&self, p: impl Fn(&Val) -> bool) -> bool {
        self.rows.as_slice().iter().any(p)
    }

    /// Returns the type of each row.
    pub fn ty(&self) -> &Ty {
        &self.ty
    }

    /// Returns the form the textual syntax prints each row at.
    pub fn form(&self) -> &Form {
        &self.form
    }

    /// Returns whether the rows come in the order of an `order by`; otherwise they come in no
    /// stated order.
    pub fn ordered(&self) -> bool {
        self.ordered
    }

    /// Returns the body of the wire's ResultType message describing the rows.
    ///
    /// Fail with an internal error naming why when their type has no wire encoding.
    pub fn result_type(&self) -> Result<Vec<u8>, Error> {
        super::wire::result_type_body(&self.ty, self.wire.clone(), self.ordered)
    }

    /// Returns the columns of the rows, read at `schema`, as the wire's Arrow format maps their
    /// type, failing as a call returning them as Arrow batches fails.
    pub fn arrow(&self, schema: &Schema) -> Result<Vec<ArrowField>, Error> {
        Ok(super::arrow::layout(schema, &self.ty)?.mapped().to_vec())
    }

    /// Returns the wire type of each row, `None` for a type that has none.
    pub(super) fn wire(&self) -> Option<&adtb_wire::wire::Type> {
        self.wire.as_ref()
    }

    /// Returns these rows with `wire` the wire type of each.
    ///
    /// Preconditions: each row has a value of `wire`.
    pub(super) fn wired(self, wire: adtb_wire::wire::Type) -> DynRows {
        DynRows {
            wire: Some(wire),
            ..self
        }
    }

    /// Returns these rows, in the order of an `order by` when `ordered`.
    pub(super) fn delivered(self, ordered: bool) -> DynRows {
        DynRows { ordered, ..self }
    }

    /// Returns the wire encoding of each row left to read, each a value of the rows' type at
    /// `schema`.
    ///
    /// Fail with an internal error naming the type when a row has no wire encoding.
    pub(super) fn encoded(&self, schema: &Schema) -> Result<Vec<Vec<u8>>, Error> {
        let unwired = |why| Error::rejected(unwired(Unwired::Result(self.ty.clone()), why));
        let w = self
            .wire
            .as_ref()
            .ok_or_else(|| unwired(Unencoded::NoType))?;
        (self.rows.as_slice().iter())
            .map(|v| {
                let value = super::wire::to_wire(schema, &self.ty, w, v)
                    .ok_or_else(|| unwired(Unencoded::NotOfType))?;
                let mut out = adtb_wire::wire::Writer::new();
                adtb_wire::wire::encode(w, &value, &mut out)
                    .map_err(|e| unwired(Unencoded::Wire(e)))?;
                Ok(out.into_bytes())
            })
            .collect()
    }
}

impl Iterator for DynRows {
    type Item = Result<Val, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(Ok)
    }
}

/// The normal forms of a text's items, the kind of root they and its commands were normalised
/// as, and the requirements of what each item and each term of a command of ad hoc text reads by
/// inspection as checked, or why they have none; none for a call of a registered callable.
pub(super) struct Normal {
    items: Vec<Tm>,
    kind: RootKind,
    reads: Option<Vec<ReadNeeds>>,
}

impl Normal {
    /// Returns the normal form `body` of a call of a registered callable of a registration with
    /// `header`.
    pub(super) fn call(body: Tm, header: Option<&Header>) -> Normal {
        Normal {
            items: vec![body],
            kind: super::registered::root_kind(header),
            reads: None,
        }
    }
}

/// Ad hoc text checked and normalised against one schema, its parameters bound.
pub(super) struct Prepared {
    /// The schema checked against, extended with the temp relations the text declares, with the
    /// program of its functions.
    pub compiled: Compiled,
    pub terms: Arc<Terms>,
    pub items: Normal,
    pub commands: Vec<AdhocCommand>,
    pub params: Vec<(Var, Val)>,
    /// The functions the text names.
    pub functions: BTreeSet<FnId>,
    /// The principal the text runs for.
    pub caller: Val,
    /// Whether an item writes.
    pub writes: bool,
    /// The least `retry n` a `transact` block of the text states.
    pub retry: Option<u64>,
    /// Whether a `transact` block of the text is `read_only deferrable`.
    pub deferrable: bool,
    /// The role session the text runs for, unless it runs with every privilege.
    pub issuer: Option<Issuer>,
    /// The bundle whose owner's rights a role's call of the text runs with.
    pub definer: Option<String>,
    /// The row of `catalog::registered` and fingerprint a registered call is counted under.
    registered: Option<(Option<i64>, [u8; 8])>,
    /// What the calls of this call's key did, from its admission on.
    tally: Option<Arc<write::QueryTally>>,
    /// The normal program of each earlier version a read of the past in the text was typed at.
    pasts: Vec<(u64, Arc<NormalProgram>)>,
    /// Whether it is ad hoc text, which plans, or a registered call, which runs what its
    /// callable holds.
    origin: write::Origin,
    /// What the `Commit` row of its commit names as its origin.
    pub audit: CallOrigin,
    /// What checking the text left of its allowance, which each run of it plans under.
    rest: Purse,
}

/// Why ad hoc items do not run.
pub(super) enum TextError {
    /// The checker refused them, in terms of what the schema holds.
    Checker(Error),
    Other(Error),
}

/// New text parsed, which lends what it states only to a pass its allowance pays for.
pub(super) struct New<T> {
    parsed: Result<T, Vec<Diag>>,
    purse: Purse,
}

impl<T> New<T> {
    /// Return what `pass` makes of the parsed text, charged to it, or the diagnostics of a text
    /// that does not parse.
    pub(super) fn pay<U>(&self, pass: impl FnOnce(&T) -> U) -> Result<U, &[Diag]> {
        let parsed = self.parsed.as_ref().map_err(Vec::as_slice)?;
        Ok(self.purse.pay(|| pass(parsed)))
    }

    /// Return what `pass` makes of the parsed text as [`New::pay`] does, charged to it for what
    /// that costs more than `held`, the same pass over what the database held before the text.
    ///
    /// Preconditions: `pass` gives the same each time it runs.
    pub(super) fn pay_beyond<U>(
        self,
        held: impl FnOnce(),
        pass: impl Fn(&T) -> U,
    ) -> Result<U, Vec<Diag>> {
        let parsed = self.parsed?;
        Ok(Account::of_new(self.purse).pay(held, || pass(&parsed)))
    }

    /// Returns the account every pass over what the text states and the database holds pays from.
    pub(super) fn into_account<'a>(self) -> Account<'a> {
        Account::of_new(self.purse)
    }

    pub(super) fn into_payer(self) -> Payer {
        Payer(Some(self.purse))
    }
}

/// What pays for compiling a text: the allowance of a new one, or nothing for one the database
/// holds.
#[derive(Debug)]
pub(super) struct Payer(Option<Purse>);

/// A text lent to a pass that compiles it, while what pays for the text pays.
#[derive(Debug)]
pub(super) struct Paid<'t, T>(&'t T);

impl<T> std::ops::Deref for Paid<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
    }
}

impl Payer {
    /// Returns what pays for the text `Stored` found held: nothing.
    pub(super) fn held(_: &HeldText) -> Payer {
        Payer(None)
    }

    pub(super) fn is_new(&self) -> bool {
        self.0.is_some()
    }

    /// Returns the refusal of a new text once a pass spent past what was left, `None` before.
    pub(super) fn spent(&self) -> Option<Spent> {
        self.0.as_ref().and_then(Purse::spent)
    }

    /// Returns the whole allowance of `text`, which the database holds, to bound a pass over it
    /// that nothing pays for.
    pub(super) fn again(text: &str) -> Payer {
        Payer(Some(allowed(limit::tokens(text))))
    }

    /// Return what `pass` makes of `text`, charged to it.
    pub(super) fn pay<T, U>(&self, text: &T, pass: impl FnOnce(Paid<'_, T>) -> U) -> U {
        match &self.0 {
            Some(purse) => purse.pay(|| pass(Paid(text))),
            None => pass(Paid(text)),
        }
    }

    /// Returns what pays for a run of the text that may run again, holding what this one does.
    pub(super) fn for_a_run(&self) -> Payer {
        Payer(self.0.as_ref().map(Purse::for_a_run))
    }
}

/// Returns the allowance of a text of `tokens` tokens.
fn allowed(tokens: usize) -> Purse {
    Purse::of_tokens(tokens)
}

/// Returns new text `text` parsed by `parse`, with the allowance of the tokens of `text` and of
/// `with`.
///
/// Fail, before parsing it, when `text` is longer than [`TEXT_BYTES`].
pub(super) fn parse_new<'w, T>(
    text: &str,
    with: impl Iterator<Item = &'w str>,
    parse: fn(&str, Options) -> parse::Parsed<T>,
) -> Result<New<T>, String> {
    if text.len() > TEXT_BYTES {
        return Err(format!(
            "the text is longer than this build's {TEXT_BYTES} bytes"
        ));
    }
    let parsed = parse(text, Options::default());
    let tokens = parsed.tokens() + with.map(limit::tokens).sum::<usize>();
    Ok(New {
        parsed: parsed.ok(),
        purse: allowed(tokens),
    })
}

/// Ad hoc text, the items parsed from it and its allowance.
pub(super) struct Parsed<'a> {
    text: &'a str,
    items: Vec<AdhocItem>,
    purse: Purse,
}

impl<'a> Parsed<'a> {
    /// Returns the command `verify` over the relation `relation` names, or over the whole
    /// database when it is `None`, with `text` its text. `relation` is one name, qualified by
    /// a module before its first `::`, and never read as text of the language.
    ///
    /// Precondition: `text` is `verify` alone, or `verify ` followed by `relation`.
    pub(super) fn verifying(text: &'a str, relation: Option<&str>) -> Parsed<'a> {
        const AT: usize = "verify ".len();
        let name = |text: &str, at: usize| Ident {
            text: text.to_owned(),
            span: Span::new(at, at + text.len()),
        };
        let target = relation.map(|r| match r.split_once("::") {
            Some((module, rest)) => QName {
                module: Some(name(module, AT)),
                name: name(rest, AT + module.len() + 2),
            },
            None => QName {
                module: None,
                name: name(r, AT),
            },
        });
        Parsed {
            text,
            items: vec![AdhocItem::Command(
                AstCommand::Verify(target),
                Span::new(0, text.len()),
            )],
            purse: Purse::none(),
        }
    }
}

impl Parsed<'_> {
    pub(super) fn items(&self) -> &[AdhocItem] {
        &self.items
    }

    /// Remove and return the items, leaving text that runs nothing.
    pub(super) fn take_items(&mut self) -> Vec<AdhocItem> {
        std::mem::take(&mut self.items)
    }
}

/// The role a text was admitted for, the session sending it and what the role holds.
#[derive(Clone, Debug)]
pub(super) struct Issuer {
    pub role: String,
    /// The session sending the text.
    pub session: u64,
    /// What the role held when the text was last checked.
    pub holds: Option<Holds>,
}

impl Prepared {
    /// Returns `text` checked against the schema of `over`, each free name typed and bound by
    /// `params`, run for `caller`, refusing a version it states with another hash than `over`
    /// gives.
    pub(super) fn new(
        over: &Over<'_>,
        bundles: &Bundles,
        text: &str,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, Error> {
        let parsed = Self::parsed(text)?;
        Self::of_items(over, bundles, &parsed, params, caller)
    }

    /// Returns the items of new text `text`, reading no schema, as [`parse_new`] parses it.
    pub(super) fn parsed(text: &str) -> Result<Parsed<'_>, Error> {
        let New { parsed, purse } =
            parse_new(text, std::iter::empty(), parse_adhoc).map_err(Error::invalid)?;
        let items = parsed.map_err(|ds| Error::invalid(messages(&ds)))?;
        Ok(Parsed { text, items, purse })
    }

    /// Returns `parsed` checked as [`Prepared::new`] checks its text.
    pub(super) fn of_items(
        over: &Over<'_>,
        bundles: &Bundles,
        parsed: &Parsed<'_>,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, Error> {
        Self::naming(over, None, bundles, parsed, params, caller).map_err(|e| match e {
            TextError::Checker(e) | TextError::Other(e) => e,
        })
    }

    /// Returns `parsed` checked as [`Prepared::of_items`] does, its names finding only what
    /// `scope` holds when given. The text pays for it.
    pub(super) fn naming(
        over: &Over<'_>,
        scope: Option<&Scope>,
        bundles: &Bundles,
        parsed: &Parsed<'_>,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, TextError> {
        let checked = || Self::checked(over, scope, bundles, parsed, params, caller);
        let checked = parsed.purse.pay(checked)?;
        let rest = parsed.purse.for_a_run();
        Ok(Prepared {
            origin: write::Origin::AdHoc(rest.for_a_run()),
            rest,
            ..checked
        })
    }

    fn checked(
        over: &Over<'_>,
        scope: Option<&Scope>,
        bundles: &Bundles,
        parsed: &Parsed<'_>,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, TextError> {
        let (compiled, hash) = (over.compiled, over.hash());
        let items = parsed.items();
        let types = typed(compiled, items, params)?;
        let mut named = Vec::new();
        let past = Past::new(over, None, RootKind::Adhoc).scoped(scope);
        let checked = check_adhoc_in(
            compiled,
            scope,
            &past,
            items,
            &types,
            bundles,
            Some(&mut named),
        );
        if let Some(fault) = past.fault() {
            return Err(TextError::Other(fault));
        }
        let (adhoc, normal) = checked.map_err(|d| TextError::Checker(Error::diagnostics(d)))?;
        let functions = named
            .into_iter()
            .filter_map(|(_, r)| match r {
                Ref::Function(f) => Some(f),
                _ => None,
            })
            .collect();
        stated::held(normal.terms(), hash, Placing::Stated(parsed.text))
            .map_err(TextError::Checker)?;
        let bound = params
            .iter()
            .filter_map(|(n, _, v)| normal.params().get(*n).map(|x| (*x, v.clone())))
            .collect();
        let mut writes = false;
        let mut retry: Option<u64> = None;
        let mut deferrable = false;
        for c in normal.commands() {
            command::runs(&c.command).map_err(TextError::Other)?;
            writes |= analyzes_a_write(normal.terms(), &c.command);
        }
        for t in normal.items() {
            writes |= normal.terms().writes(*t);
            if let Kind::Transact(_, o) = normal.terms().kind(*t) {
                if let Some(n) = o.retry {
                    retry = Some(retry.map_or(n, |r| r.min(n)));
                }
                deferrable |= o.deferrable;
            }
        }
        if writes {
            for c in normal.commands() {
                command::refused_within(&c.command, Within::WritingText)
                    .map_err(TextError::Other)?;
            }
        }
        let AdhocParts {
            terms,
            items,
            commands,
            ..
        } = normal.into_parts();
        let text = compiled.of_text(&adhoc);
        let schema: &Schema = text.shared_schema();
        let mut depths = Depths::default();
        if let Some(why) =
            (items.iter()).find_map(|t| deep_result(schema, terms.ty(*t), &mut depths))
        {
            return Err(TextError::Checker(Error::invalid(why)));
        }
        let mut reads: Vec<_> = adhoc
            .sources()
            .into_iter()
            .map(|src| reads::of(&text, src).map(|r| permission::reads(schema, &r)))
            .collect::<Result<_, _>>()
            .map_err(|s| TextError::Checker(Error::invalid(s.to_string())))?;
        reads.extend(past.needs(&terms).map_err(TextError::Other)?);
        Ok(Prepared {
            compiled: text,
            terms: Arc::new(terms),
            items: Normal {
                items,
                kind: adhoc.kind(),
                reads: Some(reads),
            },
            commands,
            params: bound,
            functions,
            caller,
            writes,
            retry,
            deferrable,
            issuer: None,
            definer: None,
            registered: None,
            tally: None,
            pasts: past.programs(),
            origin: write::Origin::AdHoc(Purse::none()),
            audit: CallOrigin::AdHoc(*blake3::hash(parsed.text.as_bytes()).as_bytes()),
            rest: Purse::none(),
        })
    }

    /// Returns the body `items` of a registered query or transaction over `compiled` and
    /// `terms`, each variable of `params` bound, run for `caller`; `writes`, `retry` and `audit`
    /// as the fields of [`Prepared`] state them.
    pub(super) fn called(
        compiled: Compiled,
        terms: Arc<Terms>,
        items: Normal,
        params: Vec<(Var, Val)>,
        caller: Val,
        writes: bool,
        retry: Option<u64>,
        audit: CallOrigin,
    ) -> Prepared {
        Prepared {
            compiled,
            terms,
            items,
            commands: Vec::new(),
            params,
            functions: BTreeSet::new(),
            caller,
            writes,
            retry,
            deferrable: false,
            issuer: None,
            definer: None,
            registered: None,
            tally: None,
            pasts: Vec::new(),
            origin: write::Origin::AdHoc(Purse::none()),
            audit,
            rest: Purse::none(),
        }
    }

    /// Returns the failure `e` of running the text as its role is told it: a plan past the
    /// allowance is no fact a role that does not read the schema learns.
    pub(super) fn told(&self, e: write::Error) -> write::Error {
        match (&e, &self.issuer) {
            (write::Error::Spent(_), Some(Issuer { role, holds, .. }))
                if holds.as_ref().is_some_and(|h| !h.schema) =>
            {
                write::Error::Denied(not_run(role))
            }
            _ => e,
        }
    }

    /// Give the plans of the run that begins what checking the text left. A call that runs again
    /// plans under the same rest each time, so a rerun is refused only where its first run would
    /// be.
    pub(super) fn refill(&self) {
        if let write::Origin::AdHoc(purse) = &self.origin {
            purse.refill(&self.rest);
        }
    }

    /// Returns this call of registered call `query`, whose body has fingerprint `fingerprint`,
    /// running `runs` in place of planning.
    pub(super) fn registered(
        self,
        query: Option<i64>,
        fingerprint: [u8; 8],
        runs: write::Runs,
    ) -> Prepared {
        Prepared {
            registered: Some((query, fingerprint)),
            origin: write::Origin::Registered(runs),
            ..self
        }
    }

    /// Returns this call running `runs` in place of planning.
    pub(super) fn running(self, runs: write::Runs) -> Prepared {
        Prepared {
            origin: write::Origin::Registered(runs),
            ..self
        }
    }

    /// Returns the row of `catalog::plans` whose programs the call runs, `None` when it runs
    /// none.
    pub(super) fn plan(&self) -> Option<i64> {
        self.origin.plan()
    }

    /// Returns this call counted in `tally`.
    pub(super) fn counting(self, tally: Arc<write::QueryTally>) -> Prepared {
        Prepared {
            tally: Some(tally),
            ..self
        }
    }

    /// Returns what the calls of this call's key did, `None` before it is admitted.
    pub(super) fn tally(&self) -> Option<&Arc<write::QueryTally>> {
        self.tally.as_ref()
    }

    /// Returns the row of `catalog::registered` of the call and its fingerprint: a registered
    /// call's as its statistics count it, else one over the fingerprint of each item.
    pub(super) fn fingerprint(&self) -> (Option<i64>, [u8; 8]) {
        use std::hash::{Hash, Hasher};
        if let Some(key) = self.registered {
            return key;
        }
        let mut h = std::hash::DefaultHasher::new();
        for t in self.items() {
            self.terms.fingerprint(*t).hash(&mut h);
        }
        (None, h.finish().to_be_bytes())
    }

    /// Returns the functions the text names.
    pub(super) fn functions(&self) -> &BTreeSet<FnId> {
        &self.functions
    }

    /// Returns its items as the statements of one call at `clock`.
    pub(super) fn text(&self, clock: i64) -> Text<'_> {
        Text {
            schema: self.schema(),
            terms: self.terms(),
            items: self.roots(),
            params: self.params(),
            clock,
            caller: Some(self.caller()),
        }
    }

    /// Returns the schema the text's terms name declarations of.
    pub(super) fn schema(&self) -> &Arc<CommittedSchema> {
        self.compiled.shared_schema()
    }

    pub(super) fn terms(&self) -> &Arc<Terms> {
        &self.terms
    }

    pub(super) fn items(&self) -> &[Tm] {
        &self.items.items
    }

    /// Returns whether item `t` delivers its result in the order of an `order by`.
    pub(super) fn ordered(&self, t: Tm) -> bool {
        self.terms.kind(t).is_present()
    }

    /// Returns the type of the rows of each result [`Prepared::results`] forms, and whether they
    /// come in the order of an `order by`, for a text that runs no command.
    pub(super) fn result_types(&self) -> Vec<(Ty, bool)> {
        (self.items().iter())
            .filter_map(|&t| {
                let ty = self.terms.ty(t);
                let set = matches!(ty, Ty::Set(_) | Ty::NonEmpty(_));
                described(ty).map(|elem| (elem.clone(), set && self.ordered(t)))
            })
            .collect()
    }

    /// Returns the requirements of what the items of ad hoc text and the terms of its commands
    /// read and write.
    ///
    /// Fail with `InvalidKernel` for a call of a registered callable, whose requirements its
    /// registration judges, and for a write whose normal form breaks what the charge of writes
    /// reads of it.
    pub(super) fn needs(&self) -> Result<Requirements, permission::Error> {
        let Some(reads) = &self.items.reads else {
            return Err(permission::Error::InvalidKernel(
                "a call of a registered callable carries no requirements",
            ));
        };
        let roots = self
            .items()
            .iter()
            .copied()
            .chain(self.commands.iter().flat_map(|c| c.command.terms()));
        permission::needs(self.schema(), &self.terms, roots, reads.iter().cloned())
    }

    pub(super) fn roots(&self) -> Items<'_> {
        Items::new(&self.items.items, self.items.kind)
            .with_pasts(crate::plan::Pasts::new(&self.pasts))
            .of(&self.origin)
    }

    /// Returns this call with `pasts` the normal program of each earlier version a read of the
    /// past in it was typed at.
    pub(super) fn with_pasts(self, pasts: &[(u64, Arc<NormalProgram>)]) -> Prepared {
        Prepared {
            pasts: pasts.to_vec(),
            ..self
        }
    }

    pub(super) fn commands(&self) -> &[AdhocCommand] {
        &self.commands
    }

    /// Returns whether it does nothing but stop calls and sessions it names by value.
    pub(super) fn only_stops(&self) -> bool {
        let stops = |c: &AdhocCommand| {
            matches!(c.command, Command::CancelCall(k) | Command::TerminateSession(k)
                if !self.terms.any(k, |k| !k.is_given()))
        };
        let schema = self.schema();
        let last = RelId(schema.relations.len() as u32 - 1);
        schema.temp_id(last).is_none()
            && self.items().is_empty()
            && !self.commands.is_empty()
            && self.commands.iter().all(stops)
    }

    pub(super) fn params(&self) -> &[(Var, Val)] {
        &self.params
    }

    pub(super) fn caller(&self) -> &Val {
        &self.caller
    }

    /// Returns the bytes the text's terms, their text literals and bound parameters hold.
    pub(super) fn bytes(&self) -> usize {
        let literals: usize = self
            .terms
            .iter()
            .map(|n| match n.kind.as_const() {
                Some(Const::Text(t)) => t.len(),
                _ => 0,
            })
            .sum();
        self.terms.len() * size_of::<Node>()
            + self.terms.var_count() * size_of::<VarInfo>()
            + literals
            + self.params.iter().map(|(_, v)| v.size()).sum::<usize>()
    }

    /// Returns the rows of each item of `outcomes`, one outcome per item, that yields a result,
    /// each of `commands`, by the number of items before it, at its place among them.
    pub(super) fn results(
        &self,
        schema: &Schema,
        outcomes: Vec<Outcome>,
        commands: Vec<(usize, DynRows)>,
    ) -> Result<Vec<DynRows>, Error> {
        let mut out = Vec::new();
        let mut commands = commands.into_iter().peekable();
        for (i, (t, o)) in self.items().iter().zip(outcomes).enumerate() {
            while let Some((_, rows)) = commands.next_if(|(at, _)| *at <= i) {
                out.push(rows);
            }
            let ty = self.terms.ty(*t);
            match (ty, described(ty)) {
                (_, None) => {}
                (Ty::Set(_) | Ty::NonEmpty(_), Some(elem)) => {
                    let elements =
                        write::elements(o.result).map_err(|b| Error::internal(Broken::Write(b)))?;
                    out.push(rows(schema, elem.clone(), elements).delivered(self.ordered(*t)));
                }
                (_, Some(ty)) => out.push(rows(schema, ty.clone(), vec![o.result])),
            }
        }
        out.extend(commands.map(|(_, rows)| rows));
        if let Some(t) = &self.tally {
            t.returned(out.iter().map(|r| r.rows.len()).sum());
        }
        Ok(out)
    }
}

/// Returns the type the wire describes of a result of type `ty`: a set's element type, none for
/// a change or `()`, else `ty`.
fn described(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Change | Ty::Unit => None,
        Ty::Record(fs) if fs.is_empty() => None,
        Ty::Set(elem) | Ty::NonEmpty(elem) => Some(elem),
        t => Some(t),
    }
}

/// Returns the refusal of a result of type `ty` at `schema` whose wire descriptor nests deeper
/// than the wire codec's limit.
pub(super) fn deep_result(schema: &Schema, ty: &Ty, depths: &mut Depths) -> Option<String> {
    let ty = described(ty)?;
    let what = format!("a result of type `{}`", schema.show_ty_qualified(ty));
    too_deep(schema, &what, ty, depths)
}

/// Returns `rows`, each a value of `ty`, in no stated order.
pub(super) fn rows(schema: &Schema, ty: Ty, rows: Vec<Val>) -> DynRows {
    DynRows {
        form: Form::of(schema, &ty),
        wire: super::wire::result_type(schema, &ty),
        ty,
        ordered: false,
        rows: rows.into_iter(),
    }
}

pub(super) fn messages(ds: &[Diag]) -> String {
    ds.iter()
        .map(|d| d.message.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns whether `set` selects constructors among `count`, each once, in order.
fn selects(set: Option<&[u32]>, count: usize) -> bool {
    set.is_none_or(|s| {
        !s.is_empty()
            && s.windows(2).all(|w| w[0] < w[1])
            && s.iter().all(|c| (*c as usize) < count)
    })
}

/// Returns whether every declaration and constructor `ty` names is one of `schema`, and it is a
/// value's type.
pub(super) fn declared(schema: &Schema, ty: &Ty) -> bool {
    match ty {
        Ty::Base(_) | Ty::Unit => true,
        Ty::Data { def, args, ctors } => {
            (def.0 as usize) < schema.types.len()
                && args.len() == schema.ty(*def).params.len()
                && selects(ctors.as_deref(), schema.ty(*def).ctors().len())
                && args.iter().all(|t| declared(schema, t))
        }
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => {
            (rel.0 as usize) < schema.relations.len()
                && match ctors {
                    KeyCtors::All => true,
                    KeyCtors::Late(_) => false,
                    KeyCtors::Only(cs) => selects(
                        Some(cs),
                        schema.ty(schema.relation(*rel).elem_def).ctors().len(),
                    ),
                }
        }
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => declared(schema, t),
        Ty::Group(k, t) => declared(schema, k) && declared(schema, t),
        Ty::Record(fields) => fields.iter().all(|(_, t)| declared(schema, t)),
        Ty::Sum { ctors, sel } => {
            selects(sel.as_deref(), ctors.len())
                && ctors
                    .iter()
                    .all(|(_, fields)| fields.iter().all(|(_, t)| declared(schema, t)))
        }
        Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Param(_)
        | Ty::Fn(..)
        | Ty::Change
        | Ty::Open(_) => false,
    }
}

/// Returns whether `c` is an `explain analyze` of a write, whose run writes.
fn analyzes_a_write(terms: &Terms, c: &Command) -> bool {
    match c {
        Command::Explain {
            analyze: true,
            target: Explained::Statement(t),
        } => terms.writes(*t),
        Command::Explain {
            analyze: true,
            target: Explained::Registered { writes, .. },
        } => *writes,
        _ => false,
    }
}

/// Returns the type of each parameter of `params` by its name.
///
/// Refuse an item of `items` that does not run as ad hoc text in process and a parameter whose
/// type `compiled` does not declare.
fn typed(
    compiled: &Compiled,
    items: &[AdhocItem],
    params: &[(&str, Ty, Val)],
) -> Result<BTreeMap<String, Ty>, TextError> {
    if items.iter().any(|i| {
        !matches!(
            i,
            AdhocItem::Expr(_)
                | AdhocItem::Write(_)
                | AdhocItem::Transact(_)
                | AdhocItem::Temp(_)
                | AdhocItem::Command(..)
        )
    }) {
        return Err(TextError::Other(Error::invalid(
            "only queries, writes, transact blocks, temp relations and commands, or one \
             statement of roles or peer mappings alone, run as ad hoc text in process",
        )));
    }
    if let Some((name, ..)) = params
        .iter()
        .find(|(_, ty, _)| !declared(compiled.committed(), ty))
    {
        return Err(TextError::Other(Error::invalid(format!(
            "parameter `{name}` has no type of the schema"
        ))));
    }
    Ok(params
        .iter()
        .map(|(n, ty, _)| ((*n).to_owned(), ty.clone()))
        .collect())
}

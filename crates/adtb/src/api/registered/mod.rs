//! Registered queries and transactions: checked and normalised when the database opens, called
//! by ordinal with arguments, each for the principal of its call.

use crate::key::hex_digits;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use std::time::SystemTime;

use adtb_lang::ast::{BundleFile, BundleItem, Import, OperatorKind};
use adtb_lang::capability::RootKind;
use adtb_lang::check::{Bundles, Compiled};
use adtb_lang::evolve::{DeployedGrant, Ids, LogGrant, Source};
use adtb_lang::kernel::{Terms, Tm, Var};
use adtb_lang::limit::{Account, Spent};
use adtb_lang::norm::{NormalProgram, NormalQuery, QueryParts};
use adtb_lang::parse::{Options, parse_bundle, parse_bundle_body, parse_migration};
use adtb_lang::permission::{self, EffectiveGrants, Mode, ReadNeeds, Requirement, Requirements};
use adtb_lang::reads::ReadSet;
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::schema::Schema;
use adtb_lang::signature;
use adtb_lang::span::{Diag, Span};
use adtb_lang::translate::{
    HostConflict, Pinned, Refused, Untranslatable, held_other_code, host_conflict, operator_text,
};
use adtb_lang::types::Ty;

use crate::catalog::{self, Catalog};
use crate::exec::{Caller, Priority, Val};
use crate::runtime::Runtime;

use super::admitted::{Authority, CALL_BYTES, Queued};
use super::arrow::{self, ArrowStream};
use super::bundle::{self, CallRow, Callable, EDITION, Header, HeldText, Passed, Stored};
use super::carried::RunsAt;
use super::cause::{Broken, internal};
use super::entered::{Entered, Enters, Handle, WeakHandle};
use super::error::{Error, RejectReason};
use super::pinned;
use super::reads::Reads;
use super::server::CallOrigin;
use super::server::{holds_monitor, monitored};
use super::settings::Settings;
use super::stated::{self, Hashes, PinSites, Placing};
use super::stop::Stops;
use super::text::{DynRows, Normal, Prepared, rows};
use super::text::{Paid, Payer, messages, parse_new};
use super::txn::{AdHocTransaction, Committed, Evaluated, TxnCallOptions};
use super::{CallOptions, Database, Engine, OWNER_ID, OpenError, TxnId};

mod check;
mod past;
pub(super) use past::Past;
mod plans;
mod readers;
pub(super) use check::catalog_error;
pub(super) use plans::{Owed, ShownPlan};
pub(super) use readers::live as live_readers;

use check::{checked, stale};

/// The queries, transactions and imported schema functions one unit registers: a bundle file
/// with its header, or the imports and items of one without.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    name: String,
    text: String,
    header: Option<(Header, PinSites)>,
}

impl Registration {
    /// Returns the registration `name` of `text`, the imports and items of a bundle file with no
    /// header, checked at the version open leaves the file at.
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Registration {
        Registration {
            name: name.into(),
            text: text.into(),
            header: None,
        }
    }

    /// Returns the registration of the bundle file `text`, named by its header and checked at
    /// the version it pins.
    ///
    /// Fail with `Invalid` when `text` does not parse as a bundle file, and when its header
    /// states a clause this engine does not run.
    pub fn bundle(text: impl Into<String>) -> Result<Registration, Error> {
        let text = text.into();
        let new = parse_new(&text, std::iter::empty(), parse_bundle).map_err(Error::invalid)?;
        new.pay(|file| Registration::of(file, &text))
            .unwrap_or_else(|ds| Err(Error::invalid(messages(ds))))
    }

    /// Returns the registration of the stored bundle file `text`, of any length.
    pub(super) fn stored(text: String) -> Result<Registration, Error> {
        let file = parse_bundle(&text, Options::default()).ok();
        Registration::of(&file.map_err(|ds| Error::invalid(messages(&ds)))?, &text)
    }

    /// Returns the registration of the bundle file `text`, parsed as `file`.
    fn of(file: &BundleFile, text: &str) -> Result<Registration, Error> {
        let header = Header::of(&file.header, text)?;
        Ok(Registration {
            name: header.name.clone(),
            text: text.to_owned(),
            header: Some((header, PinSites::of(&file.header))),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn header(&self) -> Option<&Header> {
        self.header.as_ref().map(|(h, _)| h)
    }

    /// Returns the imports and items of the registration's text.
    fn body(r: &Paid<'_, Registration>) -> Result<(Vec<Import>, Vec<BundleItem>), Error> {
        let failed = |ds: Vec<Diag>| Error::invalid(messages(&ds));
        if r.header.is_some() {
            let file = parse_bundle(&r.text, Options::default())
                .ok()
                .map_err(failed)?;
            Ok((file.imports, file.items))
        } else {
            parse_bundle_body(&r.text, Options::default())
                .ok()
                .map_err(failed)
        }
    }
}

/// What a call of a registered query, transaction or function returned outside an interactive
/// transaction.
#[derive(Debug)]
pub enum Called {
    /// The elements of a set-valued result, else the one value, with the snapshot it read.
    Rows(Evaluated<DynRows>),
    /// The one result of a registered transaction, with its commit position.
    Committed(Committed<DynRows>),
}

/// What a call inside an interactive transaction returned.
#[derive(Debug)]
pub enum InTxn {
    /// The elements of a set-valued result, else the one value, with the transaction's snapshot.
    Rows(Evaluated<DynRows>),
    /// The one result of a registered transaction, committed with the transaction.
    Pending(DynRows),
}

/// One callable of a registration, normalised at the schema version it was registered at.
#[derive(Debug)]
struct Entry {
    name: String,
    kind: Callable,
    terms: Arc<Terms>,
    /// The text `terms` were checked from.
    source: EntryText,
    body: Tm,
    /// The variable each argument binds, in parameter order; `None` for an argument the body
    /// does not read.
    params: Vec<Option<Var>>,
    /// The type of each declared parameter, in order.
    types: Vec<Ty>,
    /// The name of each declared parameter, in order.
    names: Vec<String>,
    /// The result type as declared.
    result: Ty,
    /// The variable of the unit parameter a body with no declared parameter takes.
    unit: Option<Var>,
    writes: bool,
    retry: Option<u64>,
    /// Its row of `catalog::registered`, its ordinal from 1.
    row: CallRow,
    /// Its translation to the version the database is at, for a registration checked at an
    /// earlier one.
    served: Option<Served>,
    /// The id of the schema function an imported function calls.
    function: Option<u64>,
    /// The `module::name` of the schema function an imported function calls.
    function_name: Option<String>,
    /// What it reads by inspection as checked; nothing for an imported function.
    reads: ReadSet,
    /// What `reads` holds outside the bodies of its reads of the past.
    present: ReadSet,
    /// What each of its reads of the past typed at an earlier version reads.
    past: Vec<ReadNeeds>,
}

/// The text a callable's terms were checked from.
#[derive(Clone, Copy, Debug)]
enum EntryText {
    /// The registration's file.
    File,
    /// Text the engine wrote for the import at this span of the file.
    Import(Span),
}

/// A callable translated to the version the database is at, its variables as [`Entry`]'s.
#[derive(Debug)]
struct Served {
    /// The schema it runs over and the program of its functions.
    compiled: Compiled,
    terms: Arc<Terms>,
    body: Tm,
    params: Vec<Option<Var>>,
    unit: Option<Var>,
    /// The requirements of what it reads.
    reads: ReadNeeds,
    /// The normal program of the version it was checked at, when it reads the past.
    pasts: Vec<(u64, Arc<NormalProgram>)>,
}

/// A registration whose every callable checked.
#[derive(Debug)]
pub(super) struct Checked {
    name: String,
    /// The schema its callables run over, the version's with the registration's functions, and
    /// its program.
    compiled: Compiled,
    /// The text of the registration's file.
    text: String,
    entries: Vec<Entry>,
    /// What the callables read by occurrence, before normalisation.
    source_reads: Reads,
    /// The header of a bundle file's registration.
    header: Option<Header>,
    /// The schema version its callables run at, the one a bundle pins.
    version: u64,
    /// What the calls of each callable run.
    held: crate::write::HeldSlots,
    /// The normal program of each earlier version a read of the past was typed at.
    pasts: Vec<(u64, Arc<NormalProgram>)>,
    /// What pays for planning its callables as the open that registers it does: what checking a
    /// new text left of its allowance.
    payer: Payer,
    /// Why it has no callables: checking them spent past the allowance of its text.
    refused: Option<Spent>,
}

impl Checked {
    /// Returns registration `r`, which has no header, over `over`, every use of it refused with
    /// `spent`.
    fn refused(over: &Over<'_>, r: &Registration, spent: Spent) -> Checked {
        Checked {
            name: r.name.clone(),
            compiled: over.compiled.clone(),
            text: r.text.clone(),
            entries: Vec::new(),
            source_reads: Reads::default(),
            header: None,
            version: over.source.version(),
            held: crate::write::HeldSlots::default(),
            pasts: Vec::new(),
            payer: Payer::again(&r.text),
            refused: Some(spent),
        }
    }

    fn schema(&self) -> &Arc<CommittedSchema> {
        self.compiled.shared_schema()
    }

    fn entry(&self, ordinal: u32) -> Option<&Entry> {
        let i = usize::try_from(ordinal).ok()?.checked_sub(1)?;
        self.entries.get(i)
    }

    /// Returns the header and calls of a bundle's registration.
    pub(super) fn bundle(&self) -> Option<(&Header, Vec<CallRow>)> {
        let calls = self.entries.iter().map(|e| e.row.clone()).collect();
        self.header.as_ref().map(|h| (h, calls))
    }

    /// Returns a bundle's registration as one that passed every check.
    pub(super) fn passed(&self) -> Option<Passed<'_>> {
        let (header, calls) = self.bundle()?;
        Some(Passed {
            header,
            calls,
            text: &self.text,
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Returns the call of callable `at` with `args` for `caller`, running `runs`, as a call of
    /// it runs, and its one root.
    pub(super) fn call_of(
        &self,
        at: usize,
        args: &[Val],
        caller: Val,
        runs: crate::write::Runs,
    ) -> Option<(Prepared, Tm)> {
        let (p, t) = prepared(self, self.entries.get(at)?, args, caller);
        Some((p.running(runs), t))
    }

    fn declared(&self, query: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.kind != Callable::Fn && e.name == query)
    }

    /// Returns the identity of the signature of the query or transaction `query`.
    pub(super) fn call_ids(&self, query: &str) -> Option<Ids> {
        let e = self.declared(query)?;
        Some(Ids::of(self.schema(), &e.types, &e.result))
    }

    /// Returns the version the bundle pins and the family call target of its query or transaction
    /// `query`, whose types are as they stand at that version.
    pub(super) fn call_target(&self, query: &str) -> Option<(u64, String)> {
        let e = self.declared(query)?;
        let h = self.header.as_ref()?;
        let params: Vec<(String, Ty)> = e.names.iter().cloned().zip(e.types.clone()).collect();
        let target =
            signature::family_target(self.schema(), &h.family, query, h.pins, &params, &e.result);
        Some((h.pins, target))
    }

    /// Returns the catalog reader of a bundle's registration, at the version it pins.
    fn reader(&self) -> Option<catalog::Reader> {
        let h = self.header.as_ref()?;
        let mut reads = self.source_reads.clone();
        for e in &self.entries {
            reads.add_writes(self.schema(), &e.terms, e.body);
        }
        Some(reads.reader(self.schema(), &h.name, h.pins, h.hides_new))
    }

    /// Returns `rows`, the result of a call of `entry`, encoded at the version the registration
    /// is checked at.
    fn encoded(&self, entry: &Entry, rows: DynRows) -> Result<DynRows, Error> {
        let Some(served) = &entry.served else {
            return Ok(rows);
        };
        let map = pinned::Versions::new(served.schema(), self.schema());
        let (now, ty) = (rows.ty().clone(), entry.element().clone());
        let ordered = rows.ordered();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for v in rows {
            let v = pinned::carried(&map, &now, &v?)
                .expect("a returned value has a counterpart at both versions");
            if seen.insert(v.clone()) {
                out.push(v);
            }
        }
        Ok(super::text::rows(self.schema(), ty, out).delivered(ordered))
    }

    /// Returns `err`, the failure of a call of `entry`, with a violation's report encoded at the
    /// version the registration is checked at.
    fn reported(&self, entry: &Entry, err: Error) -> Error {
        match &entry.served {
            Some(served) => {
                pinned::reported(&pinned::Versions::new(served.schema(), self.schema()), err)
            }
            None => err,
        }
    }

    /// Record the queries and transactions of a bundle whose calls run in `bundles`.
    pub(super) fn explained(&self, bundles: &mut Bundles) {
        let Some(h) = self.header.as_ref() else {
            return;
        };
        let translated = self.entries.iter().any(|e| e.served.is_some());
        for e in self.entries.iter().filter(|e| e.kind != Callable::Fn) {
            if translated {
                bundles.insert_pinned(&h.family, &h.version, &e.name, e.types.len());
            } else {
                bundles.insert(&h.family, &h.version, &e.name, e.types.clone());
                if e.writes {
                    bundles.writes(&h.family, &h.version, &e.name);
                }
            }
        }
    }
}

/// What the owners of bundles lack among one state of the grants. Each program normalises once
/// and each role's grants are resolved once per schema, whatever the number of bundles.
pub(super) struct Lacking<'a> {
    log: &'a [LogGrant],
    deployed: &'a [DeployedGrant],
    held: Vec<Held>,
}

/// What every callable over one schema shares.
struct Held {
    compiled: Compiled,
    roles: BTreeMap<String, EffectiveGrants>,
}

impl<'a> Lacking<'a> {
    pub(super) fn new(log: &'a [LogGrant], deployed: &'a [DeployedGrant]) -> Self {
        Lacking {
            log,
            deployed,
            held: Vec::new(),
        }
    }

    /// Returns what `role` lacks of what the queries and transactions of `c` use as they run:
    /// each translation where there is one. An imported schema function needs nothing of `role`.
    /// Each is a line naming the callable, what it does and the privilege, in ordinal order.
    pub(super) fn of(&mut self, c: &Checked, role: &str) -> Result<Vec<String>, Error> {
        let runs = c.entries.iter().map(|e| match &e.served {
            Some(s) => (e, s.run()),
            None => (
                e,
                Run {
                    compiled: &c.compiled,
                    terms: &e.terms,
                    body: e.body,
                    reads: e.needs(permission::reads(c.schema(), &e.reads)),
                },
            ),
        });
        self.of_runs(runs, role)
    }

    /// Returns what [`Lacking::of`] does, for the callables `runs` runs.
    fn of_runs<'r>(
        &mut self,
        runs: impl Iterator<Item = (&'r Entry, Run<'r>)>,
        role: &str,
    ) -> Result<Vec<String>, Error> {
        let mut out = Vec::new();
        for (e, run) in runs.filter(|(e, _)| e.kind != Callable::Fn) {
            let at = self.held_at(&run);
            let needs = requirements(&run)?;
            let (log, deployed) = (self.log, self.deployed);
            let held = self.held[at]
                .roles
                .entry(role.to_owned())
                .or_insert_with(|| {
                    EffectiveGrants::of(run.compiled.committed(), log, deployed, role)
                });
            let monitor = holds_monitor(deployed, role);
            let missing = needs.missing(held, Mode::Registration).into_iter();
            for r in missing.filter(|r| !(monitor && monitored(run.compiled.committed(), r))) {
                let (does, privilege) = r.text(run.compiled.committed());
                out.push(if matches!(r, Requirement::ReadFiles) {
                    format!("{} {does}; {role} lacks {privilege}", e.name)
                } else {
                    format!(
                        "{} {does}; {role} lacks {privilege} with grant option",
                        e.name
                    )
                });
            }
        }
        Ok(out)
    }

    /// Returns where `self.held` holds the schema of `run`.
    fn held_at(&mut self, run: &Run<'_>) -> usize {
        if let Some(at) = self.held.iter().position(|h| h.compiled.same(run.compiled)) {
            return at;
        }
        self.held.push(Held {
            compiled: run.compiled.clone(),
            roles: BTreeMap::new(),
        });
        self.held.len() - 1
    }
}

/// What a callable runs: its normal term and the schema it runs over.
struct Run<'a> {
    compiled: &'a Compiled,
    terms: &'a Terms,
    body: Tm,
    /// The requirements of what it reads.
    reads: ReadNeeds,
}

impl Served {
    fn schema(&self) -> &Arc<CommittedSchema> {
        self.compiled.shared_schema()
    }

    fn run(&self) -> Run<'_> {
        Run {
            compiled: &self.compiled,
            terms: &self.terms,
            body: self.body,
            reads: self.reads.clone(),
        }
    }
}

fn requirements(run: &Run<'_>) -> Result<Requirements, Error> {
    permission::needs(
        run.compiled.committed(),
        run.terms,
        [run.body],
        [run.reads.clone()],
    )
    .map_err(|e| Error::internal(Broken::NoRequirements(e)))
}

/// Refuse a bundle of `checked`, recorded in `stored` with an owner other than the schema
/// owner, whose owner lacks a grant among those of `source` and `deployed` it uses.
pub(super) fn definers(
    checked: &[Checked],
    stored: &Stored,
    source: &Source,
    deployed: &[DeployedGrant],
    roles: &BTreeMap<i64, String>,
) -> Result<(), OpenError> {
    let mut lacking = Lacking::new(&source.grants, deployed);
    for c in checked {
        let refused = |reason| OpenError::RegistrationRefused {
            bundle: c.name.clone(),
            reason,
        };
        let Some(owner) = definer(stored, &c.name, roles).map_err(refused)? else {
            continue;
        };
        let lacks = lacking.of(c, &owner).map_err(refused)?;
        if !lacks.is_empty() {
            return Err(refused(Error::rejected(RejectReason::Denied {
                detail: lacks.join("\n"),
            })));
        }
    }
    Ok(())
}

/// Returns the name of the role bundle `name` of `stored` runs as, by its id in `roles`; `None`
/// for the schema owner or a bundle `stored` does not hold.
pub(super) fn definer(
    stored: &Stored,
    name: &str,
    roles: &BTreeMap<i64, String>,
) -> Result<Option<String>, Error> {
    let Some(row) = stored.bundles.get(name) else {
        return Ok(None);
    };
    let id = stored.owner_of(row);
    if id == OWNER_ID {
        return Ok(None);
    }
    role_name(roles, id, &format!("bundle {name}")).map(Some)
}

/// Returns the name `roles` gives the role of id `id`, which owns `owned`.
pub(super) fn role_name(
    roles: &BTreeMap<i64, String>,
    id: i64,
    owned: &str,
) -> Result<String, Error> {
    roles.get(&id).cloned().ok_or_else(|| {
        Error::internal(Broken::NoRole {
            id,
            owned: owned.to_owned(),
        })
    })
}

/// The schema a registration checks against and the program of its functions.
pub(super) struct Over<'a> {
    pub(super) source: &'a Source,
    pub(super) compiled: &'a Compiled,
    /// The hash of each version up to the one `source` is at.
    hash: &'a Hashes,
}

impl<'a> Over<'a> {
    /// Returns the schema `source` builds, checked as `compiled`, with the hash of each version.
    pub(super) fn new(source: &'a Source, compiled: &'a Compiled, hash: &'a Hashes) -> Over<'a> {
        Over {
            source,
            compiled,
            hash,
        }
    }

    pub(super) fn hash(&self) -> &'a Hashes {
        self.hash
    }
}

/// Returns `compiled` with its schema committed, the schema of a settled source.
pub(super) fn settled(compiled: Compiled<Schema>) -> Result<Compiled, RejectReason> {
    compiled
        .commit()
        .ok_or_else(|| internal(Broken::Catalog(catalog::Broken::Unsettled)))
}

/// A version a bundle pins: its source, schema and program.
struct Pin {
    source: Source,
    compiled: Compiled,
    hash: Hashes,
}

impl Pin {
    fn over(&self) -> Over<'_> {
        Over::new(&self.source, &self.compiled, &self.hash)
    }
}

/// Check and normalise every registration of `regs`, all or none: one with no header over
/// `over`, the version the database is at, and a bundle's at the version it pins, refusing one
/// `stored` holds otherwise or that would read a constructor enabled since its pin, at `now`
/// under the file settings `s`.
pub(super) fn register(
    over: &Over<'_>,
    regs: &[Registration],
    stored: &Stored,
    now: i64,
    s: &Settings,
) -> Result<Vec<Checked>, OpenError> {
    let mut names = BTreeSet::new();
    let mut pins = Pins::default();
    let mut out = Vec::with_capacity(regs.len());
    for r in regs {
        let refused = |reason: Error| OpenError::RegistrationRefused {
            bundle: r.name.clone(),
            reason,
        };
        if !names.insert(r.name.as_str()) {
            return Err(refused(Error::invalid(format!(
                "`{}` is registered twice",
                r.name
            ))));
        }
        let payer = payer(r, stored).map_err(refused)?;
        let checked = registration(over, r, &payer, stored, now, s, &mut pins);
        // The budget refuses the uses of a registration with no header and never the open. What is
        // no refusal of the text, such as damage, stops the open.
        let checked = match (checked, payer.spent()) {
            (
                Err(Error::Rejected {
                    reason: RejectReason::Invalid { .. },
                }),
                Some(spent),
            ) if r.header.is_none() => Checked::refused(over, r, spent),
            (checked, _) => checked.map_err(refused)?,
        };
        out.push(Checked { payer, ..checked });
    }
    Ok(out)
}

/// Returns what pays for registration `r`: nothing when `stored` holds it, else its allowance,
/// refusing a text [`parse_new`] refuses.
fn payer(r: &Registration, stored: &Stored) -> Result<Payer, Error> {
    match stored.holds(r) {
        Some(held) => Ok(Payer::held(&held)),
        None => payer_of_new(r),
    }
}

/// Returns the allowance of new registration `r`, refusing a text [`parse_new`] refuses.
pub(super) fn payer_of_new(r: &Registration) -> Result<Payer, Error> {
    let new = parse_new(&r.text, std::iter::empty(), parse_bundle).map_err(Error::invalid)?;
    Ok(new.into_payer())
}

/// Check and normalise registration `r` as [`register`] does, `payer` paying for what its text
/// states.
pub(super) fn registration(
    over: &Over<'_>,
    r: &Registration,
    payer: &Payer,
    stored: &Stored,
    now: i64,
    s: &Settings,
    pins: &mut Pins,
) -> Result<Checked, Error> {
    let Some((h, at)) = &r.header else {
        let c = payer.pay(r, |r| checked(over, &r))?;
        pinned_within(&c, over)?;
        return Ok(c);
    };
    let at_pin = pinned(over, h, *at, &r.text, pins)?;
    let mut c = payer.pay(r, |r| match &at_pin {
        Some(pin) => checked(&pin.over(), &r),
        None => checked(over, &r),
    })?;
    let (_, calls) = c.bundle().expect("a bundle's registration has a header");
    bundle::admitted(stored, h, &calls)?;
    if let Some(pin) = &at_pin {
        if bundle::going_live(stored, h, now, s)
            && let Some(f) = held_other_code(&pin.source, over.source)
                .map_err(|ds| Error::internal(Broken::HostCode(ds)))?
        {
            let u = Untranslatable {
                operator: None,
                reason: format!("its version holds another code of host or Wasm function `{f}`"),
            };
            return Err(match c.entries.first() {
                Some(e) => untranslatable(stored, h, now, s, &c.name, &e.name, &u),
                None if bundle::lapsed(stored, h, now, s) => {
                    untranslatable(stored, h, now, s, &c.name, "", &u)
                }
                None => Error::invalid(format!(
                    "bundle {}'s version holds another code of host or Wasm function `{f}`",
                    h.name
                )),
            });
        }
        let served = payer
            .pay(&c, |c| {
                translations(&c, &pin.source, over.compiled, over.source)
            })
            .map_err(|e| {
                e.map_or_else(
                    |b| Error::internal(*b),
                    |(query, s)| Error::invalid(format!("query `{query}`: {s}")),
                )
            })?
            .map_err(|(query, u)| untranslatable(stored, h, now, s, &c.name, &query, &u))?;
        for (e, s) in c.entries.iter_mut().zip(served) {
            e.served = Some(s);
        }
    }
    pinned_within(&c, over)?;
    if let Some(why) = stale(over, &c)? {
        return Err(bundle::stale(stored, h, now, s, why));
    }
    Ok(c)
}

/// Returns the refusal of registering `h`, whose callable `query` of bundle `name` has no
/// translation for `u`, at `now` under the file settings `s`: `BundleExpired` for a bundle whose
/// lease ran out or that is superseded, else `Untranslatable`.
fn untranslatable(
    stored: &Stored,
    h: &Header,
    now: i64,
    s: &Settings,
    name: &str,
    query: &str,
    u: &Untranslatable,
) -> Error {
    let query = format!("{name}::{query}");
    if bundle::lapsed(stored, h, now, s) {
        return Error::rejected(RejectReason::BundleExpired {
            bundle: h.name.clone(),
            query,
        });
    }
    Error::rejected(RejectReason::Untranslatable {
        query,
        detail: u.to_string(),
    })
}

/// Refuse a callable of `c` stating a version past the log `over` reads or with another hash.
fn pinned_within(c: &Checked, over: &Over<'_>) -> Result<(), Error> {
    for e in &c.entries {
        let placing = match e.source {
            EntryText::File => Placing::Stated(&c.text),
            EntryText::Import(at) => Placing::At(&c.text, at),
        };
        stated::held(&e.terms, over.hash, placing)?;
    }
    Ok(())
}

/// Refuse an open whose bundles pin a version before the file's and would read a constructor
/// enabled since. A bundle that does not check at its pin within its allowance is left for
/// registration to refuse.
pub(super) fn downgrade(
    catalog: &Catalog,
    hash: &Hashes,
    regs: &[Registration],
    stored: &Stored,
) -> Result<(), OpenError> {
    let now = Over::new(catalog.source(), catalog.compiled(), hash);
    let version = catalog.source().version();
    for r in regs {
        let Some((h, at)) = r.header.as_ref().filter(|(h, _)| h.pins < version) else {
            continue;
        };
        let Ok(Some(pin)) = pinned(&now, h, *at, &r.text, &mut Pins::default()) else {
            continue;
        };
        let checked = payer(r, stored).and_then(|p| p.pay(r, |r| checked(&pin.over(), &r)));
        let Ok(c) = checked else {
            continue;
        };
        let reader = c.reader().expect("a bundle's registration has a header");
        let schema = catalog.schema();
        if let Ok(Some(ctor)) = catalog::enabled_since(catalog.source(), schema, &reader) {
            return Err(OpenError::DowngradeRefused {
                cause: format!(
                    "bundle {}, pinned at version {}, reads {ctor}, enabled since",
                    h.name, h.pins
                ),
            });
        }
    }
    Ok(())
}

/// The versions bundles pin, each checked once. Bundles at one version share its schema and
/// program.
#[derive(Default)]
pub(super) struct Pins(BTreeMap<u64, Arc<Pin>>);

/// Returns the version `h` pins, `None` for the version `now` is at. Refuses an edition the
/// engine does not implement, a catalog pin, and a pinned version the log does not hold or holds
/// with another hash, at the line and column of the bundle file `src` where `sites` places it.
///
/// Preconditions: `h` and `sites` are of the header of `src`.
fn pinned(
    now: &Over<'_>,
    h: &Header,
    sites: PinSites,
    src: &str,
    pins: &mut Pins,
) -> Result<Option<Arc<Pin>>, Error> {
    if h.edition != EDITION {
        return Err(Error::rejected(RejectReason::UnknownEdition {
            edition: h.edition.clone(),
        }));
    }
    let refused = |d| Error::diagnostic(d, src);
    sites.no_catalog(&h.name).map_err(refused)?;
    let at = now.source.version();
    let what = format!("bundle {}", h.name);
    let hashed = |over: &Over<'_>| {
        let hash = hex_digits(&over.hash.get()?).to_string();
        if hash == h.hash {
            return Ok(());
        }
        Err(refused(stated::differs(
            sites.at(),
            &what,
            h.pins,
            &h.hash,
            &hash,
        )))
    };
    if h.pins == at {
        return hashed(now).map(|()| None);
    }
    let pin = (pins.at(now, h.pins)?)
        .ok_or_else(|| refused(stated::unheld(sites.at(), &what, h.pins, at)))?;
    hashed(&pin.over())?;
    Ok(Some(pin))
}

impl Pins {
    /// Returns version `v` of the log `now` reads, checked once; `None` when the log does not
    /// hold it.
    fn at(&mut self, now: &Over<'_>, v: u64) -> Result<Option<Arc<Pin>>, Error> {
        if let Some(pin) = self.0.get(&v) {
            return Ok(Some(pin.clone()));
        }
        let Some(source) = catalog::source_at(now.source, v) else {
            return Ok(None);
        };
        let compiled = source.check().map_err(|ds| {
            Error::invalid(
                ds.iter()
                    .map(|d| d.diag.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })?;
        let pin = Arc::new(Pin {
            source,
            compiled: settled(compiled).map_err(Error::rejected)?,
            hash: now.hash.upto(v),
        });
        self.0.insert(v, pin.clone());
        Ok(Some(pin))
    }
}

/// A live bundle, checked at the version it pins, with the source of that version and its
/// owner when that is not the schema owner.
pub(super) struct Live {
    checked: Checked,
    source: Source,
    definer: Option<String>,
}

/// Refuse migration `text`, applied to the version `catalog` is at, when it changes a host
/// function's code from what a bundle of `live` pins, when a query or transaction of a bundle of
/// `live` has no translation to the version it gives, or when the owner of a
/// bundle, other than the schema owner, lacks after it, among its grants and `deployed`, a grant
/// the translation uses. The refusal names every blocking bundle, in name order, and the operator
/// the first bundle of `live` that blocks it is blocked by: the one its translation fails across, or the first
/// `revoke` from its owner, or else the migration's first operator. A migration that does not
/// apply or check is left for the catalog to refuse; fail with an internal error
/// when the migration model fails on it.
///
/// `account` is the migration's, which pays for translating the bundles.
pub(super) fn recheck<'a>(
    catalog: &Catalog,
    text: &str,
    live: &'a [Live],
    deployed: &[DeployedGrant],
    account: &mut Account<'a>,
) -> Result<(), Error> {
    if live.is_empty() {
        return Ok(());
    }
    let Ok(file) = parse_migration(text, Options::default()).ok() else {
        return Ok(());
    };
    // Modelling and checking the migration again here charges it nothing.
    let held = || {
        drop(catalog.source().check_new());
        drop(catalog.source().check_new());
    };
    let migrated = account.repeat(held, || {
        let next = catalog.source().migrate(&file, text)?;
        let compiled = next.check_new();
        Ok((next, compiled))
    });
    let (next, compiled) = match migrated {
        Ok(next) => next,
        Err(f) => {
            return catalog::model_fault(&f)
                .map_or(Ok(()), |b| Err(Error::internal(Broken::Catalog(b))));
        }
    };
    let Ok(compiled) = compiled else {
        return Ok(());
    };
    let compiled = settled(compiled).map_err(Error::rejected)?;
    let mut lacking = Lacking::new(&next.grants, deployed);
    let before = Rc::new((catalog.compiled().clone(), catalog.source().clone()));
    let mut operator = None;
    let mut blocked: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
    for l in live {
        let c = &l.checked;
        let pins = c.header.as_ref().map_or(0, |h| h.pins);
        let lines = blocked.entry(&c.name).or_default();
        let conflict = host_conflict(catalog.source(), &l.source, &next)
            .map_err(|ds| Error::internal(Broken::HostCode(ds)))?;
        if let Some(HostConflict {
            operator: op,
            function: f,
        }) = conflict
        {
            operator.get_or_insert(op);
            lines.push((
                format!("bundle {} pins {pins}: its version holds another code of host or Wasm function ", c.name),
                format!("`{f}`"),
            ));
            continue;
        }
        let before = Rc::clone(&before);
        let held = move || {
            let (now, source) = &*before;
            drop(translations(c, &l.source, now, source));
        };
        let translated = account.pay(held, || translations(c, &l.source, &compiled, &next));
        let served = translated.map_err(|e| {
            e.map_or_else(
                |b| Error::internal(*b),
                |(_, s)| Error::schema_refused(String::new(), vec![("", s.to_string())]),
            )
        })?;
        let served = match served {
            Ok(served) => served,
            Err((query, u)) => {
                let mut ops = file.operators.iter().map(|op| operator_text(text, op));
                operator = operator.or_else(|| ops.find(|op| u.operator.as_ref() == Some(op)));
                lines.push((
                    format!(
                        "bundle {} pins {pins}: `{query}` has no translation: ",
                        c.name
                    ),
                    u.reason,
                ));
                continue;
            }
        };
        let Some(owner) = &l.definer else {
            continue;
        };
        let runs = c.entries.iter().zip(served.iter().map(Served::run));
        let lacks = lacking.of_runs(runs, owner)?;
        if !lacks.is_empty() {
            let revoking = file.operators.iter().find(|op| match &op.kind {
                OperatorKind::Revoke(r) => r.from.text == *owner,
                _ => false,
            });
            if let Some(op) = revoking.or(file.operators.first()) {
                operator.get_or_insert_with(|| operator_text(text, op));
            }
        }
        lines.extend(
            lacks
                .into_iter()
                .map(|lack| (format!("bundle {} pins {pins}: ", c.name), lack)),
        );
    }
    let lines: Vec<(String, String)> = blocked.into_values().flatten().collect();
    if lines.is_empty() {
        return Ok(());
    }
    Err(Error::schema_refused(
        operator
            .or_else(|| Some(operator_text(text, file.operators.first()?)))
            .unwrap_or_default(),
        lines,
    ))
}

/// The translation of each callable, or the name of the first that has none and why.
type Translated = Result<Vec<Served>, (String, Untranslatable)>;

/// Why a translation could not be made: the text spent past its allowance translating the named
/// callable, or the translation or a stored body breaks an invariant of the kernel.
type Unserved = Result<(String, Spent), Box<Broken>>;

/// Returns why `r` leaves callable `name` with no translation, or fail with why no translation
/// could be made, a body that breaks an invariant of the kernel being the callable as checked
/// when `checked` holds, else its translation.
fn unserved(r: Refused, name: &str, checked: bool) -> Result<Untranslatable, Unserved> {
    match r {
        Refused::Untranslatable(u) => Ok(u),
        Refused::Spent(s) => Err(Ok((name.to_owned(), s))),
        Refused::Broken(n) if checked => Err(Err(Box::new(Broken::CallNotNormal(n)))),
        Refused::Broken(n) => Err(Err(Box::new(Broken::TranslationNotNormal(n)))),
        Refused::Model(why) => Err(Err(Box::new(Broken::Catalog(catalog::Broken::Model(why))))),
    }
}

/// Returns the translation of each callable of `c`, checked at the version of `pin`, to `now`,
/// the schema of `now_source` and its program, or the name of the first callable that has none,
/// and why. Fail with why no translation could be made.
fn translations(
    c: &Checked,
    pin: &Source,
    now: &Compiled,
    now_source: &Source,
) -> Result<Translated, Unserved> {
    let Some(first) = c.entries.first() else {
        return Ok(Ok(Vec::new()));
    };
    let hides = c.header.as_ref().is_some_and(|h| h.hides_new);
    let p = match Pinned::new(c.schema(), pin, now, now_source, hides) {
        Ok(p) => p,
        Err(r) => {
            let u = unserved(r, &first.name, false)?;
            return Ok(Err((first.name.clone(), u)));
        }
    };
    let mut pasts = check::pasts(c, pin.version())?;
    pasts.extend(c.pasts.iter().cloned());
    let mut out = Vec::with_capacity(c.entries.len());
    for e in &c.entries {
        let q = NormalQuery::validated(
            c.schema(),
            (*e.terms).clone(),
            e.params.iter().flatten().copied().chain(e.unit).collect(),
            e.body,
        )
        .map_err(Refused::from);
        let q = match q {
            Ok(q) => q,
            Err(r) => {
                let u = unserved(r, &e.name, true)?;
                return Ok(Err((e.name.clone(), u)));
            }
        };
        let split = p.query_split(&q, &e.present, &e.reads, Some(c.schema()));
        let (
            QueryParts {
                terms,
                params,
                body,
            },
            reads,
        ) = match split {
            Ok((q, reads)) => (q.into_parts(), reads),
            Err(r) => {
                let u = unserved(r, &e.name, false)?;
                return Ok(Err((e.name.clone(), u)));
            }
        };
        let mut vars = params.into_iter();
        let mut next = || vars.next().expect("a translation keeps every parameter");
        let params = e.params.iter().map(|x| x.map(|_| next())).collect();
        let unit = e.unit.map(|_| next());
        out.push(Served {
            compiled: now.clone(),
            terms: Arc::new(terms),
            body,
            params,
            unit,
            reads: e.needs(reads),
            pasts: pasts.clone(),
        });
    }
    Ok(Ok(out))
}

/// Returns the bundle file `text` checked at the version it pins, whatever its state.
pub(super) fn reread(over: &Over<'_>, text: &str, held: &HeldText) -> Result<Checked, Error> {
    let r = Registration::stored(text.to_owned())?;
    let (h, at) = r
        .header
        .as_ref()
        .expect("a bundle's registration has a header");
    let pin = pinned(over, h, *at, &r.text, &mut Pins::default())?;
    Payer::held(held).pay(&r, |r| match &pin {
        Some(pin) => checked(&pin.over(), &r),
        None => checked(over, &r),
    })
}

/// A registration of an open database, by which its callables are called. It does not keep the
/// database open: once the database closes, every call through it is refused.
#[derive(Debug)]
pub struct Registered<R: Runtime = adtb_sys::os::OsRuntime> {
    engine: WeakHandle<R>,
    checked: Arc<Checked>,
}

impl<R: Runtime> Clone for Registered<R> {
    fn clone(&self) -> Self {
        Registered {
            engine: self.engine.clone(),
            checked: self.checked.clone(),
        }
    }
}

impl<R: Runtime> Database<R> {
    /// Returns the registration `name` the database was opened with, binding to it and renewing
    /// its lease when it is a bundle.
    ///
    /// Fail with `Retired`, `BundleSuperseded` or `BundleExpired` for a bundle that is, with
    /// `UnknownBundle` for a name no registration of this open has, and with `Invalid` for a
    /// registration with no header that did not check within its allowance.
    pub fn registered(&self, name: &str) -> Result<Registered<R>, Error> {
        let e = &self.engine.call()?;
        e.bind(name)?;
        let found = Registered::served(&self.engine, name);
        if found.is_none() {
            e.db.admit_database()
                .map_err(|err| e.write_error(TxnId::NONE, err))?;
        }
        let unknown = || {
            Error::rejected(RejectReason::UnknownBundle {
                bundle: name.to_owned(),
            })
        };
        found.ok_or_else(unknown)?.accepted()
    }
}

/// A call admitted.
struct AdmittedCall<'c> {
    entry: &'c Entry,
    /// The call running what its callable holds.
    prepared: Prepared,
    /// Whether it renews the bundle's lease.
    renews: bool,
}

impl<R: Runtime> Registered<R> {
    pub fn name(&self) -> &str {
        &self.checked().name
    }

    /// Returns the version a bundle's header pins; `None` for a registration that is no bundle.
    pub fn pins(&self) -> Option<u64> {
        self.checked().header.as_ref().map(|h| h.pins)
    }

    /// Returns the ordinal of the query, transaction or imported function `name`, from 1 in
    /// declaration order.
    pub fn ordinal(&self, name: &str) -> Option<u32> {
        self.checked()
            .entries
            .iter()
            .position(|e| e.name == name)
            .map(|i| u32::try_from(i + 1).expect("a registration holds fewer than 2^32 calls"))
    }

    /// Call the query, transaction or imported function `ordinal` with `args`, in parameter
    /// order, as one transaction of its own.
    ///
    /// A query or function only reads and runs as a read-only transaction. A transaction is
    /// rerun on a serialization failure up to `opts.retry`, else its `retry n`, else the retry
    /// limit. The call passes admission as [`Database::query_text`] does.
    pub fn call(&self, ordinal: u32, args: &[Val], opts: &CallOptions) -> Result<Called, Error> {
        let e = self.engine()?;
        let stops = &opts.stops();
        let e = &e.call_until(stops)?;
        let AdmittedCall {
            entry,
            prepared: p,
            renews: due,
        } = self.admitted(e, ordinal, args, None, stops, || {
            e.principal(opts.assert.as_ref())
        })?;
        let queued = self.queued(Caller::Process, args, opts.priority, opts.deadline);
        let admitted = e.admit_program(p, &queued, Authority::Owner)?;
        let done = e
            .call(&admitted, opts, stops, || {
                if due {
                    e.renew(&self.checked.name);
                }
            })
            .map_err(|err| self.checked.reported(entry, err))?;
        let value = self.checked.encoded(entry, one(e, entry, done.value))?;
        Ok(match entry.kind {
            Callable::Txn => Called::Committed(Committed {
                value,
                position: done.position,
                attempts: done.attempts,
            }),
            Callable::Query | Callable::Fn => Called::Rows(Evaluated {
                value,
                snapshot: done.position,
            }),
        })
    }

    /// Call the query or function `ordinal` with `args` as [`call`](Registered::call) does.
    /// Returns its result as record batches of one schema, as the wire's Arrow format maps the
    /// result type.
    pub fn call_arrow(
        &self,
        ordinal: u32,
        args: &[Val],
        opts: &CallOptions,
    ) -> Result<ArrowStream, Error> {
        let rows = match self.call(ordinal, args, opts)? {
            Called::Rows(rows) => rows.value,
            Called::Committed(done) => done.value,
        };
        arrow::stream(self.checked.schema(), rows)
    }

    fn checked(&self) -> &Checked {
        &self.checked
    }

    /// Returns the engine, refusing a call once the database is closed.
    fn engine(&self) -> Result<Handle<R>, Error> {
        self.engine.upgrade().ok_or_else(Error::closed)
    }

    /// Returns where a call of `caller` with `args` queues, ranked `rank` in the bundle's priority
    /// class and waiting until `deadline`.
    pub(super) fn queued(
        &self,
        caller: Caller,
        args: &[Val],
        rank: Option<u8>,
        deadline: Option<SystemTime>,
    ) -> Queued {
        let bytes = CALL_BYTES + args.iter().map(Val::size).sum::<usize>();
        match &self.checked.header {
            Some(h) => Queued::of_bundle(caller, h, rank, deadline, bytes),
            None => Queued::new(caller, Priority::Regular, rank, deadline, bytes),
        }
    }

    /// Admit the call of `ordinal` with `args` for `caller`, in a transaction of its own when
    /// `in_txn` is `None`, else in a transaction that is read-only when it holds `true`. Returns
    /// its callable, the call running what its callable holds, and whether it renews the
    /// bundle's lease. A call in a transaction of its own may replan first, as
    /// [`Engine::runs_of`] does, until `stops` stops it.
    fn admitted(
        &self,
        e: &Entered<'_, R>,
        ordinal: u32,
        args: &[Val],
        in_txn: Option<bool>,
        stops: &Stops<'_>,
        caller: impl FnOnce() -> Result<Val, Error>,
    ) -> Result<AdmittedCall<'_>, Error> {
        let checked = self.checked();
        let entry = checked
            .entry(ordinal)
            .ok_or_else(|| Error::rejected(RejectReason::UnknownQuery))?;
        if let Some(refused) = e.refusal() {
            return Err(refused);
        }
        let due = e.admit(&checked.name, &entry.name)?;
        let caller = caller()?;
        self.arguments(ordinal, args)?;
        if in_txn == Some(true) && entry.writes {
            return Err(Error::invalid("a read-only transaction does not write"));
        }
        let served =
            (e.served_as(checked, &entry.name)).map_err(|err| e.write_error(TxnId::NONE, err))?;
        let runs_from = &*served;
        let run = runs_from.entry(ordinal).unwrap_or(entry);
        let (p, _) = prepared(runs_from, run, args, caller);
        let query = e.deployed.read(&e.rt).call_id(&checked.name, &entry.name);
        let at = ordinal as usize - 1;
        let runs = (e.runs_of(runs_from, at, in_txn.is_none().then_some(stops)))
            .map_err(|err| e.write_error(TxnId::NONE, err))?;
        let (terms, body) = match &run.served {
            Some(s) => (&s.terms, s.body),
            None => (&run.terms, run.body),
        };
        let p = p.registered(query, terms.fingerprint(body), runs);
        Ok(AdmittedCall {
            entry,
            prepared: p,
            renews: due,
        })
    }
}

impl<R: Runtime> AdHocTransaction<'_, R> {
    /// Call the query, transaction or imported function `ordinal` of `reg` with `args` as one
    /// call of the transaction, for the transaction's principal. A registered transaction's
    /// block commits with the transaction.
    ///
    /// A call that fails applies nothing and leaves the transaction open, except on a
    /// serialization failure, which aborts the transaction.
    pub fn call(
        &mut self,
        reg: &Registered<R>,
        ordinal: u32,
        args: &[Val],
        opts: &TxnCallOptions,
    ) -> Result<InTxn, Error> {
        if !reg.engine.is(self.engine) {
            return Err(Error::invalid(
                "a registration calls only in a transaction of its own database",
            ));
        }
        let e = &self.engine.within()?;
        self.expire(e)?;
        let AdmittedCall {
            entry,
            prepared: p,
            renews: due,
        } = reg.admitted(
            e,
            ordinal,
            args,
            Some(self.read_only),
            &Stops::default(),
            || Ok(self.caller.clone()),
        )?;
        let admitted = e.admit_program(
            p,
            &reg.queued(Caller::Process, args, opts.priority, opts.deadline),
            Authority::Owner,
        )?;
        let at = RunsAt::Pinned(reg.checked.version);
        let rows = self
            .run(e, &admitted, at, opts, || {
                if due {
                    e.renew(&reg.checked.name);
                }
            })
            .map_err(|err| reg.checked.reported(entry, err))?;
        let value = reg.checked.encoded(entry, one(e, entry, rows.value))?;
        Ok(match entry.kind {
            Callable::Txn => InTxn::Pending(value),
            Callable::Query | Callable::Fn => InTxn::Rows(Evaluated {
                value,
                snapshot: rows.snapshot,
            }),
        })
    }
}

/// Returns the kind of root the callables of a registration with `header` are.
pub(super) fn root_kind(header: Option<&Header>) -> RootKind {
    match header {
        Some(h) if h.hides_new => RootKind::HidingQuery,
        _ => RootKind::Query,
    }
}

/// Returns the call of `entry` with `args` for `caller`, through its translation when it has
/// one, its arguments carried to the version the database is at, and its one root.
fn prepared(checked: &Checked, entry: &Entry, args: &[Val], caller: Val) -> (Prepared, Tm) {
    let (compiled, terms, body, vars, unit) = match &entry.served {
        Some(s) => (&s.compiled, &s.terms, s.body, &s.params, s.unit),
        None => (
            &checked.compiled,
            &entry.terms,
            entry.body,
            &entry.params,
            entry.unit,
        ),
    };
    let map = entry
        .served
        .as_ref()
        .map(|s| pinned::Versions::new(checked.schema(), s.schema()));
    let carried = |ty: &Ty, v: &Val| match &map {
        Some(m) => {
            pinned::carried(m, ty, v).expect("a carried value has a counterpart at both versions")
        }
        None => v.clone(),
    };
    let mut params: Vec<(Var, Val)> = vars
        .iter()
        .zip(entry.types.iter().zip(args))
        .filter_map(|(x, (ty, v))| x.map(|x| (x, carried(ty, v))))
        .collect();
    params.extend(unit.map(|u| (u, Val::record(Vec::new()))));
    let origin = CallOrigin::Registered {
        bundle: checked.name().to_owned(),
        query: i32::try_from(entry.row.ordinal).unwrap_or(i32::MAX),
    };
    let p = Prepared::called(
        compiled.clone(),
        terms.clone(),
        Normal::call(body, checked.header.as_ref()),
        params,
        caller,
        entry.writes,
        entry.retry,
        origin,
    )
    .with_pasts(entry.served.as_ref().map_or(&checked.pasts, |s| &s.pasts));
    (p, body)
}

/// Returns the one result of a call of `entry` among `rows`, the rows of its one item.
fn one<R: Runtime>(e: &Engine<R>, entry: &Entry, mut out: Vec<DynRows>) -> DynRows {
    out.pop().unwrap_or_else(|| {
        rows(
            e.schema(),
            entry.terms.ty(entry.body).clone(),
            vec![Val::record(Vec::new())],
        )
    })
}

/// One callable of a registration as a binding sees it, its types at the registration's version.
pub(super) struct Callee<'c> {
    pub(super) name: &'c str,
    pub(super) writes: bool,
    /// The id of the schema function an imported function calls.
    pub(super) function: Option<u64>,
    /// The `module::name` of that schema function.
    pub(super) function_name: Option<&'c str>,
    pub(super) names: &'c [String],
    pub(super) types: &'c [Ty],
    pub(super) result: &'c Ty,
}

impl Entry {
    /// Returns the type of the elements of a set result, else that of the result.
    fn element(&self) -> &Ty {
        match self.terms.ty(self.body) {
            Ty::Set(t) | Ty::NonEmpty(t) => t,
            t => t,
        }
    }

    fn callee(&self) -> Callee<'_> {
        Callee {
            name: &self.name,
            writes: self.writes,
            function: self.function,
            function_name: self.function_name.as_deref(),
            names: &self.names,
            types: &self.types,
            result: &self.result,
        }
    }
}

/// A call of a registration checked against its signature, for a task to run.
pub(super) struct Bound {
    /// Whether the call renews the bundle's lease once it starts.
    pub(super) due: bool,
    checked: Arc<Checked>,
    entry: usize,
}

impl<R: Runtime> Registered<R> {
    /// Returns the call of `ordinal` with `args` for `caller`, checked as
    /// [`call`](Registered::call) checks it, `in_txn` as [`Registered::admitted`] takes it.
    pub(super) fn bound(
        &self,
        e: &Entered<'_, R>,
        ordinal: u32,
        args: &[Val],
        caller: Val,
        in_txn: Option<bool>,
    ) -> Result<(Bound, Prepared), Error> {
        let AdmittedCall {
            prepared,
            renews: due,
            ..
        } = self.admitted(e, ordinal, args, in_txn, &Stops::default(), || Ok(caller))?;
        let bound = Bound {
            due,
            entry: ordinal as usize - 1,
            checked: self.checked.clone(),
        };
        Ok((bound, prepared))
    }

    /// Returns the registration `name` the engine serves.
    pub(super) fn served(handle: &Handle<R>, name: &str) -> Option<Registered<R>> {
        let e = handle.enter();
        e.registered
            .lock(&e.rt)
            .iter()
            .find(|c| c.name == name)
            .map(|c| Registered {
                engine: handle.downgrade(),
                checked: c.clone(),
            })
    }

    /// Returns this registration, failing with `Invalid` when checking it spent past the allowance
    /// of its text.
    pub(super) fn accepted(self) -> Result<Registered<R>, Error> {
        match self.checked.refused {
            Some(spent) => Err(Error::invalid(spent)),
            None => Ok(self),
        }
    }

    /// Returns the callable of `ordinal`.
    pub(super) fn callee(&self, ordinal: u32) -> Option<Callee<'_>> {
        Some(self.checked.entry(ordinal)?.callee())
    }

    /// Returns every callable of the registration with its ordinal, in ordinal order.
    pub(super) fn callees(&self) -> impl Iterator<Item = (u32, Callee<'_>)> {
        (1..).zip(self.checked.entries.iter().map(Entry::callee))
    }

    pub(super) fn schema(&self) -> &Arc<CommittedSchema> {
        self.checked.schema()
    }

    /// Returns the header of a bundle's registration.
    pub(super) fn header(&self) -> Option<&Header> {
        self.checked.header.as_ref()
    }

    /// Returns the call of `ordinal`, a callable of this registration, sent again only to return the
    /// recorded reply of its request: it renews no lease.
    pub(super) fn replayed(&self, ordinal: u32) -> Bound {
        Bound {
            due: false,
            entry: ordinal as usize - 1,
            checked: self.checked.clone(),
        }
    }

    /// Returns the audit's arguments hash of `args`, the BLAKE3-256 hash of their wire encodings
    /// concatenated in declared order. Refuses them unless they are the arguments of the callable
    /// of `ordinal`, each a value of its parameter's type.
    pub(super) fn arguments(&self, ordinal: u32, args: &[Val]) -> Result<[u8; 32], Error> {
        let entry = self
            .checked
            .entry(ordinal)
            .ok_or_else(|| Error::rejected(RejectReason::UnknownQuery))?;
        if args.len() != entry.params.len() {
            return Err(Error::malformed(format!(
                "`{}` takes {} arguments, not {}",
                entry.name,
                entry.params.len(),
                args.len()
            )));
        }
        let mut wire = Vec::new();
        for (i, (ty, v)) in entry.types.iter().zip(args).enumerate() {
            let what = || format!("argument {} of `{}`", i + 1, entry.name);
            super::wire::argument(self.checked.schema(), ty, v, &mut wire, what)?;
        }
        Ok(*blake3::hash(&wire).as_bytes())
    }
}

impl Bound {
    pub(super) fn name(&self) -> &str {
        &self.checked.name
    }

    pub(super) fn version(&self) -> u64 {
        self.checked.version
    }

    /// Returns whether the call is of a registered transaction, which completes as a commit
    /// whether or not it writes.
    pub(super) fn commits(&self) -> bool {
        matches!(self.checked.entries[self.entry].kind, Callable::Txn)
    }

    /// Returns `err`, the failure of the call, with a violation's report encoded at the version
    /// the registration is checked at.
    pub(super) fn reported(&self, err: Error) -> Error {
        self.checked
            .reported(&self.checked.entries[self.entry], err)
    }

    /// Returns the schema the registration is checked against.
    pub(super) fn schema(&self) -> &Arc<CommittedSchema> {
        self.checked.schema()
    }

    /// Returns the type of the elements [`Bound::result`] returns.
    pub(super) fn element(&self) -> &Ty {
        self.checked.entries[self.entry].element()
    }

    /// Returns the one result among `rows`, the rows of the call's one item, encoded at the
    /// version the registration is checked at.
    pub(super) fn result<R: Runtime>(
        &self,
        e: &Engine<R>,
        rows: Vec<DynRows>,
    ) -> Result<DynRows, Error> {
        let entry = &self.checked.entries[self.entry];
        self.checked.encoded(entry, one(e, entry, rows))
    }

    /// Returns `elems`, elements of type `ty` of the call's set result over `schema`, encoded at
    /// the version the registration is checked at.
    pub(super) fn elements(
        &self,
        schema: &Schema,
        ty: Ty,
        elems: Vec<Val>,
    ) -> Result<DynRows, Error> {
        let entry = &self.checked.entries[self.entry];
        self.checked.encoded(entry, rows(schema, ty, elems))
    }
}

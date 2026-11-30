use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ast::AdhocItem;
use adtb_lang::capability::RootKind;
use adtb_lang::check::{AdhocCommand, Bundles, Command, Compiled, Explained, Ref, check_adhoc_in};
use adtb_lang::kernel::{Const, Kind, Node, Terms, Tm, Var};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc};
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::schema::{Schema, Scope};
use adtb_lang::textual::Form;
use adtb_lang::types::{FnId, KeyCtors, RelRef, Ty};

use crate::exec::Val;
use crate::write::{self, Items, Outcome};

use super::cause::Broken;
use super::command;
use super::error::Error;
use super::server::Holds;
use super::stated::{self, Hashes, Placing};

/// The rows one item of ad hoc text returned, with their type.
#[derive(Debug)]
pub struct DynRows {
    ty: Ty,
    form: Form,
    rows: std::vec::IntoIter<Val>,
}

impl DynRows {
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
}

impl Iterator for DynRows {
    type Item = Result<Val, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(Ok)
    }
}

/// The normal forms of a text's items, and the kind of root they and its commands were
/// normalised as.
pub(super) struct Normal {
    items: Vec<Tm>,
    kind: RootKind,
}

impl Normal {
    pub fn new(items: Vec<Tm>, kind: RootKind) -> Normal {
        Normal { items, kind }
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
}

/// Why ad hoc items do not run.
pub(super) enum TextError {
    /// The checker refused them, in terms of what the schema holds.
    Checker(Error),
    Other(Error),
}

/// Ad hoc text and the items parsed from it.
pub(super) struct Parsed<'a> {
    text: &'a str,
    items: Vec<AdhocItem>,
}

impl Parsed<'_> {
    pub(super) fn items(&self) -> &[AdhocItem] {
        &self.items
    }

    pub(super) fn into_items(self) -> Vec<AdhocItem> {
        self.items
    }
}

/// The role a text was admitted for and the audit identity of the text.
#[derive(Clone, Debug)]
pub(super) struct Issuer {
    pub role: String,
    pub text: [u8; 32],
    /// The session sending the text.
    pub session: u64,
    /// What the role held when the text was last checked.
    pub holds: Option<Holds>,
}

impl Prepared {
    /// Returns `text` checked against `compiled`, each free name typed and bound by `params`, run
    /// for `caller`, refusing a version it states with another hash than `hash` gives.
    pub fn new(
        compiled: &Compiled,
        hash: &Hashes,
        bundles: &Bundles,
        text: &str,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, Error> {
        let parsed = Self::parsed(text)?;
        Self::of_items(compiled, hash, bundles, &parsed, params, caller)
    }

    /// Returns the items of `text`, reading no schema.
    pub(super) fn parsed(text: &str) -> Result<Parsed<'_>, Error> {
        let items = parse_adhoc(text, Options::default())
            .ok()
            .map_err(|ds| Error::invalid(messages(ds.iter().map(|d| &d.message))))?;
        Ok(Parsed { text, items })
    }

    /// Returns `parsed` checked as [`Prepared::new`] checks its text.
    pub(super) fn of_items(
        compiled: &Compiled,
        hash: &Hashes,
        bundles: &Bundles,
        parsed: &Parsed<'_>,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, Error> {
        Self::naming(compiled, hash, None, bundles, parsed, params, caller).map_err(|e| match e {
            TextError::Checker(e) | TextError::Other(e) => e,
        })
    }

    /// Returns `parsed` checked as [`Prepared::of_items`] does, its names finding only what
    /// `scope` holds when given.
    pub(super) fn naming(
        compiled: &Compiled,
        hash: &Hashes,
        scope: Option<&Scope>,
        bundles: &Bundles,
        parsed: &Parsed<'_>,
        params: &[(&str, Ty, Val)],
        caller: Val,
    ) -> Result<Prepared, TextError> {
        let items = parsed.items();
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
                "only queries, writes, transact blocks, temp relations and commands run as ad hoc \
                 text in process",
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
        let types: BTreeMap<String, Ty> = params
            .iter()
            .map(|(n, ty, _)| ((*n).to_owned(), ty.clone()))
            .collect();
        let mut named = Vec::new();
        let adhoc = check_adhoc_in(compiled, scope, items, &types, bundles, Some(&mut named))
            .map_err(|d| TextError::Checker(Error::diagnostics(d)))?;
        let functions = named
            .into_iter()
            .filter_map(|(_, r)| match r {
                Ref::Function(f) => Some(f),
                _ => None,
            })
            .collect();
        let normal = norm::adhoc(compiled, &adhoc)
            .map_err(|e| TextError::Other(Error::not_normal(e, Broken::AdhocNotNormal)))?;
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
            if let Command::Explain {
                analyze: true,
                target: Explained::Statement(t),
            } = &c.command
            {
                writes |= normal.terms().writes(*t);
            }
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
                command::outside_transaction(&c.command).map_err(TextError::Other)?;
            }
        }
        let (terms, items, commands, _) = normal.into_parts();
        Ok(Prepared {
            compiled: compiled.of_text(&adhoc),
            terms: Arc::new(terms),
            items: Normal::new(items, adhoc.kind()),
            commands,
            params: bound,
            functions,
            caller,
            writes,
            retry,
            deferrable,
            issuer: None,
        })
    }

    /// Returns the functions the text names.
    pub(super) fn functions(&self) -> &BTreeSet<FnId> {
        &self.functions
    }

    /// Returns the schema the text's terms name declarations of.
    pub fn schema(&self) -> &Arc<CommittedSchema> {
        self.compiled.shared_schema()
    }

    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    pub fn items(&self) -> &[Tm] {
        &self.items.items
    }

    pub fn roots(&self) -> Items<'_> {
        Items::new(&self.items.items, self.items.kind)
    }

    pub fn commands(&self) -> &[AdhocCommand] {
        &self.commands
    }

    pub fn params(&self) -> &[(Var, Val)] {
        &self.params
    }

    pub fn caller(&self) -> &Val {
        &self.caller
    }

    /// Returns the bytes the text's terms, their text literals and bound parameters hold.
    pub fn bytes(&self) -> usize {
        let literals: usize = self
            .terms
            .iter()
            .map(|n| match &n.kind {
                Kind::Const(Const::Text(t)) => t.len(),
                _ => 0,
            })
            .sum();
        self.terms.len() * size_of::<Node>()
            + size_of_val(self.terms.vars())
            + literals
            + self.params.iter().map(|(_, v)| v.size()).sum::<usize>()
    }

    /// Returns the rows of each item of `outcomes`, one outcome per item, that yields a result,
    /// each of `commands`, by the number of items before it, at its place among them.
    pub fn results(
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
            match ty {
                Ty::Change | Ty::Unit => {}
                Ty::Record(fs) if fs.is_empty() => {}
                Ty::Set(elem) | Ty::NonEmpty(elem) => {
                    let elements =
                        write::elements(o.result).map_err(|b| Error::internal(Broken::Write(b)))?;
                    out.push(rows(schema, elem.as_ref().clone(), elements));
                }
                _ => out.push(rows(schema, ty.clone(), vec![o.result])),
            }
        }
        out.extend(commands.map(|(_, rows)| rows));
        Ok(out)
    }
}

/// Returns `rows`, each a value of `ty`.
pub(super) fn rows(schema: &Schema, ty: Ty, rows: Vec<Val>) -> DynRows {
    DynRows {
        form: Form::of(schema, &ty),
        ty,
        rows: rows.into_iter(),
    }
}

fn messages<'a>(ms: impl Iterator<Item = &'a String>) -> String {
    ms.map(String::as_str).collect::<Vec<_>>().join("\n")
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
        | Ty::Change => false,
    }
}

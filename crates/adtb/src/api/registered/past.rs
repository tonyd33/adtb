//! The `at` blocks of a registration pinned at a version before the one it is checked at.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use adtb_lang::ast::{Expr, Import, Version};
use adtb_lang::capability::RootKind;
use adtb_lang::check::{Pasts, check_past_in};
use adtb_lang::kernel::{Apart, Terms};
use adtb_lang::norm::{self, NormalProgram};
use adtb_lang::permission::ReadNeeds;
use adtb_lang::reads;
use adtb_lang::signature;
use adtb_lang::span::Diag;
use adtb_lang::translate::Pinned;
use adtb_lang::types::Ty;

use super::super::error::Error;
use super::check::not_normal;
use super::{Entry, Over, Pins, unserved};

/// The bodies of the `at` blocks of one registration checked over `over` that pin an earlier
/// version, each typed at the version it pins.
pub(super) struct Past<'a, 'o> {
    over: &'a Over<'o>,
    imports: &'a [Import],
    kind: RootKind,
    pins: RefCell<Pins>,
    programs: RefCell<BTreeMap<u64, Arc<NormalProgram>>>,
    /// What each body reads, as the requirements at the version checked at.
    needs: RefCell<Vec<(Apart, ReadNeeds)>>,
    /// The first failure that is no refusal of the text.
    fault: RefCell<Option<Error>>,
}

impl<'a, 'o> Past<'a, 'o> {
    pub(super) fn new(over: &'a Over<'o>, imports: &'a [Import], kind: RootKind) -> Self {
        Past {
            over,
            imports,
            kind,
            pins: RefCell::new(Pins::default()),
            programs: RefCell::default(),
            needs: RefCell::default(),
            fault: RefCell::default(),
        }
    }

    /// Returns the failure met that is no refusal of the text, if any.
    pub(super) fn fault(&self) -> Option<Error> {
        self.fault.borrow_mut().take()
    }

    /// Returns the normal program of each version a body was typed at.
    pub(super) fn programs(&self) -> Vec<(u64, Arc<NormalProgram>)> {
        let programs = self.programs.borrow();
        programs.iter().map(|(v, p)| (*v, p.clone())).collect()
    }

    /// Returns what each body kept apart in `terms` reads.
    pub(super) fn needs(&self, terms: &Terms) -> Vec<ReadNeeds> {
        let needs = self.needs.borrow();
        (terms.aparts())
            .filter_map(|(b, _)| {
                needs
                    .iter()
                    .find(|(a, _)| Arc::ptr_eq(a.terms(), b.terms()))
            })
            .map(|(_, n)| n.clone())
            .collect()
    }

    /// Record `e`, returning the diagnostic the checker stops at.
    fn faulted(&self, e: Error, at: &Expr) -> Diag {
        let d = Diag::new(at.span, e.to_string());
        self.fault.borrow_mut().get_or_insert(e);
        d
    }
}

impl Pasts for Past<'_, '_> {
    fn apart(
        &self,
        instant: bool,
        pins: &Version,
        body: &Expr,
    ) -> Result<Option<(Apart, Ty)>, Diag> {
        let failed = |why: String| Diag::new(body.span, why);
        if pins.number >= self.over.source.version() {
            return Ok(None);
        }
        let pin = match self.pins.borrow_mut().at(self.over, pins.number) {
            Ok(Some(pin)) => pin,
            Ok(None) => return Ok(None),
            Err(e) => return Err(self.faulted(e, body)),
        };
        let vis = signature::visible(pin.compiled.schema(), self.imports).map_err(failed)?;
        let q = check_past_in(&pin.compiled, vis, (instant, pins), body)?;
        let (reads, present) = match (
            reads::of(&pin.compiled, q.source()),
            reads::present(&pin.compiled, q.source()),
        ) {
            (Ok(reads), Ok(present)) => (reads, present),
            (Err(s), _) | (_, Err(s)) => return Err(failed(s.to_string())),
        };
        let normal = norm::query_as(&pin.compiled, &q, self.kind)
            .map_err(|e| self.faulted(not_normal(e), body))?;
        let schema = pin.compiled.shared_schema();
        let translated = Pinned::new(
            schema,
            &pin.source,
            self.over.compiled,
            self.over.source,
            false,
        )
        .and_then(|p| p.query_split(&normal, (&present, &reads), Some(schema)));
        let (q, needs) = match translated.map_err(|r| unserved(r, "", false)) {
            Ok(t) => t,
            Err(Ok(u)) => {
                return Err(failed(format!(
                    "an `at` block pinned at version {} has no type at version {}: {u}",
                    pins.number,
                    self.over.source.version()
                )));
            }
            Err(Err(Ok((_, spent)))) => return Err(failed(spent.to_string())),
            Err(Err(Err(b))) => return Err(self.faulted(Error::internal(*b), body)),
        };
        let (apart, ty) = (q.terms().aparts().next())
            .map(|(a, t)| (a.clone(), t.clone()))
            .expect("a translated read of the past keeps its body apart");
        if !self.programs.borrow().contains_key(&pins.number) {
            let program =
                norm::program(&pin.compiled).map_err(|e| self.faulted(not_normal(e), body))?;
            (self.programs.borrow_mut()).insert(pins.number, Arc::new(program));
        }
        self.needs.borrow_mut().push((apart.clone(), needs));
        Ok(Some((apart, ty)))
    }
}

impl Entry {
    /// Returns `reads` with what its reads of the past typed at an earlier version read.
    pub(super) fn needs(&self, mut reads: ReadNeeds) -> ReadNeeds {
        for p in &self.past {
            reads.union(p.clone());
        }
        reads
    }
}

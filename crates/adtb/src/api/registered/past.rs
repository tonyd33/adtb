//! The `at` blocks of a text pinned at a version before the one it is checked at.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use adtb_lang::ast::{Expr, Import};
use adtb_lang::capability::RootKind;
use adtb_lang::check::{AtBlock, BodyApart, Pasts};
use adtb_lang::kernel::{Apart, Terms};
use adtb_lang::norm::{self, NormalProgram};
use adtb_lang::permission::ReadNeeds;
use adtb_lang::schema::Scope;
use adtb_lang::span::{Diag, DiagKind, Span};
use adtb_lang::translate::{LogVersion, Unkept, kept_apart};

use super::super::error::Error;
use super::check::not_normal;
use super::{Entry, Over, Pins, unserved};

/// The bodies of the `at` blocks of one text checked over `over` that pin an earlier version, each
/// typed at the version it pins.
pub(in crate::api) struct Past<'a, 'o> {
    over: &'a Over<'o>,
    /// What the text imports; for ad hoc text none, its names finding what `scope` holds when
    /// given.
    imports: Option<&'a [Import]>,
    scope: Option<&'a Scope>,
    kind: RootKind,
    pins: RefCell<Pins>,
    programs: RefCell<BTreeMap<u64, Arc<NormalProgram>>>,
    /// What each body reads, as the requirements at the version checked at.
    needs: RefCell<Vec<(Apart, ReadNeeds)>>,
    /// The first failure that is no refusal of the text.
    fault: RefCell<Option<Error>>,
}

impl<'a, 'o> Past<'a, 'o> {
    pub(in crate::api) fn new(
        over: &'a Over<'o>,
        imports: Option<&'a [Import]>,
        kind: RootKind,
    ) -> Self {
        Past {
            over,
            imports,
            scope: None,
            kind,
            pins: RefCell::new(Pins::default()),
            programs: RefCell::default(),
            needs: RefCell::default(),
            fault: RefCell::default(),
        }
    }

    /// Returns these pasts with each body's names finding only what `scope` holds at its version.
    pub(in crate::api) fn scoped(self, scope: Option<&'a Scope>) -> Self {
        Past { scope, ..self }
    }

    /// Returns the failure met that is no refusal of the text, if any.
    pub(in crate::api) fn fault(&self) -> Option<Error> {
        self.fault.borrow_mut().take()
    }

    /// Returns the normal program of each version a body was typed at.
    pub(in crate::api) fn programs(&self) -> Vec<(u64, Arc<NormalProgram>)> {
        let programs = self.programs.borrow();
        programs.iter().map(|(v, p)| (*v, p.clone())).collect()
    }

    /// Returns what each body kept apart in `terms` reads. Fail with an internal error on a body
    /// these pasts did not keep apart.
    pub(in crate::api) fn needs(&self, terms: &Terms) -> Result<Vec<ReadNeeds>, Error> {
        let needs = self.needs.borrow();
        (terms.aparts())
            .map(|(b, _)| match needs.iter().find(|(a, _)| a == b) {
                Some((_, n)) => Ok(n.clone()),
                None => Err(Error::diagnostics(vec![Diag {
                    span: Span::default(),
                    message: format!(
                        "an `at` block pinned at version {} is not one its check kept apart",
                        b.version()
                    ),
                    kind: DiagKind::Internal,
                }])),
            })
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
    fn apart(&self, block: &AtBlock<'_>) -> Result<Option<BodyApart>, Diag> {
        let AtBlock { pins, body, .. } = *block;
        let failed = |why: String| Diag::new(body.span, why);
        if pins.number >= self.over.source.version() {
            return Ok(None);
        }
        let pin = match self.pins.borrow_mut().at(self.over, pins.number) {
            Ok(Some(pin)) => pin,
            Ok(None) => return Ok(None),
            Err(e) => return Err(self.faulted(e, body)),
        };
        let kept = kept_apart(
            &LogVersion {
                compiled: self.over.compiled,
                source: self.over.source,
            },
            &LogVersion {
                compiled: &pin.compiled,
                source: &pin.source,
            },
            self.imports,
            self.scope,
            self.kind,
            block,
        );
        let kept = match kept {
            Ok(kept) => kept,
            Err(Unkept::Refused(d)) => return Err(d),
            Err(Unkept::NotNormal(e)) => return Err(self.faulted(not_normal(e), body)),
            Err(Unkept::Untranslated(r)) => match unserved(r, "", false) {
                Ok(u) => {
                    return Err(failed(format!(
                        "an `at` block pinned at version {} has no type at version {}: {u}",
                        pins.number,
                        self.over.source.version()
                    )));
                }
                Err(Ok((_, spent))) => return Err(failed(spent.to_string())),
                Err(Err(b)) => return Err(self.faulted(Error::internal(*b), body)),
            },
        };
        if !self.programs.borrow().contains_key(&pins.number) {
            let program =
                norm::program(&pin.compiled).map_err(|e| self.faulted(not_normal(e), body))?;
            (self.programs.borrow_mut()).insert(pins.number, Arc::new(program));
        }
        self.needs
            .borrow_mut()
            .push((kept.apart.body.clone(), kept.needs));
        Ok(Some(kept.apart))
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

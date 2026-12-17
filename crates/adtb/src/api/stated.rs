//! The schema versions a text states for its reads of the past and its file scans.

use std::sync::Arc;

use adtb_lang::ast::BundleHeader;
use adtb_lang::kernel::{Kind, Prim, Terms};
use adtb_lang::span::{Diag, Span};

use crate::catalog::{self, Hash, VersionHash};

use super::error::Error;

/// How a call fails whose read of a version's stored hash failed.
type Unread = Arc<dyn Fn(catalog::Error) -> Error + Send + Sync>;

/// The hash of each version of the log, failing a call whose read of one fails.
#[derive(Clone)]
pub(super) struct Hashes {
    hash: VersionHash,
    unread: Unread,
}

impl Hashes {
    /// Returns `hash`, a call whose read of it fails with `e` failing with `unread(e)`.
    pub(super) fn new(
        hash: VersionHash,
        unread: impl Fn(catalog::Error) -> Error + Send + Sync + 'static,
    ) -> Hashes {
        Hashes {
            hash,
            unread: Arc::new(unread),
        }
    }

    /// Returns the hash of the version the log is at.
    pub(super) fn get(&self) -> Result<Hash, Error> {
        self.hash.get().map_err(|e| (self.unread)(e))
    }

    /// Returns the hash of version `v`, `None` past the log's.
    pub(super) fn at(&self, v: u64) -> Result<Option<Hash>, Error> {
        self.hash.at(v).map_err(|e| (self.unread)(e))
    }

    pub(super) fn version(&self) -> u64 {
        self.hash.version()
    }

    /// Returns the hashes of the log up to version `v`.
    ///
    /// Preconditions: `v` is at most [`Hashes::version`].
    pub(super) fn upto(&self, v: u64) -> Hashes {
        Hashes {
            hash: self.hash.upto(v),
            unread: self.unread.clone(),
        }
    }
}

/// Where the refusal of a version terms state is placed.
#[derive(Clone, Copy, Debug)]
pub(super) enum Placing<'a> {
    /// At each version, in the text the terms were checked from.
    Stated(&'a str),
    /// At the span of the text given, for terms checked from text the engine wrote for what
    /// that text states there.
    At(&'a str, Span),
}

/// Refuse a version an `at` block or a file scan of `terms` states without its hash, past the
/// log, or with a hash other than the log's, read from `hash`, the hash of the version the
/// database is at, at the line and column `placing` gives.
pub(super) fn held(terms: &Terms, hash: &Hashes, placing: Placing<'_>) -> Result<(), Error> {
    for node in terms.iter() {
        let (what, v) = match &node.kind {
            Kind::At { pins: Some(v), .. } | Kind::AtApart { pins: Some(v), .. } => {
                ("an `at` block", v)
            }
            Kind::Prim(Prim::ReadFile { pins: Some(v), .. }, _) => ("a file scan", v),
            _ => continue,
        };
        let (src, at) = match placing {
            Placing::Stated(src) => (src, v.site().span()),
            Placing::At(src, at) => (src, at),
        };
        let refused = |d: Diag| Err(Error::diagnostic(d, src));
        let Some(stated) = v.hash() else {
            return refused(Diag::new(
                at,
                format!("{what} states its pinned version's hash"),
            ));
        };
        let Some(logged) = hash.at(v.number())? else {
            return refused(unheld(at, what, v.number(), hash.version()));
        };
        if logged != *stated {
            return refused(differs(at, what, v.number(), &hex(stated), &hex(&logged)));
        }
    }
    Ok(())
}

/// Returns the refusal of `what`, at `at`, pinning version `v` with hash `stated`, which the log
/// holds with hash `logged`.
pub(super) fn differs(at: Span, what: &str, v: u64, stated: &str, logged: &str) -> Diag {
    Diag::new(
        at,
        format!(
            "{what} pins version {v} with hash {stated}, and the log's version {v} has hash \
             {logged}"
        ),
    )
}

/// Returns the refusal of `what`, at `at`, pinning version `v`, past the log's version `now`.
pub(super) fn unheld(at: Span, what: &str, v: u64, now: u64) -> Diag {
    Diag::new(
        at,
        format!("{what} pins version {v}, which the log does not hold: it is at version {now}"),
    )
}

/// Where a bundle file's header states the version it pins, and its catalog version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PinSites {
    at: Span,
    catalog: Option<(u64, Span)>,
}

impl PinSites {
    pub(super) fn of(h: &BundleHeader) -> PinSites {
        PinSites {
            at: h.pins.span,
            catalog: h.catalog.as_ref().map(|v| (v.number, v.span)),
        }
    }

    /// Refuse a catalog version the header states, for bundle `name`.
    pub(super) fn no_catalog(self, name: &str) -> Result<(), Diag> {
        match self.catalog {
            Some((v, at)) => Err(Diag::new(
                at,
                format!(
                    "bundle {name} pins catalog version {v}, and this engine's catalog has no \
                     versions"
                ),
            )),
            None => Ok(()),
        }
    }

    pub(super) fn at(self) -> Span {
        self.at
    }
}

/// Returns `bytes` as lowercase hex digits.
pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

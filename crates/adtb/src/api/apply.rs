//! The `apply migrations` command: a set of migration files checked against the log, then
//! applied by opening the database file again with them, as an open applies the migrations it is
//! given, while calls wait.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_file::{Files, Refused};
use adtb_lang::ast::{self, AdhocItem};
use adtb_lang::check::Command;

use crate::runtime::Runtime;

use super::error::RejectReason;
use super::stop::Stops;
use super::text::{DynRows, Parsed, Prepared};
use super::{CallOptions, Database, Engine, Error};

/// The claim of the one `apply migrations` running on a database, released when dropped.
pub(super) struct Applying(Arc<AtomicBool>);

impl Drop for Applying {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Returns whether the items of `parsed` hold the command `apply migrations`.
pub(super) fn presented(parsed: &Result<Parsed<'_>, Error>) -> bool {
    parsed.as_ref().is_ok_and(|parsed| {
        parsed
            .items()
            .iter()
            .any(|i| matches!(i, AdhocItem::Command(ast::Command::ApplyMigrations(_), _)))
    })
}

/// Returns the paths of `p` when it is one `apply migrations` alone, `None` when it holds none.
///
/// Fail with `Invalid` when `p` holds it beside another item.
pub(super) fn paths(p: &Prepared) -> Result<Option<Vec<String>>, Error> {
    let applies = |c: &Command| matches!(c, Command::ApplyMigrations(_));
    match (p.items(), p.commands()) {
        ([], [c]) if let Command::ApplyMigrations(paths) = &c.command => Ok(Some(paths.clone())),
        (_, commands) if commands.iter().any(|c| applies(&c.command)) => Err(Error::invalid(
            "`apply migrations` runs as a text of its own",
        )),
        _ => Ok(None),
    }
}

/// Returns the number a migration file's name states: the decimal digits its name starts with.
fn number(path: &str) -> Result<u64, Error> {
    let name = std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
        Error::invalid(format!(
            "the migration file `{path}` is not named by its number"
        ))
    })
}

impl<R: Runtime> Engine<R> {
    /// Returns the text of the one file at `path`, read within the file roots when `confined`.
    ///
    /// Fail with `Denied` when a confined `path` lies outside the file roots, and with `BadInput`
    /// when `path` names no file, or several, or one that does not read as UTF-8 text.
    pub(super) fn read_text(&self, path: &str, confined: bool) -> Result<String, Error> {
        let bad = |detail: String| {
            Error::rejected(RejectReason::BadInput {
                source: path.to_owned(),
                line: 0,
                detail,
            })
        };
        let files = self.db.files();
        let found = if confined {
            files.read_confined(path).map_err(|refused| match refused {
                Refused::Outside(file) => Error::rejected(RejectReason::Denied {
                    detail: format!("file `{file}` is outside file_roots"),
                }),
                Refused::Unreadable(detail) => bad(detail),
            })?
        } else {
            files.read(path).map_err(bad)?
        };
        let [(_, bytes)] = found.as_slice() else {
            return Err(bad(format!(
                "names {} files; the command reads one",
                found.len()
            )));
        };
        String::from_utf8(bytes.clone()).map_err(|e| bad(format!("not UTF-8 text: {e}")))
    }

    /// Claim the one `apply migrations` of this database.
    ///
    /// Fail with `MigrationInProgress` while another holds it, and with the refusal of a call
    /// within work of the calling thread, whose end it would wait for.
    fn claim_applying(&self) -> Result<Applying, Error> {
        let refused = self.db.outside_own_work("the database open");
        refused.map_err(|e| self.refused_call(e))?;
        self.applying
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Applying(self.applying.clone()))
            .map_err(|_| Error::rejected(RejectReason::MigrationInProgress))
    }
}

impl<R: Runtime> Database<R> {
    /// Claim the one `apply migrations` of the database, before the call that runs it waits.
    ///
    /// Fail as [`Engine::claim_applying`] does.
    pub(super) fn claim_applying(&self) -> Result<Applying, Error> {
        self.engine.enter().claim_applying()
    }

    /// Run `apply migrations` of the files at `paths`, holding `claim`, unless `stops` stops it
    /// before it has its moment. Returns one row of `catalog::migrations` per version it produced.
    pub(super) fn apply_migrations(
        &self,
        paths: &[String],
        claim: Applying,
        stops: &Stops<'_>,
    ) -> Result<Vec<DynRows>, Error> {
        let produced = {
            let e = self.engine.enter();
            let _running = e.db.running("apply migrations");
            let mut set = Vec::with_capacity(paths.len());
            for path in paths {
                set.push((number(path)?, e.read_text(path, false)?));
            }
            e.switch_applying(&set, stops)?
        };
        drop(claim);
        let versions: Vec<String> = produced
            .map(|v| format!("m.version == catalog::migrations.key({v})"))
            .collect();
        let text = if versions.is_empty() {
            "from m in catalog::migrations where false select m".to_owned()
        } else {
            format!(
                "from m in catalog::migrations where {} select m",
                versions.join(" or ")
            )
        };
        Ok(self.query_text(&text, &[], &CallOptions::default())?.items)
    }
}

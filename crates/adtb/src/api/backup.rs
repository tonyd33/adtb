//! The commands `backup` and `restore`, and the test restore that proves a backup.

use adtb_lang::check::Command;
use adtb_lang::schema::Schema;
use adtb_lang::textual::print;
use adtb_lang::types::{Base, Fields, Ty};

use crate::catalog::Dormant;
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Local, Stop};
use adtb_store::storage::{
    self, BackupError, BackupRun, Envelope, Manifest, Passphrase, Point, Proved,
};

use adtb_sys::panics::{Inside, inside};

use super::cause::Failure;
use super::command::Running;
use super::error::{FatalReason, RejectReason};
use super::statements::Refusal;
use super::text::{DynRows, Prepared, rows};
use super::{
    Database, Engine, Entered, Error, Log, OpenError, OpenOptions, Position, TxnId, entry,
};

/// The catalog version of this engine's edition.
pub(super) const CATALOG_VERSION: u64 = 12;

/// Where a backup lives: a file system path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveTarget(String);

impl ArchiveTarget {
    /// Returns the target at `path`. Refuses a path with a URL scheme.
    pub fn path(path: impl AsRef<std::path::Path>) -> Result<ArchiveTarget, Error> {
        let text = path.as_ref().to_string_lossy().into_owned();
        refuse_scheme(&text)?;
        Ok(ArchiveTarget(text))
    }
}

/// The state a restore yields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestorePoint {
    /// The latest the source reaches.
    Latest,
    Position(Position),
    /// The state as committed at an instant, in microseconds since the Unix epoch.
    Instant(i64),
    /// The state just before a schema version.
    Version(u64),
}

/// How far a backup is proven.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    /// A test restore rebuilt the database and the full verification found nothing.
    Proven,
    /// The test restore found these, or the backup lists pages it copied damaged.
    Failed(Vec<String>),
    /// No test restore finished, or `function` is a host function verification needed and lacked.
    Unproven { function: Option<String> },
}

fn refuse_scheme(target: &str) -> Result<(), Error> {
    if let Some((scheme, _)) = target.split_once("://")
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return Err(Error::invalid(format!(
            "`{target}`: a backup target is a file system path, not a `{scheme}` URL"
        )));
    }
    Ok(())
}

pub(super) fn refused(e: BackupError) -> Error {
    match e {
        BackupError::Occupied(target) => {
            Error::invalid(format!("the backup target `{target}` holds files"))
        }
        BackupError::OtherHistory(target) => Error::invalid(format!(
            "the last backup of the chain at `{target}` was not taken of this file, or was taken \
             after the copy this file was put back from: back up to a new target"
        )),
        BackupError::Forgotten(target) => Error::invalid(format!(
            "this file no longer lists the history the last backup of the chain at `{target}` ends \
             in: back up to a new target"
        )),
        BackupError::Exists(path) => Error::invalid(format!("the restore path `{path}` exists")),
        BackupError::Absent(source) => Error::invalid(format!("no backup is at `{source}`")),
        BackupError::Damaged { part } => Error::rejected(RejectReason::BackupDamaged { part }),
        BackupError::UnknownFormat(format) => {
            Error::invalid(format!("this engine does not read backup format {format}"))
        }
        BackupError::FileFormat(e) => Error::invalid(super::corrupt(e).to_string()),
        BackupError::OtherKind(kind) => {
            Error::invalid(format!("this engine does not restore a {kind}"))
        }
        BackupError::KeyMismatch { encrypted: true } => {
            Error::invalid("the dump is encrypted: its restore needs a passphrase".to_owned())
        }
        BackupError::KeyMismatch { encrypted: false } => Error::invalid(
            "the source is not an encrypted dump: its restore takes no passphrase".to_owned(),
        ),
        BackupError::Stopped | BackupError::Quarantined => {
            Error::invalid("the backup stopped".to_owned())
        }
        BackupError::Io { what, error } => Error::storage(Failure::File { path: what, error }),
        BackupError::Uncovered { archive, end } => Error::invalid(format!(
            "no run of the log archive `{archive}` holds the log of the backup, which ends at \
             {end}: a restore without the archive yields that point"
        )),
        BackupError::Forked { runs: [one, two] } => Error::invalid(format!(
            "the runs `{one}` and `{two}` of the log archive hold the log of the backup and go on in \
             different histories: restore to a position before they part, or without the archive"
        )),
        BackupError::Superseded { end } => Error::invalid(format!(
            "the run of the log archive that holds the log of the backup ends at {end}, and \
             the log goes on past it, in a later run or after a compaction in the archive of the \
             new file: restore to position {end} for the end of that run, or a later backup"
        )),
        BackupError::OtherLife(at) => Error::off_history(at, false),
        BackupError::Unreachable { oldest, newest } => {
            Error::rejected(RejectReason::RestorePointUnavailable {
                oldest: oldest.into(),
                newest: newest.into(),
            })
        }
        BackupError::Unreadable(e) => Error::storage(Failure::Page(e)),
    }
}

fn manifest_row(schema: &Schema, manifest: &str) -> DynRows {
    let ty = Ty::Record(Fields::new([("manifest".into(), Ty::Base(Base::Text))]));
    let row = Val::record(vec![Val::text(manifest)]);
    rows(schema, ty, vec![row])
}

fn log_dir_of(options: &OpenOptions, path: &str) -> Result<String, Error> {
    Ok(options.restore_storage(path)?.log_dir())
}

/// What a restore wrote: the manifest of its source, the pages a backup lists as copied damaged,
/// and each grant of the restored file that is dormant.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Restored {
    pub manifest: String,
    pub damaged: Vec<u64>,
    pub dormant: Vec<Dormant>,
    /// The end of a restored backup's log and the instant of its last commit, in microseconds.
    pub reached: Option<(Position, i64)>,
}

fn restored<R: Runtime>(
    rt: &R,
    source: &str,
    phrase: Option<&Passphrase>,
    path: &str,
    to: RestorePoint,
    options: &OpenOptions,
    _marked: &Inside,
) -> Result<Restored, Error> {
    refuse_scheme(source)?;
    refuse_scheme(path)?;
    let log_dir = log_dir_of(options, path)?;
    if storage::is_dump(rt, source).map_err(refused)? {
        let (manifest, dormant) = super::dump::restore_dump(rt, source, phrase, path, to, options)?;
        return Ok(Restored {
            manifest: manifest.text(),
            damaged: Vec::new(),
            dormant,
            reached: None,
        });
    }
    storage::check_backup(rt, source).map_err(refused)?;
    if phrase.is_some() {
        return Err(refused(BackupError::KeyMismatch { encrypted: false }));
    }
    let archive = options.archive_dir();
    let point = match to {
        RestorePoint::Latest => Point::Latest,
        RestorePoint::Position(p) => Point::Position(p.stored()),
        RestorePoint::Instant(micros) => match u64::try_from(micros) {
            Ok(micros) => Point::Time(micros.saturating_mul(1000).saturating_add(999)),
            Err(_) => Point::Time(0),
        },
        RestorePoint::Version(v) => Point::Before(v),
    };
    let (manifest, reached) =
        storage::restore_to(rt, source, path, &log_dir, archive.as_deref(), point)
            .map_err(refused)?;
    Ok(Restored {
        manifest: manifest.text(),
        damaged: manifest.damaged.iter().map(|pid| pid.get()).collect(),
        dormant: Vec::new(),
        reached: Some((
            reached.end.into(),
            i64::try_from(reached.at / 1000).unwrap_or(i64::MAX),
        )),
    })
}

fn restore_checked<R: Runtime>(
    rt: &R,
    source: &str,
    path: &str,
    options: &OpenOptions,
) -> Result<Manifest, Error> {
    storage::restore_file(rt, source, path, &log_dir_of(options, path)?).map_err(refused)
}

/// Restore the backup at `archive` as the new database file `path` of runtime `rt`. Returns the
/// pages its manifest lists as copied damaged.
pub fn restore_in<R: Runtime>(
    rt: R,
    archive: &ArchiveTarget,
    path: &str,
    to: RestorePoint,
    options: &OpenOptions,
) -> Result<Vec<u64>, Error> {
    entry(move |marked| Ok(restored(&rt, &archive.0, None, path, to, options, marked)?.damaged))
}

/// Restore `archive` as [`restore_in`] does, an encrypted dump under `phrase`. Returns what the
/// restore wrote.
#[doc(hidden)]
pub fn restore_report_in<R: Runtime>(
    rt: R,
    archive: &ArchiveTarget,
    phrase: Option<&Passphrase>,
    path: &str,
    to: RestorePoint,
    options: &OpenOptions,
) -> Result<Restored, Error> {
    entry(move |marked| restored(&rt, &archive.0, phrase, path, to, options, marked))
}

/// Restore the backup at `archive` as the new database file at `path`. A relative `archive` and
/// `path` both resolve against the working directory. Returns what the restore wrote and where the
/// restored log ends.
#[cfg(target_os = "linux")]
pub fn restore(
    archive: &ArchiveTarget,
    path: impl AsRef<std::path::Path>,
    to: RestorePoint,
    options: OpenOptions,
) -> Result<Restored, Error> {
    restore_decrypted(archive, path, to, options, None)
}

/// Restore `archive` as [`restore`] does, an encrypted dump under `phrase`. Returns what the
/// restore wrote.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn restore_decrypted(
    archive: &ArchiveTarget,
    path: impl AsRef<std::path::Path>,
    to: RestorePoint,
    options: OpenOptions,
    phrase: Option<&Passphrase>,
) -> Result<Restored, Error> {
    entry(|marked| {
        let (rt, path) = host_runtime(path.as_ref(), &options)?;
        let source = std::path::absolute(&archive.0).map_err(Error::invalid)?;
        let source = source.to_string_lossy();
        restored(&rt, &source, phrase, &path, to, &options, marked)
    })
}

/// Returns the host's runtime, and `path` as an absolute path it can open.
#[cfg(target_os = "linux")]
pub(super) fn host_runtime(
    path: &std::path::Path,
    options: &OpenOptions,
) -> Result<(adtb_sys::os::OsRuntime, String), Error> {
    let absolute = std::path::absolute(path).map_err(Error::invalid)?;
    let dir = absolute.parent().unwrap_or(std::path::Path::new("/"));
    let sized = super::Sized::of(options, adtb_sys::os::host).map_err(Error::invalid)?;
    let rt = super::os_runtime(dir, sized.workers());
    Ok((rt, absolute.to_string_lossy().into_owned()))
}

/// Rebuild the backup at `archive` in its scratch directory and run the full verification on the
/// result, recording what it found beside the manifest. A part that fails its check is an error.
///
/// `options` is what the database opens with for the test: its host functions above all.
pub fn prove_in<R: Runtime>(
    rt: R,
    archive: &ArchiveTarget,
    log: &Log,
    options: &OpenOptions,
) -> Result<Proof, Error> {
    entry(move |marked| proved(&rt, archive, log, options, marked))
}

fn proved<R: Runtime>(
    rt: &R,
    archive: &ArchiveTarget,
    log: &Log,
    options: &OpenOptions,
    _marked: &Inside,
) -> Result<Proof, Error> {
    let source = archive.0.as_str();
    storage::read_manifest(rt, source).map_err(refused)?;
    let (manifest, text) = match storage::check_backup(rt, source) {
        Err(e @ BackupError::Damaged { .. }) => {
            storage::withdraw_proof(rt, source).map_err(refused)?;
            return Err(refused(e));
        }
        checked => checked.map_err(refused)?,
    };
    let hash = storage::manifest_hash(&text);
    let scratch = storage::make_scratch(rt, source).map_err(refused)?;
    let file = storage::scratch_file(&scratch);
    if let Err(e) = restore_checked(rt, source, &file, options) {
        storage::remove_scratch(rt, &scratch).ok();
        return Err(e);
    }
    let proved = test_restore(rt, &file, log, options, &manifest);
    storage::remove_scratch(rt, &scratch).map_err(refused)?;
    let proved = proved?;
    storage::write_proof(rt, source, &hash, &proved).map_err(refused)?;
    Ok(proof_of(proved))
}

/// Prove the backup at `archive` as [`prove_in`] does, under the host's runtime.
#[cfg(target_os = "linux")]
pub fn prove(archive: &ArchiveTarget, log: &Log, options: &OpenOptions) -> Result<Proof, Error> {
    entry(|_| {
        let (rt, source) = host_runtime(std::path::Path::new(&archive.0), options)?;
        prove_in(rt, &ArchiveTarget(source), log, options)
    })
}

/// Returns how far the proof file beside the manifest at `archive` proves it. A proof file torn,
/// absent or naming another manifest proves nothing.
pub fn proof_in<R: Runtime>(rt: &R, archive: &ArchiveTarget) -> Result<Proof, Error> {
    entry(|marked| proof(rt, archive, marked))
}

fn proof<R: Runtime>(rt: &R, archive: &ArchiveTarget, _marked: &Inside) -> Result<Proof, Error> {
    let (_, text) = storage::read_chain(rt, &archive.0).map_err(refused)?;
    let hash = storage::manifest_hash(&text);
    let proved = storage::read_proof(rt, &archive.0, &hash).map_err(refused)?;
    Ok(proved.map_or(Proof::Unproven { function: None }, proof_of))
}

fn proof_of(proved: Proved) -> Proof {
    match proved {
        Proved::Proven => Proof::Proven,
        Proved::Failed(found) => Proof::Failed(found),
        Proved::Unproven { function } => Proof::Unproven {
            function: Some(function),
        },
    }
}

fn test_restore<R: Runtime>(
    rt: &R,
    file: &str,
    log: &Log,
    options: &OpenOptions,
    manifest: &Manifest,
) -> Result<Proved, Error> {
    Ok(
        match opened_and_verified(rt, file, log, options, manifest)? {
            Proved::Unproven { .. } if !manifest.damaged.is_empty() => {
                Proved::Failed(damage_lines(manifest))
            }
            proved => proved,
        },
    )
}

fn damage_lines(manifest: &Manifest) -> Vec<String> {
    manifest
        .damaged
        .iter()
        .map(|pid| format!("page {} was copied damaged", pid.get()))
        .collect()
}

fn opened_and_verified<R: Runtime>(
    rt: &R,
    file: &str,
    log: &Log,
    options: &OpenOptions,
    manifest: &Manifest,
) -> Result<Proved, Error> {
    let opening = OpenOptions {
        create: None,
        ..options.clone()
    };
    let db = match Database::open_in(rt.clone(), file, log, &opening) {
        Ok(db) => db,
        Err(OpenError::HostFnMissing { name }) => return Ok(Proved::Unproven { function: name }),
        Err(OpenError::Io(error)) => {
            return Err(Error::storage(Failure::Open {
                path: file.to_owned(),
                error,
            }));
        }
        Err(e) => return Ok(Proved::Failed(vec![e.to_string()])),
    };
    let verdict = verified(&db, manifest);
    let closed = db.close();
    let verdict = verdict?;
    match closed {
        Ok(()) => Ok(verdict),
        Err(e) if is_storage(&e) => Err(e),
        Err(e) => Ok(Proved::Failed(vec![e.to_string()])),
    }
}

fn is_storage(e: &Error) -> bool {
    matches!(
        e,
        Error::Fatal {
            reason: FatalReason::Storage { .. }
        }
    )
}

fn verified<R: Runtime>(db: &Database<R>, manifest: &Manifest) -> Result<Proved, Error> {
    let found = match db.verify_proving() {
        Ok(found) => found,
        Err(Error::Fatal {
            reason: FatalReason::MissingFunction { function },
            ..
        }) => return Ok(Proved::Unproven { function }),
        Err(e) if is_storage(&e) => return Err(e),
        Err(e) => return Ok(Proved::Failed(vec![e.to_string()])),
    };
    let form = found.form().clone();
    let mut lines = damage_lines(manifest);
    for row in found {
        lines.push(match row {
            Ok(v) => print(&v, &form).unwrap_or_else(|e| e.to_string()),
            Err(e) if is_storage(&e) => return Err(e),
            Err(e) => e.to_string(),
        });
    }
    Ok(if lines.is_empty() {
        Proved::Proven
    } else {
        Proved::Failed(lines)
    })
}

/// Returns the directory a relative `backup` or `restore` path of a host database resolves
/// against: the file root, else the working directory.
#[cfg(target_os = "linux")]
pub(super) fn resolved_root(options: &OpenOptions) -> Option<std::path::PathBuf> {
    let root = options.file_root.clone().unwrap_or_else(|| ".".into());
    std::path::absolute(root).ok()
}

/// Where a backup or a dump goes: `path`, as the call names it, at `target` from `root`, the
/// directory held open it resolves from, when given.
pub(super) struct Destination<'p> {
    pub(super) path: &'p str,
    pub(super) root: Option<String>,
    pub(super) target: String,
}

impl<R: Runtime> Engine<R> {
    pub(super) fn target(&self, path: &str) -> Result<String, Error> {
        refuse_scheme(path)?;
        let root = self.targets.lock(&self.rt).clone();
        Ok(match root {
            Some(root) => root.join(path).to_string_lossy().into_owned(),
            None => path.to_owned(),
        })
    }

    fn restore_from(
        &self,
        from: &str,
        to: &str,
        at: RestorePoint,
        phrase: Option<&Passphrase>,
        p: &Prepared,
        bounds: &Bounds,
    ) -> Result<DynRows, Error> {
        if bounds.confined {
            return Err(Error::invalid(
                "`restore` does not run through a server: it runs in process or on a closed file",
            ));
        }
        let (source, path) = (self.target(from)?, self.target(to)?);
        let options = OpenOptions {
            log_archive: self.archiver.as_ref().map(|a| a.dest().into()),
            ..OpenOptions::default()
        };
        let restored = restored(&self.rt, &source, phrase, &path, at, &options, &inside())?;
        Ok(manifest_row(p.schema(), &restored.manifest))
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns the envelope of the version the database is at.
    pub(super) fn envelope(&self) -> Result<Envelope, Error> {
        let hash = self.hash.get()?;
        let version = self
            .catalog
            .source()
            .log()
            .last()
            .map_or(0, adtb_lang::evolve::Logged::number);
        Ok(Envelope {
            release: env!("CARGO_PKG_VERSION").to_owned(),
            edition: super::bundle::EDITION.to_owned(),
            schema_version: version,
            schema_hash: hash.iter().map(|b| format!("{b:02x}")).collect(),
            catalog_version: CATALOG_VERSION,
        })
    }

    fn backup_to(
        &self,
        path: &str,
        incremental: bool,
        p: &Prepared,
        bounds: &Bounds,
    ) -> Result<DynRows, Error> {
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        let to = self.rooted(path, bounds)?;
        let stop = Stop::of(bounds, Some(self.rt.now()), write::OnWait::UNMET);
        let mut stopped = None;
        let mut visit = |_: storage::Pid, _: &mut [u8]| match stop.check(self.rt.now()) {
            Ok(()) => true,
            Err(e) => {
                stopped = Some(e);
                false
            }
        };
        let name = |q| self.db.quarantined_name(q);
        let mut run = BackupRun {
            target: &to.target,
            envelope: self.envelope()?,
            visit: &mut visit,
            name: &name,
        };
        let holders = |pid| self.db.holders(pid);
        let backed = if incremental {
            self.pager
                .backup_incremental_in(to.root.as_deref(), &mut run, &holders)
        } else {
            self.pager.backup_in(to.root.as_deref(), &mut run, &holders)
        };
        match backed {
            Ok(manifest) => Ok(manifest_row(p.schema(), &manifest.text())),
            Err(BackupError::Stopped) => {
                let e = write::Error::from(stopped.unwrap_or(exec::Error::Cancelled));
                Err(self.write_error(TxnId::NONE, e))
            }
            Err(BackupError::Quarantined) => Err(self
                .refusal()
                .unwrap_or_else(|| refused(BackupError::Quarantined))),
            Err(e) => Err(self.refused_at(&to, e)),
        }
    }

    /// Returns the refusal of `e`, met writing to `to`. Name its target as its path, and each other
    /// file by its path joined to the root: one leaving the
    /// export roots, as the path passes a symbolic link below them, is refused as outside them.
    pub(super) fn refused_at(&self, to: &Destination<'_>, e: BackupError) -> Error {
        let path = to.path;
        let named = |at: String| {
            if std::path::Path::new(&at) == std::path::Path::new(&to.target) {
                return path.to_owned();
            }
            (to.root.as_ref()).map_or_else(|| at.clone(), |r| format!("{r}/{at}"))
        };
        match e {
            BackupError::Io {
                error: crate::runtime::IoError::Outside,
                ..
            } => self.outside(path),
            BackupError::Io { what, error } => refused(BackupError::Io {
                what: named(what),
                error,
            }),
            BackupError::Occupied(target) => refused(BackupError::Occupied(named(target))),
            BackupError::OtherHistory(target) => refused(BackupError::OtherHistory(named(target))),
            BackupError::Forgotten(target) => refused(BackupError::Forgotten(named(target))),
            e => refused(e),
        }
    }

    fn outside(&self, path: &str) -> Error {
        let outside = format!("path `{path}` is outside export_roots");
        self.write_error(TxnId::NONE, write::Error::Denied(outside))
    }

    /// Returns where `path` of a call resolves: from the export root it lies beneath when the call
    /// is confined, else from none, as [`Engine::target`] resolves it.
    fn rooted<'p>(&self, path: &'p str, bounds: &Bounds) -> Result<Destination<'p>, Error> {
        self.confine(path, bounds)?;
        let target = self.target(path)?;
        if !bounds.confined {
            return Ok(Destination {
                path,
                root: None,
                target,
            });
        }
        let files = self.db.files();
        let (root, below) = files
            .export_root(path)
            .map_err(|e| Error::storage(Failure::Unresolved(e)))?
            .ok_or_else(|| self.outside(path))?;
        let root = self.target(&root.to_string_lossy())?;
        Ok(Destination {
            path,
            root: Some(root),
            target: below,
        })
    }

    /// Refuse `path` of a call confined to the export roots unless its directory resolves inside
    /// one.
    fn confine(&self, path: &str, bounds: &Bounds) -> Result<(), Error> {
        if !bounds.confined {
            return Ok(());
        }
        let beside = self.db.files().exports_beside(path);
        if beside.map_err(|e| Error::storage(Failure::Unresolved(e)))? {
            return Ok(());
        }
        Err(self.outside(path))
    }

    /// Run `c` when it is `backup`, `dump`, `restore` or `archive audit`, whose refusals name
    /// their own reasons. Returns its rows, `None` for any other command.
    pub(super) fn file_command(
        &self,
        id: TxnId,
        run: Running<'_>,
        c: &Command,
        local: &mut Local,
        bounds: &Bounds,
    ) -> Option<Result<DynRows, Refusal>> {
        let Running { tx, p, .. } = run;
        match c {
            Command::Backup { path, incremental } => Some(
                self.backup_to(path, *incremental, p, bounds)
                    .map_err(Refusal::own),
            ),
            Command::Dump { .. } if tx.wrote() => Some(Err(Refusal::own(Error::invalid(
                "`dump` does not run in a transaction that has written",
            )))),
            Command::Dump { path, encrypt } => {
                let secured = p
                    .issuer
                    .as_ref()
                    .is_none_or(|i| i.holds.as_ref().is_some_and(|h| h.schema_capability));
                Some(
                    self.rooted(path, bounds)
                        .map_err(Refusal::own)
                        .and_then(|to| {
                            let phrase =
                                self.passphrase(id, run, encrypt.as_ref(), local, bounds)?;
                            let grant =
                                self.db.grant_of(tx, bounds).map_err(|e| self.met(id, e))?;
                            self.dump_to(id, tx, &to, secured, phrase.as_ref(), &grant)
                        })
                        .map(|manifest| manifest_row(p.schema(), &manifest.text())),
                )
            }
            Command::Restore {
                from,
                to,
                point,
                decrypt,
            } => {
                let at = point.as_ref().map_or(Ok(RestorePoint::Latest), |point| {
                    self.point_of(id, run, point, local, bounds)
                });
                let phrase = self.passphrase(id, run, decrypt.as_ref(), local, bounds);
                Some(at.and_then(|at| {
                    self.restore_from(from, to, at, phrase?.as_ref(), p, bounds)
                        .map_err(Refusal::own)
                }))
            }
            Command::ArchiveAudit { .. } | Command::LedgerDigest => {
                self.archive_command(id, run, c, local, bounds)
            }
            _ => None,
        }
    }

    /// Returns the passphrase `term` evaluates to, if any.
    fn passphrase(
        &self,
        id: TxnId,
        run: Running<'_>,
        term: Option<&adtb_lang::kernel::Tm>,
        local: &mut Local,
        bounds: &Bounds,
    ) -> Result<Option<Passphrase>, Refusal> {
        let Some(term) = term else {
            return Ok(None);
        };
        let value = self.value_of(run, *term, local, bounds.clone());
        match value.map_err(|e| self.met(id, e))? {
            Val::Text(text) => Ok(Some(Passphrase::new(text.to_string()))),
            _ => Err(Refusal::own(Error::invalid(
                "a passphrase is a `Text`".to_owned(),
            ))),
        }
    }

    /// Returns the point a `restore` names.
    fn point_of(
        &self,
        id: TxnId,
        run: Running<'_>,
        point: &adtb_lang::check::RestorePoint,
        local: &mut Local,
        bounds: &Bounds,
    ) -> Result<RestorePoint, Refusal> {
        let Running { tx, p, .. } = run;
        use adtb_lang::check::RestorePoint as Named;
        let term = match point {
            Named::BeforeVersion(version) => return Ok(RestorePoint::Version(*version)),
            Named::AtInstant(term) => {
                let value = self.value_of(run, *term, local, bounds.clone());
                return match value.map_err(|e| self.met(id, e))? {
                    Val::Instant(micros) => Ok(RestorePoint::Instant(micros)),
                    _ => Err(Refusal::own(Error::invalid(
                        "a restore's instant is an `Instant`".to_owned(),
                    ))),
                };
            }
            Named::AtPosition(term) => term,
        };
        let text = self.text_of(p, std::slice::from_ref(term));
        let failed = |e| self.met(id, e);
        let mut got = self
            .db
            .statements(write::Leave::system(), tx, text, local, bounds.clone())
            .map_err(|f| failed(f.error))?;
        let value = got
            .pop()
            .map(|outcome| outcome.result)
            .ok_or_else(|| failed(write::Broken::NoPointOutcome.into()))?;
        let at = write::position(&value).map_err(|e| failed(e.into()))?;
        Ok(at.map_or(RestorePoint::Version(0), |at| {
            RestorePoint::Position(Position::from(at))
        }))
    }
}

use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::OpenError;
use crate::runtime::{IoError, OpenFor};
use adtb_store::storage;

/// The opens one [`Held::take`] tries while each finds its path no longer names the file it locked.
const TAKE_ATTEMPTS: usize = 8;

/// The canonical path of every database file this process holds open.
static OPEN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The exclusive lock on a database file, and its place among the files this process holds.
#[derive(Debug)]
pub(super) struct Held {
    path: PathBuf,
    file: File,
    created: bool,
    /// The lock on the reserved file of a create, which a rename may give this lock's name.
    reserved: Option<(PathBuf, File)>,
}

/// A lock taken on a file.
#[derive(Debug)]
pub(super) struct Taken {
    pub(super) lock: Held,
    /// The file's directory.
    pub(super) dir: PathBuf,
    /// Its name in that directory.
    pub(super) name: String,
}

/// A point of an attempt to lock a file at which another process may change what its path names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempted {
    /// Its exclusive create found the file made, and it has yet to open that file.
    Collided,
    /// It opened the file and has yet to lock it.
    Opened,
}

/// Open the file at `path` for what `how` says, calling `at` between a create that finds the file
/// and the open after it. Returns the file and whether this call's exclusive create made it, or
/// `None` when the name disappears before the fallback open.
fn open_file(
    path: &Path,
    how: OpenFor,
    at: &mut impl FnMut(Attempted),
) -> std::io::Result<Option<(File, bool)>> {
    let mut opening = File::options();
    opening.read(true).write(how != OpenFor::Reading);
    let create = how == OpenFor::Creating;
    if create {
        match opening.clone().create_new(true).open(path) {
            Ok(file) => return Ok(Some((file, true))),
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => at(Attempted::Collided),
        }
    }
    match opening.open(path) {
        Ok(file) => Ok(Some((file, false))),
        Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Returns the refusal of `path`, which names no file in a directory by a UTF-8 name.
fn no_file(path: &Path) -> OpenError {
    OpenError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("{} names no file in a directory", path.display()),
    ))
}

/// Returns whether `path` names the inode `file` has open.
fn names(path: &Path, file: &File) -> std::io::Result<bool> {
    let named = match std::fs::metadata(path) {
        Ok(named) => named,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let open = file.metadata()?;
    Ok(named.dev() == open.dev() && named.ino() == open.ino())
}

/// Returns whether the directory `dir`, or an entry of it, is a symbolic link.
fn linked(dir: &Path) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut linked = std::fs::symlink_metadata(dir)?.is_symlink();
    for entry in entries {
        linked |= entry?.file_type()?.is_symlink();
    }
    Ok(linked)
}

impl Held {
    /// Lock the database file at `path`, creating it empty first when `create` is set. Returns
    /// the lock, the file's directory and its name in that directory.
    ///
    /// Postconditions:
    /// - The name returned names the locked inode, and keeps naming it for as long as every
    ///   other opener that renames or unlinks it does so holding the lock.
    pub(super) fn take(path: &Path, create: bool) -> Result<Taken, OpenError> {
        Held::take_calling(path, OpenFor::writing(create), |_| {})
    }

    /// Lock the database file at `path` as [`Held::take`] does, needing permission only to read
    /// it.
    pub(super) fn take_reading(path: &Path) -> Result<Taken, OpenError> {
        Held::take_calling(path, OpenFor::Reading, |_| {})
    }

    /// Run [`Held::take`], calling `at` at each point of each attempt.
    fn take_calling(
        path: &Path,
        how: OpenFor,
        mut at: impl FnMut(Attempted),
    ) -> Result<Taken, OpenError> {
        for _ in 0..TAKE_ATTEMPTS {
            if let Some(taken) = Held::attempt(path, how, &mut at)? {
                return Ok(taken);
            }
        }
        Err(OpenError::Io(std::io::Error::new(
            std::io::ErrorKind::ResourceBusy,
            format!(
                "{} was replaced during each of {TAKE_ATTEMPTS} attempts to lock it",
                path.display()
            ),
        )))
    }

    /// Open the file and lock it. Returns `None` when `path` stopped naming the file on the way.
    fn attempt(
        path: &Path,
        how: OpenFor,
        at: &mut impl FnMut(Attempted),
    ) -> Result<Option<Taken>, OpenError> {
        if path.file_name().is_some_and(|n| n.to_str().is_none()) {
            return Err(no_file(path));
        }
        let Some((file, created)) = open_file(path, how, at).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => OpenError::NotFound,
            _ => OpenError::Io(e),
        })?
        else {
            return Ok(None);
        };
        at(Attempted::Opened);
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(OpenError::Io(e)),
        };
        let (Some(dir), Some(name)) = (
            canonical.parent(),
            canonical.file_name().and_then(|n| n.to_str()),
        ) else {
            return Err(no_file(path));
        };
        let (dir, name) = (dir.to_path_buf(), name.to_owned());
        if !OPEN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(canonical.clone())
        {
            return Err(OpenError::AlreadyOpen);
        }
        let held = Held {
            path: canonical,
            file,
            created,
            reserved: None,
        };
        match held.file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(OpenError::Locked { pid: None }),
            Err(TryLockError::Error(e)) => return Err(OpenError::Io(e)),
        }
        let still = names(&held.path, &held.file).map_err(OpenError::Io)?;
        Ok(still.then_some(Taken {
            lock: held,
            dir,
            name,
        }))
    }

    /// Lock the reserved file at `path`, which a create is about to remove or rename to this
    /// lock's name, keeping the lock until [`Held::published`]. An absent file needs no lock. A
    /// symbolic link at or in the reserved directory or the file's log directory refuses.
    pub(super) fn hold(&mut self, path: &Path) -> Result<(), storage::OpenError> {
        let failed = |_| storage::OpenError::Io(IoError::Failed);
        if self.reserved.as_ref().is_some_and(|(held, _)| held == path) {
            return Ok(());
        }
        let mut log = path.as_os_str().to_owned();
        log.push("-log");
        for dir in [path.parent().unwrap_or(path), Path::new(&log)] {
            if linked(dir).map_err(failed)? {
                return Err(storage::OpenError::Reserved);
            }
        }
        let file = match File::options().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(failed(e)),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(storage::OpenError::Locked),
            Err(TryLockError::Error(e)) => return Err(failed(e)),
        }
        self.reserved = Some((path.to_owned(), file));
        Ok(())
    }

    /// Keep only the lock [`Held::hold`] took when this lock's name names its file now, and then
    /// count the file as found, not made.
    pub(super) fn published(&mut self) {
        let Some((_, reserved)) = self.reserved.take() else {
            return;
        };
        if names(&self.path, &reserved).unwrap_or(true) {
            self.file = reserved;
            self.created = false;
        }
    }

    /// Returns the canonical path of the locked file.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the empty file this lock's [`Held::take`] made, while its name still names it. A
    /// file that cannot be removed stays.
    pub(super) fn remove_created(&self) {
        if self.created && names(&self.path, &self.file).unwrap_or(false) {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        OPEN.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("adtb-held-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("the scratch directory");
            Scratch(dir.canonicalize().expect("the scratch directory's path"))
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// Rename a new file onto `path`.
        fn replace(&self, path: &Path) {
            let aside = self.path("aside");
            File::create(&aside).expect("the replacement");
            std::fs::rename(&aside, path).expect("the rename");
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove the scratch directory");
        }
    }

    #[test]
    fn names_tells_the_locked_inode_from_a_replaced_and_an_unlinked_path() {
        let scratch = Scratch::new("names");
        let path = scratch.path("db");
        let file = File::create(&path).expect("the file");
        assert!(names(&path, &file).expect("same"));
        scratch.replace(&path);
        assert!(!names(&path, &file).expect("replaced"));
        std::fs::remove_file(&path).expect("the unlink");
        assert!(!names(&path, &file).expect("unlinked"));
    }

    #[test]
    fn a_path_replaced_before_the_lock_is_opened_again() {
        let scratch = Scratch::new("replaced");
        let path = scratch.path("db");
        File::create(&path).expect("the file");
        let mut opens = 0;
        let Taken {
            lock: held, name, ..
        } = Held::take_calling(&path, OpenFor::Writing, |at| {
            if at != Attempted::Opened {
                return;
            }
            opens += 1;
            if opens == 1 {
                scratch.replace(&path);
            }
        })
        .expect("the second open locks the replacement");
        assert_eq!(2, opens);
        assert_eq!("db", name);
        assert!(names(&path, &held.file).expect("the locked inode"));
        assert!(!held.created);
    }

    #[test]
    fn a_path_unlinked_before_the_lock_is_created_again() {
        let scratch = Scratch::new("unlinked");
        let path = scratch.path("db");
        let mut opens = 0;
        let Taken { lock: held, .. } = Held::take_calling(&path, OpenFor::Creating, |at| {
            if at != Attempted::Opened {
                return;
            }
            opens += 1;
            if opens == 1 {
                std::fs::remove_file(&path).expect("the unlink");
            }
        })
        .expect("the second open makes the file");
        assert_eq!(2, opens);
        assert!(names(&path, &held.file).expect("the locked inode"));
        assert!(held.created);
    }

    #[test]
    fn a_path_unlinked_before_the_lock_without_create_is_not_found() {
        let scratch = Scratch::new("gone");
        let path = scratch.path("db");
        File::create(&path).expect("the file");
        let got = Held::take_calling(&path, OpenFor::Writing, |at| {
            if at != Attempted::Opened {
                return;
            }
            std::fs::remove_file(&path).expect("the unlink");
        });
        assert!(matches!(got, Err(OpenError::NotFound)), "{got:?}");
    }

    #[test]
    fn a_path_replaced_on_every_attempt_is_refused_and_leaves_no_hold() {
        let scratch = Scratch::new("every");
        let path = scratch.path("db");
        File::create(&path).expect("the file");
        let mut opens = 0;
        let got = Held::take_calling(&path, OpenFor::Writing, |at| {
            if at != Attempted::Opened {
                return;
            }
            opens += 1;
            scratch.replace(&path);
        });
        assert_eq!(TAKE_ATTEMPTS, opens);
        let Err(OpenError::Io(e)) = got else {
            panic!("{got:?}");
        };
        assert_eq!(std::io::ErrorKind::ResourceBusy, e.kind());
        Held::take(&path, false).expect("no attempt left the path held");
    }

    #[test]
    fn a_create_that_finds_the_file_counts_as_made_only_one_it_made_after_an_unlink() {
        for (what, retained) in [("kept", true), ("replaced", true), ("unlinked", false)] {
            let scratch = Scratch::new(&format!("collided-{what}"));
            let path = scratch.path("db");
            File::create(&path).expect("the file");
            let mut collisions = 0;
            let Taken { lock: held, .. } = Held::take_calling(&path, OpenFor::Creating, |at| {
                if at != Attempted::Collided {
                    return;
                }
                collisions += 1;
                match what {
                    "kept" => {}
                    "replaced" => scratch.replace(&path),
                    "unlinked" => std::fs::remove_file(&path).expect("the unlink"),
                    _ => panic!("{what} is no case"),
                }
            })
            .expect("the open after the collision takes the lock");
            assert_eq!(1, collisions, "{what}");
            assert!(
                names(&path, &held.file).expect("the locked inode"),
                "{what}"
            );
            held.remove_created();
            assert_eq!(retained, path.exists(), "{what}");
        }
    }
}

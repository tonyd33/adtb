//! Hold a scratch directory for a test.

use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A directory for a test that needs real files.
///
/// Dropping it removes the directory, unless the thread is panicking: a failed test keeps its files.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
}

/// The bytes of a Unix socket address's path on Linux, its closing NUL among them.
const SUN_PATH: usize = 108;

impl Scratch {
    /// Create a new directory under `target/tmp/GROUP`, unique across processes and calls.
    pub fn new(group: &str, label: &str) -> Self {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(group);
        std::fs::create_dir_all(&parent).expect("create scratch parent");
        Self::under(&parent, label)
    }

    /// Create a new directory in the host's shared memory, unique across processes and calls, for
    /// a test whose contract does not depend on the device: its forces and reads cost no device
    /// time. Where the host gives no directory there that takes a file of direct I/O, as
    /// [`Scratch::new`].
    ///
    /// The files of a test that is killed or fails stay in memory until they are removed or the
    /// machine restarts.
    pub fn in_memory(group: &str, label: &str) -> Self {
        Self::direct(Path::new("/dev/shm"), &format!("adtb-{group}-{label}"))
            .unwrap_or_else(|_| Self::new(group, label))
    }

    /// Create a new directory under `parent` as [`Scratch::under`] does. Fail, leaving none, when
    /// a file in it does not open for direct I/O.
    fn direct(parent: &Path, label: &str) -> std::io::Result<Self> {
        let scratch = Self::try_under(parent, label)?;
        let probe = scratch.path.join("direct");
        (std::fs::OpenOptions::new().write(true).create_new(true))
            .custom_flags(libc::O_DIRECT)
            .open(&probe)?;
        std::fs::remove_file(probe)?;
        Ok(scratch)
    }

    /// Create a new directory under the host's temporary directory, unique across processes and
    /// calls, whose path is short enough for a Unix socket's in it.
    pub fn short(label: &str) -> Self {
        Self::under(&std::env::temp_dir(), &format!("adtb-{label}"))
    }

    fn under(parent: &Path, label: &str) -> Self {
        Self::try_under(parent, label)
            .unwrap_or_else(|error| panic!("create scratch directory: {error}"))
    }

    fn try_under(parent: &Path, label: &str) -> std::io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{label}-{}-{nonce}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Returns the absolute path of the Unix socket `name` in the directory.
    ///
    /// Panic when the path, with its closing NUL, passes the bytes a Unix socket's address holds.
    pub fn socket(&self, name: &str) -> PathBuf {
        let path = (self.path.canonicalize())
            .expect("the scratch directory resolves")
            .join(name);
        let len = path.as_os_str().len();
        assert!(
            len < SUN_PATH,
            "the socket path {} is {len} bytes, past the {} a Unix socket's address holds",
            path.display(),
            SUN_PATH - 1
        );
        path
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            std::fs::remove_dir_all(&self.path).expect("remove scratch directory");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Scratch;

    #[test]
    fn a_passing_owner_removes_the_directory() {
        let scratch = Scratch::new("scratch-tests", "passing");
        let path = scratch.path().to_owned();
        std::fs::write(path.join("file"), b"x").unwrap();
        drop(scratch);
        assert!(!path.exists());
    }

    #[test]
    fn a_panicking_owner_keeps_the_directory() {
        let mut path = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let scratch = Scratch::new("scratch-tests", "panicking");
            path = Some(scratch.path().to_owned());
            panic!("the owner fails");
        }));
        let payload = outcome.expect_err("the owner panics");
        assert_eq!(Some(&"the owner fails"), payload.downcast_ref::<&str>());
        let path = path.unwrap();
        assert!(path.is_dir());
        std::fs::remove_dir_all(path).unwrap();
    }
}

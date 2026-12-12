//! A backup and a dump through a role session on the host's file system, written beneath the
//! export root they lie in, no symbolic link below it followed, while a directory of the path
//! flips to a symbolic link out of the roots: each lands inside the root or is refused, and none
//! writes outside it. A compaction through the session is refused and leaves no entry.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Wake, Waker};

use adtb::{
    Completion, CreateOptions, Error, Log, Observation, OpenOptions, RejectReason, RoleSession,
    TaskOptions,
};
use adtb_testkit::scratch::Scratch;

const SHOP: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
";

/// The exchanges of the directory and the symbolic link the writes run across.
const FLIPS: u64 = 16;
/// The most writes of each kind run waiting for the flips.
const WRITES: u64 = 400;

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Returns how the role session's `text` ends.
fn run(session: &RoleSession, text: &str) -> Result<(), Error> {
    let task = session.submit_text(text, &[], TaskOptions::default())?;
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    task.supply(usize::MAX);
    loop {
        match task.observe(&waker) {
            Observation::Pending => std::thread::park(),
            Observation::Layout(_) | Observation::Batch(_) => {}
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(_) => return Ok(()),
        }
    }
}

fn outside(path: &str) -> Error {
    Error::Rejected {
        reason: RejectReason::Denied {
            detail: format!("path `{path}` is outside export_roots"),
        },
    }
}

/// Returns the options of a database under `base` exporting to `out`.
fn options(base: &Path) -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(2),
        file_root: Some(base.to_path_buf()),
        export_roots: vec!["out".into()],
        ..OpenOptions::default()
    }
}

/// Exchange `out/sub` of `base` with `out/other`, one a directory and the other a symbolic link
/// out of the roots, in one step.
fn flip(base: &Path) {
    let c = |p: &str| CString::new(base.join(p).into_os_string().into_vec()).expect("a path");
    let (sub, other) = (c("out/sub"), c("out/other"));
    // SAFETY: both paths are NUL-terminated and outlive the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            sub.as_ptr(),
            libc::AT_FDCWD,
            other.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(0, r, "the exchange: {}", std::io::Error::last_os_error());
}

#[test]
fn a_backup_or_dump_through_a_symlink_inside_the_export_root_is_refused() {
    let dir = Scratch::new("export-swap", "inside");
    let base = dir.path();
    fs::create_dir_all(base.join("out/real")).expect("the export directory");
    std::os::unix::fs::symlink(base.join("out/real"), base.join("out/link")).expect("the link");
    let log = Log::new([SHOP]);
    let db = adtb::open(base.join("shop.adt"), &log, &options(base)).expect("the file opens");
    let owner = db
        .role_authority()
        .session("owner")
        .expect("the owner's session");
    for text in ["backup to \"out/link/b\"", "dump to \"out/link/d\""] {
        let path = text.split('"').nth(1).expect("a quoted path");
        assert_eq!(Err(outside(path)), run(&owner, text), "{text}");
    }
    assert_eq!(Ok(()), run(&owner, "backup to \"out/real/b\""));
    assert_eq!(Ok(()), run(&owner, "dump to \"out/real/d\""));
    db.close().expect("the file closes");
}

#[test]
fn a_compaction_through_a_role_session_is_refused_and_leaves_no_entry() {
    let dir = Scratch::new("export-swap", "compact");
    let base = dir.path();
    fs::create_dir_all(base.join("out/real")).expect("the export directory");
    std::os::unix::fs::symlink(base.join("out/real"), base.join("out/link")).expect("the link");
    let entries = |at: &str| -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = fs::read_dir(base.join(at))
            .expect("the directory lists")
            .map(|e| e.expect("an entry").file_name())
            .collect();
        names.sort();
        names
    };
    let log = Log::new([SHOP]);
    let db = adtb::open(base.join("shop.adt"), &log, &options(base)).expect("the file opens");
    let owner = db
        .role_authority()
        .session("owner")
        .expect("the owner's session");
    let (top, out) = (entries("."), entries("out"));
    for path in ["out/real/c.adt", "out/link/c.adt", "c.adt"] {
        adtb_testkit::refused_as(
            run(&owner, &format!("compact into \"{path}\"")),
            &Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: "`compact into` runs only in process".to_owned(),
                },
            },
            "`compact into` runs only in process",
        );
    }
    assert_eq!(top, entries("."), "entries beside the database");
    assert_eq!(out, entries("out"), "entries of the export root");
    assert_eq!(Vec::<std::ffi::OsString>::new(), entries("out/real"));
    db.close().expect("the file closes");
}

#[test]
fn a_backup_or_dump_lands_inside_its_export_root_while_a_directory_flips_to_a_symlink() {
    let dir = Scratch::new("export-swap", "flip");
    let base = dir.path();
    let escaped_to = base.join("outside");
    fs::create_dir_all(base.join("out/sub")).expect("the export directory");
    fs::create_dir(&escaped_to).expect("the directory outside the roots");
    std::os::unix::fs::symlink(&escaped_to, base.join("out/other")).expect("the link");
    let log = Log::new([SHOP]);
    let db = adtb::open(base.join("shop.adt"), &log, &options(base)).expect("the file opens");
    let owner = db
        .role_authority()
        .session("owner")
        .expect("the owner's session");
    let stop = AtomicBool::new(false);
    let flips = AtomicU64::new(0);
    let mut failed = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                flip(base);
                flips.fetch_add(1, Ordering::Release);
            }
        });
        for i in 0..WRITES {
            if flips.load(Ordering::Acquire) >= FLIPS && failed >= 1 {
                break;
            }
            for command in ["backup", "dump"] {
                let path = format!("out/sub/{command}-{i}");
                match run(&owner, &format!("{command} to \"{path}\"")) {
                    Ok(()) => {}
                    Err(_) => failed += 1,
                }
            }
        }
        stop.store(true, Ordering::Release);
    });
    let escaped: Vec<_> = fs::read_dir(&escaped_to)
        .expect("the outside directory")
        .map(|e| e.expect("an entry").file_name())
        .collect();
    assert_eq!(
        Vec::<std::ffi::OsString>::new(),
        escaped,
        "written outside the roots"
    );
    let flipped = flips.load(Ordering::Acquire);
    assert!(
        flipped >= FLIPS,
        "the writes ran across {flipped} flips, under {FLIPS}"
    );
    assert!(failed >= 1, "no write met a flip");
    if flipped % 2 == 1 {
        flip(base);
    }
    assert_eq!(Ok(()), run(&owner, "backup to \"out/sub/backup-after\""));
    assert_eq!(Ok(()), run(&owner, "dump to \"out/sub/dump-after\""));
    db.close().expect("the file closes");
}

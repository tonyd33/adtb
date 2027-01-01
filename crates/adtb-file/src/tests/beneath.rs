use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use adtb_sys::os::{Backend, OsRuntime};
use adtb_sys::runtime::{Completion, Io as _, Op, OpKind, Runtime as _, Threads as _};

use crate::{After, Disk, Error, Host, Refused, Undone, text};

/// The flips of a root's directory and symbolic link the writes or reads run across, and the
/// least reads of each outcome.
const FLIPS: u64 = 64;
/// The most writes or reads run waiting for the flips.
const WRITES: u64 = 1_000_000;

/// Returns a new directory under the workspace's `target/tmp`.
pub(crate) fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/adtb-file");
    fs::create_dir_all(&parent).expect("the scratch parent");
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let at = parent.join(format!("{label}-{}-{n}", std::process::id()));
    fs::create_dir(&at).expect("a new scratch directory");
    at
}

/// Stops the flips when dropped, so a failed assertion of the writes or reads ends the test.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Make `sub` of the directory `at` of `base` the directory `sub-dir` holds when `to_dir`, else
/// the symbolic link `sub-link` to `outside`, by two renames.
fn flip(base: &Path, at: &str, to_dir: bool) {
    let at = base.join(at);
    let (away, into) = if to_dir {
        ("sub-link", "sub-dir")
    } else {
        ("sub-dir", "sub-link")
    };
    fs::rename(at.join("sub"), at.join(away)).expect("the current entry moved aside");
    fs::rename(at.join(into), at.join("sub")).expect("the other entry moved in");
}

#[test]
fn a_confined_write_lands_inside_its_export_root_while_a_directory_flips_to_a_symlink() {
    let base = scratch("flip");
    let outside = base.join("outside");
    fs::create_dir_all(base.join("roots/out/sub")).expect("the export directory");
    fs::create_dir(&outside).expect("the directory outside the roots");
    std::os::unix::fs::symlink(&outside, base.join("roots/out/sub-link")).expect("the link");
    let disk = Disk::confined(&base, Vec::new(), vec![PathBuf::from("roots/out")]);

    assert_eq!(
        Ok(()),
        disk.write("roots/out/sub/still.csv", [Ok(b"a\n")], true)
    );
    flip(&base, "roots/out", false);
    assert_eq!(
        Err(Refused::Outside("roots/out/sub/linked.csv".into())),
        disk.write("roots/out/sub/linked.csv", [Ok(b"a\n")], true)
    );
    flip(&base, "roots/out", true);

    let stop = AtomicBool::new(false);
    let flips = AtomicU64::new(0);
    let mut written = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                flip(&base, "roots/out", false);
                flip(&base, "roots/out", true);
                flips.fetch_add(1, Ordering::Release);
            }
        });
        let _stop = Stop(&stop);
        for i in 0..WRITES {
            if written >= 1 && flips.load(Ordering::Acquire) >= FLIPS {
                break;
            }
            let path = format!("roots/out/sub/f{i}.csv");
            match disk.write(&path, [Ok(b"a\n")], true) {
                Ok(()) => written += 1,
                Err(Refused::Outside(p)) => assert_eq!(path, p),
                Err(Refused::Unwritable(_)) => {}
            }
        }
    });
    let flipped = flips.load(Ordering::Acquire);
    let escaped: Vec<_> = fs::read_dir(&outside)
        .expect("the outside directory")
        .map(|e| e.expect("an entry").file_name())
        .collect();
    assert_eq!(
        Vec::<std::ffi::OsString>::new(),
        escaped,
        "files written outside the roots"
    );
    assert!(
        flipped >= FLIPS,
        "the writes ran across {flipped} flips, under {FLIPS}"
    );
    assert!(written >= 1, "no write landed while the directory flipped");
    fs::remove_dir_all(&base).expect("the scratch directory removed");
}

/// The files of the host, in memory without bound, and what runs once after the first op
/// of a kind.
pub(crate) struct Reader(OsRuntime, pub(crate) Option<(OpKind, Box<dyn FnOnce()>)>);

impl Reader {
    pub(crate) fn new(base: &Path) -> Reader {
        Reader(OsRuntime::new(base, Backend::Pool { threads: 1 }), None)
    }
}

impl Host for Reader {
    type Error = Error;

    const BLOCK: usize = 512;

    fn run(&mut self, op: Op) -> Result<Completion, Error> {
        let kind = op.kind();
        let mut io = self.0.io();
        io.submit(op);
        let done = loop {
            match io.poll() {
                Some(done) => break done,
                None => self.0.park(),
            }
        };
        if let Some((_, then)) = self.1.take_if(|(after, _)| *after == kind) {
            then();
        }
        Ok(done)
    }

    fn take(&mut self, _: usize) -> Result<(), Error> {
        Ok(())
    }

    fn give(&mut self, _: usize) {}
}

#[test]
fn a_confined_read_returns_only_files_inside_its_root_while_a_directory_flips_to_a_symlink() {
    let base = scratch("read-flip");
    let outside = base.join("outside");
    fs::create_dir_all(base.join("roots/in/sub")).expect("the file root");
    fs::create_dir(&outside).expect("the directory outside the roots");
    fs::write(base.join("roots/in/sub/f.csv"), b"inside").expect("the file inside");
    fs::write(outside.join("f.csv"), b"outside").expect("the file outside");
    std::os::unix::fs::symlink(&outside, base.join("roots/in/sub-link")).expect("the link");
    std::os::unix::fs::symlink(base.join("roots/in/sub"), base.join("roots/in/alias"))
        .expect("the link inside");
    let disk = Disk::confined(&base, vec![PathBuf::from("roots/in")], Vec::new());
    let mut host = Reader::new(&base);
    let mut read_at = |path: &str| text(&mut host, &disk, true, path);

    for path in ["roots/in/sub/f.csv", "roots/in/sub/*.csv"] {
        assert_eq!(Ok("inside".to_owned()), read_at(path));
    }
    let linked = Err(Error::Outside("roots/in/alias/f.csv".into()));
    assert_eq!(linked, read_at("roots/in/alias/f.csv"));
    assert_eq!(linked, read_at("roots/in/*/f.csv"));
    fs::remove_file(base.join("roots/in/alias")).expect("the link inside removed");

    let stop = AtomicBool::new(false);
    let (flips, renames) = (AtomicU64::new(0), AtomicU64::new(0));
    let (mut read, mut refused, mut raced) = (0u64, 0u64, 0u64);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                for to_dir in [false, true] {
                    flip(&base, "roots/in", to_dir);
                    renames.fetch_add(1, Ordering::Release);
                }
                flips.fetch_add(1, Ordering::Release);
            }
        });
        let _stop = Stop(&stop);
        for i in 0..WRITES {
            let seen = [read, refused, raced, flips.load(Ordering::Acquire)];
            if seen.iter().all(|&n| n >= FLIPS) {
                break;
            }
            let path = ["roots/in/sub/f.csv", "roots/in/sub/*.csv"][(i % 2) as usize];
            let before = renames.load(Ordering::Acquire);
            let got = read_at(path);
            raced += u64::from(renames.load(Ordering::Acquire) != before);
            match got {
                Ok(text) => {
                    assert_eq!("inside", text, "{path} read a file outside its root");
                    read += 1;
                }
                Err(Error::Outside(p)) if p == path || p == "roots/in/sub/f.csv" => refused += 1,
                Err(Error::Unreadable { .. }) => {}
                Err(other) => panic!("{path} refused as {other:?}"),
            }
        }
    });
    let flipped = flips.load(Ordering::Acquire);
    assert!(
        flipped >= FLIPS,
        "the reads ran across {flipped} flips, under {FLIPS}"
    );
    assert!(
        raced >= FLIPS,
        "{raced} reads ran while a rename was in flight, under {FLIPS}"
    );
    assert!(
        read >= FLIPS,
        "{read} reads found the file inside, under {FLIPS}"
    );
    assert!(
        refused >= FLIPS,
        "{refused} reads met the symbolic link, under {FLIPS}"
    );
    fs::remove_dir_all(&base).expect("the scratch directory removed");
}

/// A root is the directory its path named when it was first used, for a read, a listing and the
/// opens after it, and an export, whatever takes its name after.
#[test]
fn a_root_replaced_by_a_link_stays_the_directory_first_opened() {
    let base = scratch("root-replaced");
    for after_listing in [false, true] {
        let at = base.join(after_listing.to_string());
        for (dir, text) in [("root", "inside"), ("outside", "outside")] {
            fs::create_dir_all(at.join(dir)).expect("the directory");
            fs::write(at.join(dir).join("f.csv"), text).expect("the file");
        }
        let root = || vec![PathBuf::from("root")];
        let disk = Disk::confined(&at, root(), root());
        let mut host = Reader::new(&at);
        let export = |name: &str| disk.write(name, [Ok(b"a\n")], true);
        let from = at.clone();
        let replace = move || {
            fs::rename(from.join("root"), from.join("moved")).expect("the root moved away");
            std::os::unix::fs::symlink(from.join("outside"), from.join("root")).expect("the link");
        };
        let inside = Ok("inside".to_owned());
        if after_listing {
            host.1 = Some((OpKind::List, Box::new(replace)));
        } else {
            assert_eq!(inside, text(&mut host, &disk, true, "root/f.csv"));
            assert_eq!(Ok(()), export("root/before.txt"));
            replace();
            assert_eq!(Ok(()), export("root/after.txt"));
        }
        for path in ["root/*.csv", "root/f.csv"] {
            assert_eq!(inside, text(&mut host, &disk, true, path), "{path}");
        }
        assert!(at.join("root").is_symlink(), "the root was replaced");
        assert_eq!(vec!["f.csv".to_owned()], entries(&at.join("outside")));
    }
    fs::remove_dir_all(&base).expect("the scratch directory removed");
}

/// Returns the name of each entry of the directory `dir`, in order.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = (fs::read_dir(dir).expect("the directory lists"))
        .map(|e| {
            e.expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// A write placed after its commit, confined or not, runs the commit only once the file is
/// written and its path is free, renames the file into place only when the commit succeeds, and
/// leaves nothing behind when the commit fails or never runs.
#[test]
fn a_write_after_a_commit_places_its_file_only_when_the_commit_succeeds() {
    let base = scratch("after");
    fs::create_dir_all(base.join("out")).expect("the export directory");
    let disk = Disk::confined(&base, Vec::new(), vec![PathBuf::from("out")]);
    for confined in [true, false] {
        let failed = disk.write_after("out/failed.txt", b"a\n", confined, || {
            assert_eq!(
                1,
                entries(&base.join("out")).len(),
                "the file is written first"
            );
            Err("the commit failed")
        });
        assert_eq!(
            Err(After::Undone(Undone::Commit("the commit failed"))),
            failed,
            "confined {confined}"
        );
        assert_eq!(
            Vec::<String>::new(),
            entries(&base.join("out")),
            "confined {confined}"
        );

        let placed = disk.write_after("out/placed.txt", b"a\n", confined, || Ok::<(), ()>(()));
        assert_eq!(Ok(()), placed, "confined {confined}");
        assert_eq!(vec!["placed.txt".to_owned()], entries(&base.join("out")));
        assert_eq!(
            b"a\n".to_vec(),
            fs::read(base.join("out/placed.txt")).unwrap()
        );

        let mut ran = false;
        let taken = disk.write_after("out/placed.txt", b"b\n", confined, || {
            ran = true;
            Ok::<(), ()>(())
        });
        let exists = Refused::Unwritable("out/placed.txt: File exists (os error 17)".to_owned());
        assert_eq!(
            Err(After::Undone(Undone::Write(exists))),
            taken,
            "confined {confined}"
        );
        assert!(
            !ran,
            "confined {confined}: the commit ran over a taken path"
        );
        assert_eq!(vec!["placed.txt".to_owned()], entries(&base.join("out")));
        assert_eq!(
            b"a\n".to_vec(),
            fs::read(base.join("out/placed.txt")).unwrap()
        );
        fs::remove_file(base.join("out/placed.txt")).expect("the placed file removed");
    }
    fs::remove_dir_all(&base).expect("the scratch directory removed");
}

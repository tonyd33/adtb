use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{Disk, Refused};

/// The flips of the export root's directory and symbolic link the writes run across.
const FLIPS: u64 = 64;
/// The most writes run waiting for the flips.
const WRITES: u64 = 1_000_000;

/// Returns a new directory under the workspace's `target/tmp`.
fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/adtb-file");
    fs::create_dir_all(&parent).expect("the scratch parent");
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let at = parent.join(format!("{label}-{}-{n}", std::process::id()));
    fs::create_dir(&at).expect("a new scratch directory");
    at
}

/// Make `out/sub` of `base` the directory `out/sub-dir` holds when `dir`, else the symbolic link
/// `out/sub-link` to `outside`, by two renames.
fn flip(base: &Path, to_dir: bool) {
    let out = base.join("roots/out");
    let (away, into) = if to_dir {
        ("sub-link", "sub-dir")
    } else {
        ("sub-dir", "sub-link")
    };
    fs::rename(out.join("sub"), out.join(away)).expect("the current entry moved aside");
    fs::rename(out.join(into), out.join("sub")).expect("the other entry moved in");
}

#[test]
fn a_confined_write_lands_inside_its_export_root_while_a_directory_flips_to_a_symlink() {
    let base = scratch("flip");
    let outside = base.join("outside");
    fs::create_dir_all(base.join("roots/out/sub")).expect("the export directory");
    fs::create_dir(&outside).expect("the directory outside the roots");
    std::os::unix::fs::symlink(&outside, base.join("roots/out/sub-link")).expect("the link");
    let disk = Disk::new(&base).exporting(vec![PathBuf::from("roots/out")]);

    assert_eq!(Ok(()), disk.write("roots/out/sub/still.csv", b"a\n", true));
    flip(&base, false);
    assert_eq!(
        Err(Refused::Outside("roots/out/sub/linked.csv".into())),
        disk.write("roots/out/sub/linked.csv", b"a\n", true)
    );
    flip(&base, true);

    let stop = AtomicBool::new(false);
    let flips = AtomicU64::new(0);
    let mut written = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                flip(&base, false);
                flip(&base, true);
                flips.fetch_add(1, Ordering::Release);
            }
        });
        for i in 0..WRITES {
            if flips.load(Ordering::Acquire) >= FLIPS {
                break;
            }
            let path = format!("roots/out/sub/f{i}.csv");
            match disk.write(&path, b"a\n", true) {
                Ok(()) => written += 1,
                Err(Refused::Outside(p)) => assert_eq!(path, p),
                Err(Refused::Unreadable(_)) => {}
            }
        }
        stop.store(true, Ordering::Release);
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

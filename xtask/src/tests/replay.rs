use super::*;

/// A checkout under git with the record of a replay of it, removed on drop.
struct Checkout(Workspace);

impl Checkout {
    fn replayed(name: &str, files: &[&str]) -> Self {
        let root = std::env::temp_dir().join(format!("xtask-{name}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("a stale checkout is removed");
        }
        let target = root.join("target");
        let checkout = Self(Workspace { root, target });
        checkout.write(".gitignore", "/target\n");
        for file in files {
            checkout.write(file, "before");
        }
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&checkout.0.root)
            .status()
            .expect("git starts");
        assert!(init.success(), "git init: {init}");
        assert_eq!(checkout.plan(), Replay::Sdks, "with no record");
        passed(&checkout.0).expect("the replay is recorded");
        checkout
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.root.join(file);
        let dir = path.parent().expect("a file is in a directory");
        std::fs::create_dir_all(dir).expect("the checkout is written");
        std::fs::write(path, text).expect("the checkout is written");
    }

    /// Returns the replay of the next check.
    fn plan(&self) -> Replay {
        clear(&self.0).expect("the last check's files are removed");
        plan(&self.0, false).expect("the replay is planned")
    }

    fn leaves_out(&self) -> bool {
        matches!(self.plan(), Replay::LeftOut(_))
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0.root) {
            eprintln!("the checkout {} stays: {e}", self.0.root.display());
        }
    }
}

const ABOUT: [&str; 14] = [
    "Cargo.lock",
    "conformance/a.test",
    "crates/adtb-exec/Cargo.toml",
    "crates/adtb-later/src/lib.rs",
    "crates/adtb-shell/src/describe.rs",
    "crates/adtb-sim/scripts/a.test",
    "crates/adtb-sim/tests/scripted/main.rs",
    "crates/adtb-sys/src/os.rs",
    "crates/adtb-wire/src/wire/value.rs",
    "crates/adtb/src/api/wire.rs",
    "devenv.lock",
    "rust-toolchain.toml",
    "sdk/python/adtb/codec.py",
    "xtask/src/sdk.rs",
];

const APART_FILES: [&str; 6] = [
    "crates/adtb-exec/src/lib.rs",
    "crates/adtb-lang/tests/a.rs",
    "crates/adtb-sim/src/net.rs",
    "crates/adtb-sim/tests/storage/main.rs",
    "docs/spec/wire.md",
    "lint/size.toml",
];

#[test]
fn a_replay_is_left_out_until_a_file_it_is_about_is_changed_added_or_deleted() {
    let checkout = Checkout::replayed("replay", &[&ABOUT[..], &APART_FILES].concat());
    assert!(checkout.leaves_out(), "nothing changed");
    for file in APART_FILES {
        checkout.write(file, "after");
        assert!(checkout.leaves_out(), "{file} is apart");
    }
    for file in ABOUT {
        checkout.write(file, "after");
        assert_eq!(checkout.plan(), Replay::Sdks, "{file} changed");
        std::fs::remove_file(checkout.0.root.join(file)).expect("the file is removed");
        assert_eq!(checkout.plan(), Replay::Sdks, "{file} is gone");
        checkout.write(file, "before");
        assert!(checkout.leaves_out(), "{file} is as it was");
    }
    checkout.write("crates/new/build.rs", "");
    assert_eq!(checkout.plan(), Replay::Sdks, "a file is new");
}

#[test]
fn only_a_whole_record_of_the_files_before_the_build_leaves_a_replay_out() {
    let checkout = Checkout::replayed("replay-record", &["Cargo.lock"]);
    let record = record(&checkout.0);
    let whole = std::fs::read(&record).expect("the record is read");
    for torn in [&whole[..0], &whole[..whole.len() - 1], b"\xff"] {
        std::fs::write(&record, torn).expect("the record is written");
        assert_eq!(checkout.plan(), Replay::Sdks, "{torn:?}");
    }

    checkout.write("Cargo.lock", "during");
    passed(&checkout.0).expect("an edited checkout is no error");
    assert_eq!(checkout.plan(), Replay::Sdks, "edited while it replayed");

    passed(&checkout.0).expect("the replay is recorded");
    assert!(checkout.leaves_out());
    std::os::unix::fs::symlink("Cargo.lock", checkout.0.root.join("link")).expect("a link is made");
    assert_eq!(checkout.plan(), Replay::Sdks, "a link has no place");
}

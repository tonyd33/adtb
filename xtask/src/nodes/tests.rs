use std::fmt::Write as _;
use std::process::Command;

use super::*;

/// The generated checkouts the search draws, each with every file of it changed once.
const TREES: u64 = 2;

const MEMBERS: usize = 4;
const DIRS: usize = 4;
const NODES: usize = 5;

/// The features the build turns on: those of the last member, whose links to others may need them.
const FEATURES: [&str; 2] = ["--features", "m3/f"];

/// When a member links another.
#[derive(Clone, Copy, PartialEq)]
enum Link {
    Always,
    InTests,
    WithFeature,
}

/// Pseudorandom draws from a seed.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).expect("31 bits fit") % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A cargo workspace under git, removed on drop.
struct Checkout(Workspace);

impl Checkout {
    fn new(name: &str) -> Self {
        let temp = std::env::temp_dir()
            .canonicalize()
            .expect("the temporary directory is there");
        let root = temp.join(format!("xtask-{name}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("a stale checkout is removed");
        }
        let target = root.join("target");
        let checkout = Self(Workspace { root, target });
        checkout.write(".gitignore", "/target\n");
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&checkout.0.root)
            .status()
            .expect("git starts");
        assert!(init.success(), "git init: {init}");
        checkout
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.root.join(file);
        let dir = path.parent().expect("a file is in a directory");
        std::fs::create_dir_all(dir).expect("the checkout is written");
        std::fs::write(path, text).expect("the checkout is written");
    }

    /// Write a workspace of `links.len()` members, each depending on those `links` names when it
    /// says.
    fn write_members(&self, links: &[Vec<(usize, Link)>]) {
        let mut members = Vec::new();
        let mut lock = "version = 4\n".to_owned();
        for (i, links) in links.iter().enumerate() {
            let optional: Vec<String> = (links.iter())
                .filter(|(_, when)| *when == Link::WithFeature)
                .map(|(of, _)| format!("dep:m{of}"))
                .collect();
            let mut manifest = format!(
                "[package]\nname = \"m{i}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nf = {optional:?}\n"
            );
            writeln!(
                lock,
                "\n[[package]]\nname = \"m{i}\"\nversion = \"0.1.0\"\ndependencies = ["
            )
            .expect("a string takes text");
            for (of, when) in links {
                let (table, more) = match when {
                    Link::Always => ("dependencies", ""),
                    Link::InTests => ("dev-dependencies", ""),
                    Link::WithFeature => ("dependencies", "\noptional = true"),
                };
                writeln!(manifest, "[{table}.m{of}]\npath = \"../m{of}\"{more}")
                    .expect("a string takes text");
                writeln!(lock, " \"m{of}\",").expect("a string takes text");
            }
            lock += "]\n";
            self.write(&format!("crates/m{i}/Cargo.toml"), &manifest);
            self.write(&format!("crates/m{i}/src/lib.rs"), "");
            self.write(&format!("crates/m{i}/tests/t.rs"), "");
            members.push(format!("\"crates/m{i}\""));
        }
        let members = members.join(", ");
        self.write(
            "Cargo.toml",
            &format!("[workspace]\nresolver = \"3\"\nmembers = [{members}]\n"),
        );
        self.write("Cargo.lock", &lock);
    }

    fn plan(&self, table: Table, command: &str) -> Nodes {
        let commands = (table.nodes.iter())
            .map(|node| (node.name.clone(), command.to_owned()))
            .collect();
        let hold = Hold::take(&self.0).expect("no other check runs");
        Nodes::plan_of(table, &self.0, hold, commands, false).expect("the check is planned")
    }

    /// Returns the names of the nodes the next check runs.
    fn runs(&self, table: Table) -> BTreeSet<String> {
        ran(&self.plan(table, "run"))
    }

    fn pass(&self, table: Table) {
        self.pass_while(table, || {});
    }

    /// Record the pass of each node that runs, calling `during` between the plan and the pass.
    fn pass_while(&self, table: Table, during: impl FnOnce()) {
        let nodes = self.plan(table, "run");
        during();
        let names: Vec<&str> = nodes.planned.keys().map(String::as_str).collect();
        nodes
            .passed(&self.0, &names)
            .expect("the nodes are recorded");
    }

    /// Returns each record by its path.
    fn records(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let dir = std::fs::read_dir(self.0.target.join("nodes")).expect("records are kept");
        dir.map(|entry| {
            let path = entry.expect("a record is listed").path();
            let held = std::fs::read(&path).expect("a record is read");
            (path, held)
        })
        .collect()
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0.root) {
            eprintln!("the checkout {} stays: {e}", self.0.root.display());
        }
    }
}

fn ran(nodes: &Nodes) -> BTreeSet<String> {
    (nodes.planned.keys())
        .filter(|name| nodes.runs(name))
        .cloned()
        .collect()
}

/// The directories a node declares, and the members it links, each with those whose sources and
/// tests are apart.
type Declared = (Vec<String>, Vec<(usize, Vec<usize>)>);

/// What the search generated, from which it says what a change must run.
struct World {
    links: Vec<Vec<(usize, Link)>>,
    nodes: Vec<Declared>,
    /// The node each needs, if any.
    needs: Vec<Option<usize>>,
    every_check: String,
}

impl World {
    fn drawn(draw: &mut Draw) -> Self {
        let links = (0..MEMBERS)
            .map(|i| {
                let mut links = Vec::new();
                for of in 0..i {
                    if draw.one_in(2) {
                        let when = [Link::Always, Link::InTests, Link::WithFeature];
                        links.push((of, when[draw.below(3)]));
                    }
                }
                links
            })
            .collect();
        let nodes = (0..NODES)
            .map(|_| {
                let paths = (0..draw.below(3))
                    .map(|_| {
                        let within = ["", "/sub", "/a"][draw.below(3)];
                        format!("d{}{within}", draw.below(DIRS))
                    })
                    .collect();
                let members = (0..draw.below(3))
                    .map(|_| {
                        let apart = (0..MEMBERS).filter(|_| draw.one_in(3)).collect();
                        (draw.below(MEMBERS), apart)
                    })
                    .collect();
                (paths, members)
            })
            .collect();
        Self {
            links,
            nodes,
            needs: (0..NODES)
                .map(|_| draw.one_in(4).then_some(draw.below(NODES)))
                .collect(),
            every_check: format!("d{}", draw.below(DIRS)),
        }
    }

    fn table(&self) -> Table {
        let name = |i: usize| format!("m{i}");
        let nodes = (self.nodes.iter().enumerate())
            .map(|(i, (paths, members))| {
                let paths = paths.iter().cloned().map(Input::Path);
                let members = members.iter().map(|(member, apart)| Input::Links {
                    member: name(*member),
                    apart: (apart.iter())
                        .flat_map(|of| ["src", "tests"].map(|d| format!("crates/m{of}/{d}")))
                        .collect(),
                });
                Node {
                    name: format!("n{i}"),
                    number: 1,
                    inputs: paths.chain(members).collect(),
                    needs: self.needs[i].iter().map(|of| format!("n{of}")).collect(),
                    in_suite: false,
                }
            })
            .collect();
        Table {
            nodes,
            every_key: vec!["Cargo.toml".to_owned(), "d0/a".to_owned()],
            every_check: vec![self.every_check.clone(), "checked".to_owned()],
            features: &FEATURES,
        }
    }

    fn reached(&self, from: usize, tests: bool) -> BTreeSet<usize> {
        let mut found = BTreeSet::from([from]);
        for (of, when) in &self.links[from] {
            if match when {
                Link::Always => true,
                Link::InTests => tests,
                Link::WithFeature => from == MEMBERS - 1,
            } {
                found.extend(self.reached(*of, false));
            }
        }
        found
    }

    /// Returns whether node `i` declares or links the file at `path`.
    fn declares(&self, i: usize, path: &str) -> bool {
        let (paths, members) = &self.nodes[i];
        let under = |dir: &str| path == dir || path.starts_with(&format!("{dir}/"));
        paths.iter().any(|dir| under(dir))
            || members.iter().any(|(member, apart)| {
                self.reached(*member, true).into_iter().any(|of| {
                    let [src, tests] =
                        ["src", "tests"].map(|d| under(&format!("crates/m{of}/{d}")));
                    let apart = apart.contains(&of);
                    under(&format!("crates/m{of}"))
                        && !(apart && src)
                        && !((apart || of != *member) && tests)
                })
            })
    }

    /// Returns the nodes a change of the file at `path` runs: all where it is a manifest or no node
    /// declares it, else those that do and what they need.
    fn must_run(&self, path: &str) -> BTreeSet<String> {
        let checked =
            path.starts_with(&format!("{}/", self.every_check)) || path.starts_with("checked/");
        let every = path.ends_with("Cargo.toml")
            || path == "d0/a"
            || !checked && !(0..NODES).any(|i| self.declares(i, path));
        self.with_needs(
            (0..NODES)
                .filter(|&i| every || self.declares(i, path))
                .collect(),
        )
    }

    /// Returns the names of the nodes of `run` and of those they need.
    fn with_needs(&self, mut run: BTreeSet<usize>) -> BTreeSet<String> {
        for _ in 0..NODES {
            run.extend(run.clone().into_iter().filter_map(|i| self.needs[i]));
        }
        run.into_iter().map(|i| format!("n{i}")).collect()
    }
}

#[test]
fn a_changed_file_runs_what_declares_or_links_it_and_an_unclaimed_one_runs_all() {
    let (mut some, mut all, mut none) = (0, 0, 0);
    let (mut undone, mut featured) = (0, 0);
    for seed in 1..=TREES {
        let draw = &mut Draw(0x9e37_79b9_7f4a_7c15 ^ seed);
        let world = World::drawn(draw);
        let checkout = Checkout::new(&format!("nodes-{seed}"));
        checkout.write_members(&world.links);
        let mut files = [
            "Cargo.toml",
            "stray/a",
            "checked/a",
            "checked/b",
            "checked/c",
        ]
        .map(str::to_owned)
        .to_vec();
        files.extend((0..DIRS).flat_map(|d| ["a", "sub/b"].map(|file| format!("d{d}/{file}"))));
        files.extend((0..MEMBERS).flat_map(|m| {
            ["Cargo.toml", "src/lib.rs", "tests/t.rs"].map(|file| format!("crates/m{m}/{file}"))
        }));
        for file in files.iter().filter(|file| !file.contains("m")) {
            checkout.write(file, "before");
        }
        checkout.pass(world.table());
        assert_eq!(checkout.runs(world.table()), BTreeSet::new(), "seed {seed}");
        let records = checkout.records();
        assert_eq!(records.len(), NODES, "seed {seed}");
        let put_back = || {
            for (record, held) in &records {
                std::fs::write(record, held).expect("a record is put back");
            }
        };
        let last = MEMBERS - 1;
        featured += (world.links[last].iter())
            .filter(|(_, when)| *when == Link::WithFeature)
            .filter(|(of, _)| {
                let source = format!("crates/m{of}/src/lib.rs");
                (0..NODES).any(|i| {
                    world.declares(i, &source) && world.nodes[i].1.iter().any(|(m, _)| *m == last)
                })
            })
            .count();
        let bare = Table {
            features: &[],
            ..world.table()
        };
        assert_eq!(checkout.runs(bare).len(), NODES, "seed {seed}: no feature");
        put_back();
        let failing = draw.below(NODES);
        failed(&checkout.0, &[format!("n{failing}")]).expect("a record is removed");
        assert_eq!(
            checkout.runs(world.table()),
            world.with_needs(BTreeSet::from([failing])),
            "seed {seed}: n{failing} failed outside a check"
        );
        for file in &files {
            put_back();
            let path = checkout.0.root.join(file);
            let before = std::fs::read_to_string(&path).expect("the file is read");
            let source = file.contains("m") && !file.ends_with("t.rs");
            let how = draw.below(if source { 2 } else { 4 });
            let change = || match how {
                0 => {
                    std::fs::write(&path, format!("{before}\n# after")).expect("it is written");
                    ("changed", file.clone())
                }
                1 => {
                    let beside = format!("{file}.new");
                    checkout.write(&beside, "");
                    ("got a new file beside it", beside)
                }
                2 => {
                    std::fs::remove_file(&path).expect("it is removed");
                    ("was removed", file.clone())
                }
                _ => {
                    std::fs::remove_file(&path).expect("it is removed");
                    std::os::unix::fs::symlink("/dev/null", &path).expect("a link is made");
                    ("became a link", file.clone())
                }
            };
            let undo = |changed: &str| {
                if changed != file {
                    std::fs::remove_file(checkout.0.root.join(changed)).expect("it is removed");
                } else if path.symlink_metadata().is_ok() && how > 0 {
                    std::fs::remove_file(&path).expect("it is removed");
                }
                checkout.write(file, &before);
            };
            let (what, changed) = change();
            let must = world.must_run(&changed);
            match must.len() {
                0 => none += 1,
                NODES => all += 1,
                _ => some += 1,
            }
            assert_eq!(
                checkout.runs(world.table()),
                must,
                "seed {seed}: {file} {what}"
            );
            undo(&changed);
            if draw.one_in(2) {
                continue;
            }
            for (record, _) in &records {
                remove(record).expect("a record is removed");
            }
            checkout.pass_while(world.table(), || undo(&change().1));
            let ran = checkout.runs(world.table());
            // The check knows of a file that came and went only by the directories over it.
            let must = if how == 1 {
                let held = (0..NODES).filter(|&i| world.declares(i, &changed));
                world.with_needs(held.collect())
            } else {
                must
            };
            assert!(
                if how == 0 {
                    ran == must
                } else {
                    ran.is_superset(&must)
                },
                "seed {seed}: {file} {what} and was put back during the check: {ran:?} ran, not {must:?}"
            );
            undone += usize::from(!must.is_empty() && must.len() < NODES);
        }
    }
    println!("{some} changes ran some nodes, {all} all and {none} none");
    println!("{undone} undone ones ran some, {featured} links needed the build's features");
    assert!(some >= 10 && all >= 5 && none >= 5 && undone >= 4 && featured >= 1);
}

#[test]
fn a_source_no_replay_is_about_exists_and_encodes_no_value_for_the_wire() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let table = table::table(Vec::new());
    let replay = (table.nodes.iter())
        .find(|node| node.name == REPLAY)
        .expect("the replay is a node");
    for input in &replay.inputs {
        if let Input::Links { apart, .. } = input {
            for path in apart {
                assert!(root.join(path).exists(), "{path} is gone");
            }
        }
    }
    let workspace = Workspace {
        root: root.to_path_buf(),
        target: root.join("target"),
    };
    let snapshot = Snapshot::take(&workspace, &table).expect("the checkout is read");
    let in_tests = |file: &Path| file.components().any(|part| part.as_os_str() == "tests");
    let left_out: Vec<&PathBuf> = (snapshot.undeclared(replay).into_iter())
        .filter(|file| file.starts_with("crates") && file.extension().is_some_and(|e| e == "rs"))
        .filter(|file| !in_tests(file))
        .collect();
    for part in [
        "crates/adtb/src/write",
        "crates/adtb/src/api",
        "crates/adtb-exec/src",
    ] {
        assert!(left_out.iter().any(|file| file.starts_with(part)), "{part}");
    }
    let mut encoding = Vec::new();
    for file in left_out {
        let text = std::fs::read_to_string(root.join(file)).expect("a source is read");
        // The ledger hashes rows in the wire encoding and sends none.
        let text = text
            .replace("use super::wire::RowEncoding;", "")
            .replace("use super::wire::{RowEncoding, Unencoded};", "");
        let encodes = text.contains("adtb_wire")
            || file.starts_with("crates/adtb")
                && ["wire::", "error_value::", "describe::"]
                    .iter()
                    .any(|codec| text.contains(codec));
        if encodes {
            encoding.push(file);
        }
    }
    assert_eq!(encoding, Vec::<&PathBuf>::new());
}

fn one_node(number: u32) -> Table {
    Table {
        nodes: vec![Node {
            name: "n".to_owned(),
            number,
            inputs: vec![Input::Path("a".to_owned())],
            needs: Vec::new(),
            in_suite: false,
        }],
        every_key: Vec::new(),
        every_check: Vec::new(),
        features: &[],
    }
}

#[test]
fn a_node_is_skipped_only_on_the_whole_record_of_a_pass_on_the_same_key() {
    let checkout = Checkout::new("nodes-record");
    checkout.write_members(&[Vec::new()]);
    checkout.write("a", "before");
    let runs = |table| !checkout.runs(table).is_empty();
    let kept = |held: &[u8]| {
        let record = record(&checkout.0, "n");
        std::fs::create_dir_all(record.parent().expect("a directory")).expect("it is made");
        std::fs::write(record, held).expect("the record is written");
    };
    assert!(runs(one_node(1)), "no record");
    assert!(runs(one_node(1)), "it ran and nothing said it passed");

    checkout.pass(one_node(1));
    let [(_, whole)] = checkout.records().try_into().expect("one record");
    assert!(!runs(one_node(1)), "nothing changed");
    for torn in [&whole[..0], &whole[..whole.len() - 1], b"\xff"] {
        kept(torn);
        assert!(runs(one_node(1)), "a record of {torn:?}");
    }
    kept(&whole);
    assert!(runs(one_node(2)), "its number was raised");
    kept(&whole);
    let other = checkout.plan(one_node(1), "run --more").runs("n");
    assert!(other, "its command line changed");

    kept(&whole);
    let hold = Hold::take(&checkout.0).expect("no other check runs");
    checkout.write("target/nodes/held/query", "");
    let all = Nodes::plan_of(one_node(1), &checkout.0, hold, BTreeMap::new(), true);
    assert!(
        !checkout.0.target.join("nodes/held/query").exists(),
        "all was asked and a result of the lint is held"
    );
    assert!(
        all.expect("the check is planned").runs("n"),
        "all was asked"
    );
    assert!(
        runs(one_node(1)),
        "a run removes the record until it passes"
    );

    let during = checkout.plan(one_node(1), "run");
    checkout.write("a", "during");
    during
        .passed(&checkout.0, &["n"])
        .expect("an edit is no error");
    let second = Hold::take(&checkout.0).map(|_| ());
    assert_eq!(
        second,
        Err(format!(
            "another check runs in {}: wait for it to end",
            checkout.0.target.display()
        ))
    );
    drop(during);
    assert!(runs(one_node(1)), "an input changed while it ran");
}

#[test]
fn a_watched_command_fails_naming_each_undeclared_file_a_process_of_it_opens() {
    let checkout = Checkout::new("nodes-watch");
    for file in ["dir/held", "dir/sub/free", "free/file"] {
        checkout.write(file, "text");
    }
    let root = &checkout.0.root;
    std::os::unix::fs::symlink("dir/held", root.join("link")).expect("a link is made");
    std::fs::create_dir_all(root.join("target")).expect("a directory is made");
    let list = root.join("target/list");
    let text = Undeclared::text(root, &[&PathBuf::from("dir/held")]);
    std::fs::write(&list, text).expect("the list is written");
    let undeclared = Undeclared::read(&list).expect("the list is read");
    let opens = |script: &str| {
        let script = format!("cd {root:?} && {script}");
        let command = ["sh", "-c", &script].map(OsString::from);
        watch::run("n", &command, &undeclared).map(|status| status.code())
    };
    let refused = |files: usize| {
        Err(format!(
            "n opened {files} files it does not declare: add them to its row of \
             xtask/src/nodes/table.rs; the command ended with exit status: 0"
        ))
    };
    for script in [
        "cat dir/held",
        "cat dir/held >target/copy",
        "sh -c 'sh -c \"cat dir/sub/../held\"'",
        "cat link",
        "cd dir && cat ./held",
        "cat /proc/self/cwd/dir/held",
        "cat dir/held 2>/dev/null; true",
        "ls dir",
        "ls .",
    ] {
        assert_eq!(opens(script), refused(1), "{script}");
    }
    assert_eq!(opens("cat dir/held && ls dir"), refused(2));
    for script in [
        "cat dir/sub/free free/file",
        "ls free dir/sub",
        "cat dir/gone; true",
    ] {
        assert_eq!(opens(script), Ok(Some(0)), "{script}");
    }
    assert_eq!(opens("exit 3"), Ok(Some(3)));
    // A thread takes one watcher, so the kernel refuses it the second.
    let nested = std::thread::scope(|s| {
        let twice = || {
            let first = watch::listen();
            let command = ["true"].map(OsString::from);
            let second = watch::run("n", &command, &undeclared).map(|status| status.code());
            (first.is_ok(), second)
        };
        s.spawn(twice).join().expect("the thread ends")
    });
    let refused = "the kernel refuses to watch n: Device or resource busy (os error 16); \
                   `cargo xtask check --all` runs it unwatched and records nothing";
    assert_eq!(nested, (true, Err(refused.to_owned())));
}

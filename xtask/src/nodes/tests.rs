use std::fmt::Write as _;
use std::process::Command;

use super::*;

/// The generated checkouts the search draws, each with every file of it changed once.
const TREES: u64 = 2;

const MEMBERS: usize = 4;
const DIRS: usize = 4;
const NODES: usize = 5;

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

    /// Write a workspace of `links.len()` members, each depending on those `links` names, as a
    /// dependency of its tests alone where it says so.
    fn write_members(&self, links: &[Vec<(usize, bool)>]) {
        let mut members = Vec::new();
        let mut lock = "version = 4\n".to_owned();
        for (i, links) in links.iter().enumerate() {
            let mut manifest = format!(
                "[package]\nname = \"m{i}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nf = []\n"
            );
            writeln!(
                lock,
                "\n[[package]]\nname = \"m{i}\"\nversion = \"0.1.0\"\ndependencies = ["
            )
            .expect("a string takes text");
            for (of, tests) in links {
                let table = if *tests {
                    "dev-dependencies"
                } else {
                    "dependencies"
                };
                writeln!(manifest, "[{table}.m{of}]\npath = \"../m{of}\"")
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
        Nodes::plan_of(table, &self.0, None, commands, false).expect("the check is planned")
    }

    /// Returns the names of the nodes the next check runs.
    fn runs(&self, table: Table) -> BTreeSet<String> {
        ran(&self.plan(table, "run"))
    }

    fn pass(&self, table: Table) {
        let nodes = self.plan(table, "run");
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

/// The directories a node declares, and the members it links, each with those apart.
type Declared = (Vec<String>, Vec<(usize, Vec<usize>)>);

/// What the search generated, from which it says what a change must run.
struct World {
    links: Vec<Vec<(usize, bool)>>,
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
                        links.push((of, draw.one_in(3)));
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
                    apart: apart.iter().copied().map(name).collect(),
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
        }
    }

    fn reached(&self, from: usize, tests: bool) -> BTreeSet<usize> {
        let mut found = BTreeSet::from([from]);
        for (of, only_tests) in &self.links[from] {
            if tests || !only_tests {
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

    /// Returns the nodes a change of the file at `path` runs: all where no node declares it, else
    /// those that do and what they need.
    fn must_run(&self, path: &str) -> BTreeSet<String> {
        let checked =
            path.starts_with(&format!("{}/", self.every_check)) || path.starts_with("checked/");
        let every = path == "Cargo.toml"
            || path == "d0/a"
            || !checked && !(0..NODES).any(|i| self.declares(i, path));
        let mut run: BTreeSet<usize> = (0..NODES)
            .filter(|&i| every || self.declares(i, path))
            .collect();
        for _ in 0..NODES {
            run.extend(run.clone().into_iter().filter_map(|i| self.needs[i]));
        }
        run.into_iter().map(|i| format!("n{i}")).collect()
    }
}

#[test]
fn a_changed_file_runs_what_declares_or_links_it_and_an_unclaimed_one_runs_all() {
    let (mut some, mut all, mut none) = (0, 0, 0);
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
        for file in &files {
            let path = checkout.0.root.join(file);
            let before = std::fs::read_to_string(&path).expect("the file is read");
            let source = file.contains("m") && !file.ends_with("t.rs");
            let (what, changed) = match draw.below(if source { 2 } else { 4 }) {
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
            if changed != *file {
                std::fs::remove_file(checkout.0.root.join(&changed)).expect("it is removed");
            } else if path.symlink_metadata().is_ok() {
                std::fs::remove_file(&path).expect("it is removed");
            }
            checkout.write(file, &before);
            for (record, held) in &records {
                std::fs::write(record, held).expect("a record is put back");
            }
        }
    }
    println!("{some} changes ran some nodes, {all} all and {none} none");
    assert!(some >= 10 && all >= 5 && none >= 5);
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
    let other = checkout.plan(one_node(1), "run --more");
    assert!(other.runs("n"), "its command line changed");

    kept(&whole);
    let all = Nodes::plan_of(one_node(1), &checkout.0, None, BTreeMap::new(), true);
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
}

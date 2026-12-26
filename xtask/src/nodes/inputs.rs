//! The files, crates and variables of a checkout as one moment has them, and the key of a node on
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::{Input, Node, STEP, Table};
use crate::sets::binary_id;
use crate::step;
use crate::workspace::Workspace;

/// The variables a node sees, their values in every key.
const LET_IN: [&str; 28] = [
    "AS",
    "CARGO_HOME",
    "COMPILER_PATH",
    "CPATH",
    "CPLUS_INCLUDE_PATH",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    "C_INCLUDE_PATH",
    "GCC_EXEC_PREFIX",
    "HOME",
    "ICU4X_DATA_DIR",
    "LANG",
    "LD",
    "LD_LIBRARY_PATH",
    "LIBRARY_PATH",
    "LOCALE_ARCHIVE",
    "LOGNAME",
    "NEXTEST_PROFILE",
    "PATH",
    "PKG_CONFIG_PATH",
    "PYTHONHASHSEED",
    "PYTHONNOUSERSITE",
    "PYTHONPATH",
    "RING_PREGENERATE_ASM",
    "RUSTUP_HOME",
    "SOURCE_DATE_EPOCH",
    "TMPDIR",
    "USER",
];

/// The first letters of the other variables a node sees.
const LET_IN_ALIKE: [&str; 5] = ["ADTB_", "CARGO_TARGET_", "LC_", "NIX_", "RUST_LIBC_"];

/// What the C compiler of a build script is told by, each by its own name, after `HOST_` or
/// `TARGET_` and before `_` and a target.
const COMPILER: [&str; 11] = [
    "AR",
    "ARFLAGS",
    "CC",
    "CFLAGS",
    "CXX",
    "CXXFLAGS",
    "CXXSTDLIB",
    "NVCC",
    "RANLIB",
    "RANLIBFLAGS",
    "SDKROOT",
];

/// Returns the variables of this process that a node sees.
pub(super) fn let_in() -> impl Iterator<Item = (OsString, OsString)> {
    std::env::vars_os().filter(|(name, _)| {
        name.to_str().is_some_and(|name| {
            let tool = ["HOST_", "TARGET_"]
                .iter()
                .find_map(|of| name.strip_prefix(of));
            let tool = tool.unwrap_or(name);
            LET_IN.contains(&name)
                || LET_IN_ALIKE.iter().any(|alike| name.starts_with(alike))
                || COMPILER.iter().any(|of| {
                    (tool.strip_prefix(of)).is_some_and(|to| to.is_empty() || to.starts_with('_'))
                })
        })
    })
}

/// The packages of the workspace's build, resolved with the features it turns on.
pub(super) struct Packages {
    /// The nextest id of each test binary, with its member.
    pub(super) tests: Vec<(String, String)>,
    /// The directory from the root of each member, by its id.
    members: BTreeMap<String, PathBuf>,
    /// The id of each member by its name.
    ids: BTreeMap<String, String>,
    /// The packages each links or builds with, by their ids, the second those of its tests.
    links: BTreeMap<String, [Vec<String>; 2]>,
}

impl Packages {
    pub(super) fn read(workspace: &Workspace, features: &[&str]) -> Result<Self, String> {
        let metadata = step::output(
            STEP,
            workspace
                .cargo(&["metadata"])
                .args(["--format-version", "1"])
                .args(features),
        )?;
        let metadata: Value = serde_json::from_slice(&metadata)
            .map_err(|e| format!("cargo metadata printed no JSON: {e}"))?;
        Self::of(&workspace.root, &metadata)
            .ok_or_else(|| "cargo metadata printed no packages this reads".to_owned())
    }

    fn of(root: &Path, metadata: &Value) -> Option<Self> {
        let mut packages = Self {
            tests: Vec::new(),
            members: BTreeMap::new(),
            ids: BTreeMap::new(),
            links: BTreeMap::new(),
        };
        let members: BTreeSet<&str> = strings(&metadata["workspace_members"])?;
        for package in metadata["packages"].as_array()? {
            let id = package["id"].as_str()?;
            if !members.contains(id) {
                continue;
            }
            let dir = Path::new(package["manifest_path"].as_str()?).parent()?;
            let dir = dir.strip_prefix(root).ok()?.to_path_buf();
            let name = package["name"].as_str()?.to_owned();
            for target in package["targets"].as_array()? {
                if target["test"].as_bool()? {
                    let kind = target["kind"][0].as_str()?;
                    let id = binary_id(&name, kind, target["name"].as_str()?);
                    packages.tests.push((id, name.clone()));
                }
            }
            packages.ids.insert(name, id.to_owned());
            packages.members.insert(id.to_owned(), dir);
        }
        for node in metadata["resolve"]["nodes"].as_array()? {
            let id = node["id"].as_str()?.to_owned();
            let mut links = [Vec::new(), Vec::new()];
            for link in node["deps"].as_array()? {
                let kinds = link["dep_kinds"].as_array()?;
                let tests = kinds.iter().all(|kind| kind["kind"] == "dev");
                links[usize::from(tests)].push(link["pkg"].as_str()?.to_owned());
            }
            packages.links.insert(id, links);
        }
        Some(packages)
    }

    /// Returns the id of the member `name`.
    fn id(&self, name: &str) -> Result<&str, String> {
        (self.ids.get(name).map(String::as_str))
            .ok_or_else(|| format!("the workspace has no member {name}"))
    }

    /// Returns the names of the members the tests of `member` build with, `member` among them.
    pub(super) fn linked_members(&self, member: &str) -> Result<BTreeSet<&str>, String> {
        let linked = self.linked(self.id(member)?)?;
        Ok((self.ids.iter())
            .filter(|(_, id)| linked.contains(id.as_str()))
            .map(|(name, _)| name.as_str())
            .collect())
    }

    /// Returns the ids of the package `id` and of each it builds with, its own tests' among them.
    fn linked(&self, id: &str) -> Result<BTreeSet<&str>, String> {
        let links = |id: &str| {
            (self.links.get(id)).ok_or_else(|| format!("cargo metadata resolves no package {id}"))
        };
        let mut found = BTreeSet::new();
        let mut next: Vec<&str> = links(id)?.iter().flatten().map(String::as_str).collect();
        while let Some(id) = next.pop() {
            if found.insert(id) {
                next.extend(links(id)?[0].iter().map(String::as_str));
            }
        }
        let (id, _) = self.links.get_key_value(id).ok_or("no package")?;
        found.insert(id);
        Ok(found)
    }
}

fn strings(value: &Value) -> Option<BTreeSet<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}

type Hashes = BTreeMap<PathBuf, Result<String, String>>;

/// The inputs of every node as one moment has them.
pub(super) struct Snapshot {
    root: PathBuf,
    target: PathBuf,
    /// The hash of each file git tracks or would track, or why it has none.
    files: Hashes,
    /// The change time of each of them and of each directory over one, read before the hashes.
    written: BTreeMap<PathBuf, String>,
    packages: Result<Packages, String>,
    /// The lines of every key that name no file.
    every: String,
    /// The files that are in every key.
    common: BTreeSet<PathBuf>,
}

/// The inputs of a node, a line for each of its name and its value.
pub(super) struct Key {
    /// Those a record holds.
    pub(super) inputs: String,
    /// When each file and each directory over one was last written, which tells an edit that was
    /// undone.
    pub(super) written: String,
}

impl Snapshot {
    pub(super) fn take(workspace: &Workspace, table: &Table) -> Result<Self, String> {
        let Files {
            hashes: files,
            written,
        } = files(&workspace.root)?;
        let mut snapshot = Self {
            root: workspace.root.clone(),
            target: workspace.target.clone(),
            files,
            written,
            packages: Packages::read(workspace, table.features),
            every: String::new(),
            common: BTreeSet::new(),
        };
        snapshot.every = snapshot.environment()?;
        snapshot.every += &format!("the features of the build\t{:?}\n", table.features);
        let mut claimed = BTreeSet::new();
        for input in table.nodes.iter().flat_map(|node| &node.inputs) {
            // A node whose input has no place runs, and what it would claim is every node's.
            if let Ok(files) = snapshot.of(input) {
                claimed.extend(files);
            }
        }
        claimed.extend(snapshot.under(&table.every_check));
        let every_key: BTreeSet<_> = snapshot.under(&table.every_key).collect();
        let common = (snapshot.files.keys())
            .filter(|file| {
                // A manifest anywhere can change what cargo builds of each member.
                !claimed.contains(file) || every_key.contains(file) || file.ends_with("Cargo.toml")
            })
            .cloned()
            .collect();
        snapshot.common = common;
        Ok(snapshot)
    }

    /// Returns the key of `node` run by `command`, or why an input cannot be read or placed.
    pub(super) fn key(&self, node: &Node, command: &str) -> Result<Key, String> {
        let mut lines = self.every.clone();
        let mut line = |input: &str, value: &str| {
            writeln!(lines, "{input}\t{value:?}").map_err(|e| format!("writing a key: {e}"))
        };
        line("its number", &node.number.to_string())?;
        line("its command line", &self.placed(command))?;
        let mut files: BTreeSet<&PathBuf> = self.common.iter().collect();
        for input in &node.inputs {
            files.extend(self.of(input)?);
        }
        for file in &files {
            line(&format!("{file:?}"), self.files[*file].as_ref()?)?;
        }
        let over: BTreeSet<&Path> = files.iter().flat_map(|file| file.ancestors()).collect();
        let mut written = String::new();
        for path in over {
            let time = (self.written.get(path))
                .ok_or_else(|| format!("{} came while the check read it", path.display()))?;
            written += &format!("the time of {path:?}\t{time}\n");
        }
        Ok(Key {
            inputs: lines,
            written,
        })
    }

    /// Returns the files `node` does not declare, none for a node that has no key to record.
    pub(super) fn undeclared(&self, node: &Node) -> Vec<&PathBuf> {
        let mut declared: BTreeSet<&PathBuf> = self.common.iter().collect();
        for input in &node.inputs {
            match self.of(input) {
                Ok(files) => declared.extend(files),
                Err(_) => return Vec::new(),
            }
        }
        let files = self.files.keys();
        files.filter(|file| !declared.contains(file)).collect()
    }

    /// Returns the files of `input`, or why it has none.
    fn of<'a>(&'a self, input: &'a Input) -> Result<BTreeSet<&'a PathBuf>, String> {
        let files: BTreeSet<_> = match input {
            Input::Path(path) => self.under(std::slice::from_ref(path)).collect(),
            Input::Links { member, apart } => {
                let packages = self.packages.as_ref()?;
                let mut files = BTreeSet::new();
                for id in packages.linked(packages.id(member)?)? {
                    let Some(dir) = packages.members.get(id) else {
                        continue;
                    };
                    let own = packages.id(member) == Ok(id);
                    let left_out = |file: &Path| {
                        !own && file.starts_with(dir.join("tests"))
                            || apart.iter().any(|path| file.starts_with(path))
                    };
                    files.extend(self.inside(dir).filter(|file| !left_out(file)));
                }
                files
            }
        };
        if files.is_empty() {
            return Err(match input {
                Input::Path(path) => format!("no file is under {path}"),
                Input::Links { member, .. } => format!("{member} has no file"),
            });
        }
        Ok(files)
    }

    fn under<'a>(&'a self, paths: &'a [String]) -> impl Iterator<Item = &'a PathBuf> {
        paths.iter().flat_map(|path| self.inside(Path::new(path)))
    }

    /// Returns the file `path`, or each file under it.
    fn inside(&self, path: &Path) -> impl Iterator<Item = &PathBuf> {
        let within = path.to_path_buf();
        (self.files.range(path.to_path_buf()..))
            .map(|(file, _)| file)
            .take_while(move |file| file.starts_with(&within))
    }

    /// Returns `text` with the target directory and the root replaced by what no checkout changes.
    fn placed(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (dir, name) in [(&self.target, "TARGET"), (&self.root, "ROOT")] {
            if let Some(dir) = dir.to_str() {
                text = text.replace(dir, name);
            }
        }
        text
    }

    /// Returns the lines of the variables a node sees and of the kernel and the cores it runs on,
    /// each directory of `PATH` as its links resolve, which names the toolchain of a dev shell.
    fn environment(&self) -> Result<String, String> {
        let host = "/proc/sys/kernel/osrelease";
        let kernel =
            std::fs::read_to_string(host).map_err(|e| format!("{STEP}: reading {host}: {e}"))?;
        let cores = std::thread::available_parallelism()
            .map_err(|e| format!("{STEP}: counting the cores: {e}"))?;
        let mut lines = format!("the kernel\t{kernel:?}\nthe cores\t{cores}\n");
        for (name, value) in let_in().collect::<BTreeMap<_, _>>() {
            let value = if name == "PATH" {
                let dirs = std::env::split_paths(&value)
                    .map(|dir| dir.canonicalize().unwrap_or(dir).into_os_string());
                dirs.collect::<Vec<_>>().join(OsStr::new(":"))
            } else {
                value
            };
            let (name, value) = (name.to_string_lossy(), value.to_string_lossy());
            lines += &format!("the variable {name}\t{:?}\n", self.placed(&value));
        }
        Ok(lines)
    }
}

/// Files of a checkout as one moment has them.
pub(super) struct Files {
    /// The hash of each, with whether it is executable, or why it has none.
    hashes: Hashes,
    /// The change time of each and of each directory over one, read before the hashes.
    written: BTreeMap<PathBuf, String>,
}

impl Files {
    /// Read the files `paths` names from `root`. One that is gone is left out.
    pub(super) fn read(root: &Path, paths: BTreeSet<PathBuf>) -> Result<Self, String> {
        let mut hashes = Hashes::new();
        let mut modes = Vec::new();
        let mut written = BTreeMap::new();
        for over in paths.iter().flat_map(|path| path.ancestors()) {
            if !written.contains_key(over)
                && let Ok(found) = root.join(over).symlink_metadata()
            {
                let time = format!("{}.{:09}", found.ctime(), found.ctime_nsec());
                written.insert(over.to_path_buf(), time);
            }
        }
        for path in paths {
            match root.join(&path).symlink_metadata() {
                Ok(found) if found.is_file() => {
                    modes.push((path, found.permissions().mode() & 0o100 != 0));
                }
                Ok(_) => {
                    let why = format!("{} is no regular file", path.display());
                    hashes.insert(path, Err(why));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    let why = format!("reading {}: {e}", path.display());
                    hashes.insert(path, Err(why));
                }
            }
        }
        for some in modes.chunks(1000) {
            let args = ["hash-object", "--no-filters", "--"].map(PathBuf::from);
            let paths = some.iter().map(|(path, _)| path);
            let hashed = git(root, args.iter().chain(paths))?;
            let hashed =
                String::from_utf8(hashed).map_err(|e| format!("git wrote no UTF-8: {e}"))?;
            let hashed: Vec<&str> = hashed.lines().collect();
            if hashed.len() != some.len() {
                return Err(format!(
                    "git wrote {} hashes of {} files",
                    hashed.len(),
                    some.len()
                ));
            }
            for ((path, runs), hash) in some.iter().zip(hashed) {
                let runs = if *runs { " and executable" } else { "" };
                hashes.insert(path.clone(), Ok(format!("{hash}{runs}")));
            }
        }
        Ok(Self { hashes, written })
    }

    pub(super) fn paths(&self) -> BTreeSet<PathBuf> {
        self.hashes.keys().cloned().collect()
    }

    /// Returns the hash of `file`, or why it has none.
    pub(super) fn hash(&self, file: &Path) -> Result<&str, String> {
        match self.hashes.get(file) {
            Some(hash) => hash.as_deref().map_err(Clone::clone),
            None => Err(format!("{} is not there", file.display())),
        }
    }

    /// Returns whether `file` is in `after` as it is here and neither it nor a directory over it
    /// was written between the two.
    pub(super) fn same(&self, after: &Self, file: &Path) -> bool {
        self.hash(file)
            .is_ok_and(|hash| after.hash(file) == Ok(hash))
            && (file.ancestors()).all(|over| self.written.get(over) == after.written.get(over))
    }
}

/// Returns each file git tracks or would track in the checkout at `root`.
fn files(root: &Path) -> Result<Files, String> {
    let args = "ls-files -z --cached --others --exclude-standard";
    let listed = git(root, args.split(' '))?;
    let paths = listed.split(|&byte| byte == 0).filter(|p| !p.is_empty());
    let paths = paths.map(|path| PathBuf::from(OsStr::from_bytes(path)));
    Files::read(root, paths.collect())
}

fn git(root: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>, String> {
    let mut git = Command::new("git");
    step::output(STEP, git.arg("-C").arg(root).args(args))
}

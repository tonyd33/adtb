//! The workspace's packages as `cargo metadata` reports them offline, and the dependencies of a
//! shipped package on a test-support crate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Deserialize;

use super::STEP;
use crate::step;
use crate::workspace::Workspace;

/// The feature that adds what tests need to a shipped package.
const TESTING: &str = "testing";

/// A test-support package the feature [`TESTING`] of a shipped one may link.
struct Exception {
    package: &'static str,
    /// The shipped packages that may link it, each by itself; any one, through any other, when
    /// none is named.
    of: &'static [&'static str],
    /// Each workspace package it may itself be built with.
    built_with: &'static [&'static str],
}

const EXCEPTIONS: [Exception; 2] = [
    // Each engine crate compiles itself at the simulator's runtime, whose instances its dependents
    // link in place of compiling their own.
    Exception {
        package: "adtb-sim",
        of: &[],
        built_with: &["adtb-sys"],
    },
    // A program a test starts has the heap cap only when it links the allocator itself, and a
    // program is built without development dependencies.
    Exception {
        package: "adtb-heap-cap",
        of: &["adtb-codegen", "adtb-shell"],
        built_with: &[],
    },
];

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
pub(super) struct Package {
    pub(super) name: String,
    pub(super) targets: Vec<Target>,
    dependencies: Vec<Dependency>,
    features: BTreeMap<String, Vec<String>>,
    metadata: Option<serde_json::Value>,
}

impl Package {
    pub(super) fn test_support(&self) -> bool {
        self.metadata
            .as_ref()
            .is_some_and(|m| m["adtb"]["test-support"] == true)
    }

    /// Returns the names the package's code may give the crates outside it: its own library's
    /// and those of its dependencies other than development ones.
    pub(super) fn externs(&self) -> BTreeSet<String> {
        self.dependencies
            .iter()
            .filter(|d| d.kind.as_deref() != Some("dev"))
            .map(Dependency::called)
            .chain([self.name.as_str()])
            .map(|name| name.replace('-', "_"))
            .collect()
    }

    /// Returns the dependencies built with the package itself.
    fn built(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(|d| d.kind.as_deref() != Some("dev"))
    }
}

#[derive(Deserialize)]
pub(super) struct Target {
    pub(super) name: String,
    pub(super) kind: Vec<String>,
    pub(super) src_path: PathBuf,
}

impl Target {
    pub(super) fn library(&self) -> bool {
        self.kind
            .iter()
            .any(|k| matches!(k.as_str(), "lib" | "rlib" | "proc-macro"))
    }
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    rename: Option<String>,
    kind: Option<String>,
    optional: bool,
    uses_default_features: bool,
    features: Vec<String>,
}

impl Dependency {
    fn called(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

/// Returns the workspace's packages, read offline.
pub(super) fn packages(workspace: &Workspace) -> Result<Vec<Package>, String> {
    let output = step::output(
        STEP,
        workspace
            .cargo(&["metadata"])
            .args(["--offline", "--format-version", "1", "--no-deps"]),
    )?;
    let metadata: Metadata = serde_json::from_slice(&output)
        .map_err(|e| format!("{STEP}: cargo metadata printed no workspace: {e}"))?;
    Ok(metadata.packages)
}

/// The fix each line of `problems` names.
const FIX: &str = "enable the feature testing only from a feature testing or a development dependency, and name a test-support crate only in a development dependency";

/// The fix of a dependency an exception may not have.
const APART: &str = "make it a development dependency, or drop it";

type Packages<'p> = BTreeMap<&'p str, &'p Package>;

/// Returns a line for each test-support package and each feature [`TESTING`] a shipped package's
/// build reaches through its dependencies other than development ones: with its default features,
/// with each other feature but [`TESTING`], and with all of those together. With [`TESTING`] on, and
/// with every feature on, returns one for each test-support package that no [`EXCEPTIONS`] entry
/// lets it link. Returns one also for each workspace package an exception is built with and may not be.
pub(super) fn problems(packages: &[Package]) -> Vec<String> {
    let by_name: Packages = packages.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut problems = Vec::new();
    for package in by_name.values().filter(|p| !p.test_support()) {
        let name = package.name.as_str();
        let base: BTreeSet<&str> = package
            .features
            .get_key_value("default")
            .map(|(f, _)| f.as_str())
            .into_iter()
            .collect();
        let others: Vec<&str> = package
            .features
            .keys()
            .map(String::as_str)
            .filter(|f| *f != "default" && *f != TESTING)
            .collect();
        let mut builds = vec![("its default build".to_owned(), base.clone())];
        for feature in &others {
            let mut start = base.clone();
            start.insert(feature);
            builds.push((format!("the feature {feature}"), start));
        }
        let mut all = base.clone();
        all.extend(others.iter().copied());
        builds.push(("its features but testing together".to_owned(), all.clone()));
        let plain = builds.len();
        if let Some((testing, _)) = package.features.get_key_value(TESTING) {
            let mut start = base.clone();
            start.insert(testing);
            builds.push(("the feature testing".to_owned(), start));
            all.insert(testing);
            builds.push(("its features together".to_owned(), all));
        }
        let mut known = BTreeSet::new();
        for (at, (shown, start)) in builds.into_iter().enumerate() {
            match Build::reach(&by_name, name, start) {
                Ok(build) => {
                    for line in build.findings(&by_name, at >= plain) {
                        if known.insert(line.clone()) {
                            problems.push(format!("{name}: {shown} {line}: {FIX}"));
                        }
                    }
                }
                Err(e) => problems.push(format!("{name}: {shown}: {e}")),
            }
        }
    }
    for exception in &EXCEPTIONS {
        let Some(package) = by_name.get(exception.package) else {
            continue;
        };
        for dependency in package.built() {
            let name = dependency.name.as_str();
            if by_name.contains_key(name) && !exception.built_with.contains(&name) {
                problems.push(format!(
                    "{}: shipped crates link it under the feature testing, and it depends on {name}: {APART}",
                    exception.package
                ));
            }
        }
    }
    problems
}

/// One build of a package: each package it reaches with the features enabled on it.
struct Build<'p> {
    root: &'p str,
    on: BTreeMap<&'p str, BTreeSet<&'p str>>,
    /// Each package reached but the first, with the package that first reached it.
    via: BTreeMap<&'p str, &'p str>,
}

/// A feature of a dependency, by the name the package calls it.
struct DepFeature<'p> {
    dep: &'p str,
    feature: &'p str,
}

/// What a package's enabled features enable.
#[derive(Default)]
struct Expanded<'p> {
    features: BTreeSet<&'p str>,
    /// The optional dependencies they enable, by the name the package calls each.
    deps: BTreeSet<&'p str>,
    /// Each feature they enable on a dependency, by the name the package calls it, whether or not
    /// they enable the dependency itself.
    dep_features: Vec<DepFeature<'p>>,
}

impl<'p> Build<'p> {
    /// Returns the build of the package `root` with the features `start`, its features unified
    /// over the workspace's packages as cargo unifies them.
    fn reach(
        packages: &Packages<'p>,
        root: &'p str,
        start: BTreeSet<&'p str>,
    ) -> Result<Self, String> {
        let mut build = Self {
            root,
            on: BTreeMap::from([(root, start)]),
            via: BTreeMap::new(),
        };
        while build.step(packages)? {}
        Ok(build)
    }

    /// Enable what the features enabled so far enable, and returns whether anything was new.
    fn step(&mut self, packages: &Packages<'p>) -> Result<bool, String> {
        let mut enable: Vec<(&'p str, &'p str, Option<&'p str>)> = Vec::new();
        for (&name, features) in &self.on {
            let package = packages[name];
            let expanded = expand(package, features)?;
            enable.extend(expanded.features.iter().map(|&f| (name, name, Some(f))));
            for dependency in package.built() {
                let called = dependency.called();
                if dependency.optional && !expanded.deps.contains(called) {
                    continue;
                }
                let Some((&target, _)) = packages.get_key_value(dependency.name.as_str()) else {
                    continue;
                };
                enable.push((name, target, None));
                if dependency.uses_default_features {
                    enable.push((name, target, Some("default")));
                }
                let asked = dependency.features.iter().map(String::as_str);
                let unified = expanded
                    .dep_features
                    .iter()
                    .filter(|DepFeature { dep, .. }| *dep == called)
                    .map(|DepFeature { feature: f, .. }| *f);
                enable.extend(asked.chain(unified).map(|f| (name, target, Some(f))));
            }
        }
        let mut changed = false;
        for (from, target, feature) in enable {
            if target != self.root && target != from {
                self.via.entry(target).or_insert(from);
            }
            let on = self.on.entry(target).or_insert_with(|| {
                changed = true;
                BTreeSet::new()
            });
            let Some(feature) = feature else {
                continue;
            };
            match packages[target].features.get_key_value(feature) {
                Some((feature, _)) => changed |= on.insert(feature.as_str()),
                None if feature == "default" => {}
                None => {
                    return Err(format!(
                        "{from} enables the feature {feature} of {target}, which declares no such feature"
                    ));
                }
            }
        }
        Ok(changed)
    }

    /// Returns a line for each test-support package the build reaches and each package it enables
    /// the feature [`TESTING`] on, or, `testing`, for each test-support package it reaches that no
    /// exception lets it.
    fn findings(&self, packages: &Packages<'p>, testing: bool) -> Vec<String> {
        let mut lines = Vec::new();
        for (&name, features) in &self.on {
            let through = self.through(name);
            if packages[name].test_support() {
                if !(testing && self.excepted(name)) {
                    lines.push(format!("links the test-support crate {name}{through}"));
                }
            } else if !testing && features.contains(TESTING) {
                lines.push(format!("enables the feature {TESTING} of {name}{through}"));
            }
        }
        lines
    }

    /// Returns whether an exception lets the root's feature [`TESTING`] link `name`.
    fn excepted(&self, name: &str) -> bool {
        EXCEPTIONS.iter().any(|exception| {
            exception.package == name
                && (exception.of.is_empty()
                    || exception.of.contains(&self.root) && self.via.get(name) == Some(&self.root))
        })
    }

    /// Returns the packages from the root to `name`, each reaching the next, none for the root.
    fn through(&self, name: &str) -> String {
        if name == self.root {
            return String::new();
        }
        let mut chain = vec![name];
        let mut at = name;
        while let Some(&from) = self.via.get(at) {
            chain.push(from);
            at = from;
        }
        chain.reverse();
        format!(" through {}", chain.join(", "))
    }
}

/// Returns what the features `features` of `package` enable, failing on an entry naming no
/// feature of it.
fn expand<'p>(package: &'p Package, features: &BTreeSet<&'p str>) -> Result<Expanded<'p>, String> {
    let mut expanded = Expanded::default();
    let mut todo: Vec<&str> = features.iter().copied().collect();
    while let Some(feature) = todo.pop() {
        let Some((feature, entries)) = package.features.get_key_value(feature) else {
            return Err(format!(
                "{} names the feature {feature}, which it does not declare",
                package.name
            ));
        };
        if !expanded.features.insert(feature.as_str()) {
            continue;
        }
        for entry in entries {
            if let Some(dep) = entry.strip_prefix("dep:") {
                expanded.deps.insert(dep);
            } else if let Some((dep, enabled)) = entry.split_once('/') {
                match dep.strip_suffix('?') {
                    Some(weak) => expanded.dep_features.push(DepFeature {
                        dep: weak,
                        feature: enabled,
                    }),
                    None => {
                        expanded.deps.insert(dep);
                        expanded.dep_features.push(DepFeature {
                            dep,
                            feature: enabled,
                        });
                        if package.features.contains_key(dep) {
                            todo.push(dep);
                        }
                    }
                }
            } else {
                todo.push(entry);
            }
        }
    }
    Ok(expanded)
}

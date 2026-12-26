//! How many builds of one member a stage makes, counted from cargo's own messages.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::step::{self, Meter, say};

/// The most builds each stage makes of one target of a member, each build another set of features
/// of it or of what it depends on: the test binaries and what they start are one graph, and clippy
/// lints the members with their test features and without.
const MOST: [(&str, usize); 2] = [("build", 1), ("clippy", 2)];

/// The members with one build more in each stage: cargo builds what a build script links apart from
/// the same crates in the program, and the build script of `adtb-codegen-tests` runs the generator.
const IN_A_BUILD_SCRIPT: [&str; 3] = ["adtb-codegen", "adtb-heap-cap", "adtb-lang"];

/// The arguments that turn on the features the test binaries are built with.
pub(crate) const FEATURES: [&str; 2] = ["--features", "adtb-shell/testing"];

/// The cargo argument that writes a message of each build to standard output and leaves the
/// diagnostics on standard error.
pub(crate) const MESSAGES: &str = "json-render-diagnostics";

/// Returns the id nextest gives the test binary of the target `name` of `member`.
pub(crate) fn binary_id(member: &str, kind: &str, name: &str) -> String {
    match kind {
        "test" => format!("{member}::{name}"),
        "bin" | "example" | "bench" => format!("{member}::{kind}/{name}"),
        _ => member.to_owned(),
    }
}

/// The builds one stage made, by member and target of it.
#[derive(Debug, Default)]
pub(crate) struct Builds {
    made: BTreeMap<(String, String), BTreeSet<String>>,
    /// The file cargo or rustc wrote of what each build read, with the build's member and the
    /// test binary it made.
    read: Vec<(PathBuf, String, Option<String>)>,
}

/// A file a member was built from.
#[derive(Debug)]
pub(crate) struct Source {
    pub member: String,
    /// The nextest id of the test binary built, `None` for a build that others link or start.
    pub test: Option<String>,
    /// The file, from the root of the workspace or absolute.
    pub file: PathBuf,
}

impl Builds {
    /// Run `cargo`, which writes [`MESSAGES`], and print its cost. Returns its builds.
    pub(crate) fn of(stage: &str, cargo: &mut Command) -> Result<Self, String> {
        let meter = Meter::start();
        let output = step::output(stage, cargo)?;
        say(format_args!(
            "{stage}: {}: {}",
            meter.cost(),
            step::shown(cargo)
        ))?;
        let mut builds = Self::default();
        match builds.count(stage, &output)?.as_slice() {
            [] => Ok(builds),
            others => Err(format!("{stage}: cargo wrote {others:?}")),
        }
    }

    /// Count the builds the messages in `output` name. Returns its other lines.
    pub(crate) fn count(&mut self, stage: &str, output: &[u8]) -> Result<Vec<String>, String> {
        let output = std::str::from_utf8(output)
            .map_err(|e| format!("{stage}: cargo wrote no UTF-8: {e}"))?;
        let mut others = Vec::new();
        for line in output.lines() {
            let message: Value = serde_json::from_str(line)
                .map_err(|e| format!("{stage}: cargo wrote a line that is no JSON: {e}: {line}"))?;
            match message["reason"].as_str() {
                Some("compiler-artifact") => self.artifact(stage, &message)?,
                Some("build-script-executed") => self.script(stage, &message)?,
                Some(_) => {}
                None => others.push(line.to_owned()),
            }
        }
        Ok(others)
    }

    /// Returns the nextest id of the test binary `message` tells of, `None` for a package of no
    /// member.
    pub(crate) fn test_id(stage: &str, message: &Value) -> Result<Option<String>, String> {
        let target = &message["target"];
        let id = |member| {
            Some(binary_id(
                member,
                target["kind"][0].as_str()?,
                target["name"].as_str()?,
            ))
        };
        match Self::member(stage, message)? {
            Some(member) => (id(member).map(Some))
                .ok_or_else(|| format!("{stage}: cargo names no target in {message}")),
            None => Ok(None),
        }
    }

    /// Returns the member whose build `message` tells of, `None` for a package of no member.
    fn member<'a>(stage: &str, message: &'a Value) -> Result<Option<&'a str>, String> {
        let unread = || format!("{stage}: cargo names no build in {message}");
        let package = message["package_id"].as_str().ok_or_else(unread)?;
        let Some(path) = package.strip_prefix("path+file://") else {
            return Ok(None);
        };
        let member = path
            .split('#')
            .next()
            .and_then(|dir| dir.rsplit('/').next());
        member.map(Some).ok_or_else(unread)
    }

    /// Note the output of a build script, which names what it read.
    fn script(&mut self, stage: &str, message: &Value) -> Result<(), String> {
        if let Some(member) = Self::member(stage, message)? {
            let out = message["out_dir"].as_str().map(Path::new);
            let output = (out.and_then(Path::parent))
                .ok_or_else(|| format!("{stage}: cargo names no directory in {message}"))?
                .join("output");
            self.read.push((output, member.to_owned(), None));
        }
        Ok(())
    }

    fn artifact(&mut self, stage: &str, message: &Value) -> Result<(), String> {
        let unread = || format!("{stage}: cargo names no build in {message}");
        let Some(member) = Self::member(stage, message)? else {
            return Ok(());
        };
        let [target, features, files] = ["target", "features", "filenames"].map(|k| &message[k]);
        let test = &message["profile"]["test"];
        if !target.is_object() || !test.is_boolean() || !features.is_array() || !files.is_array() {
            return Err(unread());
        }
        let file = files[0].as_str().map(Path::new).ok_or_else(unread)?;
        let kind = target["kind"][0].as_str().ok_or_else(unread)?;
        let id = Self::test_id(stage, message)?;
        // cargo writes no list of what a program was built from: its test binary has the same source.
        if kind != "custom-build" && (kind != "bin" || test == true) {
            let name = file.file_stem().and_then(|name| name.to_str());
            let name = name.ok_or_else(unread)?;
            let name = match file.extension() {
                Some(_) => name.strip_prefix("lib").unwrap_or(name),
                None => name,
            };
            let written = file.with_file_name(format!("{name}.d"));
            let tested = id.filter(|_| test == true);
            self.read.push((written, member.to_owned(), tested));
        }
        let target = format!("{} {} test={test}", target["kind"], target["name"]);
        let builds = self.made.entry((member.to_owned(), target)).or_default();
        builds.insert(format!("{features} {files}"));
        Ok(())
    }

    /// Returns the files the builds read, as rustc and the build scripts named them.
    pub(crate) fn sources(&self, stage: &str) -> Result<Vec<Source>, String> {
        let mut sources = Vec::new();
        for (written, member, test) in &self.read {
            let failed = |why: &str| format!("{stage}: {} {why}", written.display());
            let text = std::fs::read_to_string(written)
                .map_err(|e| failed(&format!("does not read: {e}")))?;
            let files: Vec<PathBuf> = if written.ends_with("output") {
                (text.lines())
                    .filter_map(|line| line.split_once("rerun-if-changed="))
                    .map(|(_, file)| Path::new("crates").join(member).join(file))
                    .collect()
            } else {
                let files = (text.lines().next())
                    .and_then(|line| line.split_once(": "))
                    .ok_or_else(|| failed("names no source"))?;
                let files = files.1.replace("\\ ", "\0");
                (files.split(' ').map(|file| file.replace('\0', " ").into())).collect()
            };
            sources.extend(files.into_iter().map(|file| Source {
                member: member.clone(),
                test: test.clone(),
                file,
            }));
        }
        Ok(sources)
    }

    /// Returns the builds of both.
    pub(crate) fn and(mut self, other: Self) -> Self {
        for (target, builds) in other.made {
            self.made.entry(target).or_default().extend(builds);
        }
        self.read.extend(other.read);
        self
    }

    /// Fail when a build has a feature of a member on.
    pub(crate) fn featureless(&self, stage: &str) -> Result<(), String> {
        for ((member, _), builds) in &self.made {
            if let Some(build) = builds.iter().find(|b| !b.starts_with("[] ")) {
                return Err(format!(
                    "{stage}: {member} is linted as it ships with features on: {build}"
                ));
            }
        }
        Ok(())
    }

    /// Fail when `stage` made more builds of a member than it may, or counted none.
    pub(crate) fn judge(&self, stage: &str) -> Result<(), String> {
        if self.made.is_empty() {
            return Err(format!("{stage}: cargo named no build of a member"));
        }
        let (_, most) = (MOST.iter().find(|(of, _)| *of == stage))
            .ok_or_else(|| format!("{stage}: no number of builds is stated for it"))?;
        let mut over = String::new();
        for ((member, target), builds) in &self.made {
            let most = most + usize::from(IN_A_BUILD_SCRIPT.contains(&member.as_str()));
            if builds.len() > most {
                over += &format!("\n{member}: {target}, at most {most}: {builds:#?}");
            }
        }
        if over.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{stage}: a member is built for too many sets of features; build it in one graph, or \
             name what needs another in xtask/src/sets.rs:{over}"
        ))
    }
}

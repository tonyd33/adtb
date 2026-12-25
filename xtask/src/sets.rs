//! How many builds of one member a stage makes, counted from cargo's own messages.

use std::collections::{BTreeMap, BTreeSet};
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

/// The cargo argument that writes a message of each build to standard output and leaves the
/// diagnostics on standard error.
pub(crate) const MESSAGES: &str = "json-render-diagnostics";

/// The builds one stage made of each target of each member.
#[derive(Debug, Default)]
pub(crate) struct Builds {
    made: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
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
                Some(_) => {}
                None => others.push(line.to_owned()),
            }
        }
        Ok(others)
    }

    fn artifact(&mut self, stage: &str, message: &Value) -> Result<(), String> {
        let unread = || format!("{stage}: cargo names no build in {message}");
        let package = message["package_id"].as_str().ok_or_else(unread)?;
        let Some(path) = package.strip_prefix("path+file://") else {
            return Ok(());
        };
        let member = (path.split('#').next())
            .and_then(|dir| dir.rsplit('/').next())
            .ok_or_else(unread)?;
        let (target, test) = (&message["target"], &message["profile"]["test"]);
        let (features, files) = (&message["features"], &message["filenames"]);
        if !target.is_object() || !test.is_boolean() || !features.is_array() || !files.is_array() {
            return Err(unread());
        }
        let targets = self.made.entry(member.to_owned()).or_default();
        let target = format!("{} {} test={test}", target["kind"], target["name"]);
        (targets.entry(target).or_default()).insert(format!("{features} {files}"));
        Ok(())
    }

    /// Returns the builds of both.
    pub(crate) fn and(mut self, other: Self) -> Self {
        for (member, targets) in other.made {
            let into = self.made.entry(member).or_default();
            for (target, builds) in targets {
                into.entry(target).or_default().extend(builds);
            }
        }
        self
    }

    /// Fail when a build has a feature of a member on.
    pub(crate) fn featureless(&self, stage: &str) -> Result<(), String> {
        for (member, targets) in &self.made {
            if let Some(build) = (targets.values().flatten()).find(|b| !b.starts_with("[] ")) {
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
        for (member, targets) in &self.made {
            let most = most + usize::from(IN_A_BUILD_SCRIPT.contains(&member.as_str()));
            for (target, builds) in targets.iter().filter(|(_, builds)| builds.len() > most) {
                over.push_str(&format!(
                    "\n{member}: {} builds of {target}, at most {most}:",
                    builds.len()
                ));
                builds
                    .iter()
                    .for_each(|build| over.push_str(&format!("\n  {build}")));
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

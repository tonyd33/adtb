use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{listing, step};

/// The cargo workspace `cargo xtask` runs in, as `cargo metadata` reports it.
#[derive(Debug)]
pub(crate) struct Workspace {
    pub root: PathBuf,
    pub target: PathBuf,
}

impl Workspace {
    /// Returns the workspace `cargo metadata` reports. Fails when the environment sets a variable
    /// that changes how cargo or rustc compiles: one whose name ends in `RUSTFLAGS` or
    /// `INCREMENTAL`, among them `CARGO_ENCODED_RUSTFLAGS` and `CARGO_TARGET_*_RUSTFLAGS`, or
    /// starts with `CARGO_PROFILE_`, `CARGO_BUILD_` or `RUSTC`, among them `RUSTC_WRAPPER` and
    /// `RUSTC_WORKSPACE_WRAPPER`.
    pub(crate) fn find() -> Result<Self, String> {
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.ends_with("RUSTFLAGS")
                || name.ends_with("INCREMENTAL")
                || name.starts_with("CARGO_PROFILE_")
                || name.starts_with("CARGO_BUILD_")
                || name.starts_with("RUSTC")
            {
                return Err(format!(
                    "{name} is set; unset it to build as the dev shell does"
                ));
            }
        }
        let mut metadata = Command::new("cargo");
        metadata.args(["metadata", "--locked", "--format-version", "1", "--no-deps"]);
        let output = step::output("cargo metadata", &mut metadata)?;
        let value: serde_json::Value = serde_json::from_slice(&output)
            .map_err(|e| format!("cargo metadata: its output is no JSON: {e}"))?;
        let path = |field: &str| {
            value[field]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| format!("cargo metadata: no string `{field}` in its output"))
        };
        Ok(Self {
            root: path("workspace_root")?,
            target: path("target_directory")?,
        })
    }

    pub(crate) fn manifest(&self) -> PathBuf {
        self.root.join("Cargo.toml")
    }

    /// Returns `cargo SUBCOMMAND --locked --manifest-path` of this workspace, building into its
    /// target directory. A stale `Cargo.lock` fails the command instead of being rewritten.
    pub(crate) fn cargo(&self, subcommand: &[&str]) -> Command {
        self.cargo_of("cargo", subcommand)
    }

    /// Returns `PROGRAM SUBCOMMAND --locked --manifest-path` of this workspace for the cargo at
    /// `program`, building into its target directory.
    pub(crate) fn cargo_of(&self, program: impl AsRef<Path>, subcommand: &[&str]) -> Command {
        let mut cargo = self.command(program);
        cargo
            .args(subcommand)
            .arg("--locked")
            .arg("--manifest-path")
            .arg(self.manifest());
        cargo
    }

    /// Returns `cargo fmt --manifest-path` of this workspace. It resolves no dependencies, so it
    /// cannot write `Cargo.lock`, and it takes no `--locked`.
    pub(crate) fn fmt(&self) -> Command {
        let mut fmt = self.command("cargo");
        fmt.arg("fmt").arg("--manifest-path").arg(self.manifest());
        fmt
    }

    /// Returns `cargo shear --frozen --deny-warnings --color never` over this workspace. It takes
    /// the workspace's directory in place of `--manifest-path`, which it refuses.
    pub(crate) fn shear(&self) -> Command {
        let mut shear = self.command("cargo");
        shear
            .args(["shear", "--frozen", "--deny-warnings", "--color", "never"])
            .arg(&self.root);
        shear
    }

    /// Returns the directory `cargo deny` keeps its crates, crate index and advisories in. cargo
    /// revalidates an index entry it holds only when it resolves, so the user's own can be months old.
    pub(crate) fn deny_home(&self) -> PathBuf {
        self.target.join("deny")
    }

    /// Returns `cargo deny ARGS` over this workspace and its own index and advisories.
    pub(crate) fn deny(&self, args: &[&str]) -> Command {
        let mut deny = self.cargo(&["deny"]);
        deny.args(args).env("CARGO_HOME", self.deny_home());
        deny
    }

    /// Returns a command of `program` that builds into this workspace's target directory, writes no
    /// traces and inherits no variable `cargo run` set for this program: ring's build script asks
    /// cargo to run it again when one of them changes, and every crate on it is then built again.
    pub(crate) fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .env("CARGO_TARGET_DIR", &self.target)
            .env(listing::UNDER_XTASK, "1")
            .env_remove(listing::PARITY_TRACES)
            .env_remove(listing::PARITY_EVERY);
        for (name, _) in std::env::vars_os() {
            if (name.to_str())
                .is_some_and(|n| n.starts_with("CARGO_PKG_") || n.starts_with("CARGO_MANIFEST_"))
            {
                command.env_remove(name);
            }
        }
        command
    }
}

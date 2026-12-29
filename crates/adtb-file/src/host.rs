//! The reads and writes of the in-process API, of any path the process can reach.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::kernel::is_pattern;

use crate::{Disk, Files, candidates};

impl Files for Disk {
    fn read(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        expand(&self.root, path)?
            .into_iter()
            .map(|(name, at)| {
                fs::read(&at)
                    .map(|bytes| (name.clone(), bytes))
                    .map_err(|e| format!("{name}: {e}"))
            })
            .collect()
    }
}

/// Returns each file `path` names under `root`, by the name `path` gives it, in name order.
fn expand(root: &Path, path: &str) -> Result<Vec<(String, PathBuf)>, String> {
    if !is_pattern(path) {
        return Ok(vec![(path.to_string(), root.join(path))]);
    }
    let names = candidates::<String>(path, &mut |dir| {
        let Ok(entries) = fs::read_dir(root.join(dir)) else {
            return Ok(None);
        };
        let names = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned());
        Ok(Some(names.collect()))
    })?;
    let mut found: Vec<(String, PathBuf)> = names
        .into_iter()
        .map(|name| {
            let at = root.join(&name);
            (name, at)
        })
        .filter(|(_, at)| at.is_file())
        .collect();
    found.sort();
    Ok(found)
}

/// Write `bytes` to a new file at `at`, which appears whole or not at all, leaving nothing else
/// behind.
pub(crate) fn write(at: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (partial, mut file) = unique_beside(at)?;
    let placed = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::hard_link(&partial, at));
    fs::remove_file(&partial)?;
    placed
}

/// Returns a file new to the directory of `at`, under a name no other caller holds, and its path.
fn unique_beside(at: &Path) -> std::io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(stem) = at.file_name().map(|n| n.to_string_lossy()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} names no file", at.display()),
        ));
    };
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = at.with_file_name(format!(".{stem}.{}.{n}.partial", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Returns `path` with `.`, `..` and every symlink of its existing prefix resolved, and whatever
/// does not exist kept as written. Fail when `path` is relative and the working directory cannot
/// be read.
pub(crate) fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(canonical(path));
    }
    let dir = std::env::current_dir().map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("the working directory cannot be read: {e}"),
        )
    })?;
    Ok(canonical(&dir.join(path)))
}

/// Returns the absolute `path` with `.`, `..` and every symlink of its existing prefix resolved,
/// and whatever does not exist kept as written.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir => out.push(part),
            Component::Normal(name) => {
                out.push(name);
                if let Ok(real) = fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    out
}

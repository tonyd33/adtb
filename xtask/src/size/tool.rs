//! The tokens of each source as rust-code-analysis counts its Halstead length, and its bytes under
//! nodes the tool cannot parse.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use serde::Deserialize;
use serde_json::Number;

use super::{STEP, TOOL};
use crate::step;

const TOOL_VERSION: &str = "0.0.25";

/// The metrics the tool prints for a source, the fields the stage reads.
#[derive(Deserialize)]
struct Unit {
    name: String,
    metrics: UnitMetrics,
}

#[derive(Deserialize)]
struct UnitMetrics {
    halstead: Halstead,
}

#[derive(Deserialize)]
struct Halstead {
    length: Number,
}

/// A source as the tool measured it.
pub(super) struct Measured {
    pub(super) tokens: u64,
    pub(super) unparsed: u64,
}

/// A position in a source, a line and a byte column from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place {
    line: usize,
    column: usize,
}

/// A node's first position and the one past its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Span {
    start: Place,
    end: Place,
}

/// Returns each of `sources`, by its path from `root`, as the tool measured
/// it.
///
/// Postconditions: every source has an entry, and the tool reported no other path.
pub(super) fn measure(
    root: &Path,
    sources: &BTreeSet<String>,
) -> Result<BTreeMap<String, Measured>, String> {
    check_version(root)?;
    let listed: Vec<&String> = sources.iter().collect();
    let jobs = std::thread::available_parallelism().map_or(1, usize::from);
    let chunk = listed.len().div_ceil(jobs).max(1);
    // The listing of nodes interleaves the files of parallel jobs, so each process lists on one.
    let (metrics, listings) = std::thread::scope(|scope| {
        let listings: Vec<_> = listed
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    step::output(
                        STEP,
                        &mut tool(root, part.iter().copied(), &["-j", "1", "-f", "ERROR"]),
                    )
                })
            })
            .collect();
        let metrics = step::output(STEP, &mut tool(root, sources, &["-m", "-O", "json"]));
        let listings: Vec<_> = listings
            .into_iter()
            .map(std::thread::ScopedJoinHandle::join)
            .collect();
        (metrics, listings)
    });
    let tokens = tokens(&metrics?)?;
    let mut unparsed = BTreeMap::new();
    for listing in listings {
        let listing = listing.map_err(|_| {
            format!("{STEP}: a thread listing the nodes {TOOL} cannot parse panicked")
        })??;
        for (file, spans) in self::unparsed(&listing)? {
            if unparsed.insert(file.clone(), spans).is_some() {
                return Err(format!("{STEP}: {TOOL} listed {file} twice"));
            }
        }
    }
    if let Some(stray) = tokens
        .keys()
        .chain(unparsed.keys())
        .find(|name| !sources.contains(*name))
    {
        return Err(format!(
            "{STEP}: {TOOL} reported {stray}, which is no source it was given"
        ));
    }
    let mut measured = BTreeMap::new();
    for source in sources {
        let tokens = match tokens.get(source) {
            Some(&tokens) => tokens,
            None if is_empty(root, source)? => 0,
            None => return Err(format!("{STEP}: {TOOL} measured no {source}")),
        };
        let unparsed = match unparsed.get(source) {
            Some(spans) => covered(root, source, spans)?,
            None => 0,
        };
        measured.insert(source.clone(), Measured { tokens, unparsed });
    }
    Ok(measured)
}

/// Returns the tokens of each text of `texts`, keyed by the source it stands for, as the tool
/// measures it written under `scratch`, which is removed after.
///
/// Postconditions: every source of `texts` has an entry, and no other.
pub(super) fn measure_texts<'a>(
    root: &Path,
    scratch: &Path,
    texts: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<BTreeMap<String, u64>, String> {
    let shown = scratch.display();
    if scratch.exists() {
        std::fs::remove_dir_all(scratch)
            .map_err(|e| format!("{STEP}: removing the stale {shown}: {e}"))?;
    }
    let mut written = BTreeMap::new();
    for (source, text) in texts {
        let path = scratch.join(source);
        let name = path
            .to_str()
            .ok_or_else(|| format!("{STEP}: {} is no UTF-8 path", path.display()))?
            .to_owned();
        std::fs::create_dir_all(path.parent().unwrap_or(scratch))
            .and_then(|()| std::fs::write(&path, text))
            .map_err(|e| format!("{STEP}: writing {name}: {e}"))?;
        written.insert(name, (source, text));
    }
    if written.is_empty() {
        return Ok(BTreeMap::new());
    }
    let output = step::output(STEP, &mut tool(root, written.keys(), &["-m", "-O", "json"]));
    let removed = std::fs::remove_dir_all(scratch);
    let mut tokens = tokens(&output?)?;
    removed.map_err(|e| format!("{STEP}: removing {shown}: {e}"))?;
    let mut measured = BTreeMap::new();
    for (name, (source, text)) in written {
        let count = match tokens.remove(&name) {
            Some(count) => count,
            None if text.trim().is_empty() => 0,
            None => return Err(format!("{STEP}: {TOOL} measured no {name}")),
        };
        measured.insert(source.to_owned(), count);
    }
    if let Some(stray) = tokens.keys().next() {
        return Err(format!(
            "{STEP}: {TOOL} reported {stray}, which is no source it was given"
        ));
    }
    Ok(measured)
}

/// Returns the bytes of `source` that at least one of `spans` covers.
fn covered(root: &Path, source: &str, spans: &[Span]) -> Result<u64, String> {
    let text =
        std::fs::read(root.join(source)).map_err(|e| format!("{STEP}: reading {source}: {e}"))?;
    let starts: Vec<usize> = std::iter::once(0)
        .chain(
            text.iter()
                .enumerate()
                .filter(|&(_, &b)| b == b'\n')
                .map(|(at, _)| at + 1),
        )
        .collect();
    let offset = |Place { line, column }: Place| {
        let at = starts.get(line.checked_sub(1)?)? + column.checked_sub(1)?;
        (at <= text.len()).then_some(at)
    };
    let mut ranges = spans
        .iter()
        .map(|&Span { start, end }| match (offset(start), offset(end)) {
            (Some(start), Some(end)) if start <= end => Ok((start, end)),
            _ => Err(format!(
                "{STEP}: {TOOL} placed a node it cannot parse at ({}, {}) to ({}, {}), outside {source}",
                start.line, start.column, end.line, end.column
            )),
        })
        .collect::<Result<Vec<_>, String>>()?;
    ranges.sort_unstable();
    let mut bytes = 0;
    let mut reached = 0;
    for (start, end) in ranges {
        let start = start.max(reached);
        if end > start {
            bytes += end - start;
            reached = end;
        }
    }
    u64::try_from(bytes).map_err(|_| format!("{STEP}: {source} is past 2^64 bytes"))
}

fn tool<'a>(root: &Path, sources: impl IntoIterator<Item = &'a String>, args: &[&str]) -> Command {
    let mut tool = Command::new(TOOL);
    tool.current_dir(root).args(args);
    for source in sources {
        tool.arg("-p").arg(source);
    }
    tool
}

fn check_version(root: &Path) -> Result<(), String> {
    let output = Command::new(TOOL)
        .current_dir(root)
        .arg("--version")
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "{STEP}: {TOOL} is not on PATH: the dev shell puts version {TOOL_VERSION} there"
                )
            } else {
                format!("{STEP}: {TOOL} did not start: {e}")
            }
        })?;
    let printed = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && printed.trim() == format!("{TOOL} {TOOL_VERSION}") {
        Ok(())
    } else {
        Err(format!(
            "{STEP}: `{TOOL} --version` printed {:?} and {}; the size stage needs {TOOL_VERSION}",
            printed.trim(),
            output.status
        ))
    }
}

/// Returns each source's Halstead length from the tool's metrics, a JSON object a line.
fn tokens(output: &[u8]) -> Result<BTreeMap<String, u64>, String> {
    let text =
        std::str::from_utf8(output).map_err(|e| format!("{STEP}: {TOOL} printed no UTF-8: {e}"))?;
    let mut tokens = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let unit: Unit = serde_json::from_str(line)
            .map_err(|e| format!("{STEP}: {TOOL} printed a line that is no unit's metrics: {e}"))?;
        let length = unit.metrics.halstead.length.to_string();
        let count = length
            .strip_suffix(".0")
            .unwrap_or(&length)
            .parse::<u64>()
            .map_err(|_| {
                format!(
                    "{STEP}: {TOOL} printed a Halstead length of {length} for {}",
                    unit.name
                )
            })?;
        if tokens.insert(unit.name.clone(), count).is_some() {
            return Err(format!("{STEP}: {TOOL} measured {} twice", unit.name));
        }
    }
    Ok(tokens)
}

/// Returns the span of each node each source holds that the tool cannot parse, from its listing
/// of `ERROR` nodes: a line `In file PATH` before a line for each node of that file, drawn as a
/// tree.
pub(super) fn unparsed(output: &[u8]) -> Result<BTreeMap<String, Vec<Span>>, String> {
    let text =
        std::str::from_utf8(output).map_err(|e| format!("{STEP}: {TOOL} printed no UTF-8: {e}"))?;
    let mut unparsed = BTreeMap::new();
    let mut file: Option<String> = None;
    for line in text.lines().map(plain) {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(path) = line.strip_prefix("In file ") {
            let path = path.trim_end().to_owned();
            if unparsed.insert(path.clone(), Vec::new()).is_some() {
                return Err(format!("{STEP}: {TOOL} listed {path} twice"));
            }
            file = Some(path);
        } else if let Some(file) = &file
            && let Some(span) = span(line.trim_start_matches(['│', '├', '╰', '─', ' ']))
        {
            unparsed.entry(file.clone()).or_default().push(span);
        } else {
            return Err(format!(
                "{STEP}: {TOOL} printed {line:?} where it lists ERROR nodes"
            ));
        }
    }
    Ok(unparsed)
}

/// Returns the span of a node `{ERROR:KIND} from (LINE, COLUMN) to (LINE, COLUMN) ...`.
fn span(node: &str) -> Option<Span> {
    let point = |text: &str| -> Option<Place> {
        let (line, column) = text.split_once(", ")?;
        Some(Place {
            line: line.parse().ok()?,
            column: column.parse().ok()?,
        })
    };
    let (_, at) = node.strip_prefix("{ERROR:")?.split_once("} from (")?;
    let (start, at) = at.split_once(") to (")?;
    let (end, _) = at.split_once(')')?;
    Some(Span {
        start: point(start)?,
        end: point(end)?,
    })
}

/// Returns `line` without its terminal colour sequences.
fn plain(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

/// Returns whether `source` holds no bytes, which the tool measures by printing nothing.
fn is_empty(root: &Path, source: &str) -> Result<bool, String> {
    std::fs::metadata(root.join(source))
        .map(|m| m.len() == 0)
        .map_err(|e| format!("{STEP}: reading {source}: {e}"))
}

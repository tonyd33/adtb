//! The counts of a checked-in TOML file, a table per row of `"KEY" = COUNT` entries, which may
//! rise only on main.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::step;

/// Per row, per key, a count.
pub(crate) type Counts = BTreeMap<String, BTreeMap<String, u64>>;

/// Returns `counts` as a file of `header` and a table per row, entries of 0 left out.
pub(crate) fn render(header: &str, counts: &Counts) -> String {
    let mut text = header.to_owned();
    for (row, keys) in counts {
        if keys.values().all(|&count| count == 0) {
            continue;
        }
        text.push_str(&format!("\n[{row}]\n"));
        for (key, count) in keys.iter().filter(|&(_, &count)| count > 0) {
            text.push_str(&format!("{key:?} = {count}\n"));
        }
    }
    text
}

/// Read a table per row of `"KEY" = COUNT` entries, each count above 0.
pub(crate) fn parse(text: &str) -> Result<Counts, String> {
    let counts: Counts = toml::from_str(text).map_err(|e| e.to_string())?;
    check(&counts)?;
    Ok(counts)
}

/// Fail on an entry of `counts` at 0.
pub(crate) fn check(counts: &Counts) -> Result<(), String> {
    for (row, keys) in counts {
        if let Some((key, _)) = keys.iter().find(|&(_, &count)| count == 0) {
            return Err(format!("[{row}] lists {key} at 0: delete the entry"));
        }
    }
    Ok(())
}

/// Returns, for each entry of `listed` above the one of `base`, its row and a line naming `what`,
/// the file both were read from; an absent entry counts as 0.
pub(crate) fn rises<'a>(
    listed: &'a Counts,
    base: &Counts,
    what: &str,
    revision: &str,
) -> Vec<(&'a str, String)> {
    let mut rises = Vec::new();
    for (row, keys) in listed {
        for (key, &count) in keys {
            let before = base.get(row).and_then(|b| b.get(key)).copied().unwrap_or(0);
            if count > before {
                rises.push((
                    row.as_str(),
                    format!(
                        "{key}: {row} allows {count}, {what} at {revision} allows {before}: a rise is a maintainer's act on main"
                    ),
                ));
            }
        }
    }
    rises
}

/// Returns the counts `path` holds at `revision`, `None` when `revision` has no such file.
pub(crate) fn at(
    step: &str,
    root: &Path,
    revision: &str,
    path: &str,
) -> Result<Option<Counts>, String> {
    let Some(text) = text_at(step, root, revision, path)? else {
        return Ok(None);
    };
    parse(&text)
        .map(Some)
        .map_err(|e| format!("{path} at {revision}: {e}"))
}

/// Returns the text of `path` at `revision`, `None` when `revision` has no such file.
pub(crate) fn text_at(
    step: &str,
    root: &Path,
    revision: &str,
    path: &str,
) -> Result<Option<String>, String> {
    let jj = |subcommand: &str| {
        let mut jj = Command::new("jj");
        jj.arg("-R")
            .arg(root)
            .args([
                "--ignore-working-copy",
                "--color=never",
                "file",
                subcommand,
                "-r",
                revision,
            ])
            .arg(format!("root:{path:?}"));
        jj
    };
    if step::output(step, &mut jj("list"))?.is_empty() {
        return Ok(None);
    }
    String::from_utf8(step::output(step, &mut jj("show"))?)
        .map(Some)
        .map_err(|e| format!("{step}: {path} at {revision} is no UTF-8: {e}"))
}

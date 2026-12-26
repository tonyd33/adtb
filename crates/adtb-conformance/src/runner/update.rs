//! Write what a case's directives got in place of what they expect.

use std::fs;

use adtb_testkit::script::{Block, Unread};

use super::{Case, Edit, Format, shown};

fn blocks(format: Format, text: &str) -> Result<Vec<Block>, String> {
    let unread = |u: Unread| format!("{}: {}", u.line(), u.message());
    match format {
        Format::Conformance => adtb_testkit::script::conformance_blocks(text).map_err(unread),
        #[cfg(feature = "scripts")]
        Format::Scripts => crate::scripted::blocks(text).map_err(unread),
        #[cfg(not(feature = "scripts"))]
        Format::Scripts => Err("0: the runner is built without the `scripts` feature".into()),
    }
}

/// Write each of `edits` in a directive of `case`: rows in place of the rows after its `----`,
/// and a refusal in place of the words of its line that state the refusal it expects.
///
/// Returns why nothing is written: a line holds no directive with rows, two edits of one line
/// differ, a line does not state the refusal an edit replaces, or the file does not read back
/// with the edits written.
pub(super) fn write(case: &Case, edits: &[Edit]) -> Result<(), String> {
    let at = shown(&case.root, &case.path);
    let text = fs::read_to_string(&case.path).map_err(|e| format!("{at}: {e}"))?;
    let unread = |e: String| format!("{at}:{e}");
    let found = blocks(case.format, &text).map_err(unread)?;
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut edits = edits.to_vec();
    edits.sort_by_key(line);
    edits.dedup();
    if let Some(w) = edits.windows(2).find(|w| line(&w[0]) == line(&w[1])) {
        return Err(format!(
            "{at}:{}: two updates of one directive differ",
            line(&w[0])
        ));
    }
    let mut spans = Vec::new();
    let mut heads = Vec::new();
    for edit in &edits {
        let n = line(edit);
        let k = found
            .iter()
            .position(|b| b.line() == n)
            .ok_or_else(|| format!("{at}:{n}: no directive starts here"))?;
        match edit {
            Edit::Rows(_, got) => {
                let dashes = found[k]
                    .dashes()
                    .ok_or_else(|| format!("{at}:{n}: the directive takes no rows"))?;
                spans.push((k, dashes, found[k].rows().len(), got));
            }
            Edit::Refusal { want, got, .. } => {
                let head = restated(found[k].head(), want, got).ok_or_else(|| {
                    format!("{at}:{n}: the line does not state the refusal `{want}`")
                })?;
                lines[n - 1].clone_from(&head);
                heads.push((k, head));
            }
        }
    }
    spans.sort_by_key(|(_, dashes, _, _)| std::cmp::Reverse(*dashes));
    for (_, dashes, before, got) in &spans {
        lines.splice(*dashes..dashes + before, got.iter().cloned());
    }
    let mut written = lines.join("\n");
    if text.ends_with('\n') {
        written.push('\n');
    }
    let reread = blocks(case.format, &written).map_err(unread)?;
    let same = |k: usize, f: &dyn Fn(&Block) -> bool| reread.len() == found.len() && f(&reread[k]);
    for (k, _, _, got) in &spans {
        if !same(*k, &|b| b.rows() == got.as_slice()) {
            let line = found[*k].line();
            return Err(format!(
                "{at}:{line}: the rows it got do not read back as its rows"
            ));
        }
    }
    for (k, head) in &heads {
        if !same(*k, &|b| b.head() == head) {
            let line = found[*k].line();
            return Err(format!(
                "{at}:{line}: the refusal it got does not read back as its line"
            ));
        }
    }
    fs::write(&case.path, written).map_err(|e| format!("{at}: {e}"))
}

fn line(edit: &Edit) -> usize {
    match edit {
        Edit::Rows(line, _) | Edit::Refusal { line, .. } => *line,
    }
}

/// Returns `head` with refusal `got` in place of `want`: the longest of its last words that start
/// with a constructor's capital and that `want` holds is replaced by what `got` holds between the
/// same text around it in `want`. Returns `None` when no such last words have a replacement in
/// `got`.
fn restated(head: &str, want: &str, got: &str) -> Option<String> {
    head.match_indices(' ').find_map(|(space, _)| {
        let stated = &head[space + 1..];
        if !stated.starts_with(|c: char| c.is_ascii_uppercase()) {
            return None;
        }
        want.match_indices(stated).find_map(|(i, _)| {
            let (before, after) = (&want[..i], &want[i + stated.len()..]);
            let middle = got.strip_prefix(before)?.strip_suffix(after)?;
            (!middle.is_empty()).then(|| format!("{}{middle}", &head[..=space]))
        })
    })
}

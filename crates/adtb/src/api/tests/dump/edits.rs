//! Edits of a dump's text parts and of an encrypted dump: damage is refused naming the part, a
//! consistent edit of a plain dump restores as written, and any edit of an encrypted one is refused.

use super::*;

/// An edit of one line of a text part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LineEdit {
    Drop,
    Duplicate,
    SwapNext,
    Garble,
    Rekey,
    Revalue,
    Copy,
}

const LINE_EDITS: [LineEdit; 7] = [
    LineEdit::Drop,
    LineEdit::Duplicate,
    LineEdit::SwapNext,
    LineEdit::Garble,
    LineEdit::Rekey,
    LineEdit::Revalue,
    LineEdit::Copy,
];

/// How far a rekeyed row's key moves: past every key a dump of these tests holds.
const REKEY: u64 = 1 << 20;

/// Returns `line` with the number of its first key raised by [`REKEY`].
fn rekeyed(line: &str) -> Option<String> {
    let at = line.find(".key(")? + ".key(".len();
    let end = at + line[at..].find(')')?;
    let key: u64 = line[at..end].parse().ok()?;
    Some(format!("{}{}{}", &line[..at], key + REKEY, &line[end..]))
}

/// Returns `line` with its first text value lengthened by one character.
fn revalued(line: &str) -> Option<String> {
    let open = line.find('"')? + 1;
    let close = open + line[open..].find('"')?;
    Some(format!("{}x{}", &line[..close], &line[close..]))
}

/// Returns `text` with `edit` made at its line `i`, or `None` when the edit has nothing to act on.
fn edited_line(text: &str, i: usize, edit: LineEdit) -> Option<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    match edit {
        LineEdit::Drop => drop(lines.remove(i)),
        LineEdit::Duplicate => lines.insert(i, lines[i].clone()),
        LineEdit::SwapNext if i + 1 < lines.len() => lines.swap(i, i + 1),
        LineEdit::SwapNext => return None,
        LineEdit::Garble => lines[i].insert(0, 'x'),
        LineEdit::Rekey => lines[i] = rekeyed(&lines[i])?,
        LineEdit::Revalue => lines[i] = revalued(&lines[i])?,
        LineEdit::Copy => {
            let copy = rekeyed(&lines[i])?;
            lines.insert(i + 1, copy);
        }
    }
    Some(lines.concat())
}

/// What a restore of a dump gave: its refusal and how many ops it issued that change a path at
/// the target before it removed what they made, or each text part of a dump of the restored file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Restore {
    Refused(Answer, u64),
    Violated(String),
    Restored(Vec<(String, String)>),
    Unopenable(String),
    Failed(String),
}

/// The directory a restored file is dumped to.
const REDUMP: &str = "r";

/// Returns what a restore of the dump in `files` gives, the restored file opened with `log` and
/// dumped, asserting a refused one changed no file.
pub(super) fn restored_as(files: &Files, log: &[String]) -> Restore {
    let mut sim = Sim::with_files(18, Config::default(), files.clone());
    let got = process::run(&mut sim, |rt| {
        rt.arm(changes().prefixed(COPY));
        let got = restore_dump(&rt);
        let changed = rt.disarm();
        if got.is_err() {
            return (got, changed, Ok(()));
        }
        let copy = match open::open(&rt, COPY, &Log::new(log), &no_create()) {
            Ok(copy) => copy,
            Err(e) => return (got, changed, Err(format!("{e:?}"))),
        };
        run(&copy, &format!("dump to \"{REDUMP}\"")).unwrap();
        copy.close().unwrap();
        (got, changed, Ok(()))
    });
    match got {
        (Ok(()), _, Ok(())) => Restore::Restored(text_parts_in(&sim.files(), REDUMP)),
        (Ok(()), _, Err(e)) => Restore::Unopenable(e),
        (Err(e), changed, _) => {
            assert_eq!(*files, sim.files(), "the refused restore wrote: {e:?}");
            match e {
                Error::Rejected {
                    reason: RejectReason::DumpDamaged { part },
                } => Restore::Refused(Answer::Damaged(part), changed),
                Error::Rejected {
                    reason: RejectReason::Violated { constraint, .. },
                } => Restore::Violated(constraint),
                e => Restore::Failed(format!("{e:?}")),
            }
        }
    }
}

/// Returns `parts` with each set they hold as its sorted elements: the rows of each relation of a
/// part, and the lines past the first of a part holding no relation, but those of `log`, a list
/// of migrations. A part's lines before its first relation keep their order.
/// Returns `got`, the text parts of a restore of `parts` dumped again, without the lines of its
/// `audit` part sealing a block past the last one `parts` seals: the restored file seals the
/// descriptors its dump left open.
fn unsealed(got: &[(String, String)], parts: &[(String, String)]) -> Vec<(String, String)> {
    let number = |l: &str| {
        (l.strip_prefix("seal "))?
            .split(' ')
            .next()?
            .parse::<u64>()
            .ok()
    };
    let audit = |ps: &[(String, String)]| {
        let found = ps.iter().find(|(n, _)| n == "audit");
        found.map(|(_, t)| t.clone()).unwrap_or_default()
    };
    let last = audit(parts).lines().filter_map(number).max();
    let kept = |l: &&str| number(l).is_none_or(|n| last.is_some_and(|k| n <= k));
    (got.iter())
        .map(|(name, text)| match name.as_str() {
            "audit" => {
                let lines = text.lines().filter(kept);
                (name.clone(), lines.map(|l| format!("{l}\n")).collect())
            }
            _ => (name.clone(), text.clone()),
        })
        .collect()
}

fn normalized(parts: &[(String, String)]) -> Vec<(String, Vec<String>)> {
    let set = |lines: &[&str]| -> Vec<String> {
        let rows: BTreeSet<&str> = lines.iter().copied().collect();
        rows.into_iter().map(str::to_owned).collect()
    };
    parts
        .iter()
        .map(|(name, text)| {
            let lines: Vec<&str> = text.lines().collect();
            let heads: Vec<usize> = (0..lines.len())
                .filter(|&i| lines[i].starts_with("data "))
                .collect();
            let out = match (heads.first(), name.as_str()) {
                (_, "log") => lines.iter().map(|l| (*l).to_owned()).collect(),
                (None, _) => {
                    let first = lines.first().map(|l| (*l).to_owned());
                    first
                        .into_iter()
                        .chain(set(lines.get(1..).unwrap_or_default()))
                        .collect()
                }
                (Some(&at), _) => {
                    let mut out: Vec<String> =
                        lines[..at].iter().map(|l| (*l).to_owned()).collect();
                    let ends = heads.iter().skip(1).copied().chain([lines.len()]);
                    for (&head, end) in heads.iter().zip(ends) {
                        out.push(lines[head].to_owned());
                        out.extend(set(&lines[head + 1..end]));
                    }
                    out
                }
            };
            (name.clone(), out)
        })
        .collect()
}

/// Returns whether the dump's contract fixes how a restore answers `edit` at line `i` of text part
/// `part`: a `data/` text is for review and never read; a garbled line, any edit of a part's first
/// line, a dropped row of `ids`, a rekeyed row of
/// `ids` whose key the log determines, a changed field of a row whose key it does not, and a
/// dropped or copied row of `settings`, which holds one row of every setting, damage the part;
/// rows of `ids` swapped within one relation restore, and a key the log does not determine is data
/// the dump states, so its row restores holding the new key.
fn stated(part: &str, lines: &[&str], i: usize, edit: LineEdit) -> bool {
    let row = |at: usize| at > 0 && at < lines.len() && !lines[at].starts_with("data ");
    match (part, edit) {
        (p, _) if p.starts_with("data/") => true,
        (_, LineEdit::Garble) => true,
        _ if i == 0 => true,
        ("ids", LineEdit::SwapNext) => row(i) && row(i + 1),
        ("ids", LineEdit::Drop | LineEdit::Rekey)
        | ("settings", LineEdit::Drop | LineEdit::Copy) => row(i),
        ("ids", LineEdit::Revalue | LineEdit::Copy) => row(i) && !log_determines(lines, i),
        _ => false,
    }
}

/// The kinds of stated cell the default profile edits, each once per part; of a `data/` text only a
/// duplicated row.
const DEFAULT_CELLS: [&str; 9] = [
    "Drop first",
    "Garble row",
    "Duplicate row",
    "Drop row",
    "SwapNext row",
    "Rekey determined",
    "Rekey data",
    "Revalue row",
    "Copy row",
];

/// How a restore of a dump with a text part edited and the manifest issued again answered as the
/// contract states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    /// A cell whose answer the contract fixes, answered so.
    Stated,
    /// Any other cell, restoring what the edited dump holds.
    Written,
    /// Any other cell, refused by a check of the restore.
    Refused,
}

/// Returns how `got`, a restore of a dump whose text part `part` has `edit` made at line `i` of
/// its `lines` and the manifest issued again, answers as the contract states: a stated cell as
/// [`stated`] fixes it, any other restoring `edited`, the edited dump's text parts, or refused by
/// a check of the restore, naming `part` or a bundle part [`named_entries`] returns, or
/// violating a constraint of the
/// edited row's relation. Returns `None` when it answers otherwise.
fn held(
    got: &Restore,
    part: &str,
    lines: &[&str],
    i: usize,
    edit: LineEdit,
    unedited: &[(String, String)],
    edited: &[(String, String)],
) -> Option<Held> {
    let restored = |parts: &[(String, String)]| match got {
        Restore::Restored(got) => normalized(&unsealed(got, parts)) == normalized(parts),
        _ => false,
    };
    let restores =
        part.starts_with("data/") || (part == "ids" && edit == LineEdit::SwapNext && i > 0);
    let data_key = part == "ids" && edit == LineEdit::Rekey && !log_determines(lines, i);
    let as_stated = match (stated(part, lines, i, edit), restores, data_key) {
        (false, _, _) => {
            let checked = match got {
                Restore::Refused(Answer::Damaged(p), _) => {
                    p == part || named_entries(part, lines, i, edit, edited).contains(p)
                }
                Restore::Violated(c) => {
                    section(lines, i).is_some_and(|r| c.starts_with(&format!("{r}.")))
                }
                _ => false,
            };
            return match (restored(edited), checked) {
                (true, _) => Some(Held::Written),
                (false, true) => Some(Held::Refused),
                (false, false) => None,
            };
        }
        (true, true, _) => restored(unedited),
        (true, false, true) => restored(edited),
        (true, false, false) => {
            matches!(got, Restore::Refused(Answer::Damaged(p), _) if p == part)
        }
    };
    as_stated.then_some(Held::Stated)
}

/// Returns the bundle parts `edit` at line `i` of `part`'s `lines` leaves disagreeing with `part`:
/// when `part` is the bundle index, the entries its lines that the edit moves or drops name; when
/// it is `security` and the edit drops or rekeys a role, the parts of `edited` holding a `mark` or
/// `family` line naming that role.
fn named_entries(
    part: &str,
    lines: &[&str],
    i: usize,
    edit: LineEdit,
    edited: &[(String, String)],
) -> Vec<String> {
    let role = lines[i]
        .split_once("id: roles.key(")
        .and_then(|(_, r)| r.split_once(')'));
    if let Some((r, _)) =
        role.filter(|_| part == "security" && matches!(edit, LineEdit::Drop | LineEdit::Rekey))
    {
        let names = [format!("\nmark {r} "), format!("\nfamily {r} ")];
        return edited
            .iter()
            .filter(|(n, t)| n.starts_with("bundles/") && names.iter().any(|m| t.contains(m)))
            .map(|(n, _)| n.clone())
            .collect();
    }
    if part != "bundles/index" {
        return Vec::new();
    }
    let moved = if edit == LineEdit::SwapNext { i + 1 } else { i };
    lines[i..=moved.min(lines.len() - 1)]
        .iter()
        .filter_map(|l| l.strip_prefix("bundle "))
        .map(|name| format!("bundles/{}", name.trim_end()))
        .collect()
}

/// Returns the relation whose rows line `i` of a text part's `lines` is among, as its `data` line
/// names it.
fn section<'a>(lines: &[&'a str], i: usize) -> Option<&'a str> {
    lines[..=i]
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("data "))
        .map(str::trim_end)
}

/// Returns whether replaying the log determines the key of line `i` of `ids`: a row of a relation
/// of [`LOGGED`].
fn log_determines(lines: &[&str], i: usize) -> bool {
    section(lines, i)
        .and_then(|s| s.strip_prefix("catalog::"))
        .is_some_and(|r| LOGGED.contains(&r))
}
/// Returns the fields of `row`, a printed constructor value, as name and printed value.
fn fields(row: &str) -> Vec<(&str, &str)> {
    let row = row.trim_end();
    let Some(body) = row
        .find(" { ")
        .and_then(|at| row[at + 3..].strip_suffix(" }"))
    else {
        return Vec::new();
    };
    let (mut out, mut start, mut depth) = (Vec::new(), 0, 0);
    let (mut quoted, mut escaped) = (false, false);
    for (at, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '{' | '(' | '[' if !quoted => depth += 1,
            '}' | ')' | ']' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                out.push(&body[start..at]);
                start = at + 2;
            }
            _ => {}
        }
    }
    out.push(&body[start..]);
    out.into_iter().filter_map(|f| f.split_once(": ")).collect()
}

/// How many rows of each relation the profile `deep` edits beside its first and last.
const SPREAD: u64 = 1;

/// Returns the lines of text part `part` of `lines` the profile `deep` edits: every line of `log`
/// and `security`; of any other part its first line, of each relation, and of the lines before the
/// first, the first and last and [`SPREAD`] more evenly spread, the first row of each constructor
/// and, of `ids`, the first row of each module and every row whose key the log does not determine.
fn deep_rows(part: &str, lines: &[&str]) -> BTreeSet<usize> {
    if part == "log" || part == "security" {
        return (0..lines.len()).collect();
    }
    let heads: Vec<usize> = [0]
        .into_iter()
        .chain((1..lines.len()).filter(|&i| lines[i].starts_with("data ")))
        .chain([lines.len()])
        .collect();
    let mut out = BTreeSet::from([0]);
    for w in heads.windows(2) {
        let rows: Vec<usize> = (w[0] + 1..w[1]).collect();
        out.extend(spread(&rows, SPREAD + 2));
        let mut seen = BTreeSet::new();
        for &i in &rows {
            let ctor = lines[i].split(" {").next().unwrap_or_default();
            let module = fields(lines[i])
                .into_iter()
                .find(|(f, _)| *f == "module")
                .map(|(_, m)| m);
            let firsts = [Some(("ctor", ctor)), module.map(|m| ("module", m))];
            if firsts.into_iter().flatten().any(|first| seen.insert(first)) {
                out.insert(i);
            }
        }
    }
    if part == "ids" {
        out.extend(
            (1..lines.len())
                .filter(|&i| !lines[i].starts_with("data ") && !log_determines(lines, i)),
        );
    }
    out
}

/// Returns each text part of the dump in `files` by name, with its text.
fn text_parts(files: &Files) -> Vec<(String, String)> {
    text_parts_in(files, DUMP)
}

/// Returns each text part of the dump at `dir` in `files` by name, with its text.
fn text_parts_in(files: &Files, dir: &str) -> Vec<(String, String)> {
    parts_in(files, dir)
        .into_iter()
        .filter(|(name, _)| !name.ends_with(".arrows"))
        .map(|(name, len)| {
            let bytes = &files[&format!("{dir}/{name}")][..len as usize];
            (name, String::from_utf8(bytes.to_vec()).unwrap())
        })
        .collect()
}

/// The text parts of a dump a text edit search edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parts {
    Ids,
    /// Every text part but `ids` and the `data/` texts.
    Others,
    Data,
}

impl Parts {
    /// Returns whether a search of these parts edits `part`.
    fn selects(self, part: &str) -> bool {
        match self {
            Parts::Ids => part == "ids",
            Parts::Others => part != "ids" && !part.starts_with("data/"),
            Parts::Data => part.starts_with("data/"),
        }
    }
}

/// The fixture and the parts of each text edit search a test runs.
const SEARCHES: [(&str, Parts); 4] = [
    ("dumped", Parts::Ids),
    ("granted", Parts::Ids),
    ("dumped", Parts::Others),
    ("dumped", Parts::Data),
];

/// Returns `files` with the dump's part `part` holding `text` and its manifest unchanged.
fn damaged_part(files: &Files, part: &str, text: &str) -> Files {
    let path = format!("{DUMP}/{part}");
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(bytes.len().max(files[&path].len()), 0);
    let mut out = files.clone();
    out.insert(path, bytes);
    out
}

/// Returns how a restore answers the dump of `fixture` with its text part `part`, `lines`,
/// edited to `changed` by `edit` at line `i`, as [`held`] judges it with the manifest issued again,
/// once the edit with the manifest unchanged is refused naming `part` before any op at the target.
/// Fail with what either restore gave otherwise.
fn edit_cell(
    fixture: &Fixture,
    part: &str,
    lines: &[&str],
    i: usize,
    edit: LineEdit,
    changed: &str,
    unedited: &[(String, String)],
) -> Result<Held, String> {
    let damage = restored_as(&damaged_part(&fixture.files, part, changed), &fixture.log);
    if damage != Restore::Refused(Answer::Damaged(part.to_owned()), 0) {
        return Err(format!("damage: {damage:?}"));
    }
    let bad = reissued(
        &fixture.files,
        |_| {},
        |n, t| {
            if n == part {
                changed.to_owned()
            } else {
                t.to_owned()
            }
        },
    );
    let got = restored_as(&bad, &fixture.log);
    held(&got, part, lines, i, edit, unedited, &text_parts(&bad)).ok_or(format!("{got:?}"))
}

/// What an edit search reached: the kinds of stated cell edited, and how many cells the contract
/// leaves open restored as written.
struct Reached {
    kinds: Vec<String>,
    written: usize,
}

/// Edit lines of each text part of `fixture` that `parts` selects, by dropping, duplicating,
/// swapping with the next, garbling, rekeying, revaluing and copying rekeyed. By default edit one
/// line of each part for each kind of `DEFAULT_CELLS` whose answer the contract states, and the
/// first line of each part holding a row or other text for each edit whose answer it leaves open; under
/// the profile `deep` also edit the lines [`deep_rows`] returns, only those of `ids` whose key the
/// log does not determine when `fixture.undetermined`. Assert each edit with the manifest
/// unchanged is refused naming the edited part, writing nothing, and each with the manifest issued
/// again answers as [`held`] states.
fn edit_text_parts(fixture: &Fixture, parts: Parts) -> Reached {
    let name = fixture.name;
    assert!(
        SEARCHES.contains(&(name, parts)),
        "{name}: a search of {parts:?} is listed in `SEARCHES`"
    );
    let Restore::Restored(unedited) = restored_as(&fixture.files, &fixture.log) else {
        panic!("{name}: the unedited dump does not restore");
    };
    let files = text_parts(&fixture.files);
    assert_eq!(
        normalized(&files),
        normalized(&unsealed(&unedited, &files)),
        "{name}: the unedited dump restores as written"
    );
    let mut reached = BTreeSet::new();
    let (mut failed, mut written) = (Vec::new(), 0);
    let mut edited_parts = 0;
    for (part, text) in text_parts(&fixture.files) {
        if !parts.selects(&part) {
            continue;
        }
        edited_parts += 1;
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let (mut kinds, mut open_edits) = (BTreeSet::new(), BTreeSet::new());
        let rows = deep_rows(&part, &lines);
        let mut edited = 0;
        for i in 0..lines.len() {
            let determined = log_determines(&lines, i);
            let deep = rows.contains(&i) && !(fixture.undetermined && determined);
            for edit in LINE_EDITS {
                let is_stated = stated(&part, &lines, i, edit);
                let kind = match (i, part == "ids" && edit == LineEdit::Rekey, determined) {
                    (0, _, _) => format!("{edit:?} first"),
                    (_, true, true) => format!("{edit:?} determined"),
                    (_, true, false) => format!("{edit:?} data"),
                    _ => format!("{edit:?} row"),
                };
                let sampled = if part.starts_with("data/") {
                    kind == "Duplicate row"
                } else {
                    DEFAULT_CELLS.contains(&kind.as_str())
                };
                let first_of_kind = if is_stated {
                    sampled && kinds.insert(kind.clone())
                } else {
                    !lines[i].starts_with("data ") && open_edits.insert(edit)
                };
                if !first_of_kind && !(every_case() && deep) {
                    continue;
                }
                let Some(changed) = edited_line(&text, i, edit).filter(|c| *c != text) else {
                    continue;
                };
                edited += 1;
                let label = format!("{name}: {edit:?} of line {i} {:?} of {part}", lines[i]);
                match edit_cell(fixture, &part, &lines, i, edit, &changed, &unedited) {
                    Ok(Held::Stated) => drop(reached.insert(kind)),
                    Ok(Held::Written) => written += 1,
                    Ok(Held::Refused) => {}
                    Err(got) => failed.push(format!("{label}, {kind}: {got}")),
                }
            }
        }
        assert_reached(&format!("{name}: an edit of {part}"), edited, 1);
    }
    assert_reached(&format!("{name}: a text part edited"), edited_parts, 1);
    assert!(failed.is_empty(), "against the contract: {failed:#?}");
    Reached {
        kinds: reached.into_iter().collect(),
        written,
    }
}

/// Assert `reached`, the kinds of stated cell an edit search of `fixture` edited, hold `default`,
/// and under the profile `deep` also `deep`.
#[track_caller]
fn assert_cells(fixture: &str, reached: &[String], default: &[&str], deep: &[&str]) {
    let deep = if every_case() { deep } else { &[] };
    let missed: Vec<&&str> = default
        .iter()
        .chain(deep)
        .filter(|kind| !reached.iter().any(|r| r == **kind))
        .collect();
    assert!(
        missed.is_empty(),
        "{fixture}: kinds of stated cell never edited: {missed:#?}"
    );
}

/// The kinds of stated cell of a first line the profile `deep` edits beside `DEFAULT_CELLS`; a first
/// line holds no key and no text value to rekey, revalue or copy.
const FIRSTS: &[&str] = &["Duplicate first", "Garble first", "SwapNext first"];

/// Edit `ids` of a dump and of a dump whose log grants to a role, as [`edit_text_parts`] does:
/// damage is refused naming `ids`, and a consistent edit answers as stated. By default at least each kind of `DEFAULT_CELLS` the dump's `ids` states is edited, and under the
/// profile `deep` also those of [`FIRSTS`]. The log of the dump of `FILE` determines the key of
/// every row its `ids` holds, so that `ids` has no `Rekey data`, `Revalue row` or `Copy row`.
#[test]
fn a_damaged_ids_is_refused_naming_it_and_a_consistent_edit_of_it_answers_as_stated() {
    let dumped = edit_text_parts(&dumped_fixture(), Parts::Ids);
    let dumped_default = [
        "Drop first",
        "Drop row",
        "Garble row",
        "Rekey determined",
        "SwapNext row",
    ];
    assert_cells("dumped", &dumped.kinds, &dumped_default, FIRSTS);
    let granted = edit_text_parts(&granted_fixture(), Parts::Ids);
    let granted_default = [
        "Copy row",
        "Drop first",
        "Drop row",
        "Garble row",
        "Rekey data",
        "Rekey determined",
        "Revalue row",
        "SwapNext row",
    ];
    assert_cells("granted", &granted.kinds, &granted_default, FIRSTS);
}

/// Edit each text part of a dump other than `ids` and its `data/` texts, the log and `generators`
/// among them, as [`edit_text_parts`] does: damage is refused naming the part, and a consistent
/// edit restores as written or is refused by a check of the restore. By default at least each kind
/// of `DEFAULT_CELLS` the parts state is edited, a dropped and a copied row of `settings` among
/// them, and under the profile `deep` also those of [`FIRSTS`].
#[test]
fn a_damaged_part_is_refused_naming_it_and_a_consistent_edit_restores_as_written() {
    let reached = edit_text_parts(&dumped_fixture(), Parts::Others);
    let default = ["Copy row", "Drop first", "Drop row", "Garble row"];
    assert_cells("dumped", &reached.kinds, &default, FIRSTS);
    let floor = if every_case() { 100 } else { 6 };
    assert_reached(
        "a consistent edit restored as written",
        reached.written,
        floor,
    );
}

/// Edit each `data/` text of a dump, which is for review and never read, as [`edit_text_parts`]
/// does: damage is refused naming the part, and a consistent edit restores the unedited rows. By
/// default only a duplicated row of each is edited, and under the profile `deep` every
/// edit of a row and those of [`FIRSTS`].
#[test]
fn a_damaged_data_text_is_refused_naming_it_and_a_consistent_edit_restores_the_same() {
    let reached = edit_text_parts(&dumped_fixture(), Parts::Data);
    let deep = [
        "Copy row",
        "Drop first",
        "Drop row",
        "Garble row",
        "Rekey row",
        "Revalue row",
        "SwapNext row",
    ];
    assert_cells(
        "dumped",
        &reached.kinds,
        &["Duplicate row"],
        &[FIRSTS, &deep].concat(),
    );
}

const PHRASE: &str = "correct horse battery staple";
/// The directories of two dumps of one database encrypted under [`PHRASE`].
const SEALED: [&str; 2] = ["e", "f"];

/// Returns the device of [`dumped`] holding only its file and two dumps of it encrypted under
/// [`PHRASE`], at each of [`SEALED`].
fn sealed_dumps() -> Files {
    let (mut files, _) = dumped();
    files.retain(|p, _| !p.starts_with(&format!("{DUMP}/")));
    let mut sim = Sim::with_files(3, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new(app_log()), &open::options(2));
        let key = [("k", Ty::Base(Base::Text), Val::text(PHRASE))];
        for dir in SEALED {
            let text = format!("dump to \"{dir}\" encrypt k");
            db.query_text(&text, &key, &CallOptions::default()).unwrap();
        }
        db.close().unwrap();
    });
    sim.files()
}

/// Returns what a restore of the encrypted dump at `source` in `files` under [`PHRASE`] answers,
/// asserting a refused one wrote nothing.
fn restored_sealed(files: &Files, source: &str) -> Result<(), Error> {
    let mut sim = Sim::with_files(18, Config::default(), files.clone());
    let got = process::run(&mut sim, |rt| {
        let archive = ArchiveTarget::path(source).unwrap();
        let phrase = Passphrase::new(PHRASE.to_owned());
        let to = RestorePoint::Latest;
        restore_report_in(rt, &archive, Some(&phrase), COPY, to, &no_create()).map(drop)
    });
    if got.is_err() {
        assert_eq!(*files, sim.files(), "the refused restore wrote: {got:?}");
    }
    got
}

/// An edit of a file of an encrypted dump one without its passphrase can make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SealedEdit {
    Flip,
    Cut,
    Remove,
    SwapNext,
    /// The file replaced by the one of its name in another dump under the same passphrase.
    Replace,
}

const SEALED_EDITS: [SealedEdit; 5] = [
    SealedEdit::Flip,
    SealedEdit::Cut,
    SealedEdit::Remove,
    SealedEdit::SwapNext,
    SealedEdit::Replace,
];

/// Returns `files` with `edit` made to file `names[i]` of the dump at the first of [`SEALED`], and
/// what a restore of it under [`PHRASE`] answers: refused naming the file, of two swapped the first
/// in name order; with the manifest removed refused as no dump; with the manifest replaced refused
/// naming the first part.
fn sealed_edit(files: &Files, names: &[String], i: usize, edit: SealedEdit) -> (Files, Error) {
    let [e, f] = SEALED;
    let (name, next) = (&names[i], &names[(i + 1) % names.len()]);
    let path = |dir: &str, name: &str| format!("{dir}/{name}");
    let mut out = files.clone();
    let manifest = name == "manifest";
    let part = match edit {
        SealedEdit::Flip => {
            let bytes = out.get_mut(&path(e, name)).unwrap();
            let at = bytes.len() / 2;
            bytes[at] ^= 1;
            name
        }
        SealedEdit::Cut => {
            let bytes = out.get_mut(&path(e, name)).unwrap();
            bytes.truncate(bytes.len() / 2);
            name
        }
        SealedEdit::Remove if manifest => {
            drop(out.remove(&path(e, name)));
            let detail = format!("no backup is at `{e}`");
            let refused = Error::Rejected {
                reason: RejectReason::Invalid { detail },
            };
            return (out, refused);
        }
        SealedEdit::Remove => {
            drop(out.remove(&path(e, name)));
            name
        }
        SealedEdit::SwapNext => {
            let mine = out[&path(e, name)].clone();
            let theirs = out.insert(path(e, next), mine).unwrap();
            out.insert(path(e, name), theirs);
            match (manifest, next == "manifest") {
                (false, false) => name.min(next),
                _ => "manifest",
            }
        }
        SealedEdit::Replace => {
            let other = out[&path(f, name)].clone();
            out.insert(path(e, name), other);
            match manifest {
                true => names.iter().find(|n| *n != "manifest").unwrap(),
                false => name,
            }
        }
    };
    let refused = Error::Rejected {
        reason: RejectReason::DumpDamaged {
            part: part.to_owned(),
        },
    };
    (out, refused)
}

/// Edit files of a dump encrypted under a passphrase as one without the passphrase can, each
/// edit of [`SEALED_EDITS`]: by default each edit of the manifest and of one part, a different part
/// for each edit; under the profile `deep` each edit of every file. Each restore is refused as
/// [`sealed_edit`] states, writing nothing.
#[test]
fn every_edit_of_an_encrypted_dump_is_refused_naming_the_part() {
    let files = sealed_dumps();
    let e = SEALED[0];
    assert_eq!(Ok(()), restored_sealed(&files, e), "the unedited dump");
    let names: Vec<String> = files
        .keys()
        .filter_map(|p| p.strip_prefix(&format!("{e}/")))
        .map(str::to_owned)
        .collect();
    let manifest = names.iter().position(|n| n == "manifest").unwrap();
    let mut checked = 0;
    for (k, edit) in SEALED_EDITS.into_iter().enumerate() {
        let spread = (k * 2 + 1) * names.len() / (SEALED_EDITS.len() * 2);
        let edited: Vec<usize> = match every_case() {
            true => (0..names.len()).collect(),
            false => vec![manifest, spread],
        };
        for i in edited {
            let (bad, refused) = sealed_edit(&files, &names, i, edit);
            assert_eq!(
                Err(refused),
                restored_sealed(&bad, e),
                "{edit:?} of {}",
                names[i]
            );
            checked += 1;
        }
    }
    assert_reached("an edit of an encrypted dump", checked, 10);
}

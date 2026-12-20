//! The parity run of each case: in process and through the client, compared.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value as Json, json};

use crate::Found;
use crate::parity::{Message, Tally};

use super::{Case, Format, shown};

/// Each case whose runs differ for a cause the wire's contract states, one `CASE: CAUSE` a line.
const DIFFERS: &str = include_str!("../../parity-differs.txt");

/// Returns what the parity of `case` finds, run in this process.
pub fn on_parity(case: &Case) -> Tally {
    match case.format {
        #[cfg(feature = "scripts")]
        Format::Scripts => crate::scripted::parity_file(&case.root, &case.path),
        #[cfg(not(feature = "scripts"))]
        Format::Scripts => Tally {
            differences: vec![(
                0,
                "the runner is built without the `scripts` feature".into(),
            )],
            ..Tally::default()
        },
        Format::Conformance => {
            let unread = |e: String| Tally {
                differences: vec![(0, e)],
                ..Tally::default()
            };
            let text = match fs::read_to_string(&case.path) {
                Ok(t) => t,
                Err(e) => return unread(e.to_string()),
            };
            match crate::parse(&text) {
                Ok(script) => {
                    let dir = case.path.parent().unwrap_or(Path::new(""));
                    crate::parity::conformance(&script, dir)
                }
                Err(d) => unread(format!("{}: {}", d.line, d.message)),
            }
        }
    }
}

/// Returns what the parity of `case` finds, run by `program` in a child process.
pub(super) fn in_child(program: &Path, case: &Case) -> Tally {
    let failed = |message: String| Tally {
        differences: vec![(0, message)],
        ..Tally::default()
    };
    let mut command = Command::new(program);
    command.args(["engine-case", "--parity"]);
    if case.format == Format::Scripts {
        command.arg("--script");
    }
    command.arg(&case.root).arg(&case.path);
    match super::child::ran(program, command) {
        Ok(out) => {
            decode(&out).unwrap_or_else(|e| failed(format!("prints what does not read: {e}")))
        }
        Err(e) => failed(e),
    }
}

/// Returns `t` as the one line a child prints.
pub fn encode(t: &Tally) -> String {
    json!({
        "both": t.both,
        "compared": t.compared,
        "skipped": t.skipped,
        "messages": t.messages.iter().map(|m| m.name()).collect::<Vec<_>>(),
        "differences": t.differences,
    })
    .to_string()
}

fn decode(text: &str) -> Result<Tally, String> {
    let all: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let read = || -> Option<Tally> {
        let skipped = (all["skipped"].as_object()?.iter())
            .map(|(k, v)| Some((k.clone(), usize::try_from(v.as_u64()?).ok()?)))
            .collect::<Option<_>>()?;
        let messages = (all["messages"].as_array()?.iter())
            .map(|m| {
                Message::ALL
                    .into_iter()
                    .find(|x| Some(x.name()) == m.as_str())
            })
            .collect::<Option<_>>()?;
        let differences = (all["differences"].as_array()?.iter())
            .map(|d| {
                let line = usize::try_from(d.get(0)?.as_u64()?).ok()?;
                Some((line, d.get(1)?.as_str()?.to_owned()))
            })
            .collect::<Option<_>>()?;
        Some(Tally {
            both: all["both"].as_bool()?,
            compared: usize::try_from(all["compared"].as_u64()?).ok()?,
            skipped,
            messages,
            differences,
        })
    };
    read().ok_or_else(|| "not a tally".into())
}

/// Returns the differences of `t`, the parity of `case`, as the runner reports them.
///
/// A case `parity-differs.txt` lists passes when it differs and fails when it agrees.
pub(super) fn found(case: &Case, t: &Tally) -> Vec<Found> {
    let at = shown(&case.root, &case.path);
    if let Some(cause) = listed(&at) {
        if t.differences.is_empty() {
            let m = format!("{at}:0: parity: agrees, but is listed as differing: {cause}");
            return vec![Found::at(None, m)];
        }
        return Vec::new();
    }
    (t.differences.iter())
        .map(|(line, m)| {
            Found::at(
                (*line > 0).then_some(*line),
                format!("{at}:{line}: parity: {m}"),
            )
        })
        .collect()
}

/// Returns the cause `parity-differs.txt` gives for case `at` differing, `None` when it does not
/// list it.
pub(super) fn listed(at: &str) -> Option<&'static str> {
    (DIFFERS.lines())
        .filter_map(|l| l.split_once(": "))
        .find(|(case, _)| *case == at)
        .map(|(_, cause)| cause)
}

/// Returns the parity's counts over every case run, `cases` of them, with each message of the
/// floor no case sent when `floor`.
pub(super) fn summary(
    all: &Tally,
    both: usize,
    cases: usize,
    floor: bool,
) -> (String, Vec<Message>) {
    let mut out = format!(
        "parity: {both} of {cases} cases run both ways, {} operations compared\n",
        all.compared
    );
    let skipped: Vec<String> = (all.skipped.iter())
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    writeln!(
        out,
        "parity: steps with no wire form, by kind: {}",
        skipped.join(", ")
    )
    .expect("a string takes text");
    let missing: Vec<Message> = if floor {
        (Message::ALL.into_iter())
            .filter(|m| !all.messages.contains(m))
            .collect()
    } else {
        Vec::new()
    };
    let each: Vec<String> = (Message::ALL.iter())
        .map(|m| {
            format!(
                "{} {}",
                m.name(),
                if all.messages.contains(m) {
                    "sent"
                } else {
                    "unsent"
                }
            )
        })
        .collect();
    writeln!(out, "parity: messages: {}", each.join(", ")).expect("a string takes text");
    (out, missing)
}

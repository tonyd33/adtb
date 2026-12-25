//! Whether the differences a replay found at a line are those the lists state for it.

use adtb_wire::wire::Type;

use crate::runner::ServeLine;

use super::json::{ErrorNames, error_names, unhex};

/// What an outcome over the wire is, without the keys, clocks and hashes that differ from one
/// server to another.
#[derive(Debug, PartialEq, Eq)]
enum Form<'a> {
    /// Refused with an error of this class and reason.
    Refused(String, String),
    /// Refused before Ready, for this reason.
    Unbound(&'a str),
    /// As many results.
    Results(&'a str),
    /// A result of as many rows.
    Rows(usize),
    /// Completed at a commit, at a snapshot or at neither.
    Completes(&'a str),
    /// Any other, whole.
    Other(&'a str),
}

/// Returns the form of `wire`, what a difference states over the wire, an error's value read as
/// `error`, the prelude sum's type.
fn form<'a>(wire: &'a str, error: &Type) -> Form<'a> {
    let other = Form::Other(wire);
    if let Some(reason) = wire.strip_prefix("refused before Ready with ") {
        return Form::Unbound(reason);
    }
    if let Some(refused) = wire.strip_prefix("refused ") {
        let names = match refused.split_once(" (") {
            Some((_, value)) => (value.strip_suffix(')'))
                .and_then(unhex)
                .and_then(|value| error_names(error, &value)),
            None => (refused.split_once(' ')).and_then(|(class, reason)| {
                Some(ErrorNames {
                    class: unquoted(class)?,
                    reason: unquoted(reason)?,
                })
            }),
        };
        return names.map_or(other, |ErrorNames { class, reason }| {
            Form::Refused(class, reason)
        });
    }
    if let Some(count) = wire.strip_suffix(" results") {
        return Form::Results(count);
    }
    if let Some(rows) = wire.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
        return Form::Rows(rows_of(rows));
    }
    if let Some(completion) = wire.strip_prefix("Some(").and_then(|w| w.strip_suffix(')')) {
        return Form::Completes(completion.split('(').next().unwrap_or_default());
    }
    other
}

fn unquoted(name: &str) -> Option<String> {
    let name = name.strip_prefix('"')?.strip_suffix('"')?;
    Some(name.to_owned())
}

/// Returns how many rows `rows` prints, one after the other with a comma between: the commas
/// outside of every bracket and string part them.
fn rows_of(rows: &str) -> usize {
    let (mut depth, mut commas, mut quoted, mut escaped) = (0usize, 0, false, false);
    for c in rows.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => commas += 1,
            _ => {}
        }
    }
    if rows.is_empty() { 0 } else { commas + 1 }
}

/// What stands between the two halves of a difference.
const HALVES: &str = " in process, ";

/// Returns whether `got`, a difference a replay found, is `listed`, one the parity over the
/// simulated network finds: what the run in process observed is the same, and what came over the
/// wire has the same form. A message of no two halves is the same whole.
fn agrees(listed: &str, got: &str, error: &Type) -> bool {
    let Some(at) = listed.find(HALVES) else {
        return listed == got;
    };
    let (process, wire) = listed.split_at(at + HALVES.len());
    let halves = |wire: &str| wire.strip_suffix(" over the wire").map(str::to_owned);
    match (halves(wire), got.strip_prefix(process).and_then(halves)) {
        (Some(want), Some(got)) => form(&want, error) == form(&got, error),
        _ => false,
    }
}

/// Returns whether the differences `got` at a line are those `line` states, an error's value read
/// as `error`, the prelude sum's type.
pub(super) fn admits(line: &ServeLine, got: &[&str], error: &Type) -> bool {
    match line {
        ServeLine::Differs(want) => {
            let (mut want, mut got) = (want.clone(), got.to_vec());
            want.sort_unstable();
            got.sort_unstable();
            want == got
        }
        ServeLine::Varies(forms) => got.iter().all(|g| forms.contains(g)),
        ServeLine::Parity(listed) => {
            let mut left = got.to_vec();
            let found = listed.iter().all(|l| {
                let at = left.iter().position(|g| agrees(l, g, error));
                at.map(|i| left.swap_remove(i)).is_some()
            });
            found && left.is_empty()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::json;

    /// A listed line passes while its run in process states the same and what comes over the wire
    /// is alike but for keys, clocks and hashes.
    #[test]
    fn a_listed_line_admits_its_run_in_process_whole_and_its_wire_form_alone() {
        let error = json::error_type().expect("the edition is known");
        let two = r#"CallText: result 1: rows [(1, Text("a, b"))] in process, [(1, Text("a")), (2, Text("]"))] over the wire"#;
        let refused = "Call: 1 results in process, refused Rejected reason 73 (32490161) over the \
                       wire";
        let position = "Commit: completes Some(Commit((0, 0))) in process, Some(Commit((1, 0))) \
                        over the wire";
        let unsent = "Call: 1 results in process, refused by the client before it is sent over the \
                      wire";
        let bind = "Hello: bound in process, refused before Ready with Denied over the wire";
        for (listed, got, admitted) in [
            (
                two,
                r#"CallText: result 1: rows [(1, Text("a, b"))] in process, [(7, Text("\\\",")), (8, [1, 2])] over the wire"#,
                true,
            ),
            (
                two,
                r#"CallText: result 1: rows [(1, Text("a, b"))] in process, [(7, Text("x"))] over the wire"#,
                false,
            ),
            (
                two,
                r#"CallText: result 1: rows [(2, Text("a, b"))] in process, [(1, Text("a")), (2, Text("]"))] over the wire"#,
                false,
            ),
            (
                two,
                r#"CallText: result 1: rows [(1, Text("a, b"))] in process, [] over the wire"#,
                false,
            ),
            (
                refused,
                r#"Call: 1 results in process, refused "Rejected" "Invalid" over the wire"#,
                true,
            ),
            (
                refused,
                r#"Call: 1 results in process, refused "Rejected" "Denied" over the wire"#,
                false,
            ),
            (
                refused,
                r#"Call: 1 results in process, refused "Fatal" "Invalid" over the wire"#,
                false,
            ),
            (
                refused,
                "Call: 1 results in process, 2 results over the wire",
                false,
            ),
            (
                position,
                "Commit: completes Some(Commit((0, 0))) in process, Some(Commit((3, 0))) over the wire",
                true,
            ),
            (
                position,
                "Commit: completes Some(Commit((0, 0))) in process, Some(Read((1, 0))) over the wire",
                false,
            ),
            (unsent, unsent, true),
            (
                unsent,
                "Call: 1 results in process, not run: the request fails over the wire",
                false,
            ),
            (
                bind,
                "Hello: bound in process, refused before Ready with Retired over the wire",
                false,
            ),
            ("the runs part: x", "the runs part: y", false),
        ] {
            let line = ServeLine::Parity(vec![listed]);
            assert_eq!(admitted, admits(&line, &[got], &error), "{got}");
        }
        let both = ServeLine::Parity(vec![refused, unsent]);
        assert!(admits(&both, &[unsent, refused], &error));
        assert!(!admits(&both, &[unsent, unsent], &error));
        assert!(!admits(&both, &[refused], &error));
    }
}

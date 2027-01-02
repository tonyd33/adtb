//! Instants of the simulated clock in a script's values, compared by rank: a script states the
//! instant of rank N among the distinct instants printed where its compared values hold a token
//! as the token `tN`. A run compares a token as an instant no clock reads, and every step that
//! holds one so differs until the run ends and its instants are ranked.

use std::fmt::Write as _;

/// What the instant a token stands for while a script runs starts with.
const HELD: &str = "1969-01-01T00:00:00.";

/// Returns whether `text` holds an instant a token stands for.
pub(super) fn holds(text: &str) -> bool {
    text.contains(HELD)
}

/// Returns each instant in textual syntax `text` holds that the simulated clock can have read, in
/// order: those of the half year after its start.
pub(super) fn read(text: &str) -> Vec<&str> {
    let mut all = instants_in(text);
    all.retain(|i| ("2026-01-01T00:00:00.000001Z".."2026-07").contains(i));
    all
}

/// Returns the length of the instant in textual syntax that starts `s`, if one does.
fn instant_at(s: &[u8]) -> Option<usize> {
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if s.len() < shape.len() + 1 {
        return None;
    }
    let fits = shape.iter().zip(s).all(|(&want, &c)| match want {
        b'd' => c.is_ascii_digit(),
        _ => c == want,
    });
    if !fits {
        return None;
    }
    let mut end = shape.len();
    if s[end] == b'.' {
        let digits = s[end + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        end += 1 + digits;
    }
    (s.get(end) == Some(&b'Z')).then_some(end + 1)
}

/// Returns each instant in textual syntax `text` holds, in order.
fn instants_in(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let starts = i == 0 || !bytes[i - 1].is_ascii_digit();
        match instant_at(&bytes[i..]).filter(|_| starts) {
            Some(n) => {
                out.push(&text[i..i + n]);
                i += n;
            }
            None => i += 1,
        }
    }
    out
}

/// Returns the distinct instants of the clock `texts` hold, in time order.
pub(super) fn ranked(texts: &[String]) -> Vec<String> {
    let mut all: Vec<String> = (texts.iter().flat_map(|t| read(t)))
        .map(str::to_owned)
        .collect();
    all.sort();
    all.dedup();
    all
}

/// Call `f` with the byte range and rank of each token `tN` in `text` outside a text literal, or
/// after `at: ` inside one.
fn each_token(text: &str, mut f: impl FnMut(std::ops::Range<usize>, usize)) {
    let bytes = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let (mut quoted, mut escaped) = (false, false);
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let named = c == b't' && text[..i].ends_with("at: ");
        if quoted && !named {
            (quoted, escaped) = (escaped || c != b'"', !escaped && c == b'\\');
            i += 1;
            continue;
        }
        if c == b'"' {
            quoted = true;
        }
        let digits = bytes[i + 1..]
            .iter()
            .take_while(|d| d.is_ascii_digit())
            .count();
        let end = i + 1 + digits;
        let alone = (i == 0 || !word(bytes[i - 1])) && bytes.get(end).is_none_or(|&n| !word(n));
        if c == b't' && digits > 0 && alone {
            f(i..end, text[i + 1..end].parse().expect("digits"));
            i = end;
        } else {
            i += 1;
        }
    }
}

/// Returns whether `text` states a token.
pub(super) fn tokened(text: &str) -> bool {
    let mut any = false;
    each_token(text, |_, _| any = true);
    any
}

/// Returns `text` with each token replaced by the instant it stands for while a script runs.
pub(super) fn placed(text: &str) -> String {
    let (mut out, mut last) = (String::new(), 0);
    each_token(text, |range, rank| {
        out.push_str(&text[last..range.start]);
        write!(out, "{HELD}{rank:06}Z").expect("a string takes text");
        last = range.end;
    });
    out.push_str(&text[last..]);
    out
}

/// Returns `text` with each instant of `instants`, and each a token stands for, as its token.
pub(super) fn shown(text: &str, instants: &[String]) -> String {
    let mut out = text.to_owned();
    for (i, instant) in instants.iter().enumerate().rev() {
        out = out.replace(instant.as_str(), &format!("t{}", i + 1));
    }
    while let Some(at) = out.find(HELD) {
        let digits = at + HELD.len();
        let rank: usize = out[digits..digits + 6].parse().expect("six digits");
        out.replace_range(at..digits + 7, &format!("t{rank}"));
    }
    out
}

#[test]
fn tokens_rank_the_instants_in_time_order() {
    let printed = vec![
        "[2026-01-01T04:00:00.100000Z, 2026-01-01T00:00:00.143200Z]".to_owned(),
        "Retired { at: 2026-01-01T00:00:00.143200Z }".to_owned(),
        "[2026-01-01T00:00:01.000000Z]".to_owned(),
    ];
    let instants = ranked(&printed);
    assert_eq!(
        vec![
            "2026-01-01T00:00:00.143200Z",
            "2026-01-01T00:00:01.000000Z",
            "2026-01-01T04:00:00.100000Z"
        ],
        instants
    );
    let placed = placed("[t3, \"t1\", t1x]");
    assert_eq!("[t3, \"t1\", t1x]", shown(&placed, &instants));
    assert_eq!("[t3, t1]", shown(&printed[0], &instants));
}

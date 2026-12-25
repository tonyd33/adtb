//! Run one case on the engine in a child process, so a case that overflows the stack, aborts or
//! does not finish fails alone, and each case has a heap cap of its own.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::parity::Tally;
use crate::{Compared, Found, Rewrite};

use super::{Case, Format, shown};

const DEADLINE: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(20);

/// Returns `found`, and the parity `tally` of a parity run, as the one line a child prints.
pub fn encode(found: &[Found], tally: Option<&Tally>) -> String {
    let each = |f: &Found| {
        json!({
            "line": f.line,
            "head": f.head,
            "values": f.values.as_ref().map(|c| (&c.expected, &c.actual)),
            "rows": f.rows.as_ref().map(|c| (&c.expected, &c.actual)),
            "rewrite": match &f.rewrite {
                None => Json::Null,
                Some(Rewrite::Refusal { want, got }) => json!({ "refusal": [want, got] }),
                Some(Rewrite::Rows(rows)) => json!({ "rows": rows }),
            },
        })
    };
    json!({
        "found": Json::Array(found.iter().map(each).collect()),
        "tally": tally.map_or(Json::Null, super::parity::encode),
    })
    .to_string()
}

/// Returns the differences and parity a child printed with [`encode`], or why they do not read.
pub fn decode(text: &str) -> Result<(Vec<Found>, Option<Tally>), String> {
    let both: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let tally = match &both["tally"] {
        Json::Null => None,
        t => Some(super::parity::decode(t).ok_or("the tally does not read")?),
    };
    let all = &both["found"];
    let strings = |v: &Json| -> Option<Vec<String>> {
        v.as_array()?
            .iter()
            .map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let pair = |v: &Json| -> Option<Option<(Json, Json)>> {
        match v {
            Json::Null => Some(None),
            Json::Array(p) if p.len() == 2 => Some(Some((p[0].clone(), p[1].clone()))),
            _ => None,
        }
    };
    let one = |f: &Json| -> Option<Found> {
        let line = match &f["line"] {
            Json::Null => None,
            n => Some(usize::try_from(n.as_u64()?).ok()?),
        };
        let values = match pair(&f["values"])? {
            Some((e, a)) => Some(Compared {
                expected: e.as_str()?.to_owned(),
                actual: a.as_str()?.to_owned(),
            }),
            None => None,
        };
        let rows = match pair(&f["rows"])? {
            Some((e, a)) => Some(Compared {
                expected: strings(&e)?,
                actual: strings(&a)?,
            }),
            None => None,
        };
        let rewrite = match &f["rewrite"] {
            Json::Null => None,
            r => match (pair(&r["refusal"])?, r.get("rows")) {
                (Some((w, g)), None) => Some(Rewrite::Refusal {
                    want: w.as_str()?.to_owned(),
                    got: g.as_str()?.to_owned(),
                }),
                (None, Some(rows)) => Some(Rewrite::Rows(strings(rows)?)),
                _ => return None,
            },
        };
        Some(Found {
            line,
            head: f["head"].as_str()?.to_owned(),
            values,
            rows,
            rewrite,
        })
    };
    let found = (all.as_array().ok_or("not an array")?.iter())
        .map(|f| one(f).ok_or_else(|| format!("not a difference: {f}")))
        .collect::<Result<_, _>>()?;
    Ok((found, tally))
}

/// Returns each difference of `case` on the engine, and its parity when `parity`, run by
/// `program` in a child process.
pub(super) fn on_engine(
    program: &Path,
    case: &Case,
    parity: bool,
    export: Option<&Path>,
) -> (Vec<Found>, Option<Tally>) {
    let at = shown(&case.root, &case.path);
    let failed = |message: String| {
        let found = vec![Found::at(None, format!("{at}:0: engine: {message}"))];
        let tally = Tally {
            differences: vec![(0, message)],
            ..Tally::default()
        };
        (found, parity.then_some(tally))
    };
    let mut command = Command::new(program);
    command.arg("engine-case");
    if case.format == Format::Scripts {
        command.arg("--script");
    }
    if parity {
        command.arg("--parity");
    }
    if let Some(dir) = export {
        command.arg("--export").arg(dir);
    }
    command.arg(&case.root).arg(&case.path);
    match ran(program, command) {
        Ok(out) => {
            decode(&out).unwrap_or_else(|e| failed(format!("prints what does not read: {e}")))
        }
        Err(e) => failed(e),
    }
}

/// Returns the trimmed standard output of `command`, a run of `program`, killed past the deadline.
///
/// Fail naming why when it does not start, passes the deadline, fails or prints nothing.
pub(super) fn ran(program: &Path, mut command: Command) -> Result<String, String> {
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return Err(format!("{} does not start: {e}", program.display())),
    };
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let drain = |r: &mut dyn Read| {
        let mut bytes = Vec::new();
        r.read_to_end(&mut bytes).map(|_| bytes)
    };
    let (status, out, err) = thread::scope(|s| {
        let out = s.spawn(|| drain(&mut stdout));
        let err = s.spawn(|| drain(&mut stderr));
        let mut status = None;
        for _ in 0..DEADLINE.as_millis() / POLL.as_millis() {
            status = child.try_wait().expect("the child is waited on");
            if status.is_some() {
                break;
            }
            thread::sleep(POLL);
        }
        if status.is_none() {
            child.kill().expect("the child is killed");
            child.wait().expect("the killed child is reaped");
        }
        let joined = |h: thread::ScopedJoinHandle<'_, std::io::Result<Vec<u8>>>| {
            h.join().expect("a pipe reader does not panic")
        };
        (status, joined(out), joined(err))
    });
    let Some(status) = status else {
        return Err(format!("does not finish within {DEADLINE:?}"));
    };
    let err = String::from_utf8_lossy(err.as_deref().unwrap_or_default()).into_owned();
    let tail = || {
        let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(3)..].join(" / ")
    };
    let out = match out {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return Err(format!("its output does not read: {e}")),
    };
    if !status.success() || out.trim().is_empty() {
        return Err(format!("aborts ({status}): {}", tail()));
    }
    Ok(out.trim().to_owned())
}

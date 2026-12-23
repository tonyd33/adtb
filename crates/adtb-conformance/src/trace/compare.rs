//! The comparison of what a client observed replaying each trace with what the trace states the
//! run in process observed, by the function the parity compares its two runs with.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use adtb_wire::wire::Type;
use serde_json::Value as Json;

use crate::parity::{Message, Observed, Run, compared};
use crate::runner::listed_before;

use super::json::{self, described, error_names, outcome_of, unhex, values};

/// The name of the outcome each kind of trace operation is observed as.
const OBSERVED: [(&str, &str); 6] = [
    ("connect", "Hello"),
    ("call", "Call"),
    ("text", "CallText"),
    ("begin", "Begin"),
    ("commit", "Commit"),
    ("rollback", "Rollback"),
];

/// Returns the name an operation of kind `kind` is observed as.
pub(crate) fn observed_as(kind: &str) -> Option<&'static str> {
    OBSERVED.iter().find(|(k, _)| *k == kind).map(|(_, o)| *o)
}

/// Returns the directory of each trace under `dir`, in name order.
pub(crate) fn traces(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        if d.join("trace.json").is_file() {
            out.push(d);
            continue;
        }
        for e in fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
            let p = e.map_err(|e| format!("{}: {e}", d.display()))?.path();
            if p.is_dir() {
                pending.push(p);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Returns the JSON file at `path`.
pub(crate) fn read(path: &Path) -> Result<Json, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    json::parsed(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Returns the trace at `dir`, refusing one whose format or version this reader does not take.
pub(crate) fn trace(dir: &Path) -> Result<Json, String> {
    let t = read(&dir.join("trace.json"))?;
    if t["format"] != "adtb-trace" || t["version"].as_u64() != Some(super::VERSION) {
        return Err(format!(
            "{}: trace format {} version {}, not adtb-trace version {}",
            dir.display(),
            t["format"],
            t["version"],
            super::VERSION
        ));
    }
    Ok(t)
}

/// Compare `observed-LANG.json` of each trace under `dir` with the trace. Returns the counts it
/// prints and each problem: a trace with no observed file or that differs at lines other than those
/// listed, and with every trace compared, a message of the parity table no observed file sent.
pub(crate) fn compare(dir: &Path, lang: &str) -> Result<(String, Vec<String>), String> {
    let edition = adtb::edition_descriptor(adtb::EDITIONS[0], 1)?;
    let error = json::descriptor(&edition)?.error;
    let mut problems = Vec::new();
    let (mut ops, mut passed) = (0, 0);
    let mut sent: BTreeSet<Message> = BTreeSet::new();
    let all = traces(dir)?;
    for at in &all {
        let t = trace(at)?;
        let case = t["case"].as_str().unwrap_or_default();
        let observed = match read(&at.join(format!("observed-{lang}.json"))) {
            Ok(o) => o,
            Err(e) => {
                problems.push(format!("{case}: no observed file: {e}"));
                continue;
            }
        };
        for m in observed["messages"].as_array().into_iter().flatten() {
            sent.extend(
                Message::ALL
                    .into_iter()
                    .find(|x| Some(x.name()) == m.as_str()),
            );
        }
        let (process, replay) = match runs(&t, &observed) {
            Ok(runs) => runs,
            Err(e) => {
                problems.push(format!("{case}: {e}"));
                continue;
            }
        };
        let mut tally = compared(&process, &replay);
        ops += tally.compared;
        tally.differences.extend(decoded(&t, &observed, &error));
        let cut = t["cut"]["line"].as_u64().map(|l| l as usize);
        let (want, varying) = listed_before(case, cut).map_err(str::to_owned)?;
        let got: Vec<_> = (tally.differences.into_iter())
            .filter(|d| !varying.contains(&d.0))
            .collect();
        if want == got.iter().map(|d| d.0).collect::<BTreeSet<_>>() {
            passed += 1;
        } else {
            problems.push(format!(
                "{case}: the differences are not those listed: listed at lines {want:?}, found {got:?}"
            ));
        }
    }
    let mut out = format!(
        "compare {lang}: {passed} of {} traces pass, {ops} operations compared\n",
        all.len()
    );
    let shown: Vec<String> = (Message::ALL.iter())
        .map(|m| {
            format!(
                "{} {}",
                m.name(),
                if sent.contains(m) { "sent" } else { "unsent" }
            )
        })
        .collect();
    writeln!(out, "compare {lang}: messages: {}", shown.join(", ")).expect("a string takes text");
    for m in Message::ALL.iter().filter(|m| !sent.contains(m)) {
        problems.push(format!(
            "compare {lang}: no observed file sends {}",
            m.name()
        ));
    }
    if all.is_empty() {
        problems.push(format!("compare {lang}: {} holds no trace", dir.display()));
    }
    Ok((out, problems))
}

/// Returns the run in process trace `t` states and the run `observed` states.
fn runs(t: &Json, observed: &Json) -> Result<(Run, Run), String> {
    let mut process = Run::default();
    for op in t["ops"].as_array().ok_or("the trace holds no ops")? {
        let Some(expected) = op.get("expected") else {
            continue;
        };
        process.observed.push(observation(op, expected)?);
    }
    let mut replay = Run::default();
    for o in observed["ops"]
        .as_array()
        .ok_or("the observed file holds no ops")?
    {
        replay.observed.push(observation(o, &o["outcome"])?);
    }
    Ok((process, replay))
}

fn observation(op: &Json, outcome: &Json) -> Result<Observed, String> {
    let line = op["line"].as_u64().ok_or("an operation has no line")? as usize;
    let name = (op["op"].as_str())
        .and_then(observed_as)
        .ok_or_else(|| format!("an operation of no kind a trace observes: {}", op["op"]))?;
    Ok(Observed {
        line,
        op: name,
        outcome: outcome_of(outcome)?,
    })
}

/// Returns each difference between what the replay rendered and decoded and what its bytes are:
/// a row's value JSON, an error's class and reason, and a call's arguments as sent.
fn decoded(t: &Json, observed: &Json, error: &Type) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let traced: BTreeMap<u64, &Json> = (t["ops"].as_array().into_iter().flatten())
        .filter(|op| op.get("expected").is_some())
        .enumerate()
        .map(|(i, op)| (i as u64, op))
        .collect();
    for (i, o) in observed["ops"].as_array().into_iter().flatten().enumerate() {
        let line = o["line"].as_u64().unwrap_or_default() as usize;
        let mut differ = |what: String| out.push((line, format!("{}: {what}", o["op"])));
        let outcome = &o["outcome"];
        if let Some(f) = outcome.get("failed") {
            let names = f["value"]
                .as_str()
                .and_then(unhex)
                .and_then(|v| error_names(error, &v));
            let got = (f["class"].as_str(), f["reason"].as_str());
            if names
                .as_ref()
                .map(|(c, r)| (Some(c.as_str()), Some(r.as_str())))
                != Some(got)
            {
                differ(format!("the error is named {got:?}, its value {names:?}"));
            }
        }
        for item in outcome["done"]["items"].as_array().into_iter().flatten() {
            let hexed = |k: &str| item[k].as_str().and_then(unhex);
            let ty = hexed("type")
                .or_else(|| hexed("result_type"))
                .and_then(|b| described(&b));
            for row in item["rows"].as_array().into_iter().flatten() {
                let bytes = row["bytes"].as_str().and_then(unhex);
                let want = ty
                    .as_ref()
                    .zip(bytes)
                    .and_then(|(ty, b)| json::value(ty, &values(&[ty], &b)?.pop()?));
                if want.as_ref() != Some(&row["value"]) {
                    differ(format!(
                        "a row's value reads {}, its bytes {want:?}",
                        row["value"]
                    ));
                }
            }
        }
        let sent = traced.get(&(i as u64)).filter(|op| op["op"] == "call");
        if let Some(op) = sent
            && o["args"] != op["args"]
        {
            differ(format!(
                "the arguments sent are {}, not {}",
                o["args"], op["args"]
            ));
        }
    }
    out
}

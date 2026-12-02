use std::fmt::Write as _;

use crate::runtime::{Op, Runtime};
use crate::storage::digest::{sealed, unsealed};

use super::{Fs, Io, inside};

const PROOF_LINE: &str = "adtb proof";

/// The file recording a test restore's result.
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub const PROOF: &str = "proof";
/// The stem of the private directory a test restore rebuilds the database in.
const SCRATCH: &str = "scratch";

/// What a test restore of a backup found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proved {
    Proven,
    Failed(Vec<String>),
    /// Nothing was found wrong and nothing shown right, for want of a host function.
    Unproven {
        function: String,
    },
}

/// Record `proved` of the manifest named `hash` in the proof file beside it, whole. The last writer
/// wins.
pub fn write_proof<R: Runtime>(rt: &R, source: &str, hash: &str, proved: &Proved) -> Io<()> {
    let mut fs = Fs::new(rt.clone());
    let mut body = format!("{PROOF_LINE}\nmanifest {hash}\n");
    match proved {
        Proved::Proven => body.push_str("result proven\n"),
        Proved::Unproven { function } => {
            writeln!(body, "result unproven {function}").expect("a string takes any text");
        }
        Proved::Failed(findings) => {
            body.push_str("result failed\n");
            for f in findings {
                writeln!(body, "finding {}", f.replace('\n', " "))
                    .expect("a string takes any text");
            }
        }
    }
    let proof = inside(source, PROOF);
    let (aside, file) = fs.aside_file(&proof)?;
    let op = Op::Rename {
        from: aside.clone(),
        to: proof.clone(),
        replace: true,
    };
    let done = fs.write_text(&aside, file, &sealed(body)).and_then(|()| {
        fs.run(&proof, op)?;
        fs.sync_dir(source)
    });
    if done.is_err() {
        fs.discard(&aside).ok();
    }
    done
}

/// Remove the proof file of the backup at `source`, which a damaged part has refuted.
pub fn withdraw_proof<R: Runtime>(rt: &R, source: &str) -> Io<()> {
    let mut fs = Fs::new(rt.clone());
    fs.remove(&inside(source, PROOF))?;
    fs.sync_dir(source)
}

/// Returns what the proof file of the manifest named `hash` records, `None` when no whole proof
/// file names it.
pub fn read_proof<R: Runtime>(rt: &R, source: &str, hash: &str) -> Io<Option<Proved>> {
    let mut fs = Fs::new(rt.clone());
    let Some(text) = fs.read_text(&inside(source, PROOF))? else {
        return Ok(None);
    };
    Ok(parse_proof(&text, hash))
}

fn parse_proof(text: &str, hash: &str) -> Option<Proved> {
    let lines = unsealed(text)?;
    let mut lines = lines.lines();
    if lines.next() != Some(PROOF_LINE) || lines.next()?.strip_prefix("manifest ")? != hash {
        return None;
    }
    let result = lines.next()?.strip_prefix("result ")?;
    if result == "proven" {
        return Some(Proved::Proven);
    }
    if let Some(function) = result.strip_prefix("unproven ") {
        return Some(Proved::Unproven {
            function: function.to_owned(),
        });
    }
    let findings = lines
        .filter_map(|l| l.strip_prefix("finding "))
        .map(str::to_owned);
    Some(Proved::Failed(findings.collect()))
}

/// Create a private scratch directory in the backup at `source`, and return its path.
pub fn make_scratch<R: Runtime>(rt: &R, source: &str) -> Io<String> {
    Fs::new(rt.clone()).aside_dir(&inside(source, SCRATCH))
}

/// Returns the path of the database a test restore rebuilds in the scratch directory `scratch`.
pub fn scratch_file(scratch: &str) -> String {
    inside(scratch, "restored.adt")
}

/// Remove the scratch directory `scratch` and the database in it.
pub fn remove_scratch<R: Runtime>(rt: &R, scratch: &str) -> Io<()> {
    Fs::new(rt.clone()).discard(scratch)
}

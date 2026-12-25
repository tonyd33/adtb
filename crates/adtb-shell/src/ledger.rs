//! The ledger tools: `adtb ledger digest` and `adtb ledger verify`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use adtb::{CallOptions, Log, OpenOptions, Value, VerifyFileError};
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub(crate) enum Tool {
    /// Export the head digest of the ledger of the database FILE, record the export in
    /// `catalog::audit`, and print the block number, its last commit position and its hash.
    Digest {
        #[arg(value_name = "FILE", help = "the database file")]
        file: PathBuf,
    },
    /// Recompute the ledger of the database FILE, with its audit archives, and compare it with
    /// the head digest DIGEST holds, a line `adtb ledger digest` printed. Print each finding, then
    /// how many rows the digest does not vouch for, which leaves the exit status as it is.
    /// It only reads FILE, and refuses one that needs recovery.
    Verify {
        #[arg(value_name = "FILE", help = "the database file")]
        file: PathBuf,
        #[arg(long, value_name = "DIGEST", help = "a file holding the digest's line")]
        digest: PathBuf,
        #[arg(
            long = "archive",
            value_name = "ARCHIVE",
            help = "an archive `adtb audit archive` wrote, each of them or none"
        )]
        archives: Vec<PathBuf>,
    },
}

/// Run `tool`. Returns whether it succeeded, or why it could not run.
pub(crate) fn run(tool: &Tool) -> Result<bool, String> {
    match tool {
        Tool::Digest { file } => digest(file),
        Tool::Verify {
            file,
            digest,
            archives,
        } => verify(file, digest, archives),
    }
}

/// A head digest: a block's number, its last commit position and its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) block: u64,
    pub(crate) epoch: u64,
    pub(crate) lsn: u64,
    pub(crate) hash: [u8; 32],
}

impl Head {
    /// Returns the digest `bytes` hold: the block number, the last position's epoch and LSN, each
    /// as eight little-endian bytes, then the block hash; `None` when they hold none.
    fn read(bytes: &[u8]) -> Option<Head> {
        let (ints, hash) = bytes.split_at_checked(24)?;
        let (&[block, epoch, lsn], []) = ints.as_chunks::<8>() else {
            return None;
        };
        Some(Head {
            block: u64::from_le_bytes(block),
            epoch: u64::from_le_bytes(epoch),
            lsn: u64::from_le_bytes(lsn),
            hash: hash.try_into().ok()?,
        })
    }

    /// Returns the digest `line` states as [`Head::line`] writes it, `None` when it does not.
    fn parse(line: &str) -> Option<Head> {
        let words: Vec<&str> = line.split(' ').collect();
        let ["block", block, "", "position", at, "", hash] = words.as_slice() else {
            return None;
        };
        let (epoch, lsn) = at.split_once('/')?;
        if hash.len() != 64 || !hash.is_ascii() {
            return None;
        }
        let mut bytes = [0; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Head {
            block: block.parse().ok()?,
            epoch: epoch.parse().ok()?,
            lsn: lsn.parse().ok()?,
            hash: bytes,
        })
    }

    /// Returns the block number, the epoch and the LSN, each as eight little-endian bytes, then
    /// the hash.
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for n in [self.block, self.epoch, self.lsn] {
            out.extend(n.to_le_bytes());
        }
        out.extend(self.hash);
        out
    }

    /// Returns its line: `block N  position EPOCH/LSN  HASH`, the hash in lowercase hex.
    pub(crate) fn line(&self) -> String {
        let hash: String = self.hash.iter().map(|b| format!("{b:02x}")).collect();
        format!(
            "block {}  position {}/{}  {hash}",
            self.block, self.epoch, self.lsn
        )
    }
}

/// Run `ledger digest` on the database `file` and print the digest's line, or its refusal on
/// stderr. Returns whether it was not refused, or why it could not run.
fn digest(file: &Path) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    let db = adtb::open(file, &Log::default(), &OpenOptions::default()).map_err(|e| failed(&e))?;
    let mut done = match db.query_text("ledger digest", &[], &CallOptions::default()) {
        Ok(done) => done,
        Err(refused) => {
            db.close().map_err(|e| failed(&e))?;
            writeln!(io::stderr(), "{refused}").map_err(|e| failed(&e))?;
            return Ok(false);
        }
    };
    let row = (|| {
        let rows = done.items.pop().ok_or_else(|| failed(&"no result"))?;
        let rows: Vec<Value> = rows.collect::<Result<_, _>>().map_err(|e| failed(&e))?;
        match rows.as_slice() {
            [Value::Record(fields)] => match fields.as_ref() {
                [Value::Bytes(bytes)] => Head::read(bytes).ok_or_else(|| failed(&"no digest")),
                _ => Err(failed(&"the result is no `{ digest: Bytes }`")),
            },
            _ => Err(failed(&"the result is no one row")),
        }
    })();
    let closed = db.close().map_err(|e| failed(&e));
    let head = row?;
    closed?;
    writeln!(io::stdout(), "{}", head.line()).map_err(|e| failed(&e))?;
    Ok(true)
}

/// Run `ledger verify` on the database `file` against the digest the file `digest` holds, with
/// the archives at `archives`, writing nothing to the database, and print each finding, then how
/// many rows the digest does not vouch for when there are any. Returns whether it found nothing, or
/// why it could not run.
fn verify(file: &Path, digest: &Path, archives: &[PathBuf]) -> Result<bool, String> {
    let read =
        |path: &Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let stated = read(digest)?;
    let line = stated.strip_suffix('\n').unwrap_or(&stated);
    let head = Head::parse(line).ok_or_else(|| {
        format!(
            "{}: it holds no line `block N  position EPOCH/LSN  HASH`",
            digest.display()
        )
    })?;
    let texts = archives
        .iter()
        .map(|a| read(a))
        .collect::<Result<Vec<_>, _>>()?;
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    let found = adtb::verify_ledger_file(file, &head.bytes(), &texts).map_err(|e| match e {
        VerifyFileError::Unrecovered => {
            let hint = format!("run `adtb {} -c 1` to recover it", file.display());
            failed(&format!(
                "the file needs recovery, which writes it; {hint}, then verify again"
            ))
        }
        e => failed(&e),
    })?;
    let mut out = io::stdout();
    for line in &found.findings {
        writeln!(out, "{line}").map_err(|e| failed(&e))?;
    }
    if found.unvouched > 0 {
        let (what, state) = match found.unvouched {
            1 => ("1 row lies in an entry".to_owned(), "it states"),
            n => (format!("{n} rows lie in entries"), "they state"),
        };
        let line = format!(
            "{what} past block {}, the digest's: the digest does not vouch for what {state}",
            head.block
        );
        writeln!(out, "{line}").map_err(|e| failed(&e))?;
    }
    Ok(found.findings.is_empty())
}

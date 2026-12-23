//! The ledger tools: `adtb ledger digest`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use adtb::{CallOptions, Log, OpenOptions, Value};
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub(crate) enum Tool {
    /// Export the head digest of the ledger of the database FILE, record the export in
    /// `catalog::audit`, and print the block number, its last commit position and its hash.
    Digest {
        #[arg(value_name = "FILE", help = "the database file")]
        file: PathBuf,
    },
}

/// Run `tool`. Returns whether it succeeded, or why it could not run.
pub(crate) fn run(tool: &Tool) -> Result<bool, String> {
    match tool {
        Tool::Digest { file } => digest(file),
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

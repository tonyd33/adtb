//! Write the descriptor of a bundle, checked over a migration log, or of an edition alone.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The arguments of `adtb describe`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(
        long,
        value_name = "DIR",
        requires = "bundle",
        required_unless_present = "edition",
        help = "the directory holding the log, its `.adt` files in file name order"
    )]
    log: Option<PathBuf>,
    #[arg(value_name = "BUNDLE", help = "the bundle file")]
    bundle: Option<PathBuf>,
    #[arg(
        long,
        value_name = "EDITION",
        conflicts_with_all = ["log", "bundle"],
        help = "describe this edition alone"
    )]
    edition: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help = "the descriptor format version, else the newest"
    )]
    format: Option<u32>,
    #[arg(long, value_name = "FILE", help = "write to FILE, else to stdout")]
    out: Option<PathBuf>,
}

/// Write the descriptor `args` asks for. Returns true, or why it wrote nothing.
pub(crate) fn described(args: &Args) -> Result<bool, String> {
    let newest = adtb::DESCRIPTOR_FORMATS[adtb::DESCRIPTOR_FORMATS.len() - 1];
    let format = args.format.unwrap_or(newest);
    let text = match (&args.log, &args.bundle, &args.edition) {
        (Some(log), Some(bundle), None) => {
            let log = read_log(log)?;
            let log: Vec<&str> = log.iter().map(String::as_str).collect();
            let text = std::fs::read_to_string(bundle)
                .map_err(|e| format!("{}: {e}", bundle.display()))?;
            let described = adtb::bundle_descriptor(&log, &text, format)
                .and_then(|d| pinned_as_logged(&log, &text).map(|()| d));
            described.map_err(|e| format!("{}: {e}", bundle.display()))?
        }
        (None, None, Some(edition)) => adtb::edition_descriptor(edition, format)?,
        _ => return Err("describe takes --log DIR BUNDLE or --edition EDITION".to_owned()),
    };
    match &args.out {
        Some(path) => std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?,
        None => std::io::stdout()
            .write_all(text.as_bytes())
            .map_err(|e| format!("stdout: {e}"))?,
    }
    Ok(true)
}

/// Check that the hash the bundle file `bundle` pins its version with is the hash `log` gives
/// that version.
fn pinned_as_logged(log: &[&str], bundle: &str) -> Result<(), String> {
    let parsed = adtb_lang::parse::parse_bundle(bundle, adtb_lang::parse::Options::default());
    let Ok(file) = parsed.ok() else {
        return Err("the bundle does not parse".to_owned());
    };
    let pins = &file.header.pins;
    let at = usize::try_from(pins.number)
        .unwrap_or(usize::MAX)
        .min(log.len());
    let source = adtb_lang::signature::replay(log[..at].iter().copied())
        .map_err(|_| format!("the log does not replay to version {}", pins.number))?;
    let hash: String = adtb::version_hash(&source)
        .map_err(|_| format!("the log's version {} has no hash", pins.number))?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let stated = pins
        .hash
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if stated == hash {
        return Ok(());
    }
    Err(format!(
        "the bundle pins version {} with hash {stated}, and the log gives {hash}",
        pins.number
    ))
}

/// Returns the text of each `.adt` file of `dir`, in file name order.
fn read_log(dir: &Path) -> Result<Vec<String>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut paths: Vec<PathBuf> = Vec::new();
    for e in std::fs::read_dir(dir).map_err(failed)? {
        let p = e.map_err(failed)?.path();
        if p.extension().is_some_and(|x| x == "adt") {
            paths.push(p);
        }
    }
    paths.sort();
    (paths.iter())
        .map(|p| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display())))
        .collect()
}

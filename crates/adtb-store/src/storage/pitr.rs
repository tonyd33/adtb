//! Restores to a point past a backup's end: the archive's segments of the backup's epoch extend
//! the backup's log, and the restored log is cut after the last commit the point covers.

use std::collections::BTreeMap;

use crate::runtime::Runtime;

use super::archive::{epoch_dir, life_before, published, runs};
use super::backup::{
    BackupError, Fs, IO_CHUNK, Io, LOG, Manifest, ids_of, inside, open_segments, read_failed,
};
use super::block::{LogImage, LogProblem, LogSource, Mode, Slot, batch_at, scan};
use super::digest::hex;
use super::log::{FileSource, parse_segment, segment_name};
use super::record::Record;
use super::{Life, Lsn, Position};

/// The state a restore yields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// The latest state the backup and the archive reach.
    Latest,
    /// Every commit whose record is at or before the position.
    Position(Position),
    /// Every commit recorded at or before the instant, in nanoseconds since the Unix epoch, up to
    /// the first recorded after it.
    Time(u64),
    /// Every commit before the one whose migration brought the database to the schema version.
    Before(u64),
}

/// Where a restored log ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reached {
    pub end: Position,
    /// Where the cut ended the last life of the restored log.
    pub(super) ended: Lsn,
    /// The wall instant of the last commit past the backup's end, else that the backup's copy
    /// ended, in nanoseconds since the Unix epoch.
    pub at: u64,
}

/// The log a restore writes: where it ends, and the blocks of the batch it cuts short.
struct Cut {
    end: Lsn,
    life: Life,
    ended: Lsn,
    at: u64,
    batch: Option<(Lsn, Vec<u8>)>,
}

fn damaged() -> BackupError {
    BackupError::Damaged {
        part: LOG.to_owned(),
    }
}

/// Extend the restored log `log_dir` of the backup by one run of the archive at `archive`, when
/// given, and cut it at `to`. Take the last run that holds the last byte of the backup's log and
/// reaches `to`, or, when none holds it, the last that ends where its segment begins.
///
/// Postconditions:
/// - Each copied segment matched the hash its name states, and the run every byte the backup's log
///   holds of its segments.
/// - A run that is damaged or does not reach `to` is passed over. When no other serves, the restore
///   fails naming the damaged file or missing segment, else as unreachable, and as uncovered when
///   no run covers the backup.
/// - The latest state fails as superseded when a later run holds a segment.
/// - When two runs hold the backup's last byte and go on in different histories below `to`, the
///   restore fails as forked.
pub(super) fn replay<R: Runtime>(
    fs: &mut Fs<R>,
    archive: Option<&str>,
    m: &Manifest,
    log_dir: &str,
    to: Point,
) -> Io<Reached> {
    let Some(dest) = archive else {
        return cut(fs, m, log_dir, to, false);
    };
    let runs = runs(fs, &epoch_dir(dest, &m.header.file_id, m.end.epoch))?;
    let byte = m.end.lsn.get() - 1;
    let last = byte - byte % m.header.segment_size;
    let mut failed = BackupError::Uncovered {
        archive: dest.to_owned(),
        end: m.end,
    };
    refuse_forked(fs, &runs, m, to)?;
    for holds in [true, false] {
        let mut later = false;
        for dir in runs.iter().rev() {
            let mut serve = || {
                let held = published(fs, dir)?;
                let copied = if held.range(last..).next().is_some() == holds {
                    extend_from(fs, dir, &held, m, log_dir)?
                } else {
                    None
                };
                let reached = copied.map(|n| cut(fs, m, log_dir, to, n > 0));
                Ok((reached.transpose()?, held.is_empty()))
            };
            match serve() {
                Ok((Some(Reached { end, .. }), _)) if later && to == Point::Latest => {
                    return Err(BackupError::Superseded { end });
                }
                Ok((Some(reached), _)) => return Ok(reached),
                Ok((None, empty)) => later |= !empty,
                Err(
                    e @ (BackupError::Damaged { .. }
                    | BackupError::OtherLife(_)
                    | BackupError::Unreachable { .. }),
                ) => {
                    if !matches!(failed, BackupError::Damaged { .. }) {
                        failed = e;
                    }
                    later = true;
                    clear_after(fs, log_dir, m.header.segment_size, m.end.lsn)?;
                }
                Err(e) => return Err(e),
            }
        }
        // A run that failed held more of the log than one that only reaches the segment does.
        if !matches!(failed, BackupError::Uncovered { .. }) {
            break;
        }
    }
    Err(failed)
}

/// Fail with [`BackupError::Forked`] when two of `runs` hold the last block of the log of the backup
/// and other bytes of a segment from there on, unless `to` names a position before that segment.
fn refuse_forked<R: Runtime>(fs: &mut Fs<R>, runs: &[String], m: &Manifest, to: Point) -> Io<()> {
    let (segment, block) = (m.header.segment_size, m.header.log_block as usize);
    let byte = m.end.lsn.get() - 1;
    let last = byte - byte % segment;
    let mut past: BTreeMap<u64, (String, &String)> = BTreeMap::new();
    for dir in runs {
        let mut held = match published(fs, dir) {
            Ok(mut held) => held.split_off(&last),
            Err(BackupError::Damaged { .. }) => continue,
            Err(e) => return Err(e),
        };
        if let Point::Position(p) = to {
            held.retain(|&base, _| base <= p.lsn.get());
        }
        let Some(hash) = held.get(&last) else {
            continue;
        };
        let path = format!("{dir}/{}-{hash}", segment_name(last));
        let own = Some((m.end.life, m.end.lsn));
        if life_before(fs, &path, last, m.end.lsn.get(), block)? != own {
            continue;
        }
        for (base, hash) in held {
            let (first, other) = past.entry(base).or_insert_with(|| (hash.clone(), dir));
            if *first != hash {
                let runs = [other.clone(), dir.clone()];
                return Err(BackupError::Forked { runs });
            }
        }
    }
    Ok(())
}

/// Copy the segments `held` of the run at `dir` to the restored log `log_dir`, from the one holding
/// the backup's end. Returns how many, or `None`, having changed no byte of the backup's log, when
/// the run does not cover the backup: it starts past the segment holding the backup's end, ends
/// before that segment, or holds other bytes of the backup's log. Fail as damaged naming a segment
/// missing from a run that starts no later than the backup's end, while it holds a later one.
fn extend_from<R: Runtime>(
    fs: &mut Fs<R>,
    dir: &str,
    held: &BTreeMap<u64, String>,
    m: &Manifest,
    log_dir: &str,
) -> Io<Option<usize>> {
    let segment = m.header.segment_size;
    let end = m.end.lsn.get();
    let last = end - end % segment;
    let Some(&first) = held.keys().next().filter(|&&first| first < end) else {
        return Ok(None);
    };
    let expected = (first..).step_by(segment as usize);
    if let Some((missing, _)) = expected.zip(held.keys()).find(|(at, base)| at != *base) {
        return Err(BackupError::Damaged {
            part: inside(dir, &segment_name(missing)),
        });
    }
    if first + segment * (held.len() as u64) < last {
        return Ok(None);
    }
    let start = m.start.lsn.get();
    let mut copied = 0;
    for (&base, hash) in held.range(start - start % segment..) {
        let name = segment_name(base);
        let (path, to) = (format!("{dir}/{name}-{hash}"), inside(log_dir, &name));
        if !copy_archived(fs, &path, hash, &to, segment, end.saturating_sub(base))? {
            return Ok(None);
        }
        copied += usize::from(base >= last);
    }
    Ok(Some(copied))
}

/// Copy the archived segment `from` named by `hash` to `to`. Returns false, having changed none of
/// the first `prefix` bytes of `to`, when they differ from the segment's.
fn copy_archived<R: Runtime>(
    fs: &mut Fs<R>,
    from: &str,
    hash: &str,
    to: &str,
    segment: u64,
    prefix: u64,
) -> Io<bool> {
    let refused = || BackupError::Damaged {
        part: from.to_owned(),
    };
    let (source, len) = fs.open(from, false)?;
    fs.closing(&source, |fs| {
        if len != segment {
            return Err(refused());
        }
        let (target, _) = fs.open(to, true)?;
        fs.closing(&target, |fs| {
            let mut sum = blake3::Hasher::new();
            let (mut at, mut same) = (0, true);
            while at < len {
                let n = IO_CHUNK.min(len - at);
                let bytes = fs.read(&source, at, n as usize)?;
                sum.update(&bytes);
                if same && at < prefix {
                    let k = (prefix - at).min(n) as usize;
                    same = fs.read(&target, at, n as usize)?[..k] == bytes[..k];
                }
                if same {
                    fs.write(&target, at, &bytes)?;
                }
                at += n;
            }
            if hex(sum.finalize().as_bytes()) != hash {
                return Err(refused());
            }
            fs.sync(&target)?;
            Ok(same)
        })
    })
}

/// Cut the restored log in `log_dir` after the last commit `to` covers, no earlier than the
/// backup's end. When `extended`, zero what follows the cut in its segment and remove the
/// segments after it.
///
/// Fail with [`BackupError::Unreachable`] when the log cannot show the state `to` names: a
/// position of another epoch, before the backup's end or past the log, an instant before the
/// backup's end or with no commit recorded after it, or a schema version no commit past the
/// backup's end migrated to.
fn cut<R: Runtime>(
    fs: &mut Fs<R>,
    m: &Manifest,
    log_dir: &str,
    to: Point,
    extended: bool,
) -> Io<Reached> {
    if !extended && to == Point::Latest {
        return Ok(Reached {
            end: m.end,
            ended: m.end.lsn,
            at: ended_at(m),
        });
    }
    let mut files = BTreeMap::new();
    let mut out = open_segments(fs, log_dir, &mut files).and_then(|()| {
        let mut img = FileSource::image(
            fs.fork(),
            m.header.log_block as usize,
            m.header.segment_size,
            m.header.file_id,
            m.header.page_size as usize,
            ids_of(&files),
        );
        chosen(&mut img, m, to)
    });
    for (file, _) in files.into_values() {
        let closed = fs.close(&file);
        out = out.and_then(|cut| closed.map(|()| cut));
    }
    let cut = out?;
    let segment = m.header.segment_size;
    if let Some((start, blocks)) = &cut.batch {
        write_log(fs, log_dir, segment, *start, blocks)?;
    }
    if extended {
        clear_after(fs, log_dir, segment, cut.end)?;
    }
    let epoch = m.end.epoch;
    Ok(Reached {
        end: Position {
            epoch,
            lsn: cut.end,
            life: cut.life,
        },
        ended: cut.ended,
        at: cut.at,
    })
}

fn chosen<S: LogSource>(img: &mut LogImage<S>, m: &Manifest, to: Point) -> Io<Cut> {
    let (end, block) = (m.end.lsn, img.block());
    let first = m.start.lsn.minus(m.start.lsn.get() % block as u64);
    if img.slot(first) == Slot::Unreadable {
        return Err(read_failed(first));
    }
    let from = img.batch_start(m.start.lsn).ok_or_else(damaged)?;
    let (mut last, mut later, mut early, mut broken) = (None, false, false, false);
    let mut held = m.end.life;
    let scanned = scan(img, from, Mode::Recovery, |batch, _| {
        if matches!(to, Point::Position(p) if batch.start() < p.lsn) {
            held = batch.life();
        }
        for record in batch.records(block) {
            let Ok((lsn, record)) = record else {
                broken = true;
                break;
            };
            let Record::Commit {
                wall_nanos,
                migrated,
                ..
            } = record
            else {
                continue;
            };
            let covered = match to {
                Point::Latest => true,
                Point::Position(p) => lsn <= p.lsn,
                Point::Time(t) => !later && wall_nanos <= t,
                Point::Before(v) => !later && migrated != Some(v),
            };
            if !covered {
                early |= lsn < end;
                later = true;
            } else if lsn >= end {
                last = Some((lsn, batch.start(), wall_nanos));
            }
        }
    });
    let mut findings = scanned.findings.iter();
    if let Some(f) = findings.find(|f| f.problem == LogProblem::Unreadable) {
        return Err(read_failed(f.lsn));
    }
    if broken || scanned.end < end {
        return Err(damaged());
    }
    let newest = Position {
        epoch: m.end.epoch,
        lsn: scanned.end,
        life: scanned.last.ok_or_else(damaged)?.1,
    };
    let unreachable = BackupError::Unreachable {
        oldest: m.end,
        newest,
    };
    let at = last.map_or_else(|| ended_at(m), |(.., at)| at);
    match to {
        Point::Latest => {
            return Ok(Cut {
                end: scanned.end,
                life: newest.life,
                ended: scanned.end,
                at,
                batch: None,
            });
        }
        Point::Position(p) if p.epoch != m.end.epoch || p.lsn < end || p.lsn > scanned.end => {
            return Err(unreachable);
        }
        Point::Position(p) if p.life != held => return Err(BackupError::OtherLife(p)),
        Point::Time(t) if early || !later || t < ended_at(m) => return Err(unreachable),
        Point::Before(_) if early || !later => return Err(unreachable),
        Point::Position(_) | Point::Time(_) | Point::Before(_) => {}
    }
    let Some((lsn, start, _)) = last else {
        return Ok(Cut {
            end,
            life: m.end.life,
            ended: end,
            at,
            batch: None,
        });
    };
    let batch = batch_at(img, start).ok_or_else(damaged)?;
    let (blocks, ended) = batch
        .cut_after(lsn, block, &img.file_id())
        .ok_or_else(damaged)?;
    Ok(Cut {
        end: start.plus(blocks.len() as u64),
        life: batch.life(),
        ended,
        at,
        batch: Some((start, blocks)),
    })
}

/// Returns the instant the backup's copy ended, in nanoseconds since the Unix epoch: every commit
/// the backup holds was recorded at or before it.
fn ended_at(m: &Manifest) -> u64 {
    u64::try_from(m.end_time).map_or(0, |micros| micros.saturating_mul(1000))
}

/// Write `blocks` to the log in `log_dir` from `start`, across its segments.
fn write_log<R: Runtime>(
    fs: &mut Fs<R>,
    log_dir: &str,
    segment: u64,
    start: Lsn,
    blocks: &[u8],
) -> Io<()> {
    let mut at = 0;
    while at < blocks.len() {
        let lsn = start.get() + at as u64;
        let base = lsn - lsn % segment;
        let n = ((base + segment - lsn) as usize).min(blocks.len() - at);
        let path = inside(log_dir, &segment_name(base));
        let (file, _) = fs.open(&path, false)?;
        fs.closing(&file, |fs| {
            fs.write(&file, lsn - base, &blocks[at..at + n])?;
            fs.sync(&file)
        })?;
        at += n;
    }
    Ok(())
}

/// Zero the log in `log_dir` from `end` to the end of its segment, and remove every segment
/// from `end` on.
fn clear_after<R: Runtime>(fs: &mut Fs<R>, log_dir: &str, segment: u64, end: Lsn) -> Io<()> {
    let base = end.get() - end.get() % segment;
    for path in fs.list(log_dir)? {
        if parse_segment(&path).is_some_and(|b| b >= end.get()) {
            fs.remove(&path)?;
        }
    }
    if base == end.get() {
        return Ok(());
    }
    let path = inside(log_dir, &segment_name(base));
    let (file, _) = fs.open(&path, false)?;
    fs.closing(&file, |fs| {
        let zeros = vec![0; IO_CHUNK as usize];
        let mut at = end.get() - base;
        while at < segment {
            let n = IO_CHUNK.min(segment - at).min(IO_CHUNK - at % IO_CHUNK);
            fs.write(&file, at, &zeros[..n as usize])?;
            at += n;
        }
        fs.sync(&file)
    })
}

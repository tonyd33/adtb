use std::collections::{BTreeMap, BTreeSet};

use adtb_testkit::Rng;
use adtb_testkit::seeds::{assert_reached, share, sweep};

use super::super::block::{
    Accepted, InMemory, LogFinding, LogImage, LogProblem, LogSource, Slot, frame,
};
use super::super::record::Record;
use super::BLOCK;
use crate::storage::{Life, Lsn};

const SEGMENT: u64 = 4 * BLOCK as u64;

const LOGS: std::ops::Range<u64> = 0..40;

/// What the second read of a block or a batch gives in place of what the first gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Again {
    Unreadable,
    /// The block with one byte flipped.
    Flipped,
    Blank,
    /// The whole batch as another of the same length, sequence number and epoch.
    Rewritten,
    /// The whole batch as another of the same sequence number and epoch, one block longer.
    Longer,
}

const BLOCKWISE: [Again; 3] = [Again::Unreadable, Again::Flipped, Again::Blank];

/// A log that gives other blocks from their second read on, `None` for one it then fails.
struct Reread {
    first: InMemory,
    then: BTreeMap<Lsn, Option<Vec<u8>>>,
    read: BTreeSet<Lsn>,
}

impl LogSource for Reread {
    fn len(&self, _: u64) -> u64 {
        1 << 32
    }

    fn bases(&self) -> Vec<u64> {
        self.first.bases()
    }

    fn block(&mut self, base: u64, at: Lsn, block: usize) -> Slot {
        let again = !self.read.insert(at);
        match self.then.get(&at).filter(|_| again) {
            Some(Some(bytes)) => Slot::Bytes(bytes.clone()),
            Some(None) => Slot::Unreadable,
            None => self.first.block(base, at, block),
        }
    }

    fn blank_run(&mut self, base: u64, at: Lsn, block: usize) -> u64 {
        self.first.blank_run(base, at, block)
    }
}

/// One batch a test wrote.
struct Written {
    start: Lsn,
    seq: u64,
    records: Vec<Record>,
    blocks: Vec<Vec<u8>>,
}

impl Written {
    fn at(&self, block: usize) -> Lsn {
        self.start.plus((block * BLOCK) as u64)
    }
}

fn commits(rng: &mut Rng, n: usize) -> Vec<Record> {
    let mut one = || Record::Commit {
        xid: rng.next_u64(),
        wall_nanos: 0,
        migrated: None,
    };
    (0..n).map(|_| one()).collect()
}

fn write(start: Lsn, seq: u64, records: Vec<Record>) -> Written {
    let mut data = Vec::new();
    for r in &records {
        r.encode(&mut data);
    }
    let framed = frame(
        start,
        seq,
        Life::from_le_bytes([1; 8]),
        &[0; 16],
        &data,
        BLOCK,
    );
    Written {
        start,
        seq,
        records,
        blocks: framed.chunks(BLOCK).map(<[u8]>::to_vec).collect(),
    }
}

/// Returns 5 to 12 batches from LSN 0, the first of more than one block and each other of 1 to 12
/// commits.
fn drawn(rng: &mut Rng) -> Vec<Written> {
    let mut log: Vec<Written> = Vec::new();
    for seq in 1..=5 + rng.next_u64() % 8 {
        let n = if seq == 1 {
            12
        } else {
            1 + rng.next_u64() % 12
        };
        let start = log.last().map_or(Lsn::MIN, |b| b.at(b.blocks.len()));
        let records = commits(rng, n as usize);
        log.push(write(start, seq, records));
    }
    log
}

/// Returns the segments holding `log` and at least a blank batch's blocks past it.
fn segments(log: &[Written]) -> InMemory {
    let blocks: Vec<&Vec<u8>> = log.iter().flat_map(|b| &b.blocks).collect();
    let bytes = (blocks.len() + 8).next_multiple_of(SEGMENT as usize / BLOCK) * BLOCK;
    let mut all: Vec<u8> = blocks.into_iter().flatten().copied().collect();
    all.resize(bytes, 0);
    let held = all.chunks(SEGMENT as usize).enumerate();
    InMemory(
        held.map(|(i, s)| (i as u64 * SEGMENT, Some(s.to_vec())))
            .collect(),
    )
}

/// The start and records of each batch a replay visits, and the finding that ends it.
type Replayed = (Vec<(Lsn, Vec<Record>)>, Option<LogFinding>);

fn replayed(log: &[Written], then: BTreeMap<Lsn, Option<Vec<u8>>>) -> Replayed {
    let source = Reread {
        first: segments(log),
        then,
        read: BTreeSet::new(),
    };
    let img = LogImage::of(source, BLOCK, SEGMENT, [0; 16], 4096);
    let mut accepted = Accepted::scan(img, Lsn::MIN).expect("the first read is whole");
    let mut visited = Vec::new();
    let ended = accepted.each_batch(|b| {
        let records = b.records(BLOCK).map(|r| r.expect("a record decodes").1);
        visited.push((b.start(), records.collect()));
    });
    (visited, ended.err())
}

/// Space: 40 drawn logs of batches over several segments; at each batch, each of its blocks
/// failing, flipped or blank when read again, and the whole batch another one of its length or
/// longer when read again.
#[test]
fn a_replay_gives_every_batch_written_or_names_the_block_that_reads_otherwise_again() {
    let (mut inner, mut far) = (0, 0);
    let mut cases: BTreeMap<Again, usize> = BTreeMap::new();
    let mut wrong = Vec::new();
    for seed in sweep(LOGS) {
        let mut rng = Rng::new(seed);
        let log = drawn(&mut rng);
        let whole: Vec<(Lsn, Vec<Record>)> =
            log.iter().map(|b| (b.start, b.records.clone())).collect();
        assert_eq!(
            (whole.clone(), None),
            replayed(&log, BTreeMap::new()),
            "seed {seed}"
        );
        for (i, batch) in log.iter().enumerate() {
            let mut check = |again: Again, block: usize, then| {
                let problem = match again {
                    Again::Unreadable => LogProblem::Unreadable,
                    _ => LogProblem::Changed,
                };
                let lsn = batch.at(block);
                let want = (whole[..i].to_vec(), Some(LogFinding { lsn, problem }));
                if want != replayed(&log, then) {
                    wrong.push((seed, i, again, block));
                }
                *cases.entry(again).or_default() += 1;
                inner += usize::from(block > 0);
                far += usize::from(lsn.get() >= SEGMENT);
            };
            for (k, bytes) in batch.blocks.iter().enumerate() {
                for again in BLOCKWISE {
                    let then = match again {
                        Again::Unreadable => None,
                        Again::Flipped => {
                            let mut flipped = bytes.clone();
                            flipped[rng.next_u64() as usize % BLOCK] ^= 1;
                            Some(flipped)
                        }
                        _ => Some(vec![0; BLOCK]),
                    };
                    check(again, k, BTreeMap::from([(batch.at(k), then)]));
                }
            }
            let mut other = |more| {
                write(
                    batch.start,
                    batch.seq,
                    commits(&mut rng, batch.records.len() + more),
                )
            };
            let long = |other: &Written| other.blocks.len() > batch.blocks.len();
            let longer = (1..).map(&mut other).find(long).expect("a longer batch");
            for (again, other) in [(Again::Rewritten, other(0)), (Again::Longer, longer)] {
                let then = (other.blocks.iter().enumerate())
                    .map(|(k, b)| (other.at(k), Some(b.clone())))
                    .collect();
                check(again, 0, then);
            }
        }
    }
    assert_eq!(Vec::<(u64, usize, Again, usize)>::new(), wrong);
    for again in [&BLOCKWISE[..], &[Again::Rewritten, Again::Longer]].concat() {
        assert_reached(&format!("{again:?}"), cases[&again], share(LOGS, 300));
    }
    assert_reached("a block inside a batch", inner, share(LOGS, 1000));
    assert_reached("a block past the first segment", far, share(LOGS, 1000));
}

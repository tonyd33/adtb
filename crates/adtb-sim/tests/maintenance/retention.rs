//! Every commit of the retention window read `at commit` and `at instant`, wherever in the log it
//! lies.

use std::time::Duration;

use adtb::Log;
use adtb_sim::{Config, Sim};
use adtb_simkit::{api, open};
use adtb_store::storage::Crc32c;
use adtb_testkit::common::sleep;
use adtb_testkit::damage::Files;
use adtb_testkit::process::finished;

const NAME: &str = "retention.adt";
const SCHEMA: &str = r"module app
add module app
add type Item = { n: I64 }
add relation items : Item key n
";

/// Returns a query of the count of items a read `at` each commit the window lists shows, one more
/// than at the commit before.
fn reads(at: &str) -> String {
    format!(
        "from c in sys::commit_times \
         select count(n for n in (at {at} {{ from i in items select i.n }}))"
    )
}

fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// Set the checksum `bytes` hold at `at`, seeded with `seed` when given.
fn reseal(bytes: &mut [u8], at: usize, seed: Option<u64>) {
    bytes[at..at + 4].fill(0);
    let start = seed.map_or_else(Crc32c::new, |s| Crc32c::new().update(&s.to_le_bytes()));
    let sum = start.update(bytes).finish();
    bytes[at..at + 4].copy_from_slice(&sum.to_le_bytes());
}

/// Replace the log of the closed file by one of a single segment that starts at the LSN `to` and
/// holds the log's last batches, from the one that is the checkpoint the file header names on.
fn move_log_end(files: &mut Files, to: u64) {
    const PAGE: usize = 8192;
    const REGION: usize = 4096;
    const BLOCK: usize = 512;
    let data = &files[NAME];
    let newest = [0, PAGE].into_iter().max_by_key(|&c| word(data, c + 16));
    let checkpoint = word(data, newest.expect("two copies") + 64);
    let size = word(data, 48);
    assert!(to.is_multiple_of(size), "a segment starts at {to}");
    let dir = format!("{NAME}-log/");
    let blocks: Vec<Vec<u8>> = (files.iter())
        .filter(|(path, _)| path.starts_with(&dir))
        .flat_map(|(_, bytes)| bytes.chunks(BLOCK).map(<[u8]>::to_vec))
        .filter(|b| word(b, 8) > 0 && word(b, 0) + BLOCK as u64 > checkpoint)
        .collect();
    let start = word(&blocks[0], 0);
    let moved = |lsn: u64| to + (lsn - start);
    assert_eq!(
        0, blocks[0][20],
        "the checkpoint's block is its batch's first"
    );
    let mut segment = Vec::new();
    for mut block in blocks {
        let lsn = moved(word(&block, 0));
        block[..8].copy_from_slice(&lsn.to_le_bytes());
        // The checkpoint of a close names its own LSN as its redo LSN.
        for at in 56..BLOCK - 8 {
            if word(&block, at) == checkpoint {
                block[at..at + 8].copy_from_slice(&moved(checkpoint).to_le_bytes());
            }
        }
        reseal(&mut block, 32, None);
        segment.extend(block);
    }
    segment.resize(size as usize, 0);
    let data = files.get_mut(NAME).expect("the data file");
    for (copy, at) in [(0, 0), (1, PAGE)] {
        let region = &mut data[at..at + REGION];
        region[64..72].copy_from_slice(&moved(checkpoint).to_le_bytes());
        reseal(region, 8, Some(copy));
    }
    files.retain(|path, _| !path.starts_with(&dir));
    files.insert(format!("{dir}{to:016x}"), segment);
}

/// Space: a log whose end lies at the start of the file and at three places up to 8 GiB, two of them
/// in the last tenth of 4 GiB. A row is inserted every 10 s, with a vacuum after each, under a
/// window of 35 s. After each vacuum a read `at commit` and a read `at instant` of every commit of
/// the window show the rows then.
#[test]
fn a_read_at_each_commit_of_the_window_shows_its_rows_wherever_the_log_ends() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    let places = [
        None,
        Some(4 * GIB - 96 * MIB),
        Some(4 * GIB),
        Some(8 * GIB - 96 * MIB),
    ];
    for to in places {
        let log = Log::new([SCHEMA]);
        let mut sim = Sim::new(1, Config::default());
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, NAME, &log, &open::options(2));
            api::results(&db, "set setting RetentionWindow = { length: 35s }");
            db.close().expect("close");
        });
        let mut files = sim.files();
        if let Some(to) = to {
            move_log_end(&mut files, to);
        }
        let mut sim = Sim::with_files(1, Config::default(), files);
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, NAME, &log, &open::options(2));
            sleep(&rt, Duration::from_secs(60));
            for n in 1..=6i64 {
                api::results(&db, &format!("insert items {{ n: {n} }}"));
                api::results(&db, "vacuum items");
                let what = format!("the log's end at {to:?}, after commit {n}");
                let window: Vec<String> = ((n - 3).max(1)..=n).map(|n| n.to_string()).collect();
                for at in ["commit c.position", "instant c.at"] {
                    let shown = api::sorted(api::results(&db, &reads(at)).remove(0));
                    assert_eq!(window, shown, "{what}: at {at}");
                }
                sleep(&rt, Duration::from_secs(10));
            }
            db.close().expect("close");
        });
    }
}

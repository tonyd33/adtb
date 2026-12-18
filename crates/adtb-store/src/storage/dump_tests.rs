use adtb_sim::{Config, Outcome, Sim};

use super::super::backup::Fs;
use super::super::backup::{BackupError, Envelope, MANIFEST, inside};
use super::super::digest::hex;
use super::super::{Lsn, Position};
use super::{DumpReader, STRIDE, read_dump, write_dump};
use std::io::Read as _;

fn envelope() -> Envelope {
    Envelope {
        release: "r".to_owned(),
        edition: "e".to_owned(),
        schema_version: 1,
        schema_hash: "h".to_owned(),
        catalog_version: 1,
    }
}

const AT: Position = Position {
    epoch: 1,
    lsn: Lsn(0),
};

#[test]
fn an_entry_changed_past_the_stride_read_is_refused_naming_it_when_the_rest_is_checked() {
    let mut sim = Sim::new(0, Config::default());
    let outcome = sim.run(|rt| {
        let bytes: Vec<u8> = (0..3 * STRIDE).map(|i| (i % 251) as u8).collect();
        let entries = [("data/x".to_owned(), bytes)];
        write_dump(&rt, (None, "d"), envelope(), AT, &entries, None).unwrap();
        let mut dump = DumpReader::open(&rt, "d", None).unwrap();
        let mut fs = Fs::new(rt);
        let path = inside("d", "data/x");
        let Ok((file, _)) = fs.open_file(&path, false) else {
            panic!("the entry opens");
        };
        let changed = vec![7; STRIDE];
        fs.write(&path, file, 2 * STRIDE as u64, &changed).unwrap();
        fs.close(&path, file).unwrap();
        let mut entry = dump.entry("data/x").unwrap();
        let mut first = vec![0; STRIDE];
        entry.read_exact(&mut first).unwrap();
        let damaged = BackupError::Damaged {
            part: "data/x".to_owned(),
        };
        assert_eq!(Err(damaged), entry.rest_checked());
    });
    assert_eq!(Outcome::Finished, outcome);
}

#[test]
fn an_empty_entry_whose_hash_differs_from_its_manifest_is_refused_naming_it() {
    let mut sim = Sim::new(0, Config::default());
    let outcome = sim.run(|rt| {
        let entries = [("empty".to_owned(), Vec::new())];
        let mut manifest = write_dump(&rt, (None, "d"), envelope(), AT, &entries, None).unwrap();
        manifest.parts[0].hash = hex(blake3::hash(b"other").as_bytes());
        let mut fs = Fs::new(rt.clone());
        let path = inside("d", MANIFEST);
        let Ok((file, _)) = fs.open_file(&path, false) else {
            panic!("the manifest opens");
        };
        fs.write_text(&path, file, &manifest.text()).unwrap();
        let damaged = BackupError::Damaged {
            part: "empty".to_owned(),
        };
        assert_eq!(Err(damaged), read_dump(&rt, "d", None).map(drop));
    });
    assert_eq!(Outcome::Finished, outcome);
}

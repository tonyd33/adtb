use adtb_sim::{Config, Outcome, Sim};

use super::super::backup::Fs;
use super::super::backup::{BackupError, Envelope, MANIFEST, inside};
use super::super::digest::hex;
use super::super::{Lsn, Position};
use super::{read_dump, write_dump};

#[test]
fn an_empty_entry_whose_hash_differs_from_its_manifest_is_refused_naming_it() {
    let mut sim = Sim::new(0, Config::default());
    let outcome = sim.run(|rt| {
        let envelope = Envelope {
            release: "r".to_owned(),
            edition: "e".to_owned(),
            schema_version: 1,
            schema_hash: "h".to_owned(),
            catalog_version: 1,
        };
        let at = Position {
            epoch: 1,
            lsn: Lsn(0),
        };
        let entries = [("empty".to_owned(), Vec::new())];
        let mut manifest = write_dump(&rt, (None, "d"), envelope, at, &entries, None).unwrap();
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

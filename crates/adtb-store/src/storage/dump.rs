//! Logical dumps: a directory of entries, each listed with its length and BLAKE3 hash in a
//! manifest written last, built aside and published by rename; and the publishing of a database
//! a restore built aside.

use std::collections::BTreeMap;

use crate::runtime::{IoError, Runtime};

use super::backup::{
    BackupError, Envelope, FIRST_LINE, Fs, Io, KIND as BACKUP, MANIFEST, MAX_EPOCH, Opened, Part,
    final_name, inside, io_error, make_parent, name_taken, occupied, publish_restored,
};
use super::create::parent;
use super::digest::{hex, sealed, unhex, unhex_all, unsealed};
use super::driver::Failed;
use super::dump_crypt::{DumpKey, Kdf, Opener, Passphrase, SALT, Sealer};
use super::header::REGION;
use super::{Life, Lsn, NoPosition, Position};

#[cfg(test)]
#[path = "tests/dump.rs"]
mod tests;

/// The layout of a dump directory this engine reads and writes.
pub(super) const DUMP_FORMAT: u32 = 2;
const KIND: &str = "dump";
/// The only form of the rows of `data/` this engine writes and reads.
const DATA_FORM: &str = "arrow";
/// The directories of a dump that hold entries.
const DIRS: [&str; 2] = ["data", "bundles"];
const ENCRYPTED: &str = "encrypted 1";

/// What a dump holds and the snapshot it was read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpManifest {
    pub envelope: Envelope,
    pub snapshot: Position,
    /// Each entry, its `len` the bytes before the zeros that pad its file to a whole region.
    pub parts: Vec<Part>,
    /// The parameters and salt the key of an encrypted dump is derived under.
    pub sealing: Option<(Kdf, [u8; SALT])>,
}

/// Returns the associated data of the sealed part of a manifest whose clear part is `clear`.
fn manifest_ad(clear: &str) -> Vec<u8> {
    format!("{MANIFEST}\n{clear}").into_bytes()
}

impl std::str::FromStr for Position {
    type Err = NoPosition;

    fn from_str(text: &str) -> Result<Position, NoPosition> {
        let part = |n: &str| (n.parse().map(i64::cast_unsigned)).map_err(|_| NoPosition);
        let (epoch, rest) = text.split_once('/').ok_or(NoPosition)?;
        let (lsn, life) = rest.split_once('@').ok_or(NoPosition)?;
        let at = Position {
            epoch: part(epoch)?,
            lsn: Lsn::from_raw(part(lsn)?),
            life: Life::from_le_bytes(part(life)?.to_le_bytes()),
        };
        (at.to_string() == text).then_some(at).ok_or(NoPosition)
    }
}

impl DumpManifest {
    /// Returns the manifest as text, every field in clear.
    pub fn text(&self) -> String {
        sealed(self.clear() + &self.tail())
    }

    /// Returns the text of the manifest's file: of an encrypted dump, its clear part followed
    /// by the rest sealed under `key`.
    fn file_text<R: Runtime>(&self, rt: &R, key: Option<&DumpKey>) -> String {
        let Some(key) = key else {
            return self.text();
        };
        let clear = self.clear();
        let opaque = key.seal(rt, &manifest_ad(&clear), self.tail().as_bytes());
        sealed(format!("{clear}sealed {}\n", hex(&opaque)))
    }

    /// Returns the lines a restore reads before any key: the versions and, of an encrypted
    /// dump, how its key is derived.
    fn clear(&self) -> String {
        let e = &self.envelope;
        let mut body = String::new();
        for line in [
            FIRST_LINE.to_owned(),
            format!("kind {KIND}"),
            format!("format {DUMP_FORMAT}"),
            format!("data {DATA_FORM}"),
            format!("release {}", e.release),
            format!("edition {}", e.edition),
            format!("schema_version {}", e.schema_version),
            format!("schema_hash {}", e.schema_hash),
            format!("catalog_version {}", e.catalog_version),
        ] {
            body.push_str(&line);
            body.push('\n');
        }
        if let Some((kdf, salt)) = &self.sealing {
            let (kdf, salt) = (kdf.line(), hex(salt));
            body.push_str(&format!("{ENCRYPTED}\n{kdf}\nsalt {salt}\n"));
        }
        body
    }

    fn tail(&self) -> String {
        let s = &self.snapshot;
        let mut body = format!("snapshot {s}\n");
        if self.sealing.is_none() {
            body.push_str("encrypted 0\n");
        }
        for p in &self.parts {
            body.push_str(&format!("part {} {} {}\n", p.name, p.len, p.hash));
        }
        body
    }

    /// Returns the manifest `text` states, with its lines in the order of
    /// [`DumpManifest::file_text`] and its parts in ascending order of name, and the key derived
    /// from `phrase` for an encrypted dump.
    fn parse(
        text: &str,
        phrase: Option<&Passphrase>,
    ) -> Result<(DumpManifest, Option<DumpKey>), BackupError> {
        let damaged = manifest_damaged;
        let body = unsealed(text).ok_or_else(damaged)?;
        let mut lines = body.lines();
        if lines.next() != Some(FIRST_LINE) {
            return Err(damaged());
        }
        let mut field = |key: &str| {
            lines
                .next()
                .and_then(|l| l.strip_prefix(key)?.strip_prefix(' '))
                .ok_or_else(damaged)
        };
        if field("kind")? != KIND {
            return Err(damaged());
        }
        match field("format")?.parse() {
            Ok(DUMP_FORMAT) => {}
            Ok(other) => return Err(BackupError::UnknownFormat(other)),
            Err(_) => return Err(damaged()),
        }
        if field("data")? != DATA_FORM {
            return Err(damaged());
        }
        let release = field("release")?.to_owned();
        let edition = field("edition")?.to_owned();
        let schema_version = field("schema_version")?.parse().map_err(|_| damaged())?;
        let schema_hash = field("schema_hash")?.to_owned();
        let catalog_version = field("catalog_version")?.parse().map_err(|_| damaged())?;
        let envelope = Envelope {
            release,
            edition,
            schema_version,
            schema_hash,
            catalog_version,
        };
        let rest: Vec<&str> = lines.collect();
        match (rest.first() == Some(&ENCRYPTED), phrase) {
            (false, None) => Ok((DumpManifest::of(envelope, None, &rest)?, None)),
            (true, Some(phrase)) => {
                let [_, kdf, salt, opaque] = rest[..] else {
                    return Err(manifest_damaged());
                };
                let kdf = Kdf::read(kdf).ok_or_else(manifest_damaged)?;
                let salt = salt.strip_prefix("salt ").and_then(unhex);
                let salt = salt.ok_or_else(manifest_damaged)?;
                let clear = body.strip_suffix(&format!("{opaque}\n"));
                let opened = clear.zip(opaque.strip_prefix("sealed ").and_then(unhex_all));
                let key = DumpKey::derive(phrase, kdf, &salt).ok_or_else(manifest_damaged)?;
                let tail = opened
                    .and_then(|(clear, opaque)| key.open(&manifest_ad(clear), &opaque))
                    .and_then(|tail| String::from_utf8(tail).ok())
                    .ok_or_else(manifest_damaged)?;
                let rest: Vec<&str> = tail.lines().collect();
                let manifest = DumpManifest::of(envelope, Some((kdf, salt)), &rest)?;
                Ok((manifest, Some(key)))
            }
            (encrypted, _) => Err(BackupError::KeyMismatch { encrypted }),
        }
    }

    /// Returns the manifest whose lines after its envelope are `rest`, the snapshot first.
    fn of(
        envelope: Envelope,
        sealing: Option<(Kdf, [u8; SALT])>,
        rest: &[&str],
    ) -> Result<DumpManifest, BackupError> {
        let (snapshot, parts) = rest.split_first().ok_or_else(manifest_damaged)?;
        let snapshot = snapshot
            .strip_prefix("snapshot ")
            // An older dump names no life.
            .and_then(|s| s.parse().or_else(|_| format!("{s}@0").parse()).ok())
            .filter(|p: &Position| (1..=MAX_EPOCH).contains(&p.epoch))
            .ok_or_else(manifest_damaged)?;
        let parts = match (sealing, parts.split_first()) {
            (Some(_), _) => parts,
            (None, Some((&"encrypted 0", parts))) => parts,
            (None, _) => return Err(manifest_damaged()),
        };
        let parts: Vec<Part> = parts
            .iter()
            .map(|l| {
                let mut words = l.strip_prefix("part ")?.rsplitn(3, ' ');
                let (hash, len, name) = (words.next()?, words.next()?, words.next()?);
                Some(Part {
                    name: name.to_owned(),
                    len: len.parse().ok()?,
                    hash: hash.to_owned(),
                })
            })
            .collect::<Option<_>>()
            .filter(|ps: &Vec<Part>| ps.iter().all(|p| entry_name(&p.name)))
            .filter(|ps| ps.windows(2).all(|w| w[0].name < w[1].name))
            .ok_or_else(manifest_damaged)?;
        Ok(DumpManifest {
            envelope,
            snapshot,
            parts,
            sealing,
        })
    }
}

fn manifest_damaged() -> BackupError {
    BackupError::Damaged {
        part: MANIFEST.to_owned(),
    }
}

/// Returns whether `name` is a path a dump may hold an entry at: a name, or one inside a
/// directory of [`DIRS`].
fn entry_name(name: &str) -> bool {
    let plain = |n: &str| !n.is_empty() && !n.contains('/') && n != "." && n != "..";
    match name.split_once('/') {
        Some((dir, rest)) => DIRS.contains(&dir) && plain(rest),
        None => plain(name),
    }
}

/// Returns whether the manifest at `source` is a dump's: a sealed one whose second line names a
/// dump, or one whose seal fails and whose second line does not name a backup.
pub fn is_dump<R: Runtime>(rt: &R, source: &str) -> Io<bool> {
    let mut fs = Fs::new(rt.clone());
    let Some(text) = fs.read_text(&inside(source, MANIFEST))? else {
        return Ok(false);
    };
    let line = |kind: &str| format!("kind {kind}");
    Ok(match unsealed(&text) {
        Some(body) => body.lines().nth(1) == Some(&line(KIND)),
        None => text.lines().nth(1) != Some(&line(BACKUP)),
    })
}

/// Write `entries`, each a path inside the dump and its bytes, to the absent or empty directory
/// `target`, resolved from the directory `root` held open when given, the manifest last, each sealed under a key `phrase` derives when given.
///
/// Postconditions:
/// - Until the dump is complete, sealed and forced, nothing exists at the target.
/// - On a failure before the rename, the target is as it was and the private copy removed.
pub fn write_dump<R: Runtime>(
    rt: &R,
    root: Option<&str>,
    target: &str,
    envelope: Envelope,
    snapshot: Position,
    entries: &[(String, Vec<u8>)],
    phrase: Option<&Passphrase>,
) -> Result<DumpManifest, BackupError> {
    let mut w = DumpWriter::begin(rt, root, target, phrase)?;
    for (name, bytes) in entries {
        let e = w.open(name)?;
        w.write(e, bytes)?;
        w.close(e)?;
    }
    w.finish(envelope, snapshot)
}

/// The bytes an entry's writer and reader take at once: a multiple of [`REGION`].
const STRIDE: usize = 16 * REGION;

/// A dump being written under a private name, each entry written to its file as it is given,
/// sealed and hashed as it goes.
///
/// Postconditions:
/// - Until [`DumpWriter::finish`] succeeds, nothing exists at the target.
/// - Dropped before then, the writer closes every entry and removes the private copy.
pub struct DumpWriter<R: Runtime> {
    rt: R,
    fs: Fs<R>,
    aside: String,
    target: String,
    sealing: Option<(DumpKey, [u8; SALT])>,
    entries: Vec<Option<Entry>>,
    parts: Vec<Part>,
    published: bool,
}

impl<R: Runtime> std::fmt::Debug for DumpWriter<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DumpWriter")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// An entry of a [`DumpWriter`] open for writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryId(usize);

/// An entry being written: its bytes past the last stride written, with its length and hash so far.
struct Entry {
    name: String,
    file: Opened,
    /// The bytes of the file written, a multiple of [`REGION`].
    at: u64,
    held: Vec<u8>,
    len: u64,
    hash: blake3::Hasher,
    sealer: Option<Sealer>,
}

impl Entry {
    fn put(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
        self.len += bytes.len() as u64;
        self.held.extend_from_slice(bytes);
    }

    /// Write each whole stride held, and when `last` the rest zeroed to a whole region.
    fn flush<R: Runtime>(&mut self, fs: &mut Fs<R>, last: bool) -> Io<()> {
        let n = if last {
            self.held
                .resize(self.held.len().next_multiple_of(REGION), 0);
            self.held.len()
        } else if self.held.len() >= STRIDE {
            self.held.len() / REGION * REGION
        } else {
            return Ok(());
        };
        if n == 0 {
            return Ok(());
        }
        fs.write(&self.file, self.at, &self.held[..n])?;
        self.held.drain(..n);
        self.at += n as u64;
        Ok(())
    }
}

impl<R: Runtime> DumpWriter<R> {
    /// Returns a writer of a dump to the absent or empty directory `target`, resolved from the
    /// directory `root` held open when given, each entry sealed under a key `phrase` derives when
    /// given.
    pub fn begin(
        rt: &R,
        root: Option<&str>,
        target: &str,
        phrase: Option<&Passphrase>,
    ) -> Result<DumpWriter<R>, BackupError> {
        let sealing = phrase.map(|phrase| {
            let mut salt = [0; SALT];
            rt.fill(&mut salt);
            let key = DumpKey::derive(phrase, Kdf::DUMP, &salt);
            (key.expect("Argon2id takes the dump's parameters"), salt)
        });
        let mut fs = Fs::under(rt.clone(), root)?;
        let target = final_name(target).to_owned();
        let taken = || BackupError::Occupied(target.clone());
        occupied(&mut fs, &target, taken)?;
        make_parent(&mut fs, &target, taken)?;
        let aside = fs.aside_dir(&target)?;
        let mut w = DumpWriter {
            rt: rt.clone(),
            fs,
            aside,
            target,
            sealing,
            entries: Vec::new(),
            parts: Vec::new(),
            published: false,
        };
        for dir in DIRS {
            let aside = w.aside.clone();
            (w.fs).make_dirs(&inside(&aside, dir), || {
                BackupError::Occupied(aside.clone())
            })?;
        }
        Ok(w)
    }

    /// Returns the entry `name`, a path inside the dump, made empty and open for writing.
    pub fn open(&mut self, name: &str) -> Result<EntryId, BackupError> {
        let file = self.fs.create(&inside(&self.aside, name))?;
        let mut entry = Entry {
            name: name.to_owned(),
            file,
            at: 0,
            held: Vec::new(),
            len: 0,
            hash: blake3::Hasher::new(),
            sealer: None,
        };
        if let Some((key, _)) = &self.sealing {
            let (sealer, prefix) = key.sealer(&self.rt, name.as_bytes());
            entry.put(&prefix);
            entry.sealer = Some(sealer);
        }
        self.entries.push(Some(entry));
        Ok(EntryId(self.entries.len() - 1))
    }

    /// Append `bytes` to the open entry `id`.
    ///
    /// Postcondition: the entry holds less than a stride, a sealed chunk and a region.
    pub fn write(&mut self, id: EntryId, bytes: &[u8]) -> Result<(), BackupError> {
        let entry = self.entries[id.0]
            .as_mut()
            .expect("an entry is written only while open");
        match &mut entry.sealer {
            Some(sealer) => {
                let mut out = Vec::new();
                sealer.push(bytes, &mut out);
                entry.put(&out);
            }
            None => entry.put(bytes),
        }
        entry.flush(&mut self.fs, false)
    }

    /// Write the rest of the open entry `id`, force it and close it.
    pub fn close(&mut self, id: EntryId) -> Result<(), BackupError> {
        let mut entry = self.entries[id.0]
            .take()
            .expect("an entry is closed only while open");
        if let Some(sealer) = entry.sealer.take() {
            let mut out = Vec::new();
            sealer.finish(&mut out);
            entry.put(&out);
        }
        let file = entry.file.clone();
        self.fs.closing(&file, |fs| {
            entry.flush(fs, true)?;
            fs.sync(&file)
        })?;
        self.parts.push(Part {
            name: entry.name,
            len: entry.len,
            hash: hex(entry.hash.finalize().as_bytes()),
        });
        Ok(())
    }

    /// Write the manifest of the dump of `envelope` at `snapshot`, force the dump and publish it
    /// at its target. Returns its manifest.
    ///
    /// Precondition: no entry is open.
    pub fn finish(
        mut self,
        envelope: Envelope,
        snapshot: Position,
    ) -> Result<DumpManifest, BackupError> {
        assert!(
            self.entries.iter().all(Option::is_none),
            "a dump is finished with every entry closed"
        );
        for dir in DIRS {
            self.fs.sync_dir(&inside(&self.aside, dir))?;
        }
        let mut parts = std::mem::take(&mut self.parts);
        parts.sort_by(|a, b| a.name.cmp(&b.name));
        let manifest = DumpManifest {
            envelope,
            snapshot,
            parts,
            sealing: self.sealing.as_ref().map(|&(_, salt)| (Kdf::DUMP, salt)),
        };
        let path = inside(&self.aside, MANIFEST);
        let file = self.fs.create(&path)?;
        let key = self.sealing.as_ref().map(|(key, _)| key);
        let text = manifest.file_text(&self.rt, key);
        self.fs.write_text(&path, &file, &text)?;
        self.fs.sync_dir(&self.aside)?;
        let target = self.target.clone();
        let taken = || BackupError::Occupied(target.clone());
        self.fs.publish(&self.aside.clone(), &target, taken)?;
        self.published = true;
        Ok(manifest)
    }
}

impl<R: Runtime> Drop for DumpWriter<R> {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        for entry in self.entries.iter().flatten() {
            self.fs.close(&entry.file).ok();
        }
        self.fs.discard(&self.aside).ok();
    }
}

/// Returns the manifest of the dump at `source` and the bytes of each entry it lists, once
/// every entry checks against its length and hash and, in a dump encrypted under `phrase`, opens
/// under its key, in the manifest's order.
pub fn read_dump<R: Runtime>(
    rt: &R,
    source: &str,
    phrase: Option<&Passphrase>,
) -> Result<(DumpManifest, BTreeMap<String, Vec<u8>>), BackupError> {
    let mut dump = DumpReader::unchecked(rt, source, phrase)?;
    let mut entries = BTreeMap::new();
    for part in dump.manifest.parts.clone() {
        let bytes = dump.whole(&part.name)?;
        entries.insert(part.name, bytes);
    }
    Ok((dump.manifest, entries))
}

/// A dump whose every entry checked against its length and hash and, encrypted, opened under its
/// key, its entries read a stride at a time.
pub struct DumpReader<R: Runtime> {
    fs: Fs<R>,
    source: String,
    manifest: DumpManifest,
    key: Option<DumpKey>,
}

impl<R: Runtime> std::fmt::Debug for DumpReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DumpReader")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> DumpReader<R> {
    /// Returns the reader of the dump at `source`, encrypted under `phrase` when given, once
    /// every entry it lists checks against its length and hash and, encrypted, opens under its
    /// key, in the manifest's order.
    pub fn open(
        rt: &R,
        source: &str,
        phrase: Option<&Passphrase>,
    ) -> Result<DumpReader<R>, BackupError> {
        let mut dump = DumpReader::unchecked(rt, source, phrase)?;
        for i in 0..dump.manifest.parts.len() {
            let name = dump.manifest.parts[i].name.clone();
            let mut entry = dump.entry(&name)?;
            while entry.next()? {}
        }
        Ok(dump)
    }

    /// Returns the reader of the dump at `source`, encrypted under `phrase` when given, once its
    /// manifest reads, each entry checked only as it is read.
    fn unchecked(
        rt: &R,
        source: &str,
        phrase: Option<&Passphrase>,
    ) -> Result<DumpReader<R>, BackupError> {
        let mut fs = Fs::new(rt.clone());
        let text = fs
            .read_text(&inside(source, MANIFEST))?
            .ok_or_else(|| BackupError::Absent(source.to_owned()))?;
        let (manifest, key) = DumpManifest::parse(&text, phrase)?;
        Ok(DumpReader {
            fs,
            source: source.to_owned(),
            manifest,
            key,
        })
    }

    pub fn manifest(&self) -> &DumpManifest {
        &self.manifest
    }

    /// Returns the bytes of the entry `name`. Fail as [`DumpReader::entry`] does.
    pub fn whole(&mut self, name: &str) -> Result<Vec<u8>, BackupError> {
        let mut entry = self.entry(name)?;
        let mut out = Vec::new();
        while entry.next()? {
            out.append(&mut entry.plain);
        }
        Ok(out)
    }

    /// Returns a reader of the entry `name`. Fail with [`BackupError::Damaged`] naming it when the
    /// manifest lists no such entry.
    ///
    /// Postcondition: the reader holds at most a stride and a sealed chunk.
    pub fn entry(&mut self, name: &str) -> Result<EntryReader<'_, R>, BackupError> {
        let listed = self.manifest.parts.iter().find(|p| p.name == name);
        let Some(part) = listed.cloned() else {
            let part = name.to_owned();
            return Err(BackupError::Damaged { part });
        };
        let damaged = || BackupError::Damaged {
            part: part.name.clone(),
        };
        let path = inside(&self.source, &part.name);
        let (file, len) = match self.fs.open_file(&path, false).map_err(Failed::cause) {
            Ok(opened) => opened,
            Err(IoError::NotFound | IoError::NotADirectory) => return Err(damaged()),
            Err(e) => return Err(io_error(&path)(e)),
        };
        let whole = part.len.checked_next_multiple_of(REGION as u64);
        let opener = match &self.key {
            Some(key) => usize::try_from(part.len)
                .ok()
                .and_then(|len| key.opener(part.name.as_bytes(), len)),
            None => None,
        };
        let entry = EntryReader {
            fs: &mut self.fs,
            file: Some(file),
            part,
            at: 0,
            whole: len,
            hash: blake3::Hasher::new(),
            opener,
            plain: Vec::new(),
            pos: 0,
            failed: None,
        };
        if whole != Some(len) || (self.key.is_some() && entry.opener.is_none()) {
            return Err(entry.damaged());
        }
        Ok(entry)
    }
}

/// An entry of a [`DumpReader`] being read: the plaintext of the last stride read.
pub struct EntryReader<'d, R: Runtime> {
    fs: &'d mut Fs<R>,
    file: Option<Opened>,
    part: Part,
    /// The bytes of the file read.
    at: u64,
    /// The length of the file, a multiple of [`REGION`].
    whole: u64,
    hash: blake3::Hasher,
    opener: Option<Opener>,
    plain: Vec<u8>,
    /// The bytes of `plain` read through `io::Read`.
    pos: usize,
    failed: Option<BackupError>,
}

impl<R: Runtime> std::fmt::Debug for EntryReader<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntryReader")
            .field("part", &self.part.name)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> EntryReader<'_, R> {
    fn damaged(&self) -> BackupError {
        BackupError::Damaged {
            part: self.part.name.clone(),
        }
    }

    /// Read the next stride's plaintext into `plain`. Returns `false` past the end of an entry
    /// that checked against its length and hash and, sealed, opened whole.
    fn next(&mut self) -> Result<bool, BackupError> {
        self.plain.clear();
        self.pos = 0;
        let Some(file) = self.file.clone() else {
            return Ok(false);
        };
        if self.at == self.whole {
            self.file = None;
            self.fs.close(&file)?;
            if self.whole == 0 && hex(self.hash.finalize().as_bytes()) != self.part.hash {
                return Err(self.damaged());
            }
            return Ok(false);
        }
        let n = usize::try_from(self.whole - self.at).map_or(STRIDE, |left| left.min(STRIDE));
        let read = self.fs.read(&file, self.at, n)?;
        let body = usize::try_from(self.part.len.saturating_sub(self.at)).map_or(n, |b| b.min(n));
        let (body, pad) = read[..n].split_at(body);
        self.at += n as u64;
        self.hash.update(body);
        let end = self.at == self.whole;
        if pad.iter().any(|&b| b != 0)
            || (end && hex(self.hash.finalize().as_bytes()) != self.part.hash)
        {
            return Err(self.damaged());
        }
        match &mut self.opener {
            Some(opener) => {
                let opened = opener.push(body, &mut self.plain);
                if opened.is_none() || (end && !opener.finish()) {
                    return Err(self.damaged());
                }
            }
            None => self.plain.extend_from_slice(body),
        }
        Ok(true)
    }

    /// Returns the bytes the entry holds once opened.
    pub fn plain_len(&self) -> u64 {
        match &self.opener {
            Some(_) => super::dump_crypt::opened_len(self.part.len),
            None => self.part.len,
        }
    }

    /// Read the rest of the entry, failing as a read of it fails when it does not check.
    pub fn rest_checked(&mut self) -> Result<(), BackupError> {
        while self.next()? {}
        Ok(())
    }

    /// Returns the failure a read through `io::Read` met, taking it.
    pub fn failure(&mut self) -> Option<BackupError> {
        self.failed.take()
    }
}

impl<R: Runtime> std::io::Read for EntryReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos == self.plain.len() {
            match self.next() {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(e) => {
                    self.failed = Some(e);
                    return Err(std::io::Error::other("a dump's entry does not read"));
                }
            }
        }
        let n = buf.len().min(self.plain.len() - self.pos);
        buf[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl<R: Runtime> Drop for EntryReader<'_, R> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            self.fs.close(&file).ok();
        }
    }
}

/// Returns a private name beside `path` for a restore to build a database at, once `path` is
/// free and `log_dir` absent or empty, and the directories it made above `path`, outermost first.
pub fn restore_aside<R: Runtime>(rt: &R, path: &str, log_dir: &str) -> Io<(String, Vec<String>)> {
    refuse_taken(rt, path, log_dir)?;
    let mut fs = Fs::new(rt.clone());
    let path = final_name(path);
    let made = make_parent(&mut fs, path, || BackupError::Exists(path.to_owned()))?;
    Ok((fs.aside_name(path), made))
}

/// Fail with `Exists` naming `path` when an entry of any kind has that name, and naming `log_dir`
/// when it holds an entry or is not a directory.
pub fn refuse_taken<R: Runtime>(rt: &R, path: &str, log_dir: &str) -> Io<()> {
    let mut fs = Fs::new(rt.clone());
    let (path, log_dir) = (final_name(path), final_name(log_dir));
    name_taken(&mut fs, path, || BackupError::Exists(path.to_owned()))?;
    occupied(&mut fs, log_dir, || BackupError::Exists(log_dir.to_owned()))
}

/// Remove each of `made`, innermost first, while it is empty.
fn remove_made<R: Runtime>(fs: &mut Fs<R>, made: &[String]) {
    for dir in made.iter().rev() {
        if fs.remove_dir(dir).is_err() {
            return;
        }
        fs.sync_dir(parent(dir)).ok();
    }
}

/// Move the closed database at `aside`, with its log directory `aside_log`, to `path` and
/// `log_dir`, the file's name last.
///
/// Postcondition: on a failure before the file's rename, `path` is as it was.
pub fn publish_database<R: Runtime>(
    rt: &R,
    aside: &str,
    aside_log: &str,
    path: &str,
    log_dir: &str,
) -> Io<()> {
    let mut fs = Fs::new(rt.clone());
    publish_restored(
        &mut fs,
        aside,
        final_name(path),
        aside_log,
        final_name(log_dir),
    )
}

/// Remove each of `paths`, files or directories a restore made under private names, then each
/// directory of `made` while it is empty, innermost first.
pub fn discard_aside<R: Runtime>(rt: &R, paths: &[&str], made: &[String]) {
    let mut fs = Fs::new(rt.clone());
    for path in paths {
        fs.discard(path).ok();
    }
    remove_made(&mut fs, made);
}

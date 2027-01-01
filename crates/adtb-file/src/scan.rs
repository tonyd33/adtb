//! The records of files, read a block at a time in memory the caller grants.

use std::borrow::Cow;

use adtb_lang::kernel::FileFormat;
use adtb_lang::textual::Textual;
use adtb_sys::runtime::{AlignedBuf, Done, Op};
use unicode_normalization::is_nfc;

use crate::csv::{Cells, Header, Row};
use crate::files::{Disk, Open};
use crate::flat::Flat;
use crate::host::{Error, Host};
use crate::json;

/// One record of a file: the file, its number from 1 among that file's records, its text as the
/// file holds it, U+FFFD for what is not UTF-8, and its row or why it does not convert.
#[derive(Clone, Debug)]
pub struct Record<'r, V> {
    pub source: &'r str,
    pub line: i64,
    pub raw: Cow<'r, str>,
    pub row: Result<V, String>,
}

/// The BLAKE3 checksum of a file's bytes.
pub(crate) type Sum = [u8; 32];

/// The name of a file a path names, and its checksum, `None` when it was not read to its end.
pub type Seen = (String, Option<Sum>);

/// The files a scan read, and the first failure of a record or a file of them.
type Read<E> = (Vec<Seen>, Result<(), E>);

/// What takes each record, until it fails.
type Each<'e, V, E> = dyn FnMut(Record<'_, V>) -> Result<(), E> + 'e;

/// Give `each` the records of the files `path` names, in the order of the files' names, each
/// file's numbered from 1 and read by `flat`, until one fails. Returns each file
/// the path names with the first failure, every file read to its end, a failure before or within it
/// or not, but one the host or the device fails. Fail when no file was opened.
pub fn scan<V: Textual, H: Host>(
    host: &mut H,
    disk: &Disk,
    confined: bool,
    flat: &Flat,
    path: &str,
    each: &mut Each<'_, V, H::Error>,
) -> Result<Read<H::Error>, H::Error> {
    match flat.format {
        FileFormat::Csv | FileFormat::Ndjson => {}
        FileFormat::Parquet => return Err(Error::NotYet("a Parquet file scan").into()),
        FileFormat::Arrow => return Err(Error::NotYet("an Arrow IPC file scan").into()),
    }
    let (mut seen, mut failed) = (Vec::new(), Ok(()));
    for name in disk.names(host, path, confined)? {
        let sum = match disk.open(host, name.clone(), path, confined) {
            Ok(None) => continue,
            Ok(Some(open)) => {
                let mut scan = Scan {
                    flat,
                    header: None,
                    line: 0,
                    failed,
                    after_cr: false,
                };
                let sum = scan.file(host, &open, each);
                failed = scan.failed;
                host.run(Op::Close { file: open.file })?;
                sum
            }
            Err(e) => Err(e),
        };
        seen.push((name, sum.as_ref().ok().copied()));
        failed = failed.and(sum.map(drop));
    }
    Ok((seen, failed))
}

/// Returns the text of the one file `path` names.
pub fn text<H: Host>(
    host: &mut H,
    disk: &Disk,
    confined: bool,
    path: &str,
) -> Result<String, H::Error> {
    let mut found = Vec::new();
    for name in disk.names(host, path, confined)? {
        if let Some(open) = disk.open(host, name, path, confined)? {
            let read = Window::new(host, &open).and_then(|mut window| {
                while window.more()? {}
                Ok(window.held)
            });
            host.run(Op::Close { file: open.file })?;
            found.push(read?);
        }
    }
    let [bytes] = <[Vec<u8>; 1]>::try_from(found).map_err(|found| {
        let why = format!("names {} files; the command reads one", found.len());
        Error::unreadable(path, why)
    })?;
    let text = String::from_utf8(bytes);
    Ok(text.map_err(|e| Error::unreadable(path, format!("not UTF-8 text: {e}")))?)
}

/// The bytes of an open file, in the order the file holds them.
struct Window<'w, H> {
    host: &'w mut H,
    open: &'w Open,
    block: Option<AlignedBuf>,
    /// The bytes of `block` the last read filled.
    filled: usize,
    /// The bytes kept, the first of them at `from` of the file, and where in them the record in
    /// hand starts.
    held: Vec<u8>,
    from: u64,
    at: usize,
    hash: blake3::Hasher,
    /// How many bytes of the file are read.
    read: u64,
    /// The memory taken, beside what the record in hand converts in.
    taken: usize,
    converts: usize,
}

impl<'w, H: Host> Window<'w, H> {
    fn new(host: &'w mut H, open: &'w Open) -> Result<Self, H::Error> {
        let size =
            (open.len.min(H::BLOCK as u64 - 1) as usize + 1).next_multiple_of(AlignedBuf::ALIGN);
        host.take(size)?;
        Ok(Window {
            host,
            open,
            block: Some(AlignedBuf::zeroed(size)),
            filled: 0,
            held: Vec::new(),
            from: 0,
            at: 0,
            read: 0,
            hash: blake3::Hasher::new(),
            taken: size,
            converts: 0,
        })
    }

    fn block(&self) -> &[u8] {
        let block = self.block.as_ref().expect("a read gives its buffer back");
        &block[..self.filled]
    }

    /// Read the next block. Returns whether it holds any byte.
    fn next(&mut self) -> Result<bool, H::Error> {
        // A count that is no whole number of blocks ends the file.
        if !self.read.is_multiple_of(512) {
            self.filled = 0;
            return Ok(false);
        }
        // The host kept the buffer of a read it did not run.
        let buf = (self.block.take()).unwrap_or_else(|| AlignedBuf::zeroed(AlignedBuf::ALIGN));
        let (file, offset) = (self.open.file, self.read);
        let done = self.host.run(Op::Read { file, offset, buf })?;
        self.block = done.buf;
        self.filled = match done.result {
            Ok(Done::Read(n)) => n,
            Ok(other) => unreachable!("a read completed as {other:?}"),
            Err(e) => {
                let name = &self.open.name;
                return Err(Error::unreadable(name, format!("{name}: {}", e.text())).into());
            }
        };
        let block = self.block.as_ref().expect("a read gives its buffer back");
        self.hash.update(&block[..self.filled]);
        self.read += self.filled as u64;
        Ok(self.filled > 0)
    }

    fn end(&self) -> u64 {
        self.from + self.held.len() as u64
    }

    /// Keep the next block after the bytes of the record in hand, and no byte before it. Returns
    /// whether there was one. Fail when its memory is refused, the block then read and not kept.
    fn more(&mut self) -> Result<bool, H::Error> {
        if !self.next()? {
            return Ok(false);
        }
        self.held.drain(..self.at);
        self.from += self.at as u64;
        self.at = 0;
        let need = (self.held.len() + self.filled).saturating_sub(self.held.capacity());
        if need > 0 {
            self.host.take(need)?;
            self.taken += need;
            self.held.reserve_exact(self.filled);
        }
        let block = self.block.as_ref().expect("a read gives its buffer back");
        self.held.extend_from_slice(&block[..self.filled]);
        Ok(true)
    }

    /// Returns whether a quote of the block read last, or of one after it, ends the quoted cell
    /// the bytes before it are in, keeping none of them. `shut` is whether those end in a quote
    /// that may end it.
    fn closes(&mut self, mut shut: bool) -> Result<bool, H::Error> {
        loop {
            for b in self.block() {
                match (*b, shut) {
                    (b'"', _) => shut = !shut,
                    (_, true) => return Ok(true),
                    (_, false) => {}
                }
            }
            if !self.next()? {
                return Ok(shut);
            }
        }
    }

    /// Take the most memory the record of `len` bytes in hand converts in, its parts and the
    /// `columns` of its row 64 bytes each. The parts are its `cells`, or else no more than its commas.
    fn convert(&mut self, len: usize, columns: usize, cells: usize) -> Result<(), H::Error> {
        let record = &self.held[self.at..self.at + len];
        // A run of marks is put in order in a buffer of 8 bytes for each, which doubles.
        let bytes = match record.is_ascii() || std::str::from_utf8(record).is_ok_and(is_nfc) {
            true => 2,
            false => 16,
        };
        let parts = match cells {
            0 => record.iter().filter(|b| **b == b',').count(),
            cells => cells,
        };
        let need = bytes * len + 64 * (parts + columns);
        if need > self.converts {
            self.host.take(need - self.converts)?;
            self.converts = need;
        }
        Ok(())
    }

    /// Read to the end of the file and give back the memory. Returns the file's checksum.
    fn sum(mut self) -> Result<Sum, H::Error> {
        while self.next()? {}
        self.host.give(self.taken + self.converts);
        Ok(*self.hash.finalize().as_bytes())
    }
}

/// How far a scan is in one file.
struct Scan<'s, E> {
    flat: &'s Flat,
    header: Option<Header>,
    line: i64,
    /// What ended the records.
    failed: Result<(), E>,
    /// Whether a carriage return ended the last record, which a line feed may follow.
    after_cr: bool,
}

/// Where a record ends.
enum End {
    At(usize),
    /// No quote closes the cell a quote at this place of the record opens.
    Unclosed(usize),
}

impl<E: From<Error>> Scan<'_, E> {
    /// Give `each` the records of `open`, until one fails. Returns the file's checksum.
    ///
    /// A quoted cell that nothing closes is known only at the end of the file, where the lines
    /// after the first of it may be read and gone: they are read again. No later quote is unclosed
    /// then, as each run of quotes is even, so a file is read twice at most.
    fn file<V: Textual, H: Host<Error = E>>(
        &mut self,
        host: &mut H,
        open: &Open,
        each: &mut Each<'_, V, H::Error>,
    ) -> Result<Sum, H::Error> {
        let mut first = None;
        let mut from = Some(0);
        while let Some(at) = from {
            let mut window = Window::new(host, open)?;
            from = match self.failed {
                Ok(()) => self.records(&mut window, at, each).unwrap_or_else(|e| {
                    self.failed = Err(e);
                    None
                }),
                Err(_) => None,
            };
            let sum = window.sum()?;
            if first.replace(sum).is_some_and(|first| first != sum) {
                return Err(Error::Changed(open.name.clone()).into());
            }
        }
        Ok(first.expect("a file is read once"))
    }

    /// Give `each` the records from byte `start` of the file on. Returns where to go on in
    /// another reading.
    fn records<V: Textual, H: Host<Error = E>>(
        &mut self,
        window: &mut Window<'_, H>,
        start: u64,
        each: &mut Each<'_, V, H::Error>,
    ) -> Result<Option<u64>, H::Error> {
        while window.more()? && window.end() < start {
            window.at = window.held.len();
        }
        window.at = match start {
            0 if window.held.starts_with("\u{feff}".as_bytes()) => 3,
            _ => (start.min(window.end()) - window.from) as usize,
        };
        while window.at < window.held.len() || window.more()? {
            if std::mem::take(&mut self.after_cr) && window.held[window.at] == b'\n' {
                window.at += 1;
                continue;
            }
            let mut cells = Cells::new(self.header.as_ref().map_or(0, |h| h.cells));
            let end = self.end(window, &mut cells)?;
            let rest = &window.held[window.at..];
            let len = match end {
                End::At(len) => len,
                End::Unclosed(quote) => {
                    cells.fault = Some((quote, "a quoted cell is not closed"));
                    let line = rest.iter().position(|b| matches!(b, b'\n' | b'\r'));
                    line.unwrap_or(rest.len())
                }
            };
            self.after_cr = rest.get(len) == Some(&b'\r');
            window.convert(len, self.flat.columns.len(), cells.count)?;
            self.record(window, len, &cells, each)?;
            window.at += len + 1;
            if let End::Unclosed(_) = end {
                return Ok(Some(window.from + window.at as u64));
            }
        }
        Ok(None)
    }

    /// Returns where the record in hand ends, reading its `cells` when the file is CSV.
    fn end<H: Host<Error = E>>(
        &self,
        window: &mut Window<'_, H>,
        cells: &mut Cells,
    ) -> Result<End, H::Error> {
        let mut seen = 0;
        loop {
            let record = &window.held[window.at..];
            let end = match self.flat.format {
                FileFormat::Csv => cells.end(record),
                _ => (record[seen..].iter().position(|b| *b == b'\n')).map(|n| seen + n),
            };
            if let Some(end) = end {
                return Ok(End::At(end));
            }
            seen = record.len();
            match window.more() {
                Ok(true) => {}
                Ok(false) => {
                    cells.close();
                    let open = cells.quoted().filter(|(_, shut)| !shut);
                    return Ok(open.map_or(End::At(seen), |(quote, _)| End::Unclosed(quote)));
                }
                Err(refused) => {
                    let (Some((quote, shut)), true) = (
                        cells.quoted(),
                        window.held.iter().any(|b| matches!(b, b'\n' | b'\r')),
                    ) else {
                        return Err(refused);
                    };
                    return match window.closes(shut)? {
                        true => Err(refused),
                        false => Ok(End::Unclosed(quote)),
                    };
                }
            }
        }
    }

    /// Give `each` the record of `len` bytes in hand, or keep it as the header. Fail when it is a
    /// faulty header.
    fn record<V: Textual, H: Host<Error = E>>(
        &mut self,
        window: &mut Window<'_, H>,
        len: usize,
        cells: &Cells,
        each: &mut Each<'_, V, H::Error>,
    ) -> Result<(), H::Error> {
        let mut bytes = &window.held[window.at..window.at + len];
        if self.flat.format == FileFormat::Ndjson {
            bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        }
        let source = &window.open.name;
        let at =
            |at: usize, why: &str| format!("byte {}: {why}", window.from + (window.at + at) as u64);
        let text = std::str::from_utf8(bytes).map_err(|e| at(e.valid_up_to(), "not UTF-8"));
        let text = match cells.fault {
            Some((i, why)) => text.and(Err(at(i, why))),
            None => text,
        };
        let row = match (&self.header, self.flat.format) {
            (_, FileFormat::Ndjson) => {
                if text.as_ref().is_ok_and(|t| t.trim().is_empty()) {
                    return Ok(());
                }
                text.and_then(|t| json::row(t, &self.flat.root))
            }
            (None, _) if len == 0 => return Ok(()),
            (None, _) => {
                let bad = |why| Error::unreadable(source, why);
                let text = text.map_err(bad)?;
                self.header = Some(Header::of(self.flat, text, cells.count).map_err(bad)?);
                return Ok(());
            }
            (Some(h), _) if len == 0 && !h.empty_is_none(self.flat) => return Ok(()),
            (Some(header), _) => text.and_then(|record| {
                let flat = self.flat;
                Row {
                    flat,
                    header,
                    record,
                    cells,
                }
                .value()
            }),
        };
        self.line += 1;
        each(Record {
            source,
            line: self.line,
            raw: String::from_utf8_lossy(bytes),
            row,
        })
    }
}

#[cfg(test)]
#[path = "tests/scan.rs"]
mod tests;

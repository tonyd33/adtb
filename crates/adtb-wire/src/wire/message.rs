use super::frame::Kind;
use super::primitives::{Limits, Position, Reader, Version, Writer};
use super::value::{Type, Value, decode, encode};
use super::{Error, Result, limit};

/// The bytes a client sends before its Hello.
pub const PREFACE: [u8; 4] = *b"adt\0";

/// The largest frame body either side sends or accepts before Ready.
pub const HANDSHAKE_FRAME: u32 = 16384;

/// The least initial credit a request may grant.
pub const LEAST_CREDIT: u64 = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Proto {
    pub major: u16,
    pub minor: u16,
}

impl std::fmt::Display for Proto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl Proto {
    fn read(r: &mut Reader<'_>) -> Result<Proto> {
        Ok(Proto {
            major: r.u16()?,
            minor: r.u16()?,
        })
    }

    fn write(self, w: &mut Writer) {
        w.u16(self.major);
        w.u16(self.minor);
    }
}

/// A Hello's bundle: its name, the version it pins and the catalog version it pins, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub bundle: String,
    pub version: Version,
    pub catalog: Option<Version>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub proto_min: Proto,
    pub proto_max: Proto,
    pub features: Vec<String>,
    pub codecs: Vec<String>,
    pub max_frame: u32,
    pub client_id: [u8; 16],
    pub client_name: String,
    pub database: String,
    /// `None` for an ad hoc session.
    pub binding: Option<Bind>,
    pub mechanism: String,
    pub role: String,
    pub initial: Vec<u8>,
    pub edition: Option<String>,
}

/// Returns a reader of the whole of `body`, whose lengths and counts it bounds.
fn reader(body: &[u8]) -> Reader<'_> {
    Reader::new(
        body,
        Limits {
            bytes: body.len(),
            items: body.len().saturating_add(1),
        },
    )
}

/// Returns what `read` reads from the whole of `body`.
///
/// Errors: those of `read`, and `TrailingBytes` for bytes it leaves.
fn whole<'a, T>(body: &'a [u8], read: impl FnOnce(&mut Reader<'a>) -> Result<T>) -> Result<T> {
    let mut r = reader(body);
    let value = read(&mut r)?;
    r.finish()?;
    Ok(value)
}

fn texts(r: &mut Reader<'_>) -> Result<Vec<String>> {
    r.list(|r| Ok(r.text()?.to_owned()))
}

fn write_texts(w: &mut Writer, values: &[String]) -> Result<()> {
    w.uvarint(values.len() as u64);
    values.iter().try_for_each(|v| w.text(v))
}

/// Returns the one value an option's `bytes` hold.
fn option_value<'a, T>(
    value: &'a [u8],
    read: impl FnOnce(&mut Reader<'a>) -> Result<T>,
) -> Result<T> {
    whole(value, read)
}

fn empty(value: &[u8]) -> Result<()> {
    whole(value, |_| Ok(()))
}

/// Append the option list of `options`, each a key and its value's bytes, in increasing key order.
fn write_options(w: &mut Writer, options: &[(u64, Vec<u8>)]) {
    w.uvarint(options.len() as u64);
    for (key, value) in options {
        w.uvarint(*key);
        w.bytes(value);
    }
}

fn encoded(write: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    write(&mut w);
    w.into_bytes()
}

impl Hello {
    /// Errors: those of the primitives, `InvalidField` for a `max_frame` below
    /// [`HANDSHAKE_FRAME`] or a `binding` tag other than 0 or 1, `UnknownOption` for an option
    /// other than `edition`, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Hello> {
        whole(body, |r| {
            let proto_min = Proto::read(r)?;
            let proto_max = Proto::read(r)?;
            let features = texts(r)?;
            let codecs = texts(r)?;
            let max_frame = r.u32()?;
            if max_frame < HANDSHAKE_FRAME {
                return Err(Error::InvalidField("max_frame"));
            }
            let client_id = r.take(16)?.try_into().expect("sixteen bytes were taken");
            let client_name = r.text()?.to_owned();
            let database = r.text()?.to_owned();
            let binding = match r.u8()? {
                0 => None,
                1 => Some(Bind {
                    bundle: r.text()?.to_owned(),
                    version: r.version()?,
                    catalog: r.option(Reader::version)?,
                }),
                _ => return Err(Error::InvalidField("binding")),
            };
            let mechanism = r.text()?.to_owned();
            let role = r.text()?.to_owned();
            let initial = r.bytes()?.to_vec();
            let mut edition = None;
            for (key, value) in r.options(&[1])? {
                debug_assert_eq!(1, key, "options() admits only the known keys");
                edition = Some(option_value(value, |r| Ok(r.text()?.to_owned()))?);
            }
            Ok(Hello {
                proto_min,
                proto_max,
                features,
                codecs,
                max_frame,
                client_id,
                client_name,
                database,
                binding,
                mechanism,
                role,
                initial,
                edition,
            })
        })
    }

    /// Errors: `NonNfcText` for a text not in NFC.
    pub fn write(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        self.proto_min.write(&mut w);
        self.proto_max.write(&mut w);
        write_texts(&mut w, &self.features)?;
        write_texts(&mut w, &self.codecs)?;
        w.u32(self.max_frame);
        w.fixed(&self.client_id);
        w.text(&self.client_name)?;
        w.text(&self.database)?;
        match &self.binding {
            None => w.u8(0),
            Some(b) => {
                w.u8(1);
                w.text(&b.bundle)?;
                w.version(b.version);
                w.option(b.catalog, Writer::version);
            }
        }
        w.text(&self.mechanism)?;
        w.text(&self.role)?;
        w.bytes(&self.initial);
        let mut options = Vec::new();
        if let Some(e) = &self.edition {
            let mut v = Writer::new();
            v.text(e)?;
            options.push((1, v.into_bytes()));
        }
        write_options(&mut w, &options);
        Ok(w.into_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ready {
    pub proto: Proto,
    pub features: Vec<String>,
    pub codec: String,
    pub max_frame: u32,
    pub max_streams: u32,
    pub connection: u64,
    pub server: String,
    pub edition: String,
    pub last: Vec<u8>,
    pub lease_until: Option<i64>,
    pub stream_idle: i64,
    pub txn_limit: Option<i64>,
    pub idle_limit: Option<i64>,
}

impl Ready {
    /// Errors: those of the primitives, `InvalidField` for a `max_frame` below
    /// [`HANDSHAKE_FRAME`], `UnknownOption` for any option, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Ready> {
        whole(body, |r| {
            let ready = Ready {
                proto: Proto::read(r)?,
                features: texts(r)?,
                codec: r.text()?.to_owned(),
                max_frame: r.u32()?,
                max_streams: r.u32()?,
                connection: r.u64()?,
                server: r.text()?.to_owned(),
                edition: r.text()?.to_owned(),
                last: r.bytes()?.to_vec(),
                lease_until: r.option(Reader::i64)?,
                stream_idle: r.i64()?,
                txn_limit: r.option(Reader::i64)?,
                idle_limit: r.option(Reader::i64)?,
            };
            r.options(&[])?;
            if ready.max_frame < HANDSHAKE_FRAME {
                return Err(Error::InvalidField("max_frame"));
            }
            Ok(ready)
        })
    }

    /// Errors: `NonNfcText` for a text not in NFC.
    pub fn write(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        self.proto.write(&mut w);
        write_texts(&mut w, &self.features)?;
        w.text(&self.codec)?;
        w.u32(self.max_frame);
        w.u32(self.max_streams);
        w.u64(self.connection);
        w.text(&self.server)?;
        w.text(&self.edition)?;
        w.bytes(&self.last);
        w.option(self.lease_until, Writer::i64);
        w.i64(self.stream_idle);
        w.option(self.txn_limit, Writer::i64);
        w.option(self.idle_limit, Writer::i64);
        write_options(&mut w, &[]);
        Ok(w.into_bytes())
    }
}

/// The reason of an Error before Ready, by its fixed code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Refusal {
    UnsupportedProtocol = 1,
    AuthFailed = 2,
    Overloaded = 3,
    Malformed = 4,
    UnknownBundle = 5,
    VersionMismatch = 6,
    Retired = 7,
    BundleExpired = 8,
    Denied = 9,
    BundleSuperseded = 10,
    UnknownDatabase = 11,
    CatalogMismatch = 12,
    EditionLocked = 13,
    UnknownEdition = 14,
    Shutdown = 15,
    Serialization = 16,
    SafePointTimeout = 17,
    StreamIdle = 18,
    FileChanged = 19,
    Fenced = 20,
    ReplayConflict = 21,
    Internal = 22,
}

const REFUSALS: [Refusal; 22] = [
    Refusal::UnsupportedProtocol,
    Refusal::AuthFailed,
    Refusal::Overloaded,
    Refusal::Malformed,
    Refusal::UnknownBundle,
    Refusal::VersionMismatch,
    Refusal::Retired,
    Refusal::BundleExpired,
    Refusal::Denied,
    Refusal::BundleSuperseded,
    Refusal::UnknownDatabase,
    Refusal::CatalogMismatch,
    Refusal::EditionLocked,
    Refusal::UnknownEdition,
    Refusal::Shutdown,
    Refusal::Serialization,
    Refusal::SafePointTimeout,
    Refusal::StreamIdle,
    Refusal::FileChanged,
    Refusal::Fenced,
    Refusal::ReplayConflict,
    Refusal::Internal,
];

/// The body of an Error before Ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Refusal,
    pub message: String,
}

impl Refused {
    /// Errors: those of the primitives, `InvalidField` for a code no reason has, and
    /// `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Refused> {
        whole(body, |r| {
            let code = r.u16()?;
            let reason = (REFUSALS.iter().copied())
                .find(|c| *c as u16 == code)
                .ok_or(Error::InvalidField("code"))?;
            Ok(Refused {
                reason,
                message: r.text()?.to_owned(),
            })
        })
    }

    /// Errors: `NonNfcText` for a message not in NFC.
    pub fn write(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u16(self.reason as u16);
        w.text(&self.message)?;
        Ok(w.into_bytes())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Rows,
    Arrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    Local,
    Quorum,
}

/// The options of a Call or CallText.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallOptions {
    pub txn: Option<u64>,
    pub request: Option<u64>,
    pub deadline: Option<i64>,
    pub trace: Option<String>,
    /// The encoded principal value, read against the schema's `Principal`.
    pub assert: Option<Vec<u8>>,
    pub durability: Option<Durability>,
    pub after: Option<Position>,
    pub limit: Option<i64>,
    pub priority: Option<u8>,
    pub retry: Option<u64>,
    pub compress: bool,
}

const CALL_KEYS: [u64; 11] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const TEXT_KEYS: [u64; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 11];

impl CallOptions {
    fn read(r: &mut Reader<'_>, known: &[u64]) -> Result<CallOptions> {
        let mut o = CallOptions::default();
        for (key, v) in r.options(known)? {
            match key {
                1 => o.txn = Some(option_value(v, Reader::u64)?),
                2 => o.request = Some(option_value(v, Reader::u64)?),
                3 => o.deadline = Some(option_value(v, Reader::i64)?),
                4 => o.trace = Some(option_value(v, |r| Ok(r.text()?.to_owned()))?),
                5 => o.assert = Some(v.to_vec()),
                6 => o.durability = Some(read_durability(v)?),
                7 => o.after = Some(option_value(v, Reader::position)?),
                8 => o.limit = Some(option_value(v, Reader::i64)?),
                9 => o.priority = Some(option_value(v, Reader::u8)?),
                10 => o.retry = Some(option_value(v, Reader::uvarint)?),
                11 => {
                    empty(v)?;
                    o.compress = true;
                }
                _ => return Err(Error::UnknownOption(key)),
            }
        }
        let inside = o.assert.is_some()
            || o.durability.is_some()
            || o.after.is_some()
            || o.request.is_some()
            || o.retry.is_some();
        if o.txn.is_some() && inside {
            return Err(Error::InvalidField("txn"));
        }
        Ok(o)
    }

    fn write(&self, w: &mut Writer) -> Result<()> {
        let mut options = Vec::new();
        let mut put = |key, write: &dyn Fn(&mut Writer)| options.push((key, encoded(write)));
        if let Some(t) = self.txn {
            put(1, &|w| w.u64(t));
        }
        if let Some(n) = self.request {
            put(2, &|w| w.u64(n));
        }
        if let Some(d) = self.deadline {
            put(3, &|w| w.i64(d));
        }
        if let Some(t) = &self.trace {
            let mut v = Writer::new();
            v.text(t)?;
            let v = v.into_bytes();
            put(4, &|w| w.fixed(&v));
        }
        if let Some(a) = &self.assert {
            put(5, &|w| w.fixed(a));
        }
        if let Some(d) = self.durability {
            put(6, &|w| w.u8(u8::from(d == Durability::Quorum)));
        }
        if let Some(p) = self.after {
            put(7, &|w| w.position(p));
        }
        if let Some(l) = self.limit {
            put(8, &|w| w.i64(l));
        }
        if let Some(p) = self.priority {
            put(9, &|w| w.u8(p));
        }
        if let Some(n) = self.retry {
            put(10, &|w| w.uvarint(n));
        }
        if self.compress {
            put(11, &|_| {});
        }
        write_options(w, &options);
        Ok(())
    }
}

fn read_format(r: &mut Reader<'_>) -> Result<Format> {
    match r.u8()? {
        0 => Ok(Format::Rows),
        1 => Ok(Format::Arrow),
        _ => Err(Error::InvalidField("format")),
    }
}

fn read_credit(r: &mut Reader<'_>) -> Result<u64> {
    let credit = r.u64()?;
    if credit < LEAST_CREDIT {
        return Err(Error::InvalidField("credit"));
    }
    Ok(credit)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub ordinal: u64,
    pub format: Format,
    pub credit: u64,
    /// The arguments' encodings, concatenated, read against the callable's signature.
    pub args: Vec<u8>,
    pub options: CallOptions,
}

impl Call {
    /// Errors: those of the primitives, `InvalidField` for a format other than 0 or 1, a credit
    /// below [`LEAST_CREDIT`], a durability other than 0 or 1 or an option `txn` excludes,
    /// `UnknownOption`, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Call> {
        whole(body, |r| {
            Ok(Call {
                ordinal: r.uvarint()?,
                format: read_format(r)?,
                credit: read_credit(r)?,
                args: r.bytes()?.to_vec(),
                options: CallOptions::read(r, &CALL_KEYS)?,
            })
        })
    }

    /// Errors: `NonNfcText` for a trace not in NFC.
    pub fn write(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.uvarint(self.ordinal);
        w.u8(u8::from(self.format == Format::Arrow));
        w.u64(self.credit);
        w.bytes(&self.args);
        self.options.write(&mut w)?;
        Ok(w.into_bytes())
    }
}

/// A parameter of a CallText: its name, its type's descriptor and its value.
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    pub ty: Type,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallText {
    pub text: String,
    pub format: Format,
    pub credit: u64,
    pub params: Vec<Param>,
    pub options: CallOptions,
}

/// The most parameters a CallText holds.
const MOST_PARAMS: usize = 65_536;

/// The most bytes of the type descriptor of a parameter.
const MOST_TYPE: usize = 65_536;

/// A CallText as it came, its parameters not read.
#[derive(Clone, Debug, PartialEq)]
pub struct TextCall {
    pub text: String,
    pub format: Format,
    pub credit: u64,
    pub options: CallOptions,
    /// The bytes that should be the list of its parameters.
    params: Vec<u8>,
}

impl TextCall {
    /// Errors: those of [`Call::read`], and `UnknownOption` for `retry`.
    pub fn read(body: &[u8]) -> Result<TextCall> {
        let mut r = reader(body);
        Ok(TextCall {
            text: r.text()?.to_owned(),
            format: read_format(&mut r)?,
            credit: read_credit(&mut r)?,
            options: CallOptions::read(&mut r, &TEXT_KEYS)?,
            params: r.remaining().to_vec(),
        })
    }

    pub fn has_params(&self) -> bool {
        self.params != [0]
    }

    /// Returns its parameters.
    ///
    /// Errors: those of [`Type::read`] and of [`decode`], `TrailingBytes`, `Limit` for more than
    /// 65,536 parameters, before any is read, and for a type of more bytes than that, and `Memory`
    /// before they take more than `most` bytes.
    pub fn params(&self, most: usize) -> Result<Vec<Param>> {
        let mut r = reader(&self.params).taking(most);
        let count = usize::try_from(r.clone().uvarint()?).map_err(|_| Error::Overflow)?;
        limit("parameters", count, MOST_PARAMS)?;
        let params = r.list(|r| {
            let name = r.text()?.to_owned();
            let from = r.remaining().len();
            let ty = Type::read(r)?;
            limit("type descriptor", from - r.remaining().len(), MOST_TYPE)?;
            let value = decode(&ty, r)?;
            Ok(Param { name, ty, value })
        })?;
        r.finish()?;
        Ok(params)
    }
}

impl CallText {
    /// Errors: `NonNfcText` for a text not in NFC, those of [`encode`] for a parameter's value
    /// not of its type, and `InvalidField` for a `retry`, which CallText lacks.
    pub fn write(&self) -> Result<Vec<u8>> {
        if self.options.retry.is_some() {
            return Err(Error::InvalidField("retry"));
        }
        let mut w = Writer::new();
        w.text(&self.text)?;
        w.u8(u8::from(self.format == Format::Arrow));
        w.u64(self.credit);
        self.options.write(&mut w)?;
        w.uvarint(self.params.len() as u64);
        for p in &self.params {
            w.text(&p.name)?;
            p.ty.write(&mut w)?;
            encode(&p.ty, &p.value, &mut w)?;
        }
        Ok(w.into_bytes())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct End {
    pub rows: u64,
    pub attempts: u64,
    pub commit: Option<Position>,
    pub snapshot: Option<Position>,
    pub incomplete: bool,
}

impl End {
    /// Errors: those of the primitives, `InvalidField` for no attempt and for a position of 2^63
    /// or more, `UnknownOption` for an option other than `incomplete`, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<End> {
        whole(body, |r| {
            let mut end = End {
                rows: r.u64()?,
                attempts: r.uvarint()?,
                commit: r.option(Reader::position)?,
                snapshot: r.option(Reader::position)?,
                incomplete: false,
            };
            for (_, v) in r.options(&[1])? {
                empty(v)?;
                end.incomplete = true;
            }
            if end.attempts == 0 {
                return Err(Error::InvalidField("attempts"));
            }
            for (field, at) in [("commit", end.commit), ("snapshot", end.snapshot)] {
                if at.is_some_and(|p| p.epoch.max(p.lsn).max(p.history) > i64::MAX as u64) {
                    return Err(Error::InvalidField(field));
                }
            }
            Ok(end)
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.rows);
        w.uvarint(self.attempts);
        w.option(self.commit, Writer::position);
        w.option(self.snapshot, Writer::position);
        let incomplete = [(1, Vec::new())];
        write_options(&mut w, if self.incomplete { &incomplete } else { &[] });
        w.into_bytes()
    }
}

/// The options of a Begin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Begin {
    pub read_only: bool,
    pub deadline: Option<i64>,
    /// The encoded principal value, read against the schema's `Principal`.
    pub assert: Option<Vec<u8>>,
    pub durability: Option<Durability>,
    pub after: Option<Position>,
    pub deferrable: bool,
    pub limit: Option<i64>,
    pub priority: Option<u8>,
}

fn read_durability(v: &[u8]) -> Result<Durability> {
    match option_value(v, Reader::u8)? {
        0 => Ok(Durability::Local),
        1 => Ok(Durability::Quorum),
        _ => Err(Error::InvalidField("durability")),
    }
}

impl Begin {
    /// Errors: those of the primitives, `InvalidField` for a durability other than 0 or 1,
    /// `UnknownOption`, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Begin> {
        whole(body, |r| {
            let mut b = Begin::default();
            for (key, v) in r.options(&[1, 2, 3, 4, 5, 6, 7, 8])? {
                match key {
                    1 => {
                        empty(v)?;
                        b.read_only = true;
                    }
                    2 => b.deadline = Some(option_value(v, Reader::i64)?),
                    3 => b.assert = Some(v.to_vec()),
                    4 => b.durability = Some(read_durability(v)?),
                    5 => b.after = Some(option_value(v, Reader::position)?),
                    6 => {
                        empty(v)?;
                        b.deferrable = true;
                    }
                    7 => b.limit = Some(option_value(v, Reader::i64)?),
                    8 => b.priority = Some(option_value(v, Reader::u8)?),
                    _ => return Err(Error::UnknownOption(key)),
                }
            }
            Ok(b)
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut options = Vec::new();
        let mut put = |key, write: &dyn Fn(&mut Writer)| options.push((key, encoded(write)));
        if self.read_only {
            put(1, &|_| {});
        }
        if let Some(d) = self.deadline {
            put(2, &|w| w.i64(d));
        }
        if let Some(a) = &self.assert {
            put(3, &|w| w.fixed(a));
        }
        if let Some(d) = self.durability {
            put(4, &|w| w.u8(u8::from(d == Durability::Quorum)));
        }
        if let Some(p) = self.after {
            put(5, &|w| w.position(p));
        }
        if self.deferrable {
            put(6, &|_| {});
        }
        if let Some(l) = self.limit {
            put(7, &|w| w.i64(l));
        }
        if let Some(p) = self.priority {
            put(8, &|w| w.u8(p));
        }
        let mut w = Writer::new();
        write_options(&mut w, &options);
        w.into_bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    pub txn: u64,
    pub request: Option<u64>,
    pub durability: Option<Durability>,
}

impl Commit {
    /// Errors: those of the primitives, `InvalidField` for a durability other than 0 or 1,
    /// `UnknownOption`, and `TrailingBytes`.
    pub fn read(body: &[u8]) -> Result<Commit> {
        whole(body, |r| {
            let mut c = Commit {
                txn: r.u64()?,
                request: None,
                durability: None,
            };
            for (key, v) in r.options(&[1, 2])? {
                match key {
                    1 => c.request = Some(option_value(v, Reader::u64)?),
                    2 => c.durability = Some(read_durability(v)?),
                    _ => return Err(Error::UnknownOption(key)),
                }
            }
            Ok(c)
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.txn);
        let mut options = Vec::new();
        if let Some(n) = self.request {
            options.push((1, encoded(|w| w.u64(n))));
        }
        if let Some(d) = self.durability {
            options.push((2, encoded(|w| w.u8(u8::from(d == Durability::Quorum)))));
        }
        write_options(&mut w, &options);
        w.into_bytes()
    }
}

/// Returns the transaction id of a TxnOpened body.
///
/// Errors: `Incomplete`, `TrailingBytes`, and `InvalidField` for 0 and for 2^63 or more.
pub fn read_opened(body: &[u8]) -> Result<u64> {
    let txn = read_txn(body)?;
    if txn == 0 || txn > i64::MAX as u64 {
        return Err(Error::InvalidField("txn"));
    }
    Ok(txn)
}

/// Returns the `u64` transaction id of a Rollback body.
///
/// Errors: `Incomplete` and `TrailingBytes`.
pub fn read_txn(body: &[u8]) -> Result<u64> {
    whole(body, Reader::u64)
}

/// Returns the one `bytes` field of an AuthChallenge or AuthResponse body.
///
/// Errors: those of the primitives and `TrailingBytes`.
pub fn read_auth(body: &[u8]) -> Result<Vec<u8>> {
    whole(body, |r| r.bytes().map(<[u8]>::to_vec))
}

/// Returns the body of an AuthChallenge or AuthResponse carrying `bytes`.
pub fn auth_body(bytes: &[u8]) -> Vec<u8> {
    let mut w = Writer::new();
    w.bytes(bytes);
    w.into_bytes()
}

/// Returns the `u64` nonce of a Ping or Pong body.
///
/// Errors: `Incomplete` and `TrailingBytes`.
pub fn read_nonce(body: &[u8]) -> Result<u64> {
    whole(body, Reader::u64)
}

/// Returns the body of a Rows message holding `count` rows already encoded as `rows`.
pub fn rows_body(count: u64, rows: &[u8]) -> Vec<u8> {
    let mut w = Writer::new();
    w.uvarint(count);
    w.fixed(rows);
    w.into_bytes()
}

/// A message a client sends, its body read.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientMessage {
    Hello(Box<Hello>),
    /// The SCRAM client-final message.
    AuthResponse(Vec<u8>),
    /// The nonce its Pong repeats.
    Ping(u64),
    Cancel,
    /// The credit it adds to its stream.
    Credit(u32),
    Goodbye,
    Call(Call),
    CallText(TextCall),
    Begin(Begin),
    Commit(Commit),
    /// The transaction it ends.
    Rollback(u64),
    /// A message of the feature `feeds`, its body not read.
    Feeds,
    /// A message of the feature `arrow`, its body not read.
    Arrow,
}

impl ClientMessage {
    /// Returns the message of `kind` whose whole body is `body`.
    ///
    /// Errors: those of the kind's body, `TrailingBytes` for bytes past it, and `WrongDirection`
    /// for a kind a client does not send.
    pub fn read(kind: Kind, body: &[u8]) -> Result<ClientMessage> {
        Ok(match kind {
            Kind::Hello => ClientMessage::Hello(Box::new(Hello::read(body)?)),
            Kind::AuthResponse => ClientMessage::AuthResponse(read_auth(body)?),
            Kind::Ping => ClientMessage::Ping(read_nonce(body)?),
            Kind::Cancel => {
                empty(body)?;
                ClientMessage::Cancel
            }
            Kind::Credit => ClientMessage::Credit(whole(body, Reader::u32)?),
            Kind::Goodbye => {
                empty(body)?;
                ClientMessage::Goodbye
            }
            Kind::Call => ClientMessage::Call(Call::read(body)?),
            Kind::CallText => ClientMessage::CallText(TextCall::read(body)?),
            Kind::Begin => ClientMessage::Begin(Begin::read(body)?),
            Kind::Commit => ClientMessage::Commit(Commit::read(body)?),
            Kind::Rollback => ClientMessage::Rollback(read_txn(body)?),
            Kind::Subscribe | Kind::FeedAck => ClientMessage::Feeds,
            Kind::Append | Kind::AppendData | Kind::AppendEnd => ClientMessage::Arrow,
            Kind::AuthChallenge
            | Kind::Ready
            | Kind::Pong
            | Kind::Push
            | Kind::ResultType
            | Kind::Rows
            | Kind::ArrowSchema
            | Kind::ArrowBatch
            | Kind::End
            | Kind::Error
            | Kind::TxnOpened
            | Kind::FeedSnapshot
            | Kind::FeedSnapshotEnd
            | Kind::FeedChanges => return Err(Error::WrongDirection(kind as u8)),
        })
    }
}

use super::codec::{DecodeError, EncodeError, KeySchema, Reader};
use super::ctor_id::CtorId;
use super::ovarint;
use super::value::Value;

/// A row version's address: a 48-bit page id and a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tid {
    page: u64,
    slot: u16,
}

impl Tid {
    pub const PAGE_LIMIT: u64 = 1 << 48;

    /// Returns `None` when `page` does not fit in 48 bits.
    pub fn new(page: u64, slot: u16) -> Option<Tid> {
        (page < Tid::PAGE_LIMIT).then_some(Tid { page, slot })
    }

    /// Returns the TID of `slot` on this TID's page.
    pub fn at_slot(self, slot: u16) -> Tid {
        Tid { slot, ..self }
    }

    pub fn page(self) -> u64 {
        self.page
    }

    pub fn slot(self) -> u16 {
        self.slot
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: Vec<Value>,
    pub ctor: CtorId,
    pub tid: Tid,
}

impl KeySchema {
    /// Returns the encoding of `key` and constructor `ctor`, the prefix of each entry of both.
    pub fn encode_prefix(&self, key: &[Value], ctor: CtorId) -> Result<Vec<u8>, EncodeError> {
        let mut out = self.encode(key)?;
        ovarint::encode(ctor.get(), &mut out);
        Ok(out)
    }

    pub fn encode_entry(&self, entry: &Entry) -> Result<Vec<u8>, EncodeError> {
        self.encode_keyed(entry).map(|(out, _)| out)
    }

    /// Returns the encoding of `entry` and the length of its key's encoding, which begins it.
    pub fn encode_keyed(&self, entry: &Entry) -> Result<(Vec<u8>, usize), EncodeError> {
        let mut out = self.encode(&entry.key)?;
        let key_len = out.len();
        ovarint::encode(entry.ctor.get(), &mut out);
        out.extend_from_slice(&entry.tid.page.to_be_bytes()[2..]);
        out.extend_from_slice(&entry.tid.slot.to_be_bytes());
        Ok((out, key_len))
    }

    pub fn decode_entry(&self, bytes: &[u8]) -> Result<Entry, DecodeError> {
        let mut r = Reader::new(bytes);
        let key = self.decode_from(&mut r)?;
        let ctor = CtorId::from_raw(ovarint::decode(&mut r)?);
        let mut page = [0; 8];
        for b in &mut page[2..] {
            *b = r.byte()?;
        }
        let slot = u16::from_be_bytes(r.array()?);
        r.finish()?;
        let tid = Tid {
            page: u64::from_be_bytes(page),
            slot,
        };
        Ok(Entry { key, ctor, tid })
    }
}

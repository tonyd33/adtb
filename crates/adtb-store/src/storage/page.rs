use super::crc::crc32c_skipping;
use super::error::Shape;
use super::{Lsn, Pid};

pub(super) const MIN_PAGE_SIZE: u32 = 4096;
pub(super) const MAX_PAGE_SIZE: u32 = 65536;

/// The length of the plaintext page header; kind-specific contents start here.
pub const HEADER_LEN: usize = 24;

#[cfg(test)]
const _: () = assert!(adtb_testkit::damage::HEADER_LEN == HEADER_LEN);

/// The first byte a page change may write: the LSN and checksum are the pager's.
pub const FIRST_EDITABLE: usize = 12;

/// The zeros [`blank`] compares a run of bytes against.
static ZEROS: [u8; 4096] = [0; 4096];

/// Returns whether every byte of `bytes` is zero.
pub(super) fn blank(bytes: &[u8]) -> bool {
    bytes
        .chunks(ZEROS.len())
        .all(|run| run == &ZEROS[..run.len()])
}

const LSN: usize = 0;
const CHECKSUM: usize = 8;
const FORMAT: usize = 12;
const KIND: usize = 14;
const OWNER: usize = 16;
const FLAGS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u16)]
pub enum PageKind {
    HeapFixed = 1,
    HeapSlotted = 2,
    IndexLeaf = 3,
    IndexInner = 4,
    HashBucket = 5,
    FreeSpaceMap = 6,
    VisibilityMap = 7,
    AllocationBitmap = 8,
    CommitLog = 9,
    Catalog = 10,
    Quarantine = 11,
    LsnMap = 12,
    DamageList = 13,
}

impl PageKind {
    pub fn from_u16(v: u16) -> Option<PageKind> {
        use PageKind::*;
        Some(match v {
            1 => HeapFixed,
            2 => HeapSlotted,
            3 => IndexLeaf,
            4 => IndexInner,
            5 => HashBucket,
            6 => FreeSpaceMap,
            7 => VisibilityMap,
            8 => AllocationBitmap,
            9 => CommitLog,
            10 => Catalog,
            11 => Quarantine,
            12 => LsnMap,
            13 => DamageList,
            _ => return None,
        })
    }
}

/// Returns whether `size` is a page size a file may be created with.
pub(super) fn valid_page_size(size: u32) -> bool {
    size.is_power_of_two() && (MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&size)
}

/// Returns the `N` bytes of `bytes` from `at`.
pub(super) fn array_at<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    std::array::from_fn(|i| bytes[at + i])
}

fn u16_at(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(array_at(page, at))
}

pub fn lsn(page: &[u8]) -> Lsn {
    Lsn(u64::from_le_bytes(array_at(page, LSN)))
}

/// Returns the offset and bytes of the LSN field holding `lsn`.
pub(super) fn lsn_field(lsn: Lsn) -> (usize, [u8; 8]) {
    (LSN, lsn.0.to_le_bytes())
}

pub fn format(page: &[u8]) -> u16 {
    u16_at(page, FORMAT)
}

pub fn kind(page: &[u8]) -> u16 {
    u16_at(page, KIND)
}

/// Returns how `page`, of another kind than expected, is out of shape: blank when every byte of
/// it is zero.
pub fn kind_fault(page: &[u8]) -> Shape {
    if blank(page) {
        Shape::Blank
    } else {
        Shape::Kind
    }
}

pub fn owner(page: &[u8]) -> u32 {
    owner_of(page)
}

pub(super) fn owner_of(page: &[u8]) -> u32 {
    u32::from_le_bytes(array_at(page, OWNER))
}

pub fn set_owner(page: &mut [u8], owner: u32) {
    page[OWNER..OWNER + 4].copy_from_slice(&owner.to_le_bytes());
}

/// Flip a bit of the page's owner, which a second flip undoes.
#[cfg(any(test, feature = "testing"))]
pub fn flip_owner(page: &mut [u8]) {
    page[OWNER] ^= 1;
}

pub fn flags(page: &[u8]) -> u16 {
    u16_at(page, FLAGS)
}

/// Returns the bytes that set a page's format, kind and owner, to be written at [`FIRST_EDITABLE`].
pub fn header_edit(format: u16, kind: PageKind, owner: u32, flags: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN - FIRST_EDITABLE);
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(&(kind as u16).to_le_bytes());
    out.extend_from_slice(&owner.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&[0; 2]);
    out
}

fn checksum(pid: Pid, page: &[u8]) -> u32 {
    crc32c_skipping(Some(pid.0), page, CHECKSUM)
}

/// Write the checksum of `page` as page `pid` into its header.
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub fn seal(pid: Pid, page: &mut [u8]) {
    let sum = checksum(pid, page);
    page[CHECKSUM..CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
}

/// Write into the header of `page` a checksum it fails as page `pid`.
pub(super) fn spoil(pid: Pid, page: &mut [u8]) {
    let sum = !checksum(pid, page);
    page[CHECKSUM..CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Valid,
    /// Every byte is zero: the page was never written.
    Blank,
    Corrupt,
}

pub(super) fn verify(pid: Pid, page: &[u8]) -> Verdict {
    let stored = u32::from_le_bytes(array_at(page, CHECKSUM));
    if stored == checksum(pid, page) {
        Verdict::Valid
    } else if blank(page) {
        Verdict::Blank
    } else {
        Verdict::Corrupt
    }
}

/// Panic unless every edit of `edits` writes inside the contents of a page of `size` bytes.
pub(super) fn check_edits<'a>(edits: impl Iterator<Item = &'a super::record::Edit>, size: usize) {
    for e in edits {
        let at = e.offset as usize;
        assert!(
            at >= FIRST_EDITABLE && at + e.bytes.len() <= size,
            "edit of {} bytes at {at} is outside the page's contents",
            e.bytes.len()
        );
    }
}

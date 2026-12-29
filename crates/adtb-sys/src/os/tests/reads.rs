//! A read either backend runs over a device that moves fewer bytes than asked.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use super::files::{Files, fill};
use super::{Outcome, Step, Work};
use crate::runtime::{AlignedBuf, Done};

const BLOCK: usize = 512;

/// A file of `len` bytes, each telling its block, on a device that moves at most `most` bytes.
struct Device {
    len: usize,
    most: usize,
}

impl Device {
    fn byte(at: usize) -> u8 {
        (at / BLOCK + 1) as u8
    }
}

impl FileExt for Device {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let from = offset as usize;
        assert!(
            from.is_multiple_of(BLOCK),
            "a direct read starts at a block"
        );
        let n = self.len.saturating_sub(from).min(buf.len()).min(self.most);
        for (i, b) in buf[..n].iter_mut().enumerate() {
            *b = Device::byte(from + i);
        }
        Ok(n)
    }

    fn write_at(&self, _: &[u8], _: u64) -> io::Result<usize> {
        unreachable!("only read")
    }
}

/// Returns what the ring's read step makes of `device`'s answers, attempt after attempt.
fn ringed(device: &Device, len: usize) -> (AlignedBuf, usize) {
    let files = Files::new(std::env::temp_dir(), None);
    let file = Arc::new(File::open("/dev/null").expect("open"));
    let mut work = Work::Read {
        file,
        offset: 0,
        buf: AlignedBuf::zeroed(len),
        held: 0,
    };
    loop {
        let Work::Read { buf, held, .. } = &mut work else {
            unreachable!("a read stays one")
        };
        let n = device
            .read_at(&mut buf[*held..], *held as u64)
            .expect("read");
        match work.finish(&files, i32::try_from(n).expect("a count")) {
            Step::Again(next) => work = next,
            Step::Complete(Outcome { buf, result }) => {
                let Ok(Done::Read(n)) = result else {
                    panic!("a read completes as {result:?}")
                };
                return (buf.expect("a read returns its buffer"), n);
            }
        }
    }
}

/// Space: each file length to 4 blocks and a part of one, each count a device moves at most, a
/// read of 1 to 4 blocks, by the pool's loop and by the ring's.
#[test]
#[cfg_attr(miri, ignore = "Miri runs no io_uring step")]
fn a_read_goes_on_until_it_is_whole_or_meets_the_end_of_the_file() {
    let mut continued = 0;
    for len in (0..=4 * BLOCK).step_by(BLOCK / 2) {
        for most in (1..=4).map(|k| k * BLOCK) {
            for asked in (1..=4).map(|k| k * BLOCK) {
                let device = Device { len, most };
                let mut buf = AlignedBuf::zeroed(asked);
                let n = fill(&device, 0, &mut buf).expect("read");
                let expected: Vec<u8> = (0..asked)
                    .map(|at| if at < len { Device::byte(at) } else { 0 })
                    .collect();
                for (by, buf, n) in [("pool", buf, n), {
                    let (buf, n) = ringed(&device, asked);
                    ("ring", buf, n)
                }] {
                    let what = format!("{by}: {asked} of {len} bytes, {most} at most");
                    assert_eq!(asked.min(len), n, "{what}");
                    assert_eq!(expected, buf.to_vec(), "{what}");
                }
                continued += usize::from(asked.min(len) > most);
            }
        }
    }
    assert!(
        continued >= 20,
        "{continued} reads took more than one attempt"
    );
}

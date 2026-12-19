use super::{Directory, Root, directory_capacity};
use crate::mvcc::Xid;
use crate::storage::Pid;

#[test]
fn root_and_directory_round_trip() {
    let mut page = vec![0; 4096];
    let root = Root {
        reserved: Xid::from_raw(5000),
        resolved: Xid::from_raw(4000),
        bound: Xid::from_raw(17),
        first_directory: Pid::from_raw(9),
    };
    root.write(&mut page);
    assert_eq!(Ok(root), Root::read(&page));
    let cap = directory_capacity(page.len());
    assert_eq!((4096 - 40) / 16, cap);
    let dir = Directory {
        pid: Pid::from_raw(9),
        next: Some(Pid::from_raw(31)),
        entries: (0..cap as u64)
            .map(|n| (n * 3, Pid::from_raw(100 + n)))
            .collect(),
    };
    dir.write(&mut page);
    assert_eq!(Ok(dir), Directory::read(Pid::from_raw(9), &page));
    let empty = Directory {
        pid: Pid::from_raw(9),
        next: None,
        entries: Vec::new(),
    };
    empty.write(&mut page);
    assert_eq!(Ok(empty), Directory::read(Pid::from_raw(9), &page));
}

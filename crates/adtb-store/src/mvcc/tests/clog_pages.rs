use super::{Directory, Root, directory_capacity};
use crate::mvcc::Xid;
use crate::storage::Pid;

#[test]
fn root_and_directory_round_trip() {
    let mut page = vec![0; 4096];
    let root = Root {
        reserved: Xid(5000),
        resolved: Xid(4000),
        bound: Xid(17),
        first_directory: Pid(9),
    };
    root.write(&mut page);
    assert_eq!(Ok(root), Root::read(&page));
    let cap = directory_capacity(page.len());
    assert_eq!((4096 - 40) / 16, cap);
    let dir = Directory {
        pid: Pid(9),
        next: Some(Pid(31)),
        entries: (0..cap as u64).map(|n| (n * 3, Pid(100 + n))).collect(),
    };
    dir.write(&mut page);
    assert_eq!(Ok(dir), Directory::read(Pid(9), &page));
    let empty = Directory {
        pid: Pid(9),
        next: None,
        entries: Vec::new(),
    };
    empty.write(&mut page);
    assert_eq!(Ok(empty), Directory::read(Pid(9), &page));
}

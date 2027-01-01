#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadId(u64);

impl ThreadId {
    /// Returns the thread id `raw` names, whether or not a runtime started that thread.
    pub const fn from_raw(raw: u64) -> ThreadId {
        ThreadId(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(u32);

impl FileId {
    /// Returns the file id `raw` names, whether or not a runtime opened that file.
    pub const fn from_raw(raw: u32) -> FileId {
        FileId(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A directory held open, that [`Op::Beneath`](super::Op::Beneath) resolves paths from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootId(pub FileId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SocketId(u32);

impl SocketId {
    /// Returns the id of the socket a runtime opened `index`th.
    ///
    /// Panics:
    /// - `index` is 2^32 or more.
    pub fn new(index: usize) -> SocketId {
        SocketId(u32::try_from(index).expect("a process opens fewer than 2^32 sockets"))
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

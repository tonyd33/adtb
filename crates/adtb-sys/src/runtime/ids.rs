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

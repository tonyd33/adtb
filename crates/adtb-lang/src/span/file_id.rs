#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(u32);

impl FileId {
    pub const PRELUDE: FileId = FileId(u32::MAX);
    pub const ENGINE: FileId = FileId(u32::MAX - 1);
    /// The file of the header a module with no declarations is built from.
    pub const EMPTY_MODULE: FileId = FileId(u32::MAX - 2);
    /// The file a build reads first.
    pub const FIRST: FileId = FileId(0);

    /// Returns the id of the file at `position` among the files a build reads. Panics at
    /// 2^32 - 3 and past it, where the ids of the engine's own files begin.
    ///
    /// Preconditions: `position` is below 2^32 - 3.
    pub fn at(position: usize) -> FileId {
        match u32::try_from(position) {
            Ok(raw) if raw < FileId::EMPTY_MODULE.0 => FileId(raw),
            _ => panic!("a build reads fewer files than the ids below the engine's own"),
        }
    }

    /// Returns the file id `raw` names, whether or not a build reads that file.
    pub const fn from_raw(raw: u32) -> FileId {
        FileId(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    /// Returns whether the file holds the engine's own declarations, the prelude's included.
    pub fn is_engine(self) -> bool {
        self == FileId::PRELUDE || self == FileId::ENGINE
    }
}

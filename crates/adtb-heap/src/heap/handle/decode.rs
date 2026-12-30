use std::borrow::Cow;

use super::*;
use crate::heap::row::Failed;
use crate::steps::{Judging, Step};

/// Why a stored row does not decode.
pub(in crate::heap) enum Bad {
    /// Bytes on the version's heap page.
    Page,
    /// The pointer in `version`, a version on the heap page, to a value its chunks do not hold.
    Pointer { version: Vec<u8> },
    /// The chunk of an out-of-line value at `at`, holding `tuple`, where its decode stopped.
    Value {
        at: Tid,
        tuple: Vec<u8>,
        cause: Undecoded,
    },
}

impl Heap {
    /// Release `held`, then refuse what `bad` blames: page `pid` as [`Heap::refuse_row`] does, or
    /// the page of the value's chunk. Returns `Ok` when that page changed since, for the
    /// caller to read it again.
    ///
    /// Precondition: `held` is every latch the caller holds.
    pub(in crate::heap) fn refuse_bad<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        held: impl Sized,
        bad: Bad,
    ) -> Result<(), PageError> {
        drop(held);
        pager.steps().at(Step::Judging(Judging::Row));
        match bad {
            Bad::Page => self.refuse_row(pager, pid, ()),
            Bad::Pointer { version } => self.refuse_pointer(pager, pid, &version),
            Bad::Value { at, tuple, cause } => self.large.refuse_tuple(pager, at, &tuple, cause),
        }
    }

    /// Returns how `page` is out of shape when it is a page of a heap kind this heap owns that
    /// [`Heap::page`] makes no heap page of.
    pub(in crate::heap) fn fault(&self, page: &impl Owned) -> Option<Shape> {
        Kinded::of(page)
            .filter(|k| k.owner() == self.id)?
            .framed()
            .err()
    }

    /// Release `held`, then refuse page `pid` as out of the shape [`Heap::fault`] finds under its
    /// exclusive latch. Returns `Ok` when it finds none: the caller reads the page again.
    ///
    /// Precondition: `held` is every latch the caller holds on `pid`.
    pub(in crate::heap) fn refuse_fault<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        held: impl Sized,
    ) -> Result<(), PageError> {
        drop(held);
        let judge = |p: &PageExclusive<'_, R>| self.fault(p);
        pager.refuse_if(pid, judge).map_or(Ok(()), Err)
    }

    /// Release `held`, then refuse page `pid` as [`Shape::Row`] when, under its exclusive latch,
    /// it is a page of the heap holding a version whose bytes on the page do not decode. Returns
    /// `Ok` when the page changed since: the caller reads it again.
    ///
    /// Precondition: `held` is every latch the caller holds on `pid`.
    pub(in crate::heap) fn refuse_row<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        held: impl Sized,
    ) -> Result<(), PageError> {
        drop(held);
        let judge = |p: &PageExclusive<'_, R>| {
            let page = self.page(p).ok().flatten()?;
            (0..page.slot_count()).find_map(|slot| {
                let Slot::Normal { at, .. } = page.get(slot) else {
                    return None;
                };
                self.on_page(&page[at]).err().map(Shape::Row)
            })
        };
        pager.refuse_if(pid, judge).map_or(Ok(()), Err)
    }

    /// Refuse page `pid` as [`Shape::Row`] of [`Undecoded::Pointer`] when, under its exclusive
    /// latch, it is a page of the heap with a version holding the bytes `version`. Returns `Ok`
    /// when none does: the caller reads it again.
    ///
    /// Precondition: the caller holds no latch on `pid`.
    fn refuse_pointer<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        version: &[u8],
    ) -> Result<(), PageError> {
        let judge = |p: &PageExclusive<'_, R>| {
            let page = self.page(p).ok().flatten()?;
            (0..page.slot_count())
                .any(|slot| matches!(page.get(slot), Slot::Normal { at, .. } if page[at.clone()] == *version))
                .then_some(Shape::Row(Undecoded::Pointer))
        };
        pager.refuse_if(pid, judge).map_or(Ok(()), Err)
    }

    /// Fail with why the bytes of `version` do not decode. Out-of-line values are not read.
    fn on_page(&self, version: &[u8]) -> Result<(), Undecoded> {
        let layout = &self.layout;
        let body = version.get(HEADER_LEN..).ok_or(Undecoded::Cut)?;
        let (fixed, stored) = layout.split(body)?;
        layout.check(fixed, &stored)
    }

    /// Returns the row of `version` and the pointers of its out-of-line values, or why the row
    /// does not decode.
    pub(in crate::heap) fn decode<R: Runtime>(
        &self,
        pager: &Pager<R>,
        version: &[u8],
    ) -> Result<Result<Decoded, Bad>, PageError> {
        let layout = &self.layout;
        let split = version.get(HEADER_LEN..).map(|body| layout.split(body));
        let Some(Ok((fixed, stored))) = split else {
            return Ok(Err(Bad::Page));
        };
        let mut vars = Vec::with_capacity(stored.len());
        let mut pointers = Vec::new();
        for s in &stored {
            match *s {
                Stored::Inline(b) => vars.push(Cow::Borrowed(b)),
                Stored::Out(p) => {
                    pointers.push(p);
                    let Ok(value) = self.large.read(pager, p)? else {
                        let version = version.to_vec();
                        return Ok(Err(Bad::Pointer { version }));
                    };
                    vars.push(Cow::Owned(value));
                }
            }
        }
        let failed = match layout.decode(fixed, &vars) {
            Ok(row) => return Ok(Ok((row, pointers))),
            Err(failed) => failed,
        };
        Ok(Err(match failed {
            Failed::Var { var, at, cause } => match stored[var] {
                Stored::Out(pointer) => {
                    let found = self.large.holding(pager, pointer, at)?;
                    let (at, tuple) = found.unwrap_or((pointer.first, Vec::new()));
                    Bad::Value { at, tuple, cause }
                }
                Stored::Inline(_) => Bad::Page,
            },
            Failed::Fixed(_) => Bad::Page,
        }))
    }

    /// Returns the pointer of every out-of-line value a version on `page` holds, or why the row of
    /// one does not decode.
    pub(super) fn held_on(&self, page: HeapPage<'_>) -> Result<Vec<Pointer>, Undecoded> {
        let mut held = Vec::new();
        for slot in 0..page.slot_count() {
            if let Slot::Normal { at, .. } = page.get(slot) {
                held.extend(self.pointers(&page[at])?);
            }
        }
        Ok(held)
    }

    pub(super) fn pointers(&self, version: &[u8]) -> Result<Vec<Pointer>, Undecoded> {
        let body = version.get(HEADER_LEN..).ok_or(Undecoded::Cut)?;
        let (_, stored) = self.layout.split(body)?;
        Ok(stored
            .into_iter()
            .filter_map(|s| match s {
                Stored::Out(p) => Some(p),
                Stored::Inline(_) => None,
            })
            .collect())
    }

    /// Returns the versions on `page`, page `pid` of the heap, in slot order, or why the row of
    /// one does not decode.
    pub(in crate::heap) fn versions_on<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        page: HeapPage<'_>,
    ) -> Result<Result<Vec<Version>, Bad>, PageError> {
        self.versions_where(pager, pid, page, |_| Ok(true))
    }

    /// Returns the versions on `page` as [`Heap::versions_on`] does, those alone whose bytes
    /// `wanted` holds of, reading no more of another than `wanted` does.
    pub(super) fn versions_where<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        page: HeapPage<'_>,
        wanted: impl Fn(&[u8]) -> Result<bool, Undecoded>,
    ) -> Result<Result<Vec<Version>, Bad>, PageError> {
        let mut found = Vec::new();
        for slot in 0..page.slot_count() {
            let Slot::Normal { flags, at } = page.get(slot) else {
                continue;
            };
            let bytes = &page[at];
            match wanted(bytes) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return Ok(Err(Bad::Page)),
            }
            let (row, _) = match self.decode(pager, bytes)? {
                Ok(decoded) => decoded,
                Err(bad) => return Ok(Err(bad)),
            };
            found.push(Version {
                tid: tid(pid, slot),
                header: Header::read(bytes),
                flags,
                row,
            });
        }
        Ok(Ok(found))
    }

    /// Returns each chunk an out-of-line pointer of a version on page `pid`, or a chunk of its
    /// value, names on a page whose header claims the store but which holds no chunk there in
    /// the role named, with the page holding the pointer, when the two pages differ. Refuse
    /// nothing.
    pub fn chunks_named_unheld<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
    ) -> Result<Vec<(Tid, Pid)>, PageError> {
        let pointers = match HeapPage::any(&pager.read(pid)?) {
            Some(page) if page.owner() == self.id => self.held_on(page).unwrap_or_default(),
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        for p in pointers {
            if let Some((t, namer)) = self.large.named_unheld(pager, p)? {
                let namer = namer.map_or(pid, Pid::of);
                if namer.get() != t.page() {
                    out.push((t, namer));
                }
            }
        }
        Ok(out)
    }

    /// Refuse what [`Heap::refuse_bad`] blames when a version on page `pid` holds a row that does
    /// not decode. A page that is not a page of this heap with sound slots is skipped.
    pub fn check_rows<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<(), PageError> {
        self.viewed(pager, Pager::read, pid, |page| {
            match page.filter(|p| p.check().is_empty()) {
                Some(page) => Ok(self.versions_on(pager, pid, page)?.map(drop)),
                None => Ok(Ok(())),
            }
        })
    }
}

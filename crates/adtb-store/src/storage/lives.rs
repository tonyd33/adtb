//! The lives of the file's log: each open that writes appends its log under a number of its own,
//! and the file lists the numbers with where each began and ended, on a chain of pages the header
//! names the newest of. Recovery proves the log without the list.

use crate::runtime::Runtime;

use super::block::{LogFinding, LogProblem};
use super::error::{Damage, Shape};
use super::page::{self, HEADER_LEN, PageKind};
use super::pager::{PageError, Pager};
use super::record::{Begun, Malformed, Reader};
use super::{Life, Lsn, Pid, Position};

const FORMAT: u16 = 1;
/// The words before the entries: the page before, the entries held and whether lives are forgotten.
const HEAD: usize = 3;
/// The words of an entry.
const ENTRY: usize = 4;
/// The most pages the list takes: past it the entries of the oldest are dropped.
const PAGES: usize = 64;

/// A life of the file's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lived {
    life: Life,
    epoch: u64,
    start: Lsn,
    /// [`Lsn::MIN`] until the life after it begins.
    end: Lsn,
}

/// The list of lives as its pages hold it.
#[derive(Clone, Debug, Default)]
pub(super) struct Lives {
    /// The pages of the list, the oldest first.
    pages: Vec<Pid>,
    /// The pages older than `pages`, past the bound, whose lives are forgotten: the next write of
    /// the list frees them.
    past: Vec<Pid>,
    /// How many of `pages`, from the oldest, are known to be full, each life of them ended.
    full: usize,
    /// The read refused of the page that the oldest of `pages` goes on naming. Nothing writes that
    /// page.
    lost: Option<PageError>,
    /// The entries of `pages`, the oldest first.
    lived: Vec<Lived>,
    /// Whether a life older than some listed is on no page of the list.
    forgot: bool,
}

/// Returns what a page of the list holds as [`encode`] takes it.
fn decode(page: &[u8]) -> Result<(Pid, bool, Vec<Lived>), Shape> {
    if page::kind(page) != PageKind::Lives as u16 {
        return Err(page::kind_fault(page));
    }
    let mut r = Reader::new(&page[HEADER_LEN..]);
    let mut read = || {
        let (older, n, forgot) = (r.pid()?, r.u64()?, r.u64()? != 0);
        let mut lived = Vec::new();
        for _ in 0..n {
            lived.push(Lived {
                life: r.life()?,
                epoch: r.u64()?,
                start: r.lsn()?,
                end: r.lsn()?,
            });
        }
        Ok((older, forgot, lived))
    };
    read().map_err(|_: Malformed| Shape::Frame)
}

/// Make `page` list `lived` after the page `older`, `forgot` telling whether older lives are
/// forgotten.
fn encode(page: &mut [u8], older: Pid, forgot: bool, lived: &[Lived]) {
    let head = [older.get(), lived.len() as u64, u64::from(forgot)];
    let entries = lived
        .iter()
        .flat_map(|e| [e.life.get(), e.epoch, e.start.get(), e.end.get()]);
    page[HEADER_LEN..].fill(0);
    let words = page[HEADER_LEN..].as_chunks_mut::<8>().0.iter_mut();
    for (to, word) in words.zip(head.into_iter().chain(entries)) {
        *to = word.to_le_bytes();
    }
}

impl Lives {
    pub(super) fn new(newest: Pid) -> Lives {
        Lives {
            pages: Vec::from_iter(Some(newest).filter(|&p| p != Pid::NONE)),
            ..Lives::default()
        }
    }

    /// End the last life listed and list the one `opened` begins at `start` after it.
    fn begin(&mut self, opened: Begun, start: Lsn) {
        if opened.prev != Life::NONE {
            match self.lived.last_mut().filter(|l| l.life == opened.prev) {
                Some(last) => last.end = opened.ended,
                None => {
                    self.forgot = true;
                    // It holds no LSN here, and says where that life ended to the page that lists it.
                    self.lived.push(Lived {
                        life: opened.prev,
                        epoch: opened.epoch,
                        start: opened.ended,
                        end: opened.ended,
                    });
                }
            }
        }
        self.lived.push(Lived {
            life: opened.life,
            epoch: opened.epoch,
            start,
            end: Lsn::MIN,
        });
    }

    /// Returns whether a life older than some listed is not listed.
    fn forgets(&self) -> bool {
        self.forgot || self.lost.is_some()
    }

    /// Returns which life listed is the first of the file's epoch.
    fn of_epoch(&self) -> Option<usize> {
        let epoch = self.lived.last()?.epoch;
        self.lived.iter().position(|l| l.epoch == epoch)
    }

    /// Returns the finding of the first life of `held`, each with the LSN of a block of it, that is
    /// not one of the file's, none while the list has forgotten some.
    fn other_life(&self, held: &[(Lsn, Life)]) -> Option<LogFinding> {
        let listed = |life| self.forgets() || self.lived.iter().any(|l| l.life == life);
        let &(lsn, found) = held.iter().find(|&&(_, life)| !listed(life))?;
        let ours = self.lived.last()?.life;
        let problem = LogProblem::OtherLife { ours, found };
        Some(LogFinding { lsn, problem })
    }
}

/// Read the list whose newest page is `next` up to the first page `read` refuses, and list after it
/// the lives of `begun`, each with where it starts and the one before the next, that began after the
/// last listed. `room` is how many a page takes. A life two pages list, as an open refused the read
/// of the older leaves it, started where the older says and ended where the newer does, which then
/// goes on from the older one and forgets nothing between them.
fn list(
    mut next: Pid,
    room: usize,
    begun: &[(Lsn, Begun)],
    read: impl Fn(Pid) -> Result<(Pid, bool, Vec<Lived>), PageError>,
) -> Lives {
    let mut lives = Lives {
        forgot: next == Pid::NONE,
        ..Lives::default()
    };
    while next != Pid::NONE && !lives.pages.contains(&next) && !lives.past.contains(&next) {
        let (older, forgot, mut lived) = match read(next) {
            Ok(page) => page,
            Err(e) => {
                lives.lost = Some(e);
                lives.past.clear();
                break;
            }
        };
        if lives.pages.len() == PAGES {
            lives.forgot = true;
            lives.past.push(next);
            next = older;
            continue;
        }
        // The newer page may list the life before those it shares, which a page older still ends in.
        let goes_on = lived.iter().position(|l| {
            let twice = lives.lived.iter_mut().take(2).find(|n| n.life == l.life);
            twice
                .map(|n| (n.epoch, n.start) = (l.epoch, l.start))
                .is_some()
        });
        lived.truncate(goes_on.unwrap_or(lived.len()));
        lives.forgot = forgot || lives.forgot && goes_on.is_none();
        let ended = lived.last().is_some_and(|l| l.end != Lsn::MIN);
        lives.full = if ended && lived.len() == room {
            lives.full + 1
        } else {
            0
        };
        lives.pages.insert(0, next);
        lives.lived.splice(0..0, lived);
        next = older;
    }
    let last = lives.lived.last().map(|l| l.life);
    let listed = begun.iter().rposition(|(_, o)| Some(o.life) == last);
    for &(start, opened) in &begun[listed.map_or(0, |at| at + 1)..] {
        lives.begin(opened, start);
    }
    lives
}

impl<R: Runtime> Pager<R> {
    /// Returns the newest page of the list, the one refused when no other is newer, `Pid::NONE`
    /// before it exists.
    pub fn lives_page(&self) -> Pid {
        let lives = self.lives().lock(self.rt());
        let lost = lives.lost.map(|e| e.pid);
        lives.pages.last().copied().or(lost).unwrap_or(Pid::NONE)
    }

    /// Returns how many lives a page of the list takes.
    fn lives_room(&self) -> usize {
        ((self.page_size() - HEADER_LEN) / 8 - HEAD) / ENTRY
    }

    /// Returns whether `pid` is a page of the list, or one a read of this open refused.
    pub(super) fn lists_lives(&self, pid: Pid) -> bool {
        let lives = self.lives().lock(self.rt());
        lives.pages.contains(&pid) || lives.lost.is_some_and(|e| e.pid == pid)
    }

    /// Returns the read of a page of the list this open was refused, and the LSN the lives left
    /// listed start at.
    pub fn unread_lives(&self) -> Option<(PageError, Lsn)> {
        let lives = self.lives().lock(self.rt());
        let from = lives.lived.first().map_or(Lsn::MIN, |l| l.start);
        lives.lost.map(|e| (e, from))
    }

    /// Returns the finding of the first life of `held` that is not one of the file's, as its list
    /// lies on the device before the log is replayed, which `begun` goes on. Reads the file and
    /// writes nothing.
    pub(super) fn foreign_life(
        &self,
        newest: Pid,
        begun: &[(Lsn, Begun)],
        held: &[(Lsn, Life)],
    ) -> Option<LogFinding> {
        held.first()?;
        let lives = list(newest, self.lives_room(), begun, |pid| {
            let size = self.page_size();
            let at = pid.get() * size as u64;
            let refused = |damage| PageError { pid, damage };
            let (page, _) = (self.io(|d| d.read(self.data(), at, size)))
                .map_err(|_| refused(Damage::Unreadable))?;
            if page::verify(pid, &page) != page::Verdict::Valid {
                return Err(refused(Damage::Checksum));
            }
            decode(&page).map_err(|shape| refused(Damage::Shape(shape)))
        });
        lives.other_life(held)
    }

    /// Read the list into memory, each page of it as the pool holds it. Returns what
    /// [`Pager::foreign_life`] does of it.
    pub(super) fn load_lives(
        &self,
        begun: &[(Lsn, Begun)],
        held: &[(Lsn, Life)],
    ) -> Option<LogFinding> {
        let read = |pid| self.read_decoded(pid, decode);
        let listed = list(self.lives_page(), self.lives_room(), begun, read);
        let mut lives = self.lives().lock(self.rt());
        *lives = listed;
        lives.other_life(held)
    }

    /// Write what changed of the list in memory to its pages, from the first page not full on. Past
    /// the bound the lives of the oldest page are forgotten and every page is written, the pages past
    /// it freed with the write that stops naming them. A failure leaves the list in memory, and the next open finds that its pages lack a life.
    ///
    /// Precondition: no other thread reads or writes the list.
    pub(super) fn write_lives(&self) -> Result<(), PageError> {
        let mut lives = self.lives().lock(self.rt()).clone();
        let room = self.lives_room();
        let mut first = lives.full.min(lives.pages.len().saturating_sub(1));
        let most = (PAGES - usize::from(lives.lost.is_some())) * room;
        let past = lives.lived.len().saturating_sub(most);
        if past > 0 || !lives.past.is_empty() {
            lives.lived.drain(..past.next_multiple_of(room));
            (first, lives.forgot) = (0, true);
        }
        let pages = lives.pages.len().max(lives.lived.len().div_ceil(room));
        let mut held = lives.lived.chunks(room).skip(first);
        for at in first..pages {
            let lived = held.next().unwrap_or_default();
            let mut new = self.reserve();
            if at == 0 {
                lives.past.drain(..).for_each(|pid| new.free(pid));
            }
            if at == lives.pages.len() {
                lives.pages.push(new.page(FORMAT, PageKind::Lives, 0)?);
            }
            let older = at.checked_sub(1).map(|at| lives.pages[at]);
            let older = older.or(lives.lost.map(|e| e.pid)).unwrap_or(Pid::NONE);
            self.update_with(new, &[lives.pages[at]], |held| {
                encode(held[0], older, lives.forgot, lived);
            })?;
        }
        lives.full = lives.lived.len() / room;
        *self.lives().lock(self.rt()) = lives;
        Ok(())
    }

    /// Give a new file its list, of the life that ended at `after` when given and the one `opened`
    /// begins. A life of no number says before them that the lives before `after` are not listed.
    pub(super) fn create_lives(
        &self,
        after: Option<Position>,
        opened: Begun,
    ) -> Result<(), PageError> {
        let mut lives = Lives::default();
        if let Some(at) = after {
            let start = Lsn::MIN;
            let ended = |life, epoch, end| Lived {
                life,
                epoch,
                start,
                end,
            };
            lives.lived = vec![
                ended(Life::NONE, 0, start),
                ended(at.life, at.epoch, at.lsn),
            ];
        }
        lives.begin(opened, Lsn::MIN);
        *self.lives().lock(self.rt()) = lives;
        self.write_lives()
    }

    /// List the lives of `source` before those of this new file's epoch, in place of the others it
    /// lists, and force a header copy naming the list.
    ///
    /// Preconditions: each epoch of `source` is below this file's own, this
    /// file has listed no more than a page, and no other thread reads or writes its list.
    pub fn continue_lives(&self, source: &Pager<R>) -> Result<(), PageError> {
        let end = source.durable();
        let listed = source.lives().lock(source.rt()).clone();
        let (forgot, mut before) = (listed.forgets(), listed.lived);
        if let Some(last) = before.last_mut() {
            last.end = end;
        }
        {
            let mut lives = self.lives().lock(self.rt());
            let epoch = lives.lived.last().map(|l| l.epoch);
            before.extend(lives.lived.iter().filter(|l| Some(l.epoch) == epoch));
            (lives.lived, lives.forgot) = (before, forgot);
        }
        self.write_lives()?;
        self.flush_log();
        self.write_header(None);
        Ok(())
    }

    /// Returns the position of `lsn`: of the last life that began before it, else of the current, or
    /// of no life when the one it is of may be forgotten.
    pub fn position(&self, lsn: Lsn) -> Position {
        let mut at = self.log().position_after(0);
        at.lsn = lsn;
        let lives = self.lives().lock(self.rt());
        if let Some(l) = lives.lived.iter().rfind(|l| l.start < lsn) {
            (at.epoch, at.life) = (l.epoch, l.life);
        } else if lives.forgets() {
            at.life = Life::NONE;
        }
        at
    }

    /// Returns whether `at` lies in a life listed, at or before its end, `None` when the list does
    /// not hold its life and has forgotten some.
    pub fn on_history(&self, at: Position) -> Option<bool> {
        let end = self.durable();
        let lives = self.lives().lock(self.rt());
        let held = lives.lived.iter().rposition(|l| l.life == at.life);
        let Some(i) = held else {
            let forgot = lives.forgets() || lives.lived.iter().any(|l| l.life == Life::NONE);
            return (!forgot).then_some(false);
        };
        let l = lives.lived[i];
        let end = match lives.lived.get(i + 1) {
            None => end,
            Some(_) if l.start == l.end && lives.forgets() => return None,
            Some(_) => l.end,
        };
        Some(l.epoch == at.epoch && l.start <= at.lsn && at.lsn <= end)
    }

    /// Returns whether the block of `life` that ends at `end` is of the file's own log, `None` when
    /// the list has forgotten the life that held it.
    pub(super) fn held(&self, life: Life, end: Lsn) -> Option<bool> {
        let at = self.position(end).life;
        let lives = self.lives().lock(self.rt());
        let first = lives.lived.first();
        let held = at == life || first.is_some_and(|l| l.life == life && end <= l.end);
        (held || at != Life::NONE).then_some(held)
    }

    /// Returns an LSN at or before the start of the log of the file's epoch: where its first life
    /// starts, or 0 when the list may have forgotten that life.
    pub(super) fn epoch_start(&self) -> Lsn {
        let lives = self.lives().lock(self.rt());
        match lives.of_epoch() {
            Some(0) if lives.forgets() => Lsn::MIN,
            first => first.map_or(Lsn::MIN, |at| lives.lived[at].start),
        }
    }

    /// Returns whether the file goes on, in a log of its own, from the file a compaction replaced.
    pub(super) fn compacted(&self) -> bool {
        let lives = self.lives().lock(self.rt());
        let Some((at, older)) = lives.of_epoch().map(|at| (at, &lives.lived[..at])) else {
            return false;
        };
        let restored = matches!(older, [.., dumped, _] if dumped.life == Life::NONE);
        at > 0 && lives.lived[at].start == Lsn::MIN && !restored
    }
}

#[cfg(test)]
#[path = "tests/lives.rs"]
mod tests;

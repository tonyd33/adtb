//! The lives of the file's log: each open that writes appends its log under a number of its own,
//! and the file lists the numbers with where each began and ended, on a chain of pages the header
//! names the newest of. Recovery proves the log without the list.

use std::collections::BTreeMap;

use crate::runtime::Runtime;

use super::block::{LogFinding, LogProblem};
use super::error::Shape;
use super::page::{self, HEADER_LEN, PageKind};
use super::pager::{PageError, Pager};
use super::record::{Begun, Malformed, Reader};
use super::{Life, Lsn, Pid, Position, Reservation};

const FORMAT: u16 = 1;
/// The words before the entries: the page before, the entries held and whether lives are forgotten.
const HEAD: usize = 3;
/// The words of an entry.
const ENTRY: usize = 4;
/// The most pages the list takes: past it the oldest is written over.
const PAGES: usize = 64;

/// A life of the file's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lived {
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
    /// The page a read refused that the oldest of `pages` goes on naming.
    lost: Option<Pid>,
    /// The entries of `pages`, the oldest first; every page but the newest is full.
    lived: Vec<Lived>,
    /// Whether a life older than some listed is not listed.
    forgot: bool,
    /// The first of `lived` the pages may not hold as it is.
    changed: usize,
}

struct Listed {
    older: Pid,
    forgot: bool,
    lived: Vec<Lived>,
}

fn decode(page: &[u8]) -> Result<Listed, Shape> {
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
        Ok(Listed {
            older,
            forgot,
            lived,
        })
    };
    read().map_err(|_: Malformed| Shape::Frame)
}

fn encode(page: &mut [u8], l: &Listed) {
    let entries =
        (l.lived.iter()).flat_map(|e| [e.life.get(), e.epoch, e.start.get(), e.end.get()]);
    let head = [l.older.get(), l.lived.len() as u64, u64::from(l.forgot)];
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
        match self.lived.last_mut() {
            Some(last) if last.life == opened.prev && last.life != Life::NONE => {
                last.end = opened.ended;
            }
            _ => self.forgot |= opened.prev != Life::NONE,
        }
        self.lived.push(Lived {
            life: opened.life,
            epoch: opened.epoch,
            start,
            end: Lsn::MIN,
        });
    }

    /// Returns the finding of the first life of `held`, each with the LSN of a block of it, that is
    /// not one of the file's, none while the list has forgotten some.
    fn other_life(&self, held: &BTreeMap<Life, Lsn>) -> Option<LogFinding> {
        let listed = |life| self.lived.iter().any(|l| l.life == life);
        let other = held
            .iter()
            .filter(|&(&life, _)| !self.forgot && !listed(life));
        let (&found, &lsn) = other.min_by_key(|&(_, lsn)| lsn)?;
        let ours = self.lived.last()?.life;
        let problem = LogProblem::OtherLife { ours, found };
        Some(LogFinding { lsn, problem })
    }
}

/// Read the list whose newest page is `next` up to the first page `read` refuses,
/// which forgets it with every older one, and list after it the lives of `begun`, each with
/// where it starts and the one before the next, that began after the last listed.
fn list(mut next: Pid, begun: &[(Lsn, Begun)], read: impl Fn(Pid) -> Option<Listed>) -> Lives {
    let mut lives = Lives {
        forgot: next == Pid::NONE,
        ..Lives::default()
    };
    while next != Pid::NONE && lives.pages.len() < PAGES {
        let Some(listed) = read(next) else {
            (lives.lost, lives.forgot) = (Some(next), true);
            break;
        };
        lives.pages.insert(0, next);
        lives.lived.splice(0..0, listed.lived);
        lives.forgot |= listed.forgot;
        next = listed.older;
    }
    lives.changed = lives.lived.len().saturating_sub(1);
    let last = lives.lived.last().map(|l| l.life);
    let listed = begun.iter().rposition(|(_, o)| Some(o.life) == last);
    for &(start, opened) in &begun[listed.map_or(0, |at| at + 1)..] {
        lives.begin(opened, start);
    }
    lives
}

impl<R: Runtime> Pager<R> {
    /// Returns the newest page of the list, `Pid::NONE` before it exists.
    pub fn lives_page(&self) -> Pid {
        let lives = self.lives().lock(self.rt());
        lives.pages.last().copied().unwrap_or(Pid::NONE)
    }

    /// Returns whether `pid` is a page of the list, or one a read of this open refused.
    pub(super) fn lists_lives(&self, pid: Pid) -> bool {
        let lives = self.lives().lock(self.rt());
        lives.pages.contains(&pid) || lives.lost == Some(pid)
    }

    /// Returns the finding of the first life of `held` that is not one of the file's, as its list
    /// lies on the device before the log is replayed, which `begun` goes on. Reads the file and
    /// writes nothing.
    pub(super) fn foreign_life(
        &self,
        newest: Pid,
        begun: &[(Lsn, Begun)],
        held: &BTreeMap<Life, Lsn>,
    ) -> Option<LogFinding> {
        let lives = list(newest, begun, |pid| {
            let (size, at) = (self.page_size(), pid.get() * self.page_size() as u64);
            let (page, _) = self.io(|d| d.read(self.data(), at, size)).ok()?;
            (page::verify(pid, &page) == page::Verdict::Valid).then(|| decode(&page).ok())?
        });
        lives.other_life(held)
    }

    /// Read the list into memory, each page of it as the pool holds it. Returns what
    /// [`Pager::foreign_life`] does of it.
    pub(super) fn load_lives(
        &self,
        begun: &[(Lsn, Begun)],
        held: &BTreeMap<Life, Lsn>,
    ) -> Option<LogFinding> {
        let read = |pid| self.read_decoded(pid, decode).ok();
        let lives = list(self.lives_page(), begun, read);
        let found = lives.other_life(held);
        *self.lives().lock(self.rt()) = lives;
        found
    }

    /// Write what changed of the list in memory to its pages. A page past the bound takes the place
    /// of the oldest, whose lives are forgotten. A failure leaves the list in memory, and the next
    /// open finds that its pages lack a life.
    ///
    /// Precondition: no other thread reads or writes the list.
    pub(super) fn write_lives(&self) -> Result<(), PageError> {
        let mut lives = self.lives().lock(self.rt()).clone();
        let room = self.lives_room();
        let mut at = lives.changed / room;
        while at * room < lives.lived.len() {
            let mut new = self.reserve();
            let mut write = vec![at];
            if at == PAGES {
                if let Some(lost) = lives.lost.take() {
                    self.free(lost)?;
                }
                lives.pages.rotate_left(1);
                lives.lived.drain(..room);
                lives.forgot = true;
                at -= 1;
                write = vec![0, at];
            } else if at == lives.pages.len() {
                lives.pages.push(new.page(FORMAT, PageKind::Lives, 0)?);
            }
            self.write_life_pages(new, &lives, &write)?;
            at += 1;
        }
        lives.changed = lives.lived.len().saturating_sub(1);
        *self.lives().lock(self.rt()) = lives;
        Ok(())
    }

    fn lives_room(&self) -> usize {
        ((self.page_size() - HEADER_LEN) / 8 - HEAD) / ENTRY
    }

    /// Write the pages of `lives` at the places `at`, in one batch.
    fn write_life_pages(
        &self,
        new: Reservation<'_, R>,
        lives: &Lives,
        at: &[usize],
    ) -> Result<(), PageError> {
        let pids: Vec<Pid> = at.iter().map(|&at| lives.pages[at]).collect();
        self.update_with(new, &pids, |held| {
            for (page, &at) in held.iter_mut().zip(at) {
                let older = at.checked_sub(1).map(|at| lives.pages[at]);
                let lived = lives.lived.chunks(self.lives_room()).nth(at);
                let listed = Listed {
                    older: older.or(lives.lost).unwrap_or(Pid::NONE),
                    forgot: lives.forgot,
                    lived: lived.unwrap_or_default().to_vec(),
                };
                encode(page, &listed);
            }
        })?;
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
            let none = Lived {
                life: Life::NONE,
                epoch: 0,
                start: Lsn::MIN,
                end: Lsn::MIN,
            };
            let last = Lived {
                life: at.life,
                epoch: at.epoch,
                end: at.lsn,
                ..none
            };
            lives.lived = vec![none, last];
        }
        lives.begin(opened, Lsn::MIN);
        *self.lives().lock(self.rt()) = lives;
        self.write_lives()
    }

    /// Returns the lives of this file, the last ended at the log's durable end.
    pub fn lived(&self) -> Vec<Lived> {
        let end = self.durable();
        let mut lived = self.lives().lock(self.rt()).lived.clone();
        lived
            .iter_mut()
            .rev()
            .take(1)
            .for_each(|last| last.end = end);
        lived
    }

    /// List the lives of `source` before those of this new file's epoch, in place of the others it
    /// lists, and force a header copy naming the list.
    ///
    /// Preconditions: each epoch of `source` is below this file's own, and no other thread reads
    /// or writes this file's list.
    pub fn continue_lives(&self, source: &Pager<R>) -> Result<(), PageError> {
        let mut before = source.lived();
        let forgot = source.lives().lock(source.rt()).forgot;
        let epoch = self.position(Lsn::MIN).epoch;
        {
            let mut lives = self.lives().lock(self.rt());
            before.extend(lives.lived.iter().filter(|l| l.epoch == epoch));
            let past = before.len().saturating_sub(PAGES * self.lives_room());
            before.drain(..past);
            (lives.lived, lives.changed, lives.forgot) = (before, 0, forgot || past > 0);
        }
        self.write_lives()?;
        self.flush_log();
        self.write_header(None);
        Ok(())
    }

    /// Returns the position of `lsn`: of the last life that began before it, else of the current.
    pub fn position(&self, lsn: Lsn) -> Position {
        let current = self.log().position_after(0);
        let lives = self.lives().lock(self.rt());
        let held = lives.lived.iter().rfind(|l| l.start < lsn);
        let (epoch, life) = held.map_or((current.epoch, current.life), |l| (l.epoch, l.life));
        Position { epoch, lsn, life }
    }

    /// Returns whether `at` lies in a life listed, at or before its end, `None` when the list does
    /// not hold its life and has forgotten some.
    pub fn on_history(&self, at: Position) -> Option<bool> {
        let end = self.durable();
        let lives = self.lives().lock(self.rt());
        let held = lives.lived.iter().rposition(|l| l.life == at.life);
        let Some(i) = held else {
            let forgot = lives.forgot || lives.lived.iter().any(|l| l.life == Life::NONE);
            return (!forgot).then_some(false);
        };
        let l = lives.lived[i];
        let end = if i + 1 == lives.lived.len() {
            end
        } else {
            l.end
        };
        Some(l.epoch == at.epoch && l.start <= at.lsn && at.lsn <= end)
    }

    /// Returns where the first life listed of the file's epoch starts.
    pub(super) fn epoch_start(&self) -> Lsn {
        let epoch = self.position(Lsn::MIN).epoch;
        let lived = self.lived();
        let first = lived.iter().find(|l| l.epoch == epoch);
        first.map_or(Lsn::MIN, |l| l.start)
    }
}

#[cfg(test)]
#[path = "tests/lives.rs"]
mod tests;

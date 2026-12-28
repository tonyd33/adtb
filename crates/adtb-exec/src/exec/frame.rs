use std::sync::Arc;

use super::Error;
use super::memory::{Arena, Grant};
use super::rot::Rot;
use super::value::Val;

/// The values of one variable over the rows of a frame.
#[derive(Clone, Debug, Default)]
pub(super) enum Col {
    #[default]
    Unset,
    /// The same value at every row.
    One(Val),
    Many(Vec<Val>),
}

/// Rows of bound variables, one column per slot of the program. Variables that are never bound at
/// once share a slot, which holds the value last bound to it.
///
/// A column holds a value at the rows where its slot is bound; reading it elsewhere is a broken
/// invariant of the program.
#[derive(Debug)]
pub struct Frame {
    len: usize,
    cols: Vec<Col>,
    taken: Taken,
}

/// The memory of a frame's columns, taken from the grant of the call it runs in; `None` for the
/// frame of an expression no call runs.
#[derive(Debug)]
struct Taken(Option<Arena>);

impl Taken {
    fn grow(&mut self, bytes: usize) -> Result<(), Error> {
        self.0.as_mut().map_or(Ok(()), |a| a.grow(bytes))
    }

    /// Returns the memory of `cols` over `len` rows, taken from the grant this one is of.
    fn for_cols(&self, cols: &[Col], len: usize) -> Result<Taken, Error> {
        let many = cols.iter().filter(|c| matches!(c, Col::Many(_))).count();
        let bytes = size_of_val(cols) + many * len * size_of::<Val>();
        let taken = self.0.as_ref().map(|a| a.grant().take(bytes));
        Ok(Taken(taken.transpose()?))
    }
}

/// Row positions of a frame, ascending.
pub(super) type Sel = Vec<u32>;

impl Frame {
    /// Returns a frame of one row with nothing bound, held in `grant`.
    pub fn unit(grant: &Arc<Grant>) -> Frame {
        Frame {
            len: 1,
            cols: Vec::new(),
            taken: Taken(Some(grant.arena())),
        }
    }

    /// Returns a frame of one row with nothing bound, held in no grant.
    pub fn unheld() -> Frame {
        Frame {
            len: 1,
            cols: Vec::new(),
            taken: Taken(None),
        }
    }

    /// Returns the frame of `len` rows and `cols`, held in the grant `held` is of.
    fn of(len: usize, cols: Vec<Col>, held: &Taken) -> Result<Frame, Error> {
        Ok(Frame {
            len,
            taken: held.for_cols(&cols, len)?,
            cols,
        })
    }

    /// Returns a copy of the frame.
    pub fn copy(&self) -> Result<Frame, Error> {
        let held = self.taken.for_cols(&self.cols, self.len)?;
        Ok(Frame {
            len: self.len,
            cols: self.cols.clone(),
            taken: held,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn all(&self) -> Sel {
        (0..self.len as u32).collect()
    }

    pub fn get(&self, var: u32, row: u32) -> &Val {
        match self.cols.get(var as usize) {
            Some(Col::One(v)) => v,
            Some(Col::Many(vs)) => &vs[row as usize],
            None | Some(Col::Unset) => unreachable!("slot {var} is bound where it is read"),
        }
    }

    pub fn bind_one(&mut self, var: u32, v: Val) -> Result<(), Error> {
        self.reach(var)?;
        self.cols[var as usize] = Col::One(v);
        Ok(())
    }

    /// Bind `var` at each row of `values`.
    pub fn bind(
        &mut self,
        var: u32,
        values: impl IntoIterator<Item = (u32, Val)>,
    ) -> Result<(), Error> {
        let len = self.len;
        self.widened(var)?;
        let col = &mut self.cols[var as usize];
        let vs = match col {
            Col::Many(vs) => vs,
            Col::One(v) => {
                *col = Col::Many(vec![v.clone(); len]);
                let Col::Many(vs) = col else { unreachable!() };
                vs
            }
            Col::Unset => {
                *col = Col::Many(vec![Val::Int(0); len]);
                let Col::Many(vs) = col else { unreachable!() };
                vs
            }
        };
        for (r, v) in values {
            vs[r as usize] = v;
        }
        Ok(())
    }

    /// Hold a column for each slot up to `var`.
    fn reach(&mut self, var: u32) -> Result<(), Error> {
        let slots = var as usize + 1;
        if slots > self.cols.len() {
            let more = slots - self.cols.len();
            self.taken.grow(more * size_of::<Col>())?;
            self.cols.resize(slots, Col::Unset);
        }
        Ok(())
    }

    /// Take the memory of one value per row of `var` from the grant, unless the frame holds it.
    fn widened(&mut self, var: u32) -> Result<(), Error> {
        self.reach(var)?;
        match self.cols[var as usize] {
            Col::Many(_) => Ok(()),
            _ => self.taken.grow(self.len * size_of::<Val>()),
        }
    }

    /// Bind `var` at every row to the values of `values`, one per row.
    pub fn bind_all(&mut self, var: u32, values: Vec<Val>) -> Result<(), Error> {
        assert_eq!(self.len, values.len(), "one value per row");
        self.widened(var)?;
        self.cols[var as usize] = Col::Many(values);
        Ok(())
    }

    /// Returns a frame whose rows are the rows `from` names, in order.
    pub fn gather(&self, from: &[u32]) -> Result<Frame, Error> {
        let cols = self
            .cols
            .iter()
            .map(|c| match c {
                Col::Many(vs) => Col::Many(from.iter().map(|&r| vs[r as usize].clone()).collect()),
                other => other.clone(),
            })
            .collect();
        Frame::of(from.len(), cols, &self.taken)
    }

    /// Returns the one-row frame of row `row`.
    pub fn row(&self, row: u32) -> Result<Frame, Error> {
        let cols = self
            .cols
            .iter()
            .map(|c| match c {
                Col::Many(vs) => Col::One(vs[row as usize].clone()),
                other => other.clone(),
            })
            .collect();
        Frame::of(1, cols, &self.taken)
    }

    /// Returns a frame of `len` rows that binds every variable this one-row frame binds.
    pub fn widen(&self, len: usize) -> Result<Frame, Error> {
        assert_eq!(1, self.len, "only a one-row frame widens");
        let cols = self
            .cols
            .iter()
            .map(|c| match c {
                Col::Many(vs) => Col::One(vs[0].clone()),
                other => other.clone(),
            })
            .collect();
        Frame::of(len, cols, &self.taken)
    }

    /// Returns every slot bound at row `row`, ascending, with its value there.
    pub fn bound(&self, row: u32) -> Vec<(u32, Val)> {
        self.cols
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match c {
                Col::Unset => None,
                Col::One(v) => Some((i as u32, v.clone())),
                Col::Many(vs) => Some((i as u32, vs[row as usize].clone())),
            })
            .collect()
    }

    /// Returns a frame of `slots` slots, held in `grant`, binding at each row of `rows` its
    /// values, a slot with one value at every row bound once. Fail with `DeferredShape` unless
    /// every row of `rows` binds its slots in ascending order, each once and below `slots`.
    pub fn rebuild(
        slots: usize,
        rows: Vec<Vec<(u32, Val)>>,
        grant: &Arc<Grant>,
    ) -> Result<Frame, Error> {
        let len = rows.len();
        let mut cols = vec![Col::Unset; slots];
        for (r, row) in rows.into_iter().enumerate() {
            if row.windows(2).any(|w| w[0].0 >= w[1].0) {
                return Err(Rot::DeferredShape.into());
            }
            for (v, x) in row {
                let c = cols.get_mut(v as usize).ok_or(Rot::DeferredShape)?;
                if let Col::Unset = c {
                    *c = Col::Many(vec![Val::Int(0); len]);
                }
                if let Col::Many(vs) = c {
                    vs[r] = x;
                }
            }
        }
        // The row's frame reached no slot past the last it bound.
        let reached = cols.iter().rposition(|c| !matches!(c, Col::Unset));
        cols.truncate(reached.map_or(0, |last| last + 1));
        for c in &mut cols {
            if let Col::Many(vs) = c
                && let [first, rest @ ..] = vs.as_slice()
                && rest.iter().all(|x| x == first)
            {
                *c = Col::One(first.clone());
            }
        }
        Frame::of(len, cols, &Taken(Some(grant.arena())))
    }

    /// Returns an estimate of the bytes the values of the frame's own columns hold past the columns.
    pub fn size(&self) -> usize {
        self.cols
            .iter()
            .map(|c| match c {
                Col::Many(vs) => vs.iter().map(|v| v.size() - size_of::<Val>()).sum(),
                _ => 0,
            })
            .sum()
    }
}

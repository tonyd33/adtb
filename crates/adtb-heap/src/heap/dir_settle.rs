use crate::runtime::Runtime;
use crate::storage::{PageError, Pager, Pid};

use super::{Parent, Space, count, digit, entry, level, parent_of};
use crate::heap::blame::unchanged;
use crate::heap::stage::Stage;

impl Space {
    /// Set each entry above the one at `position` to the greatest category and the touched mark
    /// of its child, the lowest first, each in an update of its own.
    pub(super) fn settle_above<R: Runtime>(
        &self,
        pager: &Pager<R>,
        position: u32,
    ) -> Result<(), PageError> {
        'walk: loop {
            let Some((path, cap)) = self
                .path(&mut Stage::new(), pager, position)
                .map_err(unchanged)?
            else {
                return Ok(());
            };
            for k in (0..path.len() - 1).rev() {
                let l = (path.len() - 1 - k) as u32;
                let i = digit(u64::from(position), l, cap);
                if !self.repair(pager, path[k], l, i, path[k + 1])? {
                    continue 'walk;
                }
            }
            return Ok(());
        }
    }

    /// Set every inner entry to the greatest category and the touched mark of its child, the
    /// deepest first, each in an update of its own.
    pub(in crate::heap) fn settle<R: Runtime>(&self, pager: &Pager<R>) -> Result<(), PageError> {
        let Some(root) = self.root else {
            return Ok(());
        };
        while !self.settle_node(pager, root, None)? {}
        Ok(())
    }

    /// Settle the entries below `pid`. Returns false when a page naming one changed under the
    /// walk, which runs again from the root.
    fn settle_node<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        parent: Option<Parent>,
    ) -> Result<bool, PageError> {
        let Some(node) = self
            .node(&mut Stage::new(), pager, pid, parent)
            .map_err(unchanged)?
        else {
            return Ok(false);
        };
        if level(&node) == 0 {
            return Ok(true);
        }
        for i in 0..count(&node) {
            let child = entry(&node, i).0;
            if !self.settle_node(pager, child, parent_of(pid, &node))? {
                return Ok(false);
            }
            self.repair(pager, pid, level(&node), i, child)?;
        }
        Ok(true)
    }
}

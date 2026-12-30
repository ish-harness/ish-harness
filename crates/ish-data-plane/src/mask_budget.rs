//! How much work masking a text may take, for a caller that must answer in time.

use std::cell::Cell;
use std::time::Instant;

/// How many steps are counted between two looks at the clock.
const STEPS_PER_LOOK: usize = 1 << 12;

/// Steps (a byte of text searched, or a place found) and a time that masking may take.
#[derive(Debug)]
pub struct MaskBudget {
    limit: usize,
    deadline: Option<Instant>,
    used: Cell<usize>,
    looked: Cell<usize>,
    over: Cell<bool>,
}

/// The budget was spent before the masking ended: what was masked is not to be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverBudget;

impl MaskBudget {
    pub fn new(limit: usize, deadline: Option<Instant>) -> Self {
        Self {
            limit,
            deadline,
            used: Cell::new(0),
            looked: Cell::new(0),
            over: Cell::new(false),
        }
    }

    pub(crate) fn unlimited() -> Self {
        Self::new(usize::MAX, None)
    }

    /// Count `steps` more; whether there is budget for them.
    pub(crate) fn charge(&self, steps: usize) -> bool {
        let used = self.used.get().saturating_add(steps);
        self.used.set(used);
        let mut over = self.over.get() || used > self.limit;
        if let Some(deadline) = self.deadline {
            if !over && used - self.looked.get() >= STEPS_PER_LOOK {
                self.looked.set(used);
                over = Instant::now() >= deadline;
            }
        }
        self.over.set(over);
        !over
    }

    /// Whether everything counted so far was within the budget and the time.
    pub(crate) fn check(&self) -> Result<(), OverBudget> {
        let late = self.deadline.is_some_and(|end| Instant::now() >= end);
        match self.over.get() || late {
            true => Err(OverBudget),
            false => Ok(()),
        }
    }

    /// The steps counted.
    #[cfg(test)]
    pub(crate) fn used(&self) -> usize {
        self.used.get()
    }
}

//! Windows: which job each process of a call belongs to, by the process that created it. `std` only, and apart
//! from what reads the processes, so that it is tested on every system.
//!
//! An entry is kept for as long as it can be asked for: while its process is in the call's Job Object, and until
//! every process that one created has been announced. So what is held, and what a look at the job costs, follows
//! what runs now, not all that ever ran.

use std::collections::{HashMap, HashSet};

/// A process by its id and its creation time: an id alone is given to another process once this one has gone.
pub type Key = (u32, u64);

struct Entry {
    /// `None`: the process had gone before its creation time could be read.
    start: Option<u64>,
    /// The first process of its job; `None` for one that is in no job (a shell, a console host).
    root: Option<Key>,
}

/// An entry is not looked at to be dropped before this many are held.
const PRUNE_FROM: usize = 64;

#[derive(Default)]
pub struct Lineage {
    /// By process id, in the order the processes were announced.
    by_pid: HashMap<u32, Vec<Entry>>,
    len: usize,
    /// How many entries were kept by the last drop.
    kept: usize,
    /// The entries to drop once all that was announced before now has been taken in.
    doomed: Option<Vec<(u32, Option<u64>)>>,
}

impl Lineage {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    fn entry(&self, key: Key) -> Option<&Entry> {
        self.by_pid.get(&key.0)?.iter().find(|e| e.start == Some(key.1))
    }

    pub fn contains(&self, key: Key) -> bool {
        self.entry(key).is_some()
    }

    /// The first process of the job `key` is in.
    pub fn root(&self, key: Key) -> Option<Key> {
        self.entry(key)?.root
    }

    /// The process that created one that was created at `before` and names `parent`: the latest announced with
    /// that id and created no later. `None` when it is not known.
    pub fn creator(&self, parent: u32, before: u64) -> Option<Key> {
        let found = self.by_pid.get(&parent)?.iter().rev().find(|e| e.start.map_or(true, |start| start <= before));
        Some((parent, found?.start?))
    }

    /// Takes in the process `pid`, announced or found after all that are held.
    pub fn insert(&mut self, pid: u32, start: Option<u64>, root: Option<Key>) {
        if start.is_some_and(|start| self.contains((pid, start))) {
            return;
        }
        self.by_pid.entry(pid).or_default().push(Entry { start, root });
        self.len += 1;
    }

    /// The processes that are held with their creation time.
    pub fn known(&self) -> impl Iterator<Item = Key> + '_ {
        self.by_pid.iter().flat_map(|(pid, all)| all.iter().filter_map(move |e| Some((*pid, e.start?))))
    }

    /// Whether so much is held that it is worth looking for what can go: twice what was kept the last time, so
    /// that the looking costs a fixed share of the taking in.
    pub fn crowded(&self) -> bool {
        self.doomed.is_none() && self.len >= (2 * self.kept).max(PRUNE_FROM)
    }

    /// Marks for dropping each held process that `live`, a list of the whole job read now, does not have. A
    /// process that has gone creates no other, but one it created may be announced and not yet taken in: the
    /// marked entries stay until [`Self::sweep`].
    pub fn doom(&mut self, live: &HashSet<Key>) {
        let gone = |pid: u32, e: &Entry| (!e.start.is_some_and(|start| live.contains(&(pid, start)))).then_some((pid, e.start));
        self.doomed = Some(self.by_pid.iter().flat_map(|(pid, all)| all.iter().filter_map(move |e| gone(*pid, e))).collect());
    }

    /// Drops what [`Self::doom`] marked: all that was announced before it was marked has been taken in.
    pub fn sweep(&mut self) {
        for (pid, start) in self.doomed.take().unwrap_or_default() {
            if let Some(all) = self.by_pid.get_mut(&pid) {
                if let Some(at) = all.iter().position(|e| e.start == start) {
                    all.remove(at);
                    self.len -= 1;
                }
                if all.is_empty() {
                    self.by_pid.remove(&pid);
                }
            }
        }
        self.kept = self.len;
    }

    /// Nothing is dropped after all: what [`Self::doom`] marked stays.
    pub fn spare(&mut self) {
        self.doomed = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes in a process created by `parent` as the supervisor does, the shell being process 1.
    fn run(lineage: &mut Lineage, pid: u32, start: u64, parent: u32) {
        let root = match lineage.creator(parent, start) {
            Some((1, _)) | None => Some((pid, start)),
            Some(creator) => lineage.root(creator).or(Some((pid, start))),
        };
        lineage.insert(pid, Some(start), root);
    }

    /// A command that starts very many short processes: what is held does not grow with their number, and a job
    /// whose first processes have gone keeps the processes they created, however late those are announced.
    #[test]
    fn processes_that_have_gone_are_dropped_and_still_place_their_children() {
        let mut lineage = Lineage::default();
        lineage.insert(1, Some(1), None);
        run(&mut lineage, 2, 2, 1); // a job
        run(&mut lineage, 3, 3, 2); // its process, which goes on
        let mut most = 0;
        for i in 0..100_000u64 {
            let (pid, start) = (10 + (i % 50) as u32, 10 + i);
            run(&mut lineage, pid, start, 1);
            if lineage.crowded() {
                lineage.doom(&HashSet::from([(1, 1), (3, 3)]));
                // announced before the look, taken in after it: created by a process the look no longer found
                run(&mut lineage, 200_000, start, pid);
                assert_eq!(lineage.root((200_000, start)), Some((pid, start)));
                lineage.sweep();
                assert!(!lineage.contains((pid, start)));
            }
            most = most.max(lineage.len());
        }
        assert!(most < 200, "{most} entries held");
        assert_eq!(lineage.root((3, 3)), Some((2, 2)), "a live process keeps its job when its creator has gone");
        assert!(lineage.contains((1, 1)));
    }

    /// An id that was given to another process is told apart by the creation time, and one of which only the id
    /// is known hides what had the id before.
    #[test]
    fn a_process_is_found_by_its_id_and_creation_time() {
        let mut lineage = Lineage::default();
        lineage.insert(1, Some(1), None);
        run(&mut lineage, 5, 2, 1);
        run(&mut lineage, 6, 3, 5);
        lineage.insert(5, None, None);
        run(&mut lineage, 7, 4, 5);
        assert_eq!(lineage.root((6, 3)), Some((5, 2)));
        assert_eq!(lineage.root((7, 4)), Some((7, 4)));
        run(&mut lineage, 5, 8, 1);
        run(&mut lineage, 9, 9, 5);
        assert_eq!(lineage.root((9, 9)), Some((5, 8)));
        assert_eq!(lineage.known().count(), 6);
    }
}

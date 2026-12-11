//! Storage navigation, sorting and the visible rows for each view.
use super::{NameMasks, Query, ScanNode, Sort, State, View};
use crossbeam_channel::{Receiver, TryRecvError, bounded};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

// Sharing the tree is cheap only after the scan stops appending to it.
const BACKGROUND_ROWS: usize = 50_000;
type Rows = Vec<(usize, usize)>;

pub(super) struct PendingTable {
    cancel: Arc<AtomicBool>,
    receiver: Receiver<(NameMasks, Rows)>,
}

impl Drop for PendingTable {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl State {
    pub fn navigate_scope(&mut self, id: usize) {
        self.scope = id;
        self.selected = id;
        self.expanded.insert(id);
        self.refresh_now();
    }
    pub fn search_error(&self) -> Option<&str> {
        self.query.as_ref().err().map(String::as_str)
    }

    pub fn searching(&self) -> bool {
        self.sort_before_search.is_some()
    }

    /// Searching ranks by relevance until a column is chosen; clearing the
    /// search restores the sort that was active before it.
    pub fn filter_changed(&mut self) {
        // A lone `!` or `^` searches for nothing yet and keeps the sort.
        self.query = Query::parse(&self.filter);
        if let Some(found) = &mut self.duplicates {
            found.matches = None;
            found.dirty = true;
        }
        let searching = !self.query.as_ref().is_ok_and(|q| q.is_empty());
        if searching && self.sort_before_search.is_none() {
            self.sort_before_search = Some((self.sort, self.descending));
            self.sort = Sort::Relevance;
            self.descending = true;
        } else if !searching
            && let Some((sort, descending)) = self.sort_before_search.take()
            && self.sort == Sort::Relevance
        {
            (self.sort, self.descending) = (sort, descending);
        }
        self.refresh_now();
    }
    /// Rebuild rows on the next frame, even while a scan is streaming in.
    pub fn refresh_now(&mut self) {
        self.dirty = true;
        self.urgent = true;
        if let Some(task) = &self.pending_table {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn rebuild_visible(&mut self) {
        self.visible.clear();
        self.dirty = false;
        self.urgent = false;
        if self.nodes.is_empty() || self.view == View::Duplicates {
            return;
        }
        let Ok(query) = &self.query else {
            self.map_source = None;
            self.map_ids.clear();
            self.map_revision = self.map_revision.wrapping_add(1);
            return;
        };
        let largest = self.view == View::Largest;
        if self.view == View::Map || (!largest && query.is_empty()) {
            let source = Some((self.scope, self.nodes.len()));
            if !query.is_empty() || self.map_source != source {
                if query.is_empty() {
                    self.map_source = source;
                    self.map_ids.clone_from(&self.nodes[self.scope].children);
                } else {
                    self.map_source = None;
                    self.map_ids = query.map_entries(&self.nodes, &mut self.name_masks, self.scope);
                }
                self.map_ids.retain(|&id| self.nodes[id].allocated > 0);
                self.map_ids
                    .sort_unstable_by_key(|&id| std::cmp::Reverse(self.nodes[id].allocated));
                self.map_revision = self.map_revision.wrapping_add(1);
            }
            if self.view == View::Map {
                return;
            }
        }

        let (sort, descending) = (self.sort, self.descending);
        if largest || !query.is_empty() {
            let mut query = query.clone();
            if largest {
                query.files_only();
            }
            let table = Table {
                query,
                scope: self.scope,
                sort,
                descending,
            };
            if self.scan.is_none() && self.nodes.len() >= BACKGROUND_ROWS {
                // One worker at a time. While it finishes, edits replace the
                // requested query instead of queuing work for each keystroke.
                if self.pending_table.is_some() {
                    self.dirty = true;
                    return;
                }
                if self.start_table(table.clone()) {
                    return;
                }
            }
            self.visible = table.rows(&self.nodes, &mut self.name_masks, &AtomicBool::new(false));
        } else {
            let compare = |a: &usize, b: &usize| entry_order(&self.nodes, *a, *b, sort, descending);
            let mut roots = self.nodes[self.scope].children.clone();
            roots.sort_by(compare);
            let mut stack: Vec<_> = roots.into_iter().rev().map(|id| (id, 0)).collect();
            while let Some((id, depth)) = stack.pop() {
                self.visible.push((id, depth));
                if self.expanded.contains(&id) {
                    let mut children = self.nodes[id].children.clone();
                    children.sort_by(compare);
                    stack.extend(children.into_iter().rev().map(|n| (n, depth + 1)));
                }
            }
        }
    }

    pub fn loading_table(&self) -> bool {
        self.pending_table
            .as_ref()
            .is_some_and(|job| !job.cancel.load(Ordering::Relaxed) || self.dirty)
    }

    fn start_table(&mut self, table: Table) -> bool {
        let (sender, receiver) = bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = cancel.clone();
        let nodes = self.nodes.clone();
        let mut masks = std::mem::take(&mut self.name_masks);
        let wake = self.wake.clone();
        let started = std::thread::Builder::new()
            .name("storage-results".into())
            .spawn(move || {
                let rows = table.rows(&nodes, &mut masks, &stopped);
                let _ = sender.send((masks, rows));
                wake();
            });
        if started.is_err() {
            // The caller can still build this table synchronously.
            return false;
        }
        self.pending_table = Some(PendingTable { cancel, receiver });
        true
    }

    pub(super) fn receive_table(&mut self) {
        let Some(job) = &self.pending_table else {
            return;
        };
        match job.receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                if !job.cancel.load(Ordering::Relaxed) {
                    self.notice = Some("Background task stopped before completion".into());
                }
            }
            Ok((masks, rows)) => {
                // The receiver belongs to this scan, even if a newer query
                // superseded these rows. Name masks remain reusable.
                self.name_masks = masks;
                if !job.cancel.load(Ordering::Relaxed) {
                    self.visible = rows;
                }
            }
        }
        self.pending_table = None;
    }
}

#[derive(Clone)]
struct Table {
    query: Query,
    scope: usize,
    sort: Sort,
    descending: bool,
}

impl Table {
    fn rows(&self, nodes: &[ScanNode], masks: &mut NameMasks, cancel: &AtomicBool) -> Rows {
        let mut hits = self.query.search(nodes, masks, self.scope);
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        hits.sort_unstable_by(|a, b| {
            let order = if self.sort == Sort::Relevance {
                b.score
                    .cmp(&a.score)
                    .then_with(|| name_order(&nodes[a.id].name, &nodes[b.id].name))
            } else {
                entry_order(nodes, a.id, b.id, self.sort, self.descending)
            };
            // Equal names stay in scan order, including across live updates.
            order.then_with(|| a.id.cmp(&b.id))
        });
        hits.into_iter().map(|hit| (hit.id, 0)).collect()
    }
}

fn entry_order(
    nodes: &[ScanNode],
    a: usize,
    b: usize,
    sort: Sort,
    descending: bool,
) -> std::cmp::Ordering {
    let a = &nodes[a];
    let b = &nodes[b];
    let order = match sort {
        Sort::Name => name_order(&a.name, &b.name),
        Sort::Allocated | Sort::Relevance => a.allocated.cmp(&b.allocated),
        Sort::Files => a.files.cmp(&b.files),
    };
    let order = if descending { order.reverse() } else { order };
    order.then_with(|| a.name.cmp(&b.name))
}

/// Case-insensitive name order without allocating: sorting millions of
/// entries by name must not build two lowercase strings per comparison.
fn name_order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    } else {
        a.chars()
            .flat_map(char::to_lowercase)
            .cmp(b.chars().flat_map(char::to_lowercase))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn only_the_latest_query_or_scan_can_publish_background_rows() {
        let mut state = State::fixture(Default::default());
        let last = BACKGROUND_ROWS - 1;
        state.nodes = Arc::new(
            (0..BACKGROUND_ROWS)
                .map(|id| ScanNode {
                    id,
                    parent: (id != 0).then_some(0),
                    name: match id {
                        0 => "root",
                        n if n == last => "new.jpg",
                        _ => "old.txt",
                    }
                    .into(),
                    is_dir: id == 0,
                    logical: 1,
                    allocated: 1,
                    files: 1,
                    children: if id == 0 {
                        (1..BACKGROUND_ROWS).collect()
                    } else {
                        vec![]
                    },
                    note: String::new(),
                    incomplete: false,
                })
                .collect(),
        );
        let search = |state: &mut State, query: &str| {
            state.filter = query.into();
            state.filter_changed();
            state.tick();
        };
        search(&mut state, "old");
        assert!(state.loading_table());
        search(&mut state, "ext:txt");
        search(&mut state, "new");
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.loading_table() {
            assert!(
                state.visible.is_empty(),
                "a superseded result was displayed"
            );
            assert!(Instant::now() < deadline, "latest search did not finish");
            std::thread::sleep(Duration::from_millis(2));
            state.tick();
        }
        assert_eq!(state.visible, [(last, 0)]);

        search(&mut state, "old");
        assert!(state.loading_table());
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("old.pdf"), b"new scan").unwrap();
        state.settings.path = directory.path().to_string_lossy().into();
        state.start_scan();
        while state.scan.is_some() {
            assert!(Instant::now() < deadline, "replacement scan did not finish");
            std::thread::sleep(Duration::from_millis(2));
            state.tick();
        }
        assert_eq!(state.visible, [(1, 0)]);
        assert_eq!(state.nodes[1].name, "old.pdf");
    }
}

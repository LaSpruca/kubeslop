//! Which rows of a table are ticked.

use std::{collections::HashSet, sync::Arc};

use crate::stores::{contexts::Selected, resources::Entry};

#[derive(Default)]
pub struct Marks {
    uids: HashSet<Arc<str>>,
    /// Where a range starts: the row ticked last.
    anchor: Option<Arc<str>>,
}

fn position(rows: &[Entry], uid: Option<&Arc<str>>) -> Option<usize> {
    let uid = uid?;
    rows.iter().position(|entry| entry.row.uid == *uid)
}

impl Marks {
    pub fn len(&self) -> usize {
        self.uids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.uids.is_empty()
    }

    pub fn contains(&self, uid: &str) -> bool {
        self.uids.contains(uid)
    }

    pub fn add(&mut self, uid: Arc<str>) {
        self.uids.insert(uid);
    }

    pub fn remove(&mut self, uid: &str) {
        self.uids.remove(uid);
    }

    pub fn clear(&mut self) {
        self.uids.clear();
        self.anchor = None;
    }

    pub fn toggle(&mut self, uid: &Arc<str>) {
        if !self.uids.remove(uid) {
            self.uids.insert(uid.clone());
        }
        self.anchor = Some(uid.clone());
    }

    /// Ticks everything from the row ticked last, or else from `start`, up to this one.
    pub fn extend_to(&mut self, uid: &Arc<str>, start: Option<&Arc<str>>, rows: &[Entry]) {
        let Some(to) = position(rows, Some(uid)) else {
            return;
        };
        let from = position(rows, self.anchor.as_ref())
            .or_else(|| position(rows, start))
            .unwrap_or(to);
        self.anchor = Some(rows[from].row.uid.clone());
        for entry in &rows[from.min(to)..=from.max(to)] {
            self.uids.insert(entry.row.uid.clone());
        }
    }

    /// Follows the keyboard from one row to the next. Going back takes ticks away again.
    pub fn step(&mut self, from: usize, to: usize, rows: &[Entry]) {
        let anchor = position(rows, self.anchor.as_ref()).unwrap_or(from);
        self.anchor = Some(rows[anchor].row.uid.clone());
        if to.abs_diff(anchor) < from.abs_diff(anchor) {
            self.uids.remove(&rows[from].row.uid);
        } else {
            self.uids.insert(rows[from].row.uid.clone());
        }
        self.uids.insert(rows[to].row.uid.clone());
    }

    /// A range that starts after this starts from wherever the keyboard is.
    pub fn forget_anchor(&mut self) {
        self.anchor = None;
    }

    pub fn toggle_all(&mut self, rows: &[Entry]) {
        let all = self.state(rows) == Selected::All;
        self.clear();
        if !all {
            self.uids
                .extend(rows.iter().map(|entry| entry.row.uid.clone()));
        }
    }

    pub fn state(&self, rows: &[Entry]) -> Selected {
        match self.uids.len() {
            0 => Selected::None,
            count if count >= rows.len() => Selected::All,
            _ => Selected::Some,
        }
    }

    /// Forgets rows that are gone or filtered out: nothing may be deleted without being seen.
    pub fn keep_only(&mut self, rows: &[Entry]) {
        if self.uids.is_empty() {
            return;
        }
        let shown: HashSet<_> = rows.iter().map(|entry| &entry.row.uid).collect();
        self.uids.retain(|uid| shown.contains(uid));
    }
}

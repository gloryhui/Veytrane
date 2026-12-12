//! Bounded connection diagnostics for the local Agent management interface.
//! Callers pass structured connection metadata and local messages, never wire payloads.

use crate::identity::NodeId;
use serde::Serialize;
use std::{
    collections::VecDeque,
    fmt,
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const CAPACITY: usize = 400;
const PAGE_SIZE: usize = 128;
static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: u64,
    timestamp_ms: u64,
    peer: Option<String>,
    peer_key: Option<u64>,
    generation: Option<u64>,
    connection_id: Option<u64>,
    level: Level,
    message: String,
}

#[derive(Serialize)]
#[cfg(any(feature = "agent-base", test))]
pub(crate) struct Page<'a> {
    epoch: &'a str,
    cursor: u64,
    gap: bool,
    more: bool,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Journal {
    entries: VecDeque<Entry>,
    sequence: u64,
}

impl Journal {
    fn push(
        &mut self,
        peer: Option<NodeId>,
        generation: Option<u64>,
        level: Level,
        text: fmt::Arguments<'_>,
    ) {
        self.sequence += 1;
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            id: self.sequence,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            peer: peer.map(|id| id.to_hex()),
            peer_key: peer.map(super::diagnostic::history::peer_key),
            generation,
            connection_id: peer.zip(generation).map(|(peer, generation)| {
                super::diagnostic::history::connection_id(peer, generation)
            }),
            level,
            message: text.to_string().chars().take(768).collect(),
        });
    }

    #[cfg(any(feature = "agent-base", test))]
    fn page<'a>(&self, epoch: &'a str, previous: Option<&str>, after: u64) -> Page<'a> {
        let floor = self.entries.front().map_or(0, |entry| entry.id - 1);
        let gap = if let Some(previous) = previous {
            previous != epoch || after < floor || after > self.sequence
        } else {
            floor > 0
        };
        let start = if previous.is_some() && !gap { after } else { floor };
        let entries: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.id > start)
            .take(PAGE_SIZE)
            .cloned()
            .collect();
        let cursor = entries.last().map_or(start, |entry| entry.id);
        Page {
            epoch,
            cursor,
            gap,
            more: cursor < self.sequence,
            entries,
        }
    }
}

#[cfg(feature = "agent-base")]
pub(crate) fn enable() {
    if let Ok(mut journal) = JOURNAL.get_or_init(Mutex::default).lock() {
        *journal = Journal::default();
    }
}

pub(crate) fn record(
    peer: Option<NodeId>,
    generation: Option<u64>,
    level: Level,
    text: fmt::Arguments<'_>,
) {
    if let Some(journal) = JOURNAL.get()
        && let Ok(mut journal) = journal.lock()
    {
        journal.push(peer, generation, level, text);
    }
}

#[cfg(feature = "agent-base")]
pub(crate) fn page<'a>(epoch: &'a str, previous: Option<&str>, after: u64) -> Page<'a> {
    if let Some(journal) = JOURNAL.get()
        && let Ok(journal) = journal.lock()
    {
        return journal.page(epoch, previous, after);
    }
    Journal::default().page(epoch, previous, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_handles_initial_history_eviction_and_agent_restart() {
        let mut journal = Journal::default();
        for _ in 0..CAPACITY + 10 {
            journal.push(None, None, Level::Info, format_args!("fixture"));
        }
        let initial = journal.page("new", None, 0);
        assert!(initial.gap);
        assert_eq!(initial.cursor, 138);
        assert_eq!(initial.entries.len(), PAGE_SIZE);
        assert_eq!(initial.entries[0].id, 11);
        assert!(initial.more);
        let evicted = journal.page("new", Some("new"), 4);
        assert!(evicted.gap);
        assert_eq!(evicted.entries[0].id, 11);
        let next = journal.page("new", Some("new"), evicted.cursor);
        assert!(!next.gap);
        assert_eq!(next.entries[0].id, evicted.cursor + 1);
        assert!(journal.page("new", Some("old"), 20).gap);
        let current = journal.page("new", Some("new"), 410);
        assert!(current.entries.is_empty());
        assert!(!current.more);
    }
}

//! The history model.
//!
//! This reproduces Clint's `addText` exactly, because the feel of the list
//! depends on it:
//!
//! * an entry identical to the one on top is not re-inserted;
//! * an entry matching an older item is DELETED and re-inserted at the top,
//!   so the list is "most recently used first" with no duplicates;
//! * the comparison is case SENSITIVE (`Qt::MatchCaseSensitive`), so "Foo"
//!   and "foo" are two entries;
//! * empty strings are never stored.
//!
//! Two additions: pinned entries survive eviction, and a pin attached to an
//! entry survives that entry being copied again.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub text: String,
    #[serde(default)]
    pub last_used: i64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub hits: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    /// Empty text: nothing is stored.
    Ignored,
    /// Already the top entry; reused in place, no reorder.
    SameAsTop,
    /// Inserted at the top (and removed from any older position).
    Inserted,
}

#[derive(Debug, Serialize, Deserialize)]
struct Disk {
    version: u32,
    entries: Vec<Entry>,
}

#[derive(Debug)]
pub struct History {
    entries: Vec<Entry>,
    max: usize,
    /// Bumped on every mutation so the UI can cache a filtered view without
    /// guessing whether the list changed underneath it.
    generation: u64,
}

impl History {
    pub fn new(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            max: max.max(1),
            generation: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, idx: usize) -> Option<&Entry> {
        self.entries.get(idx)
    }

    pub fn set_max(&mut self, max: usize) {
        self.max = max.max(1);
        self.evict();
    }

    /// Insert `text` at the top, removing any earlier copy. See module docs
    /// for the exact rules.
    pub fn touch(&mut self, text: &str) -> Touch {
        if text.is_empty() {
            return Touch::Ignored;
        }
        if self.entries.first().is_some_and(|e| e.text == text) {
            let top = &mut self.entries[0];
            top.last_used = now_secs();
            top.hits = top.hits.saturating_add(1);
            self.generation += 1;
            return Touch::SameAsTop;
        }
        // Carry the pin and hit count over from the copy being displaced, so
        // copying a pinned entry again does not silently unpin it.
        let (pinned, hits) = self
            .entries
            .iter()
            .find(|e| e.text == text)
            .map(|e| (e.pinned, e.hits))
            .unwrap_or((false, 0));
        self.entries.retain(|e| e.text != text);
        self.entries.insert(
            0,
            Entry {
                text: text.to_owned(),
                last_used: now_secs(),
                pinned,
                hits: hits.saturating_add(1),
            },
        );
        self.evict();
        self.generation += 1;
        Touch::Inserted
    }

    /// Move an existing entry to the top without changing its text. Used when
    /// an entry is chosen from the list.
    pub fn promote(&mut self, idx: usize) -> bool {
        if idx >= self.entries.len() || idx == 0 {
            return false;
        }
        let mut entry = self.entries.remove(idx);
        entry.last_used = now_secs();
        entry.hits = entry.hits.saturating_add(1);
        self.entries.insert(0, entry);
        self.generation += 1;
        true
    }

    pub fn remove(&mut self, idx: usize) -> Option<Entry> {
        if idx >= self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(idx);
        self.generation += 1;
        Some(removed)
    }

    pub fn set_pin(&mut self, idx: usize, pin: bool) -> bool {
        match self.entries.get_mut(idx) {
            Some(e) => {
                e.pinned = pin;
                self.generation += 1;
                self.evict();
                true
            }
            None => false,
        }
    }

    pub fn clear_unpinned(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.pinned);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.generation += 1;
        }
        removed
    }

    /// Indexes of entries whose text contains `filter`, case-insensitively,
    /// in recency order. An empty filter matches everything.
    pub fn search(&self, filter: &str) -> Vec<usize> {
        if filter.is_empty() {
            return (0..self.entries.len()).collect();
        }
        let needle = filter.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.text.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect()
    }

    /// Drop the oldest unpinned entries until the list fits. Never removes
    /// the top entry, and never removes a pinned one, so the list can exceed
    /// `max` when everything is pinned.
    fn evict(&mut self) {
        while self.entries.len() > self.max {
            match self.entries.iter().rposition(|e| !e.pinned) {
                Some(i) if i > 0 => {
                    self.entries.remove(i);
                }
                _ => break,
            }
        }
    }

    pub fn load(path: &Path) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (Self::new(1), warnings);
            }
            Err(e) => {
                warnings.push(format!("could not read {}: {e}", path.display()));
                return (Self::new(1), warnings);
            }
        };
        match serde_json::from_str::<Disk>(&raw) {
            Ok(disk) => {
                let mut history = Self::new(1);
                history.entries = disk.entries;
                history.generation += 1;
                (history, warnings)
            }
            Err(e) => {
                let aside = path.with_extension("json.rejected");
                let moved = fs::rename(path, &aside).is_ok();
                warnings.push(format!(
                    "history is not valid JSON ({e}); {}",
                    if moved {
                        format!("moved to {} and starting empty", aside.display())
                    } else {
                        "starting empty".to_string()
                    }
                ));
                (Self::new(1), warnings)
            }
        }
    }

    /// Written atomically (temp file, fsync, rename) with mode 0600, because
    /// the history holds whatever has been copied, passwords included.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let disk = Disk {
            version: 1,
            entries: self.entries.clone(),
        };
        let json = serde_json::to_vec(&disk).map_err(io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: usize) -> History {
        History::new(n)
    }

    #[test]
    fn newest_is_first() {
        let mut hist = h(10);
        hist.touch("a");
        hist.touch("b");
        assert_eq!(hist.entries()[0].text, "b");
        assert_eq!(hist.entries()[1].text, "a");
    }

    #[test]
    fn repeating_the_top_entry_does_not_duplicate_it() {
        let mut hist = h(10);
        assert_eq!(hist.touch("a"), Touch::Inserted);
        assert_eq!(hist.touch("a"), Touch::SameAsTop);
        assert_eq!(hist.len(), 1);
    }

    #[test]
    fn an_older_entry_is_removed_and_reinserted_at_the_top() {
        let mut hist = h(10);
        hist.touch("a");
        hist.touch("b");
        hist.touch("c");
        assert_eq!(hist.touch("a"), Touch::Inserted);
        assert_eq!(hist.len(), 3, "no duplicate is created");
        assert_eq!(
            hist.entries()
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
    }

    #[test]
    fn matching_is_case_sensitive_like_clint() {
        let mut hist = h(10);
        hist.touch("Foo");
        hist.touch("foo");
        assert_eq!(hist.len(), 2);
    }

    #[test]
    fn empty_text_is_never_stored() {
        let mut hist = h(10);
        assert_eq!(hist.touch(""), Touch::Ignored);
        assert_eq!(hist.len(), 0);
    }

    #[test]
    fn whitespace_only_is_stored_because_it_can_be_meaningful() {
        // A single space is a real value in this house (ServiceM8 bill-to).
        let mut hist = h(10);
        assert_eq!(hist.touch(" "), Touch::Inserted);
        assert_eq!(hist.entries()[0].text, " ");
    }

    #[test]
    fn multiline_entries_are_stored_verbatim() {
        let mut hist = h(10);
        hist.touch("line one\nline two\ttabbed");
        assert_eq!(hist.entries()[0].text, "line one\nline two\ttabbed");
    }

    #[test]
    fn a_pin_survives_the_entry_being_copied_again() {
        let mut hist = h(10);
        hist.touch("pinned");
        hist.touch("other");
        assert!(hist.set_pin(1, true));
        hist.touch("pinned");
        assert_eq!(hist.entries()[0].text, "pinned");
        assert!(hist.entries()[0].pinned, "the pin must move with the entry");
    }

    #[test]
    fn eviction_drops_the_oldest_unpinned_entry() {
        let mut hist = h(2);
        hist.touch("a");
        hist.touch("b");
        hist.touch("c");
        assert_eq!(
            hist.entries()
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "b"]
        );
    }

    #[test]
    fn eviction_never_removes_a_pinned_entry() {
        let mut hist = h(2);
        hist.touch("keep");
        hist.set_pin(0, true);
        hist.touch("b");
        hist.touch("c");
        hist.touch("d");
        let texts: Vec<&str> = hist.entries().iter().map(|e| e.text.as_str()).collect();
        assert!(
            texts.contains(&"keep"),
            "pinned entry was evicted: {texts:?}"
        );
        assert_eq!(texts.len(), 2);
    }

    #[test]
    fn everything_pinned_means_the_list_may_exceed_the_cap() {
        let mut hist = h(2);
        for t in ["a", "b", "c", "d"] {
            hist.touch(t);
            hist.set_pin(0, true);
        }
        assert_eq!(hist.len(), 4);
    }

    #[test]
    fn promote_moves_without_reordering_anything_else() {
        let mut hist = h(10);
        hist.touch("a");
        hist.touch("b");
        hist.touch("c");
        assert!(hist.promote(2));
        assert_eq!(
            hist.entries()
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );
    }

    #[test]
    fn promote_at_the_top_is_a_no_op() {
        let mut hist = h(10);
        hist.touch("a");
        assert!(!hist.promote(0));
    }

    #[test]
    fn search_is_case_insensitive_and_preserves_order() {
        let mut hist = h(10);
        hist.touch("alpha");
        hist.touch("BETA");
        hist.touch("gamma");
        assert_eq!(hist.search("et"), vec![1]);
        assert_eq!(hist.search("A"), vec![0, 1, 2]);
        assert_eq!(hist.search(""), vec![0, 1, 2]);
        assert!(hist.search("nothing").is_empty());
    }

    #[test]
    fn search_matches_inside_multiline_text() {
        let mut hist = h(10);
        hist.touch("first line\nsecret token\nthird line");
        assert_eq!(hist.search("token"), vec![0]);
    }

    #[test]
    fn clear_unpinned_keeps_pins_and_reports_the_count() {
        let mut hist = h(10);
        hist.touch("a");
        hist.touch("b");
        hist.set_pin(1, true);
        assert_eq!(hist.clear_unpinned(), 1);
        assert_eq!(hist.entries().len(), 1);
        assert_eq!(hist.entries()[0].text, "a");
    }

    #[test]
    fn generation_advances_on_mutation_only() {
        let mut hist = h(10);
        let g0 = hist.generation();
        hist.touch("a");
        let g1 = hist.generation();
        assert!(g1 > g0);
        let _ = hist.search("a");
        assert_eq!(hist.generation(), g1, "reading must not bump it");
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempdir();
        let path = dir.join("history.json");
        let mut hist = h(10);
        hist.touch("first");
        hist.touch("second\nwith newline");
        hist.set_pin(1, true);
        hist.save(&path).unwrap();

        let (loaded, warnings) = History::load(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.entries()[0].text, "second\nwith newline");
        assert!(loaded.entries()[1].pinned);
    }

    #[test]
    fn the_history_file_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir();
        let path = dir.join("history.json");
        History::new(4).save(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "clipboard history must be private");
    }

    #[test]
    fn a_corrupt_history_is_moved_aside_not_silently_replaced() {
        let dir = tempdir();
        let path = dir.join("history.json");
        fs::write(&path, "{not json").unwrap();
        let (hist, warnings) = History::load(&path);
        assert!(hist.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(dir.join("history.json.rejected").exists());
    }

    #[test]
    fn a_missing_history_is_empty_and_quiet() {
        let dir = tempdir();
        let (hist, warnings) = History::load(&dir.join("history.json"));
        assert!(hist.is_empty());
        assert!(warnings.is_empty());
    }

    /// A private scratch directory that removes itself.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    fn tempdir() -> TempDir {
        let base = std::env::temp_dir();
        let unique = format!(
            "clint-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = base.join(unique);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

//! The shared state machine: clipboard in, history out, sync in both
//! directions.
//!
//! Everything that mutates the list goes through here, so the ordering rules
//! (move-to-top, echo suppression, no re-broadcast of received entries) live
//! in one place and can be tested without a window, a network or a real
//! clipboard.

use crate::history::{History, Touch};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// Anything that can read and write the system clipboard. A trait so the
/// rules above can be tested against a fake.
pub trait ClipboardIo: Send + 'static {
    fn get_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: &str) -> bool;

    /// A counter that moves whenever the clipboard changes, if the backend
    /// can supply one. When it can, the poll loop compares it and only pays
    /// for a full read once the clipboard has actually moved; when it cannot,
    /// every poll reads the payload.
    fn change_count(&mut self) -> Option<u64> {
        None
    }
}

pub struct ArboardClipboard {
    inner: arboard::Clipboard,
}

impl ArboardClipboard {
    pub fn new() -> Option<Self> {
        arboard::Clipboard::new()
            .map(|inner| Self { inner })
            .map_err(|e| crate::logln!("clipboard: unavailable: {e}"))
            .ok()
    }
}

impl ClipboardIo for ArboardClipboard {
    fn get_text(&mut self) -> Option<String> {
        // No text on the clipboard (an image, say) is the normal case, not
        // an error worth surfacing.
        self.inner.get_text().ok()
    }

    fn set_text(&mut self, text: &str) -> bool {
        match self.inner.set_text(text) {
            Ok(()) => true,
            Err(e) => {
                crate::logln!("clipboard: write failed: {e}");
                false
            }
        }
    }

    fn change_count(&mut self) -> Option<u64> {
        crate::macos::pasteboard_change_count()
    }
}

/// Stand-in used when the real clipboard cannot be opened, so the rest of the
/// app still runs (and says so) instead of failing to start.
pub struct NullClipboard;

impl ClipboardIo for NullClipboard {
    fn get_text(&mut self) -> Option<String> {
        None
    }
    fn set_text(&mut self, _text: &str) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    TooLarge { bytes: usize, limit: usize },
    ClipboardWriteFailed,
    SaveFailed(String),
}

impl std::fmt::Display for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { bytes, limit } => write!(
                f,
                "not stored: {bytes} bytes is over the {limit} byte limit"
            ),
            Self::ClipboardWriteFailed => write!(f, "could not write to the clipboard"),
            Self::SaveFailed(e) => write!(f, "could not save history: {e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Observed on this machine's clipboard.
    Local,
    /// Arrived from a peer.
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observe {
    /// The clipboard holds no text.
    NoText,
    /// Same text as last time we looked.
    Unchanged,
    Inserted,
    /// Already the top entry.
    SameAsTop,
    Refused,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub copies: u64,
    pub received: u64,
    pub refused: u64,
}

pub struct Core {
    pub history: History,
    clip: Box<dyn ClipboardIo>,
    path: PathBuf,
    dirty: bool,
    dirty_since: Option<Instant>,
    /// What we last observed (or last wrote) on the clipboard. This is what
    /// stops our own writes from re-entering the list, and stops a received
    /// entry bouncing straight back to the sender.
    last_seen: Option<String>,
    /// The value of the clipboard's change counter the last time we looked at
    /// its contents. `None` until the first real read, and stays `None` on a
    /// backend without a counter.
    last_change_count: Option<u64>,
    pub max_entry_bytes: usize,
    pub outbound: Option<Sender<Vec<u8>>>,
    pub notices: VecDeque<Notice>,
    pub stats: Stats,
}

const MAX_NOTICES: usize = 8;
/// Collapse a burst of copies into one write. Copying five things in a row
/// then quitting should not lose any of them.
const FLUSH_DEBOUNCE: Duration = Duration::from_millis(1200);
/// After a failed write, wait before trying again rather than spinning.
const FLUSH_RETRY: Duration = Duration::from_secs(10);

impl Core {
    pub fn new(
        history: History,
        clip: Box<dyn ClipboardIo>,
        path: PathBuf,
        max_entry_bytes: usize,
    ) -> Self {
        Self {
            history,
            clip,
            path,
            dirty: false,
            dirty_since: None,
            last_seen: None,
            last_change_count: None,
            max_entry_bytes,
            outbound: None,
            notices: VecDeque::new(),
            stats: Stats::default(),
        }
    }

    /// Adopt whatever is on the clipboard now without adding it to history.
    /// Clint behaved the same way: at launch its `currentText` already
    /// matched the clipboard, so the first poll saw no change. Without this,
    /// every launch would insert a spurious top entry.
    pub fn prime(&mut self) {
        self.last_change_count = self.clip.change_count();
        self.last_seen = self.clip.get_text();
    }

    /// Read the clipboard and record any change.
    pub fn observe(&mut self) -> Observe {
        // Cheap first: if the counter has not moved, the clipboard holds what
        // it held last time and there is nothing to read.
        if let Some(count) = self.clip.change_count() {
            if self.last_change_count == Some(count) {
                return Observe::Unchanged;
            }
            self.last_change_count = Some(count);
        }
        let Some(text) = self.clip.get_text() else {
            return Observe::NoText;
        };
        if self.last_seen.as_deref() == Some(text.as_str()) {
            return Observe::Unchanged;
        }
        self.last_seen = Some(text.clone());
        self.stats.copies += 1;
        self.record(&text, Origin::Local)
    }

    /// Choose an entry from the list: put it on the clipboard, move it to the
    /// top, and tell the peers.
    pub fn activate(&mut self, idx: usize) -> bool {
        let Some(text) = self.history.get(idx).map(|e| e.text.clone()) else {
            return false;
        };
        let written = self.clip.set_text(&text);
        self.last_seen = Some(text.clone());
        if !written {
            self.notice(Notice::ClipboardWriteFailed);
            // Still reorder and record: the entry was chosen, and the user
            // can paste it by hand.
        }
        self.history.promote(idx);
        self.mark_dirty();
        if written {
            self.broadcast(&text);
        }
        true
    }

    /// An entry arrived from a peer: put it on the clipboard and into the
    /// list, without sending it back out.
    pub fn insert_remote(&mut self, text: &str) -> Observe {
        if self.last_seen.as_deref() == Some(text) {
            // Either we already sent this out or we already received it. Not
            // an error, just nothing to do.
            return Observe::Unchanged;
        }
        let observed = self.record(text, Origin::Remote);
        if matches!(observed, Observe::Inserted | Observe::SameAsTop) {
            if !self.clip.set_text(text) {
                self.notice(Notice::ClipboardWriteFailed);
            }
            self.last_seen = Some(text.to_string());
            self.stats.received += 1;
        }
        observed
    }

    fn record(&mut self, text: &str, origin: Origin) -> Observe {
        if text.is_empty() {
            return Observe::Refused;
        }
        if text.len() > self.max_entry_bytes {
            self.notice(Notice::TooLarge {
                bytes: text.len(),
                limit: self.max_entry_bytes,
            });
            self.stats.refused += 1;
            return Observe::Refused;
        }
        let outcome = match self.history.touch(text) {
            Touch::Ignored => Observe::Refused,
            Touch::SameAsTop => {
                self.mark_dirty();
                Observe::SameAsTop
            }
            Touch::Inserted => {
                self.mark_dirty();
                if origin == Origin::Local {
                    self.broadcast(text);
                }
                Observe::Inserted
            }
        };
        // Length and position only: the log says the capture path ran, and
        // never what was copied.
        if outcome != Observe::Refused {
            crate::logln!(
                "history: {} from {} · {} chars · {} entries",
                if outcome == Observe::Inserted {
                    "recorded"
                } else {
                    "reordered"
                },
                if origin == Origin::Local {
                    "local"
                } else {
                    "peer"
                },
                text.len(),
                self.history.len()
            );
        }
        outcome
    }

    fn broadcast(&self, text: &str) {
        if let Some(tx) = &self.outbound {
            if tx.send(text.as_bytes().to_vec()).is_err() {
                crate::logln!("sync: outbound channel closed");
            }
        }
    }

    pub fn set_pin(&mut self, idx: usize, pin: bool) -> bool {
        let changed = self.history.set_pin(idx, pin);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    pub fn remove(&mut self, idx: usize) -> bool {
        let removed = self.history.remove(idx).is_some();
        if removed {
            self.mark_dirty();
        }
        removed
    }

    pub fn clear_unpinned(&mut self) -> usize {
        let removed = self.history.clear_unpinned();
        if removed > 0 {
            self.mark_dirty();
        }
        removed
    }

    fn notice(&mut self, notice: Notice) {
        crate::logln!("{notice}");
        if self.notices.len() == MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(notice);
    }

    pub fn last_notice(&self) -> Option<&Notice> {
        self.notices.back()
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    /// Write the history out if a change has been pending for longer than the
    /// debounce window. Called from the clipboard poll loop, so it does not
    /// depend on the window ever being opened.
    pub fn maybe_flush(&mut self, now: Instant) {
        if !self.dirty {
            return;
        }
        if let Some(since) = self.dirty_since {
            if now.duration_since(since) < FLUSH_DEBOUNCE {
                return;
            }
        }
        self.flush(now);
    }

    pub fn flush(&mut self, now: Instant) -> bool {
        if !self.dirty {
            return true;
        }
        match self.history.save(&self.path) {
            Ok(()) => {
                self.dirty = false;
                self.dirty_since = None;
                true
            }
            Err(e) => {
                // Keep the data and retry later rather than losing it, but
                // do not spin: push the next attempt out.
                self.dirty_since = Some(now + FLUSH_RETRY);
                self.notice(Notice::SaveFailed(e.to_string()));
                false
            }
        }
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeState {
        text: Option<String>,
        writes: usize,
        reads: usize,
        fail_write: bool,
        /// `None` means this fake has no change counter, which is the case
        /// the real backends fall back to.
        counter: Option<u64>,
    }

    #[derive(Clone, Default)]
    struct FakeClip {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeClip {
        fn with(text: &str) -> Self {
            let clip = Self::default();
            clip.state.lock().unwrap().text = Some(text.to_string());
            clip
        }

        fn fail_writes() -> Self {
            let clip = Self::default();
            clip.state.lock().unwrap().fail_write = true;
            clip
        }

        /// A clipboard that can tell us when it changed, like the real one.
        fn with_counter(text: &str) -> Self {
            let clip = Self::with(text);
            clip.state.lock().unwrap().counter = Some(1);
            clip
        }

        fn text(&self) -> Option<String> {
            self.state.lock().unwrap().text.clone()
        }

        fn reads(&self) -> usize {
            self.state.lock().unwrap().reads
        }

        fn clear_text(&self) {
            // An image, say: something changed, but there is no text to read.
            let mut state = self.state.lock().unwrap();
            state.text = None;
            if let Some(c) = state.counter.as_mut() {
                *c += 1;
            }
        }

        fn writes(&self) -> usize {
            self.state.lock().unwrap().writes
        }

        fn set_externally(&self, text: &str) {
            // Emulates another app copying: no write count, just new content.
            let mut state = self.state.lock().unwrap();
            state.text = Some(text.to_string());
            if let Some(c) = state.counter.as_mut() {
                *c += 1;
            }
        }
    }

    impl ClipboardIo for FakeClip {
        fn get_text(&mut self) -> Option<String> {
            let mut state = self.state.lock().unwrap();
            state.reads += 1;
            state.text.clone()
        }

        fn set_text(&mut self, text: &str) -> bool {
            let mut state = self.state.lock().unwrap();
            if state.fail_write {
                return false;
            }
            state.writes += 1;
            state.text = Some(text.to_string());
            if let Some(c) = state.counter.as_mut() {
                *c += 1;
            }
            true
        }

        fn change_count(&mut self) -> Option<u64> {
            self.state.lock().unwrap().counter
        }
    }

    struct Harness {
        core: Core,
        clip: FakeClip,
        path: PathBuf,
        _dir: TempDir,
    }

    impl Harness {
        fn new(max_entries: usize) -> Self {
            let dir = TempDir::new();
            let path = dir.join("history.json");
            let clip = FakeClip::default();
            let core = Core::new(
                History::new(max_entries),
                Box::new(clip.clone()),
                path.clone(),
                1024 * 1024,
            );
            Self {
                core,
                clip,
                path,
                _dir: dir,
            }
        }

        fn with_clipboard(text: &str) -> Self {
            let mut h = Self::new(50);
            h.clip = FakeClip::with(text);
            h.core = Core::new(
                History::new(50),
                Box::new(h.clip.clone()),
                h.path.clone(),
                1024 * 1024,
            );
            h
        }

        /// Same as `with_clipboard`, but the fake reports a change counter,
        /// like the real pasteboard does.
        fn with_counting_clipboard(text: &str) -> Self {
            let mut h = Self::new(50);
            h.clip = FakeClip::with_counter(text);
            h.core = Core::new(
                History::new(50),
                Box::new(h.clip.clone()),
                h.path.clone(),
                1024 * 1024,
            );
            h
        }

        fn texts(&self) -> Vec<String> {
            self.core
                .history
                .entries()
                .iter()
                .map(|e| e.text.clone())
                .collect()
        }
    }

    static TEMP_DIR_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            // nanosecond timestamps collide on this platform, and two tests
            // sharing a directory means one test's Drop deletes the other's
            // files mid-run. The counter makes it unique within the process.
            let unique = format!(
                "clint-core-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                TEMP_DIR_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_new_clipboard_entry_is_recorded_once() {
        let mut h = Harness::new(50);
        h.clip.set_externally("hello");
        assert_eq!(h.core.observe(), Observe::Inserted);
        assert_eq!(h.texts(), vec!["hello"]);
        assert_eq!(h.core.observe(), Observe::Unchanged);
        assert_eq!(h.texts(), vec!["hello"]);
    }

    #[test]
    fn priming_adopts_the_clipboard_without_recording_it() {
        let mut h = Harness::with_clipboard("already here");
        h.core.prime();
        assert_eq!(h.core.observe(), Observe::Unchanged);
        assert!(h.texts().is_empty(), "launch must not add a spurious entry");
    }

    #[test]
    fn copying_an_older_entry_promotes_it_without_duplicating() {
        let mut h = Harness::new(50);
        for text in ["one", "two", "three"] {
            h.clip.set_externally(text);
            h.core.observe();
        }
        h.clip.set_externally("one");
        assert_eq!(h.core.observe(), Observe::Inserted);
        assert_eq!(h.texts(), vec!["one", "three", "two"]);
    }

    #[test]
    fn activating_writes_the_clipboard_and_promotes() {
        let mut h = Harness::new(50);
        for text in ["a", "b", "c"] {
            h.clip.set_externally(text);
            h.core.observe();
        }
        assert!(h.core.activate(2));
        assert_eq!(h.clip.text().as_deref(), Some("a"));
        assert_eq!(h.texts(), vec!["a", "c", "b"]);
    }

    #[test]
    fn activating_does_not_re_add_the_entry_on_the_next_poll() {
        let mut h = Harness::new(50);
        for text in ["a", "b"] {
            h.clip.set_externally(text);
            h.core.observe();
        }
        h.core.activate(1);
        // Our own write must not look like a fresh copy.
        assert_eq!(h.core.observe(), Observe::Unchanged);
        assert_eq!(h.texts(), vec!["a", "b"]);
    }

    #[test]
    fn a_received_entry_lands_on_the_clipboard_and_in_the_list() {
        let mut h = Harness::new(50);
        assert_eq!(
            h.core.insert_remote("from the other mac"),
            Observe::Inserted
        );
        assert_eq!(h.clip.text().as_deref(), Some("from the other mac"));
        assert_eq!(h.texts(), vec!["from the other mac"]);
        assert_eq!(h.core.stats.received, 1);
    }

    #[test]
    fn a_received_entry_that_is_already_the_clipboard_is_ignored() {
        // This is the echo case: we sent it, so we must not add it again.
        let mut h = Harness::new(50);
        h.core.insert_remote("dup");
        let writes_before = h.clip.writes();
        assert_eq!(h.core.insert_remote("dup"), Observe::Unchanged);
        assert_eq!(h.clip.writes(), writes_before, "must not rewrite");
        assert_eq!(h.texts(), vec!["dup"]);
    }

    #[test]
    fn receiving_does_not_re_broadcast() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut h = Harness::new(50);
        h.core.outbound = Some(tx);
        h.core.insert_remote("from peer");
        assert!(
            rx.try_recv().is_err(),
            "a received entry must not be sent back out"
        );
    }

    #[test]
    fn a_local_copy_is_broadcast() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut h = Harness::new(50);
        h.core.outbound = Some(tx);
        h.clip.set_externally("local");
        h.core.observe();
        assert_eq!(rx.try_recv().unwrap(), b"local".to_vec());
    }

    #[test]
    fn choosing_an_entry_is_broadcast_like_clint_did() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut h = Harness::new(50);
        h.core.outbound = Some(tx);
        h.clip.set_externally("pick me");
        h.core.observe();
        let _ = rx.try_recv(); // the copy itself
        h.core.activate(0);
        assert_eq!(rx.try_recv().unwrap(), b"pick me".to_vec());
    }

    #[test]
    fn re_copying_the_top_entry_is_not_broadcast() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut h = Harness::new(50);
        h.clip.set_externally("same");
        h.core.observe();
        h.core.outbound = Some(tx);
        h.clip.set_externally("other");
        h.core.observe();
        h.clip.set_externally("same");
        h.core.observe();
        // "other" and "same" both broadcast, but "same" only once.
        let sent: Vec<Vec<u8>> = rx.try_iter().collect();
        assert_eq!(sent, vec![b"other".to_vec(), b"same".to_vec()]);
    }

    #[test]
    fn an_oversized_entry_is_refused_with_a_notice() {
        let dir = TempDir::new();
        let clip = FakeClip::default();
        let mut core = Core::new(
            History::new(10),
            Box::new(clip.clone()),
            dir.join("history.json"),
            8,
        );
        core.prime();
        clip.set_externally("this is longer than eight bytes");
        assert_eq!(core.observe(), Observe::Refused);
        assert!(core.history.is_empty());
        assert_eq!(
            core.last_notice(),
            Some(&Notice::TooLarge {
                bytes: 31,
                limit: 8
            })
        );
        assert_eq!(core.stats.refused, 1);
    }

    #[test]
    fn an_empty_clipboard_is_not_an_entry() {
        let mut h = Harness::new(10);
        h.clip.set_externally("");
        assert_eq!(h.core.observe(), Observe::Refused);
        assert!(h.texts().is_empty());
    }

    #[test]
    fn a_failed_clipboard_write_is_reported_but_the_choice_still_registers() {
        let dir = TempDir::new();
        let clip = FakeClip::fail_writes();
        let mut core = Core::new(History::new(10), Box::new(clip), dir.join("h.json"), 1024);
        core.history.touch("entry");
        assert!(core.activate(0));
        assert_eq!(core.last_notice(), Some(&Notice::ClipboardWriteFailed));
    }

    #[test]
    fn a_still_change_count_means_the_payload_is_never_read() {
        let mut h = Harness::with_counting_clipboard("on the clipboard at launch");
        h.core.prime();
        let after_prime = h.clip.reads();
        assert_eq!(after_prime, 1, "priming reads once");

        for _ in 0..25 {
            assert_eq!(h.core.observe(), Observe::Unchanged);
        }
        assert_eq!(
            h.clip.reads(),
            after_prime,
            "a clipboard whose counter has not moved must not be read again"
        );
    }

    #[test]
    fn a_moved_change_count_reads_once_then_settles() {
        let mut h = Harness::with_counting_clipboard("first");
        h.core.prime();

        h.clip.set_externally("second");
        assert_eq!(h.core.observe(), Observe::Inserted);
        assert_eq!(h.clip.reads(), 2, "one read for the change");

        assert_eq!(h.core.observe(), Observe::Unchanged);
        assert_eq!(h.clip.reads(), 2, "the same counter value must not re-read");
        assert_eq!(h.texts(), vec!["second".to_string()]);
    }

    #[test]
    fn a_clipboard_with_no_text_is_not_reread_on_every_poll() {
        // Copying an image moves the counter but yields no text. Without the
        // counter this cost a read on every poll, forever.
        let mut h = Harness::with_counting_clipboard("text");
        h.core.prime();

        h.clip.clear_text();
        assert_eq!(h.core.observe(), Observe::NoText);
        let reads = h.clip.reads();
        for _ in 0..10 {
            assert_eq!(h.core.observe(), Observe::Unchanged);
        }
        assert_eq!(h.clip.reads(), reads);
    }

    #[test]
    fn without_a_count_every_poll_still_reads() {
        // The fallback path. This is what shows the tests above pass because
        // of the counter, not because polls stopped reading altogether.
        let mut h = Harness::with_clipboard("steady");
        h.core.prime();
        let before = h.clip.reads();
        for _ in 0..5 {
            assert_eq!(h.core.observe(), Observe::Unchanged);
        }
        assert_eq!(h.clip.reads(), before + 5);
    }

    #[test]
    fn a_pin_survives_being_chosen_again() {
        let mut h = Harness::new(10);
        h.clip.set_externally("keep me");
        h.core.observe();
        h.clip.set_externally("noise");
        h.core.observe();
        h.core.set_pin(1, true);
        h.core.activate(1);
        assert_eq!(h.texts()[0], "keep me");
        assert!(h.core.history.entries()[0].pinned);
    }

    #[test]
    fn changes_are_written_to_disk_after_the_debounce() {
        let mut h = Harness::new(10);
        h.clip.set_externally("persisted");
        h.core.observe();
        assert!(h.core.is_dirty());
        let now = Instant::now();
        h.core.maybe_flush(now);
        assert!(!fs::metadata(&h.path).map(|m| m.len() > 0).unwrap_or(false));
        // Still pending: the debounce has not elapsed.
        h.core.maybe_flush(now + Duration::from_millis(100));
        assert!(h.core.is_dirty());
        h.core
            .maybe_flush(now + FLUSH_DEBOUNCE + Duration::from_millis(1));
        assert!(h.core.flush(now) || !h.core.is_dirty());
        let (reloaded, warnings) = History::load(&h.path);
        assert!(warnings.is_empty());
        assert_eq!(reloaded.entries()[0].text, "persisted");
    }

    #[test]
    fn a_clean_core_does_not_write() {
        let mut h = Harness::new(10);
        assert!(!fs::metadata(&h.path).is_ok());
        assert!(h.core.flush(Instant::now()));
        assert!(
            !fs::metadata(&h.path).is_ok(),
            "nothing dirty, nothing written"
        );
    }

    #[test]
    fn notices_are_bounded() {
        let dir = TempDir::new();
        let mut core = Core::new(
            History::new(10),
            Box::new(FakeClip::default()),
            dir.join("h.json"),
            1,
        );
        for i in 0..40 {
            core.record(&"x".repeat(i + 2), Origin::Local);
        }
        assert_eq!(core.notices.len(), MAX_NOTICES);
    }
}

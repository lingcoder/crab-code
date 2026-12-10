//! Session-scoped read-state tracking that backs read-before-edit.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crab_core::tool::{ReadRecord, ReadStateFn, RecordReadFn};

/// Canonical key for read-state tracking: the canonicalized path, falling back
/// to the path as-given when it cannot be resolved (e.g. a not-yet-created
/// file). Record and lookup must use the same key.
#[must_use]
pub fn canonical_read_key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Build a fresh session-scoped read-state tracker, returning the
/// `(record, lookup)` closure pair to wire into
/// [`crab_core::tool::ToolContextExt`]. Both share one in-memory store keyed
/// by canonicalized path.
#[must_use]
pub fn new_read_state_tracker() -> (RecordReadFn, ReadStateFn) {
    let store: Arc<Mutex<HashMap<PathBuf, ReadRecord>>> = Arc::new(Mutex::new(HashMap::new()));
    let record: RecordReadFn = {
        let store = Arc::clone(&store);
        Arc::new(move |path: &Path, record: ReadRecord| {
            if let Ok(mut map) = store.lock() {
                map.insert(canonical_read_key(path), record);
            }
        })
    };
    let lookup: ReadStateFn = {
        let store = Arc::clone(&store);
        Arc::new(move |path: &Path| {
            store
                .lock()
                .ok()
                .and_then(|map| map.get(&canonical_read_key(path)).cloned())
        })
    };
    (record, lookup)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_with_hash(byte: u8) -> ReadRecord {
        ReadRecord {
            mtime: None,
            content_hash: Some([byte; 32]),
        }
    }

    #[test]
    fn canonical_read_key_falls_back_for_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet-created.txt");
        assert_eq!(canonical_read_key(&missing), missing);
    }

    #[test]
    fn lookup_matches_record_across_path_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();

        let (record, lookup) = new_read_state_tracker();
        record(&sub.join("..").join(".").join("a.txt"), record_with_hash(7));

        let found = lookup(&file).expect("same file through a different spelling");
        assert_eq!(found.content_hash, Some([7; 32]));
        assert!(lookup(&dir.path().join("b.txt")).is_none());
    }

    #[test]
    fn later_record_replaces_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();

        let (record, lookup) = new_read_state_tracker();
        record(&file, record_with_hash(1));
        record(&file, record_with_hash(2));
        assert_eq!(lookup(&file).unwrap().content_hash, Some([2; 32]));
    }

    #[test]
    fn read_through_symlink_counts_for_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "x").unwrap();
        let link = dir.path().join("link.txt");
        if !crate::test_support::try_symlink_file(&target, &link) {
            return;
        }

        let (record, lookup) = new_read_state_tracker();
        record(&link, record_with_hash(3));
        assert_eq!(lookup(&target).unwrap().content_hash, Some([3; 32]));
    }
}

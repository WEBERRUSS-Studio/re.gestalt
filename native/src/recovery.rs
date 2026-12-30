// ---------------------------------------------------------------------------
// Crash recovery (NR-43) — cache-only autosave
// ---------------------------------------------------------------------------
//
// The explicit-save contract stays: autosave NEVER writes the
// document's own path — it keeps a short-lived snapshot in the app's
// cache dir, offered as a restore on the next start. The pure core
// (key, filename, eviction) is cargo-tested without a display; the
// write/cleanup round trip runs against a temp dir.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The recovery cap: at most this many snapshots (the oldest fall
/// off — the dir stays bounded without a sweep).
pub const RECOVERY_CAP: usize = 20;

/// The autosave debounce (ms): the snapshot-burst cadence — one write
/// per typing burst, not per keystroke.
pub const AUTOSAVE_DEBOUNCE_MS: u64 = 750;

/// FNV-1a 64 over the UTF-8 bytes (the canonical vectors pin it):
/// the key-to-filename hash — no dependency, stable across runs.
pub fn fnv1a64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The recovery key of a tab: a path tab is keyed by its path, an
/// untitled tab by its session-unique id. The key is stable for the
/// tab's life — a save-as moves the key (the caller cleans the old
/// snapshot).
pub fn recovery_key(path: Option<&str>, untitled_id: u64) -> String {
    match path {
        Some(p) => format!("path:{p}"),
        None => format!("untitled:{untitled_id}"),
    }
}

/// The recovery file name for a key: the FNV-1a hash in hex (opaque —
/// the snapshot JSON carries the original path).
pub fn recovery_filename(key: &str) -> String {
    format!("{:016x}.json", fnv1a64(key))
}

/// The eviction decision (pure): the snapshots beyond the cap are the
/// victims, oldest first by mtime. Under the cap: none. The mtime
/// order among equal stamps is arbitrary — the COUNT is the contract.
pub fn eviction_victims(files: &[(String, SystemTime)], cap: usize) -> Vec<String> {
    if files.len() <= cap {
        return Vec::new();
    }
    let mut ordered: Vec<&(String, SystemTime)> = files.iter().collect();
    ordered.sort_by_key(|(_, mtime)| *mtime);
    ordered
        .iter()
        .take(files.len() - cap)
        .map(|(name, _)| name.clone())
        .collect()
}

/// The recovery dir: `$XDG_CACHE_HOME/re-gestalt/recovery/` (the
/// cache-home fallback mirrors the config-dir pattern). None when no
/// home is resolvable — recovery is best-effort, never fatal.
pub fn recovery_dir() -> Option<PathBuf> {
    let cache_home = std::env::var_os("XDG_CACHE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(cache_home.join("re-gestalt").join("recovery"))
}

/// One snapshot's payload: the original path (None = untitled) + the
/// text.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoverySnapshot {
    pub path: Option<String>,
    pub content: String,
}

/// Write one snapshot atomically (temp + rename, the settings pattern):
/// `{"path": ..., "content": ...}`. The caller chooses the concrete filename
/// so a restored tab can retain a unique name instead of reusing an untitled
/// tab id that may still belong to another snapshot.
fn write_recovery_atomic(
    dir: &Path,
    name: &str,
    path: Option<&str>,
    content: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("recovery dir: {e}"))?;
    let snapshot = serde_json::json!({
        "path": path,
        "content": content,
    });
    let target = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, snapshot.to_string()).map_err(|e| format!("recovery write: {e}"))?;
    std::fs::rename(&tmp, &target).map_err(|e| format!("recovery rename: {e}"))?;
    Ok(())
}

/// Write one snapshot to a concrete filename and keep the directory bounded.
pub fn write_recovery_file(
    dir: &Path,
    name: &str,
    path: Option<&str>,
    content: &str,
) -> Result<(), String> {
    write_recovery_atomic(dir, name, path, content)?;
    evict_over_cap(dir);
    Ok(())
}

/// Write one snapshot (atomic — temp + rename, the settings pattern).
/// Evicts the oldest snapshots past the cap. A failure is the caller's to log
/// — recovery never fails the editor.
pub fn write_recovery(
    dir: &Path,
    key: &str,
    path: Option<&str>,
    content: &str,
) -> Result<(), String> {
    write_recovery_file(dir, &recovery_filename(key), path, content)
}

/// Write a restored snapshot under a fresh, non-key-derived filename without
/// eviction. The caller removes the old name only after this write and the
/// restored tab are both ready; the old snapshot therefore survives failures.
pub fn write_recovery_unique(
    dir: &Path,
    path: Option<&str>,
    content: &str,
) -> Result<String, String> {
    loop {
        let name = format!("restored-{}.json", uuid::Uuid::new_v4());
        if dir.join(&name).exists() {
            continue;
        }
        write_recovery_atomic(dir, &name, path, content)?;
        return Ok(name);
    }
}

/// Delete one concrete snapshot filename. A missing file is fine.
pub fn delete_recovery_file(dir: &Path, name: &str) {
    let _ = std::fs::remove_file(dir.join(name));
}

/// Evict the oldest snapshots past the cap (the write keeps the dir
/// bounded). Best-effort: a failure here never blocks the write.
fn evict_over_cap(dir: &Path) {
    let files = list_recovery_files(dir);
    for victim in eviction_victims(&files, RECOVERY_CAP) {
        let _ = std::fs::remove_file(dir.join(victim));
    }
}

/// Delete one snapshot (by key). A missing file is fine (the cleanup
/// runs on paths that may never have been written).
pub fn delete_recovery(dir: &Path, key: &str) {
    let _ = std::fs::remove_file(dir.join(recovery_filename(key)));
}

/// List the snapshots in the dir: file name + mtime, newest first
/// (the restore order). A dir that does not exist lists empty; foreign
/// files (the temp suffix, anything else) are not snapshots.
pub fn list_recovery_files(dir: &Path) -> Vec<(String, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, SystemTime)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                return None;
            }
            let mtime = entry.metadata().ok()?.modified().ok()?;
            Some((name, mtime))
        })
        .collect();
    files.sort_by_key(|(_, mtime)| std::cmp::Reverse(*mtime));
    files
}

/// Read one snapshot. A damaged or foreign file reads as None (the
/// caller logs and moves on — one bad snapshot never blocks the
/// rest).
pub fn read_recovery(dir: &Path, name: &str) -> Option<RecoverySnapshot> {
    let bytes = std::fs::read(dir.join(name)).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let content = value.get("content")?.as_str()?.to_string();
    let path = value
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some(RecoverySnapshot { path, content })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-gestalt-recovery-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fnv1a64_pins_the_canonical_vectors() {
        assert_eq!(fnv1a64(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn the_key_separates_paths_from_untitled_ids() {
        assert_eq!(recovery_key(Some("/a/b.md"), 0), "path:/a/b.md");
        assert_eq!(recovery_key(None, 7), "untitled:7");
    }

    #[test]
    fn the_filename_is_a_stable_hex_name() {
        let name = recovery_filename("path:/a.md");
        assert!(name.ends_with(".json"));
        assert_eq!(name.len(), 16 + 5);
        assert_eq!(name, recovery_filename("path:/a.md"));
        assert_ne!(name, recovery_filename("untitled:1"));
    }

    #[test]
    fn eviction_keeps_the_newest_and_drops_the_oldest() {
        let base = SystemTime::UNIX_EPOCH;
        let at = |secs: u64| base + std::time::Duration::from_secs(secs);
        let files = vec![
            ("new.json".to_string(), at(30)),
            ("mid.json".to_string(), at(20)),
            ("old.json".to_string(), at(10)),
        ];
        assert!(eviction_victims(&files, 3).is_empty());
        assert_eq!(eviction_victims(&files, 2), vec!["old.json".to_string()]);
        assert_eq!(
            eviction_victims(&files, 1),
            vec!["old.json".to_string(), "mid.json".to_string()]
        );
    }

    #[test]
    fn snapshots_round_trip_and_cleanup() {
        let dir = scratch("roundtrip");
        write_recovery(&dir, "path:/a.md", Some("/a.md"), "# hi").unwrap();
        let files = list_recovery_files(&dir);
        assert_eq!(files.len(), 1);
        let snapshot = read_recovery(&dir, &files[0].0).unwrap();
        assert_eq!(snapshot.path.as_deref(), Some("/a.md"));
        assert_eq!(snapshot.content, "# hi");
        delete_recovery(&dir, "path:/a.md");
        assert!(list_recovery_files(&dir).is_empty());
        // Deleting a never-written key is fine (the cleanup runs broadly).
        delete_recovery(&dir, "untitled:99");
    }

    #[test]
    fn an_untitled_snapshot_carries_no_path() {
        let dir = scratch("untitled");
        write_recovery(&dir, "untitled:3", None, "fresh text").unwrap();
        let files = list_recovery_files(&dir);
        let snapshot = read_recovery(&dir, &files[0].0).unwrap();
        assert_eq!(snapshot.path, None);
        assert_eq!(snapshot.content, "fresh text");
    }

    #[test]
    fn unique_restore_files_do_not_consume_or_alias_old_snapshots() {
        let dir = scratch("unique-restore");
        let old_name = recovery_filename("untitled:7");
        write_recovery(&dir, "untitled:7", None, "fresh text").unwrap();
        let first = write_recovery_unique(&dir, None, "fresh text").unwrap();
        let second = write_recovery_unique(&dir, Some("/a.md"), "path text").unwrap();
        assert_ne!(first, second);
        assert_ne!(first, old_name);
        assert_ne!(second, old_name);
        assert!(dir.join(&old_name).exists());
        assert_eq!(read_recovery(&dir, &first).unwrap().content, "fresh text");
        assert_eq!(
            read_recovery(&dir, &second).unwrap().path.as_deref(),
            Some("/a.md")
        );
        delete_recovery_file(&dir, &old_name);
        assert!(!dir.join(old_name).exists());
        assert!(dir.join(first).exists());
        assert!(dir.join(second).exists());
    }

    #[test]
    fn a_failed_snapshot_write_keeps_the_original_snapshot() {
        let dir = scratch("write-failure");
        let old_name = recovery_filename("untitled:7");
        write_recovery(&dir, "untitled:7", None, "fresh text").unwrap();
        // A directory at the destination makes the atomic rename fail while
        // leaving the original snapshot available for the next offer.
        let new_name = recovery_filename("untitled:8");
        std::fs::create_dir(dir.join(&new_name)).unwrap();
        assert!(write_recovery_file(&dir, &new_name, None, "fresh text").is_err());
        assert!(read_recovery(&dir, &old_name).is_some());
    }

    #[test]
    fn a_damaged_snapshot_reads_as_none() {
        let dir = scratch("damaged");
        std::fs::write(dir.join("bad.json"), "not json").unwrap();
        assert!(read_recovery(&dir, "bad.json").is_none());
    }

    #[test]
    fn autosave_never_touches_the_documents_own_path() {
        // The explicit-save contract, measured: the snapshot rides the
        // cache dir; the original file stays untouched.
        let dir = scratch("guard");
        let doc_path = dir.join("doc.md");
        std::fs::write(&doc_path, "original").unwrap();
        let cache = dir.join("cache");
        write_recovery(
            &cache,
            "path:doc",
            Some(doc_path.to_str().unwrap()),
            "recovered",
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&doc_path).unwrap(), "original");
        let snapshots = list_recovery_files(&cache);
        assert_eq!(snapshots.len(), 1);
        let snapshot = read_recovery(&cache, &snapshots[0].0).unwrap();
        assert_eq!(snapshot.content, "recovered");
        assert_eq!(snapshot.path.as_deref(), doc_path.to_str());
    }

    #[test]
    fn the_write_keeps_the_dir_at_the_cap() {
        let dir = scratch("cap");
        for i in 0..(RECOVERY_CAP + 1) {
            write_recovery(&dir, &format!("untitled:{i}"), None, &format!("c{i}")).unwrap();
        }
        // Rapid writes may share mtime stamps — the eviction order
        // among equals is arbitrary, the COUNT is the contract.
        assert_eq!(list_recovery_files(&dir).len(), RECOVERY_CAP);
    }
}

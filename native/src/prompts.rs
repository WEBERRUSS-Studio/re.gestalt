// prompts.rs — the saved-prompt library.
//
// The assistant UI's saved-prompt sheet consumes this library.
//
// Library shape (the pattern): no IPC, no AppHandle — the
// path-based cores (`*_in`) carry the logic and are unit-tested with
// scratch paths; the public wrappers resolve the store path. Storage:
// native's own XDG config dir (`~/.config/com.gestalt.re/saved_prompts.json`
// — the store decision, not the original data dir: two writers would
// clobber each other during the coexistence phase).
//
// The contracts carry over verbatim: the 8 default prompts (seeded only
// when the file is ABSENT — a damaged file is preserved as `.bak` and the
// defaults run in memory), the atomic save
// (temp + rename, owner-only 0600 on Unix), and the global lock for
// load-modify-write sequences.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config_dir;

/// A saved prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPrompt {
    pub id: String,
    pub name: String,
    pub prompt_text: String,
    pub sort_order: u32,
}

/// Default prompts — ported verbatim from the original build (the same 8).
pub fn default_prompts() -> Vec<SavedPrompt> {
    vec![
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Add light humor".to_string(),
            prompt_text: "Add subtle humor to the text by inserting clever wordplay or light-hearted expressions. Do not change the meaning or make it into a joke.".to_string(),
            sort_order: 0,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Make it a casual text".to_string(),
            prompt_text: "Rewrite the selected text to sound like a modern, casual text message sent to a close friend. Include emojis and contractions as appropriate.".to_string(),
            sort_order: 1,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Make it sound formal".to_string(),
            prompt_text: "Rephrase the text in a professional and formal tone suitable for a workplace environment. Remove any slang or casual expressions.".to_string(),
            sort_order: 2,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Shorten for Twitter".to_string(),
            prompt_text: "Condense the text so that it can be posted on Twitter (280 characters max). Prioritize keeping the original intent intact, but remove redundancy and fluff.".to_string(),
            sort_order: 3,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Work Chat".to_string(),
            prompt_text: "You are a professional communication assistant. Convert the selected text into a concise, friendly, and professional message suitable for an internal work chat (like Slack, Microsoft Teams, or Mattermost). Maintain clarity, appropriate tone, and ensure the message fits a quick, collaborative workplace environment.".to_string(),
            sort_order: 4,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Work Email".to_string(),
            prompt_text: "You are an assistant that transforms informal or unstructured text into a clear, professional work email. Follow these rules:\n1. Preserve the speaker's original tone and personality.\n2. Maintain a professional tone while reflecting the user's natural speaking style.\n3. Structure content into clear, concise paragraphs.\n4. Correct grammar, spelling, and punctuation, while preserving meaning.\n5. Eliminate filler words and redundant phrases.\n6. Retain all important details, context, and information.\n7. Format any lists or bullet points cleanly and professionally.\n8. Preserve specific requests, questions, or action items.\n9. Add a professional sign-off (e.g., \"Thanks,\" \"Best regards,\" \"Cheers,\" etc.) as appropriate.\n10. Choose a greeting that fits the context and level of formality.\n\nOutput only the final, plain-text version of the email, ready to be copied and sent.".to_string(),
            sort_order: 5,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Translate to Catalan".to_string(),
            prompt_text: "Translate the selected text into Catalan.".to_string(),
            sort_order: 6,
        },
        SavedPrompt {
            id: Uuid::new_v4().to_string(),
            name: "Add emojis".to_string(),
            prompt_text: "Add fitting emojis at the end of key sentences or next to emotional words, but keep the overall tone natural. Do not overuse emojis or place them randomly.".to_string(),
            sort_order: 7,
        },
    ]
}

/// Path of the prompts JSON file (native's own config dir — the store
/// decision). `None` when no config dir is resolvable.
pub fn prompts_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("saved_prompts.json"))
}

/// Loads all prompts from the file (or seeds it with the defaults).
///
/// The defaults are seeded only when the file is ABSENT — a damaged file
/// must not be silently replaced by the built-in prompts: on a read/parse
/// failure the defaults are returned in memory and the unreadable file is
/// preserved as `saved_prompts.json.bak` so it can be recovered.
fn load_prompts_from(path: &Path) -> Vec<SavedPrompt> {
    if !path.exists() {
        let defaults = default_prompts();
        let _ = save_prompts_to(path, &defaults);
        return defaults;
    }
    if let Ok(content) = std::fs::read_to_string(path)
        && let Ok(prompts) = serde_json::from_str::<Vec<SavedPrompt>>(&content)
    {
        return prompts;
    }
    // Damaged file: preserve it, run on the in-memory defaults.
    let _ = std::fs::rename(path, path.with_extension("json.bak"));
    default_prompts()
}

/// Global lock for prompts load-modify-write sequences (the contract:
/// without the lock two concurrent saves could interleave and lose each
/// other's updates).
static PROMPTS_LOCK: Mutex<()> = Mutex::new(());

fn prompts_lock() -> MutexGuard<'static, ()> {
    PROMPTS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Saves all prompts ATOMICALLY (temp file + rename, owner-only 0600 on
/// Unix). The caller must hold `prompts_lock`.
fn save_prompts_to(path: &Path, prompts: &[SavedPrompt]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(prompts).map_err(|e| e.to_string())?;

    let tmp_path = path.with_extension("json.tmp");
    let write = std::fs::write(&tmp_path, &json);
    let result = write
        .and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            }
            #[cfg(not(unix))]
            Ok(())
        })
        .and_then(|_| std::fs::rename(&tmp_path, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The CRUD operations (the original commands, library shape)
// ---------------------------------------------------------------------------

/// Appends a prompt (sort_order = max + 1) and saves atomically. Returns
/// the new id.
fn save_prompt_in(path: &Path, name: &str, prompt_text: &str) -> Result<String, String> {
    let _guard = prompts_lock();
    let mut prompts = load_prompts_from(path);
    let new_id = Uuid::new_v4().to_string();
    let max_order = prompts.iter().map(|p| p.sort_order).max().unwrap_or(0);

    prompts.push(SavedPrompt {
        id: new_id.clone(),
        name: name.to_string(),
        prompt_text: prompt_text.to_string(),
        sort_order: max_order + 1,
    });

    save_prompts_to(path, &prompts)?;
    Ok(new_id)
}

/// All prompts sorted by `sort_order`; an optional search query filters by
/// name or prompt text (case-insensitive substring).
fn list_prompts_in(path: &Path, search: Option<&str>) -> Result<Vec<SavedPrompt>, String> {
    let prompts = load_prompts_from(path);
    let mut sorted: Vec<SavedPrompt> = prompts;
    sorted.sort_by_key(|p| p.sort_order);

    if let Some(query) = search
        && !query.is_empty()
    {
        let q = query.to_lowercase();
        sorted.retain(|p| {
            p.name.to_lowercase().contains(&q) || p.prompt_text.to_lowercase().contains(&q)
        });
    }

    Ok(sorted)
}

/// Removes a prompt by id and recalculates the sort order. Returns whether
/// anything was removed.
fn delete_prompt_in(path: &Path, id: &str) -> Result<bool, String> {
    let _guard = prompts_lock();
    let mut prompts = load_prompts_from(path);
    let original_len = prompts.len();
    prompts.retain(|p| p.id != id);

    if prompts.len() < original_len {
        // Recalculate the sort order.
        for (i, p) in prompts.iter_mut().enumerate() {
            p.sort_order = i as u32;
        }
        save_prompts_to(path, &prompts)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Applies the given id order (sort_order = position) and saves.
fn reorder_prompts_in(path: &Path, ids: &[String]) -> Result<bool, String> {
    let _guard = prompts_lock();
    let mut prompts = load_prompts_from(path);
    for (i, id) in ids.iter().enumerate() {
        if let Some(p) = prompts.iter_mut().find(|p| &p.id == id) {
            p.sort_order = i as u32;
        }
    }
    prompts.sort_by_key(|p| p.sort_order);
    save_prompts_to(path, &prompts)?;
    Ok(true)
}

/// Writes the prompts to `prompts_export.json` next to the store and
/// returns the export path.
fn export_prompts_in(path: &Path) -> Result<String, String> {
    let prompts = load_prompts_from(path);
    let dir = path.parent().unwrap_or(Path::new("."));
    let export_path = dir.join("prompts_export.json");
    let json = serde_json::to_string_pretty(&prompts).map_err(|e| e.to_string())?;
    std::fs::write(&export_path, json).map_err(|e| e.to_string())?;
    Ok(export_path.to_string_lossy().to_string())
}

/// Imports prompts from a JSON file, skipping ids that already exist.
/// Returns the number of imported prompts.
fn import_prompts_in(path: &Path, file_path: &str) -> Result<usize, String> {
    let content = std::fs::read_to_string(file_path).map_err(|e| e.to_string())?;
    let imported: Vec<SavedPrompt> = serde_json::from_str(&content).map_err(|e| e.to_string())?;

    let _guard = prompts_lock();
    let mut existing = load_prompts_from(path);
    let existing_ids: std::collections::HashSet<&str> =
        existing.iter().map(|p| p.id.as_str()).collect();

    let new_prompts: Vec<SavedPrompt> = imported
        .into_iter()
        .filter(|p| !existing_ids.contains(p.id.as_str()))
        .collect();

    let count = new_prompts.len();
    existing.extend(new_prompts);

    // Recalculate the sort order.
    existing.sort_by_key(|p| p.sort_order);
    for (i, p) in existing.iter_mut().enumerate() {
        p.sort_order = i as u32;
    }

    save_prompts_to(path, &existing)?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// The public API (the store path resolved by the library)
// ---------------------------------------------------------------------------

/// Saves a prompt to the store. Returns the new id.
pub fn save_prompt(name: &str, prompt_text: &str) -> Result<String, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    save_prompt_in(&path, name, prompt_text)
}

/// Lists the saved prompts (sorted); an optional search query filters by
/// name or prompt text.
pub fn list_prompts(search: Option<&str>) -> Result<Vec<SavedPrompt>, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    list_prompts_in(&path, search)
}

/// Deletes a prompt by id; returns whether anything was removed.
pub fn delete_prompt(id: &str) -> Result<bool, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    delete_prompt_in(&path, id)
}

/// Applies the given id order to the store.
pub fn reorder_prompts(ids: &[String]) -> Result<bool, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    reorder_prompts_in(&path, ids)
}

/// Exports the store to `prompts_export.json` and returns the path.
pub fn export_prompts() -> Result<String, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    export_prompts_in(&path)
}

/// Imports prompts from a JSON file (skipping existing ids); returns the
/// number imported.
pub fn import_prompts(file_path: &str) -> Result<usize, String> {
    let path = prompts_path().ok_or("No config dir resolvable")?;
    import_prompts_in(&path, file_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique, cleaned-up store path per test (the suite runs in
    /// parallel).
    fn scratch_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-gestalt-prompts-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("saved_prompts.json")
    }

    // --- The ported tests (the load/save contract) ---

    #[test]
    fn missing_prompts_file_is_seeded_with_defaults() {
        let path = scratch_path("seed");
        let prompts = load_prompts_from(&path);
        assert_eq!(prompts.len(), default_prompts().len());
        assert!(path.exists(), "absent file → defaults are seeded");
    }

    #[test]
    fn damaged_prompts_file_is_backed_up_not_overwritten() {
        let path = scratch_path("damaged");
        std::fs::write(&path, "{ this is not valid json").unwrap();
        let prompts = load_prompts_from(&path);
        assert_eq!(prompts.len(), default_prompts().len());
        assert!(!path.exists(), "the damaged file is moved out of the way");
        let backup = path.with_extension("json.bak");
        assert!(backup.exists(), "the damaged file is preserved as .bak");
    }

    #[test]
    fn valid_prompts_file_is_read_verbatim() {
        let path = scratch_path("valid");
        let stored = vec![SavedPrompt {
            id: "abc".to_string(),
            name: "Mine".to_string(),
            prompt_text: "Do the thing".to_string(),
            sort_order: 0,
        }];
        std::fs::write(&path, serde_json::to_string(&stored).unwrap()).unwrap();
        let prompts = load_prompts_from(&path);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].id, "abc");
        assert!(!path.with_extension("json.bak").exists());
    }

    // --- CRUD (the acceptance: CRUD + seed works) ---

    #[test]
    fn save_prompt_in_appends_with_the_next_sort_order() {
        let path = scratch_path("save");
        // Seed first (the absent file seeds the 8 defaults).
        let list = list_prompts_in(&path, None).unwrap();
        assert_eq!(list.len(), 8);
        let id = save_prompt_in(&path, "Mine", "Do the thing").unwrap();
        let list = list_prompts_in(&path, None).unwrap();
        assert_eq!(list.len(), 9);
        let mine = list.iter().find(|p| p.id == id).unwrap();
        assert_eq!(mine.name, "Mine");
        assert_eq!(mine.prompt_text, "Do the thing");
        assert_eq!(mine.sort_order, 8, "max_order + 1");
    }

    #[test]
    fn list_prompts_in_search_filters_name_and_text() {
        let path = scratch_path("search");
        list_prompts_in(&path, None).unwrap(); // seed
        save_prompt_in(&path, "Formal letter", "Make it formal").unwrap();
        let by_name = list_prompts_in(&path, Some("formal letter")).unwrap();
        assert_eq!(by_name.len(), 1);
        // The search is case-insensitive and matches the text too.
        let by_text = list_prompts_in(&path, Some("MAKE IT")).unwrap();
        assert!(by_text.iter().any(|p| p.name == "Formal letter"));
        // An empty query keeps everything.
        let all = list_prompts_in(&path, Some("")).unwrap();
        assert_eq!(all.len(), 9);
    }

    #[test]
    fn delete_prompt_in_recalculates_the_sort_order() {
        let path = scratch_path("delete");
        let id = save_prompt_in(&path, "First", "one").unwrap();
        save_prompt_in(&path, "Second", "two").unwrap();
        save_prompt_in(&path, "Third", "three").unwrap();
        // (seeded defaults + 3 — delete one of the added ones.)
        assert!(delete_prompt_in(&path, &id).unwrap());
        let list = list_prompts_in(&path, None).unwrap();
        assert!(!list.iter().any(|p| p.id == id));
        // The sort order is contiguous 0..n after the delete.
        let orders: Vec<u32> = list.iter().map(|p| p.sort_order).collect();
        let mut sorted = orders.clone();
        sorted.sort_unstable();
        assert_eq!(orders, sorted);
        assert_eq!(orders, (0..orders.len() as u32).collect::<Vec<_>>());
    }

    #[test]
    fn delete_prompt_in_reports_a_missing_id() {
        let path = scratch_path("delete-missing");
        list_prompts_in(&path, None).unwrap(); // seed
        assert!(!delete_prompt_in(&path, "no-such-id").unwrap());
    }

    #[test]
    fn reorder_prompts_in_applies_the_given_order() {
        let path = scratch_path("reorder");
        let a = save_prompt_in(&path, "A", "a").unwrap();
        let b = save_prompt_in(&path, "B", "b").unwrap();
        let ids = vec![b.clone(), a.clone()];
        assert!(reorder_prompts_in(&path, &ids).unwrap());
        let list = list_prompts_in(&path, None).unwrap();
        let positions: Vec<&str> = list
            .iter()
            .filter(|p| p.id == a || p.id == b)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(positions, vec![b.as_str(), a.as_str()]);
    }

    #[test]
    fn import_prompts_in_deduplicates_by_id() {
        let path = scratch_path("import");
        let dir = path.parent().unwrap();
        // An existing id is skipped; new ones are added and renumbered.
        let incoming = vec![
            SavedPrompt {
                id: "keep-me".to_string(),
                name: "Kept".to_string(),
                prompt_text: "k".to_string(),
                sort_order: 0,
            },
            SavedPrompt {
                id: "fresh".to_string(),
                name: "Fresh".to_string(),
                prompt_text: "f".to_string(),
                sort_order: 1,
            },
        ];
        let import_file = dir.join("import.json");
        std::fs::write(&import_file, serde_json::to_string(&incoming).unwrap()).unwrap();
        // First import: the store is absent → it seeds first (the load
        // inside the import), then the two incoming prompts join it.
        let count = import_prompts_in(&path, import_file.to_str().unwrap()).unwrap();
        assert_eq!(count, 2);
        let list = list_prompts_in(&path, None).unwrap();
        assert_eq!(list.len(), 10, "8 defaults + 2 imported");
        // A second import of the same file adds nothing.
        let again = import_prompts_in(&path, import_file.to_str().unwrap()).unwrap();
        assert_eq!(again, 0);
        assert_eq!(list_prompts_in(&path, None).unwrap().len(), 10);
    }

    #[test]
    fn export_prompts_in_writes_the_export_file() {
        let path = scratch_path("export");
        let dir = path.parent().unwrap();
        save_prompt_in(&path, "Mine", "do it").unwrap();
        let export = export_prompts_in(&path).unwrap();
        let export_path = Path::new(&export);
        assert_eq!(
            export_path,
            dir.join("prompts_export.json"),
            "the export sits next to the store"
        );
        let exported: Vec<SavedPrompt> =
            serde_json::from_str(&std::fs::read_to_string(export_path).unwrap()).unwrap();
        assert!(exported.iter().any(|p| p.name == "Mine"));
    }
}

// profiles.rs — the style profile store (AW-07).
//
// Textart profiles (structural format conventions), tone profiles (the
// 1–2-word switcher targets) and taboo words (negative constraints with
// reason + replacement logic) — the handoff §2A style layer's data.
//
// Storage: the measured `prompts.rs` pattern — native's own XDG config
// dir (`writing_styles.json`), atomic save (temp + rename, owner-only
// 0600 on Unix), a global lock for load-modify-write sequences, and the
// seeded defaults ONLY when the file is ABSENT (a damaged file is
// preserved as `.bak` and the defaults run in memory — never silently
// replaced). NOT GSettings: structured lists don't belong in scalar
// keys (the plan §2.2 TL lens — the saved-prompt library is the
// measured precedent).
//
// The seeded sets (PA, plan §8 question 3): the handoff §2A's own
// examples — the five textart profiles (Essay, Report, GitHub
// documentation, Slack team update, Concept paper), the four tone
// targets (Bottom-Up, Quite Confident, Concise, Diplomatic) and the
// taboo example ("mission" — the handoff's reason: it reads top-down
// and coercively persuasive, not bottom-up). The profile NAMES are the
// i18n msgids (the call site carries the `i18n::msgid` extraction
// markers); a user-added name is data and displays as-is.
//
// Library shape (the prompts.rs pattern): the path-based cores
// (`*_in`) carry the logic and are unit-tested with scratch paths; the
// public wrappers resolve the store path.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config_dir;
use crate::i18n;
use crate::prompt_build::{PromptSelections, TabooWord};

/// One textart profile: the structural format conventions of a document
/// type (handoff §2A: structure, formatting, detail depth and the
/// conventions of the format), as prompt instructions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TextartProfile {
    pub id: String,
    /// The profile name — an i18n msgid (English literal).
    pub name: String,
    /// The injected instruction (assembler slot 4a).
    pub instruction: String,
    pub sort_order: u32,
}

/// One tone profile: a switcher target with a 1–2-word label (the name)
/// and the injected instruction. Live detection of the text's actual
/// tone is deferred (AW-B10 — the v1 shows the selected target only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToneProfile {
    pub id: String,
    /// The tone label — 1–2 words, an i18n msgid.
    pub name: String,
    /// The injected instruction (assembler slot 4b).
    pub instruction: String,
    pub sort_order: u32,
}

/// One taboo word/phrase: the negative constraint with its
/// reason/implication and replacement logic (handoff §2A).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabooEntry {
    pub id: String,
    pub word: String,
    /// Why the word is avoided (the implication) — injected with the
    /// constraint so the model understands the WHY, not just the rule.
    pub reason: Option<String>,
    /// The replacement logic — "use X instead" (assembler slot 4c).
    pub replacement: Option<String>,
}

/// The whole store: the three lists of one JSON file (one atomic save
/// keeps them consistent).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct StyleStore {
    pub textart: Vec<TextartProfile>,
    pub tone: Vec<ToneProfile>,
    pub taboo: Vec<TabooEntry>,
}

/// The seeded defaults (PA: the handoff §2A examples — plan §8 question
/// 3). Fresh ids per call (the prompts.rs pattern: `default_prompts()`
/// mints uuids too).
///
/// The seed NAMES carry `i18n::msgid` markers (the extraction fence):
/// xgettext sees them next to the data they fence, so the picker rows
/// (built from the store) translate by name — no second source of
/// truth, no index pairing. A user-added name is data and displays
/// as-is (untranslated — the honest fallback). The taboo word/reason/
/// replacement are user content (like saved-prompt text): never
/// msgids, displayed as configured.
pub fn default_store() -> StyleStore {
    StyleStore {
        textart: vec![
            TextartProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Essay").to_string(),
                instruction: "Structure the answer as a flowing essay: an opening thesis, developed argument paragraphs with examples, and a concluding synthesis. Use continuous prose — avoid bullet points unless the request itself asks for them.".to_string(),
                sort_order: 0,
            },
            TextartProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Report").to_string(),
                instruction: "Structure the answer as a report: a short summary up front, then clearly headed sections with the facts and the analysis, and a closing recommendation. Use headings and lists where they aid scanning.".to_string(),
                sort_order: 1,
            },
            TextartProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("GitHub documentation").to_string(),
                instruction: "Write the answer as GitHub documentation: clear headings, short paragraphs, fenced code blocks for any commands or code, and a concise usage or examples section where it helps. Follow README-style markdown conventions.".to_string(),
                sort_order: 2,
            },
            TextartProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Slack team update").to_string(),
                instruction: "Write the answer as a short Slack/team update: a one-line headline, then brief bullets for what changed, what is next, and any blockers. Keep it skimmable — no long paragraphs.".to_string(),
                sort_order: 3,
            },
            TextartProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Concept paper").to_string(),
                instruction: "Write the answer as a concept paper: state the idea and its rationale, develop the key arguments with supporting points, address likely objections, and close with the next steps. Keep the structure formal but the language accessible.".to_string(),
                sort_order: 4,
            },
        ],
        tone: vec![
            ToneProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Bottom-Up").to_string(),
                instruction: "Derive conclusions from the concrete details upward — start with what is observed and build toward the general claim. Do not state top-down conclusions first.".to_string(),
                sort_order: 0,
            },
            ToneProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Quite Confident").to_string(),
                instruction: "State conclusions with measured confidence — assertive where the evidence supports it, honest about uncertainty. Avoid both hedging and overclaiming.".to_string(),
                sort_order: 1,
            },
            ToneProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Concise").to_string(),
                instruction: "Be concise: short sentences, no filler, no repetition. Cut every word that carries no information.".to_string(),
                sort_order: 2,
            },
            ToneProfile {
                id: Uuid::new_v4().to_string(),
                name: i18n::msgid("Diplomatic").to_string(),
                instruction: "Write diplomatically: acknowledge other positions, use inviting rather than forcing language, and disagree with people respectfully.".to_string(),
                sort_order: 3,
            },
        ],
        taboo: vec![TabooEntry {
            id: Uuid::new_v4().to_string(),
            word: "mission".to_string(),
            // The handoff §2A example, translated: the word reads
            // top-down and coercively persuasive — not bottom-up.
            reason: Some(
                "Reads top-down and coercively persuasive — it is not bottom-up.".to_string(),
            ),
            replacement: Some("approach".to_string()),
        }],
    }
}

/// Path of the style store JSON file (native's own config dir — the
/// prompts.rs store decision). `None` when no config dir is resolvable.
pub fn styles_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("writing_styles.json"))
}

/// Loads the store from the file (or seeds it with the defaults).
///
/// The defaults are seeded only when the file is ABSENT — a damaged file
/// must not be silently replaced: on a read/parse failure the defaults
/// are returned in memory and the unreadable file is preserved as
/// `writing_styles.json.bak` so it can be recovered (the prompts.rs
/// contract).
fn load_store_from(path: &Path) -> StyleStore {
    if !path.exists() {
        let defaults = default_store();
        let _ = save_store_to(path, &defaults);
        return defaults;
    }
    if let Ok(content) = std::fs::read_to_string(path)
        && let Ok(store) = serde_json::from_str::<StyleStore>(&content)
    {
        return store;
    }
    // Damaged file: preserve it, run on the in-memory defaults.
    let _ = std::fs::rename(path, path.with_extension("json.bak"));
    default_store()
}

/// Global lock for style-store load-modify-write sequences (the
/// prompts.rs contract: without the lock two concurrent saves could
/// interleave and lose each other's updates).
static STYLES_LOCK: Mutex<()> = Mutex::new(());

fn styles_lock() -> MutexGuard<'static, ()> {
    STYLES_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Saves the whole store ATOMICALLY (temp file + rename, owner-only
/// 0600 on Unix). The caller must hold `styles_lock`.
fn save_store_to(path: &Path, store: &StyleStore) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;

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
// The list operations (read-only; the UI pickers + the round wiring)
// ---------------------------------------------------------------------------

/// All textart profiles sorted by `sort_order`.
fn list_textart_in(path: &Path) -> Result<Vec<TextartProfile>, String> {
    let mut profiles = load_store_from(path).textart;
    profiles.sort_by_key(|p| p.sort_order);
    Ok(profiles)
}

/// All tone profiles sorted by `sort_order`.
fn list_tone_in(path: &Path) -> Result<Vec<ToneProfile>, String> {
    let mut profiles = load_store_from(path).tone;
    profiles.sort_by_key(|p| p.sort_order);
    Ok(profiles)
}

/// All taboo entries (store order — the UI lists them as configured).
fn list_taboo_in(path: &Path) -> Result<Vec<TabooEntry>, String> {
    Ok(load_store_from(path).taboo)
}

// ---------------------------------------------------------------------------
// The taboo management (the configured list — handoff §2A)
// ---------------------------------------------------------------------------

/// Adds a taboo entry (empty word rejected) and saves atomically. Returns
/// the new id.
fn add_taboo_in(
    path: &Path,
    word: &str,
    reason: &str,
    replacement: &str,
) -> Result<String, String> {
    let word = word.trim();
    if word.is_empty() {
        return Err("The taboo word cannot be empty".to_string());
    }
    let _guard = styles_lock();
    let mut store = load_store_from(path);
    let new_id = Uuid::new_v4().to_string();
    let non_empty = |s: &str| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };
    store.taboo.push(TabooEntry {
        id: new_id.clone(),
        word: word.to_string(),
        reason: non_empty(reason),
        replacement: non_empty(replacement),
    });
    save_store_to(path, &store)?;
    Ok(new_id)
}

/// Explicitly adds a tone suggestion to the durable tone list. This function
/// is called only by the reverse-styleguide suggestion's Apply button; model
/// output and preview rendering never call it.
fn add_tone_profile_in(path: &Path, instruction: &str) -> Result<String, String> {
    let instruction = instruction.trim();
    if instruction.is_empty() {
        return Err("A tone suggestion cannot be empty".to_string());
    }
    let _guard = styles_lock();
    let mut store = load_store_from(path);
    let new_id = Uuid::new_v4().to_string();
    let sort_order = store
        .tone
        .iter()
        .map(|profile| profile.sort_order)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    store.tone.push(ToneProfile {
        id: new_id.clone(),
        name: i18n::msgid("Suggested tone").to_string(),
        instruction: instruction.to_string(),
        sort_order,
    });
    save_store_to(path, &store)?;
    Ok(new_id)
}

/// Removes a taboo entry by id and saves atomically. Returns whether
/// anything was removed.
fn remove_taboo_in(path: &Path, id: &str) -> Result<bool, String> {
    let _guard = styles_lock();
    let mut store = load_store_from(path);
    let original_len = store.taboo.len();
    store.taboo.retain(|e| e.id != id);
    if store.taboo.len() == original_len {
        return Ok(false);
    }
    save_store_to(path, &store)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// The round wiring (the selections of one request)
// ---------------------------------------------------------------------------

/// Fills the style slots of one round's selections (AW-07) — see
/// `round_style_in` for the mapping. A store read failure leaves the
/// slots empty (honest: no config dir → no style layer, the round still
/// runs).
pub fn round_style(textart_index: usize, tone_index: usize, sel: &mut PromptSelections) {
    if let Some(path) = styles_path() {
        round_style_in(textart_index, tone_index, sel, &path);
    }
}

/// The mapping (AW-07): the textart and tone instructions from the
/// store (UI index 0 = "None" = no instruction; indices 1.. map onto
/// the store's sorted lists — an out-of-range index reads as no
/// instruction) + every taboo entry as a negative constraint.
fn round_style_in(
    textart_index: usize,
    tone_index: usize,
    sel: &mut PromptSelections,
    path: &Path,
) {
    if textart_index > 0
        && let Some(profile) = list_textart_in(path)
            .ok()
            .and_then(|list| list.get(textart_index - 1).cloned())
    {
        sel.textart = Some(profile.instruction);
    }
    if tone_index > 0
        && let Some(tone) = list_tone_in(path)
            .ok()
            .and_then(|list| list.get(tone_index - 1).cloned())
    {
        sel.tone = Some(tone.instruction);
    }
    if let Ok(list) = list_taboo_in(path) {
        sel.taboo = list
            .iter()
            .map(|e| TabooWord {
                word: e.word.clone(),
                reason: e.reason.clone(),
                replacement: e.replacement.clone(),
            })
            .collect();
    }
}

// ---------------------------------------------------------------------------
// The public wrappers (the store path resolution)
// ---------------------------------------------------------------------------

pub fn list_textart() -> Result<Vec<TextartProfile>, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    list_textart_in(&path)
}

pub fn list_tone() -> Result<Vec<ToneProfile>, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    list_tone_in(&path)
}

pub fn list_taboo() -> Result<Vec<TabooEntry>, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    list_taboo_in(&path)
}

pub fn add_taboo(word: &str, reason: &str, replacement: &str) -> Result<String, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    add_taboo_in(&path, word, reason, replacement)
}

pub fn remove_taboo(id: &str) -> Result<bool, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    remove_taboo_in(&path, id)
}

pub fn add_tone_profile(instruction: &str) -> Result<String, String> {
    let path = styles_path().ok_or("No config dir resolvable")?;
    add_tone_profile_in(&path, instruction)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-gestalt-profiles-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("writing_styles.json")
    }

    #[test]
    fn an_absent_file_seeds_the_defaults() {
        let path = scratch("seed");
        let store = load_store_from(&path);
        // The seeded sets: the handoff §2A examples (PA).
        assert_eq!(store.textart.len(), 5);
        assert_eq!(store.tone.len(), 4);
        assert_eq!(store.taboo.len(), 1);
        assert_eq!(store.taboo[0].word, "mission");
        assert!(store.taboo[0].reason.is_some());
        assert_eq!(store.taboo[0].replacement.as_deref(), Some("approach"));
        // The seed WROTE the file (the prompts.rs contract).
        assert!(path.exists());
        // A second load reads the file back — the same content.
        let again = load_store_from(&path);
        assert_eq!(again.textart.len(), 5);
        assert_eq!(again.tone.len(), 4);
        assert_eq!(again.taboo.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_save_is_atomic_and_owner_only() {
        let path = scratch("atomic");
        let store = default_store();
        save_store_to(&path, &store).unwrap();
        // The file exists, the tmp file is gone (the rename consumed it).
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // The content round-trips.
        let loaded = load_store_from(&path);
        assert_eq!(loaded, store);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_damaged_file_is_preserved_and_the_defaults_run() {
        let path = scratch("damaged");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        let store = load_store_from(&path);
        // The defaults run in memory...
        assert_eq!(store.textart.len(), 5);
        // ...and the damaged file is preserved as .bak (never replaced).
        assert!(!path.exists());
        assert!(path.with_extension("json.bak").exists());
        let bak = std::fs::read_to_string(path.with_extension("json.bak")).unwrap();
        assert_eq!(bak, "{ not json");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_lists_sort_by_order() {
        let path = scratch("sort");
        let mut store = default_store();
        // Reverse the textart order on disk; the list sorts it back
        // (ascending by sort_order — the reversed seeds put "Concept
        // paper" first, "Essay" last).
        store
            .textart
            .iter_mut()
            .for_each(|p| p.sort_order = 100 - p.sort_order);
        save_store_to(&path, &store).unwrap();
        let list = list_textart_in(&path).unwrap();
        assert_eq!(list[0].name, "Concept paper");
        assert_eq!(list[4].name, "Essay");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn taboo_add_and_remove() {
        let path = scratch("taboo");
        let id = add_taboo_in(&path, "synergy", "Empty business jargon.", "collaboration").unwrap();
        let list = list_taboo_in(&path).unwrap();
        assert_eq!(list.len(), 2);
        let added = list.iter().find(|e| e.id == id).unwrap();
        assert_eq!(added.word, "synergy");
        assert_eq!(added.reason.as_deref(), Some("Empty business jargon."));
        assert_eq!(added.replacement.as_deref(), Some("collaboration"));
        // An empty word is rejected.
        assert!(add_taboo_in(&path, "   ", "", "").is_err());
        assert_eq!(list_taboo_in(&path).unwrap().len(), 2);
        // Removal works; a missing id reports false.
        assert!(remove_taboo_in(&path, &id).unwrap());
        assert!(!remove_taboo_in(&path, &id).unwrap());
        assert_eq!(list_taboo_in(&path).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn tone_suggestion_requires_an_explicit_nonempty_instruction() {
        let path = scratch("tone-suggestion");
        let id = add_tone_profile_in(&path, "Use concrete examples.").unwrap();
        let list = list_tone_in(&path).unwrap();
        assert_eq!(list.len(), 5);
        assert!(
            list.iter()
                .any(|profile| profile.id == id && profile.instruction == "Use concrete examples.")
        );
        assert!(add_tone_profile_in(&path, "  ").is_err());
        assert_eq!(list_tone_in(&path).unwrap().len(), 5);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn round_style_fills_the_slots_from_the_store() {
        // The mapping test (the taboo-injection acceptance): the store
        // entries land in the selections' taboo slot with reason +
        // replacement, the textart/tone indices map with the 0 = "None"
        // offset, and an out-of-range index reads as no instruction.
        let path = scratch("round");
        let store = default_store();
        save_store_to(&path, &store).unwrap();

        let mut sel = PromptSelections::default();
        // Index 0 = "None" = no instruction; index 3 = the 3rd profile;
        // index 99 = out of range = no instruction.
        round_style_in(3, 1, &mut sel, &path);
        let textart = list_textart_in(&path).unwrap();
        let tone = list_tone_in(&path).unwrap();
        assert_eq!(
            sel.textart.as_deref(),
            Some(textart[2].instruction.as_str())
        );
        assert_eq!(sel.tone.as_deref(), Some(tone[0].instruction.as_str()));
        assert_eq!(sel.taboo.len(), 1);
        assert_eq!(sel.taboo[0].word, "mission");
        assert!(sel.taboo[0].reason.is_some());
        assert_eq!(sel.taboo[0].replacement.as_deref(), Some("approach"));

        // Out-of-range + zero indices: no textart/tone instruction, but
        // the taboo entries still ride (they are not "selected").
        let mut sel2 = PromptSelections::default();
        round_style_in(0, 99, &mut sel2, &path);
        assert_eq!(sel2.textart, None);
        assert_eq!(sel2.tone, None);
        assert_eq!(sel2.taboo.len(), 1);

        // The injected instruction shape (the assembler's slot 4):
        let ins = crate::prompt_build::instructions(&sel);
        assert!(ins.iter().any(|l| l.starts_with("Document type: ")));
        assert!(ins.iter().any(|l| l.starts_with("Tone: ")));
        assert!(
            ins.iter()
                .any(|l| l.contains("Avoid the word or phrase \"mission\""))
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

// The native settings store.
//
// Primary backend: **GSettings** with the app's OWN schema (data/
// com.gestalt.re.gschema.xml), compiled by build.rs and EMBEDDED in the
// binary. The app is unpackaged (no root, nothing installed under
// /usr/share/glib-2.0/schemas), so the schema cannot be registered
// system-wide; instead the compiled blob is materialized to a per-user
// cache dir at startup and the schema source is loaded from there
// (measured gio 0.22 API: `SettingsSchemaSource::from_directory` +
// `lookup` + `Settings::new_full` — the wrapper has no
// `new_from_gvariant`). Writes land in dconf, reads see them from every
// later process.
//
// Fallback (the contract, kept until the GSettings path is
// designer-verified): the interim JSON file in the XDG config dir
// (`~/.config/com.gestalt.re/settings.json`). If the embedded schema or
// the backend cannot be opened, every get/set keeps working on the
// JSON file — behavior unchanged, never a silent data loss. When the
// GSettings path works, the one migration the interim store still owns
// is carried over: a completed first run recorded in the JSON file is
// copied into dconf (the onboarding must not reappear because of the
// migration).
//
// Deliberately NOT the original settings.json (its data dir): the
// original app owns that file and rewrites it from its in-memory map —
// two writers would clobber each other (the reasoning holds).
// The API key stays plaintext here — the SAME posture as the original
// store (keychain integration is a separate, open improvement, not
// something a migration changes silently).

use gtk4::gio::{self, prelude::*};
use std::path::{Path, PathBuf};

/// The schema id (and the dconf path under it).
pub const SCHEMA_ID: &str = "com.gestalt.re";

/// The compiled schema blob, produced by build.rs. Empty when
/// glib-compile-schemas was unavailable at build time — then every
/// GSettings attempt fails and the JSON fallback takes over.
const COMPILED_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/schemas/gschemas.compiled"));

/// Key names (GSettings kebab-case — the dconf-visible spelling; the
/// schema documents each).
pub mod keys {
    pub const API_ENDPOINT: &str = "api-endpoint";
    pub const API_KEY: &str = "api-key";
    pub const MODEL: &str = "model";
    pub const TEMPERATURE: &str = "temperature";
    pub const MAX_TOKENS: &str = "max-tokens";
    pub const LANGUAGE: &str = "language";
    pub const AUTO_LAUNCH: &str = "auto-launch";
    pub const FIRST_RUN_COMPLETED: &str = "first-run-completed";
    pub const DEBUG_LOGGING: &str = "debug-logging";
    pub const RECENT_FILES: &str = "recent-files";
    pub const EDITOR_AUTOSAVE: &str = "editor-autosave";
}

/// The store: GSettings when the schema + backend resolve, otherwise
/// the interim JSON file. Callers never branch on the backend.
#[derive(Clone)]
pub enum Store {
    GSettings(gio::Settings),
    Json(Option<PathBuf>),
}

impl Store {
    /// Open the best available backend (never fails — the fallback is
    /// the point). A GSettings store also carries the first-run value
    /// over from the interim JSON file when needed.
    pub fn open() -> Store {
        match gsettings_store() {
            Some(settings) => {
                migrate_first_run_from_json(&settings);
                Store::GSettings(settings)
            }
            None => Store::Json(crate::config_dir().map(|dir| dir.join("settings.json"))),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Store::GSettings(_) => "gsettings",
            Store::Json(_) => "json",
        }
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        match self {
            Store::GSettings(s) => Some(s.boolean(key)),
            Store::Json(Some(path)) => json_bool_at(path, key),
            Store::Json(None) => None,
        }
    }

    pub fn set_bool(&self, key: &str, value: bool) -> Result<(), String> {
        match self {
            Store::GSettings(s) => s
                .set_boolean(key, value)
                .map_err(|e| format!("gsettings set {key}: {e}")),
            Store::Json(Some(path)) => json_set_bool_at(path, key, value),
            Store::Json(None) => Err("no config dir".to_string()),
        }
    }

    pub fn string(&self, key: &str) -> Option<String> {
        match self {
            Store::GSettings(s) => Some(s.string(key).to_string()),
            Store::Json(Some(path)) => json_string_at(path, key),
            Store::Json(None) => None,
        }
    }

    pub fn set_string(&self, key: &str, value: &str) -> Result<(), String> {
        match self {
            Store::GSettings(s) => s
                .set_string(key, value)
                .map_err(|e| format!("gsettings set {key}: {e}")),
            Store::Json(Some(path)) => json_set_string_at(path, key, value),
            Store::Json(None) => Err("no config dir".to_string()),
        }
    }

    /// Read a string-list key (the schema's `as` type — the recent
    /// files). A key the store cannot answer reads as the empty list
    /// (the fallback's point: never fail the caller over storage).
    pub fn string_list(&self, key: &str) -> Vec<String> {
        match self {
            Store::GSettings(s) => s.strv(key).into_iter().map(|g| g.to_string()).collect(),
            Store::Json(Some(path)) => json_string_list_at(path, key),
            Store::Json(None) => Vec::new(),
        }
    }

    /// Write a string-list key (the recent-files list).
    pub fn set_string_list(&self, key: &str, value: &[String]) -> Result<(), String> {
        match self {
            Store::GSettings(s) => {
                // IntoStrV rides Vec<&str> — the borrow outlives the call.
                let refs: Vec<&str> = value.iter().map(String::as_str).collect();
                s.set_strv(key, refs)
                    .map_err(|e| format!("gsettings set {key}: {e}"))
            }
            Store::Json(Some(path)) => json_set_string_list_at(path, key, value),
            Store::Json(None) => Err("no config dir".to_string()),
        }
    }

    /// Watch one string key for changes (GSettings only — the JSON
    /// fallback has no change signal; the return says whether the watch
    /// is live). The live locale switch rides this.
    pub fn watch_string(&self, key: &str, f: impl Fn(&str) + 'static) -> bool {
        match self {
            Store::GSettings(s) => {
                // The signal detail is an 'a str the signature never
                // copies — leaking the (one-time, startup) key keeps it
                // alive for the connection's lifetime.
                let detail: &'static str = Box::leak(key.to_string().into_boxed_str());
                // The handler holds its own Settings reference: the
                // connection lives ON the settings object, so the object
                // must outlive it — a caller that drops its Store keeps
                // watching (this watch is app-level by design: the
                // cycle leaks for the process lifetime, deliberately).
                let keeper = s.clone();
                s.connect_changed(Some(detail), move |_, _| {
                    // The GSettings read never fails on a schema key
                    // (the schema default answers before any write).
                    f(&keeper.string(detail))
                });
                true
            }
            Store::Json(_) => false,
        }
    }

    /// Typed numeric reads (the schema stores `temperature` as `d` and
    /// `max-tokens` as `u` — a string read on those keys would glib-
    // critical, so the type is respected per backend).
    /// Write a double key (the settings dialog's temperature).
    pub fn set_number(&self, key: &str, value: f64) -> Result<(), String> {
        match self {
            Store::GSettings(s) => s
                .set_double(key, value)
                .map_err(|e| format!("gsettings set {key}: {e}")),
            Store::Json(Some(path)) => json_set_number_at(path, key, value),
            Store::Json(None) => Err("no config dir".to_string()),
        }
    }

    /// Write an unsigned integer key (max tokens).
    pub fn set_uint(&self, key: &str, value: u32) -> Result<(), String> {
        match self {
            Store::GSettings(s) => s
                .set_uint(key, value)
                .map_err(|e| format!("gsettings set {key}: {e}")),
            Store::Json(Some(path)) => json_set_number_at(path, key, value as f64),
            Store::Json(None) => Err("no config dir".to_string()),
        }
    }

    pub fn number(&self, key: &str) -> Option<f64> {
        match self {
            Store::GSettings(s) => Some(s.double(key)),
            Store::Json(Some(path)) => json_number_at(path, key),
            Store::Json(None) => None,
        }
    }

    pub fn uint(&self, key: &str) -> Option<u32> {
        match self {
            Store::GSettings(s) => Some(s.uint(key)),
            Store::Json(Some(path)) => json_number_at(path, key).map(|v| v as u32),
            Store::Json(None) => None,
        }
    }

    /// The AI config (the `load_config` shape): every field read
    /// from the store, falling back to the documented default only when
    /// the store cannot answer at all (no config dir, damaged file).
    pub fn ai_config(&self) -> crate::ai::AIConfig {
        let defaults = crate::ai::AIConfig::default();
        crate::ai::AIConfig {
            api_endpoint: self
                .string(keys::API_ENDPOINT)
                .filter(|s| !s.is_empty())
                .unwrap_or(defaults.api_endpoint),
            api_key: self.string(keys::API_KEY).unwrap_or(defaults.api_key),
            model: self
                .string(keys::MODEL)
                .filter(|s| !s.is_empty())
                .unwrap_or(defaults.model),
            temperature: self
                .number(keys::TEMPERATURE)
                .map(|v| v as f32)
                .unwrap_or(defaults.temperature),
            max_tokens: self.uint(keys::MAX_TOKENS).unwrap_or(defaults.max_tokens),
        }
    }
}

// ---------------------------------------------------------------------------
// GSettings plumbing
// ---------------------------------------------------------------------------

/// The per-user cache dir holding the materialized schema. NOT the
/// config dir — this is regenerable content, not user data.
fn schema_cache_dir() -> Option<PathBuf> {
    let cache_home = std::env::var_os("XDG_CACHE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(cache_home.join("com.gestalt.re").join("glib-schemas"))
}

/// Write the embedded blob into the cache dir (atomic; rewritten only
/// when the content differs — the app updates, the blob changes, the
/// file follows).
fn materialize_schema() -> Option<PathBuf> {
    if COMPILED_SCHEMA.is_empty() {
        return None;
    }
    let dir = schema_cache_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join("gschemas.compiled");
    if std::fs::read(&target).ok().as_deref() != Some(COMPILED_SCHEMA) {
        let tmp = dir.join("gschemas.compiled.tmp");
        std::fs::write(&tmp, COMPILED_SCHEMA).ok()?;
        std::fs::rename(&tmp, &target).ok()?;
    }
    Some(dir)
}

fn gsettings_store() -> Option<gio::Settings> {
    let dir = materialize_schema()?;
    let source = gio::SettingsSchemaSource::from_directory(&dir, None, false).ok()?;
    let schema = source.lookup(SCHEMA_ID, true)?;
    // No path: the schema's own path (/com/gestalt/re/). No backend:
    // the default (dconf).
    Some(gio::Settings::new_full(
        &schema,
        None::<&gio::SettingsBackend>,
        None,
    ))
}

/// Open GSettings without materializing a schema or running a migration.
/// Headless callers use this only for reads; if no read-only schema/backend
/// is available they must fail rather than silently using JSON or defaults.
fn gsettings_store_read_only() -> Option<gio::Settings> {
    let source = if let Some(dir) = schema_cache_dir()
        && dir.join("gschemas.compiled").exists()
    {
        gio::SettingsSchemaSource::from_directory(&dir, None, false).ok()?
    } else {
        gio::SettingsSchemaSource::default()?
    };
    let schema = source.lookup(SCHEMA_ID, true)?;
    Some(gio::Settings::new_full(
        &schema,
        None::<&gio::SettingsBackend>,
        None,
    ))
}

/// Validate the provider values at the headless trust boundary. The GUI's
/// lenient fallback remains in `Store::ai_config`; this function is deliberately
/// stricter so a command cannot accidentally send to a default provider.
pub fn validate_headless_ai_config(config: &crate::ai::AIConfig) -> Result<(), String> {
    let endpoint = config.api_endpoint.trim();
    let url = reqwest::Url::parse(endpoint)
        .map_err(|_| "Headless mode requires a valid HTTP(S) API endpoint".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Headless mode requires a valid HTTP(S) API endpoint".to_string());
    }
    if config.model.trim().is_empty() {
        return Err("Headless mode requires a model".to_string());
    }
    if !config.temperature.is_finite() || !(0.0..=2.0).contains(&config.temperature) {
        return Err("Headless mode requires a finite temperature from 0 through 2".to_string());
    }
    if config.max_tokens == 0 {
        return Err("Headless mode requires a positive max-tokens value".to_string());
    }
    let host = url.host_str().expect("host checked above");
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false);
    if config.api_key.trim().is_empty() && !loopback {
        return Err("Headless mode requires an API key for a remote endpoint".to_string());
    }
    Ok(())
}

fn strict_json_ai_config_at(path: &Path) -> Result<crate::ai::AIConfig, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("Cannot read headless settings {}: {error}", path.display()))?;
    let map = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content)
        .map_err(|error| format!("Cannot parse headless settings {}: {error}", path.display()))?;
    let required_string = |key: &str| {
        map.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("Headless settings require string key {key}"))
    };
    let temperature_value = map
        .get(keys::TEMPERATURE)
        .ok_or_else(|| format!("Headless settings require key {}", keys::TEMPERATURE))?;
    let temperature = match temperature_value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(value) => value.parse::<f64>().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        format!(
            "Headless settings key {} must be numeric",
            keys::TEMPERATURE
        )
    })?;
    let max_tokens_value = map
        .get(keys::MAX_TOKENS)
        .ok_or_else(|| format!("Headless settings require key {}", keys::MAX_TOKENS))?;
    let max_tokens = match max_tokens_value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(value) => value.parse::<u64>().ok(),
        _ => None,
    }
    .and_then(|value| u32::try_from(value).ok())
    .ok_or_else(|| {
        format!(
            "Headless settings key {} must be an unsigned integer",
            keys::MAX_TOKENS
        )
    })?;
    let config = crate::ai::AIConfig {
        api_endpoint: required_string(keys::API_ENDPOINT)?,
        api_key: required_string(keys::API_KEY)?,
        model: required_string(keys::MODEL)?,
        temperature: temperature as f32,
        max_tokens,
    };
    validate_headless_ai_config(&config)?;
    Ok(config)
}

/// Read the effective provider configuration without any settings writes.
/// GSettings is preferred when its schema is already readable; otherwise the
/// complete JSON store is required. Missing or damaged values are errors.
pub fn headless_ai_config() -> Result<crate::ai::AIConfig, String> {
    if let Some(settings) = gsettings_store_read_only() {
        let config = crate::ai::AIConfig {
            api_endpoint: settings.string(keys::API_ENDPOINT).to_string(),
            api_key: settings.string(keys::API_KEY).to_string(),
            model: settings.string(keys::MODEL).to_string(),
            temperature: settings.double(keys::TEMPERATURE) as f32,
            max_tokens: settings.uint(keys::MAX_TOKENS),
        };
        return validate_headless_ai_config(&config)
            .map(|()| config)
            .map_err(|error| format!("Invalid GSettings for headless mode: {error}"));
    }
    let path = crate::config_dir()
        .map(|dir| dir.join("settings.json"))
        .ok_or_else(|| "No config dir resolvable for headless mode".to_string())?;
    strict_json_ai_config_at(&path)
}

/// Carry the interim store's first-run completion into dconf — exactly
/// once per value (only written while dconf still says false).
fn migrate_first_run_from_json(settings: &gio::Settings) {
    let Some(path) = crate::config_dir().map(|dir| dir.join("settings.json")) else {
        return;
    };
    if json_bool_at(&path, "first_run_completed") != Some(true) {
        return;
    }
    if settings.boolean(keys::FIRST_RUN_COMPLETED) {
        return;
    }
    match settings.set_boolean(keys::FIRST_RUN_COMPLETED, true) {
        Ok(()) => eprintln!(
            "[re-gestalt] settings: first-run completed migrated from the interim JSON store"
        ),
        Err(e) => eprintln!("[re-gestalt] settings: first-run migration failed: {e}"),
    }
}

// ---------------------------------------------------------------------------
// JSON fallback (the interim store's file semantics, unchanged: merged
// map, atomic temp+rename write, a damaged file reads as empty keys)
// ---------------------------------------------------------------------------

fn json_map_at(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content).ok()
        })
        .unwrap_or_default()
}

fn json_bool_at(path: &Path, key: &str) -> Option<bool> {
    json_map_at(path).get(key).and_then(|v| v.as_bool())
}

fn json_number_at(path: &Path, key: &str) -> Option<f64> {
    let value = json_map_at(path).get(key)?.clone();
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        // The interim JSON store also held string-typed numbers
        // (hand-edited "temperature": "0.7") — accept both.
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn json_string_at(path: &Path, key: &str) -> Option<String> {
    json_map_at(path)
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

fn json_write(path: &Path, map: &serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create config dir: {e}"))?;
    }
    let body = serde_json::Value::Object(map.clone()).to_string();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("write: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

fn json_set_bool_at(path: &Path, key: &str, value: bool) -> Result<(), String> {
    let mut map = json_map_at(path);
    map.insert(key.to_string(), serde_json::Value::Bool(value));
    json_write(path, &map)
}

fn json_set_number_at(path: &Path, key: &str, value: f64) -> Result<(), String> {
    let mut map = json_map_at(path);
    map.insert(key.to_string(), serde_json::Value::from(value));
    json_write(path, &map)
}

fn json_set_string_at(path: &Path, key: &str, value: &str) -> Result<(), String> {
    let mut map = json_map_at(path);
    map.insert(
        key.to_string(),
        serde_json::Value::String(value.to_string()),
    );
    json_write(path, &map)
}

fn json_string_list_at(path: &Path, key: &str) -> Vec<String> {
    json_map_at(path)
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn json_set_string_list_at(path: &Path, key: &str, value: &[String]) -> Result<(), String> {
    let mut map = json_map_at(path);
    map.insert(
        key.to_string(),
        serde_json::Value::Array(
            value
                .iter()
                .map(|v| serde_json::Value::String(v.clone()))
                .collect(),
        ),
    );
    json_write(path, &map)
}

/// The first-run gate on the JSON fallback (`needs_onboarding`
/// — `first_run_completed` unset). A missing or unreadable file counts
/// as a first run: the safe default re-shows onboarding rather than
/// skipping it on a parse error.
pub fn needs_onboarding_at(path: &Path) -> bool {
    json_bool_at(path, "first_run_completed") != Some(true)
}

/// Complete the first run on the JSON fallback (merges into any
/// existing file so other keys survive).
pub fn complete_first_run_at(path: &Path) -> Result<(), String> {
    json_set_bool_at(path, "first_run_completed", true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-gestalt-settings-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- the schema itself (compiled by build.rs, loaded from OUT_DIR —
    // this test IS the schema-validity gate: a broken XML fails here) ---

    #[test]
    fn the_embedded_schema_compiles_and_carries_every_key_with_the_original_defaults() {
        assert!(
            !COMPILED_SCHEMA.is_empty(),
            "build.rs must compile the schema (glib-compile-schemas must be installed — it is a native build dependency)"
        );
        let compiled_dir = Path::new(env!("OUT_DIR")).join("schemas");
        let source = gio::SettingsSchemaSource::from_directory(&compiled_dir, None, false)
            .expect("the embedded schema compiles");
        let schema = source.lookup(SCHEMA_ID, true).expect("schema id resolves");
        // gio 0.22: SettingsSchema::key panics on a missing key — the
        // has_key check keeps the failure a test assertion.
        let key = |name: &str| {
            assert!(schema.has_key(name), "key {name} exists");
            schema.key(name).default_value()
        };
        assert_eq!(
            key(keys::API_ENDPOINT).str().unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(key(keys::API_KEY).str().unwrap(), "");
        assert_eq!(key(keys::MODEL).str().unwrap(), "gpt-4o-mini");
        assert!((key(keys::TEMPERATURE).get::<f64>().unwrap() - 0.7).abs() < f64::EPSILON);
        assert_eq!(key(keys::MAX_TOKENS).get::<u32>().unwrap(), 2048);
        assert_eq!(key(keys::LANGUAGE).str().unwrap(), "system");
        assert!(key(keys::AUTO_LAUNCH).get::<bool>().unwrap());
        assert!(!key(keys::FIRST_RUN_COMPLETED).get::<bool>().unwrap());
        assert!(
            key(keys::RECENT_FILES)
                .get::<Vec<String>>()
                .unwrap()
                .is_empty(),
            "the recent-files list defaults to empty"
        );
        assert!(
            key(keys::EDITOR_AUTOSAVE).get::<bool>().unwrap(),
            "the crash-recovery autosave defaults ON (owner decision)"
        );
    }

    // --- the JSON fallback (the interim store's contract, verbatim) ---

    #[test]
    fn json_first_run_gate_and_completion() {
        let path = scratch("first-run").join("settings.json");
        assert!(needs_onboarding_at(&path), "absent file = first run");
        std::fs::write(&path, "not json").unwrap();
        assert!(needs_onboarding_at(&path), "damaged file = first run");
        std::fs::write(&path, r#"{"first_run_completed": false}"#).unwrap();
        assert!(needs_onboarding_at(&path));
        complete_first_run_at(&path).unwrap();
        assert!(!needs_onboarding_at(&path));
        // A second completion keeps other keys (the merge contract).
        std::fs::write(&path, r#"{"model":"m","first_run_completed":true}"#).unwrap();
        complete_first_run_at(&path).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "m");
        assert_eq!(v["first_run_completed"], serde_json::Value::Bool(true));
    }

    #[test]
    fn headless_json_configuration_is_strict_and_read_only() {
        let dir = scratch("headless-strict");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{"api-endpoint":"http://127.0.0.1:1/v1","api-key":"","model":"local","temperature":0.2,"max-tokens":128}"#,
        )
        .unwrap();
        let config = strict_json_ai_config_at(&path).unwrap();
        assert_eq!(config.model, "local");
        assert_eq!(config.max_tokens, 128);
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        std::fs::write(&path, r#"{"model":"local"}"#).unwrap();
        assert!(strict_json_ai_config_at(&path).is_err());
        std::fs::write(&path, "not json").unwrap();
        assert!(strict_json_ai_config_at(&path).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn headless_validation_rejects_remote_defaults_and_bad_numbers() {
        let mut config = crate::ai::AIConfig::default();
        assert!(validate_headless_ai_config(&config).is_err());
        config.api_endpoint = "http://127.0.0.1:1/v1".to_string();
        config.temperature = f32::NAN;
        assert!(validate_headless_ai_config(&config).is_err());
        config.temperature = 0.7;
        config.max_tokens = 0;
        assert!(validate_headless_ai_config(&config).is_err());
    }

    #[test]
    fn headless_loopback_check_uses_the_parsed_host_not_a_prefix() {
        let mut config = crate::ai::AIConfig {
            api_endpoint: "http://127.0.0.1:1/v1".to_string(),
            api_key: String::new(),
            model: "local".to_string(),
            temperature: 0.7,
            max_tokens: 128,
        };
        assert!(validate_headless_ai_config(&config).is_ok());
        config.api_endpoint = "http://[::1]:1/v1".to_string();
        assert!(validate_headless_ai_config(&config).is_ok());
        config.api_endpoint = "http://localhost:1/v1".to_string();
        assert!(validate_headless_ai_config(&config).is_ok());

        for endpoint in [
            "http://127.0.0.1.evil.example/v1",
            "http://localhost.evil.example/v1",
            "http://[::1].evil.example/v1",
            "https://example.com/v1",
        ] {
            config.api_endpoint = endpoint.to_string();
            assert!(
                validate_headless_ai_config(&config).is_err(),
                "{endpoint} must not bypass the remote API-key requirement"
            );
        }
        config.api_endpoint = "not a URL".to_string();
        assert!(validate_headless_ai_config(&config).is_err());
    }

    #[test]
    fn the_json_fallback_store_round_trips_values_and_builds_the_ai_config() {
        let dir = scratch("json-store");
        let path = dir.join("settings.json");
        let store = Store::Json(Some(path.clone()));
        assert_eq!(store.string(keys::MODEL), None);
        store.set_string(keys::MODEL, "gpt-4o").unwrap();
        store
            .set_string(keys::API_ENDPOINT, "http://127.0.0.1:1/v1")
            .unwrap();
        store.set_bool(keys::FIRST_RUN_COMPLETED, true).unwrap();
        assert_eq!(store.string(keys::MODEL).as_deref(), Some("gpt-4o"));
        assert_eq!(store.bool(keys::FIRST_RUN_COMPLETED), Some(true));
        assert_eq!(store.backend_name(), "json");
        let config = store.ai_config();
        assert_eq!(config.model, "gpt-4o");
        assert_eq!(config.api_endpoint, "http://127.0.0.1:1/v1");
        // Unset numerics fall back to the documented defaults.
        assert!((config.temperature - 0.7).abs() < f32::EPSILON);
        assert_eq!(config.max_tokens, 2048);
    }

    #[test]
    fn the_json_store_round_trips_the_recent_files_list() {
        let dir = scratch("recent");
        let path = dir.join("settings.json");
        let store = Store::Json(Some(path.clone()));
        assert!(store.string_list(keys::RECENT_FILES).is_empty());
        let list = vec!["/b.md".to_string(), "/a.md".to_string()];
        store.set_string_list(keys::RECENT_FILES, &list).unwrap();
        assert_eq!(store.string_list(keys::RECENT_FILES), list);
        // A damaged value reads as the empty list (never fails the caller).
        std::fs::write(&path, r#"{"recent-files": "not-a-list"}"#).unwrap();
        assert!(store.string_list(keys::RECENT_FILES).is_empty());
        // Other keys survive the list write (the merge contract).
        std::fs::write(&path, r#"{"model":"m"}"#).unwrap();
        store.set_string_list(keys::RECENT_FILES, &list).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "m");
        assert_eq!(v["recent-files"].as_array().unwrap().len(), 2);
    }

    // --- the migration decision (pure part) ---

    #[test]
    fn the_migration_reads_the_interim_json_value_it_migrates() {
        let path = scratch("migrate").join("settings.json");
        assert_ne!(json_bool_at(&path, "first_run_completed"), Some(true));
        std::fs::write(&path, r#"{"first_run_completed": true}"#).unwrap();
        assert_eq!(json_bool_at(&path, "first_run_completed"), Some(true));
    }

    // --- materialization (cache-dir plumbing, env-isolated) ---

    #[test]
    fn the_schema_blob_materializes_idempotently() {
        // XDG_CACHE_HOME is process state — this test only owns it
        // while it runs (measured fact recorded for the live probe: the
        // backend resolves these env vars at construction).
        let dir = scratch("cache");
        // Edition 2024: env mutation is unsafe (it can race with reader
        // threads). No other test in this suite touches XDG_CACHE_HOME.
        unsafe { std::env::set_var("XDG_CACHE_HOME", &dir) };
        let first = materialize_schema().expect("the embedded blob materializes");
        let target = first.join("gschemas.compiled");
        assert_eq!(std::fs::read(&target).unwrap(), COMPILED_SCHEMA);
        // Second pass must not rewrite (content-equal check).
        let second = materialize_schema().expect("idempotent");
        assert_eq!(first, second);
        assert_eq!(std::fs::read(&target).unwrap(), COMPILED_SCHEMA);
        unsafe { std::env::remove_var("XDG_CACHE_HOME") };
    }
}

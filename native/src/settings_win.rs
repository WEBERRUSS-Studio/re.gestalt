// settings_win.rs — the settings dialog.
//
// AdwPreferencesDialog (the modern replacement for the deprecated
// PreferencesWindow; the runtime libadwaita is 1.10). Four pages:
// General / API / Saved Prompts / About — the SettingsDialog tab
// spine. Divergence from the draft+Save model is deliberate (the
// native idiom): every row writes the
// GSettings key the moment it changes — the live language switch (the
// settings watcher) and the assistant's settings bridge consume writes as
// they land, and GSettings itself is the transactional store (the
// original settings.json draft loop had to batch around the IPC).
//
// Retired controls from the tab are NOT rebuilt:
// the trigger-key picker, auto-update, and the opaque-window fallback.
// The debug-logging switch arrives with the logger.

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::ai;
use crate::autostart;
use crate::i18n;
use crate::model_routing::{self, WorkflowStep};
use crate::settings::{self, Store};

/// The language picker's codes: the GSettings `language` value space
/// (the schema summary + the `set_locale` VALID list). Index N of
/// `LANG_CODES` pairs with index N of `LANG_ITEMS`.
pub const LANG_CODES: [&str; 7] = ["system", "en", "de", "fr", "es", "it", "tr"];

/// The picker's item list, as msgids. Only item 0 is a real catalog
/// entry; the locale endonyms are identical msgids in every locale —
/// data, not app strings (the contract). `i18n::combo()`
/// translates the list at bind time and re-renders it on the live
/// locale switch (the selected index survives).
pub const LANG_ITEMS: [&str; 7] = [
    i18n::msgid("System default"),
    "English",
    "Deutsch",
    "Fran\u{e7}ais",
    "Espa\u{f1}ol",
    "Italiano",
    "T\u{fc}rk\u{e7}e",
];

/// The picker index for a stored language value — an unknown value
/// falls back to `system` (index 0), never to a random locale.
pub fn lang_index(code: &str) -> u32 {
    LANG_CODES.iter().position(|c| *c == code).unwrap_or(0) as u32
}

/// The model list contract (the `modelOptions` rule): the
/// configured model is ALWAYS present — a failed or empty fetch still
/// offers it — and the list is deduped.
pub fn model_options(current: &str, available: &[String]) -> Vec<String> {
    let mut out = vec![current.to_string()];
    for m in available {
        if m != current && !out.contains(m) {
            out.push(m.clone());
        }
    }
    out
}

/// The Max Tokens clamp (the save path: `Math.max(1, floor(v))`).
pub fn clamp_tokens(value: f64) -> u32 {
    if value.is_nan() || value < 1.0 {
        1
    } else if value > u32::MAX as f64 {
        u32::MAX
    } else {
        value.floor() as u32
    }
}

/// Open (or rebuild) the settings dialog over `parent`. Every write
/// calls `on_change` (the assistant reloads its AI config from the
/// store on it). The dialog registers its strings with the i18n
/// registry and tracks itself for the live locale switch.
pub fn open(
    app: &gtk::Application,
    parent: &impl IsA<gtk::Window>,
    on_change: impl Fn() + 'static,
) -> adw::PreferencesDialog {
    let store = Store::open();
    let on_change = std::rc::Rc::new(on_change);

    let dlg = adw::PreferencesDialog::new();
    i18n::dialog_title(&dlg, "Settings", &[]);
    dlg.set_search_enabled(true);

    build_general_page(&dlg, app, &store);
    build_api_page(&dlg, &store, &on_change);
    build_prompts_page(&dlg);
    build_about_page(&dlg);

    dlg.present(Some(parent.as_ref()));
    dlg
}

// --- General -------------------------------------------------------------

fn build_general_page(dlg: &adw::PreferencesDialog, app: &gtk::Application, store: &Store) {
    let page = adw::PreferencesPage::new();
    i18n::page_title(&page, "General");
    page.set_icon_name(Some("preferences-system-symbolic"));
    page.set_name(Some("general"));
    let group = adw::PreferencesGroup::new();
    i18n::group_title(&group, "General Settings");
    page.add(&group);

    // The language picker. A GSettings write lands on the watcher
    // (live switch); on the JSON fallback there is no watch signal, so
    // the change is applied inline here. The handler never writes the
    // value it just read (the locale switch re-renders the item model
    // and the guard keeps that from echoing).
    let lang_row = adw::ComboRow::new();
    i18n::row_title(&lang_row, "Language");
    i18n::combo(&lang_row, &LANG_ITEMS);
    let stored = store
        .string(settings::keys::LANGUAGE)
        .unwrap_or_else(|| "system".to_string());
    lang_row.set_selected(lang_index(&stored));
    let store_for_lang = store.clone();
    let app_for_lang = app.clone();
    lang_row.connect_selected_notify(move |row| {
        let code = LANG_CODES[row.selected() as usize % LANG_CODES.len()];
        let current = store_for_lang
            .string(settings::keys::LANGUAGE)
            .unwrap_or_else(|| "system".to_string());
        if current == code {
            return; // the switch re-render echoed — not a user choice
        }
        eprintln!("[re-gestalt] settings: language={code}");
        if let Err(e) = store_for_lang.set_string(settings::keys::LANGUAGE, code) {
            eprintln!("[re-gestalt] settings: language write failed: {e}");
        }
        if store_for_lang.backend_name() != "gsettings" {
            i18n::set_locale(&i18n::resolve_locale(code));
            i18n::retranslate_all(&app_for_lang);
        }
    });
    group.add(&lang_row);

    // The GNOME shortcut card (the trigger is the user's own
    // custom shortcut — the dialog hands them the command to paste).
    let shortcut_row = adw::ActionRow::new();
    i18n::row_title(&shortcut_row, "GNOME Custom Shortcut");
    i18n::row_subtitle(
        &shortcut_row,
        "Create a GNOME custom shortcut (Settings \u{2192} Keyboard \u{2192} Custom Shortcuts) with its Command set to:",
        Vec::<(String, String)>::new(),
    );
    shortcut_row.set_subtitle_selectable(true);
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "re-gestalt".to_string());
    let exe_row = adw::ActionRow::new();
    exe_row.set_title(&exe);
    exe_row.set_subtitle_selectable(true);
    let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
    i18n::tooltip(&copy, "Copy the command");
    let exe_for_copy = exe.clone();
    copy.connect_clicked(move |_| {
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&exe_for_copy);
        }
    });
    exe_row.add_suffix(&copy);
    group.add(&shortcut_row);
    group.add(&exe_row);

    // Launch at login (the XDG autostart entry — the switch
    // APPLIES immediately and rolls back on failure).
    let autostart_row = adw::SwitchRow::new();
    i18n::row_title(&autostart_row, "Start re.gestalt at login");
    autostart_row.set_active(store.bool(settings::keys::AUTO_LAUNCH).unwrap_or(true));
    let store_for_start = store.clone();
    let row_for_start = autostart_row.clone();
    autostart_row.connect_active_notify(move |row| {
        let want = row.is_active();
        let dir = crate::config_dir();
        let Some(dir) = dir else {
            eprintln!("[re-gestalt] autostart: no config dir, the switch is inert");
            return;
        };
        match autostart::set_enabled(&dir, want) {
            Ok(()) => {
                if let Err(e) = store_for_start.set_bool(settings::keys::AUTO_LAUNCH, want) {
                    eprintln!("[re-gestalt] autostart: persist failed: {e}");
                }
                eprintln!(
                    "[re-gestalt] autostart: {}",
                    if want { "enabled" } else { "disabled" }
                );
            }
            Err(e) => {
                // Roll the switch back (the failed registration did happen).
                eprintln!("[re-gestalt] autostart: {e}");
                row_for_start.set_active(!want);
            }
        }
    });
    group.add(&autostart_row);

    // Crash-recovery autosave (NR-43): the switch APPLIES immediately
    // — the editor window reads the flag per typing burst.
    let autosave_row = adw::SwitchRow::new();
    i18n::row_title(&autosave_row, "Autosave for crash recovery");
    i18n::row_subtitle(
        autosave_row.upcast_ref::<adw::ActionRow>(),
        "Keeps a short-lived snapshot of unsaved documents in the cache folder — never in the document's own file.",
        Vec::<(String, String)>::new(),
    );
    autosave_row.set_active(store.bool(settings::keys::EDITOR_AUTOSAVE).unwrap_or(true));
    let store_for_autosave = store.clone();
    autosave_row.connect_active_notify(move |row| {
        if let Err(e) =
            store_for_autosave.set_bool(settings::keys::EDITOR_AUTOSAVE, row.is_active())
        {
            eprintln!("[re-gestalt] settings: editor-autosave write failed: {e}");
        }
    });
    group.add(&autosave_row);

    // Debug logging: the flag behind debug_log.json — the log
    // viewer window reads the same buffer this switch gates.
    let debug_row = adw::SwitchRow::new();
    i18n::row_title(&debug_row, "Enable debug logging");
    debug_row.set_active(store.bool(settings::keys::DEBUG_LOGGING).unwrap_or(false));
    let store_for_debug = store.clone();
    debug_row.connect_active_notify(move |row| {
        if let Err(e) = store_for_debug.set_bool(settings::keys::DEBUG_LOGGING, row.is_active()) {
            eprintln!("[re-gestalt] settings: debug-logging write failed: {e}");
        }
    });
    group.add(&debug_row);

    dlg.add(&page);
}

// --- API -----------------------------------------------------------------

fn build_api_page(
    dlg: &adw::PreferencesDialog,
    store: &Store,
    on_change: &std::rc::Rc<impl Fn() + 'static>,
) {
    let page = adw::PreferencesPage::new();
    i18n::page_title(&page, "API");
    page.set_icon_name(Some("network-server-symbolic"));
    page.set_name(Some("api"));
    let group = adw::PreferencesGroup::new();
    i18n::group_title(&group, "AI Provider");
    page.add(&group);

    let endpoint = adw::EntryRow::new();
    i18n::row_title(&endpoint, "API Endpoint");
    endpoint.set_text(
        &store
            .string(settings::keys::API_ENDPOINT)
            .unwrap_or_default(),
    );
    let store_for_ep = store.clone();
    let on_change_for_ep = on_change.clone();
    endpoint.connect_changed(move |row| {
        let text = row.text().to_string();
        if store_for_ep.string(settings::keys::API_ENDPOINT).as_deref() == Some(text.as_str()) {
            return;
        }
        if let Err(e) = store_for_ep.set_string(settings::keys::API_ENDPOINT, &text) {
            eprintln!("[re-gestalt] settings: endpoint write failed: {e}");
        }
        on_change_for_ep();
    });
    group.add(&endpoint);

    let key = adw::PasswordEntryRow::new();
    i18n::row_title(&key, "API Key");
    key.set_text(&store.string(settings::keys::API_KEY).unwrap_or_default());
    let store_for_key = store.clone();
    let on_change_for_key = on_change.clone();
    key.connect_changed(move |row| {
        let text = row.text().to_string();
        if store_for_key.string(settings::keys::API_KEY).as_deref() == Some(text.as_str()) {
            return;
        }
        if let Err(e) = store_for_key.set_string(settings::keys::API_KEY, &text) {
            eprintln!("[re-gestalt] settings: api-key write failed: {e}");
        }
        on_change_for_key();
    });
    group.add(&key);

    let model = adw::EntryRow::new();
    i18n::row_title(&model, "Model");
    model.set_text(&store.string(settings::keys::MODEL).unwrap_or_default());
    let store_for_model = store.clone();
    let on_change_for_model = on_change.clone();
    model.connect_changed(move |row| {
        let text = row.text().to_string();
        if store_for_model.string(settings::keys::MODEL).as_deref() == Some(text.as_str()) {
            return;
        }
        if let Err(e) = store_for_model.set_string(settings::keys::MODEL, &text) {
            eprintln!("[re-gestalt] settings: model write failed: {e}");
        }
        on_change_for_model();
    });
    group.add(&model);

    // Load from API server (the refreshModels button): persists
    // nothing extra (every row already writes) — it fetches and offers
    // the list in the picker row below.
    let refresh = adw::ActionRow::new();
    i18n::row_title(&refresh, "Load from API server");
    let fetch_button = gtk::Button::from_icon_name("view-refresh-symbolic");
    i18n::tooltip(&fetch_button, "Load from API server");
    refresh.add_suffix(&fetch_button);
    group.add(&refresh);

    let picker = adw::ComboRow::new();
    i18n::row_title(&picker, "Loaded models");
    let current = store.string(settings::keys::MODEL).unwrap_or_default();
    let initial = gtk::StringList::new(&[current.as_str()]);
    picker.set_model(Some(&initial));
    picker.set_visible(false); // the list appears with the first fetch
    let model_for_pick = model.clone();
    let store_for_pick = store.clone();
    let on_change_for_pick = on_change.clone();
    picker.connect_selected_notify(move |row| {
        let name = row
            .model()
            .and_then(|m| m.downcast::<gtk::StringList>().ok())
            .and_then(|list| list.string(row.selected()).map(|s| s.to_string()))
            .unwrap_or_default();
        if name.is_empty() {
            return;
        }
        if model_for_pick.text() == name.as_str() {
            return;
        }
        model_for_pick.set_text(&name);
        if store_for_pick.string(settings::keys::MODEL).as_deref() != Some(name.as_str()) {
            if let Err(e) = store_for_pick.set_string(settings::keys::MODEL, &name) {
                eprintln!("[re-gestalt] settings: model write failed: {e}");
            }
            on_change_for_pick();
        }
    });
    group.add(&picker);

    // The fetch bridge (the tray pattern: an unbounded std
    // mpsc + a main-context poll — a send from the async context never
    // blocks the UI).
    let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<String>, String>>();
    let poll = glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
        while let Ok(result) = rx.try_recv() {
            match result {
                Ok(models) => {
                    let refs: Vec<&str> = models.iter().map(String::as_str).collect();
                    picker.set_model(Some(&gtk::StringList::new(&refs)));
                    picker.set_visible(true);
                    refresh.set_subtitle("");
                    eprintln!("[re-gestalt] settings: models loaded ({})", models.len());
                }
                Err(e) => {
                    i18n::row_subtitle(
                        &refresh,
                        "Models could not be loaded: {error}",
                        [("error".to_string(), e)],
                    );
                }
            }
        }
        glib::ControlFlow::Continue
    });
    let store_for_fetch = store.clone();
    let model_for_fetch = model.clone();
    fetch_button.connect_clicked(move |_| {
        let cfg = store_for_fetch.ai_config();
        let current = model_for_fetch.text().to_string();
        let tx = tx.clone();
        relm4::spawn(async move {
            let result = match ai::fetch_models(&cfg).await {
                Ok(models) => Ok(model_options(&current, &models)),
                Err(e) => Err(e),
            };
            let _ = tx.send(result);
        });
    });

    let temperature = adw::SpinRow::with_range(0.0, 2.0, 0.1);
    i18n::row_title(&temperature, "Temperature");
    temperature.set_digits(2);
    temperature.set_value(store.number(settings::keys::TEMPERATURE).unwrap_or(0.7));
    let store_for_temp = store.clone();
    let on_change_for_temp = on_change.clone();
    temperature.connect_value_notify(move |row| {
        let v = row.value();
        if store_for_temp.number(settings::keys::TEMPERATURE) == Some(v) {
            return;
        }
        if let Err(e) = store_for_temp.set_number(settings::keys::TEMPERATURE, v) {
            eprintln!("[re-gestalt] settings: temperature write failed: {e}");
        }
        on_change_for_temp();
    });
    group.add(&temperature);

    let tokens = adw::SpinRow::with_range(1.0, 100_000.0, 128.0);
    i18n::row_title(&tokens, "Max Tokens");
    tokens.set_digits(0);
    tokens.set_value(store.uint(settings::keys::MAX_TOKENS).unwrap_or(2048) as f64);
    let store_for_tokens = store.clone();
    let on_change_for_tokens = on_change.clone();
    tokens.connect_value_notify(move |row| {
        let v = clamp_tokens(row.value());
        if store_for_tokens.uint(settings::keys::MAX_TOKENS) == Some(v) {
            return;
        }
        if let Err(e) = store_for_tokens.set_uint(settings::keys::MAX_TOKENS, v) {
            eprintln!("[re-gestalt] settings: max-tokens write failed: {e}");
        }
        on_change_for_tokens();
    });
    group.add(&tokens);

    // AW-B10 keeps the global model as the fallback and stores only stable
    // per-step model ids. An empty entry means "inherit the global model".
    // Routing is deliberately separate from provider credentials.
    let routing_group = adw::PreferencesGroup::new();
    i18n::group_title(&routing_group, "Workflow model routing");
    let routing_hint = adw::ActionRow::new();
    i18n::row_title(&routing_hint, "Per-step model overrides");
    i18n::row_subtitle(
        &routing_hint,
        "Leave a step empty to inherit the global model. Overrides never store API keys.",
        Vec::<(String, String)>::new(),
    );
    routing_group.add(&routing_hint);
    let routing_status = adw::ActionRow::new();
    i18n::row_title(&routing_status, "Routing status");
    routing_status.set_subtitle("");
    routing_group.add(&routing_status);
    let initial_routing = match model_routing::load() {
        Ok(routing) => routing,
        Err(error) => {
            i18n::row_subtitle(
                &routing_status,
                "Routing could not be loaded: {error}",
                [("error".to_string(), error)],
            );
            model_routing::ModelRouting::default()
        }
    };
    for step in WorkflowStep::ALL {
        let row = adw::EntryRow::new();
        i18n::row_title(&row, step.label());
        row.set_text(initial_routing.model(step).unwrap_or(""));
        let status_for_row = routing_status.clone();
        row.connect_changed(move |row| {
            let value = row.text().to_string();
            let result = model_routing::load().and_then(|mut routing| {
                if value.is_empty() {
                    routing.clear(step);
                } else {
                    routing.set(step, &value)?;
                }
                model_routing::save(&routing)
            });
            match result {
                Ok(()) => {
                    status_for_row.set_subtitle("");
                }
                Err(error) => {
                    i18n::row_subtitle(
                        &status_for_row,
                        "Routing could not be saved: {error}",
                        [("error".to_string(), error)],
                    );
                }
            }
        });
        routing_group.add(&row);
    }
    page.add(&routing_group);

    dlg.add(&page);
    // The poll source is intentionally never detached (it rides the
    // process — the App reuses this one dialog instance; dropping the
    // SOURCE ID changes nothing: the source stays registered, and the
    // closure only touches widgets its own refs keep alive).
    let _poll = poll;
}

// --- Saved Prompts --------------------------------------------------------

fn build_prompts_page(dlg: &adw::PreferencesDialog) {
    let page = adw::PreferencesPage::new();
    i18n::page_title(&page, "Saved Prompts");
    page.set_icon_name(Some("user-bookmarks-symbolic"));
    page.set_name(Some("prompts"));
    let group = adw::PreferencesGroup::new();
    i18n::group_title(&group, "Saved Prompts");
    let hint = adw::ActionRow::new();
    i18n::row_title(&hint, "Manage prompts from the assistant window.");
    group.add(&hint);
    page.add(&group);
    dlg.add(&page);
}

// --- About -----------------------------------------------------------------

fn build_about_page(dlg: &adw::PreferencesDialog) {
    let page = adw::PreferencesPage::new();
    i18n::page_title(&page, "About");
    page.set_icon_name(Some("help-about-symbolic"));
    page.set_name(Some("about"));
    let group = adw::PreferencesGroup::new();
    let name = adw::ActionRow::new();
    name.set_title("re.gestalt"); // the brand name: never translated
    group.add(&name);
    let version = adw::ActionRow::new();
    i18n::row_title_fmt(
        &version,
        "Version {version}",
        [("version".to_string(), env!("CARGO_PKG_VERSION").to_string())],
    );
    group.add(&version);
    let commit = adw::ActionRow::new();
    i18n::row_title_fmt(
        &commit,
        "Commit {commit}",
        [(
            "commit".to_string(),
            option_env!("GIT_COMMIT").unwrap_or("unknown").to_string(),
        )],
    );
    group.add(&commit);
    let description = adw::ActionRow::new();
    i18n::row_title(
        &description,
        "AI text assistant for GNOME: copy text, press your shortcut, paste the answer.",
    );
    group.add(&description);
    page.add(&group);
    dlg.add(&page);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_codes_carry_the_schema_value_space() {
        assert_eq!(lang_index("de"), 2);
        assert_eq!(lang_index("tr"), 6);
        assert_eq!(lang_index("system"), 0);
        // An unknown value never lands on a random locale.
        assert_eq!(lang_index("xx"), 0);
        assert_eq!(lang_index(""), 0);
    }

    #[test]
    fn model_options_keep_the_configured_model_first_and_unique() {
        let list = model_options(
            "gpt-4o-mini",
            &[
                "gpt-4o".to_string(),
                "gpt-4o-mini".to_string(),
                "gpt-4o".to_string(),
            ],
        );
        assert_eq!(list, vec!["gpt-4o-mini", "gpt-4o"]);
        // A failed fetch still offers the configured model.
        assert_eq!(model_options("m", &[]), vec!["m"]);
    }

    #[test]
    fn token_clamp_mirrors_the_original_save_path() {
        assert_eq!(clamp_tokens(2048.4), 2048);
        assert_eq!(clamp_tokens(0.2), 1);
        assert_eq!(clamp_tokens(-5.0), 1);
        assert_eq!(clamp_tokens(f64::NAN), 1);
        assert_eq!(clamp_tokens(f64::INFINITY), u32::MAX);
    }

    #[test]
    fn language_items_pair_with_the_codes() {
        // 7 codes, 7 items; only the first is a catalog msgid, the rest
        // are endonyms (identical in every locale — data).
        assert_eq!(LANG_ITEMS.len(), LANG_CODES.len());
        assert_eq!(LANG_ITEMS[0], "System default");
        assert!(LANG_ITEMS[1..].iter().all(|l| !l.is_empty()));
    }
}

// re.gestalt native library — the ported modules of the native rebuild.
// The modules are pub API: a lib target keeps unwired ones out of the
// bin's dead-code analysis (no lint suppressions needed), and the lib
// test target compiles without the GTK main. The bin (src/main.rs) owns
// the app shell — windows, tray, activate policy — and consumes this lib.
//
// The first module — autostart (launch-at-login via the XDG entry).
// The ai.rs port — the OpenAI-compatible client (SSE + edit/plan
// contracts) as library functions, no IPC.
// The capture module — clipboard access + the freshness baseline,
// typed capture outcomes, the refusal error codes.
// The prompts module — the saved-prompt library (CRUD + seed +
// backup), stored in native's own XDG config dir (the decision).
// The editor module — the file I/O guards (extension, size, UTF-8,
// atomic write) + the native file choosers; the DIALOG_PATHS
// allowlist dissolved with the webview.
// The editor window — the document surface (open/edit/save
// round-trip, dirty guard, Ctrl+S, save-target memory). A lib module
// because relm4 0.11 has no secondary-window support: main()'s tray wiring
// owns the imperatively-built window (the onboarding pattern).
// The history module — the editor's AI thread (UX-07, DEC-0057):
// turns, the scope router, the trim, the disk-persisted store.
// The prompt-build module — the modular system-prompt assembly
// (DEC-0058): the writing controls composed in the handoff §3.1 order,
// with the no-op fence.
// The thinking module — the DEPTH_MAP + depth hints + the thinking
// preset table (handoff §3.2/3.3, verbatim) and the request-body
// payload mapping (DEC-0059).

pub mod ai;
pub mod autostart;
pub mod capture;
pub mod cli;
pub mod context;
pub mod contracts;
pub mod critique;
pub mod diff_review;
pub mod document_graph;
pub mod editor;
pub mod editor_win;
pub mod history;
pub mod i18n;
pub mod inline_markdown;
pub mod logger;
pub mod model_routing;
pub mod presentation;
pub mod profiles;
pub mod prompt_build;
pub mod prompts;
pub mod rationale;
pub mod recipes;
pub mod recovery;
pub mod render;
pub mod rhetoric;
pub mod sampling;
pub mod settings;
pub mod settings_win;
pub mod side_channel;
pub mod styleguide;
pub mod thinking;
pub mod tone;
pub mod tournament;
pub mod tournament_ui;
pub mod variants;

use std::path::PathBuf;

/// The app's XDG config directory (`$XDG_CONFIG_HOME/com.gestalt.re`,
/// falling back to `~/.config/com.gestalt.re`) — the home of the interim
/// JSON stores (the settings.json, the saved_prompts.json) until
/// settings migrate to GSettings. `None` when no config dir is
/// resolvable. The dir name is the app_id's reverse-DNS form.
pub fn config_dir() -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config_home.join("com.gestalt.re"))
}

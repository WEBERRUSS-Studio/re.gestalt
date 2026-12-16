// logger.rs — the debug logger.
//
// Entries append to `debug_log.json` (cap 1000, atomic temp+rename write,
// in-memory buffer so an append never re-loads the file). The path and
// format stay identical to the original build:
// `$XDG_DATA_HOME/com.gestalt.re/debug_log.json`.
// Coexistence note (measured posture, like the shared autostart entry):
// both apps append to this one file and the in-process log lock is not
// cross-process — with BOTH `debug_logging` toggles on, concurrent
// appends can lose an entry. The original toggle defaults to false, and the
// log is diagnostic, not user data.
//
// The live event (the `debug-log` frontend event) has no native
// equivalent: the viewer window reloads the buffer on a 2 s tick
// (the viewer's auto-refresh interval).

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use std::path::{Path, PathBuf};

use crate::i18n;
use crate::settings::{self, Store};

/// A log entry — the shape, field-identical (the two apps share
/// the file).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<u32>,
}

/// Keep only the last entries (the cap).
const MAX_ENTRIES: usize = 1000;

static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static LOG_CACHE: std::sync::Mutex<Vec<LogEntry>> = std::sync::Mutex::new(Vec::new());
static LOG_LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn log_lock() -> std::sync::MutexGuard<'static, ()> {
    LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The log file. The path: `$XDG_DATA_HOME/com.gestalt.re/`
/// `debug_log.json` (the app data dir on Linux is exactly this).
pub fn log_path() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("com.gestalt.re").join("debug_log.json")
}

thread_local! {
    /// The store, opened once per thread — gio::Settings is not marked
    /// `Sync` in the bindings, so it cannot ride a static; the
    /// thread-local is the safe shape (GSettings reads are in-memory,
    /// and the GSettings backend itself is shared underneath).
    static STORE: Store = Store::open();
}

/// The `debug-logging` flag. `fallback` is what an unreadable store
/// yields — `false` for ordinary logging, `true` in the panic hook
/// ("a panic is important enough to log anyway", the comment
/// carried over).
fn debug_logging_enabled(fallback: bool) -> bool {
    STORE
        .try_with(|s| s.bool(settings::keys::DEBUG_LOGGING))
        .ok()
        .flatten()
        .unwrap_or(fallback)
}

/// The timestamp format the original build wrote (`chrono` `%Y-%m-%d
/// %H:%M:%S%.3f`, UTC). glib's DateTime replaces chrono natively
/// (no new dependency for one format string).
fn now_stamp() -> String {
    let dt = glib::DateTime::now_utc().expect("a UTC clock");
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        dt.year(),
        dt.month(),
        dt.day_of_month(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.microsecond() / 1000
    )
}

/// Drop the oldest entries over the cap (pure — unit-tested).
fn trim(entries: &mut Vec<LogEntry>, cap: usize) {
    if entries.len() > cap {
        let excess = entries.len() - cap;
        entries.drain(0..excess);
    }
}

/// Read one log file (missing/corrupt → empty, the loader's
/// tolerance; pure — unit-tested against a temp file).
fn load_file(path: &Path) -> Vec<LogEntry> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|c| serde_json::from_str::<Vec<LogEntry>>(&c).ok())
        .unwrap_or_default()
}

/// Atomic write (temp file + rename) — a crash mid-write can never
/// corrupt debug_log.json (the contract; pure — unit-tested).
fn write_file(path: &Path, logs: &[LogEntry]) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = match serde_json::to_string_pretty(logs) {
        Ok(j) => j,
        Err(_) => return false,
    };
    let tmp = path.with_extension("json.tmp");
    let ok = std::fs::write(&tmp, &json)
        .and_then(|_| std::fs::rename(&tmp, path))
        .is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

/// The in-memory buffer, loaded from disk once (the caller holds the
/// log lock — the cache contract).
fn cached_logs_unlocked() -> std::sync::MutexGuard<'static, Vec<LogEntry>> {
    use std::sync::atomic::Ordering;
    let mut cache = LOG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if !LOG_LOADED.load(Ordering::SeqCst) {
        *cache = load_file(&log_path());
        LOG_LOADED.store(true, Ordering::SeqCst);
    }
    cache
}

/// Push + atomic write under the log lock.
fn append(entry: LogEntry, fallback: bool) {
    if !debug_logging_enabled(fallback) {
        return;
    }
    let _guard = log_lock();
    let mut logs = cached_logs_unlocked();
    logs.push(entry);
    trim(&mut logs, MAX_ENTRIES);
    write_file(&log_path(), &logs);
}

/// Append an entry at the current time (the `log_internal` equivalent).
pub fn log(level: &str, message: &str) {
    append(
        LogEntry {
            timestamp: now_stamp(),
            level: level.to_string(),
            message: message.to_string(),
            file: None,
            line: None,
        },
        false,
    );
}

/// The full list (the `get_logs` command equivalent — the viewer reads
/// through this).
pub fn get_logs() -> Vec<LogEntry> {
    let _guard = log_lock();
    cached_logs_unlocked().clone()
}

/// Empty the buffer and the file (the `clear_logs` command).
pub fn clear_logs() {
    use std::sync::atomic::Ordering;
    let _guard = log_lock();
    LOG_LOADED.store(true, Ordering::SeqCst);
    *LOG_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, "[]");
}

/// The global panic hook: a panic lands in stderr AND the debug log
/// (with the location), chaining the default hook so the backtrace
/// stays (the crash-diagnostics contract).
pub fn init_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic payload".to_string());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let text = format!("panic at {location}: {msg}");
        eprintln!("{text}");
        append(
            LogEntry {
                timestamp: now_stamp(),
                level: "error".to_string(),
                message: text,
                file: None,
                line: None,
            },
            true,
        );
        default(info);
    }));
}

// ─── The viewer window ─────────────────────────────────────────────────
//
// The DebugLogViewer.svelte contract: the entry list, Refresh, Clear and
// a 2 s auto-refresh while open. One window instance rides the App
// (presented again on re-open, the settings-dialog pattern); the
// tick source rides the process and reloads only while the window is
// visible — at most one viewer exists, its own refs keep the widgets
// alive (the poll-source note).

pub struct LogViewer {
    window: adw::ApplicationWindow,
    list: gtk::ListBox,
}

impl LogViewer {
    /// Build the viewer (NOT shown — the caller presents it).
    pub fn new(app: &gtk::Application, parent: &impl IsA<gtk::Window>) -> LogViewer {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .transient_for(parent)
            .modal(false)
            .default_width(760)
            .default_height(480)
            .build();
        i18n::window_title(&window, "Debug Logs", &[]);

        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        i18n::tooltip(&refresh, "Refresh");
        let clear = gtk::Button::from_icon_name("user-trash-symbolic");
        i18n::tooltip(&clear, "Clear");
        header.pack_end(&clear);
        header.pack_end(&refresh);
        toolbar.add_top_bar(&header);

        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        scroller.set_child(Some(&list));
        toolbar.set_content(Some(&scroller));
        window.set_content(Some(&toolbar));

        refresh.connect_clicked({
            let list = list.clone();
            move |_| refresh_rows(&list)
        });
        clear.connect_clicked({
            let list = list.clone();
            move |_| {
                clear_logs();
                refresh_rows(&list);
            }
        });

        // The 2 s auto-refresh tick (the viewer's interval), live
        // for the process — one viewer window exists; the reload only
        // runs while it is visible.
        let win_for_tick = window.clone();
        let list_for_tick = list.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(2000), move || {
            if win_for_tick.is_visible() {
                refresh_rows(&list_for_tick);
            }
            glib::ControlFlow::Continue
        });

        let viewer = LogViewer { window, list };
        viewer.refresh();
        viewer
    }

    pub fn window(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    /// Reload the rows from the buffer.
    pub fn refresh(&self) {
        refresh_rows(&self.list);
    }
}

fn refresh_rows(list: &gtk::ListBox) {
    while let Some(row) = list.last_child() {
        list.remove(&row);
    }
    let entries = get_logs();
    if entries.is_empty() {
        let row = gtk::ListBoxRow::new();
        let label = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .margin_start(4)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        i18n::label(&label, "No logs available.");
        row.set_child(Some(&label));
        list.append(&row);
        return;
    }
    for entry in entries {
        let row = gtk::ListBoxRow::new();
        let label = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .hexpand(true)
            .wrap(true)
            .selectable(true)
            .xalign(0.0)
            .margin_start(4)
            .margin_end(4)
            .margin_top(4)
            .margin_bottom(4)
            .build();
        let line = format!(
            "{} [{}] {}",
            entry.timestamp,
            entry.level.to_uppercase(),
            match (&entry.file, entry.line) {
                (Some(f), Some(l)) => format!("{} ({f}:{l})", entry.message),
                _ => entry.message.clone(),
            }
        );
        // The GTK stylesheet's built-in `.monospace` class (verified in
        // the libadwaita 1.10 resources) — set_text keeps the log
        // content as literal text (no markup escaping at all).
        label.add_css_class("monospace");
        label.set_text(&line);
        row.set_child(Some(&label));
        list.append(&row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_matches_the_original_shape() {
        let s = now_stamp();
        // "2026-12-16 12:34:56.789"
        assert_eq!(s.len(), 23, "{s}");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
        assert_eq!(&s[19..20], ".");
        assert!(s[..4].parse::<i32>().unwrap() >= 2026);
    }

    #[test]
    fn trim_drops_the_oldest_first() {
        let entry = |n: u32| LogEntry {
            timestamp: format!("{n}"),
            level: "info".into(),
            message: format!("m{n}"),
            file: None,
            line: None,
        };
        let mut logs = (0..5).map(entry).collect::<Vec<_>>();
        trim(&mut logs, 3);
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[0].message, "m2");
        assert_eq!(logs[2].message, "m4");
        // Under the cap nothing moves.
        trim(&mut logs, 1000);
        assert_eq!(logs.len(), 3);
    }

    /// The file primitives: the JSON shape round-trips, missing
    /// and corrupt files read as empty, and the atomic write never
    /// leaves the temp file behind.
    #[test]
    fn the_log_file_round_trips_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "re-gestalt-logger-test-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t").len()
        ));
        let path = dir.join("debug_log.json");

        // Missing file → empty (no error).
        assert!(load_file(&path).is_empty());

        let entries = vec![
            LogEntry {
                timestamp: "2026-12-16 00:00:01.001".into(),
                level: "info".into(),
                message: "first".into(),
                file: None,
                line: None,
            },
            LogEntry {
                timestamp: "2026-12-16 00:00:02.002".into(),
                level: "error".into(),
                message: "boom".into(),
                file: Some("src/main.rs".into()),
                line: Some(7),
            },
        ];
        assert!(write_file(&path, &entries));
        let back = load_file(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[1].message, "boom");
        assert_eq!(back[1].line, Some(7));
        // No temp file survives the rename.
        assert!(!path.with_extension("json.tmp").exists());

        // Corrupt content reads as empty (the tolerance).
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load_file(&path).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

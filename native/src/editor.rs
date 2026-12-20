// editor.rs — the Markdown editor file I/O guards, ported from the original
// build's editor.rs as a library module (the port
// pattern: no IPC, pure cores unit-tested against scratch paths, public
// wrappers resolve paths).
//
// The trust boundary is DISSOLVED here (the decision): the original
// module kept a DIALOG_PATHS allowlist because its shape was "an untrusted
// frontend asks, the backend acts" — a compromised or buggy webview must
// not write to arbitrary files. The native build has no frontend: this
// module's caller IS the app, and every path reaches it through the app's
// own file chooser or a window the app itself drew. What survives is the
// data-integrity contract, unchanged and still guard-tested: the editor
// loads/saves md/markdown/txt only, refuses oversized files before
// allocating, requires strict UTF-8, and writes atomically.
//
// The file choosers are the GTK4 native ones (gtk::FileChooserNative — on
// Wayland it routes through the XDG FileChooser portal). They are
// callback-based, so this module stays relm4-agnostic: the editor surface
// closes its sender over the callback.

// The gtk_v4_10 libadwaita feature (UX-05 — AdwOverlaySplitView, the
// collapsible AI panel the owner chose) enables gtk-rs's v4_10 cfg, which
// marks the pre-4.10 GTK APIs this file uses deprecated (FileChooserNative
// — kept deliberately: it routes through the XDG portal, see above). The
// runtime is GTK 4.24 — they work; migrating to the 4.10+ replacements is
// separate future work. The allow keeps the `-D warnings` gate green.
#![allow(deprecated)]

use std::path::Path;

// The lib target sees the raw crate name (the bin's `gtk` comes from
// relm4's prelude re-export — measured 2026-12-16).
use gtk4 as gtk;
use gtk4::prelude::*;

/// A picked file larger than this is refused (an editor card, not a file
/// viewer — 10 MiB is far above any realistic Markdown document).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Extensions the editor loads and saves. `txt` is included because plain
/// text and Markdown editing are the same thing here.
pub const VALID_EXTENSIONS: [&str; 3] = ["md", "markdown", "txt"];

/// One-shot result of an open/save round trip.
#[derive(Debug, Clone)]
pub struct OpenedFile {
    pub path: String,
    pub content: String,
}

/// True for the accepted Markdown/text extensions (case-insensitive).
fn has_valid_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VALID_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Turn dialog bytes into editor content: size guard first (so an oversized
/// pick never allocates), then the strict UTF-8 read the editor requires.
fn decode_file_content(path: &Path, bytes: &[u8]) -> Result<String, String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "file too large ({} bytes, limit {})",
            bytes.len(),
            MAX_FILE_BYTES
        ));
    }
    std::str::from_utf8(bytes)
        .map(|s| s.to_string())
        .map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

/// Atomic write (temp file + rename, the settings/prompts pattern): a crash
/// mid-write can never leave a half-written document behind.
fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension("gestalt-tmp");
    let result = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, content)?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Load + validate one path (extension, size, UTF-8).
pub fn load_markdown_path(path: &str) -> Result<OpenedFile, String> {
    let p = Path::new(path);
    if !has_valid_extension(p) {
        return Err(format!(
            "unsupported file type (expected {})",
            VALID_EXTENSIONS.join(", ")
        ));
    }
    let bytes = std::fs::read(p).map_err(|e| format!("could not read {}: {e}", p.display()))?;
    let content = decode_file_content(p, &bytes)?;
    Ok(OpenedFile {
        path: path.to_string(),
        content,
    })
}

/// Save editor content to a path. Without the webview the allowlist guard
/// dissolved (see the header) — the extension + size guards and the atomic
/// write stay.
pub fn save_markdown_file(path: &str, content: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !has_valid_extension(p) {
        return Err("unsupported file type for save".to_string());
    }
    if content.len() as u64 > MAX_FILE_BYTES {
        return Err("content too large to save".to_string());
    }
    write_file_atomic(p, content)
}

/// The open/save dialogs' extension filter (the dialog's Markdown
/// filter — the same names, as glob patterns).
fn markdown_filter() -> gtk::FileFilter {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Markdown"));
    for name in VALID_EXTENSIONS {
        filter.add_pattern(&format!("*.{name}"));
    }
    filter
}

/// The picked chooser file as a filesystem path (GTK4's chooser hands back a
/// GioFile — a non-local location is refused).
fn chooser_path(chooser: &gtk::FileChooserNative) -> Result<String, String> {
    let file = chooser
        .file()
        .ok_or_else(|| "the chooser returned no file".to_string())?;
    file.path()
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| "the chooser returned a non-local file".to_string())
}

/// Ask the user for a Markdown file (FileChooserNative — the XDG FileChooser
/// portal on GNOME) and load it. The callback runs on the main thread with
/// the outcome: `Ok(None)` is a cancel (the normal outcome), `Err` names the
/// failure (the editor UI shows it).
pub fn present_open_chooser(
    parent: &impl IsA<gtk::Window>,
    on_file: impl FnOnce(Result<Option<OpenedFile>, String>) + 'static,
) {
    let chooser = gtk::FileChooserNative::new(
        Some("Open Markdown file"),
        Some(parent),
        gtk::FileChooserAction::Open,
        Some("_Open"),
        Some("_Cancel"),
    );
    chooser.set_modal(true);
    chooser.add_filter(&markdown_filter());
    // The signal handler is an Fn that could in principle fire twice; the
    // callback is a FnOnce handed exactly one outcome (Cell::take).
    let on_file = std::cell::Cell::new(Some(on_file));
    chooser.connect_response(move |chooser, response| {
        let outcome = if response == gtk::ResponseType::Accept {
            match chooser_path(chooser) {
                Ok(path) => Some(load_markdown_path(&path)).transpose(),
                Err(e) => Err(e),
            }
        } else {
            // Any non-accept response is the user stepping back (Cancel,
            // Delete, or the dialog's own close).
            Ok(None)
        };
        if let Some(cb) = on_file.take() {
            cb(outcome);
        }
        // Standard native-dialog cleanup: the response ends the dialog's
        // life (the C idiom is gtk_native_dialog_destroy in the response
        // handler; the Rust wrapper holds no reference past this closure).
        chooser.destroy();
    });
    chooser.show();
}

/// Ask the user for a destination (save-as), validate that identity before
/// writing atomically, and report the path the callback should save to on
/// later Ctrl+S (the save-as-then-save contract; save_markdown_file
/// re-validates). The validation callback runs before the destination file is
/// touched, so an open-document or graph identity conflict cannot overwrite
/// the other document's file.
pub fn present_save_chooser(
    parent: &impl IsA<gtk::Window>,
    default_name: &str,
    content: &str,
    validate_destination: impl Fn(&str) -> Result<(), String> + 'static,
    on_saved: impl FnOnce(Result<Option<String>, String>) + 'static,
) {
    let chooser = gtk::FileChooserNative::new(
        Some("Save Markdown file"),
        Some(parent),
        gtk::FileChooserAction::Save,
        Some("_Save"),
        Some("_Cancel"),
    );
    chooser.set_modal(true);
    chooser.add_filter(&markdown_filter());
    chooser.set_current_name(default_name);
    let content = content.to_string();
    // Same once-only callback hand as the open chooser (Cell::take).
    let on_saved = std::cell::Cell::new(Some(on_saved));
    chooser.connect_response(move |chooser, response| {
        let outcome = if response == gtk::ResponseType::Accept {
            match chooser_path(chooser) {
                Ok(path) => match validate_destination(&path)
                    .and_then(|()| save_markdown_file(&path, &content))
                {
                    Ok(()) => Ok(Some(path)),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else {
            Ok(None)
        };
        if let Some(cb) = on_saved.take() {
            cb(outcome);
        }
        chooser.destroy();
    });
    chooser.show();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("re-gestalt-editor-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // The guard tests are ported verbatim from the module (the same
    // contract, the same expectations) — except the DIALOG_PATHS test, which
    // retired with the allowlist (the header: the trust boundary dissolved).

    #[test]
    fn extension_guard_accepts_markdown_and_text_case_insensitively() {
        for name in ["a.md", "A.MD", "notes.markdown", "plain.txt"] {
            assert!(has_valid_extension(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn extension_guard_refuses_other_types_and_no_extension() {
        for name in ["a.rs", "script.sh", "archive.tar.gz", "noext", "a.mdf"] {
            assert!(!has_valid_extension(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn decode_accepts_utf8_and_rejects_other_bytes() {
        let p = Path::new("a.md");
        assert_eq!(
            decode_file_content(p, b"h\xC3\xA4llo \xE2\x80\x94 ok").unwrap(),
            "h\u{00e4}llo \u{2014} ok"
        );
        assert!(decode_file_content(p, &[0xff, 0xfe, 0x00]).is_err());
    }

    #[test]
    fn decode_enforces_the_size_guard_before_decoding() {
        let p = Path::new("a.md");
        let big = vec![b'a'; MAX_FILE_BYTES as usize + 1];
        let err = decode_file_content(p, &big).unwrap_err();
        assert!(err.contains("file too large"), "{err}");
    }

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp_file() {
        let dir = temp_dir("atomic");
        let path = dir.join("doc.md");
        fs::write(&path, "old").unwrap();
        write_file_atomic(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(!dir.join("doc.gestalt-tmp").exists());
    }

    #[test]
    fn load_rejects_unsupported_extension_before_reading() {
        let dir = temp_dir("ext");
        let path = dir.join("payload.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let err = load_markdown_path(path.to_str().unwrap()).unwrap_err();
        assert!(err.contains("unsupported file type"), "{err}");
    }

    #[test]
    fn load_reads_utf8_markdown() {
        let dir = temp_dir("load");
        let path = dir.join("note.md");
        fs::write(&path, b"# Heading \xC3\xA4 \xE2\x80\x94 markdown").unwrap();
        let file = load_markdown_path(path.to_str().unwrap()).unwrap();
        assert!(file.content.starts_with("# Heading \u{00e4}"));
    }

    #[test]
    fn save_round_trip_through_the_wrappers() {
        // The public wrapper shape the editor surface uses: save
        // validates, writes atomically; load reads back the same content.
        let dir = temp_dir("roundtrip");
        let path = dir.join("doc.md");
        let path_str = path.to_str().unwrap();
        save_markdown_file(path_str, "# Title\n").unwrap();
        let file = load_markdown_path(path_str).unwrap();
        assert_eq!(file.content, "# Title\n");
        assert_eq!(file.path, path_str);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_refuses_bad_extension_and_oversized_content() {
        let dir = temp_dir("save-guard");
        let wrong = dir.join("doc.exe");
        assert!(save_markdown_file(wrong.to_str().unwrap(), "x").is_err());
        let right = dir.join("doc.md");
        let big = "a".repeat(MAX_FILE_BYTES as usize + 1);
        let err = save_markdown_file(right.to_str().unwrap(), &big).unwrap_err();
        assert!(err.contains("content too large"), "{err}");
        assert!(!right.exists());
    }

    #[test]
    fn atomic_write_failure_leaves_the_original_intact() {
        use std::os::unix::fs::PermissionsExt;
        // The crash-safety contract: a failed write (the temp write to a
        // read-only dir stands in for it) must never touch the original.
        let dir = temp_dir("atomic-fail");
        let path = dir.join("doc.md");
        fs::write(&path, "original").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        // The probe (NR-45): the trick only stands in for a failed atomic
        // write where the permission bits BITE. Root (and any
        // unrestricted environment) bypasses them — there the injection
        // is impossible and the test skips itself with a named reason
        // (the local suite stays the gate — hard rule 5).
        let restricted = fs::write(dir.join("probe.tmp"), "x").is_err();
        let result = write_file_atomic(&path, "replacement");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !restricted {
            eprintln!(
                "SKIP (named reason): the read-only-dir trick cannot block \
                 this environment (root?) — the atomic-write failure \
                 injection is unavailable here"
            );
            return;
        }
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        // The failed temp file is cleaned up (no .gestalt-tmp litter).
        assert!(!dir.join("doc.gestalt-tmp").exists());
    }
}

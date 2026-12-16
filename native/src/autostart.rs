// autostart.rs — launch-at-login via the user's own autostart directory. On
// GNOME the job is a single XDG autostart entry (`~/.config/autostart/*.desktop`
// with `X-GNOME-Autostart-enabled`), which the shell and the "Startup
// Applications" panel both read natively.
//
// The entry launches the current binary with `--background` — the explicit
// hidden-startup mode the native activate handler already understands.
//
// Wiring: the `auto_launch` setting in GSettings + the settings dialog —
// the shape (startup sync + settings toggle with rollback) lands there.
// Deliberately NOT wired at startup in the coexistence phase: the entry
// name is shared with the app for continuity, so a native startup write
// would hijack the original build's autostart — login would launch
// whichever binary wrote last. The stale `re.gestalt.desktop` entry (dots,
// the retired plugin's era) on existing machines is cleaned up by the
// original build's retirement.

use std::path::Path;

/// The autostart entry's desktop-file name (also its identity in the
/// "Startup Applications" panel). For continuity: the same name the
/// original build uses, so the entry survives the native takeover.
const ENTRY_NAME: &str = "re-gestalt.desktop";

/// Renders the autostart desktop file. Pure function so the content is
/// unit-testable without touching the filesystem.
pub fn desktop_file_content(exe: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=re.gestalt\n\
         Comment=AI-powered text assistant for GNOME\n\
         Exec=\"{exe}\" --background\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// The autostart entry path inside the config directory
/// (`$XDG_CONFIG_HOME/autostart/re-gestalt.desktop`, default
/// `~/.config/autostart/`). Pure function, unit-tested.
pub fn entry_path(config_dir: &Path) -> std::path::PathBuf {
    config_dir.join("autostart").join(ENTRY_NAME)
}

/// Enables or disables launch-at-login: `true` writes the autostart entry,
/// `false` removes it (a missing entry IS the disabled state — GNOME never
/// shows it in "Startup Applications"). Idempotent in both directions.
pub fn set_enabled(config_dir: &Path, enabled: bool) -> Result<(), String> {
    let path = entry_path(config_dir);
    if enabled {
        let exe = std::env::current_exe()
            .map_err(|e| format!("autostart: could not resolve the binary path ({e})"))?;
        let dir = path.parent().ok_or("autostart: config dir has no parent")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("autostart: {dir:?}: {e}"))?;
        std::fs::write(&path, desktop_file_content(&exe.display().to_string()))
            .map_err(|e| format!("autostart: writing {}: {e}", path.display()))?;
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            // Already gone: the disabled state we want.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("autostart: removing {}: {e}", path.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_content_is_a_valid_gnome_autostart_entry() {
        let content = desktop_file_content("/usr/bin/re-gestalt");
        assert!(content.starts_with("[Desktop Entry]\n"));
        assert!(content.contains("Type=Application\n"));
        assert!(content.contains("Exec=\"/usr/bin/re-gestalt\" --background\n"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true\n"));
    }

    #[test]
    fn entry_path_lands_in_the_xdg_autostart_dir() {
        let path = entry_path(Path::new("/home/user/.config"));
        assert_eq!(
            path,
            Path::new("/home/user/.config/autostart/re-gestalt.desktop")
        );
    }

    #[test]
    fn set_enabled_roundtrips_through_the_filesystem() {
        let dir = std::env::temp_dir().join(format!("re-gestalt-autostart-{}", std::process::id()));
        let config = dir.join(".config");
        set_enabled(&config, true).unwrap();
        assert!(entry_path(&config).exists());
        set_enabled(&config, true).unwrap(); // idempotent
        set_enabled(&config, false).unwrap();
        assert!(!entry_path(&config).exists());
        set_enabled(&config, false).unwrap(); // idempotent
        let _ = std::fs::remove_dir_all(&dir);
    }
}

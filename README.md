# re.gestalt

> ⚠️ **In development** — this repository is published as an early snapshot of
> work in progress. It is **not a release**: no tagged version, no stability
> guarantees yet. Expect changes.

AI text assistant for **GNOME Linux** (Wayland). Built with **GTK4 +
libadwaita + relm4** (Rust).

Mark text in any application, fire the trigger, type a prompt — the AI response
lands on your **clipboard** and stays on screen, and **you** paste it where it
belongs. re.gestalt never replaces your selection or pastes into another app.

## How the trigger works

The trigger is a custom shortcut you create yourself (Settings → Keyboard →
Custom Shortcuts, Command = the re-gestalt binary — the resolved path is shown
in Settings → General). On GNOME/Wayland the capture is your own copy: mark the
text in any application, press Ctrl+C, fire the trigger. A freshness rule — the
clipboard must differ from what the app last consumed or wrote — keeps stale
content and the app's own answers out of the next capture, and the response
lands on the clipboard for you to paste.

## Quick Start

```bash
cd native
cargo build
./target/debug/re-gestalt          # first run shows onboarding
```

System requirements: a GNOME/Wayland session and the GTK4 + libadwaita
development packages (Fedora: `sudo dnf install gtk4-devel
libadwaita-devel`). Settings live in GSettings (`com.gestalt.re`); the schema
is compiled and materialized by the build, no installation step.

## Tests

```bash
cd native
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Repo-root gates: `npm run format:check` (prettier), `npm run audit:licenses`
(open-source dependencies only) and `bash scripts/secret-scan.sh` (the
credential guard). CI runs these gates on every push and pull request.

## Status

re.gestalt is a personal project in active development. This repository carries
the application code and its build/verification tooling; the documentation set
is in preparation for a future public pass. There is no tagged release yet.

#!/usr/bin/env bash
# scripts/package-native.sh — the native app's release
# artifact — a relocatable tarball carrying the binary, the app-grid .desktop
# entry, the icon, the GSettings schema and the bundled icon's license text,
# plus an install/uninstall pair that honours a PREFIX (default /usr/local).
#
# No new dependencies: bash + coreutils + tar + git only.
# Prerequisite: native/target/release/re-gestalt exists — build it first:
#   cd native && cargo build --release
#
# Usage: npm-independent — run directly:
#   scripts/package-native.sh
# Artifact lands in build/ (git-ignored).
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BIN="$ROOT/native/target/release/re-gestalt"
if [ ! -x "$BIN" ]; then
  echo "package-native: $BIN missing — run 'cd native && cargo build --release' first" >&2
  exit 1
fi

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/native/Cargo.toml" | head -1)
COMMIT=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)
STAGE_NAME="re-gestalt-$VERSION"
STAGE="$ROOT/build/pkg/$STAGE_NAME"
OUT="$ROOT/build/re-gestalt-$VERSION-x86_64.tar.gz"

rm -rf "$ROOT/build/pkg" "$OUT"
mkdir -p "$STAGE/bin" "$STAGE/share/applications" \
  "$STAGE/share/icons/hicolor/scalable/apps" \
  "$STAGE/share/glib-2.0/schemas" \
  "$STAGE/share/doc/re-gestalt"

install -m 0755 "$BIN" "$STAGE/bin/re-gestalt"
install -m 0644 "$ROOT/native/data/icons/com.gestalt.re.svg" \
  "$STAGE/share/icons/hicolor/scalable/apps/com.gestalt.re.svg"
install -m 0644 "$ROOT/native/data/com.gestalt.re.gschema.xml" \
  "$STAGE/share/glib-2.0/schemas/com.gestalt.re.gschema.xml"
install -m 0644 "$ROOT/native/data/icons/LICENSE-lucide.txt" \
  "$STAGE/share/doc/re-gestalt/LICENSE-lucide.txt"

# The app-grid entry. Exec uses the bare command: the tarball installs the
# binary into a PREFIX bin dir that lives on PATH, and the ONE Linux trigger
# is the user's GNOME custom shortcut pointing at this same binary
# — Settings → General shows the resolved path.
cat >"$STAGE/share/applications/com.gestalt.re.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=re.gestalt
Comment=AI text assistant for GNOME
Exec=re-gestalt
Icon=com.gestalt.re
Terminal=false
Categories=Utility;TextTools;
Keywords=ai;assistant;text;
StartupNotify=true
EOF

# The manifest: one install path per line, relative to the PREFIX. It is
# both the install list and the uninstall list — the two scripts never
# disagree about what the tarball owns.
cat >"$STAGE/share/re-gestalt.manifest" <<'EOF'
bin/re-gestalt
share/applications/com.gestalt.re.desktop
share/icons/hicolor/scalable/apps/com.gestalt.re.svg
share/glib-2.0/schemas/com.gestalt.re.gschema.xml
share/doc/re-gestalt/LICENSE-lucide.txt
share/re-gestalt.manifest
EOF

# install.sh — relocatable: PREFIX defaults to /usr/local, pass a prefix as
# the first argument (a user install wants ~/.local).
cat >"$STAGE/install.sh" <<'EOF'
#!/bin/sh
# re-gestalt installer. Usage: ./install.sh [PREFIX]
set -eu
PREFIX=${1:-/usr/local}
HERE=$(cd "$(dirname "$0")" && pwd)
while IFS= read -r rel; do
  case "$rel" in
    ''|'#'*) continue ;;
  esac
  mkdir -p "$PREFIX/$(dirname "$rel")"
  install -D -m "$( [ "$rel" = bin/re-gestalt ] && echo 0755 || echo 0644 )" \
    "$HERE/$rel" "$PREFIX/$rel"
done <"$HERE/share/re-gestalt.manifest"
if command -v glib-compile-schemas >/dev/null 2>&1; then
  glib-compile-schemas "$PREFIX/share/glib-2.0/schemas"
fi
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$PREFIX/share/applications" || true
fi
echo "re.gestalt installed under $PREFIX"
echo "Trigger: Settings -> Keyboard -> Custom Shortcuts, Command:"
echo "  $PREFIX/bin/re-gestalt"
EOF

cat >"$STAGE/uninstall.sh" <<'EOF'
#!/bin/sh
# re-gestalt uninstaller. Usage: ./uninstall.sh [PREFIX]
set -eu
PREFIX=${1:-/usr/local}
HERE=$(cd "$(dirname "$0")" && pwd)
while IFS= read -r rel; do
  case "$rel" in
    ''|'#'*) continue ;;
  esac
  rm -f "$PREFIX/$rel"
done <"$HERE/share/re-gestalt.manifest"
if command -v glib-compile-schemas >/dev/null 2>&1; then
  glib-compile-schemas "$PREFIX/share/glib-2.0/schemas" || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$PREFIX/share/applications" || true
fi
# side effect of update-desktop-database (it rewrites the cache itself),
# not tarball-owned — removed AFTER the refresh, not before
rm -f "$PREFIX/share/applications/mimeinfo.cache"
echo "re.gestalt removed from $PREFIX (settings, prompts and log files in"
echo "$HOME/.config, ~/.local/share and dconf are left untouched)"
EOF

chmod 0755 "$STAGE/install.sh" "$STAGE/uninstall.sh"

mkdir -p "$ROOT/build"
tar -czf "$OUT" -C "$ROOT/build/pkg" "$STAGE_NAME"
echo "packaged: $OUT"
echo "commit:   $COMMIT"
sha256sum "$OUT"

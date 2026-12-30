#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$ROOT/target/release/rustmess}"
OUT="${2:-$ROOT/RustMess-x86_64.AppImage}"
APPDIR="$ROOT/AppDir"
TOOL="$ROOT/appimagetool-x86_64.AppImage"
TOOL_URL="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"

if [ ! -f "$BIN" ]; then
  echo "Binary not found: $BIN" >&2
  exit 1
fi

export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build --remap-path-prefix=$ROOT=/src"

rm -rf "$APPDIR"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps"

cp "$BIN" "$APPDIR/usr/bin/rustmess"
chmod 755 "$APPDIR/usr/bin/rustmess"

cp "$ROOT/packaging/rustmess.desktop" "$APPDIR/rustmess.desktop"
cp "$ROOT/packaging/rustmess.desktop" "$APPDIR/usr/share/applications/rustmess.desktop"

cp "$ROOT/packaging/rustmess.png" "$APPDIR/rustmess.png"
cp "$ROOT/packaging/rustmess.png" "$APPDIR/.DirIcon"
cp "$ROOT/packaging/rustmess.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/rustmess.png"
cp "$ROOT/packaging/rustmess.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/rustmess.svg"

cat > "$APPDIR/AppRun" << 'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/rustmess" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

if [ ! -x "$TOOL" ]; then
  curl -fsSL -o "$TOOL" "$TOOL_URL"
  chmod +x "$TOOL"
fi

ARCH=x86_64 "$TOOL" --appimage-extract-and-run "$APPDIR" "$OUT"
(cd "$(dirname "$OUT")" && sha256sum "$(basename "$OUT")" > "$(basename "$OUT").sha256")
echo "Built $OUT"

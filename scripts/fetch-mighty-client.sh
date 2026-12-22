#!/usr/bin/env bash
# Fetch the mighty-client pinned in ./mighty-version for PLATFORM into DEST:
# DEST/mighty-client[.exe] and DEST/licenses/mighty/{LICENSE,NOTICE}.
# `smol fs mount` runs it from beside the smol binary. Needs GH_TOKEN with read
# access to smol-machines/mighty releases.
# Usage: scripts/fetch-mighty-client.sh linux-x86_64|linux-arm64|darwin-arm64|windows-x86_64 DEST
set -euo pipefail
PLATFORM="${1:?usage: fetch-mighty-client.sh PLATFORM DEST}"
DEST="${2:?usage: fetch-mighty-client.sh PLATFORM DEST}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(tr -d '[:space:]' < "$ROOT/mighty-version")"
# Keep Windows on its last verified bundle until a matching ZIP ships.
if [[ "$PLATFORM" == windows-x86_64 ]]; then VERSION=1.5.7; fi
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "error: mighty-version is not X.Y.Z: '$VERSION'" >&2; exit 1; }
case "$PLATFORM" in
  windows-*) EXT=zip; EXE=.exe ;;
  linux-*|darwin-*) EXT=tar.gz; EXE= ;;
  *) echo "error: unknown platform $PLATFORM" >&2; exit 1 ;;
esac
PKG="mighty-client-$VERSION-$PLATFORM"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
gh release download "v$VERSION" -R smol-machines/mighty -D "$WORK" -p "$PKG.$EXT" -p "$PKG.$EXT.sha256"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$WORK" && sha256sum -c "$PKG.$EXT.sha256")
else
  (cd "$WORK" && shasum -a 256 -c "$PKG.$EXT.sha256")
fi
if [ "$EXT" = zip ]; then unzip -q "$WORK/$PKG.$EXT" -d "$WORK"; else tar -xzf "$WORK/$PKG.$EXT" -C "$WORK"; fi
mkdir -p "$DEST/licenses/mighty"
install -m0755 "$WORK/$PKG/mighty-client$EXE" "$DEST/mighty-client$EXE"
cp "$WORK/$PKG/LICENSE" "$WORK/$PKG/NOTICE" "$DEST/licenses/mighty/"
echo ">> mighty-client $VERSION ($PLATFORM) in $DEST"

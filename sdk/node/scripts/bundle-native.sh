#!/usr/bin/env bash
# Assemble the bundled native assets for the `smol` package on the current
# platform: the signed `_boot-vm` boot helper + libkrun/libkrunfw, so the SDK
# needs no system install.
#
# Run from the package dir: `npm run bundle:assets`
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PKG_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$PKG_DIR/../../.." && pwd)"   # smol/sdk/node -> repo root

# libkrun/libkrunfw source dir: explicit env (CI points this at the engine
# checkout, e.g. __engine__/lib) wins; else the repo's own lib/. Mirrors the
# Python bundle script + the build.rs link-dir resolution so CI and local agree.
LIB_DIR="${SMOLVM_LIB_DIR:-${LIBKRUN_BUNDLE:-$REPO_ROOT/lib}}"

OS="$(uname -s)"; ARCH="$(uname -m)"
case "$OS-$ARCH" in
  Darwin-arm64) PLAT="darwin-arm64" ;;
  Darwin-x86_64) PLAT="darwin-x64" ;;
  Linux-x86_64) PLAT="linux-x64" ;;
  Linux-aarch64) PLAT="linux-arm64" ;;
  *) echo "unsupported platform: $OS-$ARCH" >&2; exit 1 ;;
esac

DEST="$PKG_DIR/native/$PLAT"
rm -rf "$DEST"; mkdir -p "$DEST"

# --- boot helper (handles `_boot-vm`, embeds + extracts the agent rootfs) ---
# Prefer a release smolvm; fall back to other built binaries.
HELPER=""
for cand in "${SMOLVM_HELPER:-}" "$REPO_ROOT/target/release/smolvm" "$REPO_ROOT/smol/target/release/smol" "$REPO_ROOT/target/debug/smolvm" "$REPO_ROOT/smol/target/debug/smol"; do
  [ -n "$cand" ] || continue
  if [ -f "$cand" ]; then HELPER="$cand"; break; fi
done
[ -n "$HELPER" ] || { echo "no boot helper binary found (build smolvm/smol first)" >&2; exit 1; }
echo "helper: $HELPER"
cp "$HELPER" "$DEST/smol-vmm"

# Guest rootfs tarball — makes the package self-contained (the engine extracts it
# on first boot via SMOLVM_AGENT_ROOTFS_TAR, wired in assets.ts). CI builds it
# with scripts/build-agent-rootfs.sh and points SMOLVM_ROOTFS_TAR at the tarball.
if [ -n "${SMOLVM_ROOTFS_TAR:-}" ] && [ -f "${SMOLVM_ROOTFS_TAR}" ]; then
  # Shipped zstd-compressed (about a third of the size); the engine decompresses
  # it while extracting, needing no zstd on the user's host.
  rm -f "$DEST/agent-rootfs.tar" "$DEST/agent-rootfs.tar.zst"
  if command -v zstd >/dev/null 2>&1; then
    zstd -19 -T0 -q -f "$SMOLVM_ROOTFS_TAR" -o "$DEST/agent-rootfs.tar.zst"
    echo "bundled agent-rootfs.tar.zst ($(du -h "$DEST/agent-rootfs.tar.zst" | cut -f1))"
  else
    cp -f "$SMOLVM_ROOTFS_TAR" "$DEST/agent-rootfs.tar"
    echo "bundled agent-rootfs.tar (zstd not found; shipping it uncompressed)"
  fi
else
  echo "bundle-native: WARNING — SMOLVM_ROOTFS_TAR not set/found; package ships no guest rootfs (boot needs one already on the host)" >&2
fi

# Disk templates beside the rootfs tarball: the engine finds them there and gives
# each image machine a qcow2 overlay on its image seed instead of a full copy
# (Linux without reflink). See scripts/build-disk-templates.sh.
bash "$(dirname "${BASH_SOURCE[0]}")/../../../scripts/build-disk-templates.sh" "$DEST"

# macOS: a GPU-enabled libkrun.dylib load-links Homebrew libepoxy/virglrenderer
# by ABSOLUTE path. GPU is unused by the SDK, but those load commands must
# resolve or `dlopen` fails on any Mac without those formulae ("Library not
# loaded"). Vendor each dep next to libkrun repointed to @loader_path, recursively
# (virglrenderer pulls in libepoxy + libMoltenVK). A missing dep is FATAL: shipping
# a repoint-without-vendor addon would hard-fail at VM boot on a clean Mac.
_vendor_macho_deps() {
  local target="$1" dep dbase src cand pfx
  # Process substitution (not a pipe) so the loop runs in this shell and a fatal
  # `exit 1` propagates instead of dying in a subshell.
  while read -r dep; do
    dbase="$(basename "$dep")"
    case "$dep" in
      /opt/homebrew/*|/usr/local/*|/opt/local/*) ;;
      @loader_path/*|@rpath/*)
        [ "$dbase" = "$(basename "$target")" ] && continue ;;
      *) continue ;;
    esac
    if [ ! -e "$DEST/$dbase" ]; then
      src=""
      if [ -e "$dep" ]; then src="$dep"
      elif [ -e "$LIB_DIR/$dbase" ]; then src="$LIB_DIR/$dbase"
      else
        for pfx in "${HOMEBREW_PREFIX:-}" /opt/homebrew /usr/local /opt/local; do
          [ -n "$pfx" ] && [ -d "$pfx" ] || continue
          cand="$(find "$pfx/opt" "$pfx/lib" -name "$dbase" 2>/dev/null | head -1)"
          [ -n "$cand" ] && { src="$cand"; break; }
        done
      fi
      if [ -z "$src" ]; then
        echo "bundle-native: FATAL — GPU dep '$dbase' (referenced by $(basename "$target")) not found on this builder; the addon would not be self-contained and would fail to boot. Install it first: brew install libepoxy virglrenderer" >&2
        exit 1
      fi
      cp -f "$src" "$DEST/$dbase"; chmod u+w "$DEST/$dbase"
      install_name_tool -id "@rpath/$dbase" "$DEST/$dbase" 2>/dev/null || true
      _vendor_macho_deps "$DEST/$dbase"
      codesign --force --sign - "$DEST/$dbase" 2>/dev/null || true
      echo "vendored dep $dbase"
    fi
    case "$dep" in
      /opt/homebrew/*|/usr/local/*|/opt/local/*)
        install_name_tool -change "$dep" "@loader_path/$dbase" "$target" 2>/dev/null || true ;;
    esac
  done < <(otool -L "$target" 2>/dev/null | awk 'NR>1{print $1}')
}

if [ "$OS" = "Darwin" ]; then
  # Only the names that are opened: the engine dlopens libkrun.dylib, and
  # libkrun dlopens libkrunfw.5.dylib. The release passes this directory on as a
  # workflow artifact, which turns a symlink into a second full copy.
  cp -p "$LIB_DIR/libkrun.dylib" "$DEST/"
  cp -p "$LIB_DIR/libkrunfw.5.dylib" "$DEST/"
  chmod u+w "$DEST/libkrun.dylib"
  # Vendor libkrun's absolute Homebrew GPU deps → @loader_path siblings, so the
  # addon boots on a Mac without libepoxy/virglrenderer installed.
  _vendor_macho_deps "$DEST/libkrun.dylib"
  # install_name_tool invalidated libkrun's signature — re-sign (ad-hoc) or macOS
  # dlopen SIGKILLs it. libkrunfw is untouched and keeps its original signature.
  codesign --force --sign - "$DEST/libkrun.dylib" 2>/dev/null || true

  # The helper needs (re)signing with the hypervisor entitlement, so the user's
  # `node` needs none.
  codesign --force --sign - --entitlements "${SMOLVM_ENTITLEMENTS:-$REPO_ROOT/smolvm.entitlements}" "$DEST/smol-vmm"
  # VERIFY the entitlement actually stuck — without it, krun_start_enter fails
  # with -22 and the VM never boots. (This silently regressed once; assert it.)
  if ! codesign -d --entitlements - "$DEST/smol-vmm" 2>&1 | grep -q com.apple.security.hypervisor; then
    echo "ERROR: com.apple.security.hypervisor not applied to smol-vmm" >&2
    exit 1
  fi
  echo "smol-vmm: hypervisor entitlement verified"
else
  # Only the two names that are ever opened: the engine dlopens
  # `$SMOLVM_LIB_DIR/libkrun.so` (smolvm `libkrun_filename()`), and libkrun
  # dlopens `libkrunfw.so.5` (its KRUNFW_NAME). npm tarballs cannot hold
  # symlinks, so copying the whole soname chain (`.so`, `.so.5`, `.so.5.5.0`)
  # shipped each library three times over. `-L` copies the real file behind a
  # symlink under the name that is opened.
  for lib in libkrun.so libkrunfw.so.5; do
    [ -e "$LIB_DIR/$lib" ] || { echo "bundle-native: FATAL — $LIB_DIR/$lib not found" >&2; exit 1; }
    cp -pL "$LIB_DIR/$lib" "$DEST/$lib"
  done
  # Strip the hard libvirglrenderer.so.1 NEEDED from the GPU-enabled libkrun
  # (mirrors the engine's build-dist.sh) so it loads on non-GPU Linux hosts via
  # RTLD_LAZY. GPU is loaded by soname at runtime only — unused by the SDK.
  if command -v patchelf >/dev/null 2>&1; then
    for lk in "$DEST"/libkrun.so*; do
      [ -e "$lk" ] || continue
      if patchelf --print-needed "$lk" 2>/dev/null | grep -q libvirglrenderer; then
        patchelf --remove-needed libvirglrenderer.so.1 "$lk"
        echo "stripped libvirglrenderer NEEDED from $(basename "$lk")"
      fi
    done
  else
    echo "bundle-native: WARNING — patchelf not found; libkrun keeps its virgl NEEDED (non-GPU Linux load will fail)" >&2
  fi
fi

# License texts and notices for everything bundled above, so the platform
# package carries them. The engine checkout supplies the libkrun/libkrunfw pins.
python3 "$PKG_DIR/../../scripts/third_party_notices.py" "$DEST" \
  ${SMOLVM_ENGINE_DIR:+--engine "$SMOLVM_ENGINE_DIR"} \
  $([ -f "${SMOLVM_ROOTFS_TAR:-}" ] && printf -- '--rootfs %s' "$SMOLVM_ROOTFS_TAR")

echo "bundled -> $DEST"
ls -la "$DEST"

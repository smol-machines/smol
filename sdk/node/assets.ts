/** Auto-wiring for bundled native assets.
 *
 *  Resolves the package's bundled, signed boot helper, hypervisor libraries and
 *  guest rootfs so the SDK works on a plain `node` with no manual env setup:
 *    - bootBinary     → bundled `smol-vmm` helper (handles `_boot-vm`; on macOS
 *      codesigned with `com.apple.security.hypervisor`, so the user's `node`
 *      needs no entitlement).
 *    - libDir         → the dir holding libkrun/libkrunfw.
 *    - agentRootfsTar → bundled guest rootfs tarball (the engine extracts it
 *      on first use), so a plain `npm i` is fully self-contained.
 *
 *  The resolved paths are handed to the engine in-process by
 *  `configureRuntimeAssets` and are never written to `process.env`: a `smolvm`
 *  CLI this program spawns must not inherit this package's helper (it exits
 *  when its parent does) or its libraries. A user-provided SMOLVM_BOOT_BINARY,
 *  SMOLVM_LIB_DIR or SMOLVM_AGENT_ROOTFS(_TAR) always wins. Called by
 *  `native.ts` right before the addon loads — i.e. on first LOCAL use, never at
 *  import.
 */

import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';

import { requireFrom, sdkDir } from './runtime-require';

/** The per-platform npm package that carries the native addon, boot helper,
 *  hypervisor libraries and guest rootfs for each supported
 *  `${process.platform}-${process.arch}`. npm installs only the one matching
 *  the host (they are `optionalDependencies` gated by `os`/`cpu`/`libc`), so a
 *  user downloads one platform's runtime instead of all of them. Names follow
 *  the napi-rs triples `binding.js` already falls back to. */
export const PLATFORM_PACKAGES: Readonly<Record<string, string>> = {
  'win32-x64': 'smolmachines-win32-x64-msvc',
  'darwin-arm64': 'smolmachines-darwin-arm64',
  'linux-x64': 'smolmachines-linux-x64-gnu',
  'linux-arm64': 'smolmachines-linux-arm64-gnu',
};

/** `native/` inside the installed platform package, or undefined when it is not
 *  installed (unsupported platform, `--omit=optional`, or a lockfile written on
 *  another platform that dropped it). */
function platformPackageNativeDir(platformArch: string, dir: string): string | undefined {
  const pkg = PLATFORM_PACKAGES[platformArch];
  if (!pkg) return undefined;
  try {
    return join(dirname(requireFrom(dir).resolve(`${pkg}/package.json`)), 'native');
  } catch {
    return undefined;
  }
}

export interface RuntimeAssets {
  bootBinary?: string;
  libDir?: string;
  agentRootfs?: string;
  agentRootfsTar?: string;
  dataDir?: string;
}

export function wireBundledAssets(): RuntimeAssets {
  const assets: RuntimeAssets = {};
  if (process.env.SMOLVM_BOOT_BINARY) assets.bootBinary = process.env.SMOLVM_BOOT_BINARY;
  if (process.env.SMOLVM_LIB_DIR) assets.libDir = process.env.SMOLVM_LIB_DIR;
  if (process.env.SMOLVM_AGENT_ROOTFS) {
    assets.agentRootfs = process.env.SMOLVM_AGENT_ROOTFS;
  } else if (process.env.SMOLVM_AGENT_ROOTFS_TAR) {
    assets.agentRootfsTar = process.env.SMOLVM_AGENT_ROOTFS_TAR;
  }

  const platformArch = `${process.platform}-${process.arch}`;
  const helperName = process.platform === 'win32' ? 'smol-vmm.exe' : 'smol-vmm';

  // A source checkout / CI build keeps the assets next to the package (the SDK
  // directory is the package root from source (tsx) and `dist/` when built —
  // check both layouts); a published install gets them from the per-platform
  // package. `sdkDir()` finds the package on disk even when the SDK's
  // JavaScript was bundled, where `__dirname` is the bundler's output.
  const dir = sdkDir();
  const candidates = dir
    ? [
        join(dir, 'native', platformArch),
        join(dir, '..', 'native', platformArch),
        platformPackageNativeDir(platformArch, dir),
      ].filter((d): d is string => d !== undefined)
    : [];

  for (const nativeDir of candidates) {
    if (!existsSync(nativeDir)) continue;
    const helper = join(nativeDir, helperName);
    // Resolved paths are handed to the engine by `configureRuntimeAssets`, never
    // written to `process.env`: a `smolvm` CLI this program spawns must not
    // inherit this package's helper, libraries or rootfs.
    if (!assets.bootBinary && existsSync(helper)) {
      assets.bootBinary = helper;
    }
    if (!assets.libDir) {
      assets.libDir = nativeDir;
    }
    // Shipped zstd-compressed; an older or locally built package has the plain tar.
    const compressedRootfs = join(nativeDir, 'agent-rootfs.tar.zst');
    const rootfsTar = existsSync(compressedRootfs) ? compressedRootfs : join(nativeDir, 'agent-rootfs.tar');
    if (!assets.agentRootfs && !assets.agentRootfsTar && existsSync(rootfsTar)) {
      assets.agentRootfsTar = rootfsTar;
    }
    break;
  }
  wireDefaultHardening();
  return assets;
}

/** Confine the spawned VMM by default on Linux.
 *
 *  `smol-vmm _boot-vm` reads SMOLVM_SECCOMP / SMOLVM_LANDLOCK and treats unset
 *  as OFF, which `smolvm serve` compensates for by defaulting both to
 *  "enforce". An embedding app got neither, so the SDK — whose whole purpose is
 *  running untrusted code — was the least confined way to boot a VM. Default
 *  them on here so `npm i smolmachines` is hardened out of the box; an
 *  explicitly-set value always wins, so `SMOLVM_SECCOMP=off` remains the escape
 *  hatch for a workload the allowlist does not cover.
 *
 *  Linux only: seccomp filtering is x86_64-Linux and Landlock is Linux; on
 *  macOS the helper ignores both, so setting them would only be misleading.
 */
export function wireDefaultHardening(): void {
  if (process.platform !== 'linux') return;
  process.env.SMOLVM_SECCOMP ??= 'enforce';
  process.env.SMOLVM_LANDLOCK ??= 'enforce';
}

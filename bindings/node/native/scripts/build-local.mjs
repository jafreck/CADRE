#!/usr/bin/env node
/**
 * Builds `cadre-node` (N-API v3 cdylib) and `cadre-helper` from the Cargo workspace
 * and stages both side-by-side inside `bindings/node/native/native/` so `@cadre-dev/native`
 * resolves the addon and sibling `cadre-helper` identically to production optional-dependency
 * platform packages.
 *
 * Set `CADRE_NATIVE_RELEASE=1` to build release artifacts (`--release` for `cadre-node`,
 * `--profile helper-release` for `cadre-helper`).
 */

import { execFileSync, spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const scriptDir = dirname(fileURLToPath(import.meta.url));
const nativePkgDir = resolve(scriptDir, '..');
const repoRoot = resolve(nativePkgDir, '..', '..', '..');
const stageDir = join(nativePkgDir, 'native');

function isMuslLinux() {
  if (process.platform !== 'linux') return false;
  try {
    const report = process.report?.getReport?.();
    if (report && typeof report === 'object' && 'header' in report) {
      const header = report.header;
      if (header && typeof header === 'object' && 'glibcVersionRuntime' in header) {
        return !header.glibcVersionRuntime;
      }
    }
  } catch {
    // Fall through to filesystem/ldd heuristics.
  }
  if (existsSync('/etc/alpine-release')) {
    return true;
  }
  try {
    const out = execFileSync('ldd', ['--version'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return out.toLowerCase().includes('musl');
  } catch (err) {
    const combined = `${err?.stdout ?? ''}\n${err?.stderr ?? ''}`.toLowerCase();
    if (combined.includes('musl')) return true;
  }
  try {
    const ldd = readFileSync('/usr/bin/ldd', 'utf8');
    return ldd.includes('musl');
  } catch {
    return false;
  }
}

function detectTriple() {
  const { platform, arch } = process;
  if (platform === 'darwin') {
    if (arch === 'arm64') return 'darwin-arm64';
    if (arch === 'x64') return 'darwin-x64';
  } else if (platform === 'linux') {
    const libc = isMuslLinux() ? 'musl' : 'gnu';
    if (arch === 'x64') return `linux-x64-${libc}`;
    if (arch === 'arm64') return `linux-arm64-${libc}`;
  } else if (platform === 'win32') {
    if (arch === 'x64') return 'win32-x64-msvc';
    if (arch === 'arm64') return 'win32-arm64-msvc';
  }
  throw new Error(`Unsupported platform/architecture for @cadre-dev/native: ${platform}/${arch}`);
}

function runCargo(args) {
  const cargo = process.env.CARGO || 'cargo';
  const result = spawnSync(cargo, args, {
    cwd: repoRoot,
    stdio: 'inherit',
    env: process.env,
  });
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    throw new Error(`cargo ${args.join(' ')} failed with exit code ${result.status}`);
  }
}

function cdylibFilename() {
  if (process.platform === 'darwin') return 'libcadre_node.dylib';
  if (process.platform === 'win32') return 'cadre_node.dll';
  return 'libcadre_node.so';
}

function helperFilename() {
  return process.platform === 'win32' ? 'cadre-helper.exe' : 'cadre-helper';
}

const triple = detectTriple();
const release = process.env.CADRE_NATIVE_RELEASE === '1';
const cargoBuildTarget = process.env.CARGO_BUILD_TARGET?.trim() || '';
const targetDir = process.env.CARGO_TARGET_DIR
  ? resolve(repoRoot, process.env.CARGO_TARGET_DIR)
  : join(repoRoot, 'target');
const artifactRoot = cargoBuildTarget ? join(targetDir, cargoBuildTarget) : targetDir;

const nodeProfileDir = release ? 'release' : 'debug';
const helperProfileDir = release ? 'helper-release' : 'debug';

console.log(`[cadre-native] Building cadre-node (${nodeProfileDir}) and cadre-helper (${helperProfileDir}) for ${triple}...`);

runCargo(release ? ['build', '--release', '-p', 'cadre-node'] : ['build', '-p', 'cadre-node']);
runCargo(
  release
    ? ['build', '--profile', 'helper-release', '-p', 'cadre-helper']
    : ['build', '-p', 'cadre-helper'],
);

const builtAddon = join(artifactRoot, nodeProfileDir, cdylibFilename());
const builtHelper = join(artifactRoot, helperProfileDir, helperFilename());

if (!existsSync(builtAddon)) {
  throw new Error(`Expected compiled cadre-node cdylib at ${builtAddon}, but it was not found`);
}
if (!existsSync(builtHelper)) {
  throw new Error(`Expected compiled cadre-helper binary at ${builtHelper}, but it was not found`);
}

mkdirSync(stageDir, { recursive: true });

const stagedAddon = join(stageDir, `cadre.${triple}.node`);
const stagedHelper = join(stageDir, helperFilename());

copyFileSync(builtAddon, stagedAddon);
copyFileSync(builtHelper, stagedHelper);

if (process.platform !== 'win32') {
  chmodSync(stagedAddon, 0o755);
  chmodSync(stagedHelper, 0o755);
}

console.log(`[cadre-native] Staged addon:  ${stagedAddon}`);
console.log(`[cadre-native] Staged helper: ${stagedHelper}`);

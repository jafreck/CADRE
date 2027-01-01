#!/usr/bin/env node
/**
 * Stages `@cadre-dev/native-<triple>` platform packages for release publishing
 * and optionally stamps `optionalDependencies` onto `bindings/node/native/package.json`.
 *
 * Usage:
 *   node bindings/node/native/scripts/stage-platform-packages.mjs \
 *     --triple darwin-arm64 \
 *     --addon /path/to/libcadre_node.dylib \
 *     --helper /path/to/cadre-helper \
 *     --out-dir dist-platform/darwin-arm64
 *
 *   node bindings/node/native/scripts/stage-platform-packages.mjs \
 *     --stamp-optional-deps
 */

import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const scriptDir = dirname(fileURLToPath(import.meta.url));
const nativePkgDir = resolve(scriptDir, '..');
const nativePkgPath = join(nativePkgDir, 'package.json');

export const PLATFORM_SPECS = {
  'darwin-arm64': { os: ['darwin'], cpu: ['arm64'], helper: 'cadre-helper' },
  'darwin-x64': { os: ['darwin'], cpu: ['x64'], helper: 'cadre-helper' },
  'linux-x64-gnu': { os: ['linux'], cpu: ['x64'], libc: ['glibc'], helper: 'cadre-helper' },
  'linux-arm64-gnu': { os: ['linux'], cpu: ['arm64'], libc: ['glibc'], helper: 'cadre-helper' },
  'linux-x64-musl': { os: ['linux'], cpu: ['x64'], libc: ['musl'], helper: 'cadre-helper' },
  'linux-arm64-musl': { os: ['linux'], cpu: ['arm64'], libc: ['musl'], helper: 'cadre-helper' },
  'win32-x64-msvc': { os: ['win32'], cpu: ['x64'], helper: 'cadre-helper.exe' },
  'win32-arm64-msvc': { os: ['win32'], cpu: ['arm64'], helper: 'cadre-helper.exe' },
};

function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--stamp-optional-deps') {
      out.stampOptionalDeps = true;
    } else if (arg?.startsWith('--')) {
      out[arg.slice(2)] = argv[i + 1];
      i += 1;
    }
  }
  return out;
}

const args = parseArgs(process.argv.slice(2));
const nativePkg = JSON.parse(readFileSync(nativePkgPath, 'utf8'));
const version = nativePkg.version;

if (args.stampOptionalDeps) {
  const optionalDependencies = {};
  for (const triple of Object.keys(PLATFORM_SPECS)) {
    optionalDependencies[`@cadre-dev/native-${triple}`] = version;
  }
  nativePkg.optionalDependencies = optionalDependencies;
  writeFileSync(nativePkgPath, `${JSON.stringify(nativePkg, null, 2)}\n`, 'utf8');
  console.log(`[stage-platform] Stamped ${Object.keys(optionalDependencies).length} optionalDependencies (${version}) onto ${nativePkgPath}`);
  process.exit(0);
}

const triple = args.triple;
const addonSrc = args.addon;
const helperSrc = args.helper;
const outDir = args['out-dir'];

if (!triple || !PLATFORM_SPECS[triple]) {
  console.error(`Invalid or missing --triple. Expected one of: ${Object.keys(PLATFORM_SPECS).join(', ')}`);
  process.exit(1);
}
if (!addonSrc || !existsSync(addonSrc)) {
  console.error(`Missing --addon binary: ${addonSrc}`);
  process.exit(1);
}
if (!helperSrc || !existsSync(helperSrc)) {
  console.error(`Missing --helper binary: ${helperSrc}`);
  process.exit(1);
}
if (!outDir) {
  console.error('Missing --out-dir');
  process.exit(1);
}

const spec = PLATFORM_SPECS[triple];
const addonFilename = `cadre.${triple}.node`;
const helperFilename = spec.helper;

mkdirSync(outDir, { recursive: true });
const addonDest = join(outDir, addonFilename);
const helperDest = join(outDir, helperFilename);
copyFileSync(addonSrc, addonDest);
copyFileSync(helperSrc, helperDest);

if (!triple.startsWith('win32-')) {
  chmodSync(addonDest, 0o755);
  chmodSync(helperDest, 0o755);
}

const platformPkg = {
  name: `@cadre-dev/native-${triple}`,
  version,
  description: `Prebuilt CADRE N-API v3 binary and cadre-helper for ${triple}`,
  license: nativePkg.license ?? 'MIT',
  author: nativePkg.author ?? 'Jacob Freck',
  repository: nativePkg.repository,
  publishConfig: { access: 'public' },
  main: `./${addonFilename}`,
  files: [addonFilename, helperFilename],
  os: spec.os,
  cpu: spec.cpu,
  ...(spec.libc ? { libc: spec.libc } : {}),
  engines: { node: '>=26.0.0' },
};

writeFileSync(join(outDir, 'package.json'), `${JSON.stringify(platformPkg, null, 2)}\n`, 'utf8');
console.log(`[stage-platform] Staged @cadre-dev/native-${triple}@${version} -> ${outDir}`);

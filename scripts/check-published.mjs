import { appendFile, readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

export async function isPublished(name, version) {
  const url = `https://registry.npmjs.org/${encodeURIComponent(name)}/${encodeURIComponent(version)}`;
  const response = await fetch(url, { signal: AbortSignal.timeout(30_000) });
  if (response.status === 404) return false;
  if (!response.ok) {
    throw new Error(`npm registry lookup failed for ${name}@${version}: HTTP ${response.status}`);
  }
  const metadata = await response.json();
  if (metadata.name !== name || metadata.version !== version) {
    throw new Error(`Unexpected npm registry metadata for ${name}@${version}`);
  }
  return true;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const manifest = JSON.parse(await readFile(resolve(process.argv[2] ?? '.', 'package.json'), 'utf8'));
  if (typeof manifest.name !== 'string' || typeof manifest.version !== 'string') {
    throw new Error('Package manifest must have a name and version');
  }
  const published = await isPublished(manifest.name, manifest.version);
  if (process.env.GITHUB_OUTPUT) {
    await appendFile(process.env.GITHUB_OUTPUT, `published=${published}\n`);
  }
  console.log(`${manifest.name}@${manifest.version}: ${published ? 'already published' : 'unpublished'}`);
}

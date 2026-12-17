import { describe, it, expect } from 'vitest';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

import { Logger, CostEstimator } from '@cadre-dev/framework/core';
import {
  RetryExecutor,
  createAgentBackend,
  registerAgentBackendFactory,
  registerAgentBackends,
  getAgentBackendOptions,
  normalizeAgentBackendName,
} from '@cadre-dev/framework/runtime';
import { defineFlow, step, loop, parallel, conditional, gate, FlowRunner } from '@cadre-dev/framework/flow';
import { atomicWriteFile, atomicWriteJSON, readJSON, exists, ensureDir } from '@cadre-dev/framework/util/fs';

function walkTsFiles(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkTsFiles(full));
    } else if (entry.isFile() && entry.name.endsWith('.ts')) {
      out.push(full);
    }
  }
  return out;
}

describe('package boundary usage', () => {
  it('exports extracted framework package APIs', () => {
    expect(Logger).toBeTypeOf('function');
    expect(CostEstimator).toBeTypeOf('function');

    expect(RetryExecutor).toBeTypeOf('function');

    expect(defineFlow).toBeTypeOf('function');
    expect(step).toBeTypeOf('function');
    expect(loop).toBeTypeOf('function');
    expect(parallel).toBeTypeOf('function');
    expect(conditional).toBeTypeOf('function');
    expect(gate).toBeTypeOf('function');
    expect(FlowRunner).toBeTypeOf('function');

    expect(atomicWriteFile).toBeTypeOf('function');
    expect(atomicWriteJSON).toBeTypeOf('function');
    expect(readJSON).toBeTypeOf('function');
    expect(exists).toBeTypeOf('function');
    expect(ensureDir).toBeTypeOf('function');

    expect(createAgentBackend).toBeTypeOf('function');
    expect(registerAgentBackendFactory).toBeTypeOf('function');
    expect(registerAgentBackends).toBeTypeOf('function');
    expect(getAgentBackendOptions).toBeTypeOf('function');
    expect(normalizeAgentBackendName).toBeTypeOf('function');
  });

  it('does not use src-relative imports for extracted framework modules or removed subpaths in production code', () => {
    const srcRoot = join(process.cwd(), 'src');
    const files = walkTsFiles(srcRoot);

    const forbiddenPatterns = [
      "from './logging/",
      "from '../logging/",
      "from './execution/",
      "from '../execution/",
      '@cadre-dev/framework/engine',
      '@cadre-dev/framework/notifications',
    ];

    const violations: string[] = [];

    for (const file of files) {
      const rel = file.replace(`${process.cwd()}/`, '');
      const content = readFileSync(file, 'utf8');
      for (const pattern of forbiddenPatterns) {
        if (content.includes(pattern)) {
          violations.push(`${rel}: ${pattern}`);
        }
      }
    }

    expect(violations).toEqual([]);
  });
});

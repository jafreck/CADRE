import { describe, it, expect } from 'vitest';
import { existsSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { AGENT_REGISTRY, AGENT_DEFINITIONS } from '../src/agents/registry.js';
import type { AgentName } from '../src/agents/types.js';

const __filename = fileURLToPath(import.meta.url);
const __dirname = dirname(__filename);
const TEMPLATES_DIR = join(__dirname, '..', 'src', 'agents', 'templates');

describe('static AGENT_REGISTRY', () => {
  it('contains all 14 agents with matching keys and names', () => {
    const entries = Object.entries(AGENT_REGISTRY);
    expect(entries).toHaveLength(14);
    expect(AGENT_DEFINITIONS).toHaveLength(14);

    for (const [key, spec] of entries) {
      expect(spec.name).toBe(key as AgentName);
      expect(spec.context).toBeDefined();
      expect(typeof spec.context.outputFile).toBe('function');
      expect(typeof spec.context.inputFiles).toBe('function');
    }
  });

  it('provides an outputSchema for every structured-output agent', () => {
    for (const spec of Object.values(AGENT_REGISTRY)) {
      if (spec.hasStructuredOutput) {
        expect(spec.context.outputSchema).toBeDefined();
      }
    }
  });

  it('references an existing template file for every registered agent', () => {
    for (const spec of Object.values(AGENT_REGISTRY)) {
      expect(existsSync(join(TEMPLATES_DIR, spec.templateFile))).toBe(true);
    }
  });
});

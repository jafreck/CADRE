import { defineConfig } from 'vitest/config';
import { resolve } from 'node:path';

const rootDir = import.meta.dirname;

/**
 * Opt-in Vitest configuration for local live-agent contract & smoke tests.
 * Run via `npm run test:live` (never executed in CI).
 */
export default defineConfig({
  resolve: {
    alias: [
      { find: /^@cadre-dev\/framework$/, replacement: resolve(rootDir, 'packages/framework/src/index.ts') },
      {
        find: /^@cadre-dev\/framework\/(.+)$/,
        replacement: `${resolve(rootDir, 'packages/framework/src')}/$1/index.ts`,
      },
      { find: /^@cadre-dev\/workspace$/, replacement: resolve(rootDir, 'packages/workspace/src/index.ts') },
      { find: /^@cadre-dev\/sandbox-docker$/, replacement: resolve(rootDir, 'packages/sandbox-docker/src/index.ts') },
    ],
  },
  test: {
    include: ['tests/live/**/*.test.ts'],
    testTimeout: 120_000,
    hookTimeout: 30_000,
  },
});

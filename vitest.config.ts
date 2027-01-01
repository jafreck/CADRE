import { defineConfig } from 'vitest/config';
import { resolve } from 'node:path';

const rootDir = import.meta.dirname;

export default defineConfig({
  resolve: {
    alias: [
      {
        find: /^@cadre-dev\/native$/,
        replacement: resolve(rootDir, 'bindings/node/native/dist/index.js'),
      },
      {
        find: /^@cadre-dev\/framework$/,
        replacement: resolve(rootDir, 'bindings/node/framework/dist/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/sandbox$/,
        replacement: resolve(rootDir, 'bindings/node/framework/dist/sandbox/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/agent$/,
        replacement: resolve(rootDir, 'bindings/node/framework/dist/agent/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/graph$/,
        replacement: resolve(rootDir, 'bindings/node/framework/dist/graph/index.js'),
      },
      {
        find: /^@cadre-dev\/workspace$/,
        replacement: resolve(rootDir, 'bindings/node/workspace/dist/index.js'),
      },
    ],
  },
  test: {
    include: ['bindings/node/**/__tests__/**/*.test.ts'],
    exclude: ['**/node_modules/**', '**/dist/**', '**/.cadre/**', 'tests/live/**'],
    testTimeout: 30_000,
    hookTimeout: 30_000,
  },
});

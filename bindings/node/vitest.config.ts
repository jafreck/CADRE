import { defineConfig } from 'vitest/config';
import { resolve } from 'node:path';

const bindingsRoot = import.meta.dirname;

export default defineConfig({
  resolve: {
    alias: [
      {
        find: /^@cadre-dev\/native$/,
        replacement: resolve(bindingsRoot, 'native/dist/index.js'),
      },
      {
        find: /^@cadre-dev\/framework$/,
        replacement: resolve(bindingsRoot, 'framework/dist/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/sandbox$/,
        replacement: resolve(bindingsRoot, 'framework/dist/sandbox/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/agent$/,
        replacement: resolve(bindingsRoot, 'framework/dist/agent/index.js'),
      },
      {
        find: /^@cadre-dev\/framework\/graph$/,
        replacement: resolve(bindingsRoot, 'framework/dist/graph/index.js'),
      },
      {
        find: /^@cadre-dev\/workspace$/,
        replacement: resolve(bindingsRoot, 'workspace/dist/index.js'),
      },
    ],
  },
  test: {
    include: ['**/__tests__/**/*.test.ts'],
    exclude: ['**/node_modules/**', '**/dist/**'],
    testTimeout: 30_000,
    hookTimeout: 30_000,
  },
});

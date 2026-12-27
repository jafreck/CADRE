import { defineConfig } from 'vitest/config';
import { resolve } from 'node:path';

const rootDir = import.meta.dirname;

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
    exclude: [
      '**/node_modules/**',
      '**/dist/**',
      '**/.cadre/**',
    ],
    coverage: {
      provider: 'v8',
      reporter: ['lcov', 'text'],
      exclude: [
        '**/node_modules/**',
        '**/dist/**',
        '**/.cadre/**',
        '**/tests/**',
      ],
    },
  },
});

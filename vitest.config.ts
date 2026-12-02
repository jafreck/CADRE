import { defineConfig } from 'vitest/config';
import { resolve } from 'node:path';

const rootDir = import.meta.dirname;

export default defineConfig({
  resolve: {
    alias: [
      { find: /^@cadre-dev\/framework$/, replacement: resolve(rootDir, 'packages/framework/src/index.ts') },
      { find: /^@cadre-dev\/framework\/util\/fs$/, replacement: resolve(rootDir, 'packages/framework/src/engine/util/fs.ts') },
      {
        find: /^@cadre-dev\/framework\/(.+)$/,
        replacement: `${resolve(rootDir, 'packages/framework/src')}/$1/index.ts`,
      },
      { find: /^@cadre-dev\/runtime-provider-docker$/, replacement: resolve(rootDir, 'packages/runtime-provider-docker/src/index.ts') },
      { find: /^@cadre-dev\/runtime-provider-kata$/, replacement: resolve(rootDir, 'packages/runtime-provider-kata/src/index.ts') },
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

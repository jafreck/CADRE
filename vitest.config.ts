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
      'tests/live/**',
      'bindings/**',
    ],
    coverage: {
      provider: 'v8',
      reporter: ['lcov', 'text'],
      include: [
        'packages/*/src/**/*.ts',
      ],
      exclude: [
        '**/node_modules/**',
        '**/dist/**',
        '**/.cadre/**',
        '**/tests/**',
        '**/__tests__/**',
        ...(process.platform === 'win32'
          ? [
              'packages/framework/src/sandbox/drivers/bwrap.ts',
              'packages/framework/src/sandbox/drivers/bwrap-*.ts',
            ]
          : []),
      ],
      thresholds: process.platform === 'win32'
        ? {
            lines: 89,
            statements: 86,
            functions: 85,
            branches: 78,
          }
        : {
            lines: 90,
            statements: 88,
            functions: 86,
            branches: 78,
          },
    },
  },
});

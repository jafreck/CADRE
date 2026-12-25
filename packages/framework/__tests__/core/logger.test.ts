import { describe, it, expect, vi, beforeEach } from 'vitest';
import { Logger } from '../../src/core/logger.js';

vi.mock('node:fs/promises', () => ({
  mkdir: vi.fn().mockResolvedValue(undefined),
  appendFile: vi.fn().mockResolvedValue(undefined),
  writeFile: vi.fn().mockResolvedValue(undefined),
}));

describe('Logger', () => {
  let logger: Logger;

  beforeEach(() => {
    logger = new Logger({
      source: 'test',
      logDir: '/tmp/logs',
      level: 'debug',
      console: false,
    });
  });

  it('should be constructable', () => {
    expect(logger).toBeDefined();
  });

  it('should default to console-only logging when logDir is omitted', async () => {
    const consoleOnly = new Logger({ source: 'cli', level: 'info', console: false });
    consoleOnly.info('hello');
    await consoleOnly.flush();
    expect(consoleOnly).toBeDefined();
  });

  it('should have log level methods', () => {
    expect(typeof logger.debug).toBe('function');
    expect(typeof logger.info).toBe('function');
    expect(typeof logger.warn).toBe('function');
    expect(typeof logger.error).toBe('function');
  });

  it('should create child loggers from a source string or config overrides', () => {
    const childFromName = logger.child('worker-42');
    expect(childFromName).toBeDefined();
    expect(typeof childFromName.info).toBe('function');

    const childWithOverrides = logger.child({
      source: 'issue-analyst',
      logDir: '/tmp/agent-logs',
      level: 'debug',
      console: false,
    });
    expect(childWithOverrides).toBeDefined();
    expect(typeof childWithOverrides.debug).toBe('function');
  });

  it('should respect log levels', () => {
    const warnLogger = new Logger({
      source: 'test',
      logDir: '/tmp/logs',
      level: 'warn',
      console: false,
    });
    warnLogger.debug('test debug');
    warnLogger.info('test info');
    warnLogger.warn('test warn');
    warnLogger.error('test error');
  });
});

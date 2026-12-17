import { describe, it, expect } from 'vitest';
import {
  classifyCommandError,
  DEFAULT_INFRA_ERROR_RULES,
  UNAMBIGUOUS_INFRA_ERROR_RULES,
  GENERAL_INFRA_ERROR_RULES,
} from '../../../src/runtime/commands/error-classifier.js';

describe('classifyCommandError', () => {
  it('classifies unambiguous infrastructure errors regardless of command label', () => {
    expect(classifyCommandError('error: blocking waiting for file lock on build directory', { label: 'test' })).toBe('file-lock');
    expect(classifyCommandError('fatal error: out of memory', { label: 'test' })).toBe('oom');
    expect(classifyCommandError('write error: No space left on device', { label: 'build' })).toBe('disk-full');
    expect(classifyCommandError('HTTP/2 GOAWAY received', { label: 'test' })).toBe('network');
  });

  it('excludes general transport/timeout/rate-limit rules for test runs', () => {
    expect(classifyCommandError('test_handle_timeout_error FAILED: timeout', { label: 'test' })).toBeUndefined();
    expect(classifyCommandError('assertion failed: expected 429 Too Many Requests', { label: 'test' })).toBeUndefined();
    expect(classifyCommandError('test_permission_denied failed: EACCES', { label: 'test' })).toBeUndefined();

    // Same outputs are classified for non-test labels
    expect(classifyCommandError('request timed out after 30s', { label: 'build' })).toBe('timeout');
    expect(classifyCommandError('HTTP 429 Too Many Requests', { label: 'install' })).toBe('rate-limit');
    expect(classifyCommandError('EACCES: permission denied', { label: 'build' })).toBe('permission');
  });

  it('classifies killed, timedOut, and cancelled signals', () => {
    expect(classifyCommandError('', { killed: true })).toBe('hung');
    expect(classifyCommandError('', { timedOut: true })).toBe('hung');
    expect(classifyCommandError('', { cancelled: true })).toBe('cancelled');
  });

  it('supports custom rules with includeLabels/excludeLabels and replaceDefaults', () => {
    const customRules = [
      { pattern: /custom-flaky/i, label: 'custom-infra', includeLabels: ['build'] },
      { pattern: /never-for-lint/i, label: 'lint-skip', excludeLabels: ['lint'] },
    ];

    expect(classifyCommandError('custom-flaky failure', { label: 'build', rules: customRules })).toBe('custom-infra');
    expect(classifyCommandError('custom-flaky failure', { label: 'test', rules: customRules })).toBeUndefined();
    expect(classifyCommandError('never-for-lint', { label: 'lint', rules: customRules })).toBeUndefined();
    expect(classifyCommandError('never-for-lint', { label: 'build', rules: customRules })).toBe('lint-skip');

    // replaceDefaults disables built-in rules
    expect(
      classifyCommandError('No space left on device', { rules: customRules, replaceDefaults: true }),
    ).toBeUndefined();
  });

  it('exports non-empty default rule tables', () => {
    expect(DEFAULT_INFRA_ERROR_RULES.length).toBe(
      UNAMBIGUOUS_INFRA_ERROR_RULES.length + GENERAL_INFRA_ERROR_RULES.length,
    );
  });
});

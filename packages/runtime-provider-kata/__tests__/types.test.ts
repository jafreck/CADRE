import { describe, it, expect } from 'vitest';
import { CapabilityMismatchError as FrameworkCapabilityMismatchError } from '@cadre-dev/framework/runtime';
import { CapabilityMismatchError } from '../src/types.js';

describe('CapabilityMismatchError', () => {
  it('re-exports the canonical framework CapabilityMismatchError class', () => {
    expect(CapabilityMismatchError).toBe(FrameworkCapabilityMismatchError);
  });

  it('should be an instance of Error with providerName and mismatchedAttributes', () => {
    const err = new CapabilityMismatchError('kata', ['envAllowlist', 'secrets']);
    expect(err).toBeInstanceOf(Error);
    expect(err).toBeInstanceOf(FrameworkCapabilityMismatchError);
    expect(err.name).toBe('CapabilityMismatchError');
    expect(err.providerName).toBe('kata');
    expect(err.mismatchedAttributes).toEqual(['envAllowlist', 'secrets']);
    expect(err.message).toContain('envAllowlist');
    expect(err.message).toContain('secrets');
  });

  it('should be throwable and catchable', () => {
    expect(() => {
      throw new CapabilityMismatchError('kata', ['secrets']);
    }).toThrow(CapabilityMismatchError);
  });
});

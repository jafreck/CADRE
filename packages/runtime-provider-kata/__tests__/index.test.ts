import { describe, it, expect } from 'vitest';
import * as indexExports from '../src/index.js';

describe('index public exports', () => {
  it('should export KataProvider', () => {
    expect(indexExports.KataProvider).toBeDefined();
    expect(typeof indexExports.KataProvider).toBe('function');
  });

  it('should export createKataProvider', () => {
    expect(indexExports.createKataProvider).toBeDefined();
    expect(typeof indexExports.createKataProvider).toBe('function');
  });

  it('should export CapabilityMismatchError', () => {
    expect(indexExports.CapabilityMismatchError).toBeDefined();
    expect(typeof indexExports.CapabilityMismatchError).toBe('function');
  });

  it('should export a functional KataProvider from the public surface', () => {
    const provider = new indexExports.KataProvider();
    expect(provider.name).toBe('kata');
    expect(typeof provider.capabilities).toBe('function');
    expect(typeof provider.createSession).toBe('function');
  });

  it('should export a functional createKataProvider factory from the public surface', () => {
    const provider = indexExports.createKataProvider();
    expect(provider).toBeInstanceOf(indexExports.KataProvider);
  });

  it('should export a functional CapabilityMismatchError from the public surface', () => {
    const err = new indexExports.CapabilityMismatchError('kata', ['cpu']);
    expect(err).toBeInstanceOf(Error);
    expect(err.providerName).toBe('kata');
    expect(err.mismatchedAttributes).toEqual(['cpu']);
  });

  it('should export NerdctlKataAdapter', () => {
    expect(indexExports.NerdctlKataAdapter).toBeDefined();
    expect(typeof indexExports.NerdctlKataAdapter).toBe('function');
  });

  it('should export StubKataAdapter', () => {
    expect(indexExports.StubKataAdapter).toBeDefined();
    expect(typeof indexExports.StubKataAdapter).toBe('function');
  });

  it('should export DockerKataAdapter', () => {
    expect(indexExports.DockerKataAdapter).toBeDefined();
    expect(typeof indexExports.DockerKataAdapter).toBe('function');
  });
});

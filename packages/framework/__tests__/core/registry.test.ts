import { describe, expect, it, vi } from 'vitest';
import { Registry, normalizeRegistryKey, assertRegistryKey } from '../../src/core/registry.js';

describe('Registry', () => {
  it('normalizes and validates keys', () => {
    expect(normalizeRegistryKey('  Copilot ')).toBe('copilot');
    expect(assertRegistryKey(' Docker ', 'provider')).toBe('docker');
    expect(() => assertRegistryKey('   ', 'provider')).toThrow(/must be a non-empty string/);
  });

  it('registers and resolves instances and factories case-insensitively', () => {
    const reg = new Registry<string, [number]>({ label: 'widget' });
    reg.register('Alpha', 'static-alpha');
    reg.registerFactory('Beta', (n) => `beta-${n}`);

    expect(reg.has('alpha')).toBe(true);
    expect(reg.has('BETA')).toBe(true);
    expect(reg.list()).toEqual(['alpha', 'beta']);
    expect(reg.resolve('ALPHA', 1)).toBe('static-alpha');
    expect(reg.resolve('beta', 42)).toBe('beta-42');
  });

  it('caches zero-arg factory output when cacheInstances is true', () => {
    const factory = vi.fn(() => ({ id: Math.random() }));
    const reg = new Registry<{ id: number }>({ label: 'service', cacheInstances: true });
    reg.registerFactory('svc', factory);

    expect(reg.getRegistrationKind('svc')).toBe('factory');
    const first = reg.resolve('svc');
    const second = reg.resolve('svc');
    expect(first).toBe(second);
    expect(factory).toHaveBeenCalledTimes(1);
    expect(reg.getRegistrationKind('svc')).toBe('instance');
  });

  it('supports registerEntry, registerAll, clone, unregister, and descriptive errors', () => {
    const reg = new Registry<string>({ label: 'plugin' });
    reg.registerAll([
      { name: 'a', instance: 'val-a' },
      { name: 'b', factory: () => 'val-b' },
    ]);

    const cloned = reg.clone();
    cloned.register('c', 'val-c');
    expect(reg.has('c')).toBe(false);
    expect(cloned.has('c')).toBe(true);

    expect(reg.unregister('a')).toBe(true);
    expect(reg.unregister('missing')).toBe(false);
    expect(() => reg.resolve('missing')).toThrow(/Unknown plugin "missing".*Registered plugins: b/);
  });

  it('evicts cached instances on registerFactory and evicts factories on register', () => {
    const reg = new Registry<string>({ cacheInstances: true });
    reg.register('svc', 'eager-v1');
    expect(reg.resolve('svc')).toBe('eager-v1');

    reg.registerFactory('svc', () => 'lazy-v2');
    expect(reg.getRegistrationKind('svc')).toBe('factory');
    expect(reg.resolve('svc')).toBe('lazy-v2');
    expect(reg.getRegistrationKind('svc')).toBe('instance');

    reg.registerFactory('svc', () => 'lazy-v3');
    expect(reg.resolve('svc')).toBe('lazy-v3');

    reg.register('svc', 'eager-v4');
    expect(reg.resolve('svc')).toBe('eager-v4');
  });
});

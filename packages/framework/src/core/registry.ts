/**
 * Generic named registry supporting eager instances and lazy factories.
 *
 * Keys are normalized with `trim().toLowerCase()`. Zero-argument factories
 * can optionally cache their resolved instance (`cacheInstances: true`).
 *
 * @module core/registry
 */

export type RegistryFactory<TInstance, TArgs extends unknown[] = []> = (
  ...args: TArgs
) => TInstance;

export type RegistryRegistration<TInstance, TArgs extends unknown[] = []> =
  | { readonly name: string; readonly instance: TInstance }
  | { readonly name: string; readonly factory: RegistryFactory<TInstance, TArgs> };

export interface RegistryOptions {
  /** Human-readable entity label used in error messages (default: `'entry'`). */
  readonly label?: string;
  /**
   * Cache factory output on first resolve (intended for zero-argument singleton factories).
   * Defaults to `false`.
   */
  readonly cacheInstances?: boolean;
}

export function normalizeRegistryKey(name: string): string {
  return name.trim().toLowerCase();
}

export function assertRegistryKey(name: string, context: string): string {
  const normalized = normalizeRegistryKey(name);
  if (!normalized) {
    throw new Error(`${context} must be a non-empty string.`);
  }
  return normalized;
}

export class Registry<TInstance, TArgs extends unknown[] = []> {
  private readonly instances = new Map<string, TInstance>();
  private readonly factories = new Map<string, RegistryFactory<TInstance, TArgs>>();
  private readonly label: string;
  private readonly cacheInstances: boolean;

  constructor(options: RegistryOptions = {}) {
    this.label = options.label ?? 'entry';
    this.cacheInstances = options.cacheInstances ?? false;
  }

  /** Register a ready-to-use instance under `name`. */
  register(name: string, instance: TInstance): void {
    const key = assertRegistryKey(name, `${this.label} registration name`);
    this.factories.delete(key);
    this.instances.set(key, instance);
  }

  /** Register a factory invoked when resolving `name`. */
  registerFactory(name: string, factory: RegistryFactory<TInstance, TArgs>): void {
    const key = assertRegistryKey(name, `${this.label} registration name`);
    if (typeof factory !== 'function') {
      throw new Error(`Factory for ${this.label} "${key}" must be a function.`);
    }
    this.instances.delete(key);
    this.factories.set(key, factory);
  }

  /** Register a single discriminated instance or factory record. */
  registerEntry(registration: RegistryRegistration<TInstance, TArgs>): void {
    if ('instance' in registration) {
      this.register(registration.name, registration.instance);
    } else {
      this.registerFactory(registration.name, registration.factory);
    }
  }

  /** Batch-register instances and/or factories. */
  registerAll(registrations: readonly RegistryRegistration<TInstance, TArgs>[]): void {
    for (const registration of registrations) {
      this.registerEntry(registration);
    }
  }

  /** Return true if `name` is registered as an instance or factory. */
  has(name: string): boolean {
    const key = assertRegistryKey(name, `${this.label} lookup name`);
    return this.instances.has(key) || this.factories.has(key);
  }

  /** Return all registered names in sorted order. */
  list(): string[] {
    return [...new Set([...this.instances.keys(), ...this.factories.keys()])].sort();
  }

  /** Return whether `name` currently holds an eager/cached instance vs a factory. */
  getRegistrationKind(name: string): 'instance' | 'factory' | undefined {
    const key = normalizeRegistryKey(name);
    if (this.instances.has(key)) return 'instance';
    if (this.factories.has(key)) return 'factory';
    return undefined;
  }

  /** Peek an already-instantiated value without invoking a lazy factory. */
  getInstance(name: string): TInstance | undefined {
    return this.instances.get(normalizeRegistryKey(name));
  }

  /** Remove `name` (both instance and factory). */
  unregister(name: string): boolean {
    const key = assertRegistryKey(name, `${this.label} unregistration name`);
    const removedInstance = this.instances.delete(key);
    const removedFactory = this.factories.delete(key);
    return removedInstance || removedFactory;
  }

  /** Clear all registered instances and factories. */
  clear(): void {
    this.instances.clear();
    this.factories.clear();
  }

  /** Resolve `name`, returning a registered instance or invoking its factory. */
  resolve(name: string, ...args: TArgs): TInstance {
    const key = assertRegistryKey(name, `${this.label} selection`);

    const direct = this.instances.get(key);
    if (direct !== undefined) return direct;

    const factory = this.factories.get(key);
    if (factory) {
      const value = factory(...args);
      if (this.cacheInstances) {
        this.instances.set(key, value);
        this.factories.delete(key);
      }
      return value;
    }

    const available = this.list();
    throw new Error(
      `Unknown ${this.label} "${name}". Registered ${this.label}s: ${available.join(', ') || '(none)'}.`,
    );
  }

  /** Create an independent shallow copy of this registry (useful for scoped testing). */
  clone(): Registry<TInstance, TArgs> {
    const copy = new Registry<TInstance, TArgs>({
      label: this.label,
      cacheInstances: this.cacheInstances,
    });
    for (const [key, instance] of this.instances) {
      copy.instances.set(key, instance);
    }
    for (const [key, factory] of this.factories) {
      copy.factories.set(key, factory);
    }
    return copy;
  }
}

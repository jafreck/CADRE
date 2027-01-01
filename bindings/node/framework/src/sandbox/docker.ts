import {
  native,
  type NativeDockerDriverOptions,
  type NativeDockerResourceLimits,
  type NativeDockerUlimit,
} from '@cadre-dev/native';
import { toSandboxError } from './errors.js';

/** Container `ulimit` resource restriction (`--ulimit <type>=<soft>:<hard>`). */
export interface DockerUlimit {
  readonly type: string;
  readonly soft: number;
  readonly hard: number;
}

/** Optional Docker container resource caps passed to `docker run`. */
export interface DockerResourceLimits {
  readonly cpuShares?: number;
  readonly memoryMb?: number;
  readonly pidsLimit?: number;
  readonly ulimits?: readonly DockerUlimit[];
}

/** Configuration for [`DockerSandboxDriver`]. */
export interface DockerSandboxDriverOptions {
  /** Docker image name (e.g., `"node:26-slim"`). */
  readonly image: string;
  /** Docker CLI binary name or path (defaults to `"docker"`). */
  readonly dockerCommand?: string;
  /** Optional container resource caps. */
  readonly resources?: DockerResourceLimits;
  /** Additional raw arguments inserted into `docker run` before the image name. */
  readonly extraRunArgs?: readonly string[];
  /**
   * Optional explicit container runtime binary for `Sandbox.verify()` probes
   * (e.g., `"sh"`, `"python3"`, `"node"`). When omitted, container auto-fallback
   * (`sh` -> `python3` -> `node`) is used.
   */
  readonly probeRuntime?: string;
}

export function toNativeDockerOptions(opts: DockerSandboxDriverOptions): NativeDockerDriverOptions {
  let resources: NativeDockerResourceLimits | undefined;
  if (opts.resources) {
    const ulimits: NativeDockerUlimit[] | undefined = opts.resources.ulimits?.map((u) => ({
      type: u.type,
      soft: u.soft,
      hard: u.hard,
    }));
    resources = {
      ...(opts.resources.cpuShares !== undefined ? { cpuShares: opts.resources.cpuShares } : {}),
      ...(opts.resources.memoryMb !== undefined ? { memoryMb: opts.resources.memoryMb } : {}),
      ...(opts.resources.pidsLimit !== undefined ? { pidsLimit: opts.resources.pidsLimit } : {}),
      ...(ulimits !== undefined ? { ulimits } : {}),
    };
  }
  return {
    image: opts.image,
    ...(opts.dockerCommand !== undefined ? { dockerCommand: opts.dockerCommand } : {}),
    ...(resources !== undefined ? { resources } : {}),
    ...(opts.extraRunArgs !== undefined ? { extraRunArgs: [...opts.extraRunArgs] } : {}),
    ...(opts.probeRuntime !== undefined ? { probeRuntime: opts.probeRuntime } : {}),
  };
}

/**
 * Docker container confinement driver backed by `cadre-sandbox`'s `docker` feature.
 *
 * Validates options eagerly on construction via Rust `DockerSandboxDriver::new`.
 */
export class DockerSandboxDriver {
  readonly image: string;
  readonly dockerCommand: string;
  readonly resources?: DockerResourceLimits;
  readonly extraRunArgs: readonly string[];
  readonly probeRuntime?: string;
  readonly #nativeOptions: NativeDockerDriverOptions;

  constructor(options: DockerSandboxDriverOptions) {
    const nativeOpts = toNativeDockerOptions(options);
    try {
      native.validateDockerDriverOptions(nativeOpts);
    } catch (err) {
      throw toSandboxError(err);
    }

    this.#nativeOptions = nativeOpts;
    this.image = options.image.trim();
    this.dockerCommand = options.dockerCommand?.trim() || 'docker';
    this.resources = options.resources;
    this.extraRunArgs = Object.freeze([...(options.extraRunArgs ?? [])]);
    this.probeRuntime = options.probeRuntime?.trim() || undefined;
    Object.freeze(this);
  }

  /** Factory helper matching `new DockerSandboxDriver(options)`. */
  static create(options: DockerSandboxDriverOptions): DockerSandboxDriver {
    return new DockerSandboxDriver(options);
  }

  /** Return the validated native driver configuration passed to `NativeSandbox`. */
  toNativeOptions(): NativeDockerDriverOptions {
    return this.#nativeOptions;
  }
}

/** Convenience factory function constructing a [`DockerSandboxDriver`]. */
export function createDockerSandboxDriver(options: DockerSandboxDriverOptions): DockerSandboxDriver {
  return new DockerSandboxDriver(options);
}

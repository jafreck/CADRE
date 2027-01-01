import { native, type NativeToolchainPreset } from '@cadre-dev/native';

/**
 * Composable, explicitly opt-in toolchain preset for confined builds.
 *
 * Presets are **never applied implicitly** by [`Sandbox`]. Callers attach only
 * the presets they need via `SandboxOptions.presets` or `sandbox.derive({ presets })`.
 */
export interface ToolchainPreset {
  readonly name: string;
  readonly extraReadRoots: readonly string[];
  readonly extraPath: readonly string[];
  readonly env: Readonly<Record<string, string>>;
  readonly cargoOfflineRegistry: boolean;
}

function freezePreset(raw: NativeToolchainPreset): ToolchainPreset {
  return Object.freeze({
    name: raw.name,
    extraReadRoots: Object.freeze([...raw.extraReadRoots]),
    extraPath: Object.freeze([...raw.extraPath]),
    env: Object.freeze({ ...raw.env }),
    cargoOfflineRegistry: raw.cargoOfflineRegistry,
  });
}

export function toNativePreset(preset: ToolchainPreset): NativeToolchainPreset {
  return {
    name: preset.name,
    extraReadRoots: [...preset.extraReadRoots],
    extraPath: [...preset.extraPath],
    env: { ...preset.env },
    cargoOfflineRegistry: preset.cargoOfflineRegistry,
  };
}

/** Built-in, opt-in toolchain presets backed by `cadre-sandbox`. */
export const ToolchainPresets = Object.freeze({
  /** Opt-in macOS Xcode / CommandLineTools SDK read roots and `DEVELOPER_DIR` / `SDKROOT`. */
  macosSdk(): ToolchainPreset {
    return freezePreset(native.toolchainPresetMacosSdk());
  },

  /** Opt-in Rust / Cargo toolchain read roots (`~/.cargo/bin`, `~/.rustup`) and offline registry symlinks. */
  rustCargoOffline(): ToolchainPreset {
    return freezePreset(native.toolchainPresetRustCargoOffline());
  },

  /** Opt-in Node.js runtime & prefix read roots discovered from `PATH`. */
  node(): ToolchainPreset {
    return freezePreset(native.toolchainPresetNode());
  },

  /** Merge multiple presets into a single deduplicated preset (later presets override env keys). */
  combine(...presets: readonly ToolchainPreset[]): ToolchainPreset {
    return freezePreset(native.toolchainPresetCombine(presets.map(toNativePreset)));
  },
});

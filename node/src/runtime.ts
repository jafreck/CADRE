import { accessSync, constants, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

function target(): string {
  const { platform, arch } = process;
  if (platform === "linux" && arch === "x64") {
    const { header } = process.report.getReport() as { header: { glibcVersionRuntime?: string } };
    const [major = 0, minor = 0] = (header.glibcVersionRuntime ?? "").split(".").map(Number);
    if (major > 2 || (major === 2 && minor >= 39)) return "linux-x64-gnu";
    throw new Error("Cadre requires glibc 2.39 or newer on Linux x64");
  }
  if (platform === "darwin" && (arch === "arm64" || arch === "x64")) return `darwin-${arch}`;
  if (platform === "win32" && arch === "x64") return "win32-x64";
  throw new Error(`Unsupported Cadre runtime platform: ${platform}-${arch}`);
}

export function resolveRuntime(): string {
  const name = `@cadre-dev/runtime-${target()}`;
  let expected = name;
  try {
    const sdk = JSON.parse(readFileSync(new URL("./package.json", import.meta.url), "utf8"));
    expected = `${name}@${sdk.version}`;
    const manifest = new URL(import.meta.resolve(`${name}/package.json`));
    const runtime = JSON.parse(readFileSync(manifest, "utf8"));
    if (runtime.name !== name || runtime.version !== sdk.version) {
      throw new Error(`Found ${runtime.name}@${runtime.version}`);
    }
    const binary = fileURLToPath(import.meta.resolve(name));
    accessSync(binary, constants.X_OK);
    return binary;
  } catch (cause) {
    throw new Error(`Install ${expected} (include optional dependencies) or pass an absolute runtime path`, { cause });
  }
}

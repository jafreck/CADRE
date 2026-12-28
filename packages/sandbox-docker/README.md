# `@cadre-dev/sandbox-docker`

Docker container `SandboxDriver` plugging directly into `@cadre-dev/framework/sandbox`.

- Maps `NetworkPolicy` (`none` -> `--network none`, `online` -> `--network bridge`).
- Supports `writableRoots` (`:rw`), `explicitReadRoots` (`:ro`), nested `:ro` overlays, and container resource limits (`cpuShares`, `memoryMb`, `pidsLimit`, `ulimits`).
- Forwards environment variables via `-e KEY` without leaking values into host argv, and cleans up containers via `docker rm -f` on timeout or cancellation.

## Install

Requires **Node.js >= 26**, Docker, and `@cadre-dev/framework@^0.24.0`.

```bash
npm install @cadre-dev/framework @cadre-dev/sandbox-docker
```

## Usage

```ts
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { DockerSandboxDriver } from '@cadre-dev/sandbox-docker';

const sandbox = new Sandbox({
  scratchBaseDir: '.cadre/scratch',
  driver: new DockerSandboxDriver({
    image: 'node:26-slim',
    resources: { memoryMb: 2048, pidsLimit: 256 },
  }),
});

await sandbox.verify();
```

See the [CADRE README](https://github.com/jafreck/CADRE/blob/main/README.md) and [docs/architecture.md](https://github.com/jafreck/CADRE/blob/main/docs/architecture.md) for full documentation.

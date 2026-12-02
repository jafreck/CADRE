import { CliKataAdapter, type CliKataAdapterOptions } from './cli-kata-adapter.js';

export type DockerKataAdapterOptions = CliKataAdapterOptions;

export class DockerKataAdapter extends CliKataAdapter {
  constructor(opts: DockerKataAdapterOptions) {
    super('docker', opts);
  }
}

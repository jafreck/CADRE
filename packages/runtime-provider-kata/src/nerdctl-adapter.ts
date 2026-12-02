import { CliKataAdapter, type CliKataAdapterOptions } from './cli-kata-adapter.js';

export type NerdctlKataAdapterOptions = CliKataAdapterOptions;

export class NerdctlKataAdapter extends CliKataAdapter {
  constructor(opts: NerdctlKataAdapterOptions) {
    super('nerdctl', opts);
  }
}

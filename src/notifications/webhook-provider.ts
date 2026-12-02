import type { NotificationEvent, NotificationProvider } from './types.js';

interface WebhookConfig {
  url: string;
  events?: string[];
}

export class WebhookProvider implements NotificationProvider {
  private readonly config: WebhookConfig;

  constructor(config: WebhookConfig) {
    this.config = config;
  }

  async notify(event: NotificationEvent): Promise<void> {
    if (this.config.events && !this.config.events.includes(event.type)) {
      return;
    }

    const url = this.config.url.replace(/\$\{([^}]+)\}/g, (_, name) => process.env[name] ?? '');

    const response = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(event),
    });
    if (!response.ok) {
      throw new Error(`WebhookProvider: HTTP ${response.status} from ${url}`);
    }
  }
}

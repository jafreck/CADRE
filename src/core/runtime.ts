import { join } from 'node:path';
import type { RuntimeConfig } from '../config/loader.js';
import type { FleetResult } from './fleet/fleet-orchestrator.js';
import type { PlatformProvider } from '../platform/provider.js';
import { createPlatformProvider } from '../platform/factory.js';
import { Logger } from '@cadre-dev/framework/core';
import { NotificationManager } from '../notifications/index.js';
import { StatusService } from './services/status-service.js';
import { ResetService } from './services/reset-service.js';
import { ReportService } from './services/report-service.js';
import { WorktreeLifecycleService } from './services/worktree-lifecycle-service.js';
import { RunCoordinator } from './run-coordinator.js';

/**
 * Top-level CadreRuntime — single entry point for CLI and programmatic use.
 * Lazily instantiates only the services required for each operation.
 */
export class CadreRuntime {
  private logger?: Logger;
  private provider?: PlatformProvider;
  private notifications?: NotificationManager;
  private statusService?: StatusService;
  private resetService?: ResetService;
  private reportService?: ReportService;
  private worktreeLifecycleService?: WorktreeLifecycleService;
  private runCoordinator?: RunCoordinator;

  constructor(private readonly config: RuntimeConfig) {}

  private getLogger(): Logger {
    return (this.logger ??= new Logger({
      source: 'fleet',
      logDir: join(this.config.stateDir, 'logs'),
      level: 'info',
      console: true,
    }));
  }

  private getProvider(): PlatformProvider {
    return (this.provider ??= createPlatformProvider(this.config, this.getLogger()));
  }

  private getNotifications(): NotificationManager {
    return (this.notifications ??= new NotificationManager(this.config.notifications, this.config.stateDir));
  }

  private getStatusService(): StatusService {
    return (this.statusService ??= new StatusService(this.config, this.getLogger()));
  }

  private getResetService(): ResetService {
    return (this.resetService ??= new ResetService(this.config, this.getLogger()));
  }

  private getReportService(): ReportService {
    return (this.reportService ??= new ReportService(this.config, this.getLogger()));
  }

  private getWorktreeLifecycleService(): WorktreeLifecycleService {
    return (this.worktreeLifecycleService ??= new WorktreeLifecycleService(
      this.config,
      this.getLogger(),
      this.getProvider(),
    ));
  }

  private getRunCoordinator(): RunCoordinator {
    return (this.runCoordinator ??= new RunCoordinator(
      this.config,
      this.getLogger(),
      this.getProvider(),
      this.getNotifications(),
    ));
  }

  async validate(): Promise<boolean> {
    return this.getRunCoordinator().validate();
  }

  async run(): Promise<FleetResult> {
    return this.getRunCoordinator().run();
  }

  async status(issueNumber?: number): Promise<void> {
    return this.getStatusService().status(issueNumber);
  }

  async reset(issueNumber?: number, fromPhase?: number): Promise<void> {
    return this.getResetService().reset(issueNumber, fromPhase);
  }

  async report(options: { format?: 'json'; history?: boolean } = {}): Promise<void> {
    return this.getReportService().report(options);
  }

  async listWorktrees(): Promise<void> {
    return this.getWorktreeLifecycleService().listWorktrees();
  }

  async pruneWorktrees(): Promise<void> {
    return this.getWorktreeLifecycleService().pruneWorktrees();
  }

  emptyResult(): FleetResult {
    return {
      success: true,
      issues: [],
      prsCreated: [],
      failedIssues: [],
      codeDoneNoPR: [],
      totalDuration: 0,
      tokenUsage: { total: 0, byWorkItem: {}, byAgent: {}, byPhase: {}, recordCount: 0 },
      prCompletion: {
        queued: 0,
        failed: 0,
        failures: [],
      },
    };
  }
}

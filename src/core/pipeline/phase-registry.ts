/**
 * Phase definitions and ordering for CADRE's per-issue pipeline.
 */

import type { PhaseContext, PhaseExecutor } from './phase-executor.js';
import {
  AnalysisToPlanningGate,
  ImplementationToIntegrationGate,
  IntegrationToPRGate,
  PlanningToImplementationGate,
  type PhaseGate,
} from './phase-gate.js';
import { AnalysisPhaseExecutor } from '../../executors/analysis-phase-executor.js';
import { PlanningPhaseExecutor } from '../../executors/planning-phase-executor.js';
import { ImplementationPhaseExecutor } from '../../executors/implementation-phase-executor.js';
import { IntegrationPhaseExecutor } from '../../executors/integration-phase-executor.js';
import { PRCompositionPhaseExecutor } from '../../executors/pr-composition-phase-executor.js';

export interface PhaseDefinition {
  /** Phase number (1-based). */
  id: number;
  /** Human-readable phase name. */
  name: string;
  /** Whether failure in this phase should abort the issue pipeline. */
  critical: boolean;
  /** Commit type for per-phase commits (e.g. 'chore', 'feat', 'fix'). */
  commitType?: string;
  /** Commit message template. Use `{issueNumber}` as a placeholder. */
  commitMessage?: string;
}

/** A single entry in the pipeline manifest, capturing all phase metadata. */
export interface PhaseManifestEntry<TContext = PhaseContext> {
  /** Phase number (1-based). */
  id: number;
  /** Human-readable phase name. */
  name: string;
  /** Factory that creates the phase executor. */
  executorFactory: () => PhaseExecutor<TContext>;
  /** Gate instance for post-phase validation, or null if no gate. */
  gate: PhaseGate | null;
  /** Whether failure in this phase should abort the issue pipeline. */
  critical: boolean;
  /** Commit type for per-phase commits (e.g. 'chore', 'feat', 'fix'). */
  commitType?: string;
  /** Commit message template. Use `{issueNumber}` as a placeholder. */
  commitMessage?: string;
  /** Whether this phase is included in the review-response pipeline. */
  includeInReviewResponse: boolean;
}

/** Single source of truth for all pipeline phase metadata. */
export const PHASE_MANIFEST: readonly PhaseManifestEntry<PhaseContext>[] = [
  {
    id: 1,
    name: 'Analysis & Scouting',
    executorFactory: () => new AnalysisPhaseExecutor(),
    gate: new AnalysisToPlanningGate(),
    critical: true,
    commitType: 'chore',
    commitMessage: 'analyze issue #{issueNumber}',
    includeInReviewResponse: false,
  },
  {
    id: 2,
    name: 'Planning',
    executorFactory: () => new PlanningPhaseExecutor(),
    gate: new PlanningToImplementationGate(),
    critical: true,
    commitType: 'chore',
    commitMessage: 'plan implementation for #{issueNumber}',
    includeInReviewResponse: false,
  },
  {
    id: 3,
    name: 'Implementation',
    executorFactory: () => new ImplementationPhaseExecutor(),
    gate: new ImplementationToIntegrationGate(),
    critical: true,
    commitType: 'feat',
    commitMessage: 'implement changes for #{issueNumber}',
    includeInReviewResponse: true,
  },
  {
    id: 4,
    name: 'Integration Verification',
    executorFactory: () => new IntegrationPhaseExecutor(),
    gate: new IntegrationToPRGate(),
    critical: true,
    commitType: 'fix',
    commitMessage: 'address integration issues',
    includeInReviewResponse: true,
  },
  {
    id: 5,
    name: 'PR Composition',
    executorFactory: () => new PRCompositionPhaseExecutor(),
    gate: null,
    critical: true,
    commitType: 'chore',
    commitMessage: 'compose PR for #{issueNumber}',
    includeInReviewResponse: true,
  },
];

/**
 * Get a subset of phase definitions by ID, returned in phase-ID order.
 */
export function getPhaseSubset(
  ids: number[],
  phases: readonly PhaseDefinition[] = PHASE_MANIFEST,
): PhaseDefinition[] {
  return phases.filter((p) => ids.includes(p.id));
}

/**
 * Get a phase definition by ID.
 */
export function getPhase(
  phaseId: number,
  phases: readonly PhaseDefinition[] = PHASE_MANIFEST,
): PhaseDefinition | undefined {
  return phases.find((p) => p.id === phaseId);
}

/**
 * Get the total number of phases in the pipeline.
 */
export function getPhaseCount(phases: readonly PhaseDefinition[] = PHASE_MANIFEST): number {
  return phases.length;
}

/**
 * Check if a phase is the last one.
 */
export function isLastPhase(
  phaseId: number,
  phases: readonly PhaseDefinition[] = PHASE_MANIFEST,
): boolean {
  return phaseId === phases[phases.length - 1].id;
}

/**
 * Build a gate map from a manifest (defaults to PHASE_MANIFEST), keyed by phase ID.
 */
export function buildGateMap<TContext = PhaseContext>(
  manifest: readonly PhaseManifestEntry<TContext>[] = PHASE_MANIFEST as unknown as readonly PhaseManifestEntry<TContext>[],
): Record<number, PhaseGate> {
  const map: Record<number, PhaseGate> = {};
  for (const entry of manifest) {
    if (entry.gate !== null) {
      map[entry.id] = entry.gate;
    }
  }
  return map;
}

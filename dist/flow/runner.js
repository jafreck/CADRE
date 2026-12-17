import pLimit from 'p-limit';
import { FlowCycleError, FlowExecutionError, FlowLoopExhaustionError, FlowTimeoutError, } from './types.js';
export class FlowRunner {
    defaults;
    constructor(defaults = {}) {
        this.defaults = defaults;
    }
    async run(flow, context, options = {}) {
        const merged = {
            concurrency: options.concurrency ?? this.defaults.concurrency ?? Number.POSITIVE_INFINITY,
            continueOnError: options.continueOnError ?? this.defaults.continueOnError ?? false,
            concurrentNodes: options.concurrentNodes ?? this.defaults.concurrentNodes ?? false,
            serializeContext: options.serializeContext ?? this.defaults.serializeContext ?? false,
            checkpoint: options.checkpoint ?? this.defaults.checkpoint,
            hooks: options.hooks ?? this.defaults.hooks,
            timeoutMs: options.timeoutMs ?? this.defaults.timeoutMs,
            signal: options.signal ?? this.defaults.signal,
            executionPathPrefix: options.executionPathPrefix ?? this.defaults.executionPathPrefix,
            readyNodeComparator: options.readyNodeComparator ?? this.defaults.readyNodeComparator,
            workerPool: options.workerPool ?? this.defaults.workerPool,
        };
        const externalSignal = merged.signal;
        const controller = new AbortController();
        merged.signal = controller.signal;
        // Validate all dependsOn references point to real node IDs
        this.validateDependsOnRefs(flow);
        const startedAt = new Date().toISOString();
        const state = {
            flow,
            checkpointId: [...(merged.executionPathPrefix ?? []), flow.id].join('/'),
            executionRoot: [...(merged.executionPathPrefix ?? []), flow.id],
            context,
            outputs: {},
            outputOwners: new Map(),
            executionOutputs: {},
            executionOutputOrder: new Map(),
            nextOutputOrder: 0,
            completedExecutionIds: new Set(),
            failedExecutionIds: new Set(),
            hadError: false,
            startedAt,
            aborted: false,
            controller,
            checkpointWriteTail: Promise.resolve(),
            options: merged,
        };
        await this.loadCheckpoint(state);
        // Wire up external abort signal
        let removeExternalAbortListener;
        if (externalSignal) {
            if (externalSignal.aborted) {
                state.aborted = true;
                state.abortReason = 'cancelled';
                controller.abort(externalSignal.reason);
            }
            else {
                const onAbort = () => {
                    if (controller.signal.aborted || state.terminalError)
                        return;
                    state.aborted = true;
                    state.abortReason = 'cancelled';
                    controller.abort(externalSignal.reason);
                };
                externalSignal.addEventListener('abort', onAbort, { once: true });
                removeExternalAbortListener = () => externalSignal.removeEventListener('abort', onAbort);
            }
        }
        // Flow-level timeout
        let timeoutHandle;
        if (merged.timeoutMs && merged.timeoutMs > 0) {
            timeoutHandle = setTimeout(() => {
                if (controller.signal.aborted || state.terminalError)
                    return;
                state.aborted = true;
                state.abortReason = 'timed-out';
                controller.abort(new Error(`Flow '${flow.id}' timed out after ${merged.timeoutMs}ms`));
            }, merged.timeoutMs);
        }
        let cancellationBoundaryClosed = false;
        const closeCancellationBoundary = () => {
            if (cancellationBoundaryClosed)
                return;
            cancellationBoundaryClosed = true;
            if (timeoutHandle)
                clearTimeout(timeoutHandle);
            timeoutHandle = undefined;
            removeExternalAbortListener?.();
            removeExternalAbortListener = undefined;
        };
        try {
            await this.executeNodeList(state, flow.nodes, state.executionRoot, controller.signal, error => { state.terminalError ??= error; });
            closeCancellationBoundary();
            const finishedAt = new Date().toISOString();
            const status = state.terminalError
                ? 'failed'
                : state.aborted
                    ? (state.abortReason ?? 'cancelled')
                    : state.hadError ? 'failed' : 'completed';
            await this.persistCheckpoint(state, status, state.lastError?.message);
            return {
                flowId: flow.id,
                status,
                outputs: { ...state.outputs },
                executionOutputs: { ...state.executionOutputs },
                context: state.context,
                startedAt: state.startedAt,
                finishedAt,
                completedExecutionIds: [...state.completedExecutionIds],
                error: state.lastError,
            };
        }
        catch (error) {
            closeCancellationBoundary();
            const wrapped = state.terminalError ?? this.wrapError(flow.id, 'flow', state.checkpointId, error);
            const status = state.terminalError
                ? 'failed'
                : state.aborted
                    ? (state.abortReason ?? 'cancelled')
                    : 'failed';
            await this.persistCheckpoint(state, status, wrapped.message);
            if (!merged.continueOnError && (state.terminalError || !state.aborted)) {
                throw wrapped;
            }
            return {
                flowId: flow.id,
                status,
                outputs: { ...state.outputs },
                executionOutputs: { ...state.executionOutputs },
                context: state.context,
                startedAt: state.startedAt,
                finishedAt: new Date().toISOString(),
                completedExecutionIds: [...state.completedExecutionIds],
                error: wrapped,
            };
        }
        finally {
            closeCancellationBoundary();
        }
    }
    async loadCheckpoint(state) {
        if (!state.options.checkpoint)
            return;
        const snapshot = await state.options.checkpoint.load(state.checkpointId);
        if (!snapshot)
            return;
        state.outputs = { ...snapshot.outputs };
        state.executionOutputs = { ...snapshot.executionOutputs };
        for (const executionId of snapshot.completedExecutionIds) {
            state.completedExecutionIds.add(executionId);
            state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
            const nodeId = executionId.split('/').at(-1);
            if (nodeId && Object.prototype.hasOwnProperty.call(snapshot.outputs, nodeId)) {
                state.outputOwners.set(nodeId, executionId);
            }
        }
        // Restore consumer-owned metadata from checkpoint if present
        if (snapshot.metadata !== undefined) {
            state.checkpointMetadata = { ...snapshot.metadata };
        }
        // Restore context from checkpoint only when serializeContext is enabled
        if (state.options.serializeContext && snapshot.context !== undefined) {
            state.context = snapshot.context;
        }
    }
    async persistCheckpoint(state, status, error) {
        if (!state.options.checkpoint)
            return;
        const snapshot = {
            flowId: state.checkpointId,
            status,
            startedAt: state.startedAt,
            updatedAt: new Date().toISOString(),
            completedExecutionIds: [...state.completedExecutionIds],
            outputs: { ...state.outputs },
            executionOutputs: { ...state.executionOutputs },
            ...(state.checkpointMetadata !== undefined ? { metadata: { ...state.checkpointMetadata } } : {}),
            ...(state.options.serializeContext ? { context: state.context } : {}),
            error,
        };
        const write = state.checkpointWriteTail.then(() => state.options.checkpoint.save(snapshot));
        state.checkpointWriteTail = write.catch(() => undefined);
        await write;
    }
    buildExecutionContext(state, executionPath, executionId = executionPath.join('/'), attempt = 1, signal = state.options.signal, startedAt = new Date().toISOString()) {
        return {
            flowId: state.flow.id,
            executionId,
            executionPath,
            attempt,
            startedAt,
            signal,
            context: state.context,
            outputs: state.outputs,
            executionOutputs: state.executionOutputs,
            getStepOutput: (stepId) => state.outputs[stepId],
            getExecutionOutput: (executionId) => state.executionOutputs[executionId],
            getCheckpointMetadata: (key) => state.checkpointMetadata?.[key],
            setCheckpointMetadata: (key, value) => {
                state.checkpointMetadata = { ...(state.checkpointMetadata ?? {}), [key]: value };
            },
            flushCheckpoint: () => state.checkpointUnavailableReason
                ? Promise.reject(new Error(state.checkpointUnavailableReason))
                : this.persistCheckpoint(state, 'running'),
            getWorkerPool: () => state.options.workerPool,
        };
    }
    orderReadyNodes(state, nodes) {
        const custom = state.options.readyNodeComparator;
        if (!custom && !nodes.some((node) => node.priority !== undefined))
            return nodes;
        return nodes.sort((a, b) => {
            if (custom)
                return custom(a, b, state.context);
            const aPriority = a.priority ?? Number.POSITIVE_INFINITY;
            const bPriority = b.priority ?? Number.POSITIVE_INFINITY;
            return aPriority === bPriority ? 0 : aPriority < bPriority ? -1 : 1;
        });
    }
    async executeNodeList(state, nodes, executionPath, signal = state.options.signal, onFatal, continueOnError = state.options.continueOnError) {
        if (state.options.concurrentNodes) {
            return this.executeNodeListConcurrent(state, nodes, executionPath, signal, onFatal, continueOnError);
        }
        return this.executeNodeListSequential(state, nodes, executionPath, signal, onFatal, continueOnError);
    }
    // ── Sequential path (default — preserves declaration-order execution) ─────
    async executeNodeListSequential(state, nodes, executionPath, signal, onFatal, continueOnError = state.options.continueOnError) {
        this.validateNodeIds(nodes, executionPath.join('/'));
        const pending = [...nodes];
        const localResolved = new Set();
        const localFailed = new Set();
        const localOutputs = {};
        while (pending.length > 0) {
            // Check for abort
            if (signal.aborted)
                break;
            const ready = this.orderReadyNodes(state, pending.filter((node) => (node.dependsOn ?? []).every((dependency) => localResolved.has(dependency))));
            if (ready.length === 0) {
                const unresolved = pending.map((node) => node.id).join(', ');
                throw new FlowCycleError(`No executable nodes remain in scope ${executionPath.join('/')} (pending: ${unresolved})`);
            }
            const ordered = state.options.readyNodeComparator || ready.some((node) => node.priority !== undefined)
                ? ready.slice(0, 1)
                : ready;
            for (const node of ordered) {
                if (signal.aborted)
                    break;
                const executionId = `${executionPath.join('/')}/${node.id}`;
                // ── Upstream failure propagation ───────────────────────────────
                const failedDeps = (node.dependsOn ?? []).filter((d) => localFailed.has(d));
                if (failedDeps.length > 0) {
                    const now = new Date().toISOString();
                    if (state.options.hooks?.onUpstreamFailure) {
                        const output = await state.options.hooks.onUpstreamFailure(node.id, node, failedDeps);
                        localOutputs[node.id] = output;
                        state.outputs[node.id] = output;
                        state.outputOwners.set(node.id, executionId);
                    }
                    state.hadError = true;
                    localResolved.add(node.id);
                    localFailed.add(node.id);
                    state.failedExecutionIds.add(executionId);
                    await this.emitLifecycle(state, {
                        type: 'node-upstream-failed', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: [...executionPath, node.id], attempt: 0,
                        startedAt: now, finishedAt: now, durationMs: 0,
                        reason: 'upstream-failure', failedDependencies: failedDeps,
                    });
                    await this.persistCheckpoint(state, 'failed');
                    const index = pending.findIndex((candidate) => candidate.id === node.id);
                    pending.splice(index, 1);
                    continue;
                }
                if (state.completedExecutionIds.has(executionId)) {
                    await state.options.hooks?.onNodeSkip?.(node.id, node);
                    const now = new Date().toISOString();
                    await this.emitLifecycle(state, {
                        type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: [...executionPath, node.id], attempt: 0,
                        startedAt: now, finishedAt: now, durationMs: 0, reason: 'checkpoint',
                    });
                    localResolved.add(node.id);
                    localOutputs[node.id] = state.executionOutputs[executionId];
                    const index = pending.findIndex((candidate) => candidate.id === node.id);
                    pending.splice(index, 1);
                    continue;
                }
                let completedOutcome;
                try {
                    const outcome = await this.executeNodeWithRetry(state, node, [...executionPath, node.id], executionId, signal, continueOnError ? undefined : onFatal);
                    completedOutcome = outcome;
                    const output = outcome.output;
                    await state.options.hooks?.onNodeComplete?.(node.id, node, output);
                    const finishedAt = new Date().toISOString();
                    await this.emitLifecycle(state, {
                        type: 'node-complete', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: [...executionPath, node.id],
                        attempt: outcome.attempt, startedAt: outcome.startedAt, finishedAt,
                        durationMs: Date.parse(finishedAt) - Date.parse(outcome.startedAt), output,
                    });
                    state.outputs[node.id] = output;
                    state.outputOwners.set(node.id, executionId);
                    state.executionOutputs[executionId] = output;
                    state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
                    state.completedExecutionIds.add(executionId);
                    localOutputs[node.id] = output;
                    localResolved.add(node.id);
                    await this.persistCheckpoint(state, 'completed');
                }
                catch (error) {
                    const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
                    if (signal.aborted) {
                        state.lastError = wrapped;
                        throw wrapped;
                    }
                    state.hadError = true;
                    state.lastError = wrapped;
                    if (completedOutcome) {
                        const finishedAt = new Date().toISOString();
                        try {
                            await this.emitLifecycle(state, {
                                type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
                                executionId, executionPath: [...executionPath, node.id],
                                attempt: completedOutcome.attempt, startedAt: completedOutcome.startedAt,
                                finishedAt,
                                durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
                                error: wrapped, willRetry: false,
                            });
                        }
                        catch { /* preserve the original completion-hook failure */ }
                    }
                    localResolved.add(node.id);
                    localFailed.add(node.id);
                    state.failedExecutionIds.add(executionId);
                    if (!continueOnError) {
                        state.terminalError ??= wrapped;
                        onFatal?.(wrapped);
                        throw wrapped;
                    }
                    await this.persistCheckpoint(state, 'failed', wrapped.message);
                }
                const index = pending.findIndex((candidate) => candidate.id === node.id);
                pending.splice(index, 1);
            }
        }
        return localOutputs;
    }
    // ── Concurrent path (event-driven, fine-grained dep scheduling) ───────────
    async executeNodeListConcurrent(state, nodes, executionPath, signal, onFatal, continueOnError = state.options.continueOnError) {
        this.validateNodeIds(nodes, executionPath.join('/'));
        const nodeMap = new Map(nodes.map((n) => [n.id, n]));
        const localResolved = new Set();
        const localFailed = new Set();
        const localOutputs = {};
        const scheduled = new Set();
        const active = new Set();
        const scope = this.createLinkedController(signal);
        const concurrency = Number.isFinite(state.options.concurrency)
            ? Math.max(1, Math.floor(state.options.concurrency))
            : Math.max(1, nodes.length);
        let firstFatalError;
        const selectFatal = (error) => {
            if (firstFatalError)
                return;
            firstFatalError = error;
            onFatal?.(error);
            scope.controller.abort(error);
        };
        const processNode = async (node) => {
            if (scope.controller.signal.aborted)
                return;
            const executionId = `${executionPath.join('/')}/${node.id}`;
            const nodePath = [...executionPath, node.id];
            try {
                const failedDeps = (node.dependsOn ?? []).filter(dependency => localFailed.has(dependency));
                if (failedDeps.length > 0) {
                    const now = new Date().toISOString();
                    const output = await state.options.hooks?.onUpstreamFailure?.(node.id, node, failedDeps);
                    if (output !== undefined) {
                        localOutputs[node.id] = output;
                        state.outputs[node.id] = output;
                        state.outputOwners.set(node.id, executionId);
                    }
                    state.hadError = true;
                    localResolved.add(node.id);
                    localFailed.add(node.id);
                    state.failedExecutionIds.add(executionId);
                    await this.emitLifecycle(state, {
                        type: 'node-upstream-failed', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: nodePath, attempt: 0,
                        startedAt: now, finishedAt: now, durationMs: 0,
                        reason: 'upstream-failure', failedDependencies: failedDeps,
                    });
                    await this.persistCheckpoint(state, 'failed');
                    return;
                }
                if (state.completedExecutionIds.has(executionId)) {
                    await state.options.hooks?.onNodeSkip?.(node.id, node);
                    const now = new Date().toISOString();
                    await this.emitLifecycle(state, {
                        type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: nodePath, attempt: 0,
                        startedAt: now, finishedAt: now, durationMs: 0, reason: 'checkpoint',
                    });
                    localResolved.add(node.id);
                    localOutputs[node.id] = state.executionOutputs[executionId];
                    return;
                }
                let completedOutcome;
                try {
                    const outcome = await this.executeNodeWithRetry(state, node, nodePath, executionId, scope.controller.signal, continueOnError ? undefined : selectFatal);
                    completedOutcome = outcome;
                    if (scope.controller.signal.aborted)
                        return;
                    const output = outcome.output;
                    await state.options.hooks?.onNodeComplete?.(node.id, node, output);
                    const finishedAt = new Date().toISOString();
                    await this.emitLifecycle(state, {
                        type: 'node-complete', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath: nodePath, attempt: outcome.attempt,
                        startedAt: outcome.startedAt, finishedAt,
                        durationMs: Date.parse(finishedAt) - Date.parse(outcome.startedAt), output,
                    });
                    state.outputs[node.id] = output;
                    state.outputOwners.set(node.id, executionId);
                    state.executionOutputs[executionId] = output;
                    state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
                    state.completedExecutionIds.add(executionId);
                    localOutputs[node.id] = output;
                    localResolved.add(node.id);
                    await this.persistCheckpoint(state, 'completed');
                }
                catch (error) {
                    const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
                    if (signal.aborted || (scope.controller.signal.aborted && firstFatalError))
                        return;
                    state.hadError = true;
                    state.lastError = wrapped;
                    if (completedOutcome) {
                        const finishedAt = new Date().toISOString();
                        try {
                            await this.emitLifecycle(state, {
                                type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
                                executionId, executionPath: nodePath,
                                attempt: completedOutcome.attempt, startedAt: completedOutcome.startedAt,
                                finishedAt,
                                durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
                                error: wrapped, willRetry: false,
                            });
                        }
                        catch { /* preserve the original completion-hook failure */ }
                    }
                    localResolved.add(node.id);
                    localFailed.add(node.id);
                    state.failedExecutionIds.add(executionId);
                    if (!continueOnError) {
                        selectFatal(wrapped);
                        return;
                    }
                    await this.persistCheckpoint(state, 'failed', wrapped.message);
                }
            }
            catch (error) {
                if (signal.aborted || (scope.controller.signal.aborted && firstFatalError))
                    return;
                const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
                state.hadError = true;
                state.lastError = wrapped;
                localResolved.add(node.id);
                localFailed.add(node.id);
                state.failedExecutionIds.add(executionId);
                selectFatal(wrapped);
            }
        };
        try {
            while (localResolved.size < nodeMap.size && !scope.controller.signal.aborted) {
                const ready = this.orderReadyNodes(state, [...nodeMap.values()].filter(node => !localResolved.has(node.id) &&
                    !scheduled.has(node.id) &&
                    (node.dependsOn ?? []).every(dependency => localResolved.has(dependency))));
                while (active.size < concurrency && ready.length > 0 && !scope.controller.signal.aborted) {
                    const node = ready.shift();
                    scheduled.add(node.id);
                    let job;
                    job = processNode(node).finally(() => active.delete(job));
                    active.add(job);
                }
                if (active.size === 0) {
                    if (scope.controller.signal.aborted)
                        break;
                    const unresolved = [...nodeMap.keys()].filter(id => !localResolved.has(id)).join(', ');
                    throw new FlowCycleError(`No executable nodes remain in scope ${executionPath.join('/')} (pending: ${unresolved})`);
                }
                await Promise.race(active);
            }
            await Promise.allSettled(active);
            if (firstFatalError) {
                await this.persistCheckpoint(state, 'failed', firstFatalError.message);
                throw firstFatalError;
            }
            return localOutputs;
        }
        finally {
            scope.unlink();
        }
    }
    // ── Per-node retry + timeout wrapper ───────────────────────────────────────
    async executeNodeWithRetry(state, node, executionPath, executionId, signal, onFatal) {
        const maxAttempts = (node.retry?.maxAttempts ?? 0) + 1;
        const backoff = node.retry?.backoff ?? 'fixed';
        const baseDelay = node.retry?.delayMs ?? 1000;
        let lastError;
        for (let attemptIndex = 0; attemptIndex < maxAttempts; attemptIndex++) {
            const attempt = attemptIndex + 1;
            const retryState = this.captureRetryState(state);
            const attemptFatalHandler = attemptIndex === maxAttempts - 1 ? onFatal : undefined;
            if (signal.aborted) {
                throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
            }
            const startedAt = new Date().toISOString();
            try {
                await state.options.hooks?.onNodeStart?.(node.id, node);
                await this.emitLifecycle(state, {
                    type: 'node-start', flowId: state.flow.id, nodeId: node.id, node,
                    executionId, executionPath, attempt, startedAt,
                });
                if (signal.aborted) {
                    throw new FlowExecutionError(`Flow aborted (${state.abortReason ?? 'cancelled'})`, state.flow.id, node.id, executionId, signal.reason);
                }
                const output = await this.executeNodeWithTimeout(state, node, executionPath, executionId, attempt, signal, startedAt, attemptFatalHandler);
                if (signal.aborted)
                    throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
                return { output, attempt, startedAt };
            }
            catch (error) {
                lastError = error;
                const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
                const finishedAt = new Date().toISOString();
                if (signal.aborted) {
                    await this.emitLifecycle(state, {
                        type: 'node-cancelled', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath, attempt, startedAt, finishedAt,
                        durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
                        error: wrapped,
                        reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
                    });
                    throw wrapped;
                }
                const willRetry = attemptIndex < maxAttempts - 1;
                if (!willRetry)
                    onFatal?.(wrapped);
                await this.emitLifecycle(state, {
                    type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
                    executionId, executionPath, attempt, startedAt, finishedAt,
                    durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
                    error: wrapped, willRetry,
                    ...(wrapped instanceof FlowTimeoutError ? { reason: 'timed-out' } : {}),
                });
                if (willRetry) {
                    this.restoreRetryState(state, retryState, executionId);
                    await this.persistCheckpoint(state, 'running');
                    const delay = backoff === 'exponential'
                        ? baseDelay * Math.pow(2, attemptIndex)
                        : backoff === 'linear'
                            ? baseDelay * attempt
                            : baseDelay;
                    try {
                        await this.waitForDelay(delay, signal);
                    }
                    catch (backoffError) {
                        if (signal.aborted) {
                            const cancellation = this.wrapError(state.flow.id, node.id, executionId, backoffError);
                            const cancelledAt = new Date().toISOString();
                            await this.emitLifecycle(state, {
                                type: 'node-cancelled', flowId: state.flow.id, nodeId: node.id, node,
                                executionId, executionPath, attempt, startedAt, finishedAt: cancelledAt,
                                durationMs: Date.parse(cancelledAt) - Date.parse(startedAt),
                                error: cancellation,
                                reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
                            });
                            throw cancellation;
                        }
                        throw backoffError;
                    }
                }
            }
        }
        throw lastError;
    }
    async executeNodeWithTimeout(state, node, executionPath, executionId, attempt, signal, startedAt, onFatal) {
        if (!node.timeoutMs || node.timeoutMs <= 0) {
            return this.executeNode(state, node, executionPath, executionId, attempt, signal, startedAt, onFatal);
        }
        const controller = new AbortController();
        const onParentAbort = () => controller.abort(signal.reason);
        if (signal.aborted)
            controller.abort(signal.reason);
        else
            signal.addEventListener('abort', onParentAbort, { once: true });
        let timedOut = false;
        const timer = setTimeout(() => {
            if (controller.signal.aborted)
                return;
            timedOut = true;
            controller.abort(new Error(`Node '${node.id}' timed out after ${node.timeoutMs}ms`));
        }, node.timeoutMs);
        try {
            const output = await this.executeNode(state, node, executionPath, executionId, attempt, controller.signal, startedAt, onFatal);
            if (timedOut) {
                throw new FlowTimeoutError(`Node '${node.id}' timed out after ${node.timeoutMs}ms`, state.flow.id, node.id, executionId);
            }
            return output;
        }
        catch (error) {
            if (timedOut) {
                throw new FlowTimeoutError(`Node '${node.id}' timed out after ${node.timeoutMs}ms`, state.flow.id, node.id, executionId, error);
            }
            throw error;
        }
        finally {
            clearTimeout(timer);
            signal.removeEventListener('abort', onParentAbort);
        }
    }
    async executeNode(state, node, executionPath, executionId, attempt, signal, startedAt, onFatal) {
        const context = this.buildExecutionContext(state, executionPath, executionId, attempt, signal, startedAt);
        switch (node.kind) {
            case 'step': {
                return await node.run(context);
            }
            case 'gate': {
                const passed = await node.evaluate(context);
                if (!passed) {
                    throw new Error(`Gate ${node.id} failed`);
                }
                return { passed: true };
            }
            case 'conditional': {
                const matches = await node.when(context);
                const branch = matches ? node.then : (node.else ?? []);
                const branchKey = matches ? 'then' : 'else';
                const branchOutputs = await this.executeNodeList(state, branch, [...executionPath, branchKey], signal, onFatal, false);
                return { branch: branchKey, outputs: branchOutputs };
            }
            case 'loop': {
                const outputs = [];
                let iterations = 0;
                let termination = 'max-iterations';
                let converged = false;
                let skipped = false;
                while (iterations < node.maxIterations) {
                    if (signal.aborted) {
                        termination = 'cancelled';
                        break;
                    }
                    const loopCtx = this.buildExecutionContext(state, [...executionPath, `iteration-${iterations + 1}`], executionId, attempt, signal, startedAt);
                    if (node.while) {
                        const shouldContinue = await node.while(loopCtx);
                        if (signal.aborted) {
                            termination = 'cancelled';
                            break;
                        }
                        if (!shouldContinue) {
                            termination = 'while';
                            converged = true;
                            skipped = iterations === 0;
                            break;
                        }
                    }
                    const iterationOutputs = await this.executeNodeList(state, node.do, [...executionPath, `iteration-${iterations + 1}`], signal, onFatal, false);
                    if (signal.aborted) {
                        termination = 'cancelled';
                        break;
                    }
                    outputs.push(iterationOutputs);
                    iterations += 1;
                    if (node.until) {
                        const done = await node.until(this.buildExecutionContext(state, [...executionPath, `iteration-${iterations}`], executionId, attempt, signal, startedAt));
                        if (signal.aborted) {
                            termination = 'cancelled';
                            break;
                        }
                        if (done) {
                            termination = 'until';
                            converged = true;
                            break;
                        }
                    }
                }
                if (termination === 'max-iterations' &&
                    node.while &&
                    iterations === node.maxIterations &&
                    !signal.aborted) {
                    const shouldContinue = await node.while(this.buildExecutionContext(state, [...executionPath, `iteration-${iterations + 1}`], executionId, attempt, signal, startedAt));
                    if (signal.aborted) {
                        termination = 'cancelled';
                    }
                    else if (!shouldContinue) {
                        termination = 'while';
                        converged = true;
                    }
                }
                if (signal.aborted)
                    termination = 'cancelled';
                skipped = skipped || (iterations === 0 && termination !== 'cancelled');
                const result = {
                    iterations,
                    outputs,
                    termination,
                    converged,
                    exhausted: termination === 'max-iterations',
                };
                if (skipped) {
                    const skipCtx = this.buildExecutionContext(state, executionPath, executionId, attempt, signal, startedAt);
                    const skipOutput = await node.onSkip?.(skipCtx);
                    result.skipped = true;
                    if (node.onSkip)
                        result.skipOutput = skipOutput;
                    await state.options.hooks?.onNodeSkip?.(node.id, node);
                    const finishedAt = new Date().toISOString();
                    await this.emitLifecycle(state, {
                        type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
                        executionId, executionPath, attempt, startedAt, finishedAt,
                        durationMs: Date.parse(finishedAt) - Date.parse(startedAt), output: skipOutput,
                    });
                }
                if (node.requireConvergence && result.exhausted) {
                    throw new FlowLoopExhaustionError(state.flow.id, node.id, executionId, result);
                }
                return result;
            }
            case 'sequence': {
                // Expand sequence: auto-wire dependsOn to previous sibling
                const wiredNodes = node.nodes.map((child, index) => {
                    if (index === 0)
                        return child;
                    const prev = node.nodes[index - 1];
                    return {
                        ...child,
                        dependsOn: child.dependsOn ?? [prev.id],
                    };
                });
                const seqOutputs = await this.executeNodeList(state, wiredNodes, executionPath, signal, onFatal, false);
                return seqOutputs;
            }
            case 'parallel': {
                const entries = Object.entries(node.branches);
                const branchResults = {};
                const limit = pLimit(Math.max(1, Math.floor(node.concurrency ?? state.options.concurrency)));
                const scope = this.createLinkedController(signal);
                let hasFirstError = false;
                let firstError;
                const jobs = entries.map(([branchId, branchNodes]) => limit(async () => {
                    if (scope.controller.signal.aborted)
                        return;
                    try {
                        const result = await this.executeNodeList(state, branchNodes, [...executionPath, branchId], scope.controller.signal, error => {
                            if (!hasFirstError) {
                                hasFirstError = true;
                                firstError = error;
                                onFatal?.(error);
                                scope.controller.abort(error);
                            }
                        }, false);
                        if (!scope.controller.signal.aborted)
                            branchResults[branchId] = result;
                    }
                    catch (error) {
                        if (signal.aborted)
                            return;
                        if (!hasFirstError) {
                            hasFirstError = true;
                            firstError = error;
                            onFatal?.(this.wrapError(state.flow.id, node.id, executionId, error));
                            scope.controller.abort(error);
                        }
                    }
                }));
                await Promise.allSettled(jobs);
                scope.unlink();
                if (hasFirstError)
                    throw firstError;
                return branchResults;
            }
            case 'map': {
                const items = typeof node.items === 'function' ? await node.items(context) : node.items;
                if (!Array.isArray(items)) {
                    throw new FlowExecutionError(`Map node '${node.id}' requires array items, got ${typeof items}`, state.flow.id, node.id, executionId);
                }
                const mapLimit = pLimit(Math.max(1, Math.floor(node.concurrency ?? state.options.concurrency)));
                const scope = this.createLinkedController(signal);
                let hasFirstError = false;
                let firstError;
                const results = new Array(items.length);
                const jobs = items.map((item, index) => mapLimit(async () => {
                    if (scope.controller.signal.aborted)
                        return;
                    try {
                        const itemCtx = this.buildExecutionContext(state, [...executionPath, `item-${index}`], `${executionId}/item-${index}`, attempt, scope.controller.signal, startedAt);
                        const output = await node.do(itemCtx, item, index);
                        if (!scope.controller.signal.aborted)
                            results[index] = output;
                    }
                    catch (error) {
                        if (!hasFirstError) {
                            hasFirstError = true;
                            firstError = error;
                            onFatal?.(this.wrapError(state.flow.id, node.id, executionId, error));
                            scope.controller.abort(error);
                        }
                    }
                }));
                await Promise.allSettled(jobs);
                scope.unlink();
                if (hasFirstError)
                    throw firstError;
                return results;
            }
            case 'catch': {
                let tryOutput;
                let caughtError;
                const catchState = {
                    ...state,
                    hadError: false,
                    lastError: undefined,
                    terminalError: undefined,
                    failedExecutionIds: new Set(),
                    checkpointWriteTail: Promise.resolve(),
                    checkpointUnavailableReason: state.checkpointUnavailableReason ?? (state.options.checkpoint
                        ? 'Checkpoint flushing is unavailable inside a catchError try scope; flush from the catch handler or outer flow instead'
                        : undefined),
                    options: {
                        ...state.options,
                        continueOnError: false,
                        checkpoint: undefined,
                    },
                };
                try {
                    try {
                        tryOutput = await this.executeNodeList(catchState, node.try, [...executionPath, 'try'], signal, undefined, false);
                    }
                    catch (error) {
                        if (signal.aborted)
                            throw error;
                        caughtError = error instanceof Error ? error : new Error(String(error));
                        const catchCtx = this.buildExecutionContext(state, [...executionPath, 'catch'], executionId, attempt, signal, startedAt);
                        tryOutput = await node.catch(catchCtx, caughtError);
                    }
                }
                finally {
                    if (node.finally) {
                        // Cleanup receives a fresh non-aborted scope so it can release
                        // resources after cancellation without starting recovery work.
                        await this.executeNodeList(state, node.finally, [...executionPath, 'finally'], new AbortController().signal, onFatal, false);
                    }
                }
                return { output: tryOutput, caught: caughtError?.message };
            }
            case 'subflow': {
                const childFlow = typeof node.flow === 'function'
                    ? await node.flow(context)
                    : node.flow;
                const childContext = await node.contextMap(context);
                const childRunner = new FlowRunner();
                const configuredChildOptions = typeof node.runnerOptions === 'function'
                    ? await node.runnerOptions(context)
                    : (node.runnerOptions ?? {});
                const childOptions = { ...configuredChildOptions };
                if (childOptions.workerPool === undefined && state.options.workerPool) {
                    childOptions.workerPool = state.options.workerPool;
                }
                const combinedSignal = this.combineSignals([signal, childOptions.signal]);
                childOptions.signal = combinedSignal.signal;
                childOptions.executionPathPrefix = executionPath;
                // Inherit continueOnError from parent when not explicitly set
                if (state.options.continueOnError && childOptions.continueOnError === undefined) {
                    childOptions.continueOnError = state.options.continueOnError;
                }
                const parentEventHook = state.options.hooks?.onEvent;
                const childEventHook = childOptions.hooks?.onEvent;
                if (parentEventHook || childEventHook) {
                    childOptions.hooks = {
                        ...(childOptions.hooks ?? {}),
                        onEvent: async (event) => {
                            await parentEventHook?.(event);
                            if (childEventHook !== parentEventHook)
                                await childEventHook?.(event);
                        },
                    };
                }
                let result;
                try {
                    result = await childRunner.run(childFlow, childContext, childOptions);
                }
                finally {
                    combinedSignal.dispose();
                }
                if (result.status === 'failed' && result.error) {
                    throw result.error;
                }
                if (result.status === 'timed-out') {
                    throw new FlowTimeoutError(`Subflow '${childFlow.id}' timed out`, state.flow.id, node.id, executionId, result.error);
                }
                if (result.status === 'cancelled') {
                    throw new FlowExecutionError(`Subflow '${childFlow.id}' ${result.status}`, state.flow.id, node.id, executionId);
                }
                return { flowId: result.flowId, status: result.status, outputs: result.outputs };
            }
            default: {
                const _exhaustive = node;
                throw new Error(`Unsupported node kind ${_exhaustive.kind ?? 'unknown'}`);
            }
        }
    }
    createLinkedController(parent) {
        const controller = new AbortController();
        const onAbort = () => controller.abort(parent.reason);
        if (parent.aborted)
            controller.abort(parent.reason);
        else
            parent.addEventListener('abort', onAbort, { once: true });
        return {
            controller,
            unlink: () => parent.removeEventListener('abort', onAbort),
        };
    }
    captureRetryState(state) {
        return {
            outputs: { ...state.outputs },
            outputOwners: new Map(state.outputOwners),
            executionOutputs: { ...state.executionOutputs },
            executionOutputOrder: new Map(state.executionOutputOrder),
            completedExecutionIds: new Set(state.completedExecutionIds),
            failedExecutionIds: new Set(state.failedExecutionIds),
            hadError: state.hadError,
            lastError: state.lastError,
            terminalError: state.terminalError,
        };
    }
    restoreRetryState(state, snapshot, executionId) {
        const prefix = `${executionId}/`;
        const isAttemptLocal = (id) => id === executionId || id.startsWith(prefix);
        const affectedStepIds = new Set();
        for (const id of [
            ...state.completedExecutionIds,
            ...state.failedExecutionIds,
            ...Object.keys(state.executionOutputs),
            ...snapshot.completedExecutionIds,
            ...snapshot.failedExecutionIds,
            ...Object.keys(snapshot.executionOutputs),
        ]) {
            if (isAttemptLocal(id)) {
                const stepId = id.split('/').at(-1);
                if (stepId)
                    affectedStepIds.add(stepId);
            }
        }
        for (const id of [...state.completedExecutionIds]) {
            if (isAttemptLocal(id))
                state.completedExecutionIds.delete(id);
        }
        for (const id of snapshot.completedExecutionIds) {
            if (isAttemptLocal(id))
                state.completedExecutionIds.add(id);
        }
        for (const id of [...state.failedExecutionIds]) {
            if (isAttemptLocal(id))
                state.failedExecutionIds.delete(id);
        }
        for (const id of snapshot.failedExecutionIds) {
            if (isAttemptLocal(id))
                state.failedExecutionIds.add(id);
        }
        for (const id of Object.keys(state.executionOutputs)) {
            if (isAttemptLocal(id)) {
                delete state.executionOutputs[id];
                state.executionOutputOrder.delete(id);
            }
        }
        for (const [id, output] of Object.entries(snapshot.executionOutputs)) {
            if (isAttemptLocal(id)) {
                state.executionOutputs[id] = output;
                const order = snapshot.executionOutputOrder.get(id);
                if (order !== undefined)
                    state.executionOutputOrder.set(id, order);
            }
        }
        for (const stepId of affectedStepIds) {
            const currentOwner = state.outputOwners.get(stepId);
            if (currentOwner && !isAttemptLocal(currentOwner))
                continue;
            const snapshotOwner = snapshot.outputOwners.get(stepId);
            if (snapshotOwner && Object.prototype.hasOwnProperty.call(snapshot.outputs, stepId)) {
                state.outputs[stepId] = snapshot.outputs[stepId];
                state.outputOwners.set(stepId, snapshotOwner);
            }
            else {
                const survivingOwner = [...state.completedExecutionIds]
                    .filter(id => id.split('/').at(-1) === stepId && Object.prototype.hasOwnProperty.call(state.executionOutputs, id))
                    .sort((left, right) => (state.executionOutputOrder.get(right) ?? 0) - (state.executionOutputOrder.get(left) ?? 0))[0];
                if (survivingOwner) {
                    state.outputs[stepId] = state.executionOutputs[survivingOwner];
                    state.outputOwners.set(stepId, survivingOwner);
                }
                else {
                    delete state.outputs[stepId];
                    state.outputOwners.delete(stepId);
                }
            }
        }
        state.hadError = snapshot.hadError || state.failedExecutionIds.size > 0;
        if (state.lastError && isAttemptLocal(state.lastError.executionId)) {
            state.lastError = snapshot.lastError;
        }
        if (state.terminalError && isAttemptLocal(state.terminalError.executionId)) {
            state.terminalError = snapshot.terminalError;
        }
    }
    combineSignals(signals) {
        const controller = new AbortController();
        const cleanups = [];
        for (const signal of signals) {
            if (!signal)
                continue;
            if (signal.aborted) {
                controller.abort(signal.reason);
                break;
            }
            const onAbort = () => controller.abort(signal.reason);
            signal.addEventListener('abort', onAbort, { once: true });
            cleanups.push(() => signal.removeEventListener('abort', onAbort));
        }
        return {
            signal: controller.signal,
            dispose: () => cleanups.forEach(cleanup => cleanup()),
        };
    }
    async waitForDelay(delayMs, signal) {
        if (signal.aborted)
            throw new Error('Flow aborted during retry backoff');
        await new Promise((resolve, reject) => {
            const timer = setTimeout(() => {
                signal.removeEventListener('abort', onAbort);
                resolve();
            }, delayMs);
            const onAbort = () => {
                clearTimeout(timer);
                reject(new Error('Flow aborted during retry backoff'));
            };
            signal.addEventListener('abort', onAbort, { once: true });
        });
    }
    async emitLifecycle(state, event) {
        await state.options.hooks?.onEvent?.(event);
    }
    /**
     * Validate that all dependsOn references in a flow point to node IDs
     * that actually exist. Throws FlowCycleError if dangling references found.
     */
    validateDependsOnRefs(flow) {
        const allNodeIds = new Set();
        const danglingRefs = [];
        const collectIds = (items) => {
            for (const node of items) {
                allNodeIds.add(node.id);
                if (node.kind === 'conditional') {
                    collectIds(node.then);
                    collectIds(node.else ?? []);
                }
                if (node.kind === 'loop') {
                    collectIds(node.do);
                }
                if (node.kind === 'sequence') {
                    collectIds(node.nodes);
                }
                if (node.kind === 'parallel') {
                    for (const b of Object.values(node.branches))
                        collectIds(b);
                }
                if (node.kind === 'catch') {
                    collectIds(node.try);
                    if (node.finally)
                        collectIds(node.finally);
                }
                // subflow nodes are opaque — child node IDs are not in parent scope
            }
        };
        collectIds(flow.nodes);
        const checkDeps = (items) => {
            for (const node of items) {
                for (const dep of node.dependsOn ?? []) {
                    if (!allNodeIds.has(dep)) {
                        danglingRefs.push({ nodeId: node.id, missingDep: dep });
                    }
                }
                if (node.kind === 'conditional') {
                    checkDeps(node.then);
                    checkDeps(node.else ?? []);
                }
                if (node.kind === 'loop') {
                    checkDeps(node.do);
                }
                if (node.kind === 'sequence') {
                    checkDeps(node.nodes);
                }
                if (node.kind === 'parallel') {
                    for (const b of Object.values(node.branches))
                        checkDeps(b);
                }
                if (node.kind === 'catch') {
                    checkDeps(node.try);
                    if (node.finally)
                        checkDeps(node.finally);
                }
                // subflow nodes are opaque — no child deps to check in parent scope
            }
        };
        checkDeps(flow.nodes);
        if (danglingRefs.length > 0) {
            const details = danglingRefs.map((r) => `node '${r.nodeId}' depends on non-existent '${r.missingDep}'`).join('; ');
            throw new FlowCycleError(`Invalid dependsOn references in flow '${flow.id}': ${details}`);
        }
    }
    validateNodeIds(nodes, scope) {
        const seen = new Set();
        for (const node of nodes) {
            if (seen.has(node.id)) {
                throw new Error(`Duplicate node id '${node.id}' in scope ${scope}`);
            }
            if (node.priority !== undefined && !Number.isFinite(node.priority)) {
                throw new Error(`Node '${node.id}' priority must be finite in scope ${scope}`);
            }
            seen.add(node.id);
        }
    }
    wrapError(flowId, nodeId, executionId, error) {
        if (error instanceof FlowExecutionError) {
            return error;
        }
        const message = error instanceof Error ? error.message : String(error);
        return new FlowExecutionError(message, flowId, nodeId, executionId, error);
    }
}
//# sourceMappingURL=runner.js.map
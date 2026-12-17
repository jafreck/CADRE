import { accumulate, complete, hasCounters, isRecord, readCounters, readFreshAggregate, usageDetail } from './usage-counters.js';
import { callAliases, CopilotCallUsage } from './copilot-call-usage.js';
import { reconcileTokenUsage } from './reconcile-usage.js';
function readFiniteNumber(record, keys) {
    for (const key of keys) {
        const value = record[key];
        if (typeof value === 'number' && Number.isFinite(value) && value >= 0) {
            return value;
        }
    }
    return undefined;
}
function parseCodeChanges(value) {
    if (!isRecord(value))
        return undefined;
    const linesAdded = typeof value['linesAdded'] === 'number' ? value['linesAdded'] : 0;
    const linesRemoved = typeof value['linesRemoved'] === 'number' ? value['linesRemoved'] : 0;
    const filesModified = Array.isArray(value['filesModified'])
        ? value['filesModified'].filter((f) => typeof f === 'string')
        : [];
    return { linesAdded, linesRemoved, filesModified };
}
/**
 * Parse the JSON file written by `copilot --usage-output-file <path>`.
 *
 * Aggregates `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`,
 * and `reasoningTokens` across all models in `modelMetrics` (falling back to
 * `tokenDetails`). Missing primary counters are partial, not measured zeros.
 */
export function parseCopilotUsageFile(jsonContent, fallbackModel) {
    let parsed;
    try {
        parsed = JSON.parse(jsonContent);
    }
    catch {
        return null;
    }
    return isRecord(parsed) ? parseCumulativeUsage(parsed, fallbackModel) : null;
}
function parseCumulativeUsage(parsed, fallbackModel) {
    const currentModel = typeof parsed['currentModel'] === 'string' && parsed['currentModel'].trim().length > 0
        ? parsed['currentModel'].trim()
        : undefined;
    const models = new Map();
    let firstMetricModel;
    const modelMetrics = parsed['modelMetrics'];
    if (isRecord(modelMetrics)) {
        for (const [modelName, entry] of Object.entries(modelMetrics)) {
            const row = readCounters(isRecord(entry) ? entry['usage'] : undefined);
            models.set(modelName || 'unknown', row);
            if (hasCounters(row))
                firstMetricModel ??= modelName;
        }
    }
    // Provider/model and model metrics are overlapping cumulative views, not additive.
    const providerModels = new Map();
    if (Array.isArray(parsed.providerModelMetrics)) {
        for (const entry of parsed.providerModelMetrics) {
            if (!isRecord(entry))
                continue;
            const name = typeof entry.modelId === 'string' && entry.modelId || 'unknown';
            const row = readCounters(isRecord(entry.metrics) ? entry.metrics.usage : undefined);
            const total = providerModels.get(name) ?? {};
            if (providerModels.has(name) && (!complete(total) || !complete(row)))
                total.suspect = true;
            accumulate(total, row);
            providerModels.set(name, total);
            if (hasCounters(row))
                firstMetricModel ??= name;
        }
    }
    const details = isRecord(parsed['tokenDetails'])
        ? Object.fromEntries(Object.entries(parsed['tokenDetails']).map(([key, bucket]) => [key, isRecord(bucket) ? bucket['tokenCount'] : undefined]))
        : undefined;
    const resolvedModel = currentModel ?? firstMetricModel ?? fallbackModel ?? 'unknown';
    const metricUsage = usageDetail(readFreshAggregate(details, models), models, resolvedModel, true);
    const providerUsage = usageDetail({}, providerModels, resolvedModel, true);
    const tokenUsage = providerUsage ? reconcileTokenUsage(metricUsage, providerUsage) : metricUsage;
    if (!tokenUsage)
        return null;
    const premiumRequests = readFiniteNumber(parsed, ['totalPremiumRequestCost', 'totalPremiumRequests', 'premiumRequests']);
    const totalApiDurationMs = readFiniteNumber(parsed, ['totalApiDurationMs']);
    const totalNanoAiu = readFiniteNumber(parsed, ['totalNanoAiu']);
    const codeChanges = parseCodeChanges(parsed['codeChanges']);
    return {
        tokenUsage,
        ...(premiumRequests !== undefined ? { premiumRequests } : {}),
        ...(totalApiDurationMs !== undefined ? { totalApiDurationMs } : {}),
        ...(totalNanoAiu !== undefined ? { totalNanoAiu } : {}),
        model: resolvedModel,
        ...(codeChanges !== undefined ? { codeChanges } : {}),
    };
}
/**
 * Parse Copilot CLI JSONL output (`--output-format json`).
 *
 * Key guarantees:
 * - Message-ID-aware text reconstruction: if both `assistant.message_delta` and
 *   `assistant.message` are emitted for the same `messageId` (standard in Copilot
 *   CLI 1.0.x), the canonical `assistant.message.data.content` is used once and
 *   never duplicated with its streaming deltas.
 * - Extracts tool calls from both current Copilot CLI events
 *   (`tool.execution_start` / `tool.execution_complete`) and legacy
 *   (`assistant.tool_call` / `assistant.tool_call_result`).
 * - Extracts fallback token usage from `result.usage`, `session.usage_checkpoint`,
 *   and accumulated `assistant.message` `outputTokens` when `--usage-output-file`
 *   is unavailable.
 */
export function parseCopilotJsonl(stdout, fallbackModel) {
    const lines = stdout.split(/\r?\n/);
    const events = [];
    const toolCalls = [];
    const toolCallNameById = new Map();
    const errorEvents = [];
    const sessionErrors = [];
    const segments = [];
    const messageSegmentsById = new Map();
    const calls = new CopilotCallUsage();
    let terminal = null;
    let checkpoint = null;
    let checkpointBoundary = 0;
    let watermarks;
    const firstSeen = new Map();
    let afterCheckpoint = new CopilotCallUsage();
    let previousCheckpoint = null;
    const checkpointUsage = () => {
        if (!checkpoint)
            return null;
        const { models, aggregate } = afterCheckpoint.totals();
        const total = readCounters(checkpoint);
        accumulate(total, aggregate);
        for (const [model, row] of Object.entries(checkpoint.byModel ?? {})) {
            if (model === 'unknown')
                continue;
            const merged = models.get(model) ?? {};
            accumulate(merged, row);
            models.set(model, merged);
        }
        return usageDetail(total, models, checkpoint.model, false, true);
    };
    let shutdownUsage;
    let observedModel;
    let checkpointPremiumRequests;
    let premiumRequests;
    let resultSummary;
    for (const line of lines) {
        const trimmed = line.trim();
        if (!trimmed)
            continue;
        let parsed;
        try {
            parsed = JSON.parse(trimmed);
        }
        catch {
            segments.push({ kind: 'raw', text: line });
            continue;
        }
        if (!isRecord(parsed) || typeof parsed['type'] !== 'string') {
            segments.push({ kind: 'raw', text: line });
            continue;
        }
        const event = parsed;
        events.push(event);
        const data = isRecord(event.data) ? event.data : undefined;
        const observe = (row, model, kind, conversation) => {
            const ids = callAliases(row);
            if (kind === 'usage' && event.id)
                ids.push(`event:${event.id}`);
            const covered = ids.some(id => (firstSeen.get(id) ?? Infinity) <= checkpointBoundary);
            const accounting = isRecord(row.accounting) ? row.accounting : undefined;
            const watermark = accounting && typeof accounting.sourceSessionId === 'string' ? watermarks?.[accounting.sourceSessionId] : undefined;
            const newer = typeof watermark === 'number' && typeof accounting?.sequence === 'number'
                ? accounting.sequence > watermark : !covered && ids.length > 0;
            if (checkpoint && ids.length) {
                // A message can prove two receipts are one call, or link one back into the checkpoint.
                const deltaKind = !newer ? 'covered' : kind === 'usage' ? 'usage' : 'identity';
                afterCheckpoint.observe(row, model, deltaKind, event.id);
            }
            const earliest = ids.reduce((n, id) => Math.min(n, firstSeen.get(id) ?? n), events.length);
            for (const id of ids)
                firstSeen.set(id, earliest);
            calls.observe(row, model, kind, event.id, conversation);
        };
        switch (event.type) {
            case 'session.model_change': {
                if (data && typeof data['newModel'] === 'string' && data['newModel'].trim()) {
                    observedModel = data['newModel'].trim();
                }
                break;
            }
            case 'assistant.message_delta': {
                if (!data)
                    break;
                const delta = typeof data['deltaContent'] === 'string' ? data['deltaContent'] : '';
                if (!delta)
                    break;
                const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
                if (messageId) {
                    let seg = messageSegmentsById.get(messageId);
                    if (!seg) {
                        seg = { kind: 'message', messageId, deltaText: '' };
                        messageSegmentsById.set(messageId, seg);
                        segments.push(seg);
                    }
                    seg.deltaText += delta;
                }
                else {
                    // Anonymous delta — append to last anonymous message segment if any
                    const last = segments.at(-1);
                    if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
                        last.deltaText += delta;
                    }
                    else {
                        segments.push({ kind: 'message', deltaText: delta });
                    }
                }
                break;
            }
            case 'assistant.message': {
                if (!data)
                    break;
                if (typeof data['model'] === 'string' && data['model'].trim()) {
                    observedModel = data['model'].trim();
                }
                observe(data, undefined, 'message');
                const content = typeof data['content'] === 'string' ? data['content'] : '';
                const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
                if (content.length > 0) {
                    if (messageId) {
                        const existing = messageSegmentsById.get(messageId);
                        if (existing) {
                            existing.finalText = content;
                        }
                        else {
                            // If immediately preceded by anonymous deltas without a messageId, supersede them
                            const last = segments.at(-1);
                            if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
                                last.messageId = messageId;
                                last.finalText = content;
                                messageSegmentsById.set(messageId, last);
                            }
                            else {
                                const seg = {
                                    kind: 'message',
                                    messageId,
                                    deltaText: '',
                                    finalText: content,
                                };
                                messageSegmentsById.set(messageId, seg);
                                segments.push(seg);
                            }
                        }
                    }
                    else {
                        // If immediately preceded by anonymous deltas whose text matches, replace them
                        const last = segments.at(-1);
                        if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
                            last.finalText = content;
                        }
                        else {
                            segments.push({ kind: 'message', deltaText: '', finalText: content });
                        }
                    }
                }
                break;
            }
            case 'tool.execution_start': {
                if (!data)
                    break;
                const toolName = typeof data['toolName'] === 'string' ? data['toolName'] : undefined;
                const toolCallId = typeof data['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
                if (toolName) {
                    if (toolCallId)
                        toolCallNameById.set(toolCallId, toolName);
                    toolCalls.push({ name: toolName, status: 'called', ...(toolCallId ? { toolCallId } : {}) });
                }
                break;
            }
            case 'tool.execution_complete': {
                if (!data)
                    break;
                const toolCallId = typeof data['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
                const toolName = (typeof data['toolName'] === 'string' ? data['toolName'] : undefined)
                    ?? (toolCallId ? toolCallNameById.get(toolCallId) : undefined);
                const status = data['success'] === false
                    ? 'failed'
                    : (typeof data['status'] === 'string' ? data['status'] : 'completed');
                if (toolName) {
                    toolCalls.push({ name: toolName, status, ...(toolCallId ? { toolCallId } : {}) });
                }
                break;
            }
            case 'assistant.tool_call': {
                if (data && typeof data['toolName'] === 'string') {
                    toolCalls.push({ name: data['toolName'], status: 'called' });
                }
                break;
            }
            case 'assistant.tool_call_result': {
                if (data && typeof data['toolName'] === 'string') {
                    const status = typeof data['status'] === 'string' ? data['status'] : 'completed';
                    toolCalls.push({ name: data['toolName'], status });
                }
                break;
            }
            case 'assistant.usage': {
                if (data)
                    observe(data, undefined, 'usage');
                break;
            }
            case 'prompt_cache_break': {
                if (isRecord(data?.beforeRequest))
                    observe(data.beforeRequest);
                if (isRecord(data?.afterRequest))
                    observe(data.afterRequest);
                break;
            }
            case 'session.shutdown':
            case 'session.usage_checkpoint': {
                if (!data)
                    break;
                const cumulative = parseCumulativeUsage(data, observedModel);
                if (cumulative) {
                    if (event.type === 'session.shutdown') {
                        shutdownUsage = reconcileTokenUsage(shutdownUsage, cumulative.tokenUsage) ?? undefined;
                    }
                    else if (!checkpoint || cumulative.tokenUsage.input > checkpoint.input || cumulative.tokenUsage.output > checkpoint.output) {
                        previousCheckpoint = reconcileTokenUsage(previousCheckpoint, checkpointUsage());
                        checkpoint = cumulative.tokenUsage;
                        checkpointBoundary = events.length;
                        watermarks = isRecord(data.usageAccountingWatermarks) ? data.usageAccountingWatermarks : undefined;
                        afterCheckpoint = new CopilotCallUsage();
                    }
                    else {
                        checkpoint = reconcileTokenUsage(checkpoint, cumulative.tokenUsage);
                    }
                }
                const cpPrem = readFiniteNumber(data, ['totalPremiumRequests', 'totalPremiumRequestCost']);
                if (cpPrem !== undefined)
                    checkpointPremiumRequests = cpPrem;
                const breakStates = data['promptCacheBreakState'];
                if (Array.isArray(breakStates)) {
                    for (const state of breakStates) {
                        if (!isRecord(state) || !isRecord(state['models']))
                            continue;
                        for (const [mName, mVal] of Object.entries(state['models'])) {
                            if (!isRecord(mVal))
                                continue;
                            observe(mVal, mName, undefined, typeof state.conversation === 'string' ? state.conversation : undefined);
                            if (!observedModel && mName)
                                observedModel = mName;
                        }
                    }
                }
                break;
            }
            case 'result': {
                const usageSources = [event.usage, data?.usage].filter(isRecord);
                const exitCode = typeof data?.['exitCode'] === 'number'
                    ? data['exitCode']
                    : (typeof event['exitCode'] === 'number' ? event['exitCode'] : -1);
                let totalApiDurationMs;
                let sessionDurationMs;
                let codeChanges;
                for (const usageSource of usageSources) {
                    const prem = readFiniteNumber(usageSource, ['premiumRequests', 'premium_requests']);
                    if (prem !== undefined)
                        premiumRequests = prem;
                    totalApiDurationMs = readFiniteNumber(usageSource, ['totalApiDurationMs']) ?? totalApiDurationMs;
                    sessionDurationMs = readFiniteNumber(usageSource, ['sessionDurationMs']) ?? sessionDurationMs;
                    codeChanges = parseCodeChanges(usageSource['codeChanges']) ?? codeChanges;
                    const direct = usageDetail(readCounters(usageSource), new Map(), 'unknown', false);
                    if (direct)
                        terminal = reconcileTokenUsage(terminal, direct);
                    const cumulative = parseCumulativeUsage(usageSource, observedModel);
                    if (cumulative)
                        shutdownUsage = reconcileTokenUsage(shutdownUsage, cumulative.tokenUsage) ?? undefined;
                }
                resultSummary = {
                    exitCode,
                    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
                    ...(totalApiDurationMs !== undefined ? { totalApiDurationMs } : {}),
                    ...(sessionDurationMs !== undefined ? { sessionDurationMs } : {}),
                    ...(codeChanges !== undefined ? { codeChanges } : {}),
                };
                break;
            }
            case 'error':
            case 'session.error': {
                errorEvents.push(event);
                const errData = data ?? event;
                const errorType = typeof errData['errorType'] === 'string'
                    ? errData['errorType']
                    : typeof errData['error_type'] === 'string'
                        ? errData['error_type']
                        : typeof errData['code'] === 'string'
                            ? errData['code']
                            : undefined;
                const message = typeof errData['message'] === 'string'
                    ? errData['message']
                    : typeof errData['error'] === 'string'
                        ? errData['error']
                        : undefined;
                const statusCode = readFiniteNumber(errData, ['statusCode', 'status_code', 'status']);
                sessionErrors.push({
                    eventType: event.type,
                    ...(errorType !== undefined ? { errorType } : {}),
                    ...(message !== undefined ? { message } : {}),
                    ...(statusCode !== undefined ? { statusCode } : {}),
                    data: errData,
                });
                break;
            }
        }
    }
    if (events.length === 0) {
        return {
            isJsonl: false,
            events: [],
            textContent: stdout,
            toolCalls: [],
            errorEvents: [],
            sessionErrors: [],
            tokenUsage: null,
        };
    }
    const { models, aggregate } = calls.totals();
    const resolvedModel = observedModel ?? models.keys().next().value ?? fallbackModel ?? 'unknown';
    const resolvedPremiumRequests = premiumRequests ?? checkpointPremiumRequests;
    const fallback = usageDetail(aggregate, models, resolvedModel, false, true);
    const stream = reconcileTokenUsage(fallback, reconcileTokenUsage(previousCheckpoint, checkpointUsage()));
    const reported = reconcileTokenUsage(shutdownUsage, terminal && { ...terminal, model: resolvedModel });
    const tokenUsage = reconcileTokenUsage(reported, stream);
    if (resultSummary) {
        if (tokenUsage)
            resultSummary.tokenUsage = tokenUsage;
        if (resolvedPremiumRequests !== undefined && resultSummary.premiumRequests === undefined) {
            resultSummary.premiumRequests = resolvedPremiumRequests;
        }
    }
    const contentParts = [];
    for (const seg of segments) {
        if (seg.kind === 'raw') {
            contentParts.push(seg.text);
        }
        else {
            const text = seg.finalText !== undefined ? seg.finalText : seg.deltaText;
            if (text.length > 0)
                contentParts.push(text);
        }
    }
    return {
        isJsonl: true,
        events,
        textContent: contentParts.join('\n'),
        toolCalls,
        ...(resultSummary ? { resultSummary } : {}),
        errorEvents,
        sessionErrors,
        tokenUsage,
        ...(resolvedPremiumRequests !== undefined ? { premiumRequests: resolvedPremiumRequests } : {}),
        model: tokenUsage?.model ?? resolvedModel,
    };
}
//# sourceMappingURL=copilot-jsonl.js.map
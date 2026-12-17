export class FlowExecutionError extends Error {
    flowId;
    nodeId;
    executionId;
    constructor(message, flowId, nodeId, executionId, cause) {
        super(message);
        this.name = 'FlowExecutionError';
        this.flowId = flowId;
        this.nodeId = nodeId;
        this.executionId = executionId;
        if (cause !== undefined) {
            this.cause = cause;
        }
    }
}
export class FlowCycleError extends Error {
    constructor(message) {
        super(message);
        this.name = 'FlowCycleError';
    }
}
export class FlowTimeoutError extends FlowExecutionError {
    constructor(message, flowId, nodeId, executionId, cause) {
        super(message, flowId, nodeId, executionId, cause);
        this.name = 'FlowTimeoutError';
    }
}
export class FlowLoopExhaustionError extends FlowExecutionError {
    result;
    constructor(flowId, nodeId, executionId, result) {
        super(`Loop '${nodeId}' exhausted after ${result.iterations} iteration(s) without convergence`, flowId, nodeId, executionId);
        this.name = 'FlowLoopExhaustionError';
        this.result = result;
    }
}
//# sourceMappingURL=types.js.map
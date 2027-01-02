const portableDepth = 48;

// Validate before JSON.stringify can erase keys, call toJSON or replace values.
export function portable(value: unknown, maxDepth = portableDepth): void {
  const stack = new Set<object>();
  function visit(item: unknown): void {
    if (item === null || typeof item === "boolean") return;
    if (typeof item === "string" && item.isWellFormed()) return;
    if (typeof item === "number" && Number.isFinite(item) && !Object.is(item, -0) &&
        (!Number.isInteger(item) || Number.isSafeInteger(item))) return;
    if (typeof item !== "object" || stack.has(item) || stack.size >= maxDepth) {
      throw new TypeError("Expected acyclic portable JSON");
    }
    const array = Array.isArray(item);
    const proto = Object.getPrototypeOf(item);
    if (array ? proto !== Array.prototype : proto !== Object.prototype && proto !== null) {
      throw new TypeError("Expected a plain JSON object or array");
    }
    const keys = Reflect.ownKeys(item);
    if (array && keys.length !== item.length + 1) throw new TypeError("Sparse or extended array");
    stack.add(item);
    for (const [index, key] of keys.entries()) {
      if (array && key === "length") continue;
      const field = Object.getOwnPropertyDescriptor(item, key);
      if (typeof key !== "string" || !key.isWellFormed() || !field?.enumerable ||
          !("value" in field) || (array && key !== String(index))) {
        throw new TypeError("Non-JSON property");
      }
      visit(field.value);
    }
    stack.delete(item);
  }
  visit(value);
}

export function portableCopy(value: unknown): unknown {
  portable(value);
  // Use JSON tree semantics for schema-constrained values only.
  return JSON.parse(JSON.stringify(value));
}
